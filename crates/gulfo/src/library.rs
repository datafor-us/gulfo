//! Libraries (SPEC §8.3): a `gulfo-library.json` index of the datasets, grids and crosswalks
//! under a directory or URL prefix. `write_library` builds one; `Library::open` reads one,
//! which also serves as a grid source.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Map, Value, json};

use crate::container::{Ref, Source, find_footer, read_manifest, read_record};
use crate::coverage;
use crate::data::Data;
use crate::error::{Result, bail, format_err, value_err};
use crate::file::GridSource;
use crate::grid::Grid;
use crate::protocol::Client;
use crate::remote::{HttpOptions, is_url, open_source, read_all_with, resolve};
use crate::table::{self, ColType, Column, Table, Values};

pub const LIBRARY_NAME: &str = "gulfo-library.json";
pub const VERSION: u64 = 1;

pub struct Library {
    pub location: PathBuf,
    pub data: Value,
    /// How the library and its children are read at URLs.
    pub http: HttpOptions,
    kids: Mutex<HashMap<String, Arc<Library>>>,
    server: OnceLock<Option<Arc<Client>>>,
}

impl Library {
    /// Read a library: a `gulfo-library.json` path or URL, or a directory or URL prefix
    /// (ending in `/`) that holds one.
    pub fn open(location: impl AsRef<Path>) -> Result<Library> {
        Library::open_with(location, &HttpOptions::default())
    }

    /// `open`, reading the library and its children at URLs with `http`.
    pub fn open_with(location: impl AsRef<Path>, http: &HttpOptions) -> Result<Library> {
        let mut loc = location.as_ref().to_path_buf();
        if is_url(&loc) {
            if let Some(s) = loc.to_str().filter(|s| s.ends_with('/')) {
                loc = PathBuf::from(format!("{s}{LIBRARY_NAME}"));
            }
        } else if loc.is_dir() {
            loc.push(LIBRARY_NAME);
        }
        let data: Value = serde_json::from_slice(&read_all_with(&loc, http)?)?;
        if data.get("gulfo_library").and_then(Value::as_u64) != Some(VERSION) {
            bail!("{}: not a Gulfo library (version {})", loc.display(), data.get("gulfo_library").unwrap_or(&Value::Null));
        }
        Ok(Library { location: loc, data, http: http.clone(), kids: Mutex::new(HashMap::new()), server: OnceLock::new() })
    }

    /// A library from its record, as if read from `location`.
    pub fn from_value(location: PathBuf, data: Value) -> Library {
        Library { location, data, http: HttpOptions::default(), kids: Mutex::new(HashMap::new()), server: OnceLock::new() }
    }

    /// The client of the Gulfo server that serves the library, if one does and `http`
    /// doesn't ask for direct reads (SERVER.md §2).
    pub fn server(&self) -> Result<Option<Arc<Client>>> {
        if let Some(c) = self.server.get() {
            return Ok(c.clone());
        }
        let c = Client::for_library(&self.location, &self.data, &self.http)?.map(Arc::new);
        Ok(self.server.get_or_init(|| c).clone())
    }

    fn list(&self, key: &str) -> &[Value] {
        self.data.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
    }

    /// `href` resolved against the library's location, checked as SPEC §6.3 says.
    pub fn href(&self, href: &str) -> Result<PathBuf> {
        resolve(&self.location, href)
    }

    fn child(&self, href: &str) -> Result<Arc<Library>> {
        let mut kids = self.kids.lock().unwrap();
        if let Some(k) = kids.get(href) {
            return Ok(k.clone());
        }
        let k = Arc::new(Library::open_with(self.href(href)?, &self.http)?);
        kids.insert(href.to_string(), k.clone());
        Ok(k)
    }

    /// A file holding the grid with `fingerprint`: this library's grid records first, then
    /// the children that list it.
    pub fn grid_href(&self, fingerprint: &str) -> Result<Option<PathBuf>> {
        for g in self.list("grids") {
            if g.get("fingerprint").and_then(Value::as_str) == Some(fingerprint)
                && let Some(h) = g.get("href").and_then(Value::as_str)
            {
                return Ok(Some(self.href(h)?));
            }
        }
        for c in self.list("children") {
            let lists = c.get("grids").and_then(Value::as_array).is_some_and(|g| g.iter().any(|x| x.as_str() == Some(fingerprint)));
            if let (true, Some(h)) = (lists, c.get("href").and_then(Value::as_str))
                && let Some(p) = self.child(h)?.grid_href(fingerprint)?
            {
                return Ok(Some(p));
            }
        }
        Ok(None)
    }
}

impl Library {
    /// The library's `title`, if any.
    pub fn title(&self) -> Option<&str> {
        self.data.get("title").and_then(Value::as_str)
    }

    /// The library's `description`, if any.
    pub fn description(&self) -> Option<&str> {
        self.data.get("description").and_then(Value::as_str)
    }

    pub fn datasets(&self) -> &[Value] {
        self.list("datasets")
    }

    pub fn grids(&self) -> &[Value] {
        self.list("grids")
    }

    pub fn crosswalks(&self) -> &[Value] {
        self.list("crosswalks")
    }

    pub fn children(&self) -> &[Value] {
        self.list("children")
    }

    /// The child library with `href` (relative to this one), read once.
    pub fn open_child(&self, href: &str) -> Result<Arc<Library>> {
        self.child(href)
    }

    /// Call `f` with this library and every descendant, depth first (reading children as
    /// needed).
    pub fn walk(&self, f: &mut dyn FnMut(&Library) -> Result<()>) -> Result<()> {
        f(self)?;
        for c in self.children() {
            if let Some(h) = c.get("href").and_then(Value::as_str) {
                self.child(h)?.walk(f)?;
            }
        }
        Ok(())
    }

    /// The dataset record with `href`.
    pub fn dataset(&self, href: &str) -> Option<&Value> {
        self.datasets().iter().find(|d| d.get("href").and_then(Value::as_str) == Some(href))
    }

