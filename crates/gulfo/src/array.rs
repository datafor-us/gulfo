//! Arrays (SPEC §2.3, §4): metadata, chunk and slice indexes, reads and writes.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::cache;
use crate::codecs::{self, Pipeline, Selection, decode, decode_box, encode_best};
use crate::container::{
    Ref, Source, Writer, chunk_payload, parse_chunk_payload, parse_slice_payload, read_record, read_typed, slice_payload,
};
use crate::coverage::{self, CovBox};
use crate::data::{DType, Data, DataMut, NdArray, NdRef, Scalar, SharedOut, strides};
use crate::error::{Result, bail, format_err, value_err};
use crate::grid::Grid;
use crate::overview::{Method, aggregate_irregular, aggregate_regular};
use crate::table::{self, Column, Table, Values};

/// Cap on the chunks one index page describes: every axis and spatial chunk of an entry
/// chunk (SPEC §6.3). Writers make far smaller pages; a file over it is rejected.
pub const MAX_PAGE_CHUNKS: usize = 1 << 24;

/// A named axis: its values (a one-column table) and whether they are strictly increasing.
#[derive(Clone, Debug)]
pub struct Axis {
    pub name: String,
    pub sorted: bool,
    pub values: Column,
    /// Table type name of the values.
    pub dtype: String,
    /// The BLOB holding the values, once written.
    pub values_ref: Option<Ref>,
    /// The interval each value stands for: `start` and `end` columns of the values' type.
    pub bounds: Option<(Column, Column)>,
    /// The BLOB holding the bounds, once written.
    pub bounds_ref: Option<Ref>,
    pub attrs: Map<String, Value>,
    /// Keys this writer doesn't know, kept across commits (SPEC §2.6).
    pub extra: Map<String, Value>,
}

const AXIS_KEYS: &[&str] = &["name", "dtype", "sorted", "values", "bounds", "attrs"];

/// Array keys this implementation writes; others are carried over (SPEC §2.6).
const ARRAY_KEYS: &[&str] = &[
    "id",
    "dtype",
    "fill_value",
    "dims",
    "axes",
    "shape",
    "chunks",
    "catalog",
    "coverage",
    "pipelines",
    "codec_selection",
    "fallback",
    "overview",
    "index",
    "stats",
    "shared_chunks",
    "requires",
    "attrs",
    "name",
];

/// A named axis for `ArraySpec`.
#[derive(Clone, Debug)]
pub struct AxisSpec {
    pub name: String,
    pub values: Column,
    /// None: detect (strictly increasing values make a sorted axis).
    pub sorted: Option<bool>,
    /// `(start, end)` of each value's interval, of the values' type (SPEC §2.4).
    pub bounds: Option<(Column, Column)>,
    pub attrs: Map<String, Value>,
}

impl AxisSpec {
    pub fn new(name: &str, values: Column, sorted: Option<bool>) -> AxisSpec {
        AxisSpec { name: name.to_string(), values, sorted, bounds: None, attrs: Map::new() }
    }

    pub fn bounds(mut self, start: Column, end: Column) -> AxisSpec {
        self.bounds = Some((start, end));
        self
    }

    pub fn attrs(mut self, attrs: Map<String, Value>) -> AxisSpec {
        self.attrs = attrs;
        self
    }
}

impl Axis {
    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read an axis definition `{name, sorted, values[, bounds, attrs]}` whose values are a
    /// table BLOB.
    pub(crate) fn read(a: &Value, src: &dyn Source) -> Result<Axis> {
        let name = a.get("name").and_then(Value::as_str).ok_or_else(|| format_err("axis has no name"))?.to_string();
        let r = Ref::opt(a, "values")?.ok_or_else(|| format_err(format!("axis {name:?} has no values")))?;
        let t = table::decode(&read_record(src, r)?)?;
        let values = t.column(&name).cloned().ok_or_else(|| format_err(format!("axis {name:?} values table has no {name:?} column")))?;
        let dtype = a.get("dtype").and_then(Value::as_str).map(String::from).unwrap_or_else(|| values.ty.name());
        let bounds_ref = Ref::opt(a, "bounds")?;
        let bounds = match bounds_ref {
            Some(br) => {
                let t = table::decode(&read_record(src, br)?)?;
                let col = |n: &str| t.column(n).cloned().ok_or_else(|| format_err(format!("axis {name:?} bounds have no {n:?} column")));
                let b = (col("start")?, col("end")?);
                if b.0.ty != values.ty || b.1.ty != values.ty || t.rows != values.len() {
                    bail!("axis {name:?} bounds don't match its values");
                }
                Some(b)
            }
            None => None,
        };
        let attrs = match a.get("attrs") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(_) => bail!("axis {name:?} attrs must be an object"),
        };
        Ok(Axis {
            name,
            sorted: a.get("sorted").and_then(Value::as_bool).unwrap_or(false),
            values,
            dtype,
            values_ref: Some(r),
            bounds,
            bounds_ref,
            attrs,
            extra: a
                .as_object()
                .map(|o| o.iter().filter(|(k, _)| !AXIS_KEYS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default(),
        })
    }

    /// A new axis; `sorted` None detects a strictly increasing one.
    pub(crate) fn new(spec: AxisSpec) -> Result<Axis> {
        let AxisSpec { name, mut values, sorted, bounds, attrs } = spec;
        let name = name.as_str();
        values.name = name.to_string();
        if values.null_count() > 0 {
            return Err(value_err(format!("axis {name:?} values must not be null")));
        }
        let keys = axis_keys(&values)?;
        let increasing = keys.windows(2).all(|w| w[0] < w[1]);
        let sorted = sorted.unwrap_or(increasing);
        if sorted && !increasing {
            return Err(value_err(format!("sorted axis {name:?} must be strictly increasing")));
        }
        check_unique(name, &keys)?;
        let dtype = values.ty.name();
        let bounds = bounds.map(|b| check_bounds(name, &values, b)).transpose()?;
        Ok(Axis { name: name.to_string(), sorted, values, dtype, values_ref: None, bounds, bounds_ref: None, attrs, extra: Map::new() })
    }

    fn extend(&mut self, values: &Column, bounds: Option<(&Column, &Column)>) -> Result<()> {
        // a writer that extends an axis with bounds writes new bounds too (SPEC §2.4)
        let bounds = match (&self.bounds, bounds) {
            (Some(old), Some((s, e))) => {
                let (s, e) = check_bounds(&self.name, values, (s.clone(), e.clone()))?;
                let (mut s0, mut e0) = old.clone();
                s0.values.append(s.values)?;
                e0.values.append(e.values)?;
                Some((s0, e0))
            }
            (None, None) => None,
            (Some(_), None) => return Err(value_err(format!("axis {:?} has bounds: extend it with bounds", self.name))),
            (None, Some(_)) => return Err(value_err(format!("axis {:?} has no bounds", self.name))),
        };
        if values.ty != self.values.ty {
            return Err(value_err(format!("axis {:?} has type {}, not {}", self.name, self.values.ty.name(), values.ty.name())));
        }
        if values.null_count() > 0 {
            return Err(value_err(format!("axis {:?} values must not be null", self.name)));
        }
        let mut new = self.values.clone();
        new.values.append(values.values.clone())?;
        let keys = axis_keys(&new)?;
        if self.sorted && !keys.windows(2).all(|w| w[0] < w[1]) {
            return Err(value_err(format!("sorted axis {:?} can only be extended with later values", self.name)));
        }
        check_unique(&self.name, &keys)?;
        self.values = new;
        self.values_ref = None;
        if bounds.is_some() {
            self.bounds = bounds;
            self.bounds_ref = None;
        }
        Ok(())
    }

    /// The axis values as a table BLOB payload.
    pub(crate) fn bytes(&self, w: &Writer) -> Result<Vec<u8>> {
        table::encode_for(w, &Table { rows: self.len(), columns: vec![self.values.clone()] }, None)
    }

    /// The bounds table BLOB payload, if the axis has bounds.
    pub(crate) fn bounds_bytes(&self, w: &Writer) -> Result<Option<Vec<u8>>> {
        let Some((s, e)) = &self.bounds else { return Ok(None) };
        Ok(Some(table::encode_for(w, &Table { rows: self.len(), columns: vec![s.clone(), e.clone()] }, None)?))
    }

    /// The axis's manifest entry.
    pub(crate) fn to_json(&self) -> Value {
        let mut m = json!({"name": self.name, "dtype": self.dtype, "sorted": self.sorted, "values": self.values_ref.map_or(Value::Null, Ref::to_json)});
        if let Some(r) = self.bounds_ref {
            m["bounds"] = r.to_json();
        }
        if !self.attrs.is_empty() {
            m["attrs"] = Value::Object(self.attrs.clone());
        }
        for (k, v) in &self.extra {
            m[k] = v.clone();
        }
        m
    }

    /// Write the values and bounds BLOBs.
    pub(crate) fn write(&mut self, w: &Writer) -> Result<()> {
        self.values_ref = Some(w.write_record(b"BLOB", &self.bytes(w)?)?);
        self.bounds_ref = self.bounds_bytes(w)?.map(|b| w.write_record(b"BLOB", &b)).transpose()?;
        Ok(())
    }
}

/// Bounds of `values`: no nulls, the values' type, one row per value; named `start`, `end`.
fn check_bounds(name: &str, values: &Column, (mut s, mut e): (Column, Column)) -> Result<(Column, Column)> {
    for c in [&s, &e] {
        if c.ty != values.ty || c.len() != values.len() || c.null_count() > 0 {
            return Err(value_err(format!("axis {name:?} bounds must be {} non-null {} values", values.len(), values.ty.name())));
        }
    }
    s.name = "start".into();
    e.name = "end".into();
    Ok((s, e))
}

/// Comparable axis values.
#[derive(Clone, Debug, PartialEq, PartialOrd)]
enum AxisKey {
    Int(i64),
    UInt(u64),
    Float(f64),
    Bytes(Vec<u8>),
}

fn axis_keys(c: &Column) -> Result<Vec<AxisKey>> {
    Ok(match &c.values {
        Values::Prim(Data::UInt64(v)) => v.iter().map(|&x| AxisKey::UInt(x)).collect(),
        Values::Prim(d) if d.dtype().is_float() => d.to_f64().into_iter().map(AxisKey::Float).collect(),
        Values::Prim(_) => c.values.as_i64().unwrap_or_default().into_iter().map(AxisKey::Int).collect(),
        Values::Bytes { lens, data } => {
            let o = Values::offsets(lens);
            (0..lens.len()).map(|i| AxisKey::Bytes(data[o[i]..o[i + 1]].to_vec())).collect()
        }
        _ => return Err(value_err(format!("axis values of type {} are not supported", c.ty.name()))),
    })
}

fn check_unique(name: &str, keys: &[AxisKey]) -> Result<()> {
    if keys.iter().any(|x| matches!(x, AxisKey::Float(f) if f.is_nan())) {
        return Err(value_err(format!("axis {name:?} values must not be NaN")));
    }
    let mut k: Vec<&AxisKey> = keys.iter().collect();
    k.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    if k.windows(2).any(|w| w[0] == w[1]) {
        return Err(value_err(format!("axis {name:?} values must be unique")));
    }
    Ok(())
}

fn ravel(rest: &[usize], shape: &[usize]) -> usize {
    rest.iter().zip(strides(shape)).map(|(c, s)| c * s).sum()
}

fn unravel(mut k: usize, shape: &[usize]) -> Vec<usize> {
    let mut out = vec![0; shape.len()];
    for i in (0..shape.len()).rev() {
        out[i] = k % shape[i].max(1);
        k /= shape[i].max(1);
    }
    out
}

/// Column names of the coverage table of an array with `k` axes (SPEC §2.5).
pub(crate) fn coverage_names(k: usize) -> Vec<String> {
    let mut n = vec!["start_0".to_string(), "stop_0".to_string()];
    for i in 1..=k {
        n.push(format!("start_{i}"));
        n.push(format!("stop_{i}"));
    }
    n
}

/// Column names of a page directory of an array with `k` axes (SPEC §4.6).
pub(crate) fn directory_names(k: usize) -> Vec<String> {
    let mut n: Vec<String> = ["chunks_offset", "chunks_length", "slices_offset", "slices_length"].map(String::from).to_vec();
    n.extend((1..=k).map(|i| format!("n_{i}")));
    n
}

/// Column names of a slice index page of an array with `nd` dimensions (SPEC §4.6).
pub(crate) fn slice_names(nd: usize) -> Vec<String> {
    let mut n = Vec::with_capacity(3 * nd + 2);
    for p in ["chunk", "start", "shape"] {
        n.extend((0..nd).map(|i| format!("{p}_{i}")));
    }
    n.push("offset".into());
    n.push("length".into());
    n
}

/// Statistics of an index entry (SPEC §4.6) as three words: the number of valid values (-1
/// when unknown), then the smallest and largest of them as `scalar_bits` (0 when none).
pub(crate) type StatWords = [i64; 3];
pub(crate) const UNKNOWN: StatWords = [-1, 0, 0];

fn scalar_bits(s: Scalar) -> i64 {
    match s {
        Scalar::Bool(b) => b as i64,
        Scalar::Int(i) => i,
        Scalar::UInt(u) => u as i64,
        Scalar::Float(f) => f.to_bits() as i64,
    }
}

fn bits_scalar(dtype: DType, b: i64) -> Scalar {
    match dtype {
        DType::Bool => Scalar::Bool(b != 0),
        DType::Float32 | DType::Float64 => Scalar::Float(f64::from_bits(b as u64)),
        DType::UInt8 | DType::UInt16 | DType::UInt32 | DType::UInt64 => Scalar::UInt(b as u64),
        _ => Scalar::Int(b),
    }
}

pub(crate) fn stat_words(valid: usize, min_max: Option<(Scalar, Scalar)>) -> StatWords {
    match min_max {
        Some((a, b)) if valid > 0 => [valid as i64, scalar_bits(a), scalar_bits(b)],
        _ => [0, 0, 0],
    }
}

/// The `min`, `max` and `valid` columns of a page, one row per entry of `words`; None when
/// an entry with a record (`has_record`) has no statistics, as a page has them for every
/// such entry or not at all.
fn stat_columns(dtype: DType, words: &[i64], has_record: impl Fn(usize) -> bool) -> Option<Vec<Column>> {
    let w = words.as_chunks::<3>().0;
    if w.iter().enumerate().any(|(i, x)| x[0] < 0 && has_record(i)) {
        return None;
    }
    let known = |x: &StatWords| x[0] > 0;
    let col = |name: &str, j: usize| {
        let v: Vec<Scalar> = w.iter().map(|x| if known(x) { bits_scalar(dtype, x[j]) } else { Scalar::Int(0) }).collect();
        let mut c = Column::new(name, table::ColType::Prim(dtype), Values::Prim(Data::from_scalars(dtype, &v)));
        let validity: Vec<bool> = w.iter().map(known).collect();
        c.validity = validity.iter().any(|b| !b).then_some(validity);
        c
    };
    let valid = w.iter().map(|x| x[0].max(0)).collect();
    Some(vec![col("min", 1), col("max", 2), Column::new("valid", table::ColType::Prim(DType::Int64), Values::Prim(Data::Int64(valid)))])
}

/// The statistics of a decoded page as `StatWords` per row, or None when it has none.
fn page_stats(t: &Table, dtype: DType) -> Result<Option<Vec<i64>>> {
    let names = ["min", "max", "valid"];
    match names.iter().filter(|n| t.column(n).is_some()).count() {
        0 => return Ok(None),
        3 => {}
        _ => bail!("index page has some of the columns min, max and valid but not all"),
    }
    let Values::Prim(Data::Int64(valid)) = &table::require(t, "valid", &table::ColType::Prim(DType::Int64))?.values else { unreachable!() };
    let typed = |n: &str| -> Result<&Column> {
        let c = t.column(n).unwrap();
        if c.ty != table::ColType::Prim(dtype) {
            bail!("index page column {n:?} has type {}, expected {}", c.ty.name(), dtype.name());
        }
        Ok(c)
    };
    let (lo, hi) = (typed("min")?, typed("max")?);
    let (Values::Prim(lo_d), Values::Prim(hi_d)) = (&lo.values, &hi.values) else { unreachable!() };
    let mut out = Vec::with_capacity(3 * t.rows);
    for (i, &v) in valid.iter().enumerate() {
        let (a, b) = (lo.is_valid(i), hi.is_valid(i));
        if v < 0 || a != b || (v > 0) != a {
            bail!("index page row {i}: valid count {v} doesn't agree with its min and max");
        }
        out.extend(if a { [v, scalar_bits(lo_d.scalar(i)), scalar_bits(hi_d.scalar(i))] } else { [0, 0, 0] });
    }
    Ok(Some(out))
}

/// A chunk index page: `offset` and `length` per chunk, from the flat pairs in `c`, and the
/// statistics in `cs` when every chunk with a record has them.
pub(crate) fn chunk_page_bytes(c: &[u64], cs: &[i64], dtype: DType, w: &Writer) -> Result<Vec<u8>> {
    let (o, l): (Vec<u64>, Vec<u64>) = c.as_chunks::<2>().0.iter().map(|x| (x[0], x[1])).unzip();
    let rows = o.len();
    let col = |n: &str, v: Vec<u64>| Column::new(n, table::ColType::Prim(DType::UInt64), Values::Prim(Data::UInt64(v)));
    let mut columns = vec![col("offset", o), col("length", l.clone())];
    columns.extend(stat_columns(dtype, cs, |i| l[i] != 0).into_iter().flatten());
    table::encode_for(w, &Table { rows, columns }, None)
}

/// The flat (offset, length) pairs of a chunk index page, and its statistics (`UNKNOWN`
/// when it has none).
pub(crate) fn chunk_page_values(b: &[u8], dtype: DType) -> Result<(Vec<u64>, Vec<i64>)> {
    let t = table::decode_columns(b, None)?;
    let u64s = |n: &str| -> Result<Vec<u64>> {
        match &table::require(&t, n, &table::ColType::Prim(DType::UInt64))?.values {
            Values::Prim(Data::UInt64(v)) => Ok(v.clone()),
            _ => unreachable!(),
        }
    };
    let (o, l) = (u64s("offset")?, u64s("length")?);
    let cs = page_stats(&t, dtype)?.unwrap_or_else(|| UNKNOWN.repeat(t.rows));
    Ok((o.into_iter().zip(l).flat_map(|(a, b)| [a, b]).collect(), cs))
}

/// A slice index page from in-memory rows (`Page::rows`).
pub(crate) fn slice_page_bytes(rows: &[i64], nd: usize, dtype: DType, w: &Writer) -> Result<Vec<u8>> {
    let wd = 3 * nd + 5;
    let n = rows.len() / wd;
    let names = slice_names(nd);
    let at = |j: usize| if j < 3 * nd { j } else { j + 3 }; // offset and length follow the stats
    let mut columns: Vec<Column> = names
        .iter()
        .enumerate()
        .map(|(j, name)| {
            let v = (0..n).map(|i| rows[i * wd + at(j)]).collect();
            Column::new(name.clone(), table::ColType::Prim(DType::Int64), Values::Prim(Data::Int64(v)))
        })
        .collect();
    let stats: Vec<i64> = (0..n).flat_map(|i| rows[i * wd + 3 * nd..i * wd + 3 * nd + 3].to_vec()).collect();
    columns.extend(stat_columns(dtype, &stats, |_| true).into_iter().flatten());
    table::encode_for(w, &Table { rows: n, columns }, None)
}

/// The in-memory rows of a slice index page.
pub(crate) fn slice_page_rows(b: &[u8], nd: usize, dtype: DType) -> Result<Vec<i64>> {
    let t = table::decode_columns(b, None)?;
    let names = slice_names(nd);
    let cols = names
        .iter()
        .map(|n| match &table::require(&t, n, &table::ColType::Prim(DType::Int64))?.values {
            Values::Prim(Data::Int64(v)) => Ok(v),
            _ => unreachable!(),
        })
        .collect::<Result<Vec<_>>>()?;
    let stats = page_stats(&t, dtype)?;
    let mut out = Vec::with_capacity(t.rows * (3 * nd + 5));
    for i in 0..t.rows {
        out.extend(cols[..3 * nd].iter().map(|c| c[i]));
        out.extend_from_slice(stats.as_ref().map_or(&UNKNOWN[..], |s| &s[3 * i..3 * i + 3]));
        out.extend([cols[3 * nd][i], cols[3 * nd + 1][i]]);
    }
    Ok(out)
}

/// The chunk and slice index of one entry chunk at one level (SPEC §4.6). Writes go to
/// `new` and `cuts` (a whole-chunk write drops the chunk's earlier slices) and are folded
/// into `rows` when the page is next read or committed.
#[derive(Clone)]
pub(crate) struct Page {
    /// Shape `c` is laid out over: named-axis chunks, then spatial chunks.
    pub(crate) pshape: Vec<usize>,
    /// (offset, length) per chunk over `pshape`.
    pub(crate) c: Vec<u64>,
    /// `StatWords` per chunk over `pshape`.
    pub(crate) cs: Vec<i64>,
    /// Slice rows: chunk coords, box start, box shape, `StatWords`, offset, length
    /// (3·nd + 5 each), sorted by chunk and in write order within one.
    pub(crate) rows: Vec<i64>,
    nd: usize,
    dtype: DType,
    sorted: Option<Vec<usize>>,
    new: Vec<i64>,
    /// coords -> rows in `new` at its last whole-chunk write
    cuts: HashMap<Vec<usize>, usize>,
    /// coords -> position in `new` of its last slice
    last: HashMap<Vec<usize>, usize>,
    dirty_c: bool,
    dirty_s: bool,
}

/// Bytes of chunk records a remote read asks for at once (SPEC §6.1: merged and issued in
/// parallel by the source).
const READ_BATCH: u64 = 64 << 20;

/// Working memory per item, in chunk sizes (measured with
/// 15 MB chunks): decoding a chunk and copying out the part asked for; encoding a block with
/// every candidate pipeline; aggregating and encoding an overview tile.
const MEM_DECODE: u64 = 3;
const MEM_ENCODE: u64 = 8;
const MEM_TILE: u64 = 8;

/// The records of a chunk: its CHNK record, then its SLCE records.
fn item_refs(base: Option<Ref>, slices: &[SliceRef]) -> impl Iterator<Item = Ref> + '_ {
    base.into_iter().chain(slices.iter().map(|s| s.record))
}

