//! Selections written as the query parameters of a map URL (SERVER.md §8.1):
//! `scenario_id=8&year=2030` chooses a catalog column's value and an axis's by the names and
//! values the data stores. Whatever isn't given takes the array's default.
//!
//! Map clients add parameters of their own, so ones that name nothing are ignored, and a
//! dimension whose name is a service's parameter is chosen with `dim_<name>`, which always
//! works.

use std::borrow::Cow;
use std::collections::HashMap;

use gulfo::analysis::plan::Schema;
use gulfo::data::DType;
use gulfo::library::cell_json;
use gulfo::table::{ColType, Column, Table};
use serde_json::{Map, Value};

use crate::cascade::{Dims, choose, display, same};

/// Parameters of map services, which choose a dimension of the same name only as
/// `dim_<name>`.
const SERVICE: [&str; 66] = [
    "service",
    "request",
    "version",
    "layers",
    "layer",
    "styles",
    "style",
    "crs",
    "srs",
    "bbox",
    "width",
    "height",
    "format",
    "transparent",
    "bgcolor",
    "exceptions",
    "time",
    "query_layers",
    "info_format",
    "feature_count",
    "i",
    "j",
    "x",
    "y",
    "z",
    "tilematrixset",
    "tilematrix",
    "tilerow",
    "tilecol",
    "sld",
    "sld_body",
    "map",
    "dpi",
    "map_resolution",
    "format_options",
    "range",
    "series",
    "rule",
    "scale",
    "legend_options",
    "sld_version",
    "language",
    "updatesequence",
    "remote_owsinput",
    "token",
    "f",
    "limit",
    "offset",
    "datetime",
    "bbox-crs",
    "coords",
    "parameter-name",
    "overview",
    "cell",
    "geometry",
    "all",
    "missing",
    "wide",
    "attributes",
    "grid",
    "compression",
    "overviews",
    "points",
    "points-crs",
    "columns",
    "units",
];

/// Whether `name` is a parameter of a map service.
pub fn reserved(name: &str) -> bool {
    SERVICE.iter().any(|s| s.eq_ignore_ascii_case(name)) || prefixed(name, "dim_") || prefixed(name, "param_")
}

fn prefixed(name: &str, prefix: &str) -> bool {
    name.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

/// The parameter that chooses dimension `name`: its name, or `dim_<name>` when a service has
/// a parameter of that name.
pub fn parameter(name: &str) -> String {
    if reserved(name) { format!("dim_{name}") } else { name.to_string() }
}

/// What selection parameters choose of an array.
#[derive(Clone, Debug)]
pub struct Selection {
    pub dims: Dims,
    /// Why the parameters choose no data, when they name a value or a combination of values
    /// the array doesn't have; `dims` then holds the nearest one it has.
    pub missing: Option<String>,
    /// The parameters given that name dimensions, as they're written in URLs: in the order
    /// of the array's choices, with stored values.
    pub given: Vec<(String, String)>,
    /// The column or axis that holds times, if there is one.
    pub time: Option<String>,
}

impl Selection {
    /// The values chosen, by dimension, as text that names each one: the same for every way
    /// of writing the same selection.
    pub fn key(&self) -> String {
        Value::Object(self.dims.selection.clone()).to_string()
    }
}

/// The names of an array's dimensions: its catalog columns (`entry` without any), then its
/// axes.
fn names(sc: &Schema) -> Vec<&str> {
    let mut v: Vec<&str> = sc.catalog.columns.iter().filter(|c| !matches!(c.ty, ColType::List(_))).map(|c| c.name.as_str()).collect();
    if sc.catalog.columns.is_empty() && sc.catalog.rows > 0 {
        v.push("entry");
    }
    v.extend(sc.axes.iter().map(|a| a.name.as_str()));
    v
}

/// The distinct values of a dimension.
fn values(sc: &Schema, name: &str) -> Vec<Value> {
    let col = |c: &Column| (0..c.len()).map(|i| cell_json(c, i)).collect::<Vec<_>>();
    if let Some(c) = sc.catalog.columns.iter().find(|c| c.name == name) {
        let mut seen = std::collections::HashSet::new();
        return col(c).into_iter().filter(|v| seen.insert(crate::cascade::key(v))).collect();
    }
    match sc.axes.iter().find(|a| a.name == name) {
        Some(a) => col(&a.values),
        None => (0..sc.catalog.rows).map(Value::from).collect(),
    }
}

/// How a value is written in a URL.
pub fn text(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        v => display(v),
    }
}