    /// The dataset record with `id` (SPEC §8.3), searching this library and then its
    /// children in order, with the record's href resolved to a path or URL.
    pub fn dataset_by_id(&self, id: &str) -> Result<Option<(PathBuf, Value)>> {
        if let Some(d) = self.datasets().iter().find(|d| d.get("id").and_then(Value::as_str) == Some(id)) {
            let h = d.get("href").and_then(Value::as_str).ok_or_else(|| format_err("dataset record has no href"))?;
            return Ok(Some((self.href(h)?, d.clone())));
        }
        for c in self.children() {
            if let Some(h) = c.get("href").and_then(Value::as_str)
                && let Some(r) = self.child(h)?.dataset_by_id(id)?
            {
                return Ok(Some(r));
            }
        }
        Ok(None)
    }

    /// Crosswalk records with `fingerprint` as source or target; each serves both directions.
    pub fn crosswalks_for(&self, fingerprint: &str) -> Vec<&Value> {
        let is = |x: &Value, k: &str| x.get(k).and_then(Value::as_str) == Some(fingerprint);
        self.crosswalks().iter().filter(|x| is(x, "source") || is(x, "target")).collect()
    }

    /// A grid source that finds grids through this library.
    pub fn grid_source(&self) -> GridSource {
        GridSource::Library(self.location.clone())
    }

    /// Records (datasets, grids, crosswalks) whose file is gone or has another committed
    /// footer than recorded: appended to or compacted since the library was written.
    ///
    /// An analysis record is stale when its file's size or modification time has changed,
    /// or an input's `uuid` or `generation` has, or an input analysis is stale.
    pub fn stale(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for rec in self.datasets().iter().chain(self.grids()).chain(self.crosswalks()) {
            let Some(h) = rec.get("href").and_then(Value::as_str) else {
                out.push(rec.clone());
                continue;
            };
            if rec.get("kind").and_then(Value::as_str) == Some("analysis") {
                if self.analysis_stale(rec, 0) {
                    out.push(rec.clone());
                }
                continue;
            }
            let footer = self.href(h).and_then(open_source).and_then(|s| find_footer(&*s));
            let same = footer.is_ok_and(|r| rec.get("footer") == Some(&json!({"offset": r.offset, "length": r.length})));
            if !same {
                out.push(rec.clone());
            }
        }
        out
    }
}

impl Library {
    fn analysis_stale(&self, rec: &Value, depth: usize) -> bool {
        let Some(h) = rec.get("href").and_then(Value::as_str) else { return true };
        let Ok(meta) = self.href(h).and_then(|p| Ok(std::fs::metadata(p)?)) else { return true };
        let updated = meta.modified().map(utc_seconds).ok();
        if rec.get("size") != Some(&json!(meta.len())) || rec.get("updated").and_then(Value::as_str) != updated.as_deref() {
            return true;
        }
        for i in rec.get("inputs").and_then(Value::as_array).into_iter().flatten() {
            let Some(ih) = i.get("href").and_then(Value::as_str) else { return true };
            if i.get("pipeline").is_some() {
                // an analysis: stale with its record, or when it has none
                let r = self.dataset(ih);
                if depth > 32 || r.is_none_or(|r| r.get("pipeline") != i.get("pipeline") || self.analysis_stale(r, depth + 1)) {
                    return true;
                }
                continue;
            }
            let same = self
                .href(ih)
                .and_then(open_source)
                .and_then(|s| read_manifest(&*s))
                .is_ok_and(|(m, _)| m.get("uuid") == i.get("uuid") && m.get("generation") == i.get("generation"));
            if !same {
                return true;
            }
        }
        false
    }
}

// ------------------------------------------------------------------------------ building

/// Catalog columns with at most this many distinct values list them.
pub const MAX_DISTINCT: usize = 64;

/// Maps a bounding box in a CRS to WGS84 (lon/lat), or None when it can't. Libraries are
/// written without PROJ: callers that have it supply this for the grid records' STAC `bbox`.
pub type BboxFn = Arc<dyn Fn(&str, [f64; 4]) -> Option<[f64; 4]> + Send + Sync>;

/// What `build_library` adds besides the scan.
#[derive(Clone)]
pub struct LibraryOptions {
    pub title: Option<String>,
    pub description: Option<String>,
    pub attrs: Option<Map<String, Value>>,
    pub max_distinct: usize,
    /// Facet declarations (SPEC §8.3); `None` keeps those of the library being replaced.
    pub facets: Option<Vec<Value>>,
    /// Without one, grid records' `bbox` is null (`proj:bbox` is always written).
    pub bbox_wgs84: Option<BboxFn>,
}

impl Default for LibraryOptions {
    fn default() -> Self {
        LibraryOptions { title: None, description: None, attrs: None, max_distinct: MAX_DISTINCT, facets: None, bbox_wgs84: None }
    }
}

