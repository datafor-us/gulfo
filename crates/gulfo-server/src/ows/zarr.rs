//! Arrays as Zarr v3 stores, whose chunks are read when they're asked for.
//!
//! `/zarr/{dataset}/{array}` is a group with the array, a coordinate per dimension, catalog
//! column and attribute of its cells, and its CRS, as CF and xarray have them. Its overview
//! levels are such groups too, in `overviews`, by the multiscales convention.
//! `/zarr/{dataset}` holds a dataset's arrays.

use std::collections::HashSet;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::Response;
use gulfo::Grid;
use gulfo::data::{DType, Data, Scalar};
use gulfo::grid::crs_json;
use gulfo::table::{ColType, Column, Values};
use serde_json::{Map, Value, json};

use super::cache::Item;
use super::download::{Sending, ranged};
use super::params::{self, Params};
use super::view::View;
use crate::{ApiError, ApiResult, S, Snapshot, cached_get_as};

/// The group an array's levels are in, each by its number.
const LEVELS: &str = "overviews";
/// How hard chunks are compressed: they're made for each request.
const ZSTD: i32 = 1;

/// What a key under an array names.
#[derive(Debug, PartialEq)]
enum Key<'a> {
    Group,
    Overviews,
    Variable(&'a str),
    Chunk(&'a str, Vec<usize>),
}

/// The level, and what there, that the rest of a key names.
fn key<'a>(rest: &[&'a str]) -> Option<(Option<usize>, Key<'a>)> {
    // a number has one form, so that a thing has one key
    let number = |s: &str| s.parse::<usize>().ok().filter(|n| n.to_string() == s);
    match rest {
        [LEVELS, "zarr.json"] => return Some((None, Key::Overviews)),
        [LEVELS, level, rest @ ..] if !matches!(*level, "c") => return Some((Some(number(level)?), within(rest, number)?)),
        _ => {}
    }
    Some((None, within(rest, number)?))
}

fn within<'a>(rest: &[&'a str], number: impl Fn(&str) -> Option<usize>) -> Option<Key<'a>> {
    match rest {
        ["zarr.json"] => Some(Key::Group),
        [name, "zarr.json"] => Some(Key::Variable(name)),
        [name, "c", at @ ..] => Some(Key::Chunk(name, at.iter().map(|s| number(s)).collect::<Option<_>>()?)),
        _ => None,
    }
}

/// Everything under `/zarr/`.
pub async fn handle(State(s): S, method: Method, headers: HeaderMap, uri: Uri) -> ApiResult<Response> {
    let path = params::segments(&uri, "/zarr/")?;
    let sending = Sending::new(&method, &headers);
    let tag = format!("-z{}", env!("CARGO_PKG_VERSION"));
    cached_get_as(s, headers, &tag, move |s| {
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        let (kind, body) = s.zarr(&path)?.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found", "no such key"))?;
        let mut r = ranged(body, sending.range(None));
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
        Ok(r)
    })
    .await
}

/// An array of a store: one of the dataset's, or a coordinate.
struct Variable {
    name: String,
    dtype: &'static str,
    shape: Vec<usize>,
    chunks: Vec<usize>,
    dims: Vec<String>,
    fill: Value,
    attrs: Map<String, Value>,
    /// A coordinate's values as Zarr has them in their one chunk; None for the dataset's own.
    values: Option<Vec<u8>>,
}

impl Variable {
    fn metadata(&self) -> Value {
        let mut codecs = vec![match self.dtype {
            "string" => json!({"name": "vlen-utf8"}),
            _ => json!({"name": "bytes", "configuration": {"endian": "little"}}),
        }];
        codecs.push(json!({"name": "zstd", "configuration": {"level": ZSTD, "checksum": false}}));
        json!({
            "zarr_format": 3,
            "node_type": "array",
            "shape": self.shape,
            "data_type": self.dtype,
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": self.chunks}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
            "fill_value": self.fill,
            "codecs": codecs,
            "dimension_names": self.dims,
            "attributes": self.attrs,
        })
    }