/// The stored value `t` names: by its text, or for numbers by value (`2030.0`).
pub(crate) fn find(values: &[Value], t: &str) -> Option<Value> {
    let t = t.trim();
    let exact = values.iter().find(|v| text(v) == t);
    let num = || {
        let x: f64 = t.parse().ok()?;
        values.iter().find(|v| v.as_f64() == Some(x))
    };
    let word = || values.iter().find(|v| matches!(v, Value::Bool(_) | Value::Null) && text(v).eq_ignore_ascii_case(t));
    exact.or_else(num).or_else(word).cloned()
}

/// The dimension that holds times: an axis of dates or timestamps, else such a column, else
/// an axis or column of whole years (its name says `year`).
pub fn time_dimension(sc: &Schema) -> Option<String> {
    let dated = |c: &Column| matches!(c.ty, ColType::Date32 | ColType::Timestamp(..));
    let years = |name: &str, c: &Column| {
        let whole = match &c.ty {
            ColType::Prim(t) => !matches!(t, DType::Float32 | DType::Float64 | DType::Bool),
            _ => false,
        };
        whole
            && name.to_lowercase().contains("year")
            && !c.is_empty()
            && (0..c.len()).all(|i| cell_json(c, i).as_i64().is_some_and(|y| (1000..=9999).contains(&y)))
    };
    let axes = || sc.axes.iter().map(|a| (&a.name, &a.values));
    let cols = || sc.catalog.columns.iter().map(|c| (&c.name, c));
    let r = axes().chain(cols()).find(|(_, c)| dated(c)).or_else(|| axes().chain(cols()).find(|(n, c)| years(n, c)));
    r.map(|(n, _)| n.clone())
}

/// An ISO 8601 time without what's zero at its end, so that prefixes of it name the same
/// time less precisely: `2030-01-01T00:00:00.000Z` is `2030-01-01T00:00:00`.
fn iso(t: &str) -> &str {
    let t = t.trim().trim_end_matches(['Z', 'z']);
    let t = t.strip_suffix("+00:00").unwrap_or(t);
    match t.split_once('.') {
        Some((s, f)) if f.bytes().all(|b| b == b'0') => s,
        _ => t,
    }
}

/// The stored time that `t` names: a year, date or time, `current` (the latest), or a range
/// `start/end[/period]`, which names the first time in it. Stored times match at their own
/// precision or that of `t`, whichever is coarser.
fn find_time(values: &[Value], t: &str) -> Option<Value> {
    let mut v: Vec<(String, &Value)> = values.iter().filter(|v| !v.is_null()).map(|v| (iso(&text(v)).to_string(), v)).collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    if t.trim().eq_ignore_ascii_case("current") {
        return v.last().map(|(_, v)| (*v).clone());
    }
    let mut parts = t.split('/').map(iso);
    let start = parts.next()?;
    let year = |s: &str| s.len() >= 4 && s.as_bytes()[..4].iter().all(u8::is_ascii_digit);
    if !year(start) {
        return None;
    }
    let hit = match parts.next() {
        Some(end) if year(end) => v.iter().find(|(s, _)| prefix_cmp(s, start).is_ge() && prefix_cmp(s, end).is_le()),
        Some(_) => None,
        None => v.iter().find(|(s, _)| prefix_cmp(s, start).is_eq()),
    };
    hit.map(|(_, v)| (*v).clone())
}

/// The stored value `t` names of a dimension, which may be the one that holds times.
fn named_value(values: &[Value], time: bool, t: &str) -> Option<Value> {
    find(values, t).or_else(|| if time { find_time(values, t) } else { None })
}

