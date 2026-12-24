//! Choosing an entry and axis positions of one array through its catalog columns and axes
//! (SPEC §2.8).

use std::collections::HashSet;

use gulfo::array::Axis;
use gulfo::data::{DType, Data};
use gulfo::library::{cell_json, cmp_json};
use gulfo::table::{ColType, Column, Table, Values};
use serde_json::{Map, Value, json};

/// What a cascade chose: the choices to show (none from [`choose`]), the full selection
/// (shown and determined values), the entry, and one position per axis.
#[derive(Clone, Debug, Default)]
pub struct Dims {
    pub choices: Vec<Value>,
    pub selection: Map<String, Value>,
    /// None when no catalog row matches (an empty array).
    pub entry: Option<usize>,
    /// None for an axis with no values.
    pub positions: Vec<Option<usize>>,
}

/// One `dimensions` item (SPEC §2.8): a name and its display overrides.
#[derive(Clone, Debug, Default)]
pub struct Item {
    pub name: String,
    pub long_name: Option<String>,
    pub description: Option<String>,
    /// `{value, label, description?}` objects, in display order.
    pub labels: Vec<Value>,
}

impl Item {
    /// An item from a `dimensions` or `facets` list entry: a name or an object.
    pub fn parse(v: &Value) -> Option<Item> {
        match v {
            Value::String(s) => Some(Item { name: s.clone(), ..Item::default() }),
            Value::Object(o) => {
                let s = |k: &str| o.get(k).and_then(Value::as_str).map(String::from);
                Some(Item {
                    name: s("name")?,
                    long_name: s("long_name"),
                    description: s("description"),
                    labels: o.get("labels").and_then(Value::as_array).cloned().unwrap_or_default(),
                })
            }
            _ => None,
        }
    }

    fn label(&self, v: &Value) -> Option<&Value> {
        self.labels.iter().find(|l| l.get("value").is_some_and(|x| same(x, v)))
    }
}

/// Whether two JSON values are the same catalog value: numbers compare by value.
pub fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64()) {
            (Some(p), Some(q)) => p == q,
            _ => x.as_f64() == y.as_f64(),
        },
        _ => a == b,
    }
}

/// How a value shows without a label.
pub fn display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "none".into(),
        v => v.to_string(),
    }
}

/// An option of a choice: the value, its label (with its `description` and `group`) and
/// whether it can be chosen now.
pub fn option(item: &Item, v: &Value, available: bool) -> Value {
    let mut o = json!({"value": v, "label": display(v), "available": available});
    if let Some(l) = item.label(v) {
        if let Some(t) = l.get("label") {
            o["label"] = t.clone();
        }
        for k in ["description", "group"] {
            if let Some(d) = l.get(k) {
                o[k] = d.clone();
            }
        }
    }
    o
}

/// Distinct values in display order: labelled ones in label order, then the others in
/// `order` (or sorted, when `order` is None).
pub fn ordered(item: &Item, values: &[Value], keep_order: bool) -> Vec<Value> {
    let mut seen: Vec<Value> = Vec::new();
    let mut keys = HashSet::new();
    for v in values {
        if keys.insert(key(v)) {
            seen.push(v.clone());
        }
    }
    let mut out: Vec<Value> = Vec::new();
    for l in &item.labels {
        if let Some(x) = l.get("value")
            && let Some(v) = seen.iter().find(|v| same(v, x))
            && !out.iter().any(|o| same(o, v))
        {
            out.push(v.clone());
        }
    }
    let mut rest: Vec<Value> = seen.into_iter().filter(|v| !out.iter().any(|o| same(o, v))).collect();
    if !keep_order {
        rest.sort_by(cmp_json);
    }
    out.extend(rest);
    out
}

/// A hashable key for a value, under which `same` values are equal.
pub fn key(v: &Value) -> String {
    match v {
        Value::Number(n) => match n.as_i64() {
            Some(i) => format!("n{i}"),
            None => format!("n{}", n.as_f64().unwrap_or(f64::NAN)),
        },
        v => v.to_string(),
    }
}

/// The value to select among `options` (in display order) whose `available` flags are
/// given: the requested one, else the default, else the first available, else the first.
pub fn pick(options: &[Value], available: &[bool], requested: Option<&Value>, default: Option<&Value>) -> Option<usize> {
    let find = |want: Option<&Value>| want.and_then(|w| options.iter().zip(available).position(|(v, &a)| a && same(v, w)));
    find(requested).or_else(|| find(default)).or_else(|| available.iter().position(|&a| a)).or(if options.is_empty() {
        None
    } else {
        Some(0)
    })
}