    /// A coordinate from a table's column; None for values of a kind Zarr doesn't have.
    fn coordinate(name: String, dim: &str, c: &Column) -> Option<Variable> {
        let n = c.len();
        let mut attrs = c.attrs.clone();
        let mut since = |u: &str| {
            attrs.insert("units".into(), format!("{u} since 1970-01-01").into());
            attrs.insert("calendar".into(), "proleptic_gregorian".into());
        };
        match &c.ty {
            ColType::Date32 => since("days"),
            ColType::Timestamp(u) => {
                since(unit(u));
                if let Some(z) = &c.tz {
                    attrs.insert("time_zone".into(), z.as_str().into());
                }
            }
            ColType::Duration(u) => {
                attrs.insert("units".into(), unit(u).into());
            }
            ColType::Prim(_) | ColType::String => {}
            _ => return None,
        }
        let (dtype, fill, values) = match &c.values {
            Values::Bytes { lens, data } => {
                let mut out = (n as u32).to_le_bytes().to_vec();
                let mut at = 0;
                for (i, len) in lens.iter().enumerate() {
                    let text = &data[at..at + *len as usize];
                    at += *len as usize;
                    let text = if c.is_valid(i) { text } else { &[] };
                    out.extend((text.len() as u32).to_le_bytes());
                    out.extend(text);
                }
                ("string", "".into(), out)
            }
            Values::Prim(d) => {
                let mut fill = Scalar::Int(0);
                let mut bytes = d.le_bytes().into_owned();
                if c.null_count() > 0 {
                    fill = unused(d, c)?;
                    attrs.insert("_FillValue".into(), fill_attr(d.dtype(), fill));
                    let (one, size) = (Data::filled(d.dtype(), 1, fill).to_le_bytes(), d.dtype().size());
                    for i in (0..n).filter(|&i| !c.is_valid(i)) {
                        bytes[i * size..(i + 1) * size].copy_from_slice(&one);
                    }
                }
                (d.dtype().name(), fill_json(d.dtype(), fill), bytes)
            }
            _ => return None,
        };
        let dims = vec![dim.to_string()];
        Some(Variable { name, dtype, shape: vec![n], chunks: vec![n.max(1)], dims, fill, attrs, values: Some(values) })
    }
}

fn unit(u: &str) -> &'static str {
    match u {
        "s" => "seconds",
        "ms" => "milliseconds",
        "us" => "microseconds",
        _ => "nanoseconds",
    }
}

/// A value that no row of a column has, to stand for null; None when there's none.
fn unused(d: &Data, c: &Column) -> Option<Scalar> {
    if d.dtype().is_float() {
        return Some(Scalar::Float(f64::NAN));
    }
    let bits = 8 * d.dtype().size() as u32;
    let mut tries: Vec<Scalar> = match d.dtype() {
        DType::Bool => return None,
        DType::Int8 | DType::Int16 | DType::Int32 | DType::Int64 => vec![Scalar::Int(i64::MIN >> (64 - bits)), Scalar::Int(-1)],
        _ => vec![Scalar::UInt(u64::MAX >> (64 - bits))],
    };
    tries.extend((0..=c.len() as i64).map(Scalar::Int).filter(|s| s.for_dtype(d.dtype()).is_ok()));
    let used: HashSet<i128> = (0..c.len()).filter(|&i| c.is_valid(i)).map(|i| whole(d.scalar(i))).collect();
    tries.into_iter().find(|s| !used.contains(&whole(*s)))
}

fn whole(s: Scalar) -> i128 {
    match s {
        Scalar::Bool(b) => b.into(),
        Scalar::Int(i) => i.into(),
        Scalar::UInt(u) => u.into(),
        Scalar::Float(f) => f as i128,
    }
}

/// A fill value as an array's metadata gives it.
fn fill_json(t: DType, s: Scalar) -> Value {
    match (t, s) {
        (DType::Bool, s) => (whole(s) != 0).into(),
        (t, s) if t.is_float() => Scalar::Float(s.as_f64()).to_json(),
        (_, Scalar::UInt(u)) => u.into(),
        (_, s) => (whole(s) as i64).into(),
    }
}