/// The value given for each dimension by `query`, in the order of `names`. `dim_<name>` and
/// `time` come before a plain name, as map clients add them to the URL a user typed.
fn asked<'q>(sc: &Schema, time: Option<&str>, query: &'q [(String, String)]) -> Result<Vec<(String, &'q str)>, String> {
    let names = names(sc);
    // names match whatever their case, but exactly if two differ only by it
    let named = |n: &str| names.iter().find(|x| **x == n).or_else(|| names.iter().find(|x| x.eq_ignore_ascii_case(n))).copied();
    let mut out: Vec<Option<(u8, &str)>> = vec![None; names.len()];
    for (k, v) in query {
        let hit = if prefixed(k, "dim_") {
            Some((3, named(&k[4..]).ok_or_else(|| format!("no dimension {:?}: there are {}", &k[4..], list(&names)))?))
        } else if k.eq_ignore_ascii_case("time") {
            time.or_else(|| named("time")).map(|n| (2, n))
        } else if reserved(k) {
            None
        } else {
            named(k).map(|n| (1, n))
        };
        let Some((rank, name)) = hit.filter(|_| !v.trim().is_empty()) else { continue };
        let slot = &mut out[names.iter().position(|n| *n == name).expect("one of the names")];
        if slot.is_none_or(|(r, _)| r <= rank) {
            *slot = Some((rank, v));
        }
    }
    Ok(names.iter().zip(out).filter_map(|(n, v)| v.map(|(_, v)| (n.to_string(), v))).collect())
}

fn list(names: &[&str]) -> String {
    if names.is_empty() { "none".into() } else { names.join(", ") }
}

/// The dimension values that the parameters `query` name, as a request for a state gives them
/// (`Browser::state`). What names no dimension or value is left out.
pub fn wanted(sc: &Schema, query: &[(String, String)]) -> Map<String, Value> {
    let time = time_dimension(sc);
    let names = names(sc);
    let known = |k: &str| !prefixed(k, "dim_") || names.iter().any(|n| n.eq_ignore_ascii_case(&k[4..]));
    let query: Vec<_> = query.iter().filter(|(k, _)| known(k)).cloned().collect();
    let asked = asked(sc, time.as_deref(), &query).unwrap_or_default();
    let value = |name: &str, t: &str| named_value(&values(sc, name), time.as_deref() == Some(name), t);
    asked.into_iter().filter_map(|(n, t)| value(&n, t).map(|v| (n, v))).collect()
}

/// What the parameters `query` (decoded, in URL order) choose of an array with schema `sc`
/// and coverage rows `coverage`. An error is a `dim_` parameter that names no dimension.
pub fn select(sc: &Schema, coverage: Option<&[Vec<i64>]>, query: &[(String, String)]) -> Result<Selection, String> {
    let time = time_dimension(sc);
    let mut missing: Option<String> = None;
    let mut want = Map::new();
    let mut given: Vec<(String, String)> = Vec::new();
    for (name, t) in asked(sc, time.as_deref(), query)? {
        let vals = values(sc, &name);
        let v = named_value(&vals, time.as_ref() == Some(&name), t);
        given.push((parameter(&name), v.as_ref().map_or_else(|| t.to_string(), text)));
        match v {
            Some(v) => {
                want.insert(name, v);
            }
            None => {
                missing.get_or_insert_with(|| format!("{name} has no value {t:?}"));
            }
        }
    }
    let run = |want: &Map<String, Value>| choose(&sc.catalog, &sc.axes, sc.catalog.rows, coverage, &sc.attrs, want);
    let unmet = |d: &Dims, want: &Map<String, Value>| {
        want.iter().find(|(k, v)| !d.selection.get(*k).is_some_and(|x| same(x, v))).map(|(k, _)| k.clone())
    };
    let mut dims = run(&want);
    if unmet(&dims, &want).is_some()
        && let Some(more) = row(&sc.catalog, &sc.attrs, &want)
    {
        let again = run(&more);
        if unmet(&again, &want).is_none() {
            dims = again;
        }
    }
    if let Some(k) = unmet(&dims, &want) {
        let others: Vec<String> = dims.selection.iter().filter(|(n, _)| **n != k).map(|(n, v)| format!("{n}={}", text(v))).collect();
        let with = if others.is_empty() { String::new() } else { format!(" with {}", others.join(", ")) };
        missing.get_or_insert_with(|| format!("there is no data for {k}={}{with}", text(&want[&k])));
    }
    if dims.entry.is_none() || dims.positions.contains(&None) {
        missing.get_or_insert_with(|| "the array is empty".into());
    }
    let at = |p: &str| dims.selection.keys().position(|k| parameter(k) == p);
    given.sort_by_key(|(p, _)| at(p));
    Ok(Selection { dims, missing, given, time })
}