/// `YYYY-MM-DD` of days since 1970-01-01.
fn civil(days: i64) -> (i64, u32, u32) {
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

fn iso_date(days: i64) -> String {
    let (y, m, d) = civil(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// ISO 8601 of a time `secs` + `nanos` after the epoch, as Python's `isoformat` writes it
/// (fractional digits only when nonzero).
fn iso_time(secs: i64, nanos: u32) -> String {
    let (days, s) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let mut out = format!("{}T{:02}:{:02}:{:02}", iso_date(days), s / 3600, s / 60 % 60, s % 60);
    if !nanos.is_multiple_of(1000) {
        out.push_str(&format!(".{nanos:09}"));
    } else if nanos != 0 {
        out.push_str(&format!(".{:06}", nanos / 1000));
    }
    out
}

fn unit_per_second(unit: &str) -> i64 {
    match unit {
        "s" => 1,
        "ms" => 1_000,
        "us" => 1_000_000,
        _ => 1_000_000_000,
    }
}

fn float_json(x: f64) -> Value {
    serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number)
}

/// Row `i` of `values` (of type `ty`) as JSON, as library records hold
/// catalog and axis values: ISO dates and times (UTC with `Z` when `tz`), durations in
/// seconds, non-finite floats as null, binary as hex.
fn value_json(ty: &ColType, tz: bool, v: &Values, i: usize) -> Value {
    match (ty, v) {
        (ColType::Prim(_), Values::Prim(d)) => match d {
            Data::Bool(x) => Value::Bool(x[i] != 0),
            Data::Float32(_) | Data::Float64(_) => float_json(d.get_f64(i)),
            Data::UInt64(x) => json!(x[i]),
            _ => json!(d.get_f64(i) as i64),
        },
        (ColType::Date32, Values::Prim(d)) => Value::String(iso_date(d.get_f64(i) as i64)),
        (ColType::Timestamp(u), Values::Prim(Data::Int64(x))) => {
            let per = unit_per_second(u);
            let nanos = (x[i].rem_euclid(per) * (1_000_000_000 / per)) as u32;
            let s = iso_time(x[i].div_euclid(per), nanos);
            Value::String(if tz { s + "Z" } else { s })
        }
        (ColType::Duration(u), Values::Prim(Data::Int64(x))) => float_json(match u.as_str() {
            "s" => x[i] as f64,
            "ms" => (x[i] * 1000) as f64 / 1e6,
            "us" => x[i] as f64 / 1e6,
            _ => x[i] as f64 / 1e9,
        }),
        (ColType::String, Values::Bytes { lens, data }) => {
            let o = Values::offsets(lens);
            Value::String(String::from_utf8_lossy(&data[o[i]..o[i + 1]]).into_owned())
        }
        (ColType::Binary, Values::Bytes { lens, data }) => {
            let o = Values::offsets(lens);
            Value::String(data[o[i]..o[i + 1]].iter().map(|b| format!("{b:02x}")).collect())
        }
        (ColType::List(t), Values::List { lens, child }) => {
            let o = Values::offsets(lens);
            Value::Array((o[i]..o[i + 1]).map(|j| value_json(t, tz, child, j)).collect())
        }
        _ => Value::Null,
    }
}

/// Cell `i` of `c` as JSON, as library records write catalog and axis values (SPEC §8.3).
pub fn cell_json(c: &Column, i: usize) -> Value {
    if !c.is_valid(i) { Value::Null } else { value_json(&c.ty, c.tz.is_some(), &c.values, i) }
}

/// A key telling distinct values apart (as Arrow's `unique` does: one NaN, nulls apart).
fn distinct_key(c: &Column, i: usize) -> String {
    if !c.is_valid(i) {
        return "null".into();
    }
    match &c.values {
        Values::Prim(d @ (Data::Float32(_) | Data::Float64(_))) => {
            let x = d.get_f64(i);
            format!("f{}", if x.is_nan() { f64::NAN.to_bits() } else { x.to_bits() })
        }
        _ => format!("v{}", cell_json(c, i)),
    }
}

/// Python's ordering of JSON scalars of one type, with nulls last.
pub fn cmp_json(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64()) {
            (Some(p), Some(q)) => p.cmp(&q),
            _ => x.as_f64().unwrap_or(0.0).total_cmp(&y.as_f64().unwrap_or(0.0)),
        },
        (Value::String(x), Value::String(y)) => x.cmp(y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        _ => Ordering::Equal,
    }
}

fn catalog_record(cat: Option<&Table>, max_distinct: usize) -> Value {
    let Some(cat) = cat else { return json!({"columns": [], "values": {}}) };
    let mut values = Map::new();
    for c in &cat.columns {
        if matches!(c.ty, ColType::List(_)) {
            continue;
        }
        let mut seen = HashSet::new();
        let mut u = Vec::new();
        for i in 0..c.len() {
            if seen.insert(distinct_key(c, i)) {
                u.push(cell_json(c, i));
                if u.len() > max_distinct {
                    break;
                }
            }
        }
        if u.len() <= max_distinct {
            u.sort_by(cmp_json);
            values.insert(c.name.clone(), Value::Array(u));
        }
    }
    let columns: Vec<Value> = cat.columns.iter().map(|c| json!([c.name, c.ty.name()])).collect();
    let mut rec = json!({"columns": columns, "values": values});
    let attrs: Map<String, Value> =
        cat.columns.iter().filter(|c| !c.attrs.is_empty()).map(|c| (c.name.clone(), Value::Object(c.attrs.clone()))).collect();
    if !attrs.is_empty() {
        rec["attrs"] = Value::Object(attrs);
    }
    rec
}

fn axis_record(def: &Value, vals: &Column, has: Option<&[bool]>, max_distinct: usize) -> Value {
    let n = vals.len();
    let mut rec = json!({"name": def["name"], "dtype": vals.ty.name(), "sorted": def["sorted"], "count": n});
    if n > 0 {
        rec["first"] = cell_json(vals, 0);
        rec["last"] = cell_json(vals, n - 1);
    }
    if let Some(a) = truthy(def.get("attrs")) {
        rec["attrs"] = a.clone();
    }
    if let Some(has) = has {
        let pos: Vec<usize> = (0..n).filter(|&i| has[i]).collect();
        let mut data = json!({"count": pos.len()});
        if let (Some(&a), Some(&b)) = (pos.first(), pos.last()) {
            data["first"] = cell_json(vals, a);
            data["last"] = cell_json(vals, b);
            if pos.len() < n && pos.len() <= max_distinct {
                data["values"] = pos.iter().map(|&i| cell_json(vals, i)).collect();
            }
        }
        rec["data"] = data;
    }
    rec
}

fn record_table(src: &dyn Source, r: &Value) -> Result<Table> {
    table::decode(&read_record(src, Ref::from_json(r)?)?)
}

fn axis_column(src: &dyn Source, a: &Value) -> Result<Column> {
    let t = record_table(src, &a["values"])?;
    t.columns.into_iter().next().ok_or_else(|| format_err("axis values table has no column"))
}

fn truthy(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Object(m) => !m.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
    })
}