fn str_attr(attrs: &Map<String, Value>, k: &str) -> Option<String> {
    attrs.get(k).and_then(Value::as_str).map(String::from)
}

/// The choice object for a column or axis.
fn choice(item: &Item, kind: &str, attrs: &Map<String, Value>, options: Vec<Value>, value: Option<&Value>) -> Value {
    let mut c = json!({
        "stage": "dims",
        "key": item.name,
        "kind": kind,
        "long_name": item.long_name.clone().or_else(|| str_attr(attrs, "long_name")).unwrap_or_else(|| item.name.clone()),
        "options": options,
        "value": value,
    });
    if let Some(d) = item.description.clone().or_else(|| str_attr(attrs, "description")) {
        c["description"] = d.into();
    }
    if let Some(u) = str_attr(attrs, "units") {
        c["units"] = u.into();
    }
    c
}

/// Catalog columns to choose from: list columns can't be chosen, and an array without a
/// catalog has an `entry` column of entry numbers.
fn columns(catalog: &Table, n_entries: usize) -> Vec<Column> {
    let cols: Vec<Column> = catalog.columns.iter().filter(|c| !matches!(c.ty, ColType::List(_))).cloned().collect();
    if catalog.columns.is_empty() && n_entries > 0 {
        return vec![Column::new("entry", ColType::Prim(DType::Int64), Values::Prim(Data::Int64((0..n_entries as i64).collect())))];
    }
    cols
}

/// The items of an array's `dimensions` attribute.
fn listed(attrs: &Value) -> Vec<Item> {
    attrs.get("dimensions").and_then(Value::as_array).map(|d| d.iter().filter_map(Item::parse).collect()).unwrap_or_default()
}

/// The label an array's attributes `attrs` give to value `v` of the dimension `name`.
pub fn label(attrs: &Value, name: &str, v: &Value) -> Option<String> {
    listed(attrs).iter().find(|i| i.name == name)?.label(v)?.get("label")?.as_str().map(String::from)
}

/// Run the cascade of SPEC §2.8 over an array with `catalog`, `axes` and `n_entries`
/// entries. `coverage` holds the array's coverage rows (`[e0, e1, a0, a1, ...]`), when known.
/// `attrs` are the array's, and `requested` the values asked for so far.
pub fn cascade(
    catalog: &Table,
    axes: &[Axis],
    n_entries: usize,
    coverage: Option<&[Vec<i64>]>,
    attrs: &Value,
    requested: &Map<String, Value>,
) -> Dims {
    run(catalog, axes, n_entries, coverage, attrs, requested, true)
}

/// The same without the `choices`, which take most of the time when a dimension has
/// thousands of values.
pub fn choose(
    catalog: &Table,
    axes: &[Axis],
    n_entries: usize,
    coverage: Option<&[Vec<i64>]>,
    attrs: &Value,
    requested: &Map<String, Value>,
) -> Dims {
    run(catalog, axes, n_entries, coverage, attrs, requested, false)
}

