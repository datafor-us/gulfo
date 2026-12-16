//! Arrays (SPEC §2.3, §4): metadata, chunk and slice indexes, reads and writes.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::codecs::{self, Pipeline, Selection, decode, decode_box, encode_best, pipelines_from_json};
use crate::container::{
    Ref, Source, Writer, chunk_payload, parse_chunk_payload, parse_slice_payload, read_record, slice_payload, zstd_decompress,
};
use crate::coverage::{self, CovBox};
use crate::data::{DType, Data, DataMut, NdArray, NdRef, Scalar, SharedOut, strides, vec_from_le, vec_to_le};
use crate::error::{Result, bail, format_err, value_err};
use crate::grid::Grid;
use crate::overview::{Method, aggregate_irregular, aggregate_regular};
use crate::table::{self, Column, Table, Values};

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
}

impl Axis {
    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read an axis definition `{name, sorted, values}` whose values are a table BLOB.
    pub(crate) fn read(a: &Value, src: &dyn Source) -> Result<Axis> {
        let name = a.get("name").and_then(Value::as_str).ok_or_else(|| format_err("axis has no name"))?.to_string();
        let r = Ref::opt(a, "values")?.ok_or_else(|| format_err(format!("axis {name:?} has no values")))?;
        let mut t = table::decode(&read_record(src, r)?)?;
        if t.columns.len() != 1 {
            bail!("axis {name:?} values table has {} columns", t.columns.len());
        }
        let values = t.columns.remove(0);
        let dtype = a.get("dtype").and_then(Value::as_str).map(String::from).unwrap_or_else(|| values.ty.name());
        Ok(Axis { name, sorted: a.get("sorted").and_then(Value::as_bool).unwrap_or(false), values, dtype, values_ref: Some(r) })
    }

    /// A new axis; `sorted` None detects a strictly increasing one.
    pub(crate) fn new(name: &str, values: Column, sorted: Option<bool>) -> Result<Axis> {
        let mut values = values;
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
        Ok(Axis { name: name.to_string(), sorted, values, dtype, values_ref: None })
    }

    fn extend(&mut self, values: &Column) -> Result<()> {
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
        Ok(())
    }