fn array_record(src: &dyn Source, m: &Value, max_distinct: usize) -> Result<Value> {
    let n = m.get("shape").and_then(|s| s.get(0)).and_then(Value::as_u64).ok_or_else(|| format_err("array has no shape"))? as usize;
    let cat = truthy(m.get("catalog")).map(|r| record_table(src, r)).transpose()?;
    let defs = m.get("axes").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let axes = defs.iter().map(|a| axis_column(src, a)).collect::<Result<Vec<_>>>()?;
    let lens: Vec<usize> = axes.iter().map(Column::len).collect();
    let boxes = match truthy(m.get("coverage")) {
        Some(r) => {
            let rows = crate::table::decode_i64(&read_record(src, Ref::from_json(r)?)?, &crate::array::coverage_names(lens.len()))?;
            coverage::decode(&rows, n, &lens)?
        }
        None => vec![Vec::new(); n],
    };
    let mut has: Vec<Vec<bool>> = lens.iter().map(|&l| vec![false; l]).collect();
    for b in boxes.iter().flatten() {
        for (j, &(lo, hi)) in b.iter().enumerate() {
            has[j][lo as usize..hi as usize].fill(true);
        }
    }
    let mut rec = json!({
        "dtype": m["dtype"], "fill_value": m["fill_value"], "dims": m["dims"], "entries": n,
        "entries_with_data": boxes.iter().filter(|b| !b.is_empty()).count(),
        "levels": m.get("overview").and_then(|o| o.get("levels")).cloned().unwrap_or(json!(0)),
        "catalog": catalog_record(cat.as_ref(), max_distinct),
    });
    if !axes.is_empty() {
        rec["axes"] = defs.iter().zip(&axes).zip(&has).map(|((d, v), h)| axis_record(d, v, Some(h), max_distinct)).collect();
    }
    if let Some(a) = truthy(m.get("attrs")) {
        rec["attrs"] = a.clone();
    }
    Ok(rec)
}

fn collection_arrays(src: &dyn Source, coll: &Value, max_distinct: usize) -> Result<Value> {
    let mut out = Map::new();
    for (name, d) in coll.get("arrays").and_then(Value::as_object).into_iter().flatten() {
        let sig = &d["signature"];
        let mut cat = truthy(d.get("catalog")).map(|r| record_table(src, r)).transpose()?;
        if let Some(c) = &mut cat {
            c.columns.retain(|c| c.name != "__member" && c.name != "__entry");
        }
        let defs = d.get("axes").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        let mut rec = json!({
            "dtype": sig["dtype"], "fill_value": sig.get("fill_value").cloned().unwrap_or(Value::Null),
            "entries": cat.as_ref().map_or(0, |c| c.rows),
            "levels": d.get("levels").filter(|v| !v.is_null()).cloned().unwrap_or(json!(0)),
            "catalog": catalog_record(cat.as_ref(), max_distinct),
        });
        if !defs.is_empty() {
            rec["axes"] = defs.iter().map(|a| Ok(axis_record(a, &axis_column(src, a)?, None, MAX_DISTINCT))).collect::<Result<Value>>()?;
        }
        if let Some(a) = truthy(d.get("attrs")) {
            rec["attrs"] = a.clone();
        }
        out.insert(name.clone(), rec);
    }
    Ok(Value::Object(out))
}

fn bbox(grid: &Grid) -> Result<Option<[f64; 4]>> {
    match grid {
        Grid::Regular(g) => {
            let [a, b, c, d, e, f] = g.transform;
            let (h, w) = (g.shape.0 as f64, g.shape.1 as f64);
            let corners = [(0.0, 0.0), (0.0, w), (h, 0.0), (h, w)];
            let xs = corners.map(|(i, j)| c + a * j + b * i);
            let ys = corners.map(|(i, j)| f + d * j + e * i);
            let min = |v: [f64; 4]| v.into_iter().fold(f64::INFINITY, f64::min);
            let max = |v: [f64; 4]| v.into_iter().fold(f64::NEG_INFINITY, f64::max);
            Ok(Some([min(xs), min(ys), max(xs), max(ys)]))
        }
        Grid::Irregular(g) => g.bbox(),
        Grid::Subset(_) => Err(value_err("a subset grid has no record")),
    }
}

fn grid_record(href: &str, grid: &Grid, info: &Map<String, Value>, opts: &LibraryOptions) -> Result<Value> {
    let b = bbox(grid)?;
    let mut rec = json!({"href": href, "fingerprint": grid.fingerprint(), "type": grid.kind()});
    match crate::grid::crs_json(grid.crs())? {
        Value::String(s) => rec["proj:code"] = Value::String(s),
        j => rec["proj:projjson"] = j,
    }
    match grid {
        Grid::Regular(g) => {
            rec["proj:shape"] = json!([g.shape.0, g.shape.1]);
            rec["proj:transform"] = g.transform.iter().map(|&x| float_json(x)).collect();
        }
        _ => {
            rec["cells"] = json!(grid.spatial_shape(0)[0]);
            rec["levels"] = json!(grid.levels());
        }
    }
    let wgs84 = b.zip(opts.bbox_wgs84.as_ref()).and_then(|(b, f)| f(grid.crs(), b)).filter(|v| v.iter().all(|x| x.is_finite()));
    rec["bbox"] = wgs84.map_or(Value::Null, |b| b.iter().map(|&x| float_json(x)).collect());
    rec["proj:bbox"] = b.map_or(Value::Null, |b| b.iter().map(|&x| float_json(x)).collect());
    extend(&mut rec, info);
    Ok(rec)
}

fn extend(rec: &mut Value, info: &Map<String, Value>) {
    if let Value::Object(m) = rec {
        m.extend(info.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
}

fn utc_seconds(t: std::time::SystemTime) -> String {
    let secs = match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs_f64().ceil() as i64),
    };
    iso_time(secs, 0) + "Z"
}

/// `a/b/../c` → `a/c`, as `os.path.normpath` does for relative paths.
fn normpath(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." if out.last().is_some_and(|l| *l != "..") => {
                out.pop();
            }
            _ => out.push(part),
        }
    }
    if out.is_empty() { ".".into() } else { out.join("/") }
}