/// Records read ahead, in front of the source they came from.
struct Fetched<'a> {
    got: Vec<(Ref, Vec<u8>)>,
    inner: &'a dyn Source,
}

impl Source for Fetched<'_> {
    fn size(&self) -> u64 {
        self.inner.size()
    }

    fn read_at(&self, offset: u64, length: u64) -> Result<Vec<u8>> {
        match self.got.iter().find(|(r, _)| r.offset == offset && r.length == length) {
            Some((_, b)) => Ok(b.clone()),
            None => self.inner.read_at(offset, length),
        }
    }
}

/// One slice record of a chunk.
#[derive(Clone, Debug)]
pub struct SliceRef {
    pub start: Vec<usize>,
    pub shape: Vec<usize>,
    pub record: Ref,
}

impl Page {
    pub(crate) fn width(&self) -> usize {
        3 * self.nd + 5
    }

    /// Pad `c` when a named axis has grown since the page was written.
    fn fit(&mut self, shape: &[usize]) {
        if self.pshape == shape {
            return;
        }
        let n: usize = shape.iter().product();
        let mut c = vec![0u64; 2 * n];
        let mut cs = UNKNOWN.repeat(n);
        let old_n: usize = self.pshape.iter().product();
        for i in 0..old_n {
            let at = unravel(i, &self.pshape);
            if at.iter().zip(shape).all(|(a, s)| a < s) {
                let j = ravel(&at, shape);
                c[2 * j..2 * j + 2].copy_from_slice(&self.c[2 * i..2 * i + 2]);
                cs[3 * j..3 * j + 3].copy_from_slice(&self.cs[3 * i..3 * i + 3]);
            }
        }
        self.c = c;
        self.cs = cs;
        self.pshape = shape.to_vec();
    }

    /// Fold this session's slice writes into `rows`, sorted for `shape`.
    pub(crate) fn settle(&mut self, shape: &[usize]) {
        self.fit(shape);
        let (nd, w) = (self.nd, self.width());
        let coords = |r: &[i64]| -> Vec<usize> { r[..nd].iter().map(|&x| x as usize).collect() };
        if !self.new.is_empty() || !self.cuts.is_empty() {
            let mut rows: Vec<i64> = self.rows.chunks_exact(w).filter(|r| !self.cuts.contains_key(&coords(r))).flatten().copied().collect();
            for (j, r) in self.new.chunks_exact(w).enumerate() {
                if self.cuts.get(&coords(r)).is_none_or(|&n| j >= n) {
                    rows.extend_from_slice(r);
                }
            }
            self.rows = rows;
            self.new.clear();
            self.cuts.clear();
            self.last.clear();
            self.sorted = None;
        }
        if self.sorted.as_deref() != Some(shape) {
            let keys = self.keys(shape);
            let mut o: Vec<usize> = (0..keys.len()).collect();
            o.sort_by_key(|&i| keys[i]);
            self.rows = o.iter().flat_map(|&i| self.rows[i * w..(i + 1) * w].to_vec()).collect();
            self.sorted = Some(shape.to_vec());
        }
    }

    /// Flat page-local chunk key of each row.
    pub(crate) fn keys(&self, shape: &[usize]) -> Vec<usize> {
        let nd = self.nd;
        self.rows.chunks_exact(self.width()).map(|r| ravel(&r[1..nd].iter().map(|&x| x as usize).collect::<Vec<_>>(), shape)).collect()
    }

    /// Whether chunk `coords` has slices.
    fn has(&self, coords: &[usize]) -> bool {
        if let Some(&n) = self.last.get(coords)
            && n >= self.cuts.get(coords).copied().unwrap_or(0)
        {
            return true;
        }
        if self.cuts.contains_key(coords) {
            return false;
        }
        let nd = self.nd;
        self.rows.chunks_exact(self.width()).any(|r| r[..nd].iter().zip(coords).all(|(a, &b)| *a == b as i64))
    }

    fn set_chunk(&mut self, coords: &[usize], r: Ref, st: StatWords) {
        let i = ravel(&coords[1..], &self.pshape);
        self.c[2 * i] = r.offset;
        self.c[2 * i + 1] = r.length;
        self.cs[3 * i..3 * i + 3].copy_from_slice(&st);
        self.dirty_c = true;
        if !self.rows.is_empty() || !self.new.is_empty() {
            self.cuts.insert(coords.to_vec(), self.new.len() / self.width());
            self.dirty_s = true;
        }
    }

    fn add_slice(&mut self, coords: &[usize], start: &[usize], shape: &[usize], r: Ref, st: StatWords) {
        self.last.insert(coords.to_vec(), self.new.len() / self.width());
        self.new.extend(coords.iter().chain(start).chain(shape).map(|&x| x as i64));
        self.new.extend(st);
        self.new.extend([r.offset as i64, r.length as i64]);
        self.dirty_s = true;
    }

    fn chunk_len(&self, rest: &[usize]) -> u64 {
        self.c[2 * ravel(rest, &self.pshape) + 1]
    }

    pub(crate) fn chunk(&self, rest: &[usize]) -> Option<Ref> {
        if rest.iter().zip(&self.pshape).any(|(c, n)| c >= n) {
            return None;
        }
        let i = ravel(rest, &self.pshape);
        let (off, len) = (self.c[2 * i], self.c[2 * i + 1]);
        (len != 0).then(|| Ref::new(off, len))
    }

    /// Slice rows of chunk `coords`, in write order (page must be settled).
    pub(crate) fn slices(&self, coords: &[usize]) -> Vec<SliceRef> {
        let nd = self.nd;
        self.rows
            .chunks_exact(self.width())
            .filter(|r| r[..nd].iter().zip(coords).all(|(a, &b)| *a == b as i64))
            .map(|r| SliceRef {
                start: r[nd..2 * nd].iter().map(|&x| x as usize).collect(),
                shape: r[2 * nd..3 * nd].iter().map(|&x| x as usize).collect(),
                record: Ref::new(r[3 * nd + 3] as u64, r[3 * nd + 4] as u64),
            })
            .collect()
    }

    /// The value of every element of chunk `coords` with `n` elements, when its statistics
    /// show it is constant and it has no slices (page must be settled; SPEC §4.6).
    pub(crate) fn constant(&self, coords: &[usize], n: usize) -> Option<Scalar> {
        let rest = &coords[1..];
        if rest.iter().zip(&self.pshape).any(|(c, s)| c >= s) {
            return None;
        }
        let i = ravel(rest, &self.pshape);
        let st = &self.cs[3 * i..3 * i + 3];
        let nd = self.nd;
        (self.c[2 * i + 1] != 0
            && st[0] == n as i64
            && st[1] == st[2]
            && !self.rows.chunks_exact(self.width()).any(|r| r[..nd].iter().zip(coords).all(|(a, &b)| *a == b as i64)))
        .then(|| bits_scalar(self.dtype, st[1]))
    }
}

/// One level's page directory (one row per entry chunk: chunk page ref, slice page ref,
/// named-axis chunk counts) and the pages loaded from it.
#[derive(Default)]
struct Level {
    index_ref: Option<Ref>,
    dir: Option<Arc<Vec<i64>>>,
    pages: HashMap<usize, Page>,
}

