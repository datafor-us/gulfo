//! RFC 8785 canonical JSON (JCS), used for fingerprints (SPEC §3.6).

use serde_json::Value;

use crate::error::{Result, bail};

/// The canonical JSON text of `v`. Integers beyond ±2^53 are an error, since JCS writes
/// every number as a double.
pub fn canonical(v: &Value) -> Result<String> {
    let mut out = String::new();
    write(v, &mut out)?;
    Ok(out)
}

fn write(v: &Value, out: &mut String) -> Result<()> {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i.unsigned_abs() > 1 << 53 {
                    bail!("integer {i} is not exactly representable in canonical JSON");
                }
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                if u > 1 << 53 {
                    bail!("integer {u} is not exactly representable in canonical JSON");
                }
                out.push_str(&u.to_string());
            } else {
                out.push_str(&number(n.as_f64().unwrap_or(f64::NAN))?);
            }
        }
        Value::String(s) => string(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(x, out)?;
            }
            out.push(']');
        }
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                string(k, out);
                out.push(':');
                write(&m[k], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// ECMAScript Number::toString of a finite double (RFC 8785 §3.2.2.3).
pub fn number(v: f64) -> Result<String> {
    if !v.is_finite() {
        bail!("non-finite number in canonical JSON");
    }
    if v == 0.0 {
        return Ok("0".into()); // also -0
    }
    // `{:e}` gives the shortest digits that round-trip, as ECMAScript does
    let s = format!("{:e}", v.abs());
    let (mant, exp) = s.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let digits = digits.trim_end_matches('0');
    let k = digits.len() as i32;
    let n = exp + 1; // position of the decimal point
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let frac = if k > 1 { format!(".{}", &digits[1..]) } else { String::new() };
        format!("{}{frac}e{}{}", &digits[..1], if e >= 0 { "+" } else { "-" }, e.abs())
    };
    Ok(if v < 0.0 { format!("-{body}") } else { body })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        for (v, s) in [
            (1.0, "1"),
            (-0.0, "0"),
            (0.5, "0.5"),
            (30.0, "30"),
            (1e21, "1e+21"),
            (1e20, "100000000000000000000"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (123.456, "123.456"),
            (-3300000.0, "-3300000"),
            (5000.000005000001, "5000.000005000001"),
            (1.5e-10, "1.5e-10"),
        ] {
            assert_eq!(number(v).unwrap(), s, "{v}");
        }
    }

    #[test]
    fn keys_by_utf16() {
        let v: Value = serde_json::from_str(r#"{"b":1,"a":[true,null,"x\n"],"é":2,"😀":3,"｡":4}"#).unwrap();
        assert_eq!(canonical(&v).unwrap(), "{\"a\":[true,null,\"x\\n\"],\"b\":1,\"é\":2,\"😀\":3,\"｡\":4}");
    }

    /// The vectors of SPEC §3.6.
    #[test]
    fn spec_vectors() {
        let v: Value = serde_json::from_str("[1e21, 1e-7, -0.0, 0.1, 500000.0]").unwrap();
        assert_eq!(canonical(&v).unwrap(), "[1e+21,1e-7,0,0.1,500000]");
        let v: Value = serde_json::from_str(r#"{"\ufb00": 1, "\ud83d\ude00": 2, "\u00e9": 3}"#).unwrap();
        assert_eq!(canonical(&v).unwrap(), "{\"é\":3,\"😀\":2,\"ﬀ\":1}");
        let v = Value::String("a\u{1f}\u{7f}/é\"\\".into());
        assert_eq!(canonical(&v).unwrap(), "\"a\\u001f\u{7f}/é\\\"\\\\\"");
        assert!(canonical(&serde_json::json!(9007199254740993u64)).is_err());
        assert_eq!(canonical(&serde_json::json!(-9007199254740992i64)).unwrap(), "-9007199254740992");
    }
}
