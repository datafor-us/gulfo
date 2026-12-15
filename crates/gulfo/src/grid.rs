//! Grids (SPEC §1.1, §3): regular (optionally masked), irregular (polygons or an arc-node
//! topology) and cell subsets of an irregular grid; fingerprints (§3.6).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::codecs::unpack_bits;
use crate::container::{Ref, Source, read_record, zstd_decompress};
use crate::error::{Result, bail, format_err, value_err};
use crate::jcs;
use crate::table::{self, Table, Values, hex};
use crate::topology::{self, MultiPolygon};

fn sha(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

fn u64_of(v: &Value, key: &str) -> Result<usize> {
    v.get(key).and_then(Value::as_u64).map(|x| x as usize).ok_or_else(|| format_err(format!("grid definition needs an integer {key:?}")))
}

fn ref_of(v: &Value, key: &str) -> Result<Ref> {
    Ref::opt(v, key)?.ok_or_else(|| format_err(format!("grid definition has no {key:?}")))
}

/// int32 values of a zstd BLOB (parent indexes, subset cells).
pub(crate) fn i32_blob(src: &dyn Source, r: Ref) -> Result<Vec<i32>> {
    let b = zstd_decompress(&read_record(src, r)?)?;
    if b.len() % 4 != 0 {
        bail!("int32 BLOB of {} bytes", b.len());
    }
    Ok(crate::data::vec_from_le(&b))
}

/// Digest of a grid BLOB's decoded content (SPEC §3.6).
fn blob_digest(key: &str, payload: &[u8]) -> Result<String> {
    match key {
        "cells" => table::decode(payload)?.digest(),
        "arcs" => topology::arcs_digest(payload),
        _ => Ok(sha(&zstd_decompress(payload)?)),
    }
}

/// The fingerprint of grid definition `d` (SPEC §3.6), reading BLOBs through `payload`.
pub fn compute_fingerprint(d: &Value, payload: &dyn Fn(Ref) -> Result<Vec<u8>>) -> Result<String> {
    let Some(obj) = d.as_object() else { bail!("grid definition is not an object") };
    let mut d = obj.clone();
    d.remove("fingerprint");
    match d.get("type").and_then(Value::as_str) {
        Some("regular") => {
            if let Some(r) = Ref::opt(&Value::Object(d.clone()), "mask")? {
                d.insert("mask".into(), Value::String(blob_digest("mask", &payload(r)?)?));
            }
            Ok(format!("sha256:{}", sha(jcs::canonical(&Value::Object(d))?.as_bytes())))
        }
        Some("irregular") => {
            let levels = d.get("levels").and_then(Value::as_array).cloned().unwrap_or_default();
            let mut hashes = Vec::new();
            let top = Value::Object(d.clone());
            for e in std::iter::once(&top).chain(levels.iter()) {
                for k in ["parent", "cells", "arcs"] {
                    if let Some(r) = e.get(k) {
                        hashes.push(Value::String(blob_digest(k, &payload(Ref::from_json(r)?)?)?));
                    }
                }
            }
            let mut counts = vec![d.get("count").cloned().unwrap_or(Value::Null)];
            counts.extend(levels.iter().map(|l| l.get("count").cloned().unwrap_or(Value::Null)));
            for k in ["cells", "arcs", "index", "levels"] {
                d.remove(k);
            }
            d.insert("counts".into(), Value::Array(counts));
            let doc = json!({"def": Value::Object(d), "blobs": hashes});
            Ok(format!("sha256:{}", sha(jcs::canonical(&doc)?.as_bytes())))
        }
        t => bail!("unknown grid type {t:?}"),
    }
}

/// A regular grid: `shape` cells with an affine `transform` (GDAL order), and an optional
/// mask of valid cells.
pub struct RegularGrid {
    pub crs: String,
    pub transform: [f64; 6],
    pub shape: (usize, usize),
    pub levels: usize,
    pub fingerprint: Option<String>,
    pub def: Value,
    /// Masks decoded so far, by level; level 0 is read from `mask_src` on first use.
    masks: Mutex<BTreeMap<usize, Option<Arc<Vec<bool>>>>>,
    mask_src: Option<Box<(Arc<dyn Source>, Ref)>>,
}

impl RegularGrid {
    /// A new grid. `mask` (row-major, `shape`) marks the valid cells; one with every cell
    /// valid is dropped. Without `levels`, overviews are added until the largest side is at
    /// most 256 cells.
    pub fn new(
        crs: &str,
        transform: [f64; 6],
        shape: (usize, usize),
        mask: Option<Vec<bool>>,
        levels: Option<usize>,
    ) -> Result<RegularGrid> {
        let mask = match mask {
            Some(m) if m.len() != shape.0 * shape.1 => return Err(value_err("mask shape does not match grid shape")),
            Some(m) if m.iter().all(|&b| b) => None,
            m => m.map(Arc::new),
        };
        let mut g = RegularGrid {
            crs: crs.to_string(),
            transform,
            shape,
            levels: 0,
            fingerprint: None,
            def: Value::Null,
            masks: Mutex::new(BTreeMap::from([(0, mask)])),
            mask_src: None,
        };
        g.levels = levels.unwrap_or_else(|| {
            let mut lv = 0;
            while {
                let (h, w) = g.spatial_shape(lv);
                h.max(w) > 256
            } {
                lv += 1;
            }
            lv
        });
        Ok(g)
    }

    /// Write the grid's BLOBs and return its definition, with its fingerprint.
    pub fn write(&mut self, w: &crate::container::Writer) -> Result<Value> {
        let mut d = json!({"type": "regular", "crs": self.crs, "transform": self.transform.to_vec(),
                           "shape": [self.shape.0, self.shape.1], "levels": self.levels, "mask": null});
        let mut payload = Vec::new();
        if let Some(m) = self.mask(0)? {
            payload = crate::codecs::zstd_compress(&crate::codecs::pack_bits(&m), 9);
            d["mask"] = w.write_record(b"BLOB", &payload)?.to_json();
        }
        let fp = compute_fingerprint(&d, &|_| Ok(payload.clone()))?;
        d["fingerprint"] = Value::String(fp.clone());
        self.fingerprint = Some(fp);
        self.def = d.clone();
        Ok(d)
    }

    fn read(d: &Value, src: Arc<dyn Source>) -> Result<RegularGrid> {
        let crs = d.get("crs").and_then(Value::as_str).unwrap_or_default().to_string();
        let t = d.get("transform").and_then(Value::as_array).ok_or_else(|| format_err("regular grid has no transform"))?;
        if t.len() != 6 {
            bail!("transform needs 6 numbers");
        }
        let mut transform = [0.0; 6];
        for (o, v) in transform.iter_mut().zip(t) {
            *o = v.as_f64().ok_or_else(|| format_err("bad transform"))?;
        }
        let s = d.get("shape").and_then(Value::as_array).ok_or_else(|| format_err("regular grid has no shape"))?;
        let dim = |i: usize| s.get(i).and_then(Value::as_u64).map(|x| x as usize).ok_or_else(|| format_err("bad grid shape"));
        let shape = (dim(0)?, dim(1)?);
        let levels = u64_of(d, "levels")?;
        // the mask is read on first use: readers rarely need it
        let mask_src = Ref::opt(d, "mask")?.map(|r| Box::new((src, r)));
        let masks = if mask_src.is_some() { BTreeMap::new() } else { BTreeMap::from([(0, None)]) };
        Ok(RegularGrid {
            crs,
            transform,
            shape,
            levels,
            fingerprint: d.get("fingerprint").and_then(Value::as_str).map(String::from),
            def: d.clone(),
            masks: Mutex::new(masks),
            mask_src,
        })
    }

    pub fn spatial_shape(&self, level: usize) -> (usize, usize) {
        let k = 1usize << level;
        (self.shape.0.div_ceil(k), self.shape.1.div_ceil(k))
    }

    /// Valid cells at `level`, row-major; `None` when every cell is valid. A cell of level k
    /// is valid when any of its children is.
    pub fn mask(&self, level: usize) -> Result<Option<Arc<Vec<bool>>>> {
        let mut m = self.masks.lock().unwrap();
        if let std::collections::btree_map::Entry::Vacant(e) = m.entry(0) {
            let (src, r) = &**self.mask_src.as_ref().expect("level 0 is missing only while the mask is unread");
            let bits = zstd_decompress(&read_record(&**src, *r)?)?;
            e.insert(Some(Arc::new(unpack_bits(&bits, self.shape.0 * self.shape.1)?)));
        }
        for lv in 1..=level {
            if m.contains_key(&lv) {
                continue;
            }
            let prev = m[&(lv - 1)].clone();
            let next = prev.map(|p| {
                let (h, w) = self.spatial_shape(lv - 1);
                let (h2, w2) = self.spatial_shape(lv);
                let mut out = vec![false; h2 * w2];
                for r in 0..h {
                    for c in 0..w {
                        if p[r * w + c] {
                            out[(r / 2) * w2 + c / 2] = true;
                        }
                    }
                }
                Arc::new(out)
            });
            m.insert(lv, next);
        }
        Ok(m[&level].clone())
    }

    pub fn level_transform(&self, level: usize) -> [f64; 6] {
        let [a, b, c, d, e, f] = self.transform;
        let k = (1u64 << level) as f64;
        [a * k, b * k, c, d * k, e * k, f]
    }
}

/// An irregular grid: cells with polygon geometry, stored in a cells table per level.
pub struct IrregularGrid {
    pub crs: String,
    pub geometry_encoding: String,
    pub topology: Option<Value>,
    /// Cell count of each level, level 0 first.
    pub counts: Vec<usize>,
    pub fingerprint: Option<String>,
    pub def: Value,
    src: Arc<dyn Source>,
}

impl IrregularGrid {
    fn read(d: &Value, src: Arc<dyn Source>) -> Result<IrregularGrid> {
        let mut counts = vec![u64_of(d, "count")?];
        for lv in d.get("levels").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
            counts.push(u64_of(lv, "count")?);
        }
        Ok(IrregularGrid {
            crs: d.get("crs").and_then(Value::as_str).unwrap_or_default().to_string(),
            geometry_encoding: d.get("geometry_encoding").and_then(Value::as_str).unwrap_or("polygons").to_string(),
            topology: d.get("topology").cloned(),
            counts,
            fingerprint: d.get("fingerprint").and_then(Value::as_str).map(String::from),
            def: d.clone(),
            src,
        })
    }

    /// The source the grid's BLOBs are read from.
    pub(crate) fn source(&self) -> &Arc<dyn Source> {
        &self.src
    }

    pub fn levels(&self) -> usize {
        self.counts.len() - 1
    }

    fn entry(&self, level: usize) -> Result<&Value> {
        if level > self.levels() {
            return Err(value_err(format!("the grid has {} overview levels", self.levels())));
        }
        Ok(if level == 0 { &self.def } else { &self.def["levels"][level - 1] })
    }

    /// The level's cells table.
    pub fn cells(&self, level: usize) -> Result<Table> {
        self.cell_columns(level, None)
    }

    /// Some columns of the level's cells table (all of them with None): the others, such as
    /// the geometry, are not decoded. Names the table lacks are left out.
    pub fn cell_columns(&self, level: usize, names: Option<&[&str]>) -> Result<Table> {
        let t = table::decode_columns(&read_record(&*self.src, ref_of(self.entry(level)?, "cells")?)?, names)?;
        if t.rows != self.counts[level] {
            bail!("level {level} cells table has {} rows, count is {}", t.rows, self.counts[level]);
        }
        Ok(t)
    }

    /// Cell areas (the aggregation weights of overviews).
    pub fn area(&self, level: usize) -> Result<Vec<f64>> {
        self.cell_columns(level, Some(&["area"]))?
            .column("area")
            .and_then(|c| c.values.as_f64())
            .ok_or_else(|| format_err("cells table has no numeric area column"))
    }

    /// Cell ids (level 0) or cell indexes (overview levels).
    pub fn ids(&self, level: usize) -> Result<Vec<i64>> {
        self.cell_columns(level, Some(&["id"]))?
            .column("id")
            .and_then(|c| c.values.as_i64())
            .ok_or_else(|| format_err("cells table has no integer id column"))
    }

    /// Cell of `level` that each cell of `level - 1` belongs to.
    pub fn parent(&self, level: usize) -> Result<Vec<i32>> {
        if level == 0 {
            return Err(value_err("level 0 has no parents"));
        }
        let p = i32_blob(&*self.src, ref_of(self.entry(level)?, "parent")?)?;
        if p.len() != self.counts[level - 1] {
            bail!("level {level} parent has {} values, level {} has {} cells", p.len(), level - 1, self.counts[level - 1]);
        }
        Ok(p)
    }

    /// Bounding box (xmin, ymin, xmax, ymax; NaN for no geometry) of each row group of the
    /// level's cells table, if it has an index.
    pub fn group_bounds(&self, level: usize) -> Result<Option<Vec<[f64; 4]>>> {
        let Some(r) = Ref::opt(self.entry(level)?, "index")? else { return Ok(None) };
        let b = zstd_decompress(&read_record(&*self.src, r)?)?;
        if b.len() % 32 != 0 {
            bail!("group index of {} bytes", b.len());
        }
        let v: Vec<f64> = crate::data::vec_from_le(&b);
        Ok(Some(v.chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]).collect()))
    }

    /// Geometry of every cell of a topology grid (`None` for cells without geometry).
    pub fn topology_geometries(&self, level: usize) -> Result<Vec<Option<MultiPolygon>>> {
        let Some(t) = &self.topology else { bail!("grid has no topology") };
        let quantum = t.get("quantum").and_then(Value::as_f64).ok_or_else(|| format_err("topology has no quantum"))?;
        let o = t.get("origin").and_then(Value::as_array).ok_or_else(|| format_err("topology has no origin"))?;
        let origin = [o.first().and_then(Value::as_f64).unwrap_or(f64::NAN), o.get(1).and_then(Value::as_f64).unwrap_or(f64::NAN)];
        let cells = self.cell_columns(level, Some(&["faces"]))?;
        let faces = cells.column("faces").ok_or_else(|| format_err("cells table has no faces column"))?;
        let arcs = read_record(&*self.src, ref_of(self.entry(level)?, "arcs")?)?;
        topology::decode_faces(faces, &arcs, origin, quantum)
    }

    /// Geometry of every cell as little-endian WKB (`None` for cells without geometry). A
    /// topology grid's cells are a Polygon when they have one part, otherwise a MultiPolygon.
    pub fn geometries_wkb(&self, level: usize) -> Result<Vec<Option<Vec<u8>>>> {
        if self.geometry_encoding == "topology" {
            return Ok(self.topology_geometries(level)?.iter().map(|g| g.as_ref().map(topology::to_wkb)).collect());
        }
        let t = self.cell_columns(level, Some(&["geometry"]))?;
        let c = t.column("geometry").ok_or_else(|| format_err("cells table has no geometry column"))?;
        let Values::Bytes { lens, data } = &c.values else { bail!("geometry column has type {}", c.ty.name()) };
        let offs = Values::offsets(lens);
        Ok((0..lens.len()).map(|i| c.is_valid(i).then(|| data[offs[i]..offs[i + 1]].to_vec())).collect())
    }

    /// Recompute the fingerprint from the definition and its BLOBs.
    pub fn compute_fingerprint(&self) -> Result<String> {
        compute_fingerprint(&self.def, &|r| read_record(&*self.src, r))
    }
}