/// (files, children): Gulfo files, collection indexes and analysis files under `root`, as relative paths
/// with `/`, depth first in name order; subdirectories with their own library are children,
/// not scanned.
fn scan(root: &Path) -> Result<(Vec<String>, Vec<String>)> {
    fn walk(root: &Path, rel: &str, files: &mut Vec<String>, children: &mut Vec<String>) -> Result<()> {
        let dir = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
        let mut names: Vec<(String, std::fs::FileType)> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok())
            .filter_map(|e| Some((e.file_name().into_string().ok()?, e.file_type().ok()?)))
            .collect();
        names.sort_by(|a, b| a.0.cmp(&b.0));
        let sub = |n: &str| if rel.is_empty() { n.to_string() } else { format!("{rel}/{n}") };
        if !rel.is_empty() && names.iter().any(|(n, t)| n == LIBRARY_NAME && !t.is_dir()) {
            children.push(rel.to_string());
            return Ok(());
        }
        for (n, t) in &names {
            let is_dir = t.is_dir() || (t.is_symlink() && dir.join(n).is_dir());
            let analysis = n.ends_with(".gulfo-analysis.yaml") || n.ends_with(".gulfo-analysis.json");
            if !is_dir && (n.ends_with(".gulfo") || n.ends_with(".gulfoc") || analysis) && dir.join(n).is_file() {
                files.push(sub(n));
            }
        }
        for (n, t) in &names {
            if t.is_dir() && n != CACHE_DIR {
                walk(root, &sub(n), files, children)?;
            }
        }
        Ok(())
    }
    let (mut files, mut children) = (Vec::new(), Vec::new());
    walk(root, "", &mut files, &mut children)?;
    Ok((files, children))
}

/// The directory beside a library file that holds materialized analysis results (ANALYSIS
/// §11.2); scans skip it.
pub const CACHE_DIR: &str = ".gulfo-cache";

/// File extensions that a dataset id leaves out (SPEC §8.3).
pub const DATASET_EXTENSIONS: [&str; 4] = [".gulfo-analysis.yaml", ".gulfo-analysis.json", ".gulfoc", ".gulfo"];

/// A dataset's id (SPEC §8.3): the string `id` in its attrs, or else its href without the
/// extension.
pub fn dataset_id(attrs: &Value, href: &str) -> String {
    if let Some(id) = attrs.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return id.to_string();
    }
    DATASET_EXTENSIONS.iter().find_map(|e| href.strip_suffix(e)).unwrap_or(href).to_string()
}

fn text(attrs: &Value, key: &str) -> Value {
    attrs.get(key).filter(|v| v.is_string()).cloned().unwrap_or(Value::Null)
}

