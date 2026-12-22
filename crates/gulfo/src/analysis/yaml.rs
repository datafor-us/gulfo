//! Strict YAML 1.2 reading (ANALYSIS §1.1): the core schema, one document, no anchors,
//! aliases or tags other than the core schema's. The result is a JSON value, with the line
//! and column of each value by JSON pointer, for error messages.

use std::collections::HashMap;

use saphyr_parser::{Event, Parser, ScalarStyle, Span};
use serde_json::{Map, Number, Value};

use super::{at, err};
use crate::error::Error;

/// Positions (1-based line, 1-based column) of values by JSON pointer.
pub type Positions = HashMap<String, (usize, usize)>;

/// Largest nesting depth accepted.
pub const MAX_DEPTH: usize = 64;

enum Frame {
    Seq(Vec<Value>, String),
    Map(Map<String, Value>, String, Option<String>),
}

/// Parse a YAML document into a JSON value and the positions of its values.
pub fn parse(text: &str) -> Result<(Value, Positions), Error> {
    let mut pos = Positions::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut root: Option<Value> = None;
    let mut docs = 0;
    let fail = |span: &Span, msg: String| err(at(span.start.line(), span.start.col() + 1, msg));
    for ev in Parser::new_from_str(text) {
        let (ev, span) = ev.map_err(|e| err(at(e.marker().line(), e.marker().col() + 1, e.info())))?;
        // the pointer of the value this event starts
        let here = |stack: &[Frame]| -> String {
            match stack.last() {
                Some(Frame::Seq(v, p)) => format!("{p}/{}", v.len()),
                Some(Frame::Map(_, p, Some(k))) => format!("{p}/{}", escape(k)),
                _ => String::new(),
            }
        };
        let value = match ev {
            Event::StreamStart | Event::StreamEnd | Event::DocumentEnd | Event::Nothing => continue,
            Event::DocumentStart(_) => {
                docs += 1;
                if docs > 1 {
                    return Err(fail(&span, "an analysis file holds one YAML document".into()));
                }
                continue;
            }
            Event::Alias(_) => return Err(fail(&span, "YAML aliases are not allowed".into())),
            Event::Scalar(s, style, anchor, tag) => {
                if anchor != 0 {
                    return Err(fail(&span, "YAML anchors are not allowed".into()));
                }
                let tag = tag.map(|t| core_tag(&t.handle, &t.suffix)).transpose().map_err(|m| fail(&span, m))?;
                // a mapping key: remember it
                if let Some(Frame::Map(m, p, key)) = stack.last_mut()
                    && key.is_none()
                {
                    let k = match resolve(&s, style, tag).map_err(|m| fail(&span, m))? {
                        Value::String(k) => k,
                        Value::Null => return Err(fail(&span, "a mapping key may not be null".into())),
                        v => v.to_string(),
                    };
                    if m.contains_key(&k) {
                        return Err(fail(&span, format!("duplicate key {k:?}")));
                    }
                    pos.insert(format!("{p}/{}#key", escape(&k)), (span.start.line(), span.start.col() + 1));
                    *key = Some(k);
                    continue;
                }
                let p = here(&stack);
                pos.insert(p, (span.start.line(), span.start.col() + 1));
                resolve(&s, style, tag).map_err(|m| fail(&span, m))?
            }
            Event::SequenceStart(anchor, ref tag) | Event::MappingStart(anchor, ref tag) => {
                if anchor != 0 {
                    return Err(fail(&span, "YAML anchors are not allowed".into()));
                }
                let is_seq = matches!(ev, Event::SequenceStart(..));
                if let Some(t) = tag {
                    let want = if is_seq { "seq" } else { "map" };
                    if core_tag(&t.handle, &t.suffix).map_err(|m| fail(&span, m))? != want {
                        return Err(fail(&span, format!("tag !!{} on a {}", t.suffix, if is_seq { "sequence" } else { "mapping" })));
                    }
                }
                if let Some(Frame::Map(_, _, None)) = stack.last() {
                    return Err(fail(&span, "mapping keys must be scalars".into()));
                }
                if stack.len() >= MAX_DEPTH {
                    return Err(fail(&span, format!("nesting deeper than {MAX_DEPTH}")));
                }
                let p = here(&stack);
                pos.insert(p.clone(), (span.start.line(), span.start.col() + 1));
                stack.push(if is_seq { Frame::Seq(Vec::new(), p) } else { Frame::Map(Map::new(), p, None) });
                continue;
            }
            Event::SequenceEnd | Event::MappingEnd => match stack.pop() {
                Some(Frame::Seq(v, _)) => Value::Array(v),
                Some(Frame::Map(m, _, _)) => Value::Object(m),
                None => unreachable!(),
            },
        };
        match stack.last_mut() {
            Some(Frame::Seq(v, _)) => v.push(value),
            Some(Frame::Map(m, _, key)) => {
                m.insert(key.take().unwrap(), value);
            }
            None => root = Some(value),
        }
    }
    Ok((root.unwrap_or(Value::Null), pos))
}

/// Escape a JSON pointer token (RFC 6901).
pub fn escape(k: &str) -> String {
    k.replace('~', "~0").replace('/', "~1")
}

