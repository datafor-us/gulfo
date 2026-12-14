//! Arrays (SPEC §2.3, §4): metadata, chunk and slice indexes, and reads.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::codecs::{Pipeline, decode, pipelines_from_json};
use crate::container::{Ref, Source, parse_chunk_payload, parse_slice_payload, read_record, zstd_decompress};
use crate::data::{DType, NdArray, Scalar, strides, vec_from_le};
use crate::error::{Result, bail, format_err, value_err};
use crate::grid::Grid;
use crate::table::{self, Column, Table};

/// A named axis: its values (a one-column table) and whether they are strictly increasing.
#[derive(Clone, Debug)]
pub struct Axis {
    pub name: String,
    pub sorted: bool,
    pub values: Column,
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
        Ok(Axis { name, sorted: a.get("sorted").and_then(Value::as_bool).unwrap_or(false), values: t.columns.remove(0) })
    }
}

/// The chunk and slice index of one entry chunk at one level (SPEC §4.6).
struct Page {
    /// Chunk counts the page was written with: named-axis chunks, then spatial chunks.
    pshape: Vec<usize>,
    /// (offset, length) per chunk over `pshape`.
    c: Vec<u64>,
    /// Slice rows: chunk coords, box start, box shape, offset, length (3·nd + 2 each).
    rows: Vec<i64>,
}

/// One slice record of a chunk.
#[derive(Clone, Debug)]
pub struct SliceRef {
    pub start: Vec<usize>,
    pub shape: Vec<usize>,
    pub record: Ref,
}

impl Page {
    fn chunk(&self, rest: &[usize]) -> Option<Ref> {
        if rest.iter().zip(&self.pshape).any(|(c, n)| c >= n) {
            return None;
        }
        let i: usize = rest.iter().zip(strides(&self.pshape)).map(|(c, s)| c * s).sum();
        let (off, len) = (self.c[2 * i], self.c[2 * i + 1]);
        (len != 0).then(|| Ref::new(off, len))
    }

    fn slices(&self, coords: &[usize]) -> Vec<SliceRef> {
        let nd = coords.len();
        self.rows
            .chunks_exact(3 * nd + 2)
            .filter(|r| r[..nd].iter().zip(coords).all(|(a, &b)| *a == b as i64))
            .map(|r| SliceRef {
                start: r[nd..2 * nd].iter().map(|&x| x as usize).collect(),
                shape: r[2 * nd..3 * nd].iter().map(|&x| x as usize).collect(),
                record: Ref::new(r[3 * nd] as u64, r[3 * nd + 1] as u64),
            })
            .collect()
    }
}

/// An array of a file: dims (entry, *named axes, *spatial).
pub struct Array {
    pub name: String,
    pub id: u16,
    pub dtype: DType,
    pub fill_value: Scalar,
    /// The manifest's `fill_value` as stored.
    pub fill_json: Value,
    pub chunks: Vec<usize>,
    pub pipelines: Vec<Pipeline>,
    /// Overview levels and method.
    pub levels: usize,
    pub overview_method: Option<String>,
    pub axes: Vec<Axis>,
    pub n_entries: usize,
    pub attrs: Value,
    /// The array's manifest entry.
    pub meta: Value,
    pub grid: Arc<Grid>,
    src: Arc<dyn Source>,
    catalog_ref: Option<Ref>,
    coverage_ref: Option<Ref>,
    index_refs: Vec<Option<Ref>>,
    dirs: Mutex<HashMap<usize, Arc<Vec<i64>>>>,
    pages: Mutex<HashMap<(usize, usize), Arc<Page>>>,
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
        let pipelines = pipelines_from_json(meta.get("pipelines"))?;
        let overview = meta.get("overview");
        let levels = overview.and_then(|o| o.get("levels")).and_then(Value::as_u64).unwrap_or(0) as usize;
        let overview_method = overview.and_then(|o| o.get("method")).and_then(Value::as_str).map(String::from);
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
        let index_refs = match meta.get("index") {
            Some(Value::Array(a)) => {
                a.iter().map(|r| if r.is_null() { Ok(None) } else { Ref::from_json(r).map(Some) }).collect::<Result<_>>()?
            }
            _ => Vec::new(),
        };
        Ok(Array {
            name: name.to_string(),
            id,
            dtype,
            fill_value,
            fill_json,
            chunks,
            pipelines,
            levels,
            overview_method,
            axes,
            n_entries,
            attrs: meta.get("attrs").cloned().unwrap_or(Value::Object(Default::default())),
            meta: meta.clone(),
            grid,
            catalog_ref: Ref::opt(meta, "catalog")?,
            coverage_ref: Ref::opt(meta, "coverage")?,
            index_refs,
            src,
            dirs: Mutex::new(HashMap::new()),
            pages: Mutex::new(HashMap::new()),
        })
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

