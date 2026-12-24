//! Dimension tools: library templates that work along one dimension of whichever dataset is
//! chosen, such as a difference between two years or a spread across scenarios.
//!
//! A template is a tool when its free parameters are one `dataset` parameter, one
//! `dimension` parameter of it, at most one `array` parameter of it, any number of `value`
//! and `values` parameters of that dimension, and literals (int, float, string, bool). A client offers it
//! on each dimension row of the datasets its `dataset` parameter's `match` accepts.

use gulfo::analysis::plan::{matches, value_after};
use serde_json::{Map, Value, json};

use crate::cascade::same;

/// A dimension tool, from its library record.
#[derive(Clone, Debug)]
pub struct Tool {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    /// The template's `label`: a longer name for the tool's row, e.g. `Difference: A − B`.
    pub label: Option<String>,
    /// The names of the dataset, dimension and array parameters.
    pub dataset: String,
    pub dimension: String,
    pub array: Option<String>,
    /// The array parameter's `categorical`: whether the chosen array must have `categories`.
    pub categorical: Option<bool>,
    /// `value` and `values` parameters of the dimension, in declaration order, with their
    /// declarations.
    pub values: Vec<(String, Value)>,
    /// Literal parameters, in declaration order, with their declarations.
    pub literals: Vec<(String, Value)>,
    /// The dataset parameter's `match`, if any.
    pub match_: Option<Value>,
}

impl Tool {
    /// The tool a library record describes, if it is one.
    pub fn parse(rec: &Value) -> Option<Tool> {
        let params = rec.get("params")?.as_object()?;
        let ty = |d: &Value| d.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        let of = |d: &Value| d.get("of").and_then(Value::as_str).unwrap_or("").to_string();
        let of_type = |t: &str| params.iter().filter(|(_, d)| ty(d) == t).collect::<Vec<_>>();
        let [(dataset, ddecl)] = of_type("dataset")[..] else { return None };
        let [(dimension, mdecl)] = of_type("dimension")[..] else { return None };
        if of(mdecl) != *dataset || ddecl.get("default").is_some() {
            return None;
        }
        let arrays = of_type("array");
        if arrays.len() > 1 || arrays.iter().any(|(_, d)| of(d) != *dataset) {
            return None;
        }
        let mut t = Tool {
            id: rec.get("id")?.as_str()?.to_string(),
            title: rec.get("title").or_else(|| rec.get("id")).and_then(Value::as_str).unwrap_or("").to_string(),
            description: rec.get("description").and_then(Value::as_str).map(String::from),
            label: rec.get("label").and_then(Value::as_str).map(String::from),
            dataset: dataset.clone(),
            dimension: dimension.clone(),
            array: arrays.first().map(|(k, _)| (*k).clone()),
            categorical: arrays.first().and_then(|(_, d)| d.get("categorical")).and_then(Value::as_bool),
            values: vec![],
            literals: vec![],
            match_: ddecl.get("match").cloned(),
        };
        for (k, d) in params {
            match ty(d).as_str() {
                "dataset" | "dimension" | "array" => {}
                "value" | "values" if of(d) == format!("{dataset}.{dimension}") => t.values.push((k.clone(), d.clone())),
                "int" | "float" | "string" | "bool" => t.literals.push((k.clone(), d.clone())),
                _ => return None,
            }
        }
        Some(t)
    }

    /// Add the parameters that say what the tool works on.
    pub fn bind(&self, params: &mut Map<String, Value>, dataset: &str, dimension: &str, array: &str) {
        params.insert(self.dataset.clone(), dataset.into());
        params.insert(self.dimension.clone(), dimension.into());
        if let Some(a) = &self.array {
            params.insert(a.clone(), array.into());
        }
    }

    /// Whether the tool applies to the dataset with library record `rec`.
    pub fn applies(&self, rec: &Value) -> bool {
        self.match_.as_ref().is_none_or(|m| matches(m, rec))
    }

    /// Whether the tool takes an array with attrs `attrs` (its `categorical`).
    pub fn takes_array(&self, attrs: &Value) -> bool {
        self.categorical.is_none_or(|want| attrs.get("categories").is_some_and(|c| !c.is_null()) == want)
    }

    /// `{id, title, description?, label?}`, as listed on a dimension row.
    pub fn summary(&self) -> Value {
        let mut v = json!({"id": self.id, "title": self.title});
        for (k, t) in [("description", &self.description), ("label", &self.label)] {
            if let Some(t) = t {
                v[k] = t.clone().into();
            }
        }
        v
    }
}