/// What selection parameters choose of an array when a dimension may take several values.
#[derive(Clone, Debug)]
pub struct Several {
    /// The catalog entries chosen, and the positions along each axis, in stored order.
    pub entries: Vec<usize>,
    pub positions: Vec<Vec<usize>>,
    /// Why the parameters choose no data, when they do.
    pub missing: Option<String>,
    /// The parameters given that name dimensions, as [`Selection::given`] has them, with
    /// several values as they were asked for.
    pub given: Vec<(String, String)>,
}

/// The same as [`select`], where a dimension may be asked for several values: `*` (all of
/// them), a list separated by commas, or for the one that holds times, a range
/// (`start/end`). With `all`, a dimension that isn't given has all of its values.
///
/// A catalog column that isn't given takes its default beside each of the values asked for
/// of the others, or where the catalog has no such entry, its first value there.
pub fn select_many(sc: &Schema, coverage: Option<&[Vec<i64>]>, query: &[(String, String)], all: bool) -> Result<Several, String> {
    let time = time_dimension(sc);
    let mut missing: Option<String> = None;
    let mut picks: Vec<(String, Vec<Value>)> = Vec::new();
    let mut given = Vec::new();
    let mut single = Vec::new();
    for (name, t) in asked(sc, time.as_deref(), query)? {
        let vals = values(sc, &name);
        let timed = time.as_ref() == Some(&name);
        let one = |t: &str| find(&vals, t).or_else(|| if timed { find_time(&vals, t) } else { None });
        let (found, several) = if t.trim() == "*" {
            (vals.clone(), true)
        } else if let Some(v) = find(&vals, t) {
            (vec![v], false)
        } else if let Some(v) = if timed { times(&vals, t) } else { None } {
            (v, true)
        } else if t.contains(',') {
            let mut found = Vec::new();
            for t in t.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                match one(t) {
                    Some(v) => found.push(v),
                    None => {
                        missing.get_or_insert_with(|| format!("{name} has no value {t:?}"));
                    }
                }
            }
            (found, true)
        } else {
            (one(t).into_iter().collect(), false)
        };
        if found.is_empty() {
            missing.get_or_insert_with(|| format!("{name} has no value {t:?}"));
        }
        let written = if several { t.trim().to_string() } else { found.first().map_or_else(|| t.to_string(), text) };
        given.push((parameter(&name), written.clone()));
        if !several {
            single.push((format!("dim_{name}"), written));
        }
        picks.push((name, found));
    }
    // the defaults of the rest, beside the dimensions that have one value
    let base = select(sc, coverage, &single)?;
    if single.len() == picks.len() && !all {
        let entries = base.dims.entry.into_iter().collect();
        let positions = base.dims.positions.iter().map(|p| p.iter().copied().collect()).collect();
        return Ok(Several { entries, positions, missing: base.missing, given });
    }
    let picks: Vec<(String, Among)> = picks.iter().map(|(n, v)| (n.clone(), Among::new(v))).collect();
    let pick = |name: &str| picks.iter().find(|(n, _)| n == name).map(|(_, v)| v);
    let mut positions = Vec::new();
    for (k, a) in sc.axes.iter().enumerate() {
        positions.push(match pick(&a.name) {
            Some(v) => (0..a.len()).filter(|&i| v.has(&cell_json(&a.values, i))).collect(),
            None if all => (0..a.len()).collect(),
            None => base.dims.positions[k].into_iter().collect(),
        });
    }
    let cols: Vec<&Column> = sc.catalog.columns.iter().filter(|c| !matches!(c.ty, ColType::List(_))).collect();
    let mut entries: Vec<usize> = (0..sc.catalog.rows).collect();
    if sc.catalog.columns.is_empty() {
        match pick("entry") {
            Some(v) => entries.retain(|&i| v.has(&Value::from(i))),
            None if all => {}
            None => entries.retain(|&i| base.dims.entry == Some(i)),
        }
    }
    for c in &cols {
        if let Some(v) = pick(&c.name) {
            entries.retain(|&i| v.has(&cell_json(c, i)));
        }
    }
    if !all {
        let (fixed, free): (Vec<&Column>, Vec<&Column>) = cols.iter().copied().partition(|c| pick(&c.name).is_some());
        let mut groups: std::collections::BTreeMap<String, Vec<usize>> = Default::default();
        for &i in &entries {
            let at = fixed.iter().map(|c| cell_json(c, i)).collect::<Value>();
            groups.entry(at.to_string()).or_default().push(i);
        }
        entries.clear();
        for mut rows in groups.into_values() {
            for c in &free {
                let default = base.dims.selection.get(&c.name).filter(|d| rows.iter().any(|&i| same(&cell_json(c, i), d)));
                let v = default.cloned().unwrap_or_else(|| cell_json(c, rows[0]));
                rows.retain(|&i| same(&cell_json(c, i), &v));
            }
            entries.extend(rows);
        }
        entries.sort_unstable();
    }
    if entries.is_empty() || positions.iter().any(Vec::is_empty) {
        missing.get_or_insert_with(|| "there is no data for this combination of values".into());
    }
    Ok(Several { entries, positions, missing, given })
}