/// Some level-0 cells of an irregular grid, by strictly increasing storage index (SPEC §1.5).
pub struct SubsetGrid {
    pub grid: Arc<Grid>,
    pub indexes: Vec<usize>,
}

/// A grid of any kind.
pub enum Grid {
    Regular(RegularGrid),
    Irregular(IrregularGrid),
    Subset(SubsetGrid),
}

impl Grid {
    /// Read an embedded grid definition (`type` regular or irregular).
    pub fn read(d: &Value, src: Arc<dyn Source>) -> Result<Grid> {
        match d.get("type").and_then(Value::as_str) {
            Some("regular") => Ok(Grid::Regular(RegularGrid::read(d, src)?)),
            Some("irregular") => Ok(Grid::Irregular(IrregularGrid::read(d, src)?)),
            t => bail!("unknown grid type {t:?}"),
        }
    }

    /// A subset of `grid`'s level-0 cells.
    pub fn subset(grid: Arc<Grid>, indexes: Vec<usize>) -> Result<Grid> {
        let Grid::Irregular(g) = grid.as_ref() else { return Err(value_err("a cell subset needs an irregular grid")) };
        if indexes.is_empty() {
            return Err(value_err("a cell subset needs at least one cell"));
        }
        if indexes.windows(2).any(|w| w[1] <= w[0]) {
            return Err(value_err("subset cells must be strictly increasing storage indexes"));
        }
        if *indexes.last().unwrap() >= g.counts[0] {
            return Err(value_err("subset cells out of range"));
        }
        Ok(Grid::Subset(SubsetGrid { grid, indexes }))
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Grid::Regular(_) => "regular",
            Grid::Irregular(_) => "irregular",
            Grid::Subset(_) => "subset",
        }
    }

    pub fn fingerprint(&self) -> Option<&str> {
        match self {
            Grid::Regular(g) => g.fingerprint.as_deref(),
            Grid::Irregular(g) => g.fingerprint.as_deref(),
            Grid::Subset(s) => s.grid.fingerprint(),
        }
    }

    pub fn crs(&self) -> &str {
        match self {
            Grid::Regular(g) => &g.crs,
            Grid::Irregular(g) => &g.crs,
            Grid::Subset(s) => s.grid.crs(),
        }
    }

    /// Overview levels (0 for a subset).
    pub fn levels(&self) -> usize {
        match self {
            Grid::Regular(g) => g.levels,
            Grid::Irregular(g) => g.levels(),
            Grid::Subset(_) => 0,
        }
    }

    pub fn spatial_dims(&self) -> Vec<&'static str> {
        match self {
            Grid::Regular(_) => vec!["y", "x"],
            _ => vec!["cell"],
        }
    }

    pub fn spatial_shape(&self, level: usize) -> Vec<usize> {
        match self {
            Grid::Regular(g) => {
                let (h, w) = g.spatial_shape(level);
                vec![h, w]
            }
            Grid::Irregular(g) => vec![g.counts.get(level).copied().unwrap_or(0)],
            Grid::Subset(s) => vec![s.indexes.len()],
        }
    }

    /// Recompute the fingerprint of an embedded grid (SPEC §3.6).
    pub fn compute_fingerprint(&self, src: &dyn Source) -> Result<String> {
        match self {
            Grid::Regular(g) => compute_fingerprint(&g.def, &|r| read_record(src, r)),
            Grid::Irregular(g) => g.compute_fingerprint(),
            Grid::Subset(s) => s.grid.compute_fingerprint(src),
        }
    }
}