/// The same as xarray has it among the attributes, which is what makes it mask values.
fn fill_attr(t: DType, s: Scalar) -> Value {
    if t.is_float() { base64(&s.as_f64().to_le_bytes()).into() } else { fill_json(t, s) }
}

fn base64(b: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = c.iter().enumerate().fold(0u32, |n, (i, x)| n | u32::from(*x) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= c.len() { DIGITS[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

fn numbers(d: Data) -> Column {
    Column::new("", ColType::Prim(d.dtype()), Values::Prim(d))
}

/// The conventions (zarr.dev) that a node's attributes follow.
fn conventions(names: &[&str]) -> Value {
    let of = |n: &&str| {
        let (uuid, about) = match *n {
            "multiscales" => ("d35379db-88df-4056-af3a-620245f8e347", "Multiscale layout of zarr datasets"),
            "spatial" => ("689b58e2-cf7b-45e0-9fff-9cfc0883d6b4", "Spatial coordinate information"),
            _ => ("f17cb550-5864-4468-aeb7-f3180cfb622f", "Coordinate reference system information for geospatial data"),
        };
        json!({
            "schema_url": format!("https://raw.githubusercontent.com/zarr-conventions/{n}/refs/tags/v0.1/schema.json"),
            "spec_url": format!("https://github.com/zarr-conventions/{n}/blob/v0.1/README.md"),
            "uuid": uuid, "name": n, "description": about,
        })
    };
    names.iter().map(of).collect()
}

fn group(attrs: Map<String, Value>, consolidated: Option<Map<String, Value>>) -> Value {
    let mut g = json!({"zarr_format": 3, "node_type": "group", "attributes": attrs});
    if let Some(m) = consolidated {
        g["consolidated_metadata"] = json!({"kind": "inline", "must_understand": false, "metadata": m});
    }
    g
}

fn object(v: Value) -> Map<String, Value> {
    if let Value::Object(m) = v { m } else { Map::new() }
}

/// Attributes that say where a level of the view's array is, by the proj and spatial
/// conventions.
fn placed(v: &View, level: usize) -> Map<String, Value> {
    let mut a = Map::new();
    let mut follows = vec![];
    match crs_json(v.schema.grid.crs()) {
        Ok(Value::String(s)) => a.insert("proj:code".into(), s.into()),
        Ok(j) => a.insert("proj:projjson".into(), j),
        Err(_) => None,
    };
    if !a.is_empty() {
        follows.push("proj");
    }
    if let Grid::Regular(g) = &*v.schema.grid {
        follows.push("spatial");
        a.insert("spatial:dimensions".into(), json!(["y", "x"]));
        a.insert("spatial:transform".into(), json!(g.level_transform(level)));
        a.insert("spatial:shape".into(), json!(g.spatial_shape(level)));
        if let Ok(Some(b)) = v.extent() {
            a.insert("spatial:bbox".into(), json!(b));
        }
    }
    a.insert("zarr_conventions".into(), conventions(&follows));
    a
}

/// A group's attributes: the dataset's, and where a level of its array is.
fn about(v: &View, level: usize) -> Map<String, Value> {
    let mut a = object(v.target.as_dataset().attrs());
    a.insert("title".into(), v.title().into());
    a.insert("Conventions".into(), "CF-1.11".into());
    a.extend(placed(v, level));
    a
}

/// A dimension named after the one column that tells a catalog's rows apart, if it has such.
fn entry_column(v: &View) -> Option<&Column> {
    let mut cols = v.schema.catalog.columns.iter().filter(|c| !matches!(c.ty, ColType::List(_) | ColType::Binary | ColType::Null));
    let c = cols.next().filter(|_| cols.next().is_none())?;
    let mut seen = HashSet::new();
    let distinct = (0..c.len()).all(|i| c.is_valid(i) && seen.insert(gulfo::library::cell_json(c, i).to_string()));
    distinct.then_some(c)
}

/// The shape of the array's chunks at a level: those it's stored in, or parts of them where
/// they hold more than `most` values.
fn chunk_shape(v: &View, level: usize, most: usize) -> Vec<usize> {
    let mut c: Vec<usize> = v.schema.chunks.iter().zip(v.schema.shape(level)).map(|(c, n)| (*c).min(n).max(1)).collect();
    while c.iter().fold(1usize, |n, c| n.saturating_mul(*c)) > most.max(1) {
        let largest = c.iter_mut().max().expect("a dimension");
        *largest = largest.div_ceil(2);
    }
    c
}

/// The array at a level, in chunks of at most `most` values, and its coordinates.
fn variables(v: &View, level: usize, most: usize) -> ApiResult<Vec<Variable>> {
    let sc = &v.schema;
    let own = ["entry", "y", "x", "cell", "spatial_ref", LEVELS, &v.array];
    let mut taken: HashSet<String> = own.iter().map(|n| n.to_string()).collect();
    // a name is a part of a key
    let mut named = |n: &str, clash: &str| {
        let mut n = n.replace('/', "_");
        while taken.contains(&n) || matches!(n.as_str(), "." | ".." | "zarr.json" | "c") || n.starts_with("__") {
            n = format!("{clash}_{n}");
        }
        taken.insert(n.clone());
        n
    };
    let mut coords = vec![];
    let index = entry_column(v).map(|c| &c.name);
    let mut dims = vec!["entry".to_string()];
    for c in &sc.catalog.columns {
        let name = named(&c.name, "dim");
        if index == Some(&c.name) {
            dims[0] = name.clone();
        }
        coords.extend(Variable::coordinate(name, &dims[0], c));
    }
    if dims[0] == "entry" {
        // GDAL looks for every dimension's
        let at = numbers(Data::Int64((0..sc.catalog.rows as i64).collect()));
        coords.extend(Variable::coordinate("entry".into(), "entry", &at));
    }
    for a in &sc.axes {
        let name = named(&a.name, "dim");
        let values = Column { attrs: a.attrs.clone().into_iter().chain(a.values.attrs.clone()).collect(), ..a.values.clone() };
        coords.extend(Variable::coordinate(name.clone(), &name, &values));
        dims.push(name);
    }
    dims.extend(sc.grid.spatial_dims().iter().map(|d| d.to_string()));
    let mut place = object(json!({"spatial_ref": sc.grid.crs()}));
    let mut add = |name: &str, values: Column, about: &[(&str, &str)]| {
        // a regular grid's rows, or else columns or cells
        let dim = dims.iter().find(|d| *d == "y" && name == "y").or(dims.last()).expect("a dimension");
        let mut c = Variable::coordinate(name.into(), dim, &values);
        if let Some(c) = &mut c {
            c.attrs.extend(about.iter().map(|(k, x)| (k.to_string(), (*x).into())));
        }
        coords.extend(c);
    };
    let geographic = sc.grid.is_geographic();
    let axis = |x: bool| match (geographic, x) {
        (true, true) => ("longitude", "degrees_east"),
        (true, false) => ("latitude", "degrees_north"),
        (false, true) => ("projection_x_coordinate", ""),
        (false, false) => ("projection_y_coordinate", ""),
    };
    let about = |x: bool| {
        let (name, units) = axis(x);
        [("standard_name", name), ("units", units)].into_iter().filter(|(_, u)| !u.is_empty()).collect::<Vec<_>>()
    };
    if let Grid::Regular(g) = &*sc.grid {
        let [a, b, c, d, e, f] = g.level_transform(level);
        let (h, w) = g.spatial_shape(level);
        // as GDAL orders them
        place.insert("GeoTransform".into(), [c, a, b, f, d, e].map(|x| x.to_string()).join(" ").into());
        if b == 0.0 && d == 0.0 {
            let along = |n: usize, step: f64, from: f64| numbers(Data::Float64((0..n).map(|i| step * (i as f64 + 0.5) + from).collect()));
            for (name, values) in [("y", along(h, e, f)), ("x", along(w, a, c))] {
                let mut of = about(name == "x");
                of.push(("axis", if name == "x" { "X" } else { "Y" }));
                add(name, values, &of);
            }
        }
    } else if let Some((g, only)) = v.cells() {
        let at: Vec<usize> = only.map_or_else(|| (0..g.counts.get(level).copied().unwrap_or(0)).collect(), <[usize]>::to_vec);
        let t = g.cell_columns(level, Some(&["id", "x", "y"]))?;
        match t.column("id") {
            Some(ids) => add("cell", ids.take(&at), &[("long_name", "cell id")]),
            None => {
                add("cell", numbers(Data::Int64(at.iter().map(|&i| i as i64).collect())), &[("long_name", "place in the overview level")])
            }
        }
        for n in ["x", "y"] {
            if let Some(c) = t.column(n) {
                add(n, c.take(&at), &about(n == "x"));
            }
        }
        for c in &g.attributes(level)?.columns {
            add(&named(&c.name, "cell"), c.take(&at), &[]);
        }
    }
    let scalar = 0i32.to_le_bytes().to_vec();
    coords.push(Variable {
        name: "spatial_ref".into(),
        dtype: "int32",
        shape: vec![],
        chunks: vec![],
        dims: vec![],
        fill: 0.into(),
        attrs: place,
        values: Some(scalar),
    });

    let mut attrs = object(sc.attrs.clone());
    if let Some(f) = sc.fill {
        attrs.insert("_FillValue".into(), fill_attr(sc.dtype, f));
    }
    // a dimension's own coordinate needs no mention, and names are parted by spaces
    let others: Vec<&str> =
        coords.iter().map(|c| c.name.as_str()).filter(|n| !dims.iter().any(|d| d == n) && !n.contains(char::is_whitespace)).collect();
    attrs.insert("coordinates".into(), others.join(" ").into());
    attrs.insert("grid_mapping".into(), "spatial_ref".into());
    // GDAL's
    match (v.crs.epsg(), crs_json(sc.grid.crs())) {
        (Some(n), _) => attrs.insert("_CRS".into(), json!({"url": format!("http://www.opengis.net/def/crs/EPSG/0/{n}")})),
        (None, Ok(j)) if j.is_object() => attrs.insert("_CRS".into(), json!({"projjson": j})),
        _ => None,
    };
    attrs.extend(placed(v, level));
    let shape = sc.shape(level);
    let array = Variable {
        name: v.array.clone(),
        dtype: sc.dtype.name(),
        shape,
        chunks: chunk_shape(v, level, most),
        dims,
        fill: fill_json(sc.dtype, sc.fill.unwrap_or(Scalar::Int(0))),
        attrs,
        values: None,
    };
    coords.insert(0, array);
    Ok(coords)
}

impl Snapshot {
    /// The content type and value of a key of the library's stores; None when there's no such.
    fn zarr(&self, path: &[&str]) -> ApiResult<Option<(&'static str, Bytes)>> {
        const JSON: &str = "application/json";
        let most = self.base.cfg.max_elements;
        let kept = |make: &dyn Fn() -> ApiResult<Option<Vec<u8>>>| -> ApiResult<Option<Bytes>> {
            let name = format!("zarr|{}|{}", self.revision, json!(path));
            // an empty one stands for none
            let item = self.base.maps.or_make(&name, || Ok(Item::Bytes(make()?.unwrap_or_default().into())))?;
            Ok(if let Item::Bytes(b) = item { Some(b).filter(|b| !b.is_empty()) } else { None })
        };
        // a dataset's id may begin with another's
        for n in (1..path.len()).rev() {
            let id = path[..n].join("/");
            if self.lib.dataset_by_id(&id)?.is_none() {
                continue;
            }
            let rest = &path[n..];
            if rest == ["zarr.json"] {
                return Ok(kept(&|| Ok(Some(self.dataset_group(&id)?.to_string().into())))?.map(|b| (JSON, b)));
            }
            let [array, rest @ ..] = rest else { continue };
            let Some((level, key)) = key(rest) else { continue };
            let v = match self.view(&id, array, &Params(vec![])) {
                Ok(v) => v,
                Err(e) if e.status == StatusCode::NOT_FOUND => continue,
                Err(e) => return Err(e),
            };
            let (within, level) = (level.is_some(), level.unwrap_or(0));
            if level > v.schema.levels || (v.schema.levels == 0 && (within || key == Key::Overviews)) {
                return Ok(None);
            }
            return Ok(match key {
                Key::Group => kept(&|| Ok(Some(array_group(&v, level, most)?.0.to_string().into())))?.map(|b| (JSON, b)),
                Key::Overviews => kept(&|| Ok(Some(overviews(&v, most)?.to_string().into())))?.map(|b| (JSON, b)),
                Key::Variable(name) => {
                    let find = || Ok(variables(&v, level, most)?.iter().find(|x| x.name == name).map(|x| x.metadata().to_string().into()));
                    kept(&find)?.map(|b| (JSON, b))
                }
                Key::Chunk(name, at) if name == v.array => self.zarr_chunk(&v, level, &at)?.map(|b| (OCTETS, b)),
                Key::Chunk(name, at) => {
                    let find = || {
                        let x = variables(&v, level, most)?.into_iter().find(|x| x.name == name && x.shape.len() == at.len());
                        x.filter(|_| at.iter().all(|&i| i == 0)).and_then(|x| x.values).map(|b| squeeze(&b)).transpose()
                    };
                    kept(&find)?.map(|b| (OCTETS, b))
                }
            });
        }
        Ok(None)
    }

    /// The group of a dataset, with all that's under it but overviews.
    fn dataset_group(&self, id: &str) -> ApiResult<Value> {
        let target = self.target(json!({"id": id}).as_object().expect("an object"))?;
        let most = self.base.cfg.max_elements;
        let mut nodes = Map::new();
        let mut title = None;
        for a in target.array_names() {
            let made = self.view(id, &a, &Params(vec![])).and_then(|v| Ok((array_group(&v, 0, most)?, v)));
            match made {
                Ok(((mut g, inside), v)) => {
                    g.as_object_mut().expect("an object").remove("consolidated_metadata");
                    nodes.insert(a.clone(), g);
                    nodes.extend(inside.into_iter().map(|(k, x)| (format!("{a}/{k}"), x)));
                    title.get_or_insert_with(|| v.dataset_title());
                }
                Err(e) => self.left_out(&format!("{id}/{a}"), &e),
            }
        }
        let mut attrs = object(target.as_dataset().attrs());
        attrs.extend(title.map(|t| ("title".to_string(), t.into())));
        Ok(group(attrs, Some(nodes)))
    }

    /// Chunk `at` of the array at a level; None when there's no such, or no data in it.
    fn zarr_chunk(&self, v: &View, level: usize, at: &[usize]) -> ApiResult<Option<Bytes>> {
        let sc = &v.schema;
        let shape = sc.shape(level);
        let chunks = chunk_shape(v, level, self.base.cfg.max_elements);
        let there =
            at.len() == shape.len() && at.iter().zip(&chunks).zip(&shape).all(|((i, c), n)| i.checked_mul(*c).is_some_and(|k| k < *n));
        if !there {
            return Ok(None);
        }
        self.timed()?;
        let idx: Vec<Vec<usize>> = at.iter().zip(&chunks).zip(&shape).map(|((i, c), n)| (i * c..((i + 1) * c).min(*n)).collect()).collect();
        let a = v.target.read(&v.array, &idx, level, Default::default())?;
        if sc.fill.is_some_and(|f| a.data.all_fill(f)) {
            return Ok(None);
        }
        self.timed()?;
        if a.shape == chunks {
            return Ok(Some(squeeze(&a.data.le_bytes())?.into()));
        }
        // one at the end is filled up
        let size = sc.dtype.size();
        let mut out = Data::filled(sc.dtype, chunks.iter().product(), sc.fill.unwrap_or(Scalar::Int(0))).to_le_bytes();
        let row = a.shape.last().expect("a dimension") * size;
        for (k, from) in a.data.le_bytes().chunks(row).enumerate() {
            let (mut k, mut to, mut stride) = (k, 0, *chunks.last().expect("a dimension"));
            for d in (0..chunks.len() - 1).rev() {
                to += k % a.shape[d] * stride;
                k /= a.shape[d];
                stride *= chunks[d];
            }
            out[to * size..to * size + row].copy_from_slice(from);
        }
        Ok(Some(squeeze(&out)?.into()))
    }
}

/// What chunks are sent as.
pub const OCTETS: &str = "application/octet-stream";

fn squeeze(b: &[u8]) -> ApiResult<Vec<u8>> {
    zstd::bulk::compress(b, ZSTD).map_err(|e| ApiError::from(gulfo::Error::from(e)))
}

/// The group of an array at a level, and the metadata of what's in it.
fn array_group(v: &View, level: usize, most: usize) -> ApiResult<(Value, Map<String, Value>)> {
    let nodes: Map<String, Value> = variables(v, level, most)?.iter().map(|x| (x.name.clone(), x.metadata())).collect();
    Ok((group(about(v, level), Some(nodes.clone())), nodes))
}

/// The group of an array's levels, from the whole array to the coarsest overview.
fn overviews(v: &Arc<View>, most: usize) -> ApiResult<Value> {
    let mut nodes = Map::new();
    let mut layout = vec![];
    for level in 0..=v.schema.levels {
        let (mut g, inside) = array_group(v, level, most)?;
        g.as_object_mut().expect("an object").remove("consolidated_metadata");
        nodes.insert(level.to_string(), g);
        nodes.extend(inside.into_iter().map(|(k, x)| (format!("{level}/{k}"), x)));
        let mut l = json!({"asset": level.to_string()});
        if let Grid::Regular(g) = &*v.schema.grid {
            let scale = if level == 0 { 1.0 } else { 2.0 };
            l["transform"] = json!({"scale": [scale, scale]});
            if level > 0 {
                l["derived_from"] = (level - 1).to_string().into();
            }
            l["spatial:transform"] = json!(g.level_transform(level));
            l["spatial:shape"] = json!(g.spatial_shape(level));
        }
        layout.push(l);
    }
    let mut attrs = about(v, 0);
    for k in ["spatial:transform", "spatial:shape"] {
        attrs.remove(k);
    }
    let mut scales = json!({"layout": layout});
    if let Some(m) = &v.schema.overview {
        scales["resampling_method"] = if m == "mean" { "average" } else { m }.into();
    }
    attrs.insert("multiscales".into(), scales);
    let mut follows = vec!["multiscales", "proj"];
    if matches!(&*v.schema.grid, Grid::Regular(_)) {
        follows.push("spatial");
    }
    attrs.insert("zarr_conventions".into(), conventions(&follows));
    Ok(group(attrs, Some(nodes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(key(&["zarr.json"]), Some((None, Key::Group)));
        assert_eq!(key(&["v", "zarr.json"]), Some((None, Key::Variable("v"))));
        assert_eq!(key(&["v", "c", "0", "12"]), Some((None, Key::Chunk("v", vec![0, 12]))));
        assert_eq!(key(&["spatial_ref", "c"]), Some((None, Key::Chunk("spatial_ref", vec![]))));
        assert_eq!(key(&["overviews", "zarr.json"]), Some((None, Key::Overviews)));
        assert_eq!(key(&["overviews", "1", "zarr.json"]), Some((Some(1), Key::Group)));
        assert_eq!(key(&["overviews", "1", "v", "c", "0"]), Some((Some(1), Key::Chunk("v", vec![0]))));
        for k in
            [&[][..], &["v"], &[".zmetadata"], &["v", ".zarray"], &["v", "c", "01"], &["v", "c", "-1"], &["overviews", "x", "zarr.json"]]
        {
            assert_eq!(key(k), None, "{k:?}");
        }
    }

    #[test]
    fn fills() {
        assert_eq!(base64(&f64::NAN.to_le_bytes()), "AAAAAAAA+H8=");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(fill_json(DType::UInt64, Scalar::UInt(u64::MAX)), json!(u64::MAX));
        assert_eq!(fill_json(DType::Bool, Scalar::Int(0)), json!(false));
        let mut c = numbers(Data::Int8(vec![-128, -1, 0, 5]));
        c.validity = Some(vec![true, true, true, false]);
        let Values::Prim(d) = &c.values else { panic!() };
        assert_eq!(whole(unused(d, &c).unwrap()), 1);
        let v = Variable::coordinate("n".into(), "n", &c).unwrap();
        assert_eq!((v.attrs["_FillValue"].clone(), v.values), (json!(1), Some(vec![128, 255, 0, 1])));
    }
}