/// Values to look others up among, by [`same`]: an axis can have very many.
struct Among<'v>(HashMap<Key<'v>, Vec<&'v Value>>);

/// What's equal for values that are the same, if not only for them.
#[derive(PartialEq, Eq, Hash)]
enum Key<'v> {
    Number(u64),
    Text(Cow<'v, str>),
}

impl Key<'_> {
    fn of(v: &Value) -> Key<'_> {
        match v {
            // zero has two signs
            Value::Number(n) => Key::Number((n.as_f64().unwrap_or(f64::NAN) + 0.0).to_bits()),
            Value::String(s) => Key::Text(s.into()),
            v => Key::Text(v.to_string().into()),
        }
    }
}

impl<'v> Among<'v> {
    fn new(values: &'v [Value]) -> Among<'v> {
        let mut by: HashMap<Key, Vec<&Value>> = HashMap::with_capacity(values.len());
        for v in values {
            let at = by.entry(Key::of(v)).or_default();
            if !at.iter().any(|x| same(x, v)) {
                at.push(v);
            }
        }
        Among(by)
    }

    fn has(&self, x: &Value) -> bool {
        self.0.get(&Key::of(x)).is_some_and(|v| v.iter().any(|v| same(v, x)))
    }
}

/// The stored times in the range `t`, `start/end`, either of which may be `..` for no limit;
/// None when `t` isn't one.
fn times(values: &[Value], t: &str) -> Option<Vec<Value>> {
    let (start, end) = t.split_once('/')?;
    let open = |s: &str| matches!(s.trim(), "" | "..");
    let end = end.split('/').next().unwrap_or_default();
    let within = |v: &Value| {
        let s = text(v);
        let s = iso(&s);
        (open(start) || prefix_cmp(s, iso(start)).is_ge()) && (open(end) || prefix_cmp(s, iso(end)).is_le())
    };
    Some(values.iter().filter(|v| !v.is_null() && within(v)).cloned().collect())
}

/// Compare two ISO times at the precision of the coarser.
fn prefix_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let n = a.len().min(b.len());
    if a.is_char_boundary(n) && b.is_char_boundary(n) { a[..n].cmp(&b[..n]) } else { a.cmp(b) }
}

/// `want` with the other column values of a catalog row that has the columns in it, for one
/// that names a row by a column the others determine (a run number): the cascade starts from
/// the others, whose first values would exclude it. Defaults the array declares still hold.
fn row(catalog: &Table, attrs: &Value, want: &Map<String, Value>) -> Option<Map<String, Value>> {
    let cols: Vec<&Column> = catalog.columns.iter().filter(|c| !matches!(c.ty, ColType::List(_))).collect();
    let fixed: Vec<(&Column, &Value)> =
        cols.iter().filter_map(|c| want.get(&c.name).or_else(|| attrs.get("default")?.get(&c.name)).map(|v| (*c, v))).collect();
    let i = (0..catalog.rows).find(|&i| fixed.iter().all(|(c, v)| same(&cell_json(c, i), v)))?;
    let mut all = want.clone();
    for c in cols {
        all.entry(c.name.clone()).or_insert_with(|| cell_json(c, i));
    }
    Some(all)
}