    /// The axis values as a table BLOB payload.
    pub(crate) fn bytes(&self) -> Result<Vec<u8>> {
        table::encode(&Table { rows: self.len(), columns: vec![self.values.clone()] }, None)
    }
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
    let mut k: Vec<&AxisKey> = keys.iter().collect();
    k.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    if k.windows(2).any(|w| w[0] == w[1]) || keys.iter().any(|x| matches!(x, AxisKey::Float(f) if f.is_nan())) {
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

pub(crate) fn zstd_i8(v: &[i64]) -> Vec<u8> {
    codecs::zstd_compress(&vec_to_le(v), 9)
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
    /// Slice rows: chunk coords, box start, box shape, offset, length (3·nd + 2 each),
    /// sorted by chunk and in write order within one.
    pub(crate) rows: Vec<i64>,
    nd: usize,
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

/// Working memory per item, in chunk sizes, as in the reference implementation (measured with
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
        3 * self.nd + 2
    }

    /// Pad `c` when a named axis has grown since the page was written.
    fn fit(&mut self, shape: &[usize]) {
        if self.pshape == shape {
            return;
        }
        let n: usize = shape.iter().product();
        let mut c = vec![0u64; 2 * n];
        let old_n: usize = self.pshape.iter().product();
        for i in 0..old_n {
            let at = unravel(i, &self.pshape);
            if at.iter().zip(shape).all(|(a, s)| a < s) {
                let j = ravel(&at, shape);
                c[2 * j] = self.c[2 * i];
                c[2 * j + 1] = self.c[2 * i + 1];
            }
        }
        self.c = c;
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

    fn set_chunk(&mut self, coords: &[usize], r: Ref) {
        let i = ravel(&coords[1..], &self.pshape);
        self.c[2 * i] = r.offset;
        self.c[2 * i + 1] = r.length;
        self.dirty_c = true;
        if !self.rows.is_empty() || !self.new.is_empty() {
            self.cuts.insert(coords.to_vec(), self.new.len() / self.width());
            self.dirty_s = true;
        }
    }

    fn add_slice(&mut self, coords: &[usize], start: &[usize], shape: &[usize], r: Ref) {
        self.last.insert(coords.to_vec(), self.new.len() / self.width());
        self.new.extend(coords.iter().chain(start).chain(shape).map(|&x| x as i64));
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
                record: Ref::new(r[3 * nd] as u64, r[3 * nd + 1] as u64),
            })
            .collect()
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
    pub axes: Vec<(String, Column, Option<bool>)>,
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
        self.axes.push((name.to_string(), values, sorted));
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
    pub grid: Arc<Grid>,
    /// Threads that decode and encode this array's chunks (1: none); `File::set_workers`
    /// sets it for every array of a file.
    pub workers: usize,
    /// Bytes of working memory for chunk work to aim for (None: no limit); `File::set_max_memory`
    /// sets it for every array of a file.
    pub max_memory: Option<u64>,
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
        let id = meta.get("id").and_then(Value::as_u64).filter(|&i| i <= u16::MAX as u64).ok_or_else(|| err("bad id"))? as u16;
        let dtype = DType::parse(meta.get("dtype").and_then(Value::as_str).ok_or_else(|| err("no dtype"))?)?;
        let fill_json = meta.get("fill_value").cloned().unwrap_or(Value::Null);
        let fill_value = Scalar::from_json(&fill_json)?;
        let chunks: Vec<usize> = meta
            .get("chunks")
            .and_then(Value::as_array)
            .ok_or_else(|| err("no chunks"))?
            .iter()
            .map(|c| c.as_u64().filter(|&c| c > 0).map(|c| c as usize).ok_or_else(|| err("bad chunks")))
            .collect::<Result<_>>()?;
        let pipelines = match meta.get("pipelines") {
            None | Some(Value::Null) => None,
            p => Some(pipelines_from_json(p)?),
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
        let lv = (0..=levels).map(|l| Level { index_ref: index_refs.get(l).copied().flatten(), ..Default::default() }).collect();
        Ok(Array {
            name: name.to_string(),
            id,
            dtype,
            fill_value,
            fill_json,
            chunks,
            pipelines,
            codec_selection,
            levels,
            overview_method,
            overview,
            axes,
            n_entries,
            attrs: meta.get("attrs").cloned().unwrap_or(Value::Object(Default::default())),
            meta: meta.clone(),
            grid,
            catalog_ref: Ref::opt(meta, "catalog")?,
            coverage_ref: Ref::opt(meta, "coverage")?,
            src,
            writer: None,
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
        })
    }

    /// A new, empty array of a file open for writing.
    pub(crate) fn create(name: &str, id: u16, spec: ArraySpec, grid: Arc<Grid>, w: Arc<Writer>) -> Result<Array> {
        let spatial = grid.spatial_dims();
        let nd = 1 + spec.axes.len() + spatial.len();
        if spec.chunks.len() != nd {
            let mut dims = vec!["entry".to_string()];
            dims.extend(spec.axes.iter().map(|a| a.0.clone()));
            dims.extend(spatial.iter().map(|s| s.to_string()));
            return Err(value_err(format!("chunks must have {nd} values for dims ({})", dims.join(", "))));
        }
        if spec.chunks.contains(&0) {
            return Err(value_err("chunk sizes must be positive"));
        }
        let mut seen = HashSet::new();
        for (a, _, _) in &spec.axes {
            if a == "entry" || spatial.contains(&a.as_str()) {
                return Err(value_err("axis names must differ from 'entry' and the spatial dims"));
            }
            if !seen.insert(a.clone()) {
                return Err(value_err(format!("axis {a:?} given twice")));
            }
        }
        let fill = spec.fill_value.or_else(|| spec.dtype.is_float().then_some(Scalar::Float(f64::NAN)));
        let levels = match spec.overview {
            Some(_) => spec.overview_levels.map_or(grid.levels(), |l| l.min(grid.levels())),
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
        let axes = spec.axes.into_iter().map(|(n, v, s)| Axis::new(&n, v, s)).collect::<Result<Vec<_>>>()?;
        if spec.pipelines.as_ref().is_some_and(Vec::is_empty) {
            return Err(value_err("pipelines must not be empty"));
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
            levels,
            overview_method: spec.overview.map(|m| m.name().to_string()),
            overview: ov,
            axes,
            n_entries: 0,
            attrs: spec.attrs,
            meta: Value::Null,
            grid,
            src: w.clone(),
            writer: Some(w),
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
        self.catalog = Some(self.catalog()?);
        let lens: Vec<usize> = self.axes.iter().map(Axis::len).collect();
        self.cov = Some(match self.coverage_ref {
            Some(r) => {
                let v: Vec<i64> = vec_from_le(&zstd_decompress(&read_record(&*self.src, r)?)?);
                coverage::decode(&v, self.n_entries, &lens).map_err(|e| format_err(format!("array {:?}: {e}", self.name)))?
            }
            None => vec![Vec::new(); self.n_entries],
        });
        self.schema_written = self.pipelines.is_some();
        let nothing = !self.has_data()?;
        self.provisional = self.dtype.is_float()
            && nothing
            && self.pipelines.as_ref() == Some(&codecs::default_pipelines(self.dtype, self.delta_axis(), None));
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
        let v: Vec<i64> = vec_from_le(&zstd_decompress(&read_record(&*self.src, r)?)?);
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

    fn load_dir(&self, l: &mut Level) -> Result<Arc<Vec<i64>>> {
        if let Some(d) = &l.dir {
            return Ok(d.clone());
        }
        let d = match l.index_ref {
            Some(r) => vec_from_le(&zstd_decompress(&read_record(&*self.src, r)?)?),
            None => Vec::new(),
        };
        if d.len() % (4 + self.k()) != 0 {
            bail!("array {:?}: page directory has a partial row", self.name);
        }
        let d = Arc::new(d);
        l.dir = Some(d.clone());
        Ok(d)
    }

    /// The page directory of `level`: rows of chunk page ref, slice page ref, axis counts.
    pub(crate) fn directory(&self, level: usize) -> Result<Arc<Vec<i64>>> {
        let mut lv = self.lv.lock().unwrap();
        self.load_dir(&mut lv[level])
    }

    fn load_page(&self, l: &mut Level, level: usize, e: usize) -> Result<()> {
        if l.pages.contains_key(&e) {
            return Ok(());
        }
        let k = self.k();
        let nd = self.chunks.len();
        let shape = self.page_shape(level);
        let d = self.load_dir(l)?;
        let row = d.chunks_exact(4 + k).nth(e);
        let mut page = Page {
            pshape: shape.clone(),
            c: vec![0; 2 * shape.iter().product::<usize>()],
            rows: Vec::new(),
            nd,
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
                let c: Vec<u64> = vec_from_le(&zstd_decompress(&read_record(&*self.src, Ref::new(row[0] as u64, row[1] as u64))?)?);
                if c.len() != 2 * page.pshape.iter().product::<usize>() {
                    bail!("array {:?}: chunk page has {} values for shape {:?}", self.name, c.len(), page.pshape);
                }
                page.c = c;
            }
            if row[3] != 0 {
                let rows: Vec<i64> = vec_from_le(&zstd_decompress(&read_record(&*self.src, Ref::new(row[2] as u64, row[3] as u64))?)?);
                if !rows.len().is_multiple_of(3 * nd + 2) {
                    bail!("array {:?}: slice page has a partial row", self.name);
                }
                page.rows = rows;
            }
        }
        l.pages.insert(e, page);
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

    fn pipeline(&self, i: usize) -> Result<&Pipeline> {
        self.pipelines.as_ref().and_then(|p| p.get(i)).ok_or_else(|| format_err(format!("array {:?}: no pipeline {i}", self.name)))
    }

    // --- reading ----------------------------------------------------------------------

    /// Chunk `coords` at `level`: its CHNK record (or fill) with its SLCE records applied.
    pub fn read_chunk(&self, coords: &[usize], level: usize) -> Result<NdArray> {
        if coords.len() != self.chunks.len() {
            return Err(value_err("wrong number of chunk coordinates"));
        }
        let (base, slices) = self.chunk_records(coords, level)?;
        self.assemble(coords, level, base, &slices)
    }

    fn check_key(&self, key: &crate::container::ChunkKey, coords: &[usize], level: usize, what: &str) -> Result<()> {
        if key.array_id != self.id
            || key.level as usize != level
            || key.coords.len() != coords.len()
            || key.coords.iter().zip(coords).any(|(a, &b)| *a as usize != b)
        {
            bail!("{what} key mismatch at {coords:?}");
        }
        Ok(())
    }

    pub(crate) fn assemble(&self, coords: &[usize], level: usize, base: Option<Ref>, slices: &[SliceRef]) -> Result<NdArray> {
        let shape = self.chunk_shape(coords, level);
        let mut out = match base {
            Some(r) => {
                let payload = read_record(&*self.src, r)?;
                let (key, pidx, data) = parse_chunk_payload(&payload)?;
                self.check_key(&key, coords, level, "chunk")?;
                NdArray::new(shape.clone(), decode(data, self.pipeline(pidx)?, self.dtype, &shape)?)?
            }
            None => NdArray::full(self.dtype, &shape, self.fill_value),
        };
        for s in slices {
            let payload = read_record(&*self.src, s.record)?;
            let sp = parse_slice_payload(&payload)?;
            self.check_key(&sp.key, coords, level, "slice")?;
            let b = NdArray::new(sp.box_shape.clone(), decode(sp.data, self.pipeline(sp.pipeline)?, self.dtype, &sp.box_shape)?)?;
            out.paste(&b, &sp.box_start)?;
        }
        Ok(out)
    }

    /// `region` ((start, stop) per axis) of chunk `coords`: its CHNK record (or fill) with the
    /// parts of its SLCE records inside the region applied. Filters are undone only where the
    /// region needs them (see `codecs::decode_box`).
    pub(crate) fn assemble_box(
        &self,
        src: &dyn Source,
        coords: &[usize],
        level: usize,
        base: Option<Ref>,
        slices: &[SliceRef],
        region: &[(usize, usize)],
    ) -> Result<NdArray> {
        let shape: Vec<usize> = region.iter().map(|r| r.1 - r.0).collect();
        let cshape = self.chunk_shape(coords, level);
        let mut out = match base {
            Some(r) => {
                let payload = read_record(src, r)?;
                let (key, pidx, data) = parse_chunk_payload(&payload)?;
                self.check_key(&key, coords, level, "chunk")?;
                decode_box(data, self.pipeline(pidx)?, self.dtype, &cshape, region)?
            }
            None => NdArray::full(self.dtype, &shape, self.fill_value),
        };
        for s in slices {
            let payload = read_record(src, s.record)?;
            let sp = parse_slice_payload(&payload)?;
            self.check_key(&sp.key, coords, level, "slice")?;
            if sp.box_start.len() != region.len() || sp.box_shape.len() != region.len() {
                bail!("slice box has {} dimensions, expected {}", sp.box_start.len(), region.len());
            }
            if (0..region.len()).any(|a| sp.box_start[a] + sp.box_shape[a] > cshape[a]) {
                bail!("slice box {:?} at {:?} outside chunk shape {cshape:?}", sp.box_shape, sp.box_start);
            }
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
        let (base, slices) = self.chunk_records(&coords, level)?;
        let out = if self.src.remote() && base.is_some() as usize + slices.len() > 1 {
            // the chunk's records in one merged request
            let refs: Vec<Ref> = item_refs(base, &slices).collect();
            let got = self.src.read_many(&refs)?;
            let got = Fetched { got: refs.into_iter().zip(got).collect(), inner: &*self.src };
            self.assemble_box(&got, &coords, level, base, &slices, &region)?
        } else {
            self.assemble_box(&*self.src, &coords, level, base, &slices, &region)?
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
        // records read ahead (remote sources): the chunk's, then its slices'
        type Item = (Vec<usize>, Option<Ref>, Vec<SliceRef>, Vec<usize>, Option<Vec<Vec<u8>>>);
        let decode = |(coords, base, slices, at, pre): Item| {
            let region: Vec<(usize, usize)> = (0..nd).map(|a| per_axis[a][at[a]].3).collect();
            let part = match pre {
                Some(got) => {
                    let got = Fetched { got: item_refs(base, &slices).zip(got).collect(), inner: &*self.src };
                    self.assemble_box(&got, &coords, level, base, &slices, &region)?
                }
                None => self.assemble_box(&*self.src, &coords, level, base, &slices, &region)?,
            };
            let local: Vec<Vec<usize>> = (0..nd).map(|a| per_axis[a][at[a]].2.clone()).collect();
            let outpos: Vec<Vec<usize>> = (0..nd).map(|a| per_axis[a][at[a]].1.clone()).collect();
            // SAFETY: each chunk is one item, and chunks' positions in `out` are disjoint
            unsafe { shared.scatter(&part, &local, &outpos) }
        };
        // a remote source reads the records of a batch of chunks in a few merged requests
        let remote = self.src.remote();
        let flush = |batch: &mut Vec<Item>, push: &mut dyn FnMut(Item) -> Result<()>| -> Result<()> {
            let refs: Vec<Ref> = batch.iter().flat_map(|it| item_refs(it.1, &it.2)).collect();
            let mut got = self.src.read_many(&refs)?.into_iter();
            for mut it in batch.drain(..) {
                it.4 = Some(got.by_ref().take(usize::from(it.1.is_some()) + it.2.len()).collect());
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
                    let (base, slices) = self.chunk_records(&coords, level)?;
                    let empty = base.is_none() && slices.is_empty();
                    if remote && !empty {
                        bytes += item_refs(base, &slices).map(|r| r.length).sum::<u64>();
                        batch.push((coords, base, slices, odo.clone(), None));
                        if bytes >= cap {
                            flush(&mut batch, push)?;
                            bytes = 0;
                        }
                    } else if !empty || !prefilled {
                        push((coords, base, slices, odo.clone(), None))?;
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
        let mut clash: Vec<&str> = catalog.names().into_iter().filter(|c| self.axes.iter().any(|a| a.name == *c)).collect();
        if !clash.is_empty() {
            clash.sort();
            return Err(value_err(format!("catalog columns {clash:?} are axes of {:?}", self.name)));
        }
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
        payload.extend(table::encode(catalog, None)?);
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
    /// (default 0); `window_origin` the first (row, col) of a regular grid (irregular grids
    /// are written whole).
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
            _ => start.push(0),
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
        self.writer()?;
        let Some(a) = self.axes.iter_mut().find(|a| a.name == name) else {
            return Err(value_err(format!("array {:?} has no axis {name:?}", self.name)));
        };
        a.extend(values)?;
        self.schema_written = false;
        self.ensure_schema(None)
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
            let chosen = codecs::default_pipelines(self.dtype, self.delta_axis(), s.as_ref());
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
        for p in self.pipelines.as_ref().unwrap() {
            codecs::validate(p)?;
        }
        let w = self.writer()?.clone();
        for a in &mut self.axes {
            if a.values_ref.is_none() {
                a.values_ref = Some(w.write_record(b"BLOB", &a.bytes()?)?);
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
        let enc = match &box_start {
            None if fill => None,
            None => Some(encode_best(&block.data, &block.shape, pipelines, self.codec_selection)?),
            Some(_) => Some(encode_best(&block.data, &block.shape, pipelines, Selection::First)?),
        };
        Ok(Encoded { coords, start: box_start, shape: block.shape, fill, enc })
    }

    /// Store an encoded block: whole chunks as CHNK records, parts of chunks as SLCE records.
    /// Runs on the calling thread, in chunk order. Returns whether a slice was written.
    fn store_encoded(&self, level: usize, b: Encoded) -> Result<bool> {
        let Encoded { coords, start, shape, fill, enc } = b;
        let w = self.writer()?;
        let c32 = |v: &[usize]| v.iter().map(|&x| x as u32).collect::<Vec<u32>>();
        let Some(bs) = start else {
            let r = match enc {
                None => Ref::new(0, 0),
                Some((i, enc)) => w.write_record(b"CHNK", &chunk_payload(self.id, level as u8, &c32(&coords), i as u8, &enc))?,
            };
            self.with_page(level, coords[0], false, |p| p.set_chunk(&coords, r))?;
            return Ok(false);
        };
        if fill && self.with_page(level, coords[0], false, |p| p.chunk_len(&coords[1..]) == 0 && !p.has(&coords))? {
            return Ok(false); // nothing stored there yet, and nothing to store
        }
        let (i, enc) = enc.unwrap();
        let payload = slice_payload(self.id, level as u8, &c32(&coords), &c32(&bs), &c32(&shape), i as u8, &enc);
        let r = w.write_record(b"SLCE", &payload)?;
        self.with_page(level, coords[0], false, |p| p.add_slice(&coords, &bs, &shape, r))?;
        Ok(true)
    }

    /// Encode the blocks of a region on the workers and store them in chunk order; returns
    /// the chunks given slices.
    fn store_region(&self, data: NdRef<'_>, start: &[usize], level: usize) -> Result<Vec<Vec<usize>>> {
        let mut sliced = Vec::new();
        crate::pool::ordered(
            crate::pool::lanes(self.workers, self.max_memory, MEM_ENCODE * self.chunk_bytes()),
            |c| self.encode_block(level, self.cut(data, c)?),
            |e: Encoded| {
                let coords = e.coords.clone();
                if self.store_encoded(level, e)? {
                    sliced.push(coords);
                }
                Ok(())
            },
            |push| self.blocks(data.shape, start, level, |_, b| push(b)),
        )?;
        Ok(sliced)
    }

    fn write_region(&mut self, data: NdRef<'_>, start: &[usize], level: usize) -> Result<()> {
        let sliced = self.store_region(data, start, level)?;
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
        let axes: Vec<Value> = self
            .axes
            .iter()
            .map(
                |a| json!({"name": a.name, "dtype": a.dtype, "sorted": a.sorted, "values": a.values_ref.map_or(Value::Null, Ref::to_json)}),
            )
            .collect();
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
        if !schema_only {
            m["shape"] = json!(self.shape(0));
        }
        m
    }

    /// The current catalog and coverage (for commits and compaction).
    pub(crate) fn coverage_blob(&self) -> Result<Vec<u8>> {
        let cov = match &self.cov {
            Some(c) => coverage::encode(&c[..self.n_entries]),
            None => self.coverage()?.concat(),
        };
        Ok(zstd_i8(&cov))
    }

    /// Write the array's metadata BLOBs and index (just before the footer, so an open needs
    /// one read of the file's tail, SPEC §2.4) and return its manifest entry.
    pub(crate) fn commit_meta(&mut self, w: &Writer) -> Result<Value> {
        let mut m = self.write_meta(w)?;
        let index = (0..=self.levels).map(|lv| self.commit_level(w, lv, None)).collect::<Result<Vec<_>>>()?;
        m["index"] = Value::Array(index.into_iter().map(Ref::to_json).collect());
        self.meta = m.clone();
        Ok(m)
    }

    /// Axis, catalog and coverage BLOBs and the manifest entry without its index.
    pub(crate) fn write_meta(&mut self, w: &Writer) -> Result<Value> {
        for a in &mut self.axes {
            a.values_ref = Some(w.write_record(b"BLOB", &a.bytes()?)?);
        }
        let mut m = self.meta_json(false);
        let cat = self.catalog()?;
        let cov = self.coverage_blob()?;
        self.catalog_ref = if cat.rows > 0 { Some(w.write_record(b"BLOB", &table::encode(&cat, None)?)?) } else { None };
        m["catalog"] = self.catalog_ref.map_or(Value::Null, Ref::to_json);
        let cr = w.write_record(b"BLOB", &cov)?;
        self.coverage_ref = Some(cr);
        m["coverage"] = cr.to_json();
        Ok(m)
    }

    /// Write the dirty pages of `level` and a new directory; untouched pages keep their
    /// refs. Compaction passes the directory `rows` (entry chunk -> row) it has written.
    pub(crate) fn commit_level(&self, w: &Writer, level: usize, rows: Option<BTreeMap<usize, Vec<i64>>>) -> Result<Ref> {
        let k = self.k();
        let n_e = self.n_chunks(level)[0];
        let shape = self.page_shape(level);
        let mut lv = self.lv.lock().unwrap();
        let l = &mut lv[level];
        let old = self.load_dir(l)?;
        let mut d = vec![0i64; n_e * (4 + k)];
        let m = old.len().min(d.len());
        d[..m].copy_from_slice(&old[..m]);
        let rows = match rows {
            Some(r) => r,
            None => {
                let mut out = BTreeMap::new();
                let mut es: Vec<usize> = l.pages.iter().filter(|(_, p)| p.dirty_c || p.dirty_s).map(|(e, _)| *e).collect();
                es.sort_unstable();
                for e in es {
                    let p = l.pages.get_mut(&e).unwrap();
                    p.settle(&shape);
                    let row: Vec<i64> =
                        if (e + 1) * (4 + k) <= old.len() { old[e * (4 + k)..(e + 1) * (4 + k)].to_vec() } else { vec![0; 4 + k] };
                    let keep = |j: usize, dirty: bool| (!dirty && row[j + 1] != 0).then(|| Ref::new(row[j] as u64, row[j + 1] as u64));
                    let keep = (keep(0, p.dirty_c), keep(2, p.dirty_s));
                    out.insert(e, write_page(w, &p.c, &p.pshape, &p.rows, k, keep, &row[4..])?);
                    p.dirty_c = false;
                    p.dirty_s = false;
                }
                out
            }
        };
        for (e, row) in rows {
            d[e * (4 + k)..(e + 1) * (4 + k)].copy_from_slice(&row);
        }
        let r = w.write_record(b"BLOB", &zstd_i8(&d))?;
        l.dir = Some(Arc::new(d));
        l.index_ref = Some(r);
        Ok(r)
    }

    /// Bytes of the pages and of the chunks and slices they reference.
    pub(crate) fn live_index_bytes(&self) -> Result<u64> {
        let mut live = 0u64;
        for level in 0..=self.levels {
            let d = self.directory(level)?;
            live += d.chunks_exact(4 + self.k()).map(|r| (r[1] + r[3]) as u64).sum::<u64>();
            for e in 0..self.n_chunks(level)[0] {
                live += self.with_page(level, e, true, |p| {
                    p.c.as_chunks::<2>().0.iter().map(|x| x[1]).sum::<u64>()
                        + p.rows.chunks_exact(p.width()).map(|r| r[r.len() - 1] as u64).sum::<u64>()
                })?;
            }
        }
        Ok(live)
    }
}

/// Write a page's chunk index and slice index BLOBs (skipping empty ones, and reusing the
/// refs in `keep`); returns its directory row. A kept chunk index keeps the named-axis chunk
/// `counts` it was written with.
pub(crate) fn write_page(
    w: &Writer,
    c: &[u64],
    pshape: &[usize],
    rows: &[i64],
    k: usize,
    keep: (Option<Ref>, Option<Ref>),
    counts: &[i64],
) -> Result<Vec<i64>> {
    let pair = |r: Option<Ref>| r.map_or([0, 0], |r| [r.offset as i64, r.length as i64]);
    // the chunk index before the slice index, as the reference implementation writes them
    let cref = match keep.0 {
        Some(c) => Some(c),
        None if c.as_chunks::<2>().0.iter().any(|x| x[1] != 0) => {
            Some(w.write_record(b"BLOB", &zstd_i8(&c.iter().map(|&x| x as i64).collect::<Vec<_>>()))?)
        }
        None => None,
    };
    let sref = match keep.1 {
        Some(s) => Some(s),
        None if rows.is_empty() => None,
        None => Some(w.write_record(b"BLOB", &zstd_i8(rows))?),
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