fn run(
    catalog: &Table,
    axes: &[Axis],
    n_entries: usize,
    coverage: Option<&[Vec<i64>]>,
    attrs: &Value,
    requested: &Map<String, Value>,
    show: bool,
) -> Dims {
    let cols = columns(catalog, n_entries);
    let listed = listed(attrs);
    let known = |n: &str| cols.iter().any(|c| c.name == n) || axes.iter().any(|a| a.name == n);
    let mut order: Vec<(Item, bool)> = Vec::new();
    for it in listed {
        if known(&it.name) && !order.iter().any(|(o, _)| o.name == it.name) {
            order.push((it, true));
        }
    }
    for n in cols.iter().map(|c| &c.name).chain(axes.iter().map(|a| &a.name)) {
        if !order.iter().any(|(o, _)| &o.name == n) {
            order.push((Item { name: n.clone(), ..Item::default() }, false));
        }
    }
    let default = attrs.get("default").and_then(Value::as_object);
    let rows_n = cols.first().map_or(n_entries, Column::len);
    let mut rows: Vec<bool> = vec![true; rows_n];
    let mut out = Dims { positions: vec![None; axes.len()], ..Dims::default() };
    let cov = coverage.unwrap_or_default();
    for (item, is_listed) in &order {
        let want = requested.get(&item.name);
        let dflt = default.and_then(|d| d.get(&item.name));
        if let Some(c) = cols.iter().find(|c| c.name == item.name) {
            let vals: Vec<Value> = (0..c.len()).map(|i| cell_json(c, i)).collect();
            let opts = ordered(item, &vals, false);
            let here: HashSet<String> = vals.iter().zip(&rows).filter(|(_, r)| **r).map(|(v, _)| key(v)).collect();
            let avail: Vec<bool> = opts.iter().map(|v| here.contains(&key(v))).collect();
            let Some(i) = pick(&opts, &avail, want, dflt) else { continue };
            let v = opts[i].clone();
            for (r, x) in rows.iter_mut().zip(&vals) {
                *r = *r && same(x, &v);
            }
            if show && (*is_listed || here.len() > 1) {
                let options = opts.iter().zip(&avail).map(|(o, &a)| option(item, o, a)).collect();
                out.choices.push(choice(item, "column", &c.attrs, options, Some(&v)));
            }
            out.selection.insert(item.name.clone(), v);
        } else if let Some(j) = axes.iter().position(|a| a.name == item.name) {
            let ax = &axes[j];
            let vals: Vec<Value> = (0..ax.len()).map(|i| cell_json(&ax.values, i)).collect();
            // positions some matching entry has data at, given the positions chosen so far
            let avail: Vec<bool> = match coverage {
                None => vec![true; vals.len()],
                Some(_) => {
                    let mut a = vec![false; vals.len()];
                    for b in cov.iter().filter(|b| covers(b, &rows, &out.positions, j)) {
                        let (lo, hi) = (b[2 + 2 * j].max(0) as usize, (b[3 + 2 * j].max(0) as usize).min(vals.len()));
                        a[lo.min(hi)..hi].iter_mut().for_each(|x| *x = true);
                    }
                    a
                }
            };
            // an axis keeps its order, so labels only rename
            let Some(p) = pick(&vals, &avail, want, dflt) else { continue };
            out.positions[j] = Some(p);
            if coverage.is_some() {
                // entries without data here drop out, unless none has any
                let keep: Vec<bool> = (0..rows.len()).map(|e| rows[e] && entry_covers(cov, e, &out.positions)).collect();
                if keep.iter().any(|&k| k) {
                    rows = keep;
                }
            }
            if show && (*is_listed || avail.iter().filter(|&&a| a).count() > 1) {
                let options = vals.iter().zip(&avail).map(|(o, &a)| option(item, o, a)).collect();
                let mut c = choice(item, "axis", &ax.attrs, options, Some(&vals[p]));
                c["sorted"] = ax.sorted.into();
                out.choices.push(c);
            }
            out.selection.insert(item.name.clone(), vals[p].clone());
        }
    }
    out.entry = rows.iter().position(|&r| r);
    out
}

/// Whether coverage box `b` holds a matching entry and the positions chosen so far on axes
/// other than `skip`.
fn covers(b: &[i64], rows: &[bool], pos: &[Option<usize>], skip: usize) -> bool {
    let (e0, e1) = (b[0].max(0) as usize, (b[1].max(0) as usize).min(rows.len()));
    (e0..e1).any(|e| rows[e])
        && pos.iter().enumerate().all(|(k, p)| k == skip || p.is_none_or(|p| b[2 + 2 * k] <= p as i64 && (p as i64) < b[3 + 2 * k]))
}

