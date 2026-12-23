//! Analysis documents (ANALYSIS §1–§4, §7, §8): decoding with strict key and type checks,
//! the canonical form and the pipeline hash.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::error::Result;
use crate::jcs;

use super::err;
use super::expr::{KEYWORDS, normalize};
use super::yaml::{Positions, escape};

/// Names an input or step can't have.
const RESERVED: [&str; 4] = ["value", "catalog", "axis", "cell"];

/// Largest document accepted.
pub const MAX_BYTES: usize = 16 << 20;

#[derive(Clone, Debug, PartialEq)]
pub enum ParamType {
    Int,
    Float,
    String,
    Bool,
    Value,
    /// Several distinct values of a catalog column or axis, as a list.
    Values,
    Dimension,
    Array,
    Dataset,
}

impl ParamType {
    pub fn name(&self) -> &'static str {
        match self {
            ParamType::Int => "int",
            ParamType::Float => "float",
            ParamType::String => "string",
            ParamType::Bool => "bool",
            ParamType::Value => "value",
            ParamType::Values => "values",
            ParamType::Dimension => "dimension",
            ParamType::Array => "array",
            ParamType::Dataset => "dataset",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParamDecl {
    pub ty: ParamType,
    pub default: Option<Value>,
    pub min: Option<Value>,
    pub max: Option<Value>,
    pub choices: Option<Vec<Value>>,
    pub of: Option<String>,
    pub match_: Option<Value>,
    /// For `array` parameters: whether the array must have (`true`) or lack (`false`)
    /// `categories`, i.e. be categorical or hold quantities.
    pub categorical: Option<bool>,
    /// For `value` parameters: another `value` parameter of the same column or axis that
    /// this one's value must be greater than (ANALYSIS §8.1).
    pub after: Option<String>,
    /// A label and an explanation for clients; not part of the canonical form.
    pub title: Option<String>,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SelVal {
    Scalar(Value),
    List(Vec<Value>),
    Range(Option<Value>, Option<Value>),
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct SelectSpec {
    pub of: Option<String>,
    pub keys: Vec<(String, SelVal)>,
    pub where_: Option<String>,
    /// Cell indexes (irregular grids).
    pub cells: Option<Vec<u64>>,
    /// Half-open `[[y0, y1], [x0, x1]]` windows (regular grids).
    pub windows: Option<Vec<[[u64; 2]; 2]>>,
    pub bbox: Option<[f64; 4]>,
}

impl SelectSpec {
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.where_.is_none() && self.cells.is_none() && self.windows.is_none() && self.bbox.is_none()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct InputSpec {
    pub dataset: Option<String>,
    pub href: Option<String>,
    pub array: Option<String>,
    pub select: Option<SelectSpec>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Align {
    pub on: Option<Vec<String>>,
    pub drop: Vec<String>,
    pub cross: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Calc {
    pub lets: Vec<(String, String)>,
    pub expr: String,
    pub align: Align,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CastSpec {
    pub of: Option<String>,
    pub dtype: String,
    pub fill: Option<Value>,
    pub saturate: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Bin {
    pub name: String,
    pub key: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Weight {
    /// A catalog column (entries) or an expression over axis values (axes).
    Text(String),
    /// A weight per value of a catalog column.
    Map(String, Vec<(String, f64)>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReduceSpec {
    pub of: Option<String>,
    pub over: Option<Vec<String>>,
    pub by: Option<Vec<String>>,
    pub axis: Option<String>,
    /// A catalog column or an axis, whichever it names: `over: [it]` or `axis: it`.
    pub dimension: Option<String>,
    pub to: Vec<Bin>,
    pub aggregate: String,
    pub weight: Option<Weight>,
    pub min_count: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectSpec {
    pub of: Option<String>,
    pub to: String,
    pub method: String,
    pub crosswalk: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Select(SelectSpec),
    Calculate(Calc),
    Mask(Calc),
    Cast(CastSpec),
    Reduce(ReduceSpec),
    Project(ProjectSpec),
}

impl Op {
    pub fn name(&self) -> &'static str {
        match self {
            Op::Select(_) => "select",
            Op::Calculate(_) => "calculate",
            Op::Mask(_) => "mask",
            Op::Cast(_) => "cast",
            Op::Reduce(_) => "reduce",
            Op::Project(_) => "project",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub op: Op,
    pub as_: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct OutputSpec {
    pub from: Option<String>,
    pub dtype: Option<String>,
    pub fill: Option<Value>,
    pub saturate: bool,
    pub overview: Option<String>,
    pub decimals: Option<i64>,
    pub attrs: Option<Map<String, Value>>,
    pub chunks: Option<Vec<u64>>,
}

/// A decoded analysis document.
#[derive(Clone, Debug)]
pub struct Document {
    pub version: u64,
    pub title: Option<String>,
    pub description: Option<String>,
    /// A dimension tool's longer name for clients, e.g. `Difference: A − B` (ANALYSIS §8.4).
    pub label: Option<String>,
    pub attrs: Map<String, Value>,
    pub listed: bool,
    pub params: Vec<(String, ParamDecl)>,
    pub for_each: Vec<(String, Value)>,
    pub id: Option<String>,
    pub inputs: Vec<(String, InputSpec)>,
    pub steps: Vec<Step>,
    pub outputs: Vec<(String, OutputSpec)>,
    /// Positions of values by JSON pointer (YAML documents only).
    pub positions: Positions,
}

/// Parse an analysis document: YAML (a superset of JSON) or, with `json`, strict JSON.
pub fn parse(text: &str, json: bool) -> Result<Document> {
    if text.len() > MAX_BYTES {
        return Err(err(format!("an analysis document may be at most {MAX_BYTES} bytes")));
    }
    let (v, pos) = if json {
        (serde_json::from_str::<Value>(text).map_err(|e| err(format!("bad JSON: {e}")))?, Positions::new())
    } else {
        super::yaml::parse(text)?
    };
    decode(&v, pos)
}

struct D<'a> {
    pos: &'a Positions,
}

/// An object being decoded: keys are taken one by one, and any left over are an error.
struct Obj<'a> {
    map: &'a Map<String, Value>,
    path: String,
    taken: Vec<&'static str>,
}

impl D<'_> {
    /// Where a pointer is, for messages.
    fn at(&self, path: &str) -> String {
        match self.pos.get(path) {
            Some((l, c)) => format!("line {l}, column {c} ({})", show(path)),
            None => show(path),
        }
    }

    fn fail(&self, path: &str, m: impl std::fmt::Display) -> crate::Error {
        err(format!("{}: {m}", self.at(path)))
    }

    fn obj<'v>(&self, v: &'v Value, path: &str) -> Result<Obj<'v>> {
        match v {
            Value::Object(m) => Ok(Obj { map: m, path: path.into(), taken: vec![] }),
            _ => Err(self.fail(path, format!("expected an object, not {}", kind(v)))),
        }
    }

    fn done(&self, o: Obj) -> Result<()> {
        for k in o.map.keys() {
            if !o.taken.contains(&k.as_str()) {
                let p = format!("{}/{}", o.path, escape(k));
                let at = self
                    .pos
                    .get(&format!("{p}#key"))
                    .map(|(l, c)| format!("line {l}, column {c} ({})", show(&p)))
                    .unwrap_or_else(|| show(&p));
                return Err(err(format!("{at}: unknown key {k:?}")));
            }
        }
        Ok(())
    }

    fn string(&self, v: &Value, path: &str) -> Result<String> {
        v.as_str().map(String::from).ok_or_else(|| self.fail(path, format!("expected a string, not {}", kind(v))))
    }

    fn strings(&self, v: &Value, path: &str) -> Result<Vec<String>> {
        let Value::Array(a) = v else { return Err(self.fail(path, format!("expected a list of strings, not {}", kind(v)))) };
        a.iter().enumerate().map(|(i, x)| self.string(x, &format!("{path}/{i}"))).collect()
    }

    fn bool(&self, v: &Value, path: &str) -> Result<bool> {
        v.as_bool().ok_or_else(|| self.fail(path, format!("expected true or false, not {}", kind(v))))
    }

    fn uint(&self, v: &Value, path: &str) -> Result<u64> {
        v.as_u64().ok_or_else(|| self.fail(path, format!("expected a non-negative integer, not {}", kind(v))))
    }

    fn name(&self, v: &Value, path: &str, what: &str) -> Result<String> {
        let s = self.string(v, path)?;
        check_name(&s, what).map_err(|m| self.fail(path, m))?;
        Ok(s)
    }
}

impl<'a> Obj<'a> {
    fn get(&mut self, k: &'static str) -> Option<(&'a Value, String)> {
        let v = self.map.get(k)?;
        self.taken.push(k);
        Some((v, format!("{}/{}", self.path, escape(k))))
    }
}

/// Check an input or step name (ANALYSIS §2).
pub fn check_name(s: &str, what: &str) -> std::result::Result<(), String> {
    let ok =
        s.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !ok {
        return Err(format!("{what} {s:?} must match [A-Za-z_][A-Za-z0-9_]*"));
    }
    if KEYWORDS.contains(&s) || RESERVED.contains(&s) {
        return Err(format!("{what} {s:?} is a reserved word"));
    }
    Ok(())
}

fn show(path: &str) -> String {
    if path.is_empty() { "the document".into() } else { path.to_string() }
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a bool",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}

fn decode(v: &Value, pos: Positions) -> Result<Document> {
    let d = D { pos: &pos };
    let mut o = d.obj(v, "")?;
    let version = match o.get("gulfo_analysis") {
        Some((v, p)) => d.uint(v, &p)?,
        None => return Err(err("missing key \"gulfo_analysis\"")),
    };
    if version != 1 {
        return Err(err(format!("gulfo_analysis {version} is not supported (this reader supports 1)")));
    }
    let title = o.get("title").map(|(v, p)| d.string(v, &p)).transpose()?;
    let description = o.get("description").map(|(v, p)| d.string(v, &p)).transpose()?;
    let label = o.get("label").map(|(v, p)| d.string(v, &p)).transpose()?;
    let attrs = match o.get("attrs") {
        Some((Value::Object(m), _)) => m.clone(),
        Some((v, p)) => return Err(d.fail(&p, format!("expected an object, not {}", kind(v)))),
        None => Map::new(),
    };
    let listed = o.get("listed").map(|(v, p)| d.bool(v, &p)).transpose()?.unwrap_or(true);
    let mut params = Vec::new();
    if let Some((v, p)) = o.get("params") {
        let po = d.obj(v, &p)?;
        for (k, v) in po.map {
            let pp = format!("{p}/{}", escape(k));
            check_name(k, "parameter").map_err(|m| d.fail(&pp, m))?;
            params.push((k.clone(), param_decl(&d, v, &pp)?));
        }
        // `after` names another value parameter of the same column or axis
        for (k, decl) in &params {
            let Some(a) = &decl.after else { continue };
            let at = format!("{p}/{}/after", escape(k));
            match params.iter().find(|(n, _)| n == a) {
                Some((_, b)) if b.ty == ParamType::Value && b.of == decl.of && a != k => {}
                Some(_) => return Err(d.fail(&at, format!("{a:?} is not another value parameter with the same \"of\""))),
                None => return Err(d.fail(&at, format!("no parameter {a:?}"))),
            }
        }
    }
    let mut for_each = Vec::new();
    if let Some((v, p)) = o.get("for_each") {
        let fo = d.obj(v, &p)?;
        if fo.map.is_empty() {
            return Err(d.fail(&p, "for_each needs at least one parameter"));
        }
        for (k, v) in fo.map {
            let pp = format!("{p}/{}", escape(k));
            check_name(k, "parameter").map_err(|m| d.fail(&pp, m))?;
            let mut e = d.obj(v, &pp)?;
            let m = match e.get("match") {
                Some((m @ Value::Object(_), _)) => m.clone(),
                Some((m, mp)) => return Err(d.fail(&mp, format!("expected an object, not {}", kind(m)))),
                None => return Err(d.fail(&pp, "missing key \"match\"")),
            };
            d.done(e)?;
            match params.iter().find(|(n, _)| n == k) {
                Some((_, decl)) if decl.ty != ParamType::Dataset => {
                    return Err(d.fail(&pp, format!("for_each parameter {k:?} is declared with type {}", decl.ty.name())));
                }
                Some(_) => {}
                None => params.push((
                    k.clone(),
                    ParamDecl {
                        ty: ParamType::Dataset,
                        default: None,
                        min: None,
                        max: None,
                        choices: None,
                        of: None,
                        match_: None,
                        categorical: None,
                        after: None,
                        title: None,
                        description: None,
                    },
                )),
            }
            for_each.push((k.clone(), m));
        }
    }
    let id = o.get("id").map(|(v, p)| d.string(v, &p)).transpose()?;
    let mut inputs = Vec::new();
    match o.get("inputs") {
        Some((v, p)) => {
            let io = d.obj(v, &p)?;
            if io.map.is_empty() {
                return Err(d.fail(&p, "an analysis needs at least one input"));
            }
            for (k, v) in io.map {
                let pp = format!("{p}/{}", escape(k));
                check_name(k, "input name").map_err(|m| d.fail(&pp, m))?;
                inputs.push((k.clone(), input(&d, v, &pp)?));
            }
        }
        None => return Err(err("missing key \"inputs\"")),
    }
    let mut steps = Vec::new();
    if let Some((v, p)) = o.get("steps") {
        let Value::Array(a) = v else { return Err(d.fail(&p, format!("expected a list, not {}", kind(v)))) };
        for (i, s) in a.iter().enumerate() {
            steps.push(step(&d, s, &format!("{p}/{i}"))?);
        }
    }
    let mut outputs = Vec::new();
    match o.get("outputs") {
        Some((v, p)) => {
            let oo = d.obj(v, &p)?;
            if oo.map.is_empty() {
                return Err(d.fail(&p, "an analysis needs at least one output"));
            }
            for (k, v) in oo.map {
                let pp = format!("{p}/{}", escape(k));
                if k.is_empty() || k.contains('/') {
                    return Err(d.fail(&pp, format!("bad output name {k:?}")));
                }
                outputs.push((k.clone(), output(&d, v, &pp)?));
            }
        }
        None => return Err(err("missing key \"outputs\"")),
    }
    d.done(o)?;
    // names are unique across inputs and steps
    let mut seen: Vec<&str> = inputs.iter().map(|(n, _)| n.as_str()).collect();
    for (i, s) in steps.iter().enumerate() {
        if let Some(a) = &s.as_ {
            if seen.contains(&a.as_str()) {
                return Err(d.fail(&format!("/steps/{i}/as"), format!("name {a:?} is already used")));
            }
            seen.push(a);
        }
    }
    let unnamed = outputs.iter().filter(|(_, o)| o.from.is_none()).count();
    if unnamed > 1 {
        return Err(err("only one output may leave out \"from\""));
    }
    Ok(Document { version, title, description, label, attrs, listed, params, for_each, id, inputs, steps, outputs, positions: pos })
}

fn param_decl(d: &D, v: &Value, path: &str) -> Result<ParamDecl> {
    let mut o = d.obj(v, path)?;
    let ty = match o.get("type") {
        Some((v, p)) => match d.string(v, &p)?.as_str() {
            "int" => ParamType::Int,
            "float" => ParamType::Float,
            "string" => ParamType::String,
            "bool" => ParamType::Bool,
            "value" => ParamType::Value,
            "values" => ParamType::Values,
            "dimension" => ParamType::Dimension,
            "array" => ParamType::Array,
            "dataset" => ParamType::Dataset,
            t => return Err(d.fail(&p, format!("unknown parameter type {t:?}"))),
        },
        None => return Err(d.fail(path, "missing key \"type\"")),
    };
    let literal = matches!(ty, ParamType::Int | ParamType::Float | ParamType::String | ParamType::Bool);
    let default = o.get("default").map(|(v, _)| v.clone());
    let (min, max, choices) = if literal || matches!(ty, ParamType::Value | ParamType::Values) {
        let min = o.get("min").map(|(v, _)| v.clone());
        let max = o.get("max").map(|(v, _)| v.clone());
        let choices = match o.get("choices") {
            Some((Value::Array(a), _)) => Some(a.clone()),
            Some((v, p)) => return Err(d.fail(&p, format!("expected a list, not {}", kind(v)))),
            None => None,
        };
        (min, max, choices)
    } else {
        (None, None, None)
    };
    let of = if matches!(ty, ParamType::Value | ParamType::Values | ParamType::Dimension | ParamType::Array) {
        match o.get("of") {
            Some((v, p)) => Some(d.string(v, &p)?),
            None => return Err(d.fail(path, format!("a {} parameter needs \"of\"", ty.name()))),
        }
    } else {
        None
    };
    let match_ = if ty == ParamType::Dataset {
        match o.get("match") {
            Some((m @ Value::Object(_), _)) => Some(m.clone()),
            Some((m, p)) => return Err(d.fail(&p, format!("expected an object, not {}", kind(m)))),
            None => None,
        }
    } else {
        None
    };
    let categorical = match o.get("categorical") {
        Some((Value::Bool(b), _)) if ty == ParamType::Array => Some(*b),
        Some((v, p)) if ty == ParamType::Array => return Err(d.fail(&p, format!("expected true or false, not {}", kind(v)))),
        Some((_, p)) => return Err(d.fail(&p, "only array parameters have \"categorical\"")),
        None => None,
    };
    let after = match o.get("after") {
        Some((v, p)) if ty == ParamType::Value => Some(d.string(v, &p)?),
        Some((_, p)) => return Err(d.fail(&p, "only value parameters have \"after\"")),
        None => None,
    };
    let title = o.get("title").map(|(v, p)| d.string(v, &p)).transpose()?;
    let description = o.get("description").map(|(v, p)| d.string(v, &p)).transpose()?;
    d.done(o)?;
    let decl = ParamDecl { ty, default, min, max, choices, of, match_, categorical, after, title, description };
    if let Some(v) = &decl.default {
        check_literal(&decl, v).map_err(|m| d.fail(&format!("{path}/default"), m))?;
    }
    Ok(decl)
}

/// Check a parameter value against its declaration (types, `min`, `max`, `choices`; for
/// `values`, of each value).
pub fn check_literal(decl: &ParamDecl, v: &Value) -> std::result::Result<(), String> {
    if decl.ty == ParamType::Values {
        let Value::Array(xs) = v else { return Err(format!("expected a list of values, not {}", kind(v))) };
        if xs.is_empty() {
            return Err("expected at least one value".into());
        }
        let one = ParamDecl { ty: ParamType::Value, ..decl.clone() };
        for (i, x) in xs.iter().enumerate() {
            check_literal(&one, x)?;
            if xs[..i].contains(x) {
                return Err(format!("{x} is listed twice"));
            }
        }
        return Ok(());
    }
    let ok = match decl.ty {
        ParamType::Int => v.is_i64() || v.is_u64(),
        ParamType::Float => v.is_number(),
        ParamType::String | ParamType::Dimension | ParamType::Array | ParamType::Dataset => v.is_string(),
        ParamType::Bool => v.is_boolean(),
        ParamType::Value => v.is_string() || v.is_number() || v.is_boolean(),
        ParamType::Values => unreachable!(),
    };
    if !ok {
        return Err(format!("expected a {} value, not {}", decl.ty.name(), kind(v)));
    }
    if let Some(c) = &decl.choices
        && !c.contains(v)
    {
        return Err(format!("{v} is not one of the choices {}", Value::Array(c.clone())));
    }
    let cmp = |a: &Value, b: &Value| -> Option<std::cmp::Ordering> {
        match (a, b) {
            (Value::Number(x), Value::Number(y)) => x.as_f64()?.partial_cmp(&y.as_f64()?),
            (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
            _ => None,
        }
    };
    if let Some(m) = &decl.min
        && cmp(v, m).is_none_or(|o| o.is_lt())
    {
        return Err(format!("{v} is below the minimum {m}"));
    }
    if let Some(m) = &decl.max
        && cmp(v, m).is_none_or(|o| o.is_gt())
    {
        return Err(format!("{v} is above the maximum {m}"));
    }
    Ok(())
}

fn input(d: &D, v: &Value, path: &str) -> Result<InputSpec> {
    if let Value::String(s) = v {
        if !s.starts_with('$') || s.starts_with("${") || s.starts_with("$$") {
            return Err(d.fail(path, "an input is an object, or a string $name naming a dataset parameter"));
        }
        return Ok(InputSpec { dataset: Some(s.clone()), href: None, array: None, select: None });
    }
    let mut o = d.obj(v, path)?;
    let dataset = o.get("dataset").map(|(v, p)| d.string(v, &p)).transpose()?;
    let href = o.get("href").map(|(v, p)| d.string(v, &p)).transpose()?;
    if dataset.is_some() == href.is_some() {
        return Err(d.fail(path, "an input needs exactly one of \"dataset\" and \"href\""));
    }
    let array = o.get("array").map(|(v, p)| d.string(v, &p)).transpose()?;
    let select = o.get("select").map(|(v, p)| select(d, v, &p, false)).transpose()?.filter(|s| !s.is_empty());
    d.done(o)?;
    Ok(InputSpec { dataset, href, array, select })
}

fn select(d: &D, v: &Value, path: &str, allow_of: bool) -> Result<SelectSpec> {
    let o = d.obj(v, path)?;
    let mut s = SelectSpec::default();
    for (k, v) in o.map {
        let p = format!("{path}/{}", escape(k));
        match k.as_str() {
            "of" if allow_of => s.of = Some(d.string(v, &p)?),
            "where" => s.where_ = Some(d.string(v, &p)?),
            "bbox" => {
                let a = v.as_array().filter(|a| a.len() == 4 && a.iter().all(Value::is_number));
                let a = a.ok_or_else(|| d.fail(&p, "bbox is [x0, y0, x1, y1]"))?;
                let f: Vec<f64> = a.iter().map(|x| x.as_f64().unwrap()).collect();
                s.bbox = Some([f[0], f[1], f[2], f[3]]);
            }
            "cells" => cells(d, v, &p, &mut s)?,
            _ => {
                let sv = match v {
                    Value::Array(a) => {
                        for (i, x) in a.iter().enumerate() {
                            scalar(d, x, &format!("{p}/{i}"))?;
                        }
                        SelVal::List(a.clone())
                    }
                    Value::Object(_) => {
                        let mut r = d.obj(v, &p)?;
                        let lo = r.get("min").map(|(v, pp)| scalar(d, v, &pp).map(|_| v.clone())).transpose()?;
                        let hi = r.get("max").map(|(v, pp)| scalar(d, v, &pp).map(|_| v.clone())).transpose()?;
                        d.done(r)?;
                        if lo.is_none() && hi.is_none() {
                            return Err(d.fail(&p, "a range needs \"min\" or \"max\""));
                        }
                        SelVal::Range(lo, hi)
                    }
                    _ => {
                        scalar(d, v, &p)?;
                        SelVal::Scalar(v.clone())
                    }
                };
                s.keys.push((k.clone(), sv));
            }
        }
    }
    Ok(s)
}

fn cells(d: &D, v: &Value, p: &str, s: &mut SelectSpec) -> Result<()> {
    let bad = || d.fail(p, "cells is a list of cell indexes, or [[y0, y1], [x0, x1]] windows");
    let Value::Array(a) = v else { return Err(bad()) };
    let pair = |v: &Value| -> Option<[u64; 2]> {
        let a = v.as_array().filter(|a| a.len() == 2)?;
        Some([a[0].as_u64()?, a[1].as_u64()?])
    };
    let window = |v: &Value| -> Option<[[u64; 2]; 2]> {
        let a = v.as_array().filter(|a| a.len() == 2)?;
        Some([pair(&a[0])?, pair(&a[1])?])
    };
    if a.iter().all(Value::is_u64) {
        s.cells = Some(a.iter().map(|x| x.as_u64().unwrap()).collect());
    } else if let Some(w) = window(v) {
        s.windows = Some(vec![w]);
    } else {
        s.windows = Some(a.iter().map(window).collect::<Option<_>>().ok_or_else(bad)?);
    }
    Ok(())
}

fn scalar(d: &D, v: &Value, p: &str) -> Result<()> {
    match v {
        Value::String(_) | Value::Number(_) | Value::Bool(_) => Ok(()),
        _ => Err(d.fail(p, format!("expected a string, number or bool, not {}", kind(v)))),
    }
}

fn calc(d: &D, v: &Value, p: &str, mask: bool) -> Result<Calc> {
    if let Value::String(s) = v {
        return Ok(Calc { lets: vec![], expr: s.clone(), align: Align::default() });
    }
    let mut o = d.obj(v, p)?;
    let mut lets = Vec::new();
    if !mask && let Some((lv, lp)) = o.get("let") {
        let lo = d.obj(lv, &lp)?;
        for (k, v) in lo.map {
            let pp = format!("{lp}/{}", escape(k));
            check_name(k, "let name").map_err(|m| d.fail(&pp, m))?;
            lets.push((k.clone(), d.string(v, &pp)?));
        }
    }
    let expr = match o.get(if mask { "condition" } else { "expr" }) {
        Some((v, pp)) => d.string(v, &pp)?,
        None => return Err(d.fail(p, if mask { "missing key \"condition\"" } else { "missing key \"expr\"" })),
    };
    let mut align = Align::default();
    if let Some((av, ap)) = o.get("align") {
        let mut a = d.obj(av, &ap)?;
        align.on = a.get("on").map(|(v, pp)| d.strings(v, &pp)).transpose()?;
        align.drop = a.get("drop").map(|(v, pp)| d.strings(v, &pp)).transpose()?.unwrap_or_default();
        align.cross = a.get("cross").map(|(v, pp)| d.bool(v, &pp)).transpose()?.unwrap_or(false);
        d.done(a)?;
        if !align.drop.is_empty() && align.on.is_none() {
            return Err(d.fail(&ap, "\"drop\" needs \"on\""));
        }
    }
    d.done(o)?;
    Ok(Calc { lets, expr, align })
}

fn step(d: &D, v: &Value, path: &str) -> Result<Step> {
    let mut o = d.obj(v, path)?;
    let as_ = o.get("as").map(|(v, p)| d.name(v, &p, "step name")).transpose()?;
    let ops: Vec<&String> = o.map.keys().filter(|k| *k != "as").collect();
    if ops.len() != 1 {
        return Err(d.fail(path, format!("a step has exactly one operation, not {}", ops.len())));
    }
    let name = ops[0].as_str();
    let (v, p) = (&o.map[name], format!("{path}/{}", escape(name)));
    let op = match name {
        "select" => {
            o.taken.push("select");
            Op::Select(select(d, v, &p, true)?)
        }
        "calculate" => {
            o.taken.push("calculate");
            Op::Calculate(calc(d, v, &p, false)?)
        }
        "mask" => {
            o.taken.push("mask");
            Op::Mask(calc(d, v, &p, true)?)
        }
        "cast" => {
            o.taken.push("cast");
            Op::Cast(match v {
                Value::String(s) => CastSpec { of: None, dtype: s.clone(), fill: None, saturate: false },
                _ => {
                    let mut c = d.obj(v, &p)?;
                    let of = c.get("of").map(|(v, pp)| d.string(v, &pp)).transpose()?;
                    let dtype = match c.get("dtype") {
                        Some((v, pp)) => d.string(v, &pp)?,
                        None => return Err(d.fail(&p, "missing key \"dtype\"")),
                    };
                    let fill = c.get("fill").map(|(v, pp)| fill(d, v, &pp)).transpose()?;
                    let saturate = c.get("saturate").map(|(v, pp)| d.bool(v, &pp)).transpose()?.unwrap_or(false);
                    d.done(c)?;
                    CastSpec { of, dtype, fill, saturate }
                }
            })
        }
        "reduce" => {
            o.taken.push("reduce");
            Op::Reduce(reduce(d, v, &p)?)
        }
        "project" => {
            o.taken.push("project");
            let mut c = d.obj(v, &p)?;
            let of = c.get("of").map(|(v, pp)| d.string(v, &pp)).transpose()?;
            let to = match c.get("to") {
                Some((v, pp)) => d.string(v, &pp)?,
                None => return Err(d.fail(&p, "missing key \"to\"")),
            };
            let method = match c.get("method") {
                Some((v, pp)) => d.string(v, &pp)?,
                None => return Err(d.fail(&p, "missing key \"method\"")),
            };
            let crosswalk = c.get("crosswalk").map(|(v, pp)| d.string(v, &pp)).transpose()?;
            d.done(c)?;
            Op::Project(ProjectSpec { of, to, method, crosswalk })
        }
        "concat" | "assign" | "stack" | "unstack" => return Err(d.fail(&p, format!("operation {name:?} is not supported by this reader"))),
        _ => return Err(d.fail(&p, format!("unknown operation {name:?}"))),
    };
    d.done(o)?;
    Ok(Step { op, as_ })
}

fn fill(d: &D, v: &Value, p: &str) -> Result<Value> {
    match v {
        Value::Number(_) | Value::Bool(_) => Ok(v.clone()),
        Value::String(s) if matches!(s.as_str(), "NaN" | "Infinity" | "-Infinity") => Ok(v.clone()),
        _ => Err(d.fail(p, format!("a fill value is a number, a bool, or \"NaN\", not {}", kind(v)))),
    }
}

fn reduce(d: &D, v: &Value, p: &str) -> Result<ReduceSpec> {
    let mut o = d.obj(v, p)?;
    let of = o.get("of").map(|(v, pp)| d.string(v, &pp)).transpose()?;
    let over = o.get("over").map(|(v, pp)| d.strings(v, &pp)).transpose()?;
    let by = o.get("by").map(|(v, pp)| d.strings(v, &pp)).transpose()?;
    let axis = o.get("axis").map(|(v, pp)| d.string(v, &pp)).transpose()?;
    let dimension = o.get("dimension").map(|(v, pp)| d.string(v, &pp)).transpose()?;
    let n = over.is_some() as u8 + by.is_some() as u8 + axis.is_some() as u8 + dimension.is_some() as u8;
    if n != 1 {
        return Err(d.fail(p, "reduce needs exactly one of \"over\", \"by\", \"axis\" and \"dimension\""));
    }
    let mut to = Vec::new();
    if let Some((tv, tp)) = o.get("to") {
        if axis.is_none() {
            return Err(d.fail(&tp, "\"to\" bins an axis: it needs \"axis\""));
        }
        let items: Vec<(&Value, String)> = match tv {
            Value::Array(a) => a.iter().enumerate().map(|(i, x)| (x, format!("{tp}/{i}"))).collect(),
            _ => vec![(tv, tp.clone())],
        };
        if items.is_empty() {
            return Err(d.fail(&tp, "\"to\" needs at least one bin"));
        }
        for (x, xp) in items {
            let mut b = d.obj(x, &xp)?;
            let name = match b.get("name") {
                Some((v, pp)) => d.string(v, &pp)?,
                None => return Err(d.fail(&xp, "missing key \"name\"")),
            };
            let key = match b.get("key") {
                Some((v, pp)) => d.string(v, &pp)?,
                None => return Err(d.fail(&xp, "missing key \"key\"")),
            };
            d.done(b)?;
            to.push(Bin { name, key });
        }
    }
    let aggregate = match o.get("aggregate") {
        Some((v, pp)) => d.string(v, &pp)?,
        None => return Err(d.fail(p, "missing key \"aggregate\"")),
    };
    let weight = match o.get("weight") {
        None => None,
        Some((Value::String(s), _)) => Some(Weight::Text(s.clone())),
        Some((wv, wp)) => {
            if axis.is_some() {
                return Err(d.fail(&wp, "along an axis, a weight is an expression"));
            }
            let w = d.obj(wv, &wp)?;
            if w.map.len() != 1 {
                return Err(d.fail(&wp, "a weight map has one catalog column"));
            }
            let (col, m) = w.map.iter().next().unwrap();
            let mp = format!("{wp}/{}", escape(col));
            let mo = d.obj(m, &mp)?;
            let mut vals = Vec::new();
            for (k, x) in mo.map {
                let xp = format!("{mp}/{}", escape(k));
                let f = x.as_f64().ok_or_else(|| d.fail(&xp, format!("expected a number, not {}", kind(x))))?;
                vals.push((k.clone(), f));
            }
            Some(Weight::Map(col.clone(), vals))
        }
    };
    let min_count = o.get("min_count").map(|(v, pp)| d.uint(v, &pp)).transpose()?;
    d.done(o)?;
    Ok(ReduceSpec { of, over, by, axis, dimension, to, aggregate, weight, min_count })
}

fn output(d: &D, v: &Value, p: &str) -> Result<OutputSpec> {
    let mut o = d.obj(v, p)?;
    let mut s = OutputSpec { from: o.get("from").map(|(v, pp)| d.string(v, &pp)).transpose()?, ..Default::default() };
    s.dtype = o.get("dtype").map(|(v, pp)| d.string(v, &pp)).transpose()?;
    s.fill = o.get("fill").map(|(v, pp)| fill(d, v, &pp)).transpose()?;
    s.saturate = o.get("saturate").map(|(v, pp)| d.bool(v, &pp)).transpose()?.unwrap_or(false);
    s.overview = o.get("overview").map(|(v, pp)| d.string(v, &pp)).transpose()?;
    s.decimals = match o.get("decimals") {
        Some((v, pp)) => Some(v.as_i64().ok_or_else(|| d.fail(&pp, format!("expected an integer, not {}", kind(v))))?),
        None => None,
    };
    s.attrs = match o.get("attrs") {
        Some((Value::Object(m), _)) => Some(m.clone()),
        Some((v, pp)) => return Err(d.fail(&pp, format!("expected an object, not {}", kind(v)))),
        None => None,
    };
    s.chunks = match o.get("chunks") {
        Some((Value::Array(a), pp)) => Some(a.iter().enumerate().map(|(i, x)| d.uint(x, &format!("{pp}/{i}"))).collect::<Result<_>>()?),
        Some((v, pp)) => return Err(d.fail(&pp, format!("expected a list, not {}", kind(v)))),
        None => None,
    };
    if (s.fill.is_some() || s.saturate) && s.dtype.is_none() {
        return Err(d.fail(p, "\"fill\" and \"saturate\" need \"dtype\""));
    }
    d.done(o)?;
    Ok(s)
}

// ---------------------------------------------------------------------------------------
// canonical form
// ---------------------------------------------------------------------------------------

fn opt(m: &mut Map<String, Value>, k: &str, v: Option<Value>) {
    if let Some(v) = v {
        m.insert(k.into(), v);
    }
}

fn select_json(s: &SelectSpec) -> Value {
    let mut m = Map::new();
    opt(&mut m, "of", s.of.clone().map(Value::from));
    for (k, v) in &s.keys {
        let j = match v {
            SelVal::Scalar(x) => x.clone(),
            SelVal::List(x) => Value::Array(x.clone()),
            SelVal::Range(lo, hi) => {
                let mut r = Map::new();
                opt(&mut r, "min", lo.clone());
                opt(&mut r, "max", hi.clone());
                Value::Object(r)
            }
        };
        m.insert(k.clone(), j);
    }
    opt(&mut m, "where", s.where_.as_deref().map(|w| normalize(w).into()));
    opt(&mut m, "cells", s.cells.as_ref().map(|c| json!(c)));
    opt(&mut m, "cells", s.windows.as_ref().map(|w| json!(w)));
    opt(&mut m, "bbox", s.bbox.map(|b| json!(b)));
    Value::Object(m)
}

fn calc_json(c: &Calc, expr: String) -> Value {
    let mut m = Map::new();
    if !c.lets.is_empty() {
        m.insert("let".into(), Value::Object(c.lets.iter().map(|(k, v)| (k.clone(), Value::from(normalize(v)))).collect()));
    }
    m.insert("expr".into(), expr.into());
    let mut a = Map::new();
    opt(&mut a, "on", c.align.on.as_ref().map(|v| json!(v)));
    if !c.align.drop.is_empty() {
        a.insert("drop".into(), json!(c.align.drop));
    }
    if c.align.cross {
        a.insert("cross".into(), true.into());
    }
    if !a.is_empty() {
        m.insert("align".into(), Value::Object(a));
    }
    Value::Object(m)
}

impl Document {
    /// The canonical form (ANALYSIS §1.3). `array` gives the array an input resolves to,
    /// when it is known without parameters.
    pub fn canonical(&self, array: &dyn Fn(&str) -> Option<String>) -> Value {
        let mut top = Map::new();
        top.insert("gulfo_analysis".into(), self.version.into());
        if !self.params.is_empty() {
            let mut pm = Map::new();
            for (k, p) in &self.params {
                let mut m = Map::new();
                m.insert("type".into(), p.ty.name().into());
                opt(&mut m, "default", p.default.clone());
                opt(&mut m, "min", p.min.clone());
                opt(&mut m, "max", p.max.clone());
                opt(&mut m, "choices", p.choices.clone().map(Value::Array));
                opt(&mut m, "of", p.of.clone().map(Value::from));
                opt(&mut m, "match", p.match_.clone());
                opt(&mut m, "categorical", p.categorical.map(Value::from));
                opt(&mut m, "after", p.after.clone().map(Value::from));
                pm.insert(k.clone(), Value::Object(m));
            }
            top.insert("params".into(), Value::Object(pm));
        }
        if !self.for_each.is_empty() {
            top.insert("for_each".into(), Value::Object(self.for_each.iter().map(|(k, m)| (k.clone(), json!({"match": m}))).collect()));
        }
        opt(&mut top, "id", self.id.clone().map(Value::from));
        let mut im = Map::new();
        for (k, i) in &self.inputs {
            let mut m = Map::new();
            opt(&mut m, "dataset", i.dataset.clone().map(Value::from));
            opt(&mut m, "href", i.href.clone().map(Value::from));
            opt(&mut m, "array", i.array.clone().or_else(|| array(k)).map(Value::from));
            opt(&mut m, "select", i.select.as_ref().map(select_json));
            im.insert(k.clone(), Value::Object(m));
        }
        top.insert("inputs".into(), Value::Object(im));
        let mut steps = Vec::new();
        for s in &self.steps {
            let (name, body) = match &s.op {
                Op::Select(x) => ("select", select_json(x)),
                Op::Calculate(c) => ("calculate", calc_json(c, normalize(&c.expr))),
                Op::Mask(c) => ("calculate", calc_json(c, format!("where({}, value)", normalize(&c.expr)))),
                Op::Cast(c) => {
                    let mut m = Map::new();
                    opt(&mut m, "of", c.of.clone().map(Value::from));
                    m.insert("dtype".into(), c.dtype.clone().into());
                    opt(&mut m, "fill", c.fill.clone());
                    m.insert("saturate".into(), c.saturate.into());
                    ("cast", Value::Object(m))
                }
                Op::Reduce(r) => {
                    let mut m = Map::new();
                    opt(&mut m, "of", r.of.clone().map(Value::from));
                    opt(&mut m, "over", r.over.as_ref().map(|v| json!(v)));
                    opt(&mut m, "by", r.by.as_ref().map(|v| json!(v)));
                    opt(&mut m, "axis", r.axis.clone().map(Value::from));
                    opt(&mut m, "dimension", r.dimension.clone().map(Value::from));
                    if !r.to.is_empty() {
                        m.insert(
                            "to".into(),
                            Value::Array(r.to.iter().map(|b| json!({"name": b.name, "key": normalize(&b.key)})).collect()),
                        );
                    }
                    m.insert("aggregate".into(), r.aggregate.clone().into());
                    opt(
                        &mut m,
                        "weight",
                        r.weight.as_ref().map(|w| match w {
                            Weight::Text(t) => Value::from(normalize(t)),
                            Weight::Map(c, vals) => json!({c: Value::Object(vals.iter().map(|(k, v)| (k.clone(), json!(v))).collect())}),
                        }),
                    );
                    opt(&mut m, "min_count", r.min_count.map(Value::from));
                    ("reduce", Value::Object(m))
                }
                Op::Project(p) => {
                    let mut m = Map::new();
                    opt(&mut m, "of", p.of.clone().map(Value::from));
                    m.insert("to".into(), p.to.clone().into());
                    m.insert("method".into(), p.method.clone().into());
                    opt(&mut m, "crosswalk", p.crosswalk.clone().map(Value::from));
                    ("project", Value::Object(m))
                }
            };
            let mut m = Map::new();
            m.insert(name.into(), body);
            opt(&mut m, "as", s.as_.clone().map(Value::from));
            steps.push(Value::Object(m));
        }
        top.insert("steps".into(), Value::Array(steps));
        let mut om = Map::new();
        for (k, o) in &self.outputs {
            let mut m = Map::new();
            opt(&mut m, "from", o.from.clone().map(Value::from));
            opt(&mut m, "dtype", o.dtype.clone().map(Value::from));
            opt(&mut m, "fill", o.fill.clone());
            if o.dtype.is_some() {
                m.insert("saturate".into(), o.saturate.into());
            }
            opt(&mut m, "overview", o.overview.clone().map(Value::from));
            opt(&mut m, "decimals", o.decimals.map(Value::from));
            opt(&mut m, "attrs", o.attrs.clone().map(Value::Object));
            opt(&mut m, "chunks", o.chunks.as_ref().map(|c| json!(c)));
            om.insert(k.clone(), Value::Object(m));
        }
        top.insert("outputs".into(), Value::Object(om));
        Value::Object(top)
    }
}

/// `"sha256:"` and the hex SHA-256 of a value's JCS serialization.
pub fn hash(v: &Value) -> Result<String> {
    let s = jcs::canonical(v)?;
    let d = Sha256::digest(s.as_bytes());
    Ok(format!("sha256:{}", d.iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

/// Replace `${path}` in `s` (ANALYSIS §8.2); `$$` is `$`. `lookup` gives a path's value;
/// strings are written as they are, other values as JSON.
pub fn expand(s: &str, lookup: &dyn Fn(&[String]) -> Result<Value>) -> Result<String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let r = &rest[i + 1..];
        if let Some(r) = r.strip_prefix('$') {
            out.push('$');
            rest = r;
        } else if let Some(r) = r.strip_prefix('{') {
            let end = r.find('}').ok_or_else(|| err(format!("unterminated ${{...}} in {s:?}")))?;
            let path: Vec<String> = r[..end].split('.').map(String::from).collect();
            if path.iter().any(|p| p.is_empty()) {
                return Err(err(format!("bad template path {:?} in {s:?}", &r[..end])));
            }
            match lookup(&path)? {
                Value::String(v) => out.push_str(&v),
                v => out.push_str(&v.to_string()),
            }
            rest = &r[end + 1..];
        } else {
            out.push('$');
            rest = r;
        }
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = r#"
gulfo_analysis: 1
title: Probability of land
inputs:
  cover: {dataset: landcover/annual}
steps:
  - calculate: |
      case when cover in (1, 2) then 1.0     -- land
           when cover = 3       then 0.0
      end
  - reduce: {over: [member], aggregate: mean}
  - cast: float32
outputs:
  probability: {attrs: {units: "1"}}
"#;

    #[test]
    fn parse_and_hash() {
        let d = parse(DOC, false).unwrap();
        assert_eq!(d.title.as_deref(), Some("Probability of land"));
        assert_eq!(d.steps.len(), 3);
        let c = d.canonical(&|_| Some("class".into()));
        assert_eq!(c["inputs"]["cover"], json!({"dataset": "landcover/annual", "array": "class"}));
        assert_eq!(c["steps"][0]["calculate"]["expr"], "case when cover in (1, 2) then 1.0 when cover = 3 then 0.0 end");
        assert_eq!(c["steps"][2], json!({"cast": {"dtype": "float32", "saturate": false}}));
        assert!(c.get("title").is_none());
        // the same pipeline written differently hashes the same
        let other = r#"{"gulfo_analysis": 1, "title": "x", "label": "X: y", "inputs": {"cover": {"dataset": "landcover/annual", "array": "class"}},
          "steps": [{"calculate": {"expr": "case when cover in (1, 2) then 1.0 when cover = 3 then 0.0 end"}},
                    {"reduce": {"over": ["member"], "aggregate": "mean"}}, {"cast": {"dtype": "float32"}}],
          "outputs": {"probability": {"attrs": {"units": "1"}}}}"#;
        let o = parse(other, true).unwrap();
        assert_eq!(o.label.as_deref(), Some("X: y"));
        assert_eq!(hash(&c).unwrap(), hash(&o.canonical(&|_| None)).unwrap());
        assert!(hash(&c).unwrap().starts_with("sha256:"));
        // parameter labels don't change the hash
        let p = |extra: &str| {
            let t = format!(
                r#"{{"gulfo_analysis": 1, "params": {{"t": {{"type": "float"{extra}}}}}, "inputs": {{"x": {{"href": "x.gulfo"}}}},
              "steps": [{{"calculate": "x + $t"}}], "outputs": {{"o": {{}}}}}}"#
            );
            let d = parse(&t, true).unwrap();
            (hash(&d.canonical(&|_| None)).unwrap(), d.params[0].1.title.clone())
        };
        let (h1, _) = p("");
        let (h2, t) = p(r#", "title": "Threshold", "description": "Above it, land""#);
        assert_eq!((h1, t.as_deref()), (h2, Some("Threshold")));
    }

    #[test]
    fn errors() {
        for (doc, msg) in [
            ("gulfo_analysis: 2\ninputs: {a: {dataset: x}}\noutputs: {o: {}}", "not supported"),
            (
                "gulfo_analysis: 1\ninputs: {a: {dataset: x}}\noutputs: {o: {}}\nextra: 1",
                "line 4, column 1 (/extra): unknown key \"extra\"",
            ),
            ("gulfo_analysis: 1\ninputs: {a: {dataset: x, href: y}}\noutputs: {o: {}}", "exactly one of"),
            ("gulfo_analysis: 1\ninputs: {value: {dataset: x}}\noutputs: {o: {}}", "reserved"),
            (
                "gulfo_analysis: 1\ninputs: {a: {dataset: 1}}\noutputs: {o: {}}",
                "line 2, column 23 (/inputs/a/dataset): expected a string, not a number",
            ),
            (
                "gulfo_analysis: 1\ninputs: {a: {dataset: x}}\nsteps: [{calculate: a, cast: int8}]\noutputs: {o: {}}",
                "exactly one operation",
            ),
            ("gulfo_analysis: 1\ninputs: {a: {dataset: x}}\nsteps: [{concat: {}}]\noutputs: {o: {}}", "not supported"),
            ("gulfo_analysis: 1\ninputs: {a: {dataset: x}}\nsteps: [{calculate: a, as: a}]\noutputs: {o: {}}", "already used"),
            ("gulfo_analysis: 1\ninputs: {a: {dataset: x}}\noutputs: {o: {}, p: {}}", "only one output"),
            (
                "gulfo_analysis: 1\nparams: {t: {type: float, default: 2, max: 1}}\ninputs: {a: {dataset: x}}\noutputs: {o: {}}",
                "above the maximum",
            ),
            (
                "gulfo_analysis: 1\ninputs: {a: {dataset: x}}\nsteps: [{reduce: {over: [m], axis: y, aggregate: sum}}]\noutputs: {o: {}}",
                "exactly one of",
            ),
        ] {
            let e = parse(doc, false).unwrap_err().to_string();
            assert!(e.contains(msg), "{doc:?}: {e}");
        }
    }

    #[test]
    fn shorthands() {
        let d = parse(
            "gulfo_analysis: 1\nfor_each: {data: {match: {attrs: {v: 1}}}}\nid: x/${data.id}\ninputs: {a: $data}\nsteps:\n  - mask: a > 0\n  - select: {year: {min: 2030}, s: [a, b], cells: [[0, 2], [0, 3]]}\noutputs: {o: {dtype: int8, fill: -1}}",
            false,
        )
        .unwrap();
        assert_eq!(d.params[0].1.ty, ParamType::Dataset);
        let c = d.canonical(&|_| None);
        assert_eq!(c["inputs"]["a"], json!({"dataset": "$data"}));
        assert_eq!(c["steps"][0], json!({"calculate": {"expr": "where(a > 0, value)"}}));
        assert_eq!(c["steps"][1]["select"]["cells"], json!([[[0, 2], [0, 3]]]));
        assert_eq!(c["outputs"]["o"], json!({"dtype": "int8", "fill": -1, "saturate": false}));
        let lookup = |p: &[String]| -> Result<Value> { Ok(json!(p.join("+"))) };
        assert_eq!(expand("a/${data.attrs.x}/$$1", &lookup).unwrap(), "a/data+attrs+x/$1");
    }
}