/// The library record for `root` (see `write_library`), without writing it.
pub fn build_library(root: impl AsRef<Path>, opts: &LibraryOptions) -> Result<Value> {
    let root = root.as_ref();
    if !root.is_dir() {
        return Err(std::io::Error::new(std::io::ErrorKind::NotADirectory, format!("{}: not a directory", root.display())).into());
    }
    let (files, children) = scan(root)?;
    let (mut datasets, mut crosswalks, mut skipped) = (Vec::new(), Vec::new(), Vec::new());
    let mut grids: Vec<(String, Value)> = Vec::new();
    let mut members: HashSet<String> = HashSet::new();
    let set_grid = |grids: &mut Vec<(String, Value)>, fp: &str, rec: Value| match grids.iter_mut().find(|g| g.0 == fp) {
        Some(g) => g.1 = rec,
        None => grids.push((fp.to_string(), rec)),
    };
    let (analyses, files): (Vec<&String>, Vec<&String>) = files.iter().partition(|f| f.contains(".gulfo-analysis."));
    for rel in files {
        let p = root.join(rel);
        let mut one = || -> Result<()> {
            let src = open_source(&p)?;
            let (man, footer) = read_manifest(&*src)?;
            let mut info = Map::new();
            let meta = std::fs::metadata(&p)?;
            info.insert("size".into(), json!(meta.len()));
            info.insert("footer".into(), json!({"offset": footer.offset, "length": footer.length}));
            info.insert("updated".into(), json!(utc_seconds(meta.modified()?)));
            for k in ["uuid", "generation"] {
                if let Some(v) = man.get(k) {
                    info.insert(k.into(), v.clone());
                }
            }
            let gdef = man.get("grid").cloned().unwrap_or(json!({}));
            let fattrs = man.get("attrs").filter(|a| !a.is_null()).cloned().unwrap_or(json!({}));
            let embedded = gdef.get("type").is_some();
            let grid = if embedded { Some(Grid::read(&gdef, src.clone())?) } else { None };
            let fp = match &grid {
                Some(g) => g.fingerprint().map(String::from),
                None => gdef.get("fingerprint").and_then(Value::as_str).map(String::from),
            };
            let fpv = fp.clone().map_or(Value::Null, Value::String);
            let has_arrays = truthy(man.get("arrays")).is_some();
            if let Some(g) = &grid {
                let key = fp.clone().unwrap_or_default();
                if !has_arrays && man.get("collection").is_none() && man.get("crosswalk").is_none() {
                    // a grid file is the preferred href
                    set_grid(&mut grids, &key, grid_record(rel, g, &info, opts)?);
                    return Ok(());
                }
                if !grids.iter().any(|x| x.0 == key) {
                    set_grid(&mut grids, &key, grid_record(rel, g, &info, opts)?);
                }
            }
            if let Some(xw) = man.get("crosswalk") {
                let mut rec = json!({"href": rel, "kind": xw["kind"], "source": fpv, "target": xw["target"]});
                if let t @ Value::String(_) = text(&fattrs, "title") {
                    rec["title"] = t;
                }
                extend(&mut rec, &info);
                crosswalks.push(rec);
                return Ok(());
            }
            let coll = man.get("collection");
            let mut rec = json!({"href": rel, "kind": if coll.is_some() { "collection" } else { "file" }});
            rec["id"] = json!(dataset_id(&fattrs, rel));
            for k in ["title", "description"] {
                if let t @ Value::String(_) = text(&fattrs, k) {
                    rec[k] = t;
                }
            }
            rec["grid"] = fpv;
            if gdef.get("cells").is_some() {
                rec["subset_cells"] = gdef.get("count").cloned().unwrap_or(Value::Null);
            }
            if let Some(c) = coll {
                let base = rel.rsplit_once('/').map_or("", |(b, _)| b);
                let ms: Vec<String> = c
                    .get("members")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|m| {
                        let path = m.get("path").and_then(Value::as_str).ok_or_else(|| format_err("collection member has no path"))?;
                        Ok(normpath(&if base.is_empty() { path.to_string() } else { format!("{base}/{path}") }))
                    })
                    .collect::<Result<_>>()?;
                rec["arrays"] = collection_arrays(&*src, c, opts.max_distinct)?;
                members.extend(ms.iter().cloned());
                rec["members"] = json!(ms);
                // keep the reference order: members before arrays
                if let Value::Object(m) = &mut rec {
                    let a = m.shift_remove("arrays").unwrap();
                    m.insert("arrays".into(), a);
                }
            } else {
                let mut arrays = Map::new();
                for (name, m) in man.get("arrays").and_then(Value::as_object).into_iter().flatten() {
                    arrays.insert(name.clone(), array_record(&*src, m, opts.max_distinct)?);
                }
                rec["arrays"] = Value::Object(arrays);
            }
            if truthy(Some(&fattrs)).is_some() {
                rec["attrs"] = fattrs;
            }
            extend(&mut rec, &info);
            datasets.push(rec);
            Ok(())
        };
        if let Err(e) = one() {
            skipped.push(json!({"href": rel, "error": e.to_string()}));
        }
    }
    datasets.retain(|d| !d.get("href").and_then(Value::as_str).is_some_and(|h| members.contains(h)));
    // ids are unique within a library: a later duplicate is skipped (SPEC §8.3)
    let mut ids: HashSet<String> = HashSet::new();
    datasets.retain(|d| {
        let id = d["id"].as_str().unwrap_or_default().to_string();
        if ids.insert(id.clone()) {
            return true;
        }
        skipped.push(json!({"href": d["href"], "error": format!("dataset id {id:?} is already used by another dataset")}));
        false
    });
    let mut kids = Vec::new();
    for c in &children {
        let sub: Value = serde_json::from_slice(&std::fs::read(root.join(c).join(LIBRARY_NAME))?)?;
        let mut kid = json!({"href": format!("{c}/{LIBRARY_NAME}")});
        for k in ["title", "description"] {
            if let Some(v) = truthy(sub.get(k)) {
                kid[k] = v.clone();
            }
        }
        // every grid reachable through the child, so a client knows which branch to fetch
        let mut fps: Vec<String> = Vec::new();
        let list = |k: &str| sub.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
        fps.extend(list("grids").iter().filter_map(|g| g.get("fingerprint").and_then(Value::as_str).map(String::from)));
        for k in list("children") {
            fps.extend(k.get("grids").and_then(Value::as_array).into_iter().flatten().filter_map(|g| g.as_str().map(String::from)));
        }
        fps.sort();
        fps.dedup();
        kid["grids"] = json!(fps);
        kids.push(kid);
    }
    let mut lib = json!({"gulfo_library": VERSION, "updated": utc_seconds(std::time::SystemTime::now())});
    if let Some(t) = opts.title.as_ref().filter(|t| !t.is_empty()) {
        lib["title"] = json!(t);
    }
    if let Some(d) = opts.description.as_ref().filter(|d| !d.is_empty()) {
        lib["description"] = json!(d);
    }
    if let Some(a) = opts.attrs.as_ref().filter(|a| !a.is_empty()) {
        lib["attrs"] = Value::Object(a.clone());
    }
    let mut gs: Vec<Value> = grids.into_iter().map(|g| g.1).collect();
    gs.sort_by(|a, b| a["href"].as_str().cmp(&b["href"].as_str()));
    lib["grids"] = Value::Array(gs);
    lib["datasets"] = Value::Array(datasets);
    lib["crosswalks"] = Value::Array(crosswalks);
    lib["children"] = Value::Array(kids);
    #[cfg(feature = "analysis")]
    analysis_records(root, &mut lib, &analyses, opts, &mut skipped)?;
    #[cfg(not(feature = "analysis"))]
    skipped.extend(analyses.iter().map(|h| json!({"href": h, "error": "analyses are not supported by this build"})));
    let facets = facet_list(root, opts, &lib)?;
    if !facets.is_empty() {
        // after the descriptive keys, as in SPEC §8.3
        if let Value::Object(m) = &mut lib {
            let at = m.keys().position(|k| k == "grids").unwrap_or(m.len());
            m.shift_insert(at, "facets".into(), Value::Array(facets));
        }
    }
    if !skipped.is_empty() {
        lib["skipped"] = Value::Array(skipped);
    }
    Ok(lib)
}