/// Whether boxes (`starts`, `shapes`) together cover `[0, ext)`: each axis is cut at the box
/// edges and the cells between cuts are marked. Past `limit` cells the answer is a
/// conservative false.
pub(crate) fn covers(boxes: &[(Vec<usize>, Vec<usize>)], ext: &[usize], limit: usize) -> bool {
    let nd = ext.len();
    let mut cuts: Vec<Vec<usize>> = (0..nd).map(|j| vec![0, ext[j]]).collect();
    let clipped: Vec<(Vec<usize>, Vec<usize>)> = boxes
        .iter()
        .map(|(s, n)| ((0..nd).map(|j| s[j].min(ext[j])).collect(), (0..nd).map(|j| (s[j] + n[j]).min(ext[j])).collect()))
        .collect();
    for (lo, hi) in &clipped {
        for j in 0..nd {
            cuts[j].push(lo[j]);
            cuts[j].push(hi[j]);
        }
    }
    for c in &mut cuts {
        c.sort_unstable();
        c.dedup();
    }
    let shape: Vec<usize> = cuts.iter().map(|c| c.len() - 1).collect();
    let n: usize = shape.iter().product();
    if n > limit {
        return false;
    }
    let mut cov = vec![false; n];
    let pos = |c: &[usize], x: usize| c.partition_point(|&y| y < x);
    for (lo, hi) in &clipped {
        let a: Vec<usize> = (0..nd).map(|j| pos(&cuts[j], lo[j])).collect();
        let b: Vec<usize> = (0..nd).map(|j| pos(&cuts[j], hi[j])).collect();
        if (0..nd).any(|j| a[j] >= b[j]) {
            continue;
        }
        let mut at = a.clone();
        'cells: loop {
            cov[ravel(&at, &shape)] = true;
            let mut j = nd;
            loop {
                if j == 0 {
                    break 'cells;
                }
                j -= 1;
                at[j] += 1;
                if at[j] < b[j] {
                    break;
                }
                at[j] = a[j];
            }
        }
    }
    cov.iter().all(|&b| b)
}

/// Overview decimals of an array definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decimals {
    /// The decimal places of the first data written (if every value has at most 6).
    Auto,
    /// Unrounded results.
    None,
    Places(i32),
}

/// The definition of a new array (`File::create_array`).
#[derive(Clone, Debug)]
pub struct ArraySpec {
    pub dtype: DType,
    /// Named axes in dimension order: name, values, sorted (None: detect).
    pub axes: Vec<AxisSpec>,
    pub chunks: Vec<usize>,
    /// Default: NaN for floats, none (unwritten values read as 0) otherwise.
    pub fill_value: Option<Scalar>,
    pub overview: Option<Method>,
    pub overview_levels: Option<usize>,
    pub overview_decimals: Decimals,
    /// Candidate pipelines (default: chosen from the dtype and the first data written).
    pub pipelines: Option<Vec<Pipeline>>,
    pub codec_selection: Selection,
    pub attrs: Value,
}

impl ArraySpec {
    pub fn new(dtype: DType, chunks: &[usize]) -> ArraySpec {
        ArraySpec {
            dtype,
            axes: Vec::new(),
            chunks: chunks.to_vec(),
            fill_value: None,
            overview: None,
            overview_levels: None,
            overview_decimals: Decimals::Auto,
            pipelines: None,
            codec_selection: Selection::Ranked,
            attrs: json!({}),
        }
    }

    pub fn axis(mut self, name: &str, values: Column, sorted: Option<bool>) -> ArraySpec {
        self.axes.push(AxisSpec::new(name, values, sorted));
        self
    }

    /// A named axis with bounds or attrs.
    pub fn axis_spec(mut self, a: AxisSpec) -> ArraySpec {
        self.axes.push(a);
        self
    }

    pub fn fill(mut self, v: Scalar) -> ArraySpec {
        self.fill_value = Some(v);
        self
    }

    pub fn overview(mut self, m: Method) -> ArraySpec {
        self.overview = Some(m);
        self
    }
}

fn wants_decimals(dtype: DType, overview: &Map<String, Value>) -> bool {
    dtype.is_float()
        && matches!(overview.get("method").and_then(Value::as_str), Some("mean" | "sum"))
        && overview.get("levels").and_then(Value::as_u64).unwrap_or(0) > 0
}

/// One block of a region write: the region's part of a chunk.
struct Block {
    coords: Vec<usize>,
    /// Chunk-local start of the box, or None for the whole chunk.
    start: Option<Vec<usize>>,
    data: NdArray,
}

/// Where a chunk's block lies in a region: the region's part `src`..`src + len` goes to
/// `dst` in the chunk; `full` when it covers the chunk, and `padded` the chunk's shape when
/// it must be padded with fill to the whole chunk.
struct Cut {
    coords: Vec<usize>,
    src: Vec<usize>,
    len: Vec<usize>,
    dst: Vec<usize>,
    full: bool,
    padded: Option<Vec<usize>>,
}

/// A block, masked and encoded: (pipeline, bytes), or None for a whole chunk of fill.
struct Encoded {
    coords: Vec<usize>,
    start: Option<Vec<usize>>,
    shape: Vec<usize>,
    fill: bool,
    enc: Option<(usize, Vec<u8>)>,
    /// Smallest and largest valid value (SPEC §1.6), None when there are none.
    min_max: Option<(Scalar, Scalar)>,
    /// Number of valid values.
    valid: usize,
}

/// Array statistics (SPEC §2.4): None when unknown (not in the manifest), Some(None) when
/// there are no valid values, Some(Some((min, max))) otherwise.
pub type Stats = Option<Option<(Scalar, Scalar)>>;

/// A (minimum, maximum) pair.
type MinMax = (Scalar, Scalar);

/// Array statistics from the manifest; malformed ones are treated as unknown.
fn read_stats(v: Option<&Value>) -> Stats {
    let v = v?;
    match (v.get("min")?, v.get("max")?) {
        (Value::Null, Value::Null) => Some(None),
        (a, b) => Some(Some((Scalar::from_json(a).ok()?, Scalar::from_json(b).ok()?))),
    }
}

/// The union of two ranges, in the array's dtype.
fn widen(a: Option<(Scalar, Scalar)>, b: Option<(Scalar, Scalar)>) -> Option<(Scalar, Scalar)> {
    fn lt(x: Scalar, y: Scalar) -> bool {
        match (x, y) {
            (Scalar::Float(_), _) | (_, Scalar::Float(_)) => x.as_f64().total_cmp(&y.as_f64()).is_lt(),
            _ => x.as_i128() < y.as_i128(),
        }
    }
    match (a, b) {
        (Some((a0, a1)), Some((b0, b1))) => Some((if lt(b0, a0) { b0 } else { a0 }, if lt(a1, b1) { b1 } else { a1 })),
        (a, None) => a,
        (None, b) => b,
    }
}

type IrregularTiles = HashMap<usize, (Vec<Vec<usize>>, Vec<i32>, Vec<f64>)>;

/// An array of a file: dims (entry, *named axes, *spatial).
pub struct Array {
    pub name: String,
    pub id: u16,
    pub dtype: DType,
    pub fill_value: Scalar,
    /// The manifest's `fill_value` as stored (null: no fill value).
    pub fill_json: Value,
    pub chunks: Vec<usize>,
    /// Candidate pipelines; None until chosen from the first data written.
    pub pipelines: Option<Vec<Pipeline>>,
    pub codec_selection: Selection,
    /// The index of the pipeline used when no other applies (None: the last).
    pub fallback: Option<usize>,
    /// Pipelines this reader can't decode (SPEC §2.6), by index, with the reason; their
    /// places in `pipelines` hold `[bytes]`, never used.
    pub unsupported: BTreeMap<usize, String>,
    /// Overview levels and method.
    pub levels: usize,
    pub overview_method: Option<String>,
    /// The overview definition: method, levels and, for rounded overviews, decimals.
    pub overview: Map<String, Value>,
    pub axes: Vec<Axis>,
    pub n_entries: usize,
    pub attrs: Value,
    /// The array's manifest entry as read or last committed.
    pub meta: Value,
    /// Bounds on the valid values of level 0.
    pub stats: Stats,
    /// Some index entries share a CHNK record (SPEC §4.6): records are placed by the index.
    pub shared_chunks: bool,
    pub grid: Arc<Grid>,
    /// Threads that decode and encode this array's chunks (1: none); `File::set_workers`
    /// sets it for every array of a file.
    pub workers: usize,
    /// Bytes of working memory for chunk work to aim for (None: no limit); `File::set_max_memory`
    /// sets it for every array of a file.
    pub max_memory: Option<u64>,
    /// The file version's tag in the decoded-chunk cache (`cache`); None: not cached.
    pub(crate) cache_tag: Option<u64>,
    src: Arc<dyn Source>,
    writer: Option<Arc<Writer>>,
    catalog_ref: Option<Ref>,
    coverage_ref: Option<Ref>,
    lv: Mutex<Vec<Level>>,
    // writing
    catalog: Option<Table>,
    cov: Option<Vec<Vec<CovBox>>>,
    schema_written: bool,
    provisional: bool,
    auto_decimals: bool,
    /// (entry, *axes) chunk key -> hull of positions written this session
    dirty: BTreeMap<Vec<usize>, Vec<(usize, usize)>>,
    /// (level, chunk coords) given slices this session
    sliced: BTreeSet<(usize, Vec<usize>)>,
    wrote: Option<bool>,
}

