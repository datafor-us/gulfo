//! What a viewer asks of the data it has open.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gulfo::analysis::levels::Prefer;
use gulfo::analysis::plan::Schema;
use gulfo::container::Ref;
use gulfo::data::{Data, NdArray};
use gulfo::library::cell_json;
use gulfo::table::{Column, Table};
use gulfo::{Array, Collection, Error, File, Grid, GridSource, HttpOptions, ReadOptions, Result};
use gulfo_browse::browser::{Kind, Target};
use gulfo_browse::{Browser, cascade, level, style};
use gulfo_render::cells::Cells;
use gulfo_render::crs::{Crs, Transform};
use gulfo_render::style::percentiles;
use serde_json::{Value, json};

/// Chunks listed, or counted, for one request.
const MAX_CHUNKS: usize = 100_000;
/// Values of a dimension listed in a description.
const MAX_VALUES: usize = 200;
/// Grids whose attributes are kept.
const KEPT_ATTRIBUTES: usize = 4;
/// Cells looked at for a style's range.
const MAX_SAMPLE: usize = 1 << 20;

fn value_err(m: impl Into<String>) -> Error {
    Error::Value(m.into())
}

/// A grid, one of its levels, and the attributes of its cells.
type Attributes = (Arc<Grid>, usize, Arc<Table>);

/// An open library, collection, analysis or file.
pub struct Session {
    browser: Browser,
    http: HttpOptions,
    /// Files opened for `storage` and `chunks` though a server answers the reads.
    files: Mutex<HashMap<PathBuf, Arc<File>>>,
    /// The attributes of the grids asked about last: a pointer asks for one cell after another.
    attributes: Mutex<Vec<Attributes>>,
}

/// The polygons of a grid level, ready to triangulate: rings of `xy` pairs relative to
/// `origin`, which `f32` holds to better than a millimetre for grids of a few hundred
/// kilometres.
#[derive(Debug, Default)]
pub struct Mesh {
    pub xy: Vec<f32>,
    /// Where each ring ends, in points.
    pub ends: Vec<u32>,
    /// The cell of each ring: its place in the array's cells.
    pub cell: Vec<u32>,
    /// 1 for a hole in the polygon whose outside comes before it.
    pub hole: Vec<u8>,
    pub origin: [f64; 2],
    /// `[xmin, ymin, xmax, ymax]` of all of them; None when no cell has geometry.
    pub bounds: Option<[f64; 4]>,
    pub cells: usize,
}

/// Values along a dimension.
#[derive(Debug)]
pub struct Series {
    /// `dimension`, and `values` and `labels` along it.
    pub info: Value,
    pub data: Data,
}

impl Session {
    /// Open `location` (`Browser::open`), also looking for grids in `grids`: grid files, or
    /// files that embed one.
    pub fn open(location: &str, grids: &[String], http: HttpOptions) -> Result<Session> {
        let sources = grids.iter().map(GridSource::path).collect();
        let browser = Browser::open_with(location, sources, http.clone())?;
        Ok(Session { browser, http, files: Mutex::new(HashMap::new()), attributes: Mutex::default() })
    }

    /// What was opened: `{kind, title, location, served, description?, library?}`, with
    /// `library` the library's record without its lists.
    pub fn info(&self) -> Value {
        let b = &self.browser;
        let mut v = json!({
            "kind": b.kind(), "title": b.title(), "location": b.location.to_string_lossy(), "served": b.served(),
        });
        if let Some(r) = b.library_record() {
            v["location"] = b.library().map(|p| p.to_string_lossy().into_owned()).into();
            v["description"] = r["description"].clone();
            let mut r = r.clone();
            if let Some(o) = r.as_object_mut() {
                for k in ["datasets", "grids", "crosswalks", "children"] {
                    if let Some(n) = o.get(k).and_then(Value::as_array).map(Vec::len) {
                        o[k] = n.into();
                    }
                }
            }
            v["library"] = r;
        }
        v
    }

    pub fn datasets(&self) -> Value {
        self.browser.datasets()
    }

    pub fn state(&self, req: &Value) -> Result<Value> {
        self.browser.state(req)
    }

    /// `Browser::read` over ranges `[a, b)` of each spatial dimension.
    pub fn read(&self, read: &Value, level: usize, ranges: &[(usize, usize)], exact: bool) -> Result<NdArray> {
        self.browser.read(read, ranges.iter().map(|&(a, b)| (a..b).collect()).collect(), level, prefer(exact))
    }