/// A parameter's display name: its `title`, else its name with a capital first letter.
fn param_name(k: &str, d: &Value) -> String {
    if let Some(t) = d.get("title").and_then(Value::as_str) {
        return t.to_string();
    }
    let mut c = k.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// A parameter choice's `description`, from its declaration.
fn describe(c: &mut Value, d: &Value) {
    if let Some(t) = d.get("description") {
        c["description"] = t.clone();
    }
}

/// The parameter choices of `tool` used on the dimension row `row` (a cascade choice), and the
/// values they select. `requested` holds values asked for, and `default` the dimension's
/// default value. A value parameter takes the requested value, else its declared default,
/// else the row's value for the first one and, for the others, the dimension's default or
/// the first option, preferring ones not taken yet. A `values` parameter takes the requested
/// values that are usable, else its default, else every usable option. A value declared
/// `after` another that doesn't come after it moves the other to the nearest option before it,
/// or, if there is none, itself to the nearest option after the other.
pub fn param_choices(
    tool: &Tool,
    row: &Value,
    requested: &Map<String, Value>,
    default: Option<&Value>,
) -> (Vec<Value>, Map<String, Value>) {
    let opts: Vec<Value> = row["options"].as_array().cloned().unwrap_or_default();
    let usable = |v: &Value| opts.iter().any(|o| same(&o["value"], v) && o["available"] != false);
    let mut choices = Vec::new();
    let mut chosen = Map::new();
    let mut singles = 0;
    for (k, d) in &tool.values {
        if d["type"] == "values" {
            let pick = |v: Option<&Value>| -> Option<Vec<Value>> {
                let xs: Vec<Value> = v?.as_array()?.iter().filter(|x| usable(x) || opts.is_empty()).cloned().collect();
                (!xs.is_empty()).then_some(xs)
            };
            let all: Vec<Value> = opts.iter().filter(|o| o["available"] != false).map(|o| o["value"].clone()).collect();
            let v = Value::Array(pick(requested.get(k)).or_else(|| pick(d.get("default"))).unwrap_or(all));
            let mut c = json!({
                "stage": "param", "key": k, "long_name": param_name(k, d), "dimension": tool.dimension,
                "options": opts, "value": v, "multiple": true,
            });
            describe(&mut c, d);
            choices.push(c);
            chosen.insert(k.clone(), v);
            continue;
        }
        let i = singles;
        singles += 1;
        let taken = |v: &Value| chosen.values().any(|c| same(c, v));
        let fresh: Vec<&Value> = opts.iter().map(|o| &o["value"]).filter(|v| usable(v) && !taken(v)).collect();
        let fallback = if i == 0 { Some(&row["value"]) } else { default.filter(|v| usable(v) && !taken(v)) };
        let v = [requested.get(k), d.get("default"), fallback, fresh.first().copied(), opts.first().map(|o| &o["value"])]
            .into_iter()
            .flatten()
            .find(|v| usable(v) || opts.is_empty())
            .cloned()
            .unwrap_or(Value::Null);
        let mut c = json!({
            "stage": "param", "key": k, "long_name": param_name(k, d), "dimension": tool.dimension,
            "options": opts, "value": v,
        });
        if let Some(s) = row.get("sorted") {
            c["sorted"] = s.clone();
        }
        describe(&mut c, d);
        choices.push(c);
        chosen.insert(k.clone(), v);
    }
    // `after`: a comes after b
    for (k, d) in &tool.values {
        let Some(b) = d.get("after").and_then(Value::as_str) else { continue };
        let (Some(av), Some(bv)) = (chosen.get(k).cloned(), chosen.get(b).cloned()) else { continue };
        if value_after(&av, &bv) {
            continue;
        }
        let vals: Vec<&Value> = opts.iter().filter(|o| o["available"] != false).map(|o| &o["value"]).collect();
        let before = vals.iter().filter(|v| value_after(&av, v)).max_by(|x, y| order(x, y));
        let after = vals.iter().filter(|v| value_after(v, &bv)).min_by(|x, y| order(x, y));
        let (key, v) = match (before, after) {
            (Some(v), _) => (b, (*v).clone()),
            (None, Some(v)) => (k.as_str(), (*v).clone()),
            _ => continue,
        };
        chosen.insert(key.to_string(), v.clone());
        if let Some(c) = choices.iter_mut().find(|c| c["key"] == key) {
            c["value"] = v;
        }
    }
    for (k, d) in &tool.literals {
        let ty = d["type"].as_str().unwrap_or("string");
        let list = d.get("choices").and_then(Value::as_array);
        let ok = |v: &&Value| list.is_none_or(|l| l.iter().any(|x| same(x, v)));
        let zero = match ty {
            "int" | "float" => d.get("min").cloned().unwrap_or(json!(0)),
            "bool" => json!(false),
            _ => json!(""),
        };
        let v = [requested.get(k), d.get("default"), list.and_then(|l| l.first())].into_iter().flatten().find(ok).cloned().unwrap_or(zero);
        let mut c = json!({"stage": "param", "key": k, "long_name": param_name(k, d), "kind": ty, "value": v});
        describe(&mut c, d);
        if let Some(l) = list {
            c["options"] = l.iter().map(|x| json!({"value": x, "label": crate::cascade::display(x), "available": true})).collect();
        }
        for m in ["min", "max"] {
            if let Some(x) = d.get(m) {
                c[m] = x.clone();
            }
        }
        choices.push(c);
        chosen.insert(k.clone(), v);
    }
    (choices, chosen)
}

/// The order `value_after` defines, for picking the nearest value.
fn order(a: &Value, b: &Value) -> std::cmp::Ordering {
    if value_after(a, b) {
        std::cmp::Ordering::Greater
    } else if value_after(b, a) {
        std::cmp::Ordering::Less
    } else {
        std::cmp::Ordering::Equal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff() -> Value {
        json!({"id": "difference", "kind": "analysis", "title": "Difference", "label": "Difference: A − B", "params": {
            "data": {"type": "dataset", "match": {"attrs": {"kind": "model"}}},
            "dim": {"type": "dimension", "of": "data"},
            "arr": {"type": "array", "of": "data"},
            "a": {"type": "value", "of": "data.dim"},
            "b": {"type": "value", "of": "data.dim"},
            "scale": {"type": "float", "default": 1.0, "min": 0.0},
        }})
    }

    #[test]
    fn parse_and_apply() {
        let t = Tool::parse(&diff()).unwrap();
        assert_eq!((t.dataset.as_str(), t.dimension.as_str(), t.array.as_deref()), ("data", "dim", Some("arr")));
        assert_eq!(t.values.iter().map(|v| v.0.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(t.literals.len(), 1);
        assert_eq!(t.summary(), json!({"id": "difference", "title": "Difference", "label": "Difference: A − B"}));
        assert!(t.applies(&json!({"id": "x", "attrs": {"kind": "model", "other": 1}})));
        assert!(!t.applies(&json!({"id": "x", "attrs": {"kind": "obs"}})));
        // not tools: no dimension parameter, a value of something else, a defaulted dataset
        let mut r = diff();
        r["params"].as_object_mut().unwrap().remove("dim");
        assert!(Tool::parse(&r).is_none());
        let mut r = diff();
        r["params"]["a"]["of"] = json!("data.year");
        assert!(Tool::parse(&r).is_none());
        let mut r = diff();
        r["params"]["data"]["default"] = json!("x");
        assert!(Tool::parse(&r).is_none());
        assert!(Tool::parse(&json!({"id": "plain", "params": {}})).is_none());
    }

    #[test]
    fn value_defaults() {
        let t = Tool::parse(&diff()).unwrap();
        let o = |v: i64, a: bool| json!({"value": v, "label": v.to_string(), "available": a});
        let row = json!({"key": "year", "value": 2050, "sorted": true, "options": [o(2029, true), o(2040, false), o(2050, true)]});
        let (ch, v) = param_choices(&t, &row, &Map::new(), Some(&json!(2029)));
        assert_eq!((v["a"].clone(), v["b"].clone(), v["scale"].clone()), (json!(2050), json!(2029), json!(1.0)));
        assert_eq!(ch[0]["long_name"], "A");
        assert_eq!(ch[0]["sorted"], true);
        assert_eq!(ch[2]["kind"], "float");
        // the default is taken by a: b takes the first other option; unavailable requests fall back
        let req = json!({"a": 2029, "b": 2040}).as_object().unwrap().clone();
        let (_, v) = param_choices(&t, &row, &req, Some(&json!(2029)));
        assert_eq!((v["a"].clone(), v["b"].clone()), (json!(2029), json!(2050)));
    }

    #[test]
    fn after_and_values() {
        let mut r = diff();
        r["params"]["a"]["after"] = json!("b");
        r["params"]["s"] = json!({"type": "values", "of": "data.dim"});
        let t = Tool::parse(&r).unwrap();
        assert_eq!(t.values.iter().map(|v| v.0.as_str()).collect::<Vec<_>>(), ["a", "b", "s"]);
        let o = |v: i64, a: bool| json!({"value": v, "label": v.to_string(), "available": a});
        let row = json!({"key": "year", "value": 2040, "options": [o(2029, true), o(2035, false), o(2040, true), o(2050, true)]});
        // b defaults to 2029, before a
        let (ch, v) = param_choices(&t, &row, &Map::new(), None);
        assert_eq!((v["a"].clone(), v["b"].clone()), (json!(2040), json!(2029)));
        // every available value; the choice says it takes several
        assert_eq!(v["s"], json!([2029, 2040, 2050]));
        assert_eq!(ch.iter().find(|c| c["key"] == "s").unwrap()["multiple"], true);
        // b moves to the nearest value before a
        let req = json!({"a": 2050, "b": 2050, "s": [2050, 2035, 2029]}).as_object().unwrap().clone();
        let (ch, v) = param_choices(&t, &row, &req, None);
        assert_eq!((v["a"].clone(), v["b"].clone()), (json!(2050), json!(2040)));
        assert_eq!(ch.iter().find(|c| c["key"] == "b").unwrap()["value"], 2040);
        // unusable values are left out
        assert_eq!(v["s"], json!([2050, 2029]));
        // nothing before a: a moves after b
        let req = json!({"a": 2029, "b": 2040}).as_object().unwrap().clone();
        let (_, v) = param_choices(&t, &row, &req, None);
        assert_eq!((v["a"].clone(), v["b"].clone()), (json!(2050), json!(2040)));
    }
}