/// Whether entry `e` has data at the positions chosen so far.
fn entry_covers(cov: &[Vec<i64>], e: usize, pos: &[Option<usize>]) -> bool {
    let e = e as i64;
    cov.iter().any(|b| {
        b[0] <= e
            && e < b[1]
            && pos.iter().enumerate().all(|(k, p)| p.is_none_or(|p| b[2 + 2 * k] <= p as i64 && (p as i64) < b[3 + 2 * k]))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gulfo::table::Values;

    fn int_col(name: &str, v: &[i64]) -> Column {
        Column::new(name, ColType::Prim(DType::Int64), Values::Prim(Data::Int64(v.to_vec())))
    }

    fn axis(name: &str, v: &[i64]) -> Axis {
        Axis {
            name: name.into(),
            sorted: true,
            values: int_col(name, v),
            dtype: "int64".into(),
            values_ref: None,
            bounds: None,
            bounds_ref: None,
            attrs: Map::new(),
            extra: Map::new(),
        }
    }

    fn table(cols: Vec<Column>) -> Table {
        Table { rows: cols[0].len(), columns: cols }
    }

    fn keys(d: &Dims) -> Vec<&str> {
        d.choices.iter().map(|c| c["key"].as_str().unwrap()).collect()
    }

    fn sel(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn determined_columns_are_hidden() {
        // run follows from scenario; year has data from 2 on for scenario 2
        let cat = table(vec![int_col("scenario", &[1, 2, 3]), int_col("run", &[10, 20, 30])]);
        let axes = [axis("year", &[2020, 2021, 2022])];
        let cov = vec![vec![0, 1, 0, 3], vec![1, 2, 2, 3], vec![2, 3, 0, 3]];
        let d = cascade(&cat, &axes, 3, Some(&cov), &json!({}), &sel(json!({"scenario": 2})));
        // without dimensions every column with several possible values is asked, then the axes
        assert_eq!(keys(&d), ["scenario"]);
        let d = cascade(&cat, &axes, 3, Some(&cov), &json!({"dimensions": ["scenario"]}), &sel(json!({"scenario": 2})));
        assert_eq!(keys(&d), ["scenario"]);
        assert_eq!(d.entry, Some(1));
        assert_eq!(d.positions, [Some(2)]);
        assert_eq!(d.selection["run"], json!(20));
        let d = cascade(&cat, &axes, 3, Some(&cov), &json!({"dimensions": ["scenario", "year"]}), &sel(json!({"scenario": 3})));
        assert_eq!(keys(&d), ["scenario", "year"]);
        assert_eq!(d.positions, [Some(0)]);
        // the same choice without what there is to choose from
        let c = choose(&cat, &axes, 3, Some(&cov), &json!({"dimensions": ["scenario", "year"]}), &sel(json!({"scenario": 3})));
        assert!(c.choices.is_empty() && c.selection == d.selection && c.entry == d.entry && c.positions == d.positions);
        let year = &d.choices[1]["options"];
        assert_eq!(year.as_array().unwrap().iter().filter(|o| o["available"] == true).count(), 3);
    }

    #[test]
    fn labels_order_and_defaults() {
        let cat = table(vec![int_col("scenario", &[1, 2, 3, 3]), int_col("year", &[5, 5, 5, 6])]);
        let attrs = json!({
            "dimensions": [{"name": "scenario", "long_name": "Scenario",
                            "labels": [{"value": 3, "label": "High", "group": "Planned"}, {"value": 1, "label": "Low"}, {"value": 9, "label": "Unused"}]},
                           "year"],
            "default": {"scenario": 3, "year": 6},
        });
        assert_eq!(label(&attrs, "scenario", &json!(3)).as_deref(), Some("High"));
        assert!(label(&attrs, "scenario", &json!(2)).is_none() && label(&attrs, "year", &json!(5)).is_none());
        let d = cascade(&cat, &[], 4, None, &attrs, &Map::new());
        let opts: Vec<&str> = d.choices[0]["options"].as_array().unwrap().iter().map(|o| o["label"].as_str().unwrap()).collect();
        assert_eq!(opts, ["High", "Low", "2"]);
        assert_eq!(d.choices[0]["options"][0]["group"], "Planned");
        assert!(d.choices[0]["options"][1].get("group").is_none());
        assert_eq!(d.choices[0]["long_name"], "Scenario");
        assert_eq!(d.entry, Some(3));
        // a requested value that's no longer available falls back to the default, then the first
        let d = cascade(&cat, &[], 4, None, &attrs, &sel(json!({"scenario": 1, "year": 6})));
        assert_eq!(d.selection["year"], json!(5));
        assert_eq!(d.choices[1]["options"][1]["available"], false);
        assert_eq!(d.entry, Some(0));
    }

    #[test]
    fn no_catalog_and_no_axes() {
        let d = cascade(&Table::default(), &[], 3, None, &json!({}), &sel(json!({"entry": 2})));
        assert_eq!(keys(&d), ["entry"]);
        assert_eq!(d.entry, Some(2));
        let d = cascade(&Table::default(), &[], 0, None, &json!({}), &Map::new());
        assert!(d.choices.is_empty());
        assert_eq!(d.entry, None);
    }

    #[test]
    fn listed_axis_before_columns_narrows_entries() {
        let cat = table(vec![int_col("run", &[1, 2])]);
        let axes = [axis("year", &[1, 2, 3])];
        // run 1 has year 1 only, run 2 years 2-3
        let cov = vec![vec![0, 1, 0, 1], vec![1, 2, 1, 3]];
        let d = cascade(&cat, &axes, 2, Some(&cov), &json!({"dimensions": ["year", "run"]}), &sel(json!({"year": 3})));
        assert_eq!(d.positions, [Some(2)]);
        assert_eq!(d.selection["run"], json!(2));
        assert_eq!(d.choices[1]["options"][0]["available"], false);
    }
}