    /// Whether `read` without asking for exact values gives them at `level` all the same.
    pub fn is_exact(&self, read: &Value, level: usize) -> Result<bool> {
        self.browser.is_exact(read, level, Prefer::Speed)
    }

    fn target(&self, read: &Value) -> Result<(Arc<Target>, String)> {
        let name = read["array"].as_str().ok_or_else(|| value_err("read has no array"))?;
        Ok((self.browser.target(read["dataset"].as_str().unwrap_or_default())?, name.to_string()))
    }

    /// The array's grid for a map: `{crs, cells, sizes, extent?}`, with the CRS as `crs`
    /// describes it, the cells of each level of a grid of polygons, and each level's typical
    /// cell size.
    pub fn grid(&self, dataset: &str, array: &str) -> Result<Value> {
        let sc = self.browser.target(dataset)?.schema(array)?;
        let mut v = json!({"crs": crs(sc.grid.crs()), "sizes": level::cell_sizes(&sc.grid, sc.levels)?});
        let (whole, extent) = match &*sc.grid {
            Grid::Regular(g) => {
                let ((h, w), t) = (g.shape, g.transform);
                let at = |c: usize, r: usize| {
                    let (c, r) = (c as f64, r as f64);
                    [t[0] * c + t[1] * r + t[2], t[3] * c + t[4] * r + t[5]]
                };
                let p = [at(0, 0), at(w, 0), at(0, h), at(w, h)];
                let of = |k: usize, f: fn(f64, f64) -> f64| p.iter().map(|p| p[k]).reduce(f).expect("four corners");
                (None, Some([of(0, f64::min), of(1, f64::min), of(0, f64::max), of(1, f64::max)]))
            }
            Grid::Irregular(g) => (Some(g), g.bbox()?),
            Grid::Subset(s) => match &*s.grid {
                Grid::Irregular(g) => (Some(g), g.bbox()?),
                _ => (None, None),
            },
        };
        v["extent"] = json!(extent);
        if let Some(g) = whole {
            v["cells"] = match &*sc.grid {
                Grid::Subset(s) => json!([s.indexes.len()]),
                _ => json!(&g.counts[..=sc.levels.min(g.counts.len() - 1)]),
            };
        }
        Ok(v)
    }