/// The parameters of an analysis given by `query`: those named by `params`, a library
/// record's declarations (SPEC §8.3), or by `param_<name>`. Parameters come before
/// dimensions of the same name. Returns them typed, and as they're written in URLs.
#[allow(clippy::type_complexity)]
pub fn parameters(params: &Value, query: &[(String, String)]) -> Result<(Map<String, Value>, Vec<(String, String)>), String> {
    let none = Map::new();
    let decls = params.as_object().unwrap_or(&none);
    let named = |n: &str| decls.keys().find(|x| *x == n).or_else(|| decls.keys().find(|x| x.eq_ignore_ascii_case(n)));
    let mut out = Map::new();
    let mut texts = Map::new();
    for prefix in [false, true] {
        for (k, v) in query {
            let name = if prefixed(k, "param_") != prefix {
                continue;
            } else if prefix {
                let names: Vec<&str> = decls.keys().map(String::as_str).collect();
                Some(named(&k[6..]).ok_or_else(|| format!("no parameter {:?}: there are {}", &k[6..], list(&names)))?)
            } else if reserved(k) {
                None
            } else {
                named(k)
            };
            let Some(name) = name.filter(|_| !v.trim().is_empty()) else { continue };
            out.insert(name.clone(), typed(&decls[name], v).map_err(|e| format!("{name}: {e}"))?);
            texts.insert(name.clone(), v.trim().into());
        }
    }
    let written = |n: &String| if reserved(n) { format!("param_{n}") } else { n.clone() };
    let given = decls.keys().filter_map(|n| Some((written(n), texts.get(n)?.as_str()?.to_string()))).collect();
    Ok((out, given))
}