/// The core-schema type a tag names.
fn core_tag(handle: &str, suffix: &str) -> Result<&'static str, String> {
    let name = match handle {
        "!!" => suffix,
        "tag:yaml.org,2002:" => suffix,
        "" | "!" => suffix.strip_prefix("tag:yaml.org,2002:").unwrap_or("?"),
        _ => "?",
    };
    Ok(match name {
        "str" => "str",
        "int" => "int",
        "float" => "float",
        "bool" => "bool",
        "null" => "null",
        "map" => "map",
        "seq" => "seq",
        _ => return Err(format!("YAML tag {handle}{suffix} is not allowed")),
    })
}

/// A scalar's value under the core schema (YAML 1.2 §10.3).
fn resolve(s: &str, style: ScalarStyle, tag: Option<&str>) -> Result<Value, String> {
    let plain = style == ScalarStyle::Plain;
    let as_null = || matches!(s, "" | "~" | "null" | "Null" | "NULL");
    let as_bool = || match s {
        "true" | "True" | "TRUE" => Some(true),
        "false" | "False" | "FALSE" => Some(false),
        _ => None,
    };
    match tag {
        Some("str") => return Ok(Value::String(s.into())),
        Some("null") => return if as_null() { Ok(Value::Null) } else { Err(format!("{s:?} is not a null")) },
        Some("bool") => return as_bool().map(Value::Bool).ok_or_else(|| format!("{s:?} is not a bool")),
        Some("int") => return int(s).ok_or_else(|| format!("{s:?} is not an integer"))?,
        Some("float") => return float(s).ok_or_else(|| format!("{s:?} is not a float"))?,
        Some(t) => return Err(format!("tag !!{t} on a scalar")),
        None if !plain => return Ok(Value::String(s.into())),
        None => {}
    }
    if as_null() {
        return Ok(Value::Null);
    }
    if let Some(b) = as_bool() {
        return Ok(Value::Bool(b));
    }
    if let Some(v) = int(s) {
        return v;
    }
    if let Some(v) = float(s) {
        return v;
    }
    Ok(Value::String(s.into()))
}

/// `[-+]?[0-9]+`, `0o[0-7]+` or `0x[0-9a-fA-F]+`.
fn int(s: &str) -> Option<Result<Value, String>> {
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let (radix, body) = if let Some(r) = s.strip_prefix("0o") {
        (8, r)
    } else if let Some(r) = s.strip_prefix("0x") {
        (16, r)
    } else {
        (10, digits)
    };
    if body.is_empty() || !body.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    let neg = neg && radix == 10;
    let out = match u64::from_str_radix(body, radix) {
        Ok(u) if !neg => Ok(Value::Number(u.into())),
        Ok(u) if u <= i64::MAX as u64 + 1 => Ok(Value::Number((-(u as i128) as i64).into())),
        _ => Err(format!("integer {s} is out of range")),
    };
    Some(out)
}

/// `[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?`, infinities and NaN (rejected:
/// analysis documents have no use for them, and JSON can't hold them).
fn float(s: &str) -> Option<Result<Value, String>> {
    let body = s.strip_prefix(['-', '+']).unwrap_or(s);
    if matches!(body, ".inf" | ".Inf" | ".INF") || matches!(s, ".nan" | ".NaN" | ".NAN") {
        return Some(Err(format!("{s} is not a finite number")));
    }
    let (mant, exp) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let mant_ok = match mant.split_once('.') {
        Some((a, b)) => (!a.is_empty() || !b.is_empty()) && a.bytes().all(|c| c.is_ascii_digit()) && b.bytes().all(|c| c.is_ascii_digit()),
        None => !mant.is_empty() && mant.bytes().all(|c| c.is_ascii_digit()),
    };
    let exp_ok = exp.is_none_or(|e| {
        let d = e.strip_prefix(['-', '+']).unwrap_or(e);
        !d.is_empty() && d.bytes().all(|c| c.is_ascii_digit())
    });
    if !mant_ok || !exp_ok || mant == "." {
        return None;
    }
    let f: f64 = s.parse().ok()?;
    Some(Number::from_f64(f).map(Value::Number).ok_or_else(|| format!("{s} is not a finite number")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn core_schema() {
        let (v, pos) = parse("a: yes\nb: 012\nc: 1.5e3\nd: ~\ne: '1'\nf: [true, False, 0x1f, 0o17, -3, .5]\ng: |\n  x\n  y\n").unwrap();
        assert_eq!(v, json!({"a": "yes", "b": 12, "c": 1500.0, "d": null, "e": "1", "f": [true, false, 31, 15, -3, 0.5], "g": "x\ny\n"}));
        assert_eq!(pos["/b"], (2, 4));
        assert_eq!(pos["/f/2"], (6, 18));
    }

    #[test]
    fn rejects() {
        for (doc, msg) in [
            ("a: &x 1\nb: *x\n", "anchors"),
            ("a: 1\n---\nb: 2\n", "one YAML document"),
            ("a: !foo 1\n", "tag"),
            ("a: 1\na: 2\n", "duplicate key"),
            ("a: .nan\n", "finite"),
            ("? [1]\n: 2\n", "scalars"),
        ] {
            let e = parse(doc).unwrap_err().to_string();
            assert!(e.contains(msg), "{doc:?}: {e}");
        }
        assert_eq!(parse("a: !!str 12\n").unwrap().0, json!({"a": "12"}));
    }
}