impl Array {
    pub(crate) fn new(name: &str, meta: &Value, grid: Arc<Grid>, src: Arc<dyn Source>) -> Result<Array> {
        let err = |what: &str| format_err(format!("array {name:?}: {what}"));
        crate::compat::check_requires(meta, false, &format!("array {name:?}"))?;
        let id = meta.get("id").and_then(Value::as_u64).filter(|&i| i <= u16::MAX as u64).ok_or_else(|| err("bad id"))? as u16;
        let dtype = DType::parse(meta.get("dtype").and_then(Value::as_str).ok_or_else(|| err("no dtype"))?)?;
        let fill_json = meta.get("fill_value").cloned().unwrap_or(Value::Null);
        let fill_value = Scalar::from_json(&fill_json)?;
        if !fill_json.is_null() {
            fill_value.for_dtype(dtype).map_err(|e| err(&e.to_string()))?;
        }
        let chunks: Vec<usize> = meta
            .get("chunks")
            .and_then(Value::as_array)
            .ok_or_else(|| err("no chunks"))?
            .iter()
            .map(|c| c.as_u64().filter(|&c| c > 0).map(|c| c as usize).ok_or_else(|| err("bad chunks")))
            .collect::<Result<_>>()?;
        let (pipelines, unsupported) = match meta.get("pipelines") {
            None | Some(Value::Null) => (None, BTreeMap::new()),
            p => {
                let (p, bad) = codecs::read_pipelines(p, dtype).map_err(|e| err(&e.to_string()))?;
                (Some(p), bad)
            }
        };
        let fallback = match meta.get("fallback") {
            None | Some(Value::Null) => None,
            v => Some(v.and_then(Value::as_u64).ok_or_else(|| err("bad fallback"))? as usize),
        };
        let codec_selection = Selection::parse(meta.get("codec_selection").and_then(Value::as_str).unwrap_or("ranked"))?;
        let overview = match meta.get("overview") {
            Some(Value::Object(o)) => o.clone(),
            _ => json!({"method": null, "levels": 0}).as_object().unwrap().clone(),
        };
        let levels = overview.get("levels").and_then(Value::as_u64).unwrap_or(0) as usize;
        let overview_method = overview.get("method").and_then(Value::as_str).map(String::from);
        let axes = meta
            .get("axes")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|a| Axis::read(a, &*src))
            .collect::<Result<Vec<_>>>()?;
        let n_entries = meta.get("shape").and_then(|s| s.get(0)).and_then(Value::as_u64).unwrap_or(0) as usize;
        let nd = 1 + axes.len() + grid.spatial_dims().len();
        if chunks.len() != nd {
            return Err(err(&format!("{} chunk sizes for {nd} dimensions", chunks.len())));
        }
        let index_refs: Vec<Option<Ref>> = match meta.get("index") {
            Some(Value::Array(a)) => {
                a.iter().map(|r| if r.is_null() { Ok(None) } else { Ref::from_json(r).map(Some) }).collect::<Result<_>>()?
            }
            _ => Vec::new(),
        };
        let max = crate::container::limits().chunk_bytes;
        if chunks.iter().try_fold(dtype.size(), |a, &c| a.checked_mul(c)).is_none_or(|n| n > max) {
            return Err(err(&format!("chunks {chunks:?} exceed the limit of {max} bytes")));
        }
        if levels > grid.levels() || index_refs.len() > levels + 1 {
            return Err(err("more overview levels than the grid has"));
        }
        let lv = (0..=levels).map(|l| Level { index_ref: index_refs.get(l).copied().flatten(), ..Default::default() }).collect();
        let a = Array {
            name: name.to_string(),
            id,
            dtype,
            fill_value,
            fill_json,
            chunks,
            pipelines,
            codec_selection,
            fallback,
            unsupported,
            levels,
            overview_method,
            overview,
            axes,
            n_entries,
            attrs: meta.get("attrs").cloned().unwrap_or(Value::Object(Default::default())),
            meta: meta.clone(),
            stats: read_stats(meta.get("stats")),
            shared_chunks: meta.get("shared_chunks").and_then(Value::as_bool).unwrap_or(false),
            grid,
            catalog_ref: Ref::opt(meta, "catalog")?,
            coverage_ref: Ref::opt(meta, "coverage")?,
            src,
            writer: None,
            cache_tag: None,
            lv: Mutex::new(lv),
            workers: crate::pool::default_workers(),
            max_memory: None,
            catalog: None,
            cov: None,
            schema_written: true,
            provisional: false,
            auto_decimals: false,
            dirty: BTreeMap::new(),
            sliced: BTreeSet::new(),
            wrote: None,
        };
        a.check_loaded(meta)?;
        Ok(a)
    }

    /// Check what an array read from a file says about its shape against what it follows from
    /// (SPEC §2.4, §6.3): the axes, the grid and the catalog's row count.
    fn check_loaded(&self, meta: &Value) -> Result<()> {
        let err = |what: String| format_err(format!("array {:?}: {what}", self.name));
        let shape = self.shape(0);
        let given: Option<Vec<usize>> =
            meta.get("shape").and_then(Value::as_array).and_then(|s| s.iter().map(|x| x.as_u64().map(|x| x as usize)).collect());
        if given.as_ref() != Some(&shape) {
            return Err(err(format!("shape {} doesn't match the axes and grid ({shape:?})", meta.get("shape").unwrap_or(&Value::Null))));
        }
        if let Some(d) = meta.get("dims")
            && d != &json!(self.dims())
        {
            return Err(err(format!("dims {d} don't match the axes and grid")));
        }
        let rows = match self.catalog_ref {
            Some(r) => table::read_header(&read_record(&*self.src, r)?)?.rows,
            None => 0,
        };
        if rows != self.n_entries {
            return Err(err(format!("{} entries but {rows} catalog rows", self.n_entries)));
        }
        // a page holds every axis and spatial chunk of an entry chunk: bound its size
        let per_page = self.n_chunks(0)[1..].iter().try_fold(1usize, |a, &n| a.checked_mul(n));
        if per_page.is_none_or(|n| n > MAX_PAGE_CHUNKS) {
            return Err(err(format!("more than {MAX_PAGE_CHUNKS} chunks per entry chunk")));
        }
        Ok(())
    }

    /// A new, empty array of a file open for writing.
    pub(crate) fn create(name: &str, id: u16, spec: ArraySpec, grid: Arc<Grid>, w: Arc<Writer>) -> Result<Array> {
        let spatial = grid.spatial_dims();
        let nd = 1 + spec.axes.len() + spatial.len();
        if spec.chunks.len() != nd {
            let mut dims = vec!["entry".to_string()];
            dims.extend(spec.axes.iter().map(|a| a.name.clone()));
            dims.extend(spatial.iter().map(|s| s.to_string()));
            return Err(value_err(format!("chunks must have {nd} values for dims ({})", dims.join(", "))));
        }
        if spec.chunks.contains(&0) {
            return Err(value_err("chunk sizes must be positive"));
        }
        let max = crate::container::limits().chunk_bytes;
        if spec.chunks.iter().try_fold(spec.dtype.size(), |a, &c| a.checked_mul(c)).is_none_or(|n| n > max) {
            return Err(value_err(format!("chunks {:?} exceed the reader limit of {max} bytes", spec.chunks)));
        }
        let lens = spec.axes.iter().map(|a| a.values.len()).chain(grid.spatial_shape(0));
        let per_page = lens.zip(&spec.chunks[1..]).try_fold(1usize, |a, (n, c)| a.checked_mul(n.div_ceil(*c).max(1)));
        if per_page.is_none_or(|n| n > MAX_PAGE_CHUNKS) {
            return Err(value_err(format!("more than {MAX_PAGE_CHUNKS} chunks per entry chunk: use larger chunks")));
        }
        crate::compat::check_name("array", name)?;
        let mut seen = HashSet::new();
        for AxisSpec { name: a, .. } in &spec.axes {
            crate::compat::check_axis_name(a)?;
            if !seen.insert(a.clone()) {
                return Err(value_err(format!("axis {a:?} given twice")));
            }
        }
        let fill = spec.fill_value.map(|f| f.for_dtype(spec.dtype)).transpose()?;
        let fill = fill.or_else(|| spec.dtype.is_float().then_some(Scalar::Float(f64::NAN)));
        let levels = match spec.overview {
            Some(_) => spec.overview_levels.map_or(grid.default_levels(), |l| l.min(grid.levels())),
            None => 0,
        };
        let mut ov = Map::new();
        ov.insert("method".into(), spec.overview.map_or(Value::Null, |m| Value::String(m.name().into())));
        ov.insert("levels".into(), Value::from(levels));
        let wants = wants_decimals(spec.dtype, &ov);
        match spec.overview_decimals {
            Decimals::Places(d) if d < 0 => return Err(value_err("overview_decimals must be a non-negative int")),
            Decimals::Places(d) if wants => {
                ov.insert("decimals".into(), Value::from(d));
            }
            Decimals::None if wants => {
                ov.insert("decimals".into(), Value::Null);
            }
            _ => {}
        }
        let axes = spec.axes.into_iter().map(Axis::new).collect::<Result<Vec<_>>>()?;
        if let Some(p) = &spec.pipelines {
            codecs::validate_all(p, spec.dtype, None)?;
        }
        let fill_json = fill.map_or(Value::Null, Scalar::to_json);
        let mut a = Array {
            name: name.to_string(),
            id,
            dtype: spec.dtype,
            fill_value: Scalar::from_json(&fill_json)?,
            fill_json,
            chunks: spec.chunks,
            pipelines: spec.pipelines,
            codec_selection: spec.codec_selection,
            fallback: None,
            unsupported: BTreeMap::new(),
            levels,
            overview_method: spec.overview.map(|m| m.name().to_string()),
            overview: ov,
            axes,
            n_entries: 0,
            attrs: spec.attrs,
            meta: Value::Null,
            stats: Some(None),
            shared_chunks: false,
            grid,
            src: w.clone(),
            writer: Some(w),
            cache_tag: None,
            catalog_ref: None,
            coverage_ref: None,
            lv: Mutex::new((0..=levels).map(|_| Level::default()).collect()),
            workers: crate::pool::default_workers(),
            max_memory: None,
            catalog: Some(Table::default()),
            cov: Some(Vec::new()),
            schema_written: false,
            provisional: false,
            auto_decimals: false,
            dirty: BTreeMap::new(),
            sliced: BTreeSet::new(),
            wrote: Some(false),
        };
        a.auto_decimals = spec.overview_decimals == Decimals::Auto && wants;
        a.meta = a.meta_json(false);
        Ok(a)
    }

    /// Make an array read from a file writable through `w` (open for appending).
    pub(crate) fn attach(&mut self, w: Arc<Writer>) -> Result<()> {
        if let Some((i, why)) = self.unsupported.iter().next() {
            return Err(value_err(format!("array {:?} can't be written: pipeline {i} is unsupported ({why})", self.name)));
        }
        self.catalog = Some(self.catalog()?);
        let lens: Vec<usize> = self.axes.iter().map(Axis::len).collect();
        self.cov = Some(match self.coverage_ref {
            Some(r) => {
                let v = table::decode_i64(&read_record(&*self.src, r)?, &coverage_names(self.k()))?;
                coverage::decode(&v, self.n_entries, &lens).map_err(|e| format_err(format!("array {:?}: {e}", self.name)))?
            }
            None => vec![Vec::new(); self.n_entries],
        });
        self.schema_written = self.pipelines.is_some();
        let nothing = !self.has_data()?;
        self.provisional = self.dtype.is_float()
            && nothing
            && self.pipelines.as_ref() == Some(&codecs::default_pipelines(self.dtype, self.delta_axis(), None, w.core_only()));
        self.auto_decimals = nothing && wants_decimals(self.dtype, &self.overview) && !self.overview.contains_key("decimals");
        self.src = w.clone();
        self.writer = Some(w);
        Ok(())
    }

    /// Named axes, in dimension order.
    pub fn axis(&self, name: &str) -> Option<&Axis> {
        self.axes.iter().find(|a| a.name == name)
    }

    pub fn dims(&self) -> Vec<String> {
        let mut d = vec!["entry".to_string()];
        d.extend(self.axes.iter().map(|a| a.name.clone()));
        d.extend(self.grid.spatial_dims().iter().map(|s| s.to_string()));
        d
    }

    /// Bytes of one decoded chunk.
    pub(crate) fn chunk_bytes(&self) -> u64 {
        self.chunks.iter().product::<usize>() as u64 * self.dtype.size() as u64
    }

    pub fn shape(&self, level: usize) -> Vec<usize> {
        let mut s = vec![self.n_entries];
        s.extend(self.axes.iter().map(Axis::len));
        s.extend(self.grid.spatial_shape(level));
        s
    }

    pub fn n_chunks(&self, level: usize) -> Vec<usize> {
        self.shape(level).iter().zip(&self.chunks).map(|(s, c)| s.div_ceil(*c)).collect()
    }

    pub(crate) fn k(&self) -> usize {
        self.axes.len()
    }

    /// The fill value, or None when the array has none.
    pub fn fill(&self) -> Option<Scalar> {
        (!self.fill_json.is_null()).then_some(self.fill_value)
    }

    /// The catalog (one row per entry), or an empty table.
    pub fn catalog(&self) -> Result<Table> {
        if let Some(c) = &self.catalog {
            return Ok(c.clone());
        }
        match self.catalog_ref {
            Some(r) => table::decode(&read_record(&*self.src, r)?),
            None => Ok(Table::default()),
        }
    }

    /// Coverage rows (SPEC §2.4): entry range, then a position range per named axis, as
    /// `[e0, e1, a0, a1, ...]`.
    pub fn coverage(&self) -> Result<Vec<Vec<i64>>> {
        let w = 2 + 2 * self.axes.len();
        if let Some(c) = &self.cov {
            return Ok(coverage::encode(&c[..self.n_entries]).chunks_exact(w).map(<[i64]>::to_vec).collect());
        }
        let Some(r) = self.coverage_ref else { return Ok(Vec::new()) };
        let v = table::decode_i64(&read_record(&*self.src, r)?, &coverage_names(self.k()))?;
        if !v.len().is_multiple_of(w) {
            bail!("array {:?}: coverage has {} values, not a multiple of {w}", self.name, v.len());
        }
        let rows: Vec<Vec<i64>> = v.chunks_exact(w).map(<[i64]>::to_vec).collect();
        for r in &rows {
            let bad = (0..w / 2).any(|j| r[2 * j] < 0 || r[2 * j] >= r[2 * j + 1])
                || r[1] > self.n_entries as i64
                || self.axes.iter().enumerate().any(|(j, a)| r[3 + 2 * j] > a.len() as i64);
            if bad {
                bail!("array {:?}: coverage row out of range", self.name);
            }
        }
        Ok(rows)
    }

    /// Start and end of chunk `coords`: spatial edge chunks are trimmed to the grid; entry
    /// and named-axis chunks always have the full chunk size (SPEC §2.3).
    pub fn chunk_bounds(&self, coords: &[usize], level: usize) -> Vec<(usize, usize)> {
        let shape = self.shape(level);
        let k = 1 + self.k();
        (0..coords.len())
            .map(|i| {
                let a = coords[i] * self.chunks[i];
                (a, if i < k { a + self.chunks[i] } else { (a + self.chunks[i]).min(shape[i]).max(a) })
            })
            .collect()
    }

    /// Extent of chunk `coords` (see `chunk_bounds`).
    pub fn chunk_shape(&self, coords: &[usize], level: usize) -> Vec<usize> {
        self.chunk_bounds(coords, level).iter().map(|(a, b)| b - a).collect()
    }

    // --- index ------------------------------------------------------------------------

    fn page_shape(&self, level: usize) -> Vec<usize> {
        self.n_chunks(level)[1..].to_vec()
    }

    fn load_dir(&self, l: &mut Level, level: usize) -> Result<Arc<Vec<i64>>> {
        if let Some(d) = &l.dir {
            return Ok(d.clone());
        }
        let d = match l.index_ref {
            Some(r) => table::decode_i64(&read_record(&*self.src, r)?, &directory_names(self.k()))?,
            None => Vec::new(),
        };
        if d.len() % (4 + self.k()) != 0 {
            bail!("array {:?}: page directory has a partial row", self.name);
        }
        // no more rows than entry chunks, and axis chunk counts within the axes (SPEC §6.3)
        let n = self.n_chunks(level);
        if d.len() / (4 + self.k()) > n[0] {
            bail!("array {:?}: page directory has more rows than entry chunks", self.name);
        }
        for row in d.chunks_exact(4 + self.k()) {
            if row[..4].iter().any(|&x| x < 0) || row[4..].iter().zip(&n[1..]).any(|(&c, &m)| c < 0 || c as usize > m) {
                bail!("array {:?}: page directory row out of range", self.name);
            }
        }
        let d = Arc::new(d);
        l.dir = Some(d.clone());
        Ok(d)
    }

    /// The page directory of `level`: rows of chunk page ref, slice page ref, axis counts.
    pub(crate) fn directory(&self, level: usize) -> Result<Arc<Vec<i64>>> {
        let mut lv = self.lv.lock().unwrap();
        self.load_dir(&mut lv[level], level)
    }

    fn load_page(&self, l: &mut Level, level: usize, e: usize) -> Result<()> {
        if l.pages.contains_key(&e) {
            return Ok(());
        }
        let k = self.k();
        let nd = self.chunks.len();
        let shape = self.page_shape(level);
        let d = self.load_dir(l, level)?;
        let row = d.chunks_exact(4 + k).nth(e);
        let mut page = Page {
            pshape: shape.clone(),
            c: vec![0; 2 * shape.iter().product::<usize>()],
            cs: UNKNOWN.repeat(shape.iter().product::<usize>()),
            rows: Vec::new(),
            nd,
            dtype: self.dtype,
            sorted: None,
            new: Vec::new(),
            cuts: HashMap::new(),
            last: HashMap::new(),
            dirty_c: false,
            dirty_s: false,
        };
        if let Some(row) = row {
            if row[1] != 0 {
                page.pshape = row[4..].iter().map(|&x| x.max(0) as usize).chain(shape[k..].iter().copied()).collect();
                let (c, cs) = chunk_page_values(&read_record(&*self.src, Ref::new(row[0] as u64, row[1] as u64))?, self.dtype)?;
                if c.len() != 2 * page.pshape.iter().product::<usize>() {
                    bail!("array {:?}: chunk page has {} values for shape {:?}", self.name, c.len(), page.pshape);
                }
                page.c = c;
                page.cs = cs;
            }
            if row[3] != 0 {
                page.rows = slice_page_rows(&read_record(&*self.src, Ref::new(row[2] as u64, row[3] as u64))?, nd, self.dtype)?;
                self.check_slice_rows(&page.rows, level, e)?;
            }
        }
        l.pages.insert(e, page);
        Ok(())
    }

    /// Check slice index rows read from a file (SPEC §6.3): each chunk lies in entry chunk
    /// `e` and the chunk grid, each box in its chunk, and each ref is not negative.
    fn check_slice_rows(&self, rows: &[i64], level: usize, e: usize) -> Result<()> {
        let nd = self.chunks.len();
        let n = self.n_chunks(level);
        for r in rows.chunks_exact(3 * nd + 5) {
            let inside = r[0] == e as i64 && r[..nd].iter().zip(&n).all(|(&c, &m)| c >= 0 && (c as usize) < m);
            let ok = inside && r[3 * nd + 3] >= 0 && r[3 * nd + 4] >= 0 && {
                let coords: Vec<usize> = r[..nd].iter().map(|&c| c as usize).collect();
                let cs = self.chunk_shape(&coords, level);
                (0..nd).all(|a| {
                    let (s0, len) = (r[nd + a], r[2 * nd + a]);
                    s0 >= 0 && len >= 0 && s0.checked_add(len).is_some_and(|x| x as usize <= cs[a])
                })
            };
            if !ok {
                bail!("array {:?}: slice index row out of range", self.name);
            }
        }
        Ok(())
    }

    /// Run `f` on page `e` of `level`, settled (`settle`) or just fitted to the current shape.
    pub(crate) fn with_page<R>(&self, level: usize, e: usize, settle: bool, f: impl FnOnce(&mut Page) -> R) -> Result<R> {
        let shape = self.page_shape(level);
        let mut lv = self.lv.lock().unwrap();
        let l = &mut lv[level];
        self.load_page(l, level, e)?;
        let p = l.pages.get_mut(&e).unwrap();
        if settle {
            p.settle(&shape);
        } else {
            p.fit(&shape);
        }
        Ok(f(p))
    }

    /// The CHNK record and the SLCE records (in write order) of chunk `coords`.
    pub fn chunk_records(&self, coords: &[usize], level: usize) -> Result<(Option<Ref>, Vec<SliceRef>)> {
        self.with_page(level, coords[0], true, |p| (p.chunk(&coords[1..]), p.slices(coords)))
    }

    /// The range of the valid values of `level`, or of the entry chunk holding entry `entry`,
    /// from the statistics of its index pages (SPEC §4.6), without reading data: None when a
    /// page has none, Some(None) when there are no valid values. Overwritten data can make it
    /// wider than the data until a compaction merges the slices.
    pub fn index_range(&self, level: usize, entry: Option<usize>) -> Result<Stats> {
        if level > self.levels {
            return Err(value_err(format!("array {:?} has {} overview levels", self.name, self.levels)));
        }
        let n_e = self.n_chunks(level)[0];
        let es: Vec<usize> = match entry {
            Some(e) if e / self.chunks[0] < n_e => vec![e / self.chunks[0]],
            Some(e) => return Err(value_err(format!("entry {e} out of range"))),
            None => (0..n_e).collect(),
        };
        let dtype = self.dtype;
        let mut range = None;
        for e in es {
            let r = self.with_page(level, e, true, |p| -> Option<Option<(Scalar, Scalar)>> {
                let chunks = p.c.as_chunks::<2>().0.iter().zip(p.cs.as_chunks::<3>().0).filter(|(c, _)| c[1] != 0).map(|(_, s)| *s);
                let w = p.width();
                let slices = p.rows.chunks_exact(w).map(|r| [r[w - 5], r[w - 4], r[w - 3]]);
                let mut range = None;
                for s in chunks.chain(slices) {
                    if s[0] < 0 {
                        return None;
                    }
                    if s[0] > 0 {
                        range = widen(range, Some((bits_scalar(dtype, s[1]), bits_scalar(dtype, s[2]))));
                    }
                }
                Some(range)
            })?;
            match r {
                None => return Ok(None),
                Some(r) => range = widen(range, r),
            }
        }
        Ok(Some(range))
    }

    /// The chunks of `level` (all entry chunks, or the one holding `entry`) that may hold
    /// valid values in `lo..=hi`, from the statistics of the index pages (SPEC §4.6): the
    /// others can be skipped by a query on values. None when a page has no statistics.
    pub fn chunks_meeting_range(&self, level: usize, entry: Option<usize>, lo: f64, hi: f64) -> Result<Option<Vec<Vec<usize>>>> {
        if level > self.levels {
            return Err(value_err(format!("array {:?} has {} overview levels", self.name, self.levels)));
        }
        let n_e = self.n_chunks(level)[0];
        let es: Vec<usize> = match entry {
            Some(e) if e / self.chunks[0] < n_e => vec![e / self.chunks[0]],
            Some(e) => return Err(value_err(format!("entry {e} out of range"))),
            None => (0..n_e).collect(),
        };
        let dtype = self.dtype;
        let meets = |s: &[i64]| s[0] > 0 && bits_scalar(dtype, s[1]).as_f64() <= hi && bits_scalar(dtype, s[2]).as_f64() >= lo;
        let mut out = Vec::new();
        for e in es {
            let got = self.with_page(level, e, true, |p| -> Option<Vec<Vec<usize>>> {
                let w = p.width();
                let nd = self.chunks.len();
                let mut hits = std::collections::BTreeSet::new();
                for (i, (c, st)) in p.c.as_chunks::<2>().0.iter().zip(p.cs.as_chunks::<3>().0).enumerate() {
                    if c[1] != 0 {
                        if st[0] < 0 {
                            return None;
                        }
                        if meets(st) {
                            hits.insert(unravel(i, &p.pshape));
                        }
                    }
                }
                for r in p.rows.chunks_exact(w) {
                    if r[w - 5] < 0 {
                        return None;
                    }
                    if meets(&r[w - 5..w - 2]) {
                        hits.insert(r[1..nd].iter().map(|&x| x as usize).collect());
                    }
                }
                Some(hits.into_iter().map(|rest| std::iter::once(e).chain(rest).collect()).collect())
            })?;
            match got {
                None => return Ok(None),
                Some(v) => out.extend(v),
            }
        }
        Ok(Some(out))
    }

    /// `chunk_records`, with the value of a constant chunk (SPEC §4.6), whose record is then
    /// left out: it needn't be read.
    pub(crate) fn records(&self, coords: &[usize], level: usize) -> Result<(Option<Ref>, Vec<SliceRef>, Option<Scalar>)> {
        let n = self.chunk_shape(coords, level).iter().product();
        self.with_page(level, coords[0], true, |p| match p.constant(coords, n) {
            Some(v) => (None, Vec::new(), Some(v)),
            None => (p.chunk(&coords[1..]), p.slices(coords), None),
        })
    }

    fn pipeline(&self, i: usize) -> Result<&Pipeline> {
        if let Some(why) = self.unsupported.get(&i) {
            return Err(format_err(format!("array {:?}: pipeline {i} uses a step this reader doesn't support: {why}", self.name)));
        }
        self.pipelines.as_ref().and_then(|p| p.get(i)).ok_or_else(|| format_err(format!("array {:?}: no pipeline {i}", self.name)))
    }

    // --- reading ----------------------------------------------------------------------

    /// Chunk `coords` at `level`: its CHNK record (or fill) with its SLCE records applied.
    pub fn read_chunk(&self, coords: &[usize], level: usize) -> Result<NdArray> {
        if coords.len() != self.chunks.len() {
            return Err(value_err("wrong number of chunk coordinates"));
        }
        let (base, slices, constant) = self.records(coords, level)?;
        if let Some(k) = self.cache_key(coords, level, base, &slices)
            && let Some(a) = self.kept(k, false, coords, level, base, &slices)?
        {
            return Ok((*a).clone());
        }
        self.assemble(coords, level, base, &slices, constant)
    }

    /// The chunk's key in the decoded-chunk cache, when the cache is on and the chunk has
    /// records; None when it isn't to be cached, as when it's too large to be.
    fn cache_key(&self, coords: &[usize], level: usize, base: Option<Ref>, slices: &[SliceRef]) -> Option<cache::Key> {
        let file = self.cache_tag.filter(|_| self.writer.is_none() && (base.is_some() || !slices.is_empty()))?;
        let bytes = self.chunk_shape(coords, level).iter().product::<usize>() * self.dtype.size();
        cache::fits(bytes as u64).then(|| cache::Key {
            file,
            array: self.id,
            level,
            coords: coords.to_vec(),
            records: item_refs(base, slices).collect(),
        })
    }

    /// The whole chunk from the cache, which keeps it if it wasn't there; None when the part
    /// that's needed is to be read alone.
    fn kept(
        &self,
        k: cache::Key,
        small: bool,
        coords: &[usize],
        level: usize,
        base: Option<Ref>,
        slices: &[SliceRef],
    ) -> Result<Option<Arc<NdArray>>> {
        Ok(match cache::way(k, small) {
            cache::Way::Hit(a) => Some(a),
            cache::Way::Whole(k) => Some(cache::share(k, || self.whole_fetched(coords, level, base, slices))?),
            cache::Way::Part => None,
        })
    }

    /// Whether `region` of a chunk takes much less work to decode than all of it: it's small,
    /// and the array's chunks are of the kind that is decoded in part. That's told by the first
    /// pipeline, which most have, as finding out a chunk's own means reading it.
    fn small(&self, coords: &[usize], level: usize, region: &[(usize, usize)]) -> bool {
        let n: usize = self.chunk_shape(coords, level).iter().product();
        let part: usize = region.iter().map(|r| r.1 - r.0).product();
        part.saturating_mul(8) < n && self.pipelines.as_ref().and_then(|p| p.first()).is_some_and(Pipeline::streams)
    }

    /// The whole chunk, assembled from its records in `src`.
    fn whole(&self, src: &dyn Source, coords: &[usize], level: usize, base: Option<Ref>, slices: &[SliceRef]) -> Result<NdArray> {
        let whole: Vec<(usize, usize)> = self.chunk_shape(coords, level).iter().map(|&n| (0, n)).collect();
        self.assemble_box(src, coords, level, base, slices, None, &whole)
    }

    /// The whole chunk with its records in one merged request (remote sources) or read one by one.
    fn whole_fetched(&self, coords: &[usize], level: usize, base: Option<Ref>, slices: &[SliceRef]) -> Result<NdArray> {
        if !self.src.remote() || base.is_some() as usize + slices.len() < 2 {
            return self.whole(&*self.src, coords, level, base, slices);
        }
        let refs: Vec<Ref> = item_refs(base, slices).collect();
        let got = self.src.read_many(&refs)?;
        let got = Fetched { got: refs.into_iter().zip(got).collect(), inner: &*self.src };
        self.whole(&got, coords, level, base, slices)
    }

    fn check_key(&self, key: &crate::container::ChunkKey, coords: &[usize], level: usize, what: &str) -> Result<()> {
        // a shared CHNK record carries the key of one of the chunks that use it
        let shared = self.shared_chunks && what == "chunk";
        if key.array_id != self.id
            || key.level as usize != level
            || key.coords.len() != coords.len()
            || (!shared && key.coords.iter().zip(coords).any(|(a, &b)| *a as usize != b))
        {
            bail!("{what} key mismatch at {coords:?}");
        }
        Ok(())
    }

    /// Chunk `coords` from its records: `constant` (else fill) where it has no CHNK record.
    pub(crate) fn assemble(
        &self,
        coords: &[usize],
        level: usize,
        base: Option<Ref>,
        slices: &[SliceRef],
        constant: Option<Scalar>,
    ) -> Result<NdArray> {
        let shape = self.chunk_shape(coords, level);
        let mut out = match base {
            Some(r) => {
                let payload = read_typed(&*self.src, r, b"CHNK")?;
                let (key, pidx, data) = parse_chunk_payload(&payload)?;
                self.check_key(&key, coords, level, "chunk")?;
                NdArray::new(shape.clone(), decode(data, self.pipeline(pidx)?, self.dtype, &shape)?)?
            }
            None => NdArray::full(self.dtype, &shape, constant.unwrap_or(self.fill_value)),
        };
        for s in slices {
            let payload = read_typed(&*self.src, s.record, b"SLCE")?;
            let sp = parse_slice_payload(&payload)?;
            self.check_key(&sp.key, coords, level, "slice")?;
            sp.check_box(&shape)?;
            let b = NdArray::new(sp.box_shape.clone(), decode(sp.data, self.pipeline(sp.pipeline)?, self.dtype, &sp.box_shape)?)?;
            out.paste(&b, &sp.box_start)?;
        }
        Ok(out)
    }

    /// `region` ((start, stop) per axis) of chunk `coords`: its CHNK record (or fill) with the
    /// parts of its SLCE records inside the region applied. Filters are undone only where the
    /// region needs them (see `codecs::decode_box`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn assemble_box(
        &self,
        src: &dyn Source,
        coords: &[usize],
        level: usize,
        base: Option<Ref>,
        slices: &[SliceRef],
        constant: Option<Scalar>,
        region: &[(usize, usize)],
    ) -> Result<NdArray> {
        let shape: Vec<usize> = region.iter().map(|r| r.1 - r.0).collect();
        let cshape = self.chunk_shape(coords, level);
        let mut out = match base {
            Some(r) => {
                let payload = read_typed(src, r, b"CHNK")?;
                let (key, pidx, data) = parse_chunk_payload(&payload)?;
                self.check_key(&key, coords, level, "chunk")?;
                decode_box(data, self.pipeline(pidx)?, self.dtype, &cshape, region)?
            }
            None => NdArray::full(self.dtype, &shape, constant.unwrap_or(self.fill_value)),
        };
        for s in slices {
            let payload = read_typed(src, s.record, b"SLCE")?;
            let sp = parse_slice_payload(&payload)?;
            self.check_key(&sp.key, coords, level, "slice")?;
            sp.check_box(&cshape)?;
            // the overlap of the slice and the region, relative to the slice
            let sub: Vec<(usize, usize)> = (0..region.len())
                .map(|a| {
                    let (s0, n) = (sp.box_start[a], sp.box_shape[a]);
                    (region[a].0.max(s0).saturating_sub(s0), region[a].1.min(s0 + n).saturating_sub(s0))
                })
                .collect();
            if sub.iter().any(|r| r.0 >= r.1) {
                continue;
            }
            let b = decode_box(sp.data, self.pipeline(sp.pipeline)?, self.dtype, &sp.box_shape, &sub)?;
            let at: Vec<usize> = (0..region.len()).map(|a| sp.box_start[a] + sub[a].0 - region[a].0).collect();
            out.paste(&b, &at)?;
        }
        Ok(out)
    }

    /// Read a whole level.
    pub fn read(&self, level: usize) -> Result<NdArray> {
        let idx: Vec<Vec<usize>> = self.shape(level).iter().map(|&n| (0..n).collect()).collect();
        self.read_positions(&idx, level)
    }

    /// Read the cross product of per-dimension positions.
    pub fn read_positions(&self, idx: &[Vec<usize>], level: usize) -> Result<NdArray> {
        if let Some(out) = self.read_box(idx, level)? {
            return Ok(out);
        }
        let shape: Vec<usize> = idx.iter().map(Vec::len).collect();
        // zero pages cost nothing until written, and the workers write them in parallel;
        // fill goes only where no chunk has records, unless it is zero already
        let zero_fill = Data::filled(self.dtype, 1, self.fill_value).to_le_bytes().iter().all(|&b| b == 0);
        let mut out = NdArray::zeroed(self.dtype, &shape);
        self.gather_into(idx, level, &shape, out.data.as_mut(), &vec![None; idx.len()], zero_fill)?;
        Ok(out)
    }

    /// `read_positions` into `out` (C order, the selection's shape), which the read
    /// overwrites, so the result is never held twice.
    pub fn read_positions_into(&self, idx: &[Vec<usize>], level: usize, mut out: DataMut<'_>) -> Result<()> {
        let shape: Vec<usize> = idx.iter().map(Vec::len).collect();
        if out.dtype() != self.dtype || out.len() != shape.iter().product::<usize>() {
            return Err(value_err(format!("output must be {} with shape {shape:?}", self.dtype.name())));
        }
        if let Some(b) = self.read_box(idx, level)? {
            return out.copy_from(&b.data);
        }
        self.gather_into(idx, level, &shape, out, &vec![None; idx.len()], false)
    }

    /// `read_positions` when the positions are a box inside one chunk (a pixel, a small
    /// window, a level of one chunk): the decoded box is the result, with no output to fill
    /// and copy into. None for any other positions, including invalid ones.
    fn read_box(&self, idx: &[Vec<usize>], level: usize) -> Result<Option<NdArray>> {
        if level > self.levels || idx.len() != self.chunks.len() {
            return Ok(None);
        }
        let shape = self.shape(level);
        let mut coords = Vec::with_capacity(idx.len());
        let mut region = Vec::with_capacity(idx.len());
        for ((pos, &n), &c) in idx.iter().zip(&shape).zip(&self.chunks) {
            let (Some(&lo), Some(&hi)) = (pos.first(), pos.last()) else { return Ok(None) };
            if hi >= n || lo / c != hi / c || pos.windows(2).any(|w| w[1] != w[0] + 1) {
                return Ok(None);
            }
            coords.push(lo / c);
            region.push((lo % c, hi % c + 1));
        }
        let (base, slices, constant) = self.records(&coords, level)?;
        if let Some(k) = self.cache_key(&coords, level, base, &slices)
            && let Some(a) = self.kept(k, self.small(&coords, level, &region), &coords, level, base, &slices)?
        {
            let start: Vec<usize> = region.iter().map(|r| r.0).collect();
            let shape: Vec<usize> = region.iter().map(|r| r.1 - r.0).collect();
            return Ok(Some(if shape == a.shape { (*a).clone() } else { a.extract(&start, &shape)? }));
        }
        let out = if self.src.remote() && base.is_some() as usize + slices.len() > 1 {
            // the chunk's records in one merged request
            let refs: Vec<Ref> = item_refs(base, &slices).collect();
            let got = self.src.read_many(&refs)?;
            let got = Fetched { got: refs.into_iter().zip(got).collect(), inner: &*self.src };
            self.assemble_box(&got, &coords, level, base, &slices, None, &region)?
        } else {
            self.assemble_box(&*self.src, &coords, level, base, &slices, constant, &region)?
        };
        Ok(Some(out))
    }

    /// Copy the cross product of per-dimension positions `idx` into `out`, which holds fill.
    /// `dest` maps each dimension's positions to distinct positions in `out` (None: 0, 1, ...).
    pub fn gather(&self, idx: &[Vec<usize>], level: usize, out: &mut NdArray, dest: &[Option<Vec<usize>>]) -> Result<()> {
        self.gather_into(idx, level, &out.shape.clone(), out.data.as_mut(), dest, true)
    }

    /// `gather`; when `out` does not hold fill (`prefilled` false), the parts of chunks without
    /// records are filled too.
    fn gather_into(
        &self,
        idx: &[Vec<usize>],
        level: usize,
        out_shape: &[usize],
        out: DataMut<'_>,
        dest: &[Option<Vec<usize>>],
        prefilled: bool,
    ) -> Result<()> {
        if level > self.levels {
            return Err(value_err(format!("array {:?} has {} overview levels", self.name, self.levels)));
        }
        let shape = self.shape(level);
        if idx.len() != shape.len() || dest.len() != shape.len() {
            return Err(value_err(format!("{} position lists for {} dimensions", idx.len(), shape.len())));
        }
        if idx.iter().any(Vec::is_empty) {
            return Ok(());
        }
        // per dimension: (chunk, positions in out, positions in the chunk's box, the box)
        type Groups = Vec<(usize, Vec<usize>, Vec<usize>, (usize, usize))>;
        let mut per_axis: Vec<Groups> = Vec::new();
        for (ax, (pos, to)) in idx.iter().zip(dest).enumerate() {
            let mut m: BTreeMap<usize, (Vec<usize>, Vec<usize>)> = BTreeMap::new();
            for (j, &p) in pos.iter().enumerate() {
                if p >= shape[ax] {
                    return Err(value_err(format!("position {p} out of range for dimension {ax} of length {}", shape[ax])));
                }
                let c = p / self.chunks[ax];
                let e = m.entry(c).or_default();
                e.0.push(to.as_ref().map_or(j, |t| t[j]));
                e.1.push(p - c * self.chunks[ax]);
            }
            if let Some(t) = to {
                // chunks are written in parallel, so they must not share positions in `out`
                let mut seen = vec![false; out_shape.get(ax).copied().unwrap_or(0)];
                if t.len() != pos.len() {
                    return Err(value_err(format!("{} destination positions for {} positions in dimension {ax}", t.len(), pos.len())));
                }
                for &d in t {
                    if d >= seen.len() || std::mem::replace(&mut seen[d], true) {
                        return Err(value_err(format!("destination positions for dimension {ax} repeat or are out of range")));
                    }
                }
            }
            per_axis.push(
                m.into_iter()
                    .map(|(c, (o, l))| {
                        let (lo, hi) = (*l.iter().min().unwrap(), l.iter().max().unwrap() + 1);
                        (c, o, l.into_iter().map(|x| x - lo).collect(), (lo, hi))
                    })
                    .collect(),
            );
        }
        let nd = per_axis.len();
        if out_shape.len() != nd || out.len() != out_shape.iter().product::<usize>() {
            return Err(value_err(format!("output has {} dimensions, expected {nd}", out_shape.len())));
        }
        // the box around the positions asked for in each chunk is decoded and copied into `out`
        // on the workers; chunks write disjoint positions, as positions in `out` are distinct
        let shared = SharedOut::new(out_shape, out);
        struct Item {
            coords: Vec<usize>,
            base: Option<Ref>,
            slices: Vec<SliceRef>,
            constant: Option<Scalar>,
            /// The chunk's place in `per_axis`.
            at: Vec<usize>,
            /// Records read ahead (remote sources): the chunk's, then its slices'.
            pre: Option<Vec<Vec<u8>>>,
            way: cache::Way,
        }
        let decode = |it: Item| {
            let Item { coords, base, slices, constant, at, pre, way } = it;
            let region: Vec<(usize, usize)> = (0..nd).map(|a| per_axis[a][at[a]].3).collect();
            let outpos: Vec<Vec<usize>> = (0..nd).map(|a| per_axis[a][at[a]].1.clone()).collect();
            let fetched = pre.map(|got| Fetched { got: item_refs(base, &slices).zip(got).collect(), inner: &*self.src });
            let src: &dyn Source = match &fetched {
                Some(f) => f,
                None => &*self.src,
            };
            let whole = match way {
                cache::Way::Hit(a) => Some(a),
                cache::Way::Whole(k) => Some(cache::share(k, || self.whole(src, &coords, level, base, &slices))?),
                cache::Way::Part => None,
            };
            if let Some(whole) = whole {
                // positions are relative to the chunk rather than the box
                let local: Vec<Vec<usize>> = (0..nd).map(|a| per_axis[a][at[a]].2.iter().map(|p| p + region[a].0).collect()).collect();
                // SAFETY: each chunk is one item, and chunks' positions in `out` are disjoint
                return unsafe { shared.scatter(&whole, &local, &outpos) };
            }
            let part = self.assemble_box(src, &coords, level, base, &slices, constant, &region)?;
            let local: Vec<Vec<usize>> = (0..nd).map(|a| per_axis[a][at[a]].2.clone()).collect();
            // SAFETY: as above
            unsafe { shared.scatter(&part, &local, &outpos) }
        };
        // a remote source reads the records of a batch of chunks in a few merged requests
        let remote = self.src.remote();
        let flush = |batch: &mut Vec<Item>, push: &mut dyn FnMut(Item) -> Result<()>| -> Result<()> {
            let refs: Vec<Ref> = batch.iter().flat_map(|it| item_refs(it.base, &it.slices)).collect();
            let mut got = self.src.read_many(&refs)?.into_iter();
            for mut it in batch.drain(..) {
                it.pre = Some(got.by_ref().take(usize::from(it.base.is_some()) + it.slices.len()).collect());
                push(it)?;
            }
            Ok(())
        };
        // no more threads than chunks: starting them costs more than a small read
        let chunks = per_axis.iter().map(Vec::len).fold(1usize, usize::saturating_mul);
        // with a memory budget: half of it for chunk work, an eighth for fetched records
        let (threads, ahead) = crate::pool::lanes(self.workers, self.max_memory.map(|m| m / 2), MEM_DECODE * self.chunk_bytes());
        let cap = self.max_memory.map_or(READ_BATCH, |m| (m / 8).min(READ_BATCH));
        crate::pool::ordered(
            (threads.min(chunks), ahead),
            decode,
            |()| Ok(()),
            |push| {
                let mut odo = vec![0usize; nd];
                let (mut batch, mut bytes) = (Vec::new(), 0u64);
                loop {
                    let coords: Vec<usize> = (0..nd).map(|a| per_axis[a][odo[a]].0).collect();
                    let (base, slices, constant) = self.records(&coords, level)?;
                    let empty = base.is_none() && slices.is_empty();
                    let way = match self.cache_key(&coords, level, base, &slices) {
                        Some(k) => {
                            let region: Vec<(usize, usize)> = (0..nd).map(|a| per_axis[a][odo[a]].3).collect();
                            cache::way(k, self.small(&coords, level, &region))
                        }
                        None => cache::Way::Part,
                    };
                    let item = Item { coords, base, slices, constant, at: odo.clone(), pre: None, way };
                    if remote && !empty && !matches!(item.way, cache::Way::Hit(_)) {
                        bytes += item_refs(base, &item.slices).map(|r| r.length).sum::<u64>();
                        batch.push(item);
                        if bytes >= cap {
                            flush(&mut batch, push)?;
                            bytes = 0;
                        }
                    } else if !empty || !prefilled || constant.is_some() {
                        push(item)?;
                    }
                    let mut a = nd;
                    loop {
                        if a == 0 {
                            return flush(&mut batch, push);
                        }
                        a -= 1;
                        odo[a] += 1;
                        if odo[a] < per_axis[a].len() {
                            break;
                        }
                        odo[a] = 0;
                    }
                }
            },
        )
    }

    // --- writing ----------------------------------------------------------------------

    fn writer(&self) -> Result<&Arc<Writer>> {
        self.writer
            .as_ref()
            .ok_or_else(|| crate::Error::Io(std::io::Error::other(format!("array {:?}: file is not open for writing", self.name))))
    }

    /// Append entries: `catalog` rows and optionally their data, of shape (n, *axes,
    /// *spatial). Without data, write regions later with `write`. Returns the first new entry.
    pub fn append(&mut self, catalog: &Table, data: Option<&NdArray>) -> Result<usize> {
        self.append_view(catalog, data.map(NdArray::view))
    }

    /// `append` from borrowed data.
    pub fn append_view(&mut self, catalog: &Table, data: Option<NdRef<'_>>) -> Result<usize> {
        self.writer()?;
        let n = catalog.rows;
        let cur = self.catalog()?;
        if cur.rows > 0 && cur.names() != catalog.names() {
            return Err(value_err(format!("catalog columns {:?} != {:?}", catalog.names(), cur.names())));
        }
        // catalogs are append-only (SPEC §2.4): the same columns, rows only added
        let axes: Vec<&str> = self.axes.iter().map(|a| a.name.as_str()).collect();
        crate::compat::check_catalog_names(catalog.names(), &axes)?;
        if let Some(d) = data {
            let mut exp = vec![n];
            exp.extend(&self.shape(0)[1..]);
            if d.shape != exp {
                return Err(value_err(format!("data shape {:?} != expected {exp:?}", d.shape)));
            }
        }
        let start = self.n_entries;
        self.ensure_schema(data)?;
        let mut payload = Vec::new();
        payload.extend_from_slice(&self.id.to_le_bytes());
        payload.extend_from_slice(&(start as u64).to_le_bytes());
        payload.extend(table::encode_for(self.writer()?, catalog, None)?);
        self.writer()?.write_record(b"CATL", &payload)?;
        self.catalog = Some(if cur.rows > 0 { Table::concat(&[cur, catalog.clone()])? } else { catalog.clone() });
        self.n_entries += n;
        self.cov.as_mut().unwrap().extend((0..n).map(|_| Vec::new()));
        if let Some(d) = data {
            self.write_view(d, start, &[], (0, 0))?;
        }
        Ok(start)
    }

    /// Write a region at level 0. `axis_starts` gives the first position along named axes
    /// (default 0); `window_origin` the first (row, col) of a regular grid, or (cell, 0) of an
    /// irregular one.
    pub fn write(&mut self, data: &NdArray, entry: usize, axis_starts: &[(&str, usize)], window_origin: (usize, usize)) -> Result<()> {
        self.write_view(data.view(), entry, axis_starts, window_origin)
    }

    /// `write` from borrowed data.
    pub fn write_view(
        &mut self,
        data: NdRef<'_>,
        entry: usize,
        axis_starts: &[(&str, usize)],
        window_origin: (usize, usize),
    ) -> Result<()> {
        self.writer()?;
        let dims = self.dims();
        if data.shape.len() != dims.len() {
            return Err(value_err(format!("data must have dims {dims:?}")));
        }
        if data.dtype() != self.dtype {
            return Err(value_err(format!("data is {}, array {:?} is {}", data.dtype().name(), self.name, self.dtype.name())));
        }
        for (n, _) in axis_starts {
            if self.axis(n).is_none() {
                return Err(value_err(format!("unknown axis {n:?}; {:?} has {:?}", self.name, &dims[1..1 + self.k()])));
            }
        }
        self.ensure_schema(Some(data))?;
        let a0: Vec<usize> = self.axes.iter().map(|a| axis_starts.iter().find(|(n, _)| *n == a.name).map_or(0, |x| x.1)).collect();
        let mut start = vec![entry];
        start.extend(&a0);
        match &*self.grid {
            Grid::Regular(_) => start.extend([window_origin.0, window_origin.1]),
            _ => start.push(window_origin.0),
        }
        let shape = self.shape(0);
        if start.iter().zip(data.shape).zip(&shape).any(|((s, n), m)| s + n > *m) {
            return Err(value_err("region exceeds array bounds (append catalog rows or extend the axis first)"));
        }
        if data.is_empty() {
            return Ok(());
        }
        self.write_region(data, &start, 0)?;
        let any = self.update_coverage(data, &start, &a0)?;
        self.wrote = Some(self.has_data()? || any);
        let k1 = 1 + self.k();
        self.mark_dirty(&start[..k1], &data.shape[..k1]);
        Ok(())
    }

    /// Append values to an axis: later values for a sorted axis, new unique values for a
    /// categorical one. New positions read as fill until written.
    pub fn extend_axis(&mut self, name: &str, values: &Column) -> Result<()> {
        self.extend_axis_with_bounds(name, values, None)
    }

    /// `extend_axis` for an axis with bounds: `(start, end)` of each new value.
    pub fn extend_axis_with_bounds(&mut self, name: &str, values: &Column, bounds: Option<(&Column, &Column)>) -> Result<()> {
        self.writer()?;
        let Some(a) = self.axes.iter_mut().find(|a| a.name == name) else {
            return Err(value_err(format!("array {:?} has no axis {name:?}", self.name)));
        };
        a.extend(values, bounds)?;
        self.schema_written = false;
        self.ensure_schema(None)
    }

    /// Append a pipeline (SPEC §5): chunks written later may use it; the pipelines already
    /// listed keep their places. With `make_fallback`, it becomes the fallback; otherwise
    /// the fallback stays the pipeline it was. Returns the new pipeline's index.
    pub fn append_pipeline(&mut self, p: Pipeline, make_fallback: bool) -> Result<usize> {
        self.writer()?;
        let Some(ps) = self.pipelines.as_ref() else {
            return Err(value_err(format!("array {:?} has no pipelines yet; give them when creating it", self.name)));
        };
        let mut ps = ps.clone();
        let old = self.fallback();
        ps.push(p);
        let fallback = if make_fallback { None } else { Some(old) };
        codecs::validate_all(&ps, self.dtype, fallback)?;
        self.fallback = fallback.filter(|&f| f != ps.len() - 1);
        self.pipelines = Some(ps);
        self.provisional = false;
        self.schema_written = false;
        self.ensure_schema(None)?;
        Ok(self.pipelines.as_ref().unwrap().len() - 1)
    }

    /// The pipeline used when no other applies (SPEC §5).
    pub(crate) fn fallback(&self) -> usize {
        self.fallback.unwrap_or_else(|| self.pipelines.as_ref().map_or(0, |p| p.len().saturating_sub(1)))
    }

    fn has_data(&mut self) -> Result<bool> {
        if let Some(w) = self.wrote {
            return Ok(w);
        }
        let d = self.directory(0)?;
        let w = d.chunks_exact(4 + self.k()).any(|r| r[..4].iter().any(|&x| x != 0));
        self.wrote = Some(w);
        Ok(w)
    }

    /// Dimension for delta/xor candidates: the sorted axis with the longest chunk.
    pub(crate) fn delta_axis(&self) -> Option<usize> {
        let mut best: Option<usize> = None;
        for (j, a) in self.axes.iter().enumerate() {
            let c = self.chunks[1 + j];
            if a.sorted && c > 1 && best.is_none_or(|b| c > self.chunks[b]) {
                best = Some(1 + j);
            }
        }
        best
    }

    /// Choose the pipelines (and overview decimals) from the first data, and write a SCHM
    /// record when the schema changes. Defaults chosen without a sample are re-chosen from
    /// the first data, which SPEC §7 allows until the array has chunks.
    fn ensure_schema(&mut self, sample: Option<NdRef<'_>>) -> Result<()> {
        let fresh = sample.is_some_and(|s| !s.is_empty()) && !self.has_data()?;
        let repick = self.provisional && fresh;
        let redecimals = self.auto_decimals && fresh;
        if self.schema_written && !(repick || redecimals) {
            return Ok(());
        }
        let s: Option<Data> = sample.filter(|s| s.dtype().is_float()).map(|s| {
            let step = (s.len() / 200_000).max(1);
            s.data.take(&(0..s.len()).step_by(step).collect::<Vec<_>>())
        });
        let mut changed = !self.schema_written;
        if self.pipelines.is_none() || repick {
            let core = self.writer()?.core_only();
            let chosen = codecs::default_pipelines(self.dtype, self.delta_axis(), s.as_ref(), core);
            self.provisional = s.is_none() && self.dtype.is_float();
            changed |= self.pipelines.as_ref() != Some(&chosen);
            self.pipelines = Some(chosen);
        }
        if let Some(s) = s.as_ref().filter(|s| self.auto_decimals && !s.is_empty()) {
            self.auto_decimals = false;
            let d = codecs::detect_decimal_exponent(s);
            self.overview.insert("decimals".into(), d.map_or(Value::Null, Value::from));
            changed = true;
        }
        if !changed {
            return Ok(());
        }
        let f = codecs::validate_all(self.pipelines.as_ref().unwrap(), self.dtype, self.fallback)?;
        let w = self.writer()?.clone();
        if w.core_only() && codecs::uses_extension(&self.pipelines.as_ref().unwrap()[f]) {
            return Err(value_err(format!("array {:?}: a core-only writer needs a fallback pipeline without pcodec", self.name)));
        }
        for a in &mut self.axes {
            if a.values_ref.is_none() {
                a.values_ref = Some(w.write_record(b"BLOB", &a.bytes(&w)?)?);
            }
        }
        let mut m = self.meta_json(true);
        m["name"] = Value::String(self.name.clone());
        w.write_record(b"SCHM", &crate::container::dumps(&m))?;
        self.schema_written = true;
        Ok(())
    }

    /// The grid's valid cells for a block of `shape` at `start` (spatial dims last), as a
    /// (rows × cols) mask; None when every cell is valid.
    fn spatial_mask(&self, shape: &[usize], start: &[usize], level: usize) -> Result<Option<Vec<bool>>> {
        let Grid::Regular(g) = &*self.grid else { return Ok(None) };
        let Some(m) = g.mask(level)? else { return Ok(None) };
        let n = shape.len();
        let (r0, c0, h, w) = (start[n - 2], start[n - 1], shape[n - 2], shape[n - 1]);
        let (_, gw) = g.spatial_shape(level);
        Ok(Some((0..h).flat_map(|r| (0..w).map(move |c| (r, c))).map(|(r, c)| m[(r0 + r) * gw + c0 + c]).collect()))
    }

    /// Validity per value: not fill, not NaN, and on a valid cell.
    /// The statistics of whole chunk `coords` (SPEC §4.6).
    pub(crate) fn chunk_stats(&self, block: &NdArray, coords: &[usize], level: usize) -> Result<StatWords> {
        let origin: Vec<usize> = self.chunk_bounds(coords, level).iter().map(|b| b.0).collect();
        let m = self.valid_mask(block, &origin, level)?;
        Ok(stat_words(m.iter().filter(|&&b| b).count(), block.data.min_max(Some(&m))))
    }

    fn valid_mask(&self, block: &NdArray, start: &[usize], level: usize) -> Result<Vec<bool>> {
        let mut v = block.data.valid(self.fill());
        if let Some(m) = self.spatial_mask(&block.shape, start, level)?
            && !m.is_empty()
        {
            for (i, x) in v.iter_mut().enumerate() {
                *x &= m[i % m.len()];
            }
        }
        Ok(v)
    }

    fn apply_mask(&self, block: &mut NdArray, start: &[usize], level: usize) -> Result<()> {
        let Some(fill) = self.fill() else { return Ok(()) };
        let Some(m) = self.spatial_mask(&block.shape, start, level)? else { return Ok(()) };
        if m.iter().all(|&b| b) {
            return Ok(());
        }
        let keep: Vec<bool> = (0..block.len()).map(|i| m[i % m.len()]).collect();
        block.data.mask_with(&keep, fill);
        Ok(())
    }

    pub(crate) fn is_all_fill(&self, block: &NdArray) -> bool {
        self.fill().is_some_and(|f| block.data.all_fill(f))
    }

    /// The region's part of each chunk it touches. A region that reaches the current end of
    /// the entry axis or a named axis covers the chunk there: positions past the end can
    /// only read as fill, so the block is padded with fill to the full chunk and written
    /// whole, as compaction would merge it.
    fn blocks(&self, data_shape: &[usize], start: &[usize], level: usize, mut each: impl FnMut(&Self, Cut) -> Result<()>) -> Result<()> {
        let nd = start.len();
        let ranges: Vec<(usize, usize)> =
            (0..nd).map(|i| (start[i] / self.chunks[i], (start[i] + data_shape[i] - 1) / self.chunks[i] + 1)).collect();
        let ends = self.shape(level);
        let k = self.k();
        let mut coords: Vec<usize> = ranges.iter().map(|r| r.0).collect();
        loop {
            let bounds = self.chunk_bounds(&coords, level);
            let (mut src, mut len, mut dst) = (Vec::new(), Vec::new(), Vec::new());
            let (mut full, mut padded) = (true, false);
            for (i, &(a, b)) in bounds.iter().enumerate() {
                let (s, n) = (start[i], data_shape[i]);
                let (lo, hi) = (a.max(s), b.min(s + n));
                src.push(lo - s);
                len.push(hi - lo);
                dst.push(lo - a);
                let end = if i <= k { b.min(ends[i]) } else { b };
                full &= lo == a && hi == end;
                padded |= end < b;
            }
            let shape = (full && padded).then(|| bounds.iter().map(|(a, b)| b - a).collect());
            each(self, Cut { coords: coords.clone(), src, len, dst, full, padded: shape })?;
            let mut i = nd;
            loop {
                if i == 0 {
                    return Ok(());
                }
                i -= 1;
                coords[i] += 1;
                if coords[i] < ranges[i].1 {
                    break;
                }
                coords[i] = ranges[i].0;
            }
        }
    }

    /// The block of `data` that `c` describes.
    fn cut(&self, data: NdRef<'_>, c: Cut) -> Result<Block> {
        let mut block = data.extract(&c.src, &c.len)?;
        if let Some(shape) = c.padded {
            let mut whole = NdArray::full(self.dtype, &shape, self.fill().unwrap_or(Scalar::Int(0)));
            whole.paste(&block, &c.dst)?;
            block = whole;
        }
        Ok(Block { coords: c.coords, start: (!c.full).then_some(c.dst), data: block })
    }

    /// Mask and encode one block: a whole chunk with every pipeline (nothing if it is all
    /// fill), part of a chunk with the first pipeline that applies. Runs on the workers.
    fn encode_block(&self, level: usize, b: Block) -> Result<Encoded> {
        let Block { coords, start: box_start, data: mut block } = b;
        let bounds = self.chunk_bounds(&coords, level);
        let origin: Vec<usize> = bounds.iter().enumerate().map(|(i, (a, _))| a + box_start.as_ref().map_or(0, |s| s[i])).collect();
        self.apply_mask(&mut block, &origin, level)?;
        let fill = self.is_all_fill(&block);
        let pipelines = self.pipelines.as_deref().ok_or_else(|| format_err("no pipelines chosen"))?;
        let core = self.writer.as_ref().is_some_and(|w| w.core_only());
        let enc = match &box_start {
            None if fill => None,
            None => Some(encode_best(&block.data, &block.shape, pipelines, self.codec_selection, self.fallback(), core)?),
            Some(_) => Some(encode_best(&block.data, &block.shape, pipelines, Selection::First, self.fallback(), core)?),
        };
        let (min_max, valid) = if fill {
            (None, 0)
        } else {
            let m = self.valid_mask(&block, &origin, level)?;
            (block.data.min_max(Some(&m)), m.iter().filter(|&&b| b).count())
        };
        Ok(Encoded { coords, start: box_start, shape: block.shape, fill, enc, min_max, valid })
    }

    /// Store an encoded block: whole chunks as CHNK records, parts of chunks as SLCE records.
    /// Runs on the calling thread, in chunk order. Returns whether a slice was written.
    fn store_encoded(&self, level: usize, b: Encoded) -> Result<bool> {
        let Encoded { coords, start, shape, fill, enc, min_max, valid } = b;
        let st = stat_words(valid, min_max);
        let w = self.writer()?;
        let c32 = |v: &[usize]| v.iter().map(|&x| x as u32).collect::<Vec<u32>>();
        let Some(bs) = start else {
            let r = match enc {
                None => Ref::new(0, 0),
                Some((i, enc)) => w.write_record(b"CHNK", &chunk_payload(self.id, level as u8, &c32(&coords), i as u8, &enc))?,
            };
            self.with_page(level, coords[0], false, |p| p.set_chunk(&coords, r, st))?;
            return Ok(false);
        };
        if fill && self.with_page(level, coords[0], false, |p| p.chunk_len(&coords[1..]) == 0 && !p.has(&coords))? {
            return Ok(false); // nothing stored there yet, and nothing to store
        }
        let (i, enc) = enc.unwrap();
        let payload = slice_payload(self.id, level as u8, &c32(&coords), &c32(&bs), &c32(&shape), i as u8, &enc);
        let r = w.write_record(b"SLCE", &payload)?;
        self.with_page(level, coords[0], false, |p| p.add_slice(&coords, &bs, &shape, r, st))?;
        Ok(true)
    }

    /// Encode the blocks of a region on the workers and store them in chunk order; returns
    /// the chunks given slices.
    fn store_region(&self, data: NdRef<'_>, start: &[usize], level: usize) -> Result<(Vec<Vec<usize>>, Option<MinMax>)> {
        let mut sliced = Vec::new();
        let mut range = None;
        crate::pool::ordered(
            crate::pool::lanes(self.workers, self.max_memory, MEM_ENCODE * self.chunk_bytes()),
            |c| self.encode_block(level, self.cut(data, c)?),
            |e: Encoded| {
                let coords = e.coords.clone();
                range = widen(range, e.min_max);
                if self.store_encoded(level, e)? {
                    sliced.push(coords);
                }
                Ok(())
            },
            |push| self.blocks(data.shape, start, level, |_, b| push(b)),
        )?;
        Ok((sliced, range))
    }

    fn write_region(&mut self, data: NdRef<'_>, start: &[usize], level: usize) -> Result<()> {
        let (sliced, range) = self.store_region(data, start, level)?;
        if level == 0
            && let Some(s) = &mut self.stats
        {
            *s = widen(*s, range);
        }
        self.sliced.extend(sliced.into_iter().map(|c| (level, c)));
        Ok(())
    }

    /// A position (entry and axis positions) holds data if any of its cells has a value
    /// other than fill or NaN on a valid cell. A write of every cell replaces the coverage
    /// of the positions it wrote; a partial write can only add to it.
    fn update_coverage(&mut self, data: NdRef<'_>, start: &[usize], a0: &[usize]) -> Result<bool> {
        let k = self.k();
        let inner: usize = data.shape[1 + k..].iter().product();
        let mask = self.spatial_mask(data.shape, start, 0)?.filter(|m| !m.is_empty());
        let has = data.data.any_valid_runs(self.fill(), inner, mask.as_deref());
        let whole = start[1 + k..].iter().all(|&s| s == 0) && data.shape[1 + k..] == self.shape(0)[1 + k..];
        let region: CovBox = a0.iter().zip(&data.shape[1..1 + k]).map(|(&s, &n)| (s as i64, (s + n) as i64)).collect();
        let per: usize = data.shape[1..1 + k].iter().product();
        let off: Vec<i64> = a0.iter().map(|&x| x as i64).collect();
        let cov = self.cov.as_mut().unwrap();
        for i in 0..data.shape[0] {
            let e = start[0] + i;
            let new = coverage::boxes_of(&has[i * per..(i + 1) * per], &data.shape[1..1 + k], &off);
            cov[e] = coverage::update(&cov[e], whole.then_some(&region), &new, k);
        }
        Ok(has.iter().any(|&b| b))
    }

    /// Record, per (entry, *axes) chunk key, the hull of positions written, so overviews
    /// are rebuilt for just those positions.
    fn mark_dirty(&mut self, start: &[usize], shape: &[usize]) {
        let n = start.len();
        let ranges: Vec<(usize, usize)> =
            (0..n).map(|i| (start[i] / self.chunks[i], (start[i] + shape[i] - 1) / self.chunks[i] + 1)).collect();
        let mut key: Vec<usize> = ranges.iter().map(|r| r.0).collect();
        loop {
            let b: Vec<(usize, usize)> =
                (0..n).map(|i| (start[i].max(key[i] * self.chunks[i]), (start[i] + shape[i]).min((key[i] + 1) * self.chunks[i]))).collect();
            let hull = self.dirty.entry(key.clone()).or_insert_with(|| b.clone());
            for (h, x) in hull.iter_mut().zip(&b) {
                *h = (h.0.min(x.0), h.1.max(x.1));
            }
            let mut i = n;
            loop {
                if i == 0 {
                    return;
                }
                i -= 1;
                key[i] += 1;
                if key[i] < ranges[i].1 {
                    break;
                }
                key[i] = ranges[i].0;
            }
        }
    }

    /// Whether a chunk given slices this session is now covered by them.
    pub(crate) fn filled(&self) -> Result<bool> {
        for (level, coords) in &self.sliced {
            let boxes = self.with_page(*level, coords[0], true, |p| p.slices(coords))?;
            let boxes: Vec<(Vec<usize>, Vec<usize>)> = boxes.into_iter().map(|s| (s.start, s.shape)).collect();
            if !boxes.is_empty() && covers(&boxes, &self.chunk_shape(coords, *level), 1 << 20) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// How its overviews are rounded, to give another array the same.
    pub fn overview_decimals(&self) -> Decimals {
        match self.overview.get("decimals") {
            None => Decimals::Auto,
            Some(_) => self.decimals().map_or(Decimals::None, Decimals::Places),
        }
    }

    fn decimals(&self) -> Option<i32> {
        self.overview.get("decimals").and_then(Value::as_i64).map(|d| d as i32)
    }

    /// Recompute overview levels for the positions written in each (entry, *axes) chunk.
    /// Each overview chunk is built from the cells under it at the level below.
    pub(crate) fn build_overviews(&mut self) -> Result<()> {
        let dirty = std::mem::take(&mut self.dirty);
        let Some(method) = self.overview_method.as_deref().map(Method::parse).transpose()? else { return Ok(()) };
        if self.levels == 0 {
            return Ok(());
        }
        let mut irr: IrregularTiles = HashMap::new();
        for (_, hull) in dirty {
            let rngs: Vec<Vec<usize>> = hull.iter().map(|&(lo, hi)| (lo..hi).collect()).collect();
            let starts: Vec<usize> = hull.iter().map(|h| h.0).collect();
            for level in 1..=self.levels {
                let tiles = self.overview_tiles(level, &mut irr)?;
                let mut sliced = Vec::new();
                // tiles are aggregated and encoded on the workers and stored in order
                let tile = |(origin, below, size): (Vec<usize>, Vec<Vec<usize>>, Vec<usize>)| -> Result<Vec<Encoded>> {
                    let mut tstart = starts.clone();
                    tstart.extend(&origin);
                    let agg = if below.iter().any(Vec::is_empty) {
                        let mut shape: Vec<usize> = rngs.iter().map(Vec::len).collect();
                        shape.extend(&size);
                        NdArray::full(self.dtype, &shape, self.fill().unwrap_or(Scalar::Int(0)))
                    } else {
                        let mut idx = rngs.clone();
                        idx.extend(below.iter().cloned());
                        let prev = self.read_positions(&idx, level - 1)?;
                        match &*self.grid {
                            Grid::Regular(_) => {
                                let mut vs = starts.clone();
                                vs.extend(origin.iter().map(|o| 2 * o));
                                let valid = self.valid_mask(&prev, &vs, level - 1)?;
                                aggregate_regular(&prev, &valid, method, self.fill(), (size[0], size[1]), self.decimals())?
                            }
                            _ => {
                                let valid = prev.data.valid(self.fill());
                                let (_, parent, area) = &irr[&level];
                                let cells = &below[0];
                                let p: Vec<i64> = cells.iter().map(|&c| parent[c] as i64 - origin[0] as i64).collect();
                                let wts: Vec<f64> = cells.iter().map(|&c| area[c]).collect();
                                aggregate_irregular(&prev, &valid, &p, &wts, size[0], method, self.fill(), self.decimals())?
                            }
                        }
                    };
                    let mut out = Vec::new();
                    self.blocks(&agg.shape, &tstart, level, |a, c| {
                        out.push(a.encode_block(level, a.cut(agg.view(), c)?)?);
                        Ok(())
                    })?;
                    Ok(out)
                };
                let store = |encoded: Vec<Encoded>| {
                    for e in encoded {
                        let coords = e.coords.clone();
                        if self.store_encoded(level, e)? {
                            sliced.push(coords);
                        }
                    }
                    Ok(())
                };
                let lanes = crate::pool::lanes(self.workers, self.max_memory, MEM_TILE * self.chunk_bytes());
                crate::pool::ordered(lanes, tile, store, |push| tiles.into_iter().try_for_each(push))?;
                self.sliced.extend(sliced.into_iter().map(|c| (level, c)));
            }
        }
        Ok(())
    }

    /// (origin, cells below per spatial dim, size) of each overview chunk at `level`.
    #[allow(clippy::type_complexity)]
    fn overview_tiles(&self, level: usize, irr: &mut IrregularTiles) -> Result<Vec<(Vec<usize>, Vec<Vec<usize>>, Vec<usize>)>> {
        let mut out = Vec::new();
        match &*self.grid {
            Grid::Regular(g) => {
                let nd = self.chunks.len();
                let (ch, cw) = (self.chunks[nd - 2], self.chunks[nd - 1]);
                let ((hh, ww), (ph, pw)) = (g.spatial_shape(level), g.spatial_shape(level - 1));
                for r0 in (0..hh).step_by(ch) {
                    for c0 in (0..ww).step_by(cw) {
                        let (r1, c1) = ((r0 + ch).min(hh), (c0 + cw).min(ww));
                        out.push((
                            vec![r0, c0],
                            vec![(2 * r0..(2 * r1).min(ph)).collect(), (2 * c0..(2 * c1).min(pw)).collect()],
                            vec![r1 - r0, c1 - c0],
                        ));
                    }
                }
            }
            Grid::Irregular(g) => {
                let n = g.counts[level];
                let cw = *self.chunks.last().unwrap();
                if let Entry::Vacant(slot) = irr.entry(level) {
                    let parent = g.parent(level)?;
                    let area = g.area(level - 1)?;
                    let mut buckets = vec![Vec::new(); n.div_ceil(cw)];
                    for (i, &p) in parent.iter().enumerate() {
                        if p >= 0 && (p as usize) < n {
                            buckets[p as usize / cw].push(i);
                        }
                    }
                    slot.insert((buckets, parent, area));
                }
                for (i, c0) in (0..n).step_by(cw).enumerate() {
                    out.push((vec![c0], vec![irr[&level].0[i].clone()], vec![(c0 + cw).min(n) - c0]));
                }
            }
            Grid::Subset(_) => {}
        }
        Ok(out)
    }

    /// The array's manifest entry (without the refs `commit_meta` adds).
    pub(crate) fn meta_json(&self, schema_only: bool) -> Value {
        let axes: Vec<Value> = self.axes.iter().map(Axis::to_json).collect();
        let mut m = json!({
            "id": self.id,
            "dtype": self.dtype.name(),
            "fill_value": self.fill_json,
            "dims": self.dims(),
            "axes": axes,
            "chunks": self.chunks,
            "pipelines": self.pipelines.as_ref().map_or(Value::Null, |p| Value::Array(p.iter().map(Pipeline::to_json).collect())),
            "codec_selection": self.codec_selection.name(),
            "overview": Value::Object(self.overview.clone()),
            "attrs": self.attrs,
        });
        if let Some(f) = self.fallback {
            m["fallback"] = Value::from(f);
        }
        if self.shared_chunks {
            m["shared_chunks"] = Value::Bool(true);
        }
        if !schema_only {
            m["shape"] = json!(self.shape(0));
            if let Some(st) = self.stats {
                let (lo, hi) = st.map_or((Value::Null, Value::Null), |(a, b)| (a.to_json(), b.to_json()));
                m["stats"] = json!({"min": lo, "max": hi});
            }
        }
        crate::file::carry_over(&mut m, &self.meta, ARRAY_KEYS);
        m
    }

    /// The current catalog and coverage (for commits and compaction).
    pub(crate) fn coverage_blob(&self, w: &Writer) -> Result<Vec<u8>> {
        let cov = match &self.cov {
            Some(c) => coverage::encode(&c[..self.n_entries]),
            None => self.coverage()?.concat(),
        };
        table::encode_i64(&coverage_names(self.k()), &cov, w.core_only())
    }

    /// Write the dirty index pages of every level (before the open block, SPEC §2.4); returns
    /// the directory rows they replace, for `commit_meta`.
    pub(crate) fn commit_pages(&self, w: &Writer) -> Result<Vec<BTreeMap<usize, Vec<i64>>>> {
        (0..=self.levels).map(|lv| self.write_pages(w, lv)).collect()
    }

    /// Write the array's open-block BLOBs (axis values, catalog, coverage and page
    /// directories, after `Writer::begin_open_block`) and return its manifest entry.
    pub(crate) fn commit_meta(&mut self, w: &Writer, pages: Vec<BTreeMap<usize, Vec<i64>>>) -> Result<Value> {
        let mut m = self.write_meta(w)?;
        let index = pages.into_iter().enumerate().map(|(lv, rows)| self.commit_level(w, lv, rows)).collect::<Result<Vec<_>>>()?;
        m["index"] = Value::Array(index.into_iter().map(Ref::to_json).collect());
        self.meta = m.clone();
        Ok(m)
    }

    /// Axis, catalog and coverage BLOBs and the manifest entry without its index.
    pub(crate) fn write_meta(&mut self, w: &Writer) -> Result<Value> {
        for a in &mut self.axes {
            a.write(w)?;
        }
        let mut m = self.meta_json(false);
        let cat = self.catalog()?;
        let cov = self.coverage_blob(w)?;
        self.catalog_ref = if cat.rows > 0 { Some(w.write_record(b"BLOB", &table::encode_for(w, &cat, None)?)?) } else { None };
        m["catalog"] = self.catalog_ref.map_or(Value::Null, Ref::to_json);
        let cr = w.write_record(b"BLOB", &cov)?;
        self.coverage_ref = Some(cr);
        m["coverage"] = cr.to_json();
        Ok(m)
    }

    /// Write the dirty pages of `level`; untouched pages keep their refs. Returns the
    /// directory rows (entry chunk -> row) of the pages written.
    pub(crate) fn write_pages(&self, w: &Writer, level: usize) -> Result<BTreeMap<usize, Vec<i64>>> {
        let k = self.k();
        let shape = self.page_shape(level);
        let mut lv = self.lv.lock().unwrap();
        let l = &mut lv[level];
        let old = self.load_dir(l, level)?;
        let mut out = BTreeMap::new();
        let mut es: Vec<usize> = l.pages.iter().filter(|(_, p)| p.dirty_c || p.dirty_s).map(|(e, _)| *e).collect();
        es.sort_unstable();
        for e in es {
            let p = l.pages.get_mut(&e).unwrap();
            p.settle(&shape);
            let row: Vec<i64> = if (e + 1) * (4 + k) <= old.len() { old[e * (4 + k)..(e + 1) * (4 + k)].to_vec() } else { vec![0; 4 + k] };
            let keep = |j: usize, dirty: bool| (!dirty && row[j + 1] != 0).then(|| Ref::new(row[j] as u64, row[j + 1] as u64));
            let keep = (keep(0, p.dirty_c), keep(2, p.dirty_s));
            out.insert(e, write_page(w, self.dtype, &p.c, &p.cs, &p.pshape, &p.rows, k, keep, &row[4..])?);
            p.dirty_c = false;
            p.dirty_s = false;
        }
        Ok(out)
    }

    /// Write a new directory for `level`, replacing the given rows (entry chunk -> row).
    pub(crate) fn commit_level(&self, w: &Writer, level: usize, rows: BTreeMap<usize, Vec<i64>>) -> Result<Ref> {
        let k = self.k();
        let n_e = self.n_chunks(level)[0];
        let mut lv = self.lv.lock().unwrap();
        let l = &mut lv[level];
        let old = self.load_dir(l, level)?;
        let mut d = vec![0i64; n_e * (4 + k)];
        let m = old.len().min(d.len());
        d[..m].copy_from_slice(&old[..m]);
        for (e, row) in rows {
            d[e * (4 + k)..(e + 1) * (4 + k)].copy_from_slice(&row);
        }
        let r = w.write_record(b"BLOB", &table::encode_i64(&directory_names(k), &d, w.core_only())?)?;
        l.dir = Some(Arc::new(d));
        l.index_ref = Some(r);
        Ok(r)
    }

    /// Bytes of the pages and of the chunks and slices they reference.
    pub(crate) fn live_index_bytes(&self) -> Result<u64> {
        let mut live = 0u64;
        for level in 0..=self.levels {
            let d = self.directory(level)?;
            let add = |a: u64, b: u64| a.saturating_add(b); // hostile lengths can overflow (SPEC §6.3)
            live = d.chunks_exact(4 + self.k()).map(|r| add(r[1] as u64, r[3] as u64)).fold(live, add);
            // pages in the directory, and new ones of a write session
            let mut es: BTreeSet<usize> = (0..d.len() / (4 + self.k())).collect();
            es.extend(self.lv.lock().unwrap()[level].pages.keys().copied());
            for e in es {
                let page = self.with_page(level, e, true, |p| {
                    let c = p.c.as_chunks::<2>().0.iter().map(|x| x[1]).fold(0, add);
                    p.rows.chunks_exact(p.width()).map(|r| r[r.len() - 1] as u64).fold(c, add)
                })?;
                live = add(live, page);
            }
        }
        Ok(live)
    }
}

/// Write a page's chunk index and slice index BLOBs (skipping empty ones, and reusing the
/// refs in `keep`); returns its directory row. A kept chunk index keeps the named-axis chunk
/// `counts` it was written with.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_page(
    w: &Writer,
    dtype: DType,
    c: &[u64],
    cs: &[i64],
    pshape: &[usize],
    rows: &[i64],
    k: usize,
    keep: (Option<Ref>, Option<Ref>),
    counts: &[i64],
) -> Result<Vec<i64>> {
    let pair = |r: Option<Ref>| r.map_or([0, 0], |r| [r.offset as i64, r.length as i64]);
    // the chunk index before the slice index
    let cref = match keep.0 {
        Some(c) => Some(c),
        None if c.as_chunks::<2>().0.iter().any(|x| x[1] != 0) => Some(w.write_record(b"BLOB", &chunk_page_bytes(c, cs, dtype, w)?)?),
        None => None,
    };
    let sref = match keep.1 {
        Some(s) => Some(s),
        None if rows.is_empty() => None,
        None => Some(w.write_record(b"BLOB", &slice_page_bytes(rows, pshape.len() + 1, dtype, w)?)?),
    };
    if keep.0.is_some() {
        let mut row: Vec<i64> = pair(cref).into_iter().chain(pair(sref)).collect();
        row.extend_from_slice(counts);
        return Ok(row);
    }
    let mut row: Vec<i64> = pair(cref).into_iter().chain(pair(sref)).collect();
    row.extend(pshape[..k].iter().map(|&x| x as i64));
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_boxes() {
        let b = |s: [usize; 2], n: [usize; 2]| (s.to_vec(), n.to_vec());
        assert!(covers(&[b([0, 0], [2, 4]), b([2, 0], [2, 4])], &[4, 4], 1 << 20));
        assert!(!covers(&[b([0, 0], [2, 4]), b([2, 0], [1, 4])], &[4, 4], 1 << 20));
        assert!(covers(&[b([0, 0], [5, 5])], &[4, 4], 1 << 20));
        assert!(!covers(&[], &[4, 4], 1 << 20));
    }
}