/// A parameter's value from its text. Values of a dimension are numbers when they read as
/// numbers, unless quoted.
pub(crate) fn typed(decl: &Value, t: &str) -> Result<Value, String> {
    let t = t.trim();
    let value = |t: &str| {
        if let Some(s) = t.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            return Value::from(s);
        }
        match serde_json::from_str(t) {
            Ok(v @ (Value::Number(_) | Value::Bool(_))) => v,
            _ => t.into(),
        }
    };
    let as_a = |what: &str, ok: fn(&Value) -> bool| Some(value(t)).filter(ok).ok_or_else(|| format!("{t:?} is not {what}"));
    match decl.get("type").and_then(Value::as_str).unwrap_or("string") {
        "int" => as_a("a whole number", |v| v.is_i64() || v.is_u64()),
        "float" => as_a("a number", Value::is_number),
        "bool" => as_a("true or false", Value::is_boolean),
        "value" => Ok(value(t)),
        "values" => Ok(t.split(',').map(|x| value(x.trim())).collect()),
        _ => Ok(t.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use gulfo::array::Axis;
    use gulfo::data::Data;
    use gulfo::table::Values;
    use gulfo::{Grid, RegularGrid};
    use serde_json::json;

    fn ints(name: &str, v: &[i64]) -> Column {
        Column::new(name, ColType::Prim(DType::Int64), Values::Prim(Data::Int64(v.to_vec())))
    }

    fn axis(c: Column) -> Axis {
        Axis {
            name: c.name.clone(),
            sorted: true,
            dtype: "int64".into(),
            values: c,
            values_ref: None,
            bounds: None,
            bounds_ref: None,
            attrs: Map::new(),
            extra: Map::new(),
        }
    }

    fn schema(cols: Vec<Column>, axes: Vec<Column>, attrs: Value) -> Schema {
        let g = RegularGrid::new("EPSG:32615", [1.0, 0.0, 0.0, 0.0, -1.0, 0.0], (4, 4), None, None).unwrap();
        Schema {
            grid: Arc::new(Grid::Regular(g)),
            dtype: DType::Float32,
            fill: None,
            catalog: Table { rows: cols.first().map_or(1, Column::len), columns: cols },
            axes: axes.into_iter().map(axis).collect(),
            levels: 0,
            chunks: vec![],
            attrs,
            overview: None,
        }
    }

    fn q(s: &str) -> Vec<(String, String)> {
        s.split('&').filter(|s| !s.is_empty()).map(|p| p.split_once('=').unwrap()).map(|(k, v)| (k.into(), v.into())).collect()
    }

    fn given(s: &Selection) -> String {
        s.given.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
    }

    #[test]
    fn values_by_name() {
        let sc = schema(
            vec![ints("scenario_id", &[7, 8]), ints("run", &[70, 80])],
            vec![ints("year", &[2020, 2030]), ints("width", &[1, 2])],
            json!({"default": {"year": 2030}}),
        );
        let s = select(&sc, None, &[]).unwrap();
        assert_eq!((s.dims.entry, &s.dims.positions[..], &s.missing), (Some(0), &[Some(1), Some(0)][..], &None));
        // any order and case; a service's parameters and unknown ones are left alone
        let s = select(&sc, None, &q("YEAR=2020.0&width=256&foo=1&Scenario_ID=8&dim_width=2")).unwrap();
        assert_eq!((s.dims.entry, &s.dims.positions[..], &s.missing), (Some(1), &[Some(0), Some(1)][..], &None));
        assert_eq!(given(&s), "scenario_id=8&year=2020&dim_width=2");
        // written again, it selects the same
        let again = select(&sc, None, &s.given).unwrap();
        assert_eq!((again.key(), &again.given), (s.key(), &s.given));
        assert!(select(&sc, None, &q("dim_nope=1")).unwrap_err().contains("scenario_id, run, year, width"));
        // empty is not given; what a client adds comes before what's in its URL
        assert_eq!(select(&sc, None, &q("year=&scenario_id=")).unwrap().dims.positions[0], Some(1));
        assert_eq!(select(&sc, None, &q("dim_year=2020&year=2030")).unwrap().dims.positions[0], Some(0));
        assert_eq!(select(&sc, None, &q("time=2020&year=2030")).unwrap().dims.positions[0], Some(0));
    }

    #[test]
    fn missing_combinations() {
        let sc = schema(vec![ints("scenario", &[1, 2]), ints("run", &[10, 20])], vec![ints("year", &[2020, 2030])], json!({}));
        // scenario 2 has 2030 only
        let cov = vec![vec![0, 1, 0, 2], vec![1, 2, 1, 2]];
        let s = select(&sc, Some(&cov), &q("scenario=2")).unwrap();
        assert_eq!((s.dims.positions[0], &s.missing), (Some(1), &None));
        let s = select(&sc, Some(&cov), &q("scenario=2&year=2020")).unwrap();
        assert!(s.missing.unwrap().contains("year=2020 with scenario=2"));
        // a value the files lost (or never had) is missing, not another value
        let s = select(&sc, Some(&cov), &q("scenario=3")).unwrap();
        assert_eq!((s.missing.as_deref(), s.given.len()), (Some("scenario has no value \"3\""), 1));
        // a determined column chooses its row, unless the array's own default excludes it
        let s = select(&sc, None, &q("run=20")).unwrap();
        assert_eq!((s.dims.entry, &s.missing), (Some(1), &None));
        assert!(select(&sc, None, &q("run=20&scenario=1")).unwrap().missing.is_some());
        let sc = schema(vec![ints("scenario", &[1, 2]), ints("run", &[10, 20])], vec![], json!({"default": {"scenario": 1}}));
        assert!(select(&sc, None, &q("run=20")).unwrap().missing.is_some());
        // no catalog: entries by number
        let mut sc = schema(vec![], vec![], json!({}));
        sc.catalog.rows = 3;
        assert_eq!(select(&sc, None, &q("entry=2")).unwrap().dims.entry, Some(2));
    }

    #[test]
    fn times() {
        let years = schema(vec![ints("n", &[1, 2])], vec![ints("calendar_year", &[2020, 2030, 2040])], json!({}));
        assert_eq!(time_dimension(&years).as_deref(), Some("calendar_year"));
        let at = |t: &str| select(&years, None, &q(&format!("time={t}"))).unwrap().dims.selection["calendar_year"].as_i64().unwrap();
        for (t, y) in [
            ("2030", 2030),
            ("2030-01-01T00:00:00.000Z", 2030),
            ("2030-07-01", 2030),
            ("current", 2040),
            ("2021/2039", 2030),
            ("2030-01-01T00:00:00Z/2040-01-01T00:00:00Z/P1Y", 2030),
        ] {
            assert_eq!(at(t), y, "{t}");
        }
        assert!(select(&years, None, &q("time=2031")).unwrap().missing.is_some());
        let dates: Vec<Value> = ["2020-01-01", "2020-02-01T12:00:00Z", "2021-01-01"].map(Value::from).to_vec();
        for (t, i) in [("2020-02", 1), ("2020-02-01", 1), ("2021", 2), ("2020-01-01T00:00:00Z", 0), ("2020-01-15/2022", 1)] {
            assert_eq!(find_time(&dates, t).as_ref(), Some(&dates[i]), "{t}");
        }
        assert_eq!(find_time(&dates, "2020-02-01T13:00:00"), None);
        // not years: no time dimension
        assert_eq!(time_dimension(&schema(vec![], vec![ints("model_year", &[1, 2])], json!({}))), None);
    }

    #[test]
    fn analysis_parameters() {
        let decls = json!({"a": {"type": "value"}, "k": {"type": "float"}, "n": {"type": "int"}, "ys": {"type": "values"},
                           "on": {"type": "bool"}, "time": {"type": "value"}, "s": {"type": "string"}});
        let (p, g) = parameters(&decls, &q("A=2030&k=2&ys=1, x&on=true&param_time=5&time=9&bbox=1&zz=3&s=12")).unwrap();
        assert_eq!(Value::Object(p), json!({"a": 2030, "k": 2, "ys": [1, "x"], "on": true, "s": "12", "time": 5}));
        assert_eq!(g.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["a", "k", "ys", "on", "param_time", "s"]);
        assert_eq!(parameters(&decls, &q("a=\"2030\"")).unwrap().0["a"], json!("2030"));
        assert!(parameters(&decls, &q("n=1.5")).unwrap_err().contains("whole number"));
        assert!(parameters(&decls, &q("param_q=1")).unwrap_err().contains("no parameter"));
        assert!(parameters(&Value::Null, &q("a=1")).unwrap().0.is_empty());
    }

    #[test]
    fn values_among_others() {
        let big = (1i64 << 53) + 1;
        let v = [json!(5), json!(2.5), json!(0), json!("5"), json!(null), json!(true), json!("true"), json!(big)];
        let a = Among::new(&v);
        let asked = [json!(5.0), json!(6), json!(-0.0), json!("6"), json!("null"), json!(false), json!(big - 1), json!(big as f64)];
        for x in v.iter().chain(&asked) {
            assert_eq!(a.has(x), v.iter().any(|v| same(v, x)), "{x}");
        }
        assert!(a.has(&json!(5.0)) && a.has(&json!(-0.0)) && !a.has(&json!("null")) && !a.has(&json!(big - 1)));
    }

    #[test]
    fn several_values() {
        let sc = schema(
            vec![ints("scenario", &[7, 7, 8, 9]), ints("run", &[1, 2, 2, 3])],
            vec![ints("year", &[2020, 2030, 2040]), ints("width", &[1, 2])],
            json!({"default": {"year": 2030}}),
        );
        let of = |s: &str, all| {
            let m = select_many(&sc, None, &q(s), all).unwrap();
            (m.entries, m.positions, m.missing)
        };
        assert_eq!(of("", false), (vec![0], vec![vec![1], vec![0]], None));
        assert_eq!(of("scenario=8&year=*", false), (vec![2], vec![vec![0, 1, 2], vec![0]], None));
        // the run is its default beside each scenario that has it
        assert_eq!(of("scenario=*", false), (vec![0, 2, 3], vec![vec![1], vec![0]], None));
        assert_eq!(of("scenario=9,7&run=2", false).0, [1]);
        assert_eq!(of("time=2030/2040&dim_width=2", false), (vec![0], vec![vec![1, 2], vec![1]], None));
        assert_eq!(of("time=../2030", false).1[0], [0, 1]);
        assert_eq!(of("scenario=7", true), (vec![0, 1], vec![vec![0, 1, 2], vec![0, 1]], None));
        assert_eq!(of("", true).0, [0, 1, 2, 3]);
        assert!(of("scenario=7,5", false).2.unwrap().contains("no value \"5\""));
        assert!(of("scenario=8&run=1&year=*", false).2.is_some());
        assert!(of("time=2050/2060", false).2.is_some());
        let g = select_many(&sc, None, &q("year=2030,2040&scenario=7.0"), false).unwrap().given;
        assert_eq!(g, q("scenario=7&year=2030,2040"));
    }
}