/// The library's facet declarations (SPEC §8.3): those given, else those of the library being
/// replaced, followed by the undeclared facet names the datasets use, in order of first use.
fn facet_list(root: &Path, opts: &LibraryOptions, lib: &Value) -> Result<Vec<Value>> {
    let mut list = match &opts.facets {
        Some(f) => f.clone(),
        None => match std::fs::read(root.join(LIBRARY_NAME)) {
            Ok(b) => serde_json::from_slice::<Value>(&b)
                .ok()
                .and_then(|v| v.get("facets").and_then(Value::as_array).cloned())
                .unwrap_or_default(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        },
    };
    let mut names: HashSet<String> = HashSet::new();
    for f in &list {
        let name = f.get("name").and_then(Value::as_str).ok_or_else(|| value_err("a facet declaration has no name"))?;
        if !names.insert(name.to_string()) {
            return Err(value_err(format!("facet {name:?} is declared twice")));
        }
    }
    for d in lib["datasets"].as_array().into_iter().flatten() {
        for k in d.get("attrs").and_then(|a| a.get("facets")).and_then(Value::as_object).into_iter().flat_map(|m| m.keys()) {
            if names.insert(k.clone()) {
                list.push(json!({"name": k}));
            }
        }
    }
    Ok(list)
}

/// One analysis record to write: an analysis file, or one `for_each` instance of it.
#[cfg(feature = "analysis")]
struct AnalysisJob {
    href: String,
    doc: crate::analysis::doc::Document,
    /// The matched dataset id of each `for_each` parameter.
    for_each: Map<String, Value>,
    info: Map<String, Value>,
}

/// Records for the analysis files `hrefs` (ANALYSIS §11.1), appended to `lib["datasets"]`.
/// Analyses that read other analyses are built after them.
#[cfg(feature = "analysis")]
fn analysis_records(root: &Path, lib: &mut Value, hrefs: &[&String], opts: &LibraryOptions, skipped: &mut Vec<Value>) -> Result<()> {
    use crate::analysis::{doc, plan};
    use crate::file::{GridTarget, Grids};
    let location = root.join(LIBRARY_NAME);
    // datasets a for_each can match: files and collections here, and anything in children
    let mut candidates: Vec<Value> = lib["datasets"].as_array().cloned().unwrap_or_default();
    let snapshot = Arc::new(Library::from_value(location.clone(), lib.clone()));
    for c in snapshot.children() {
        if let Some(h) = c.get("href").and_then(Value::as_str) {
            snapshot.child(h)?.walk(&mut |l| {
                candidates.extend(l.datasets().iter().cloned());
                Ok(())
            })?;
        }
    }
    let lookup = snapshot.clone();
    let grids = Arc::new(Grids::new(vec![crate::file::GridSource::Lookup(Arc::new(move |fp: &str| {
        Ok(lookup.grid_href(fp)?.map(GridTarget::Path))
    }))]));

    let mut jobs = Vec::new();
    for href in hrefs {
        let p = root.join(href);
        let r = (|| -> Result<()> {
            let text = std::fs::read_to_string(&p)?;
            let d = doc::parse(&text, href.ends_with(".json"))?;
            let meta = std::fs::metadata(&p)?;
            let mut info = Map::new();
            info.insert("size".into(), json!(meta.len()));
            info.insert("updated".into(), json!(utc_seconds(meta.modified()?)));
            // the combinations of each for_each parameter's matches
            let mut combos = vec![Map::new()];
            for (k, m) in &d.for_each {
                let ids: Vec<Value> = candidates.iter().filter(|r| plan::matches(m, r)).filter_map(|r| r.get("id").cloned()).collect();
                combos = combos
                    .into_iter()
                    .flat_map(|c| {
                        ids.iter().map(move |id| {
                            let mut c = c.clone();
                            c.insert(k.clone(), id.clone());
                            c
                        })
                    })
                    .collect();
            }
            for for_each in combos {
                jobs.push(AnalysisJob { href: href.to_string(), doc: d.clone(), for_each, info: info.clone() });
            }
            Ok(())
        })();
        if let Err(e) = r {
            skipped.push(json!({"href": href, "error": e.to_string()}));
        }
    }

    let mut ids: HashSet<String> =
        lib["datasets"].as_array().into_iter().flatten().filter_map(|d| d["id"].as_str().map(String::from)).collect();
    loop {
        let snapshot = Arc::new(Library::from_value(location.clone(), lib.clone()));
        let (mut done, mut failed) = (Vec::new(), Vec::new());
        for job in jobs {
            match analysis_record(root, &snapshot, &grids, &job, opts) {
                Ok(rec) => done.push(rec),
                Err(e) => failed.push((job, e.to_string())),
            }
        }
        let progress = !done.is_empty();
        for rec in done {
            let id = rec["id"].as_str().unwrap_or_default().to_string();
            if !ids.insert(id.clone()) {
                skipped.push(json!({"href": rec["href"], "error": format!("dataset id {id:?} is already used by another dataset")}));
                continue;
            }
            lib["datasets"].as_array_mut().unwrap().push(rec);
        }
        if !progress || failed.is_empty() {
            for (job, e) in failed {
                skipped.push(json!({"href": job.href, "error": e}));
            }
            return Ok(());
        }
        jobs = failed.into_iter().map(|(j, _)| j).collect();
    }
}

#[cfg(feature = "analysis")]
fn analysis_record(
    root: &Path,
    lib: &Arc<Library>,
    grids: &Arc<crate::file::Grids>,
    job: &AnalysisJob,
    opts: &LibraryOptions,
) -> Result<Value> {
    use crate::analysis::{doc, plan};
    let d = &job.doc;
    let mut rec = json!({"href": job.href, "kind": "analysis"});
    let base_rel = job.href.rsplit_once('/').map_or("", |(b, _)| b);
    let free: Vec<&(String, doc::ParamDecl)> = d.params.iter().filter(|(k, _)| !job.for_each.contains_key(k)).collect();
    let decls = |only: &[&(String, doc::ParamDecl)]| -> Value {
        let mut m = Map::new();
        let canon = d.canonical(&|_| None);
        for (k, p) in only {
            let mut decl = canon["params"][k].clone();
            for (key, v) in [("title", &p.title), ("description", &p.description)] {
                if let Some(v) = v {
                    decl[key] = json!(v);
                }
            }
            m.insert(k.clone(), decl);
        }
        Value::Object(m)
    };
    if free.iter().any(|(_, p)| p.default.is_none()) {
        // a template: listed once with its declarations, without a schema
        let attrs = Value::Object(d.attrs.clone());
        rec["id"] = json!(dataset_id(&attrs, &job.href));
        for (k, v) in [("title", &d.title), ("description", &d.description), ("label", &d.label)] {
            if let Some(v) = v {
                rec[k] = json!(v);
            }
        }
        if !job.for_each.is_empty() {
            rec["for_each"] = Value::Object(job.for_each.clone());
        }
        rec["params"] = decls(&free);
        rec["listed"] = json!(d.listed);
        if !d.attrs.is_empty() {
            rec["attrs"] = attrs;
        }
        extend(&mut rec, &job.info);
        return Ok(rec);
    }
    let paths = plan::Paths::new(root.join(base_rel), grids.clone(), Some(lib.clone()));
    let a = plan::build(d.clone(), &paths, &job.for_each)?;
    rec["id"] = json!(a.id.clone().unwrap_or_else(|| dataset_id(&Value::Object(a.attrs.clone()), &job.href)));
    if let Some(t) = &a.title {
        rec["title"] = json!(t);
    }
    if let Some(t) = &a.description {
        rec["description"] = json!(t);
    }
    rec["pipeline"] = json!(a.hash);
    let rel = |p: &Path| -> String {
        p.strip_prefix(root).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_else(|_| p.to_string_lossy().into_owned())
    };
    let mut inputs = Vec::new();
    for i in &a.inputs {
        let mut r = json!({"name": i.name});
        let path = match (&i.dataset, &i.href) {
            (Some(id), _) => {
                r["id"] = json!(id);
                lib.dataset_by_id(id)?.map(|(p, _)| p)
            }
            (_, Some(h)) => Some(root.join(normpath(&if base_rel.is_empty() { h.clone() } else { format!("{base_rel}/{h}") }))),
            _ => None,
        };
        if let Some(p) = path {
            let h = normpath(&rel(&p));
            if plan::is_analysis(&h) {
                let found = lib.datasets().iter().find(|x| x["href"] == json!(h)).and_then(|x| x.get("pipeline")).cloned();
                r["pipeline"] = found.unwrap_or(Value::Null);
            } else {
                let (m, _) = read_manifest(&*open_source(&p)?)?;
                for k in ["uuid", "generation"] {
                    if let Some(v) = m.get(k) {
                        r[k] = v.clone();
                    }
                }
            }
            r["href"] = json!(h);
        }
        inputs.push(r);
    }
    rec["inputs"] = Value::Array(inputs);
    if !job.for_each.is_empty() {
        rec["for_each"] = Value::Object(job.for_each.clone());
    }
    rec["params"] = decls(&free);
    rec["listed"] = json!(d.listed);
    rec["grid"] = json!(crate::analysis::plan::Dataset::grid(&a).fingerprint());
    let mut arrays = Map::new();
    for o in &a.outputs {
        let mut r = schema_record(&a.nodes[o.node].schema, opts.max_distinct);
        r["overview"]["exact_from_inputs"] = json!(o.exact);
        arrays.insert(o.name.clone(), r);
    }
    rec["arrays"] = Value::Object(arrays);
    let cache = format!("{CACHE_DIR}/{}", a.cache_name()?);
    if a.use_materialized(&root.join(&cache))
        && let Some(f) = a.materialized()
    {
        let id = f.identity();
        rec["materialized"] = json!({"href": cache, "uuid": id.uuid, "generation": id.generation});
    }
    if !a.attrs.is_empty() {
        rec["attrs"] = Value::Object(a.attrs.clone());
    }
    extend(&mut rec, &job.info);
    Ok(rec)
}

/// An inferred array summary, as for file records (SPEC §8.3), marked `inferred`.
#[cfg(feature = "analysis")]
fn schema_record(s: &crate::analysis::plan::Schema, max_distinct: usize) -> Value {
    let mut dims = vec!["entry".to_string()];
    dims.extend(s.axes.iter().map(|x| x.name.clone()));
    dims.extend(s.grid.spatial_dims().iter().map(|d| d.to_string()));
    let mut rec = json!({
        "dtype": s.dtype.name(), "fill_value": s.fill.map(|f| f.to_json()), "dims": dims,
        "entries": s.catalog.rows, "levels": s.levels, "inferred": true,
        "catalog": catalog_record(Some(&s.catalog), max_distinct),
    });
    if !s.axes.is_empty() {
        rec["axes"] = s
            .axes
            .iter()
            .map(|a| axis_record(&json!({"name": a.name, "sorted": a.sorted, "attrs": a.attrs}), &a.values, None, max_distinct))
            .collect();
    }
    if let Some(m) = &s.overview {
        rec["overview"] = json!({"method": m});
    }
    if let Some(a) = truthy(Some(&s.attrs)) {
        rec["attrs"] = a.clone();
    }
    rec
}

/// Scan `root` and write `root/gulfo-library.json` (SPEC §8.3); returns its path.
///
/// Every `.gulfo` and `.gulfoc` file below `root` is listed as a dataset, grid file or
/// crosswalk file, with hrefs relative to `root`. Members of a listed collection index
/// appear under it, not separately. A subdirectory that already has a library is linked as
/// a child instead of being scanned, so nested libraries are built from the leaves up.
/// Files that aren't readable Gulfo files are listed under `skipped`.
pub fn write_library(root: impl AsRef<Path>, opts: &LibraryOptions) -> Result<PathBuf> {
    let root = root.as_ref();
    let lib = build_library(root, opts)?;
    let path = root.join(LIBRARY_NAME);
    let tmp = root.join(format!("{LIBRARY_NAME}.tmp"));
    // indented by one space (JSON strings hold
    // no raw newlines, so leading spaces are all indentation)
    let mut out = String::new();
    for line in serde_json::to_string_pretty(&lib)?.lines() {
        let body = line.trim_start_matches(' ');
        out.extend(std::iter::repeat_n(' ', (line.len() - body.len()) / 2));
        out.push_str(body);
        out.push('\n');
    }
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_times() {
        assert_eq!(iso_date(0), "1970-01-01");
        assert_eq!(iso_date(-1), "1969-12-31");
        assert_eq!(iso_date(11_016), "2000-02-29");
        assert_eq!(iso_time(-1, 0), "1969-12-31T23:59:59");
        assert_eq!(iso_time(951_782_400 + 3_661, 500_000_000), "2000-02-29T01:01:01.500000");
        assert_eq!(iso_time(0, 1), "1970-01-01T00:00:00.000000001");
    }

    #[test]
    fn paths() {
        assert_eq!(normpath("a/./b//c/../d"), "a/b/d");
        assert_eq!(normpath("a/../.."), "..");
        assert_eq!(normpath("../../x"), "../../x");
        assert_eq!(normpath("a/.."), ".");
    }
}