    pub fn shape(&self, level: usize) -> Vec<usize> {
        let mut s = vec![self.n_entries];
        s.extend(self.axes.iter().map(Axis::len));
        s.extend(self.grid.spatial_shape(level));
        s
    }

    pub fn n_chunks(&self, level: usize) -> Vec<usize> {
        self.shape(level).iter().zip(&self.chunks).map(|(s, c)| s.div_ceil(*c)).collect()
    }

    /// The catalog (one row per entry), or an empty table.
    pub fn catalog(&self) -> Result<Table> {
        match self.catalog_ref {
            Some(r) => table::decode(&read_record(&*self.src, r)?),
            None => Ok(Table::default()),
        }
    }

    /// Coverage rows (SPEC §2.4): entry range, then a position range per named axis, as
    /// `[e0, e1, a0, a1, ...]`.
    pub fn coverage(&self) -> Result<Vec<Vec<i64>>> {
        let Some(r) = self.coverage_ref else { return Ok(Vec::new()) };
        let v: Vec<i64> = vec_from_le(&zstd_decompress(&read_record(&*self.src, r)?)?);
        let w = 2 + 2 * self.axes.len();
        if v.len() % w != 0 {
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

    /// Extent of chunk `coords`: spatial edge chunks are trimmed to the grid; entry and
    /// named-axis chunks always have the full chunk size (SPEC §2.3).
    pub fn chunk_shape(&self, coords: &[usize], level: usize) -> Vec<usize> {
        let shape = self.shape(level);
        let k = 1 + self.axes.len();
        (0..coords.len())
            .map(|i| if i < k { self.chunks[i] } else { (shape[i] - (coords[i] * self.chunks[i]).min(shape[i])).min(self.chunks[i]) })
            .collect()
    }

    fn directory(&self, level: usize) -> Result<Arc<Vec<i64>>> {
        let mut dirs = self.dirs.lock().unwrap();
        if let Some(d) = dirs.get(&level) {
            return Ok(d.clone());
        }
        let d = match self.index_refs.get(level).copied().flatten() {
            Some(r) => vec_from_le(&zstd_decompress(&read_record(&*self.src, r)?)?),
            None => Vec::new(),
        };
        if d.len() % (4 + self.axes.len()) != 0 {
            bail!("array {:?}: level {level} page directory has a partial row", self.name);
        }
        let d = Arc::new(d);
        dirs.insert(level, d.clone());
        Ok(d)
    }

    fn page(&self, level: usize, e: usize) -> Result<Arc<Page>> {
        if let Some(p) = self.pages.lock().unwrap().get(&(level, e)) {
            return Ok(p.clone());
        }
        let k = self.axes.len();
        let nd = self.chunks.len();
        let n_chunks = self.n_chunks(level);
        let d = self.directory(level)?;
        let row = d.chunks_exact(4 + k).nth(e);
        let mut page = Page { pshape: n_chunks[1..].to_vec(), c: Vec::new(), rows: Vec::new() };
        if let Some(row) = row {
            if row[1] != 0 {
                page.pshape = row[4..].iter().map(|&x| x.max(0) as usize).chain(n_chunks[1 + k..].iter().copied()).collect();
                let c: Vec<u64> = vec_from_le(&zstd_decompress(&read_record(&*self.src, Ref::new(row[0] as u64, row[1] as u64))?)?);
                if c.len() != 2 * page.pshape.iter().product::<usize>() {
                    bail!("array {:?}: chunk page has {} values for shape {:?}", self.name, c.len(), page.pshape);
                }
                page.c = c;
            }
            if row[3] != 0 {
                let rows: Vec<i64> = vec_from_le(&zstd_decompress(&read_record(&*self.src, Ref::new(row[2] as u64, row[3] as u64))?)?);
                if rows.len() % (3 * nd + 2) != 0 {
                    bail!("array {:?}: slice page has a partial row", self.name);
                }
                page.rows = rows;
            }
        }
        if page.c.is_empty() {
            page.pshape = vec![0; nd - 1];
        }
        let p = Arc::new(page);
        self.pages.lock().unwrap().insert((level, e), p.clone());
        Ok(p)
    }

    /// The CHNK record and the SLCE records (in write order) of chunk `coords`.
    pub fn chunk_records(&self, coords: &[usize], level: usize) -> Result<(Option<Ref>, Vec<SliceRef>)> {
        let p = self.page(level, coords[0])?;
        Ok((p.chunk(&coords[1..]), p.slices(coords)))
    }

    fn pipeline(&self, i: usize) -> Result<&Pipeline> {
        self.pipelines.get(i).ok_or_else(|| format_err(format!("array {:?}: no pipeline {i}", self.name)))
    }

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

    fn assemble(&self, coords: &[usize], level: usize, base: Option<Ref>, slices: &[SliceRef]) -> Result<NdArray> {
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

    /// Read a whole level.
    pub fn read(&self, level: usize) -> Result<NdArray> {
        let idx: Vec<Vec<usize>> = self.shape(level).iter().map(|&n| (0..n).collect()).collect();
        self.read_positions(&idx, level)
    }

    /// Read the cross product of per-dimension positions.
    pub fn read_positions(&self, idx: &[Vec<usize>], level: usize) -> Result<NdArray> {
        let shape: Vec<usize> = idx.iter().map(Vec::len).collect();
        let mut out = NdArray::full(self.dtype, &shape, self.fill_value);
        self.gather(idx, level, &mut out, &vec![None; idx.len()])?;
        Ok(out)
    }

    /// Copy the cross product of per-dimension positions `idx` into `out`, which holds fill.
    /// `dest` maps each dimension's positions to positions in `out` (None: 0, 1, ...).
    pub fn gather(&self, idx: &[Vec<usize>], level: usize, out: &mut NdArray, dest: &[Option<Vec<usize>>]) -> Result<()> {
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
        // per dimension: (chunk, positions in out, positions in the chunk)
        type Groups = Vec<(usize, Vec<usize>, Vec<usize>)>;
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
            per_axis.push(m.into_iter().map(|(c, (o, l))| (c, o, l)).collect());
        }
        let nd = per_axis.len();
        let mut odo = vec![0usize; nd];
        loop {
            let coords: Vec<usize> = (0..nd).map(|a| per_axis[a][odo[a]].0).collect();
            let (base, slices) = self.chunk_records(&coords, level)?;
            if base.is_some() || !slices.is_empty() {
                let chunk = self.assemble(&coords, level, base, &slices)?;
                let local: Vec<Vec<usize>> = (0..nd).map(|a| per_axis[a][odo[a]].2.clone()).collect();
                let outpos: Vec<Vec<usize>> = (0..nd).map(|a| per_axis[a][odo[a]].1.clone()).collect();
                chunk.scatter_into(&local, out, &outpos)?;
            }
            let mut a = nd;
            loop {
                if a == 0 {
                    return Ok(());
                }
                a -= 1;
                odo[a] += 1;
                if odo[a] < per_axis[a].len() {
                    break;
                }
                odo[a] = 0;
            }
        }
    }
}