    /// The polygons of the array's cells at `level`, in CRS `to` (None: the grid's own).
    pub fn cells(&self, dataset: &str, array: &str, level: usize, to: Option<&str>) -> Result<Mesh> {
        let grid = self.browser.grid(dataset, array)?;
        let (whole, only) = match &*grid {
            Grid::Subset(s) => (&s.grid, Some(&s.indexes)),
            _ => (&grid, None),
        };
        let Grid::Irregular(g) = &**whole else { return Err(value_err("the grid has no polygons")) };
        let src = Crs::parse(grid.crs());
        let dst = to.map_or_else(|| src.clone(), Crs::parse);
        let t = Transform::new(&src, &dst).ok_or_else(|| value_err(format!("no transform from {} to {}", src.code, dst.code)))?;
        let c = Cells::build(g, level, &t)?;
        let bounds = c.bounds(only.map(Vec::as_slice));
        let n = only.map_or(c.len(), Vec::len);
        let mut m = Mesh { bounds, cells: n, ..Mesh::default() };
        // the middle, so that both ends keep the most digits
        if let Some(b) = bounds {
            m.origin = [(b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0];
        }
        for i in 0..n {
            for (outer, ring) in c.rings(only.map_or(i, |o| o[i])) {
                m.xy.extend(ring.iter().flat_map(|p| [(p[0] - m.origin[0]) as f32, (p[1] - m.origin[1]) as f32]));
                m.ends.push((m.xy.len() / 2) as u32);
                m.cell.push(i as u32);
                m.hole.push(u8::from(!outer));
            }
        }
        Ok(m)
    }

    /// The ids of the array's cells at `level` (above level 0, the cells' indexes).
    pub fn ids(&self, dataset: &str, array: &str, level: usize) -> Result<Vec<i64>> {
        match &*self.browser.grid(dataset, array)? {
            Grid::Irregular(g) => g.ids(level),
            Grid::Subset(s) => match &*s.grid {
                Grid::Irregular(g) => {
                    let all = g.ids(0)?;
                    Ok(s.indexes.iter().map(|&i| all[i]).collect())
                }
                _ => Err(value_err("the grid has no cell ids")),
            },
            Grid::Regular(_) => Err(value_err("a regular grid has no cell ids")),
        }
    }

    /// The attributes of the array's cells at `level` (SPEC §3.2) as an object of lists, one value
    /// for each of `cells` (None: all of them). Without `columns`, all that the grid has; names it
    /// doesn't have are left out.
    pub fn attributes(
        &self,
        dataset: &str,
        array: &str,
        level: usize,
        cells: Option<&[usize]>,
        columns: Option<&[String]>,
    ) -> Result<Value> {
        let grid = self.browser.grid(dataset, array)?;
        let (whole, only) = match &*grid {
            Grid::Subset(s) => (&s.grid, Some(&s.indexes)),
            _ => (&grid, None),
        };
        let Grid::Irregular(g) = &**whole else { return Ok(json!({})) };
        let mut kept = self.attributes.lock().unwrap();
        let t = match kept.iter().position(|(k, l, _)| Arc::ptr_eq(k, whole) && *l == level) {
            Some(i) => {
                let e = kept.remove(i);
                let t = e.2.clone();
                kept.push(e);
                t
            }
            None => {
                let t = Arc::new(g.attributes(level)?);
                kept.push((whole.clone(), level, t.clone()));
                if kept.len() > KEPT_ATTRIBUTES {
                    kept.remove(0);
                }
                t
            }
        };
        drop(kept);
        let n = only.map_or(g.counts[level], Vec::len);
        let all: Vec<usize>;
        let cells = match cells {
            Some(c) => c,
            None => {
                all = (0..n).collect();
                &all
            }
        };
        if let Some(c) = cells.iter().find(|&&c| c >= n) {
            return Err(value_err(format!("no cell {c}: the array has {n}")));
        }
        let of = |c: &Column| cells.iter().map(|&i| cell_json(c, only.map_or(i, |o| o[i]))).collect::<Vec<_>>();
        let wanted = t.columns.iter().filter(|c| columns.is_none_or(|w| w.contains(&c.name)));
        Ok(Value::Object(wanted.map(|c| (c.name.clone(), of(c).into())).collect()))
    }

    /// The values at percentiles `p` of what `read` selects, from a level of at most about a
    /// million cells; None when there are no values.
    pub fn percentiles(&self, read: &Value, p: [f64; 2]) -> Result<Option<[f64; 2]>> {
        let (t, name) = self.target(read)?;
        let sc = t.schema(&name)?;
        let size = |l: usize| sc.grid.spatial_shape(l).iter().product::<usize>();
        let l = (0..=sc.levels).find(|&l| size(l) <= MAX_SAMPLE).unwrap_or(sc.levels);
        let all: Vec<(usize, usize)> = sc.grid.spatial_shape(l).iter().map(|&n| (0, n)).collect();
        let a = self.read(read, l, &all, false)?;
        let ok = a.data.valid(sc.fill);
        Ok(percentiles(a.data.to_f64().into_iter().zip(ok).filter(|(_, ok)| *ok).map(|(v, _)| v).collect(), p))
    }

    /// The values along `dimension` (an axis, or a catalog column whose entries are otherwise
    /// like the one `read` selects) at one position `at` of level 0, exactly.
    pub fn series(&self, read: &Value, dimension: &str, at: &[usize]) -> Result<Series> {
        let (t, name) = self.target(read)?;
        let sc = t.schema(&name)?;
        let entry = read["entry"].as_u64().ok_or_else(|| value_err("read has no entry"))? as usize;
        let mut idx = vec![vec![entry]];
        for p in read["positions"].as_array().map(Vec::as_slice).unwrap_or_default() {
            idx.push(vec![p.as_u64().ok_or_else(|| value_err("positions must be integers"))? as usize]);
        }
        let values: Vec<Value> = if let Some(k) = sc.axes.iter().position(|a| a.name == dimension) {
            let n = sc.axes[k].len();
            *idx.get_mut(1 + k).ok_or_else(|| value_err("read has too few positions"))? = (0..n).collect();
            (0..n).map(|i| cell_json(&sc.axes[k].values, i)).collect()
        } else if let Some(col) = sc.catalog.column(dimension) {
            let rest: Vec<&Column> = sc.catalog.columns.iter().filter(|c| c.name != dimension).collect();
            let here: Vec<Value> = rest.iter().map(|c| cell_json(c, entry)).collect();
            let mut rows: Vec<(Value, usize)> = (0..sc.catalog.rows)
                .filter(|&i| rest.iter().zip(&here).all(|(c, v)| cascade::same(&cell_json(c, i), v)))
                .map(|i| (cell_json(col, i), i))
                .collect();
            rows.sort_by(|a, b| gulfo::library::cmp_json(&a.0, &b.0).then(a.1.cmp(&b.1)));
            idx[0] = rows.iter().map(|r| r.1).collect();
            rows.into_iter().map(|r| r.0).collect()
        } else {
            return Err(value_err(format!("the array has no dimension {dimension:?}")));
        };
        idx.extend(at.iter().map(|&i| vec![i]));
        let labels: Vec<Value> =
            values.iter().map(|v| cascade::label(&sc.attrs, dimension, v).unwrap_or_else(|| cascade::display(v)).into()).collect();
        let data = t.read(&name, &idx, 0, Prefer::Exact)?.data;
        Ok(Series { info: json!({"dimension": dimension, "values": values, "labels": labels}), data })
    }

    /// What there is to know of an array without looking inside files: `{dataset, array,
    /// dims, catalog, grid}`.
    pub fn about(&self, dataset: &str, array: &str) -> Result<Value> {
        let t = self.browser.target(dataset)?;
        let sc = t.schema(array)?;
        let mut d = json!({
            "id": t.id, "title": t.title, "kind": t.kind_name(), "location": t.location.to_string_lossy(),
            "attrs": t.as_dataset().attrs(), "arrays": t.array_names(),
        });
        if let Some(r) = self.browser.record(dataset) {
            let mut r = r.clone();
            if let Some(o) = r.as_object_mut() {
                o.retain(|k, _| !k.starts_with('_'));
            }
            d["record"] = r;
        }
        match &t.kind {
            Kind::Collection(c) => {
                d["members"] = c.member_paths().iter().map(|p| Value::from(p.to_string_lossy())).collect();
            }
            Kind::Analysis(a) => {
                d["description"] = a.description.clone().into();
                d["params"] = Value::Object(a.params.clone());
            }
            _ => {}
        }
        let shape = sc.shape(0);
        let mut dims = vec![json!({"name": "entry", "kind": "entry", "size": shape[0]})];
        for (a, n) in sc.axes.iter().zip(&shape[1..]) {
            let mut x = column(&a.values, *n);
            x["name"] = a.name.clone().into();
            x["kind"] = "axis".into();
            x["size"] = (*n).into();
            if !a.attrs.is_empty() {
                x["attrs"] = Value::Object(a.attrs.clone());
            }
            dims.push(x);
        }
        for (name, n) in sc.grid.spatial_dims().iter().zip(&shape[1 + sc.axes.len()..]) {
            dims.push(json!({"name": name, "kind": "spatial", "size": n}));
        }
        let columns: Vec<Value> = sc
            .catalog
            .columns
            .iter()
            .map(|c| {
                let mut x = column(c, sc.catalog.rows);
                x["name"] = c.name.clone().into();
                if !c.attrs.is_empty() {
                    x["attrs"] = Value::Object(c.attrs.clone());
                }
                x
            })
            .collect();
        let cov = t.coverage(array)?;
        Ok(json!({
            "dataset": d,
            "array": {
                "name": array, "title": style::title(&sc.attrs, array), "dtype": sc.dtype.name(), "fill_value": sc.fill.map(|f| f.to_json()),
                "shape": shape, "chunks": sc.chunks, "levels": sc.levels, "overview": sc.overview, "attrs": sc.attrs,
                "coverage": cov.map(|c| covered(&c, &sc)),
            },
            "dims": dims,
            "catalog": {"rows": sc.catalog.rows, "columns": columns},
            "grid": gulfo_browse::grid_info(&sc.grid),
        }))
    }

    /// The file holding what `read` selects, read directly even when a server answers reads,
    /// and the entry's place in it. None for an analysis.
    fn file(&self, read: &Value) -> Result<Option<(Arc<File>, usize)>> {
        let (t, _) = self.target(read)?;
        let entry = read["entry"].as_u64().unwrap_or(0) as usize;
        let name = read["array"].as_str().unwrap_or_default();
        let member = |c: &Collection| -> Result<Option<(Arc<File>, usize)>> {
            let a = c.array(name).ok_or_else(|| value_err(format!("no array {name:?}")))?;
            let (Some(&m), Some(&local)) = (a.member.get(entry), a.local.get(entry)) else { return Err(value_err("no such entry")) };
            Ok(Some((self.open_file(c.member_paths()[m])?, local)))
        };
        match (&t.kind, t.kind_name()) {
            (Kind::File(f), _) => Ok(Some((f.clone(), entry))),
            (Kind::Collection(c), _) => member(c),
            (Kind::Remote(_), "file") => Ok(Some((self.open_file(&t.location)?, entry))),
            (Kind::Remote(_), "collection") => {
                let opts = ReadOptions { http: self.direct(), ..ReadOptions::default() };
                member(&Collection::open_with(&t.location, self.browser.grids().clone(), opts)?)
            }
            _ => Ok(None),
        }
    }

    fn direct(&self) -> HttpOptions {
        HttpOptions { direct: true, ..self.http.clone() }
    }

    fn open_file(&self, p: &Path) -> Result<Arc<File>> {
        if let Some(f) = self.files.lock().unwrap().get(p) {
            return Ok(f.clone());
        }
        let f = Arc::new(File::open_with(p, self.browser.grids(), &self.direct())?);
        self.files.lock().unwrap().insert(p.to_path_buf(), f.clone());
        Ok(f)
    }

    /// How the file holding what `read` selects stores it: `{file, array, levels}`, or null
    /// for an analysis. `levels` counts the chunks of the selected entry and those stored
    /// beside it, their bytes, and the bytes they decode to.
    pub fn storage(&self, read: &Value) -> Result<Value> {
        let Some((f, entry)) = self.file(read)? else { return Ok(Value::Null) };
        let name = read["array"].as_str().unwrap_or_default();
        let a = f.array(name).ok_or_else(|| value_err(format!("no array {name:?}")))?;
        let s = f.space()?;
        let id = f.identity();
        let mut levels = Vec::new();
        for l in 0..=a.levels {
            let n: Vec<usize> = a.n_chunks(l);
            let count = n[1..].iter().product::<usize>();
            let mut v = json!({"level": l, "shape": a.shape(l), "chunks": count});
            if count <= MAX_CHUNKS && entry < a.n_entries {
                let (mut stored, mut bytes, mut raw) = (0usize, 0u64, 0u64);
                each(&n[1..], |c| {
                    let mut at = vec![entry / a.chunks[0]];
                    at.extend_from_slice(c);
                    let (r, b) = chunk_bytes(a, &at, l)?;
                    if r {
                        stored += 1;
                        bytes += b;
                        raw += (a.chunk_shape(&at, l).iter().product::<usize>() * a.dtype.size()) as u64;
                    }
                    Ok(())
                })?;
                v["stored"] = stored.into();
                v["bytes"] = bytes.into();
                v["raw"] = raw.into();
            }
            levels.push(v);
        }
        Ok(json!({
            "file": {
                "location": f.path.to_string_lossy(), "size": s.size, "live": s.live, "uuid": id.uuid,
                "generation": id.generation, "created_by": id.created_by, "grid": f.grid_def(), "attrs": f.attrs(),
            },
            "array": {
                "chunks": a.chunks, "dims": a.dims(), "entry_chunk": [a.chunks[0], a.n_entries],
                "pipelines": a.pipelines.as_ref().map(|p| p.iter().map(|p| p.to_json()).collect::<Vec<_>>()),
                "range": a.stats.flatten().map(|(a, b)| [a.to_json(), b.to_json()]),
                "meta": a.meta,
            },
            "levels": levels,
        }))
    }

    /// The chunks that hold what `read` selects at `level`: `[{from, to, bytes}]`, with
    /// `from` and `to` the bounds along each spatial dimension. Null for an analysis.
    pub fn chunks(&self, read: &Value, level: usize) -> Result<Value> {
        let Some((f, entry)) = self.file(read)? else { return Ok(Value::Null) };
        let name = read["array"].as_str().unwrap_or_default();
        let a = f.array(name).ok_or_else(|| value_err(format!("no array {name:?}")))?;
        if level > a.levels {
            return Err(value_err(format!("the array has {} overview levels", a.levels)));
        }
        let mut at = vec![entry / a.chunks[0]];
        for (p, c) in read["positions"].as_array().map(Vec::as_slice).unwrap_or_default().iter().zip(&a.chunks[1..]) {
            at.push(p.as_u64().unwrap_or(0) as usize / c);
        }
        let k = at.len();
        let n = a.n_chunks(level);
        if n[k..].iter().product::<usize>() > MAX_CHUNKS {
            return Err(value_err("too many chunks to list"));
        }
        let mut out = Vec::new();
        each(&n[k..], |c| {
            at.truncate(k);
            at.extend_from_slice(c);
            let (stored, bytes) = chunk_bytes(a, &at, level)?;
            let b = &a.chunk_bounds(&at, level)[k..];
            out.push(json!({
                "from": b.iter().map(|b| b.0).collect::<Vec<_>>(), "to": b.iter().map(|b| b.1).collect::<Vec<_>>(),
                "bytes": if stored { Some(bytes) } else { None },
            }));
            Ok(())
        })?;
        Ok(Value::Array(out))
    }
}

fn prefer(exact: bool) -> Prefer {
    if exact { Prefer::Exact } else { Prefer::Speed }
}

/// Whether a chunk is stored, and the bytes of its records.
fn chunk_bytes(a: &Array, at: &[usize], level: usize) -> Result<(bool, u64)> {
    let (whole, slices) = a.chunk_records(at, level)?;
    let n = |r: &Ref| r.length;
    Ok((whole.is_some() || !slices.is_empty(), whole.iter().map(n).chain(slices.iter().map(|s| s.record.length)).sum()))
}

/// Call `f` with each position of an array of `shape`, the last dimension fastest.
fn each(shape: &[usize], mut f: impl FnMut(&[usize]) -> Result<()>) -> Result<()> {
    if shape.contains(&0) {
        return Ok(());
    }
    let mut at = vec![0; shape.len()];
    loop {
        f(&at)?;
        let Some(d) = (0..shape.len()).rev().find(|&d| at[d] + 1 < shape[d]) else { return Ok(()) };
        at[d] += 1;
        at[d + 1..].fill(0);
    }
}

/// A column's type, its number of distinct values, and the values themselves if they're few,
/// else the first and last.
fn column(c: &Column, n: usize) -> Value {
    let mut v = json!({"dtype": c.ty.name()});
    if let Some(tz) = &c.tz {
        v["tz"] = tz.clone().into();
    }
    let mut seen: Vec<Value> = Vec::new();
    let mut keys = std::collections::HashSet::new();
    for i in 0..n {
        let x = cell_json(c, i);
        if keys.insert(x.to_string()) {
            seen.push(x);
        }
    }
    v["distinct"] = seen.len().into();
    if seen.len() > MAX_VALUES {
        v["first"] = seen[0].clone();
        v["last"] = seen[seen.len() - 1].clone();
    } else {
        v["values"] = seen.into();
    }
    v
}

/// The share of an array's (entry, axes) combinations that have data, by its coverage rows.
fn covered(rows: &[Vec<i64>], sc: &Schema) -> f64 {
    let all: f64 = sc.shape(0)[..1 + sc.axes.len()].iter().map(|&n| n as f64).product();
    let some: f64 = rows.iter().map(|r| r.chunks(2).map(|p| (p[1] - p[0]) as f64).product::<f64>()).sum();
    if all > 0.0 { some / all } else { 0.0 }
}

/// A CRS as map libraries need it: `{code, known, proj4?, epsg?, geographic, metres_per_unit}`.
pub fn crs(text: &str) -> Value {
    let c = Crs::parse(text);
    json!({
        "code": c.code, "known": c.known(), "proj4": c.proj4(), "epsg": c.epsg(), "geographic": c.is_geographic(),
        "metres_per_unit": c.metres_per_unit(),
    })
}

/// The styles an array's attributes offer besides its default: `[{name, title, style}]`.
pub fn styles(attrs: &Value) -> Value {
    style::offered(attrs)
        .into_iter()
        .filter_map(|(name, title)| {
            let s = style::resolve_style(attrs, &attrs["styles"][&name]).ok()?;
            Some(json!({"name": name, "title": title, "style": s}))
        })
        .collect()
}
