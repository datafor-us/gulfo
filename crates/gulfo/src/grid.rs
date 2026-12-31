//! Grids (SPEC §1.1, §3): regular (optionally masked), irregular (polygons or an arc-node
//! topology) and cell subsets of an irregular grid; fingerprints (§3.6).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::codecs::unpack_bits;
use crate::container::{Ref, Source, Writer, read_record, read_records};
use crate::data::{DType, Data};
use crate::error::{Result, bail, format_err, value_err};
use crate::jcs;
use crate::table::{self, ColType, Column, Table, Values, hex};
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

/// The int32 column `name` of a one-column table BLOB (parent indexes, subset cells).
pub(crate) fn i32_blob(src: &dyn Source, r: Ref, name: &str) -> Result<Vec<i32>> {
    match table::decode_single(&read_record(src, r)?, name, DType::Int32)? {
        Data::Int32(v) => Ok(v),
        _ => unreachable!(),
    }
}

/// The packed bits of a regular grid's mask table (SPEC §3.1).
pub(crate) fn mask_bits(payload: &[u8]) -> Result<Vec<u8>> {
    match table::decode_single(payload, "bits", DType::UInt8)? {
        Data::UInt8(v) => Ok(v),
        _ => unreachable!(),
    }
}

/// The manifest form of a CRS (SPEC §3): an `AUTHORITY:CODE` string as is, or a PROJJSON
/// object given as JSON text. Anything else (WKT, PROJ strings, lower-case authorities) is
/// rejected.
pub fn crs_json(crs: &str) -> Result<Value> {
    if crs.trim_start().starts_with('{') {
        let v: Value = serde_json::from_str(crs).map_err(|e| value_err(format!("bad PROJJSON CRS: {e}")))?;
        return Ok(v);
    }
    let ok = crs.split_once(':').is_some_and(|(a, c)| {
        a.chars().next().is_some_and(|ch| ch.is_ascii_uppercase())
            && a.chars().all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
            && !c.is_empty()
            && !c.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    });
    if !ok {
        return Err(value_err(format!("CRS {crs:?} must be AUTHORITY:CODE (such as \"EPSG:32615\") or a PROJJSON object")));
    }
    Ok(Value::String(crs.to_string()))
}

/// Whether a CRS is geographic, so that its planar areas are square degrees (SPEC §3). Without
/// a CRS database this knows the common geographic codes and PROJJSON's `GeographicCRS`
/// (also as the base of a `BoundCRS`); other CRSs count as projected.
pub fn is_geographic_crs(crs: &str) -> bool {
    if crs.trim_start().starts_with('{') {
        let Ok(v) = serde_json::from_str::<Value>(crs) else { return false };
        let ty = |v: &Value| v.get("type").and_then(Value::as_str).map(str::to_string);
        return match ty(&v).as_deref() {
            Some("GeographicCRS") => true,
            Some("BoundCRS") => v.get("source_crs").and_then(ty).as_deref() == Some("GeographicCRS"),
            _ => false,
        };
    }
    const GEOGRAPHIC: &[&str] = &[
        "EPSG:4326",
        "EPSG:4269",
        "EPSG:4258",
        "EPSG:4267",
        "EPSG:4283",
        "EPSG:4167",
        "EPSG:4612",
        "EPSG:4674",
        "EPSG:4979",
        "EPSG:4617",
        "EPSG:6318",
        "EPSG:7844",
        "EPSG:9057",
        "OGC:CRS84",
        "OGC:CRS83",
        "OGC:CRS27",
        "OGC:CRS84h",
    ];
    GEOGRAPHIC.contains(&crs)
}

/// A grid definition's CRS as a string: `AUTHORITY:CODE`, or the canonical JSON of a
/// PROJJSON object, so that equal CRSs (SPEC §3) have equal strings.
pub fn crs_of(d: &Value) -> Result<String> {
    match d.get("crs") {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(v @ Value::Object(_)) => jcs::canonical(v),
        _ => bail!("grid definition has no crs"),
    }
}

/// A definition's `crs_epoch`, a decimal year.
fn crs_epoch_of(d: &Value) -> Result<Option<f64>> {
    match d.get("crs_epoch") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_f64().filter(|x| x.is_finite()).map(Some).ok_or_else(|| format_err("crs_epoch must be a number")),
    }
}

/// Add `crs` and `crs_epoch` to a new definition.
fn put_crs(d: &mut Value, crs: &str, epoch: Option<f64>) -> Result<()> {
    d["crs"] = crs_json(crs)?;
    if let Some(e) = epoch {
        if !e.is_finite() {
            return Err(value_err("crs_epoch must be finite"));
        }
        d["crs_epoch"] = Value::from(e);
    }
    Ok(())
}

/// The fingerprint scheme of this specification (SPEC §3.6).
pub const FINGERPRINT_SCHEME: &str = "gulfo1-sha256";

fn column_digest(t: &Table, name: &str, ty: DType) -> Result<String> {
    match t.column(name) {
        Some(Column { ty: ColType::Prim(d), values: Values::Prim(v), .. }) if *d == ty => Ok(sha(&v.to_le_bytes())),
        _ => bail!("cells table has no {} column {name:?}", ty.name()),
    }
}

/// The geometry of a level's cells, from its cells table and (topology) arcs BLOB.
fn level_geometry(d: &Value, entry: &Value, cells: &Table, payload: &dyn Fn(Ref) -> Result<Vec<u8>>) -> Result<Vec<Option<MultiPolygon>>> {
    if let Some(t) = d.get("topology") {
        let quantum = t.get("quantum").and_then(Value::as_f64).ok_or_else(|| format_err("topology has no quantum"))?;
        let o = t.get("origin").and_then(Value::as_array).filter(|o| o.len() == 2).ok_or_else(|| format_err("topology has no origin"))?;
        let origin = [o[0].as_f64().unwrap_or(f64::NAN), o[1].as_f64().unwrap_or(f64::NAN)];
        let faces = cells.column("faces").ok_or_else(|| format_err("cells table has no faces column"))?;
        topology::decode_faces(faces, &payload(ref_of(entry, "arcs")?)?, origin, quantum)
    } else {
        let c = cells.column("geometry").ok_or_else(|| format_err("cells table has no geometry column"))?;
        let Values::Bytes { lens, data } = &c.values else { bail!("geometry column has type {}", c.ty.name()) };
        let offs = Values::offsets(lens);
        (0..lens.len()).map(|i| c.is_valid(i).then(|| topology::from_wkb(&data[offs[i]..offs[i + 1]])).transpose()).collect()
    }
}

/// The fingerprint of grid definition `d` (SPEC §3.6), reading BLOBs through `payload`.
pub fn compute_fingerprint(d: &Value, payload: &dyn Fn(Ref) -> Result<Vec<u8>>) -> Result<String> {
    let Some(obj) = d.as_object() else { bail!("grid definition is not an object") };
    let mut def = obj.clone();
    def.remove("fingerprint");
    let digest = match def.get("type").and_then(Value::as_str) {
        Some("regular") => {
            if let Some(r) = Ref::opt(d, "mask")? {
                def.insert("mask".into(), Value::String(sha(&mask_bits(&payload(r)?)?)));
            }
            sha(jcs::canonical(&Value::Object(def))?.as_bytes())
        }
        Some("irregular") => {
            let levels = d.get("levels").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
            let mut counts = vec![u64_of(d, "count")?];
            for lv in levels {
                counts.push(u64_of(lv, "count")?);
            }
            let cells0 = table::decode(&payload(ref_of(d, "cells")?)?)?;
            if cells0.rows != counts[0] {
                bail!("level 0 cells table has {} rows, count is {}", cells0.rows, counts[0]);
            }
            let geometry = level_geometry(d, d, &cells0, payload)?;
            let mut hashes = vec![
                column_digest(&cells0, "id", DType::Int64)?,
                column_digest(&cells0, "area", DType::Float64)?,
                topology::geometry_digest(geometry.iter().map(Option::as_ref)),
            ];
            for (k, lv) in levels.iter().enumerate() {
                let parent = table::decode(&payload(ref_of(lv, "parent")?)?)?;
                if parent.rows != counts[k] {
                    bail!("level {} parent has {} values, level {k} has {} cells", k + 1, parent.rows, counts[k]);
                }
                hashes.push(column_digest(&parent, "parent", DType::Int32)?);
                let cells = table::decode_columns(&payload(ref_of(lv, "cells")?)?, Some(&["area"]))?;
                hashes.push(column_digest(&cells, "area", DType::Float64)?);
            }
            for k in ["bbox", "cells", "arcs", "id_index", "levels", "count", "geometry_encoding", "topology", "order"] {
                def.remove(k);
            }
            let doc = json!({"def": Value::Object(def), "counts": counts, "digests": hashes});
            sha(jcs::canonical(&doc)?.as_bytes())
        }
        t => bail!("unknown grid type {t:?}"),
    };
    Ok(format!("{FINGERPRINT_SCHEME}:{digest}"))
}

/// A regular grid: `shape` cells with an affine `transform` (GDAL order), and an optional
/// mask of valid cells.
pub struct RegularGrid {
    /// `AUTHORITY:CODE`, or a PROJJSON object as canonical JSON text.
    pub crs: String,
    /// The coordinate epoch of a dynamic CRS, as a decimal year.
    pub crs_epoch: Option<f64>,
    pub transform: [f64; 6],
    pub shape: (usize, usize),
    /// The writer's default overview depth for new arrays on the grid; not stored (SPEC §1.1:
    /// a regular grid's levels follow from its shape, and each array chooses how many).
    pub default_levels: usize,
    pub fingerprint: Option<String>,
    pub def: Value,
    /// Masks decoded so far, by level; level 0 is read from `mask_src` on first use.
    masks: Mutex<BTreeMap<usize, Option<Arc<Vec<bool>>>>>,
    mask_src: Option<Box<(Arc<dyn Source>, Ref)>>,
}

impl RegularGrid {
    /// A new grid. `mask` (row-major, `shape`) marks the valid cells; one with every cell
    /// valid is dropped. `levels` is the default overview depth of new arrays; without it,
    /// overviews are added until the largest side is at most 256 cells.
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
        crs_json(crs)?;
        let mut g = RegularGrid {
            crs: crs.to_string(),
            crs_epoch: None,
            transform,
            shape,
            default_levels: 0,
            fingerprint: None,
            def: Value::Null,
            masks: Mutex::new(BTreeMap::from([(0, mask)])),
            mask_src: None,
        };
        g.default_levels = levels.map_or_else(|| g.auto_levels(), |l| l.min(g.max_levels()));
        Ok(g)
    }

    /// Write the grid's BLOBs and return its definition, with its fingerprint.
    pub fn write(&mut self, w: &crate::container::Writer) -> Result<Value> {
        let mut d = json!({"type": "regular", "transform": self.transform.to_vec(),
                           "shape": [self.shape.0, self.shape.1], "mask": null});
        put_crs(&mut d, &self.crs, self.crs_epoch)?;
        let mut payload = Vec::new();
        if let Some(m) = self.mask(0)? {
            payload = table::encode_for(w, &table::single("bits", Data::UInt8(crate::codecs::pack_bits(&m))), None)?;
            d["mask"] = w.write_record(b"BLOB", &payload)?.to_json();
        }
        let fp = compute_fingerprint(&d, &|_| Ok(payload.clone()))?;
        d["fingerprint"] = Value::String(fp.clone());
        self.fingerprint = Some(fp);
        self.def = d.clone();
        Ok(d)
    }

    fn read(d: &Value, src: Arc<dyn Source>) -> Result<RegularGrid> {
        let crs = crs_of(d)?;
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
        if shape.0 == 0 || shape.1 == 0 || shape.0.checked_mul(shape.1).is_none_or(|n| n as u64 > 1 << 53) {
            bail!("bad grid shape");
        }
        // the mask is read on first use: readers rarely need it
        let mask_src = Ref::opt(d, "mask")?.map(|r| Box::new((src, r)));
        let masks = if mask_src.is_some() { BTreeMap::new() } else { BTreeMap::from([(0, None)]) };
        let mut g = RegularGrid {
            crs,
            crs_epoch: crs_epoch_of(d)?,
            transform,
            shape,
            default_levels: 0,
            fingerprint: d.get("fingerprint").and_then(Value::as_str).map(String::from),
            def: d.clone(),
            masks: Mutex::new(masks),
            mask_src,
        };
        g.default_levels = g.auto_levels();
        Ok(g)
    }

    /// The default overview depth: levels until the largest side is at most 256 cells.
    fn auto_levels(&self) -> usize {
        (0..)
            .find(|&lv| {
                let (h, w) = self.spatial_shape(lv);
                h.max(w) <= 256
            })
            .unwrap_or(0)
    }

    /// Overview levels the grid allows: up to the first of shape 1×1 (SPEC §1.1).
    /// The planar area of a level-0 pixel, `|a·e − b·d|` (SPEC §3), in CRS units squared.
    pub fn pixel_area(&self) -> f64 {
        let t = &self.transform;
        (t[0] * t[4] - t[1] * t[3]).abs()
    }

    pub fn max_levels(&self) -> usize {
        (0..usize::BITS as usize).find(|&lv| self.spatial_shape(lv) == (1, 1)).unwrap_or(0)
    }

    pub fn spatial_shape(&self, level: usize) -> (usize, usize) {
        let k = 1usize.checked_shl(level as u32).filter(|&k| k != 0 && level < usize::BITS as usize).unwrap_or(usize::MAX);
        (self.shape.0.div_ceil(k), self.shape.1.div_ceil(k))
    }

    /// Valid cells at `level`, row-major; `None` when every cell is valid. A cell of level k
    /// is valid when any of its children is.
    pub fn mask(&self, level: usize) -> Result<Option<Arc<Vec<bool>>>> {
        let mut m = self.masks.lock().unwrap();
        if let std::collections::btree_map::Entry::Vacant(e) = m.entry(0) {
            let (src, r) = &**self.mask_src.as_ref().expect("level 0 is missing only while the mask is unread");
            let bits = mask_bits(&read_record(&**src, *r)?)?;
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
        let k = 2f64.powi(level as i32);
        [a * k, b * k, c, d * k, e * k, f]
    }
}

/// The columns of a cells table that the format defines (SPEC §3.2); others are attributes.
pub const CELL_COLUMNS: [&str; 10] = ["id", "faces", "geometry", "area", "x", "y", "xmin", "ymin", "xmax", "ymax"];

/// The geometry of a new irregular grid level's cells.
pub enum NewCells {
    /// Polygons as rings, encoded as an arc-node topology; cells with `present` false have
    /// no geometry.
    Topology { coords: Vec<[f64; 2]>, coord_ring: Vec<usize>, ring_part: Vec<usize>, ring_face: Vec<usize>, present: Vec<bool> },
    /// Little-endian WKB per cell.
    Wkb(Vec<Option<Vec<u8>>>),
}

/// One level of a new irregular grid, in storage order: cell ids, areas, representative
/// points, bounds (xmin, ymin, xmax, ymax; NaN for cells without geometry), the parent of
/// each cell of the level below (overview levels only; -1 for none) and the geometry.
/// `attributes` are further columns of the cells table (SPEC §3.2), one row per cell; they
/// aren't part of the grid's identity.
pub struct NewLevel {
    pub ids: Vec<i64>,
    pub area: Vec<f64>,
    pub x: Vec<f64>,
    pub y: Vec<f64>,
    pub bounds: [Vec<f64>; 4],
    pub parent: Option<Vec<i32>>,
    pub cells: NewCells,
    pub attributes: Vec<Column>,
}

/// A new irregular grid, its cells already ordered and its overview levels built (the
/// geometry work is done by the caller). `topology` is `{"quantum", "origin"}` for the
/// topology encoding, `order` the storage order's description (SPEC §3.3).
pub struct NewIrregular {
    /// `AUTHORITY:CODE`, or a PROJJSON object as JSON text.
    pub crs: String,
    pub crs_epoch: Option<f64>,
    pub topology: Option<Value>,
    pub order: Value,
    pub group_rows: usize,
    pub levels: Vec<NewLevel>,
}

impl NewIrregular {
    fn quantum_origin(&self) -> Result<(f64, [f64; 2])> {
        let t = self.topology.as_ref().unwrap();
        let q =
            t.get("quantum").and_then(Value::as_f64).filter(|q| *q > 0.0).ok_or_else(|| value_err("topology needs a positive quantum"))?;
        let o = t
            .get("origin")
            .and_then(Value::as_array)
            .filter(|o| o.len() == 2)
            .ok_or_else(|| value_err("topology needs an origin [x, y]"))?;
        let f = |v: &Value| v.as_f64().ok_or_else(|| value_err("topology origin must be numbers"));
        Ok((q, [f(&o[0])?, f(&o[1])?]))
    }

    fn check(&self) -> Result<()> {
        if self.levels.is_empty() {
            return Err(value_err("a grid needs level 0"));
        }
        if self.group_rows == 0 {
            return Err(value_err("group_rows must be positive"));
        }
        let bits = self.order.get("bits").and_then(Value::as_u64);
        if self.order.get("curve").and_then(Value::as_str) != Some("hilbert") || !bits.is_some_and(|b| (1..=31).contains(&b)) {
            return Err(value_err("order needs curve \"hilbert\" and bits from 1 to 31"));
        }
        let mut ids = self.levels[0].ids.clone();
        ids.sort_unstable();
        if let Some(w) = ids.windows(2).find(|w| w[0] == w[1]) {
            return Err(value_err(format!("cell id {} occurs more than once", w[0])));
        }
        for (k, lv) in self.levels.iter().enumerate() {
            let n = lv.ids.len();
            if n > i32::MAX as usize {
                return Err(value_err(format!("level {k} has {n} cells; storage indexes are int32, so at most 2^31 - 1")));
            }
            for c in &lv.attributes {
                if CELL_COLUMNS.contains(&c.name.as_str()) || lv.attributes.iter().filter(|o| o.name == c.name).count() > 1 {
                    return Err(value_err(format!("level {k}: attribute column {:?} clashes with another column", c.name)));
                }
                if c.len() != n {
                    return Err(value_err(format!(
                        "level {k}: attribute column {:?} has {} rows, the level has {n} cells",
                        c.name,
                        c.len()
                    )));
                }
            }
            let m = match &lv.cells {
                NewCells::Topology { present, .. } => present.len(),
                NewCells::Wkb(g) => g.len(),
            };
            let [b0, b1, b2, b3] = &lv.bounds;
            if [lv.area.len(), lv.x.len(), lv.y.len(), m, b0.len(), b1.len(), b2.len(), b3.len()].iter().any(|&l| l != n) {
                return Err(value_err(format!("level {k}: columns of different lengths")));
            }
            if matches!(lv.cells, NewCells::Topology { .. }) != self.topology.is_some() {
                return Err(value_err(format!("level {k}: geometry does not match the grid's encoding")));
            }
            match (&lv.parent, k) {
                (None, 0) => {}
                (Some(p), k) if k > 0 => {
                    if p.len() != self.levels[k - 1].ids.len() {
                        return Err(value_err(format!("level {k}: parent needs one value per cell of level {}", k - 1)));
                    }
                    if p.iter().any(|&x| x < -1 || x >= n as i32) {
                        return Err(value_err(format!("level {k}: parent index out of range")));
                    }
                }
                _ => return Err(value_err("only overview levels have a parent")),
            }
        }
        Ok(())
    }

    /// The BLOBs of one level: cells table and arcs (topology).
    fn level_blobs(&self, lv: &NewLevel, w: &Writer) -> Result<Vec<(&'static str, Vec<u8>)>> {
        let f64col = |name: &str, v: &[f64]| Column::new(name, ColType::Prim(DType::Float64), Values::Prim(Data::Float64(v.to_vec())));
        let mut out = Vec::new();
        let geom = match &lv.cells {
            NewCells::Topology { coords, coord_ring, ring_part, ring_face, present } => {
                let (q, o) = self.quantum_origin()?;
                let rings = topology::Rings { coords, coord_ring, ring_part, ring_face };
                let (arcs, faces) = topology::encode(&rings, present, q, o)?;
                out.push(("arcs", topology::arcs_blob(&arcs)?));
                topology::faces_column(&faces)
            }
            NewCells::Wkb(g) => {
                let lens = g.iter().map(|b| b.as_ref().map_or(0, |b| b.len() as i32)).collect();
                let data = g.iter().flatten().flatten().copied().collect();
                let mut c = Column::new("geometry", ColType::Binary, Values::Bytes { lens, data });
                if g.iter().any(Option::is_none) {
                    c.validity = Some(g.iter().map(Option::is_some).collect());
                }
                c
            }
        };
        let mut columns = vec![Column::new("id", ColType::Prim(DType::Int64), Values::Prim(Data::Int64(lv.ids.clone()))), geom];
        columns.push(f64col("area", &lv.area));
        columns.push(f64col("x", &lv.x));
        columns.push(f64col("y", &lv.y));
        for (name, b) in ["xmin", "ymin", "xmax", "ymax"].iter().zip(&lv.bounds) {
            columns.push(f64col(name, b));
        }
        columns.extend(lv.attributes.iter().cloned());
        let t = Table { rows: lv.ids.len(), columns };
        out.insert(0, ("cells", table::encode_for(w, &t, Some(self.group_rows))?));
        Ok(out)
    }

    /// The `id_index` table (SPEC §3.2): every level-0 cell sorted by id, in row groups.
    fn id_index(&self, w: &Writer) -> Result<Vec<u8>> {
        let ids = &self.levels[0].ids;
        let mut order: Vec<usize> = (0..ids.len()).collect();
        order.sort_unstable_by_key(|&i| ids[i]);
        let t = Table {
            rows: ids.len(),
            columns: vec![
                Column::new("id", ColType::Prim(DType::Int64), Values::Prim(Data::Int64(order.iter().map(|&i| ids[i]).collect()))),
                Column::new("cell", ColType::Prim(DType::Int32), Values::Prim(Data::Int32(order.iter().map(|&i| i as i32).collect()))),
            ],
        };
        table::encode_for(w, &t, Some(self.group_rows))
    }

    /// Write the grid's BLOBs into `w`; returns its definition, with its fingerprint.
    pub fn write(&self, w: &Writer) -> Result<Value> {
        self.check()?;
        let mut payloads: HashMap<u64, Vec<u8>> = HashMap::new();
        let mut put = |e: &mut Value, key: &str, b: Vec<u8>| -> Result<()> {
            let r = w.write_record(b"BLOB", &b)?;
            e[key] = r.to_json();
            payloads.insert(r.offset, b);
            Ok(())
        };
        let encoding = if self.topology.is_some() { "topology" } else { "polygons" };
        let mut d = json!({"type": "irregular", "geometry_encoding": encoding,
                           "count": self.levels[0].ids.len(), "order": self.order});
        put_crs(&mut d, &self.crs, self.crs_epoch)?;
        if let Some(t) = &self.topology {
            d["topology"] = t.clone();
        }
        let lv0 = &self.levels[0];
        let [x0, y0, x1, y1] = &lv0.bounds;
        let present: Vec<usize> = (0..lv0.ids.len()).filter(|&i| !x0[i].is_nan()).collect();
        d["bbox"] = if present.is_empty() {
            Value::Null
        } else {
            let lo = |v: &[f64]| present.iter().map(|&i| v[i]).fold(f64::INFINITY, f64::min) + 0.0;
            let hi = |v: &[f64]| present.iter().map(|&i| v[i]).fold(f64::NEG_INFINITY, f64::max) + 0.0;
            json!([lo(x0), lo(y0), hi(x1), hi(y1)])
        };
        for (k, b) in self.level_blobs(lv0, w)? {
            put(&mut d, k, b)?;
        }
        if lv0.ids.len() > self.group_rows {
            put(&mut d, "id_index", self.id_index(w)?)?;
        }
        let mut levels = Vec::new();
        for lv in &self.levels[1..] {
            let mut e = json!({"count": lv.ids.len()});
            put(&mut e, "parent", table::encode_for(w, &table::single("parent", Data::Int32(lv.parent.clone().unwrap())), None)?)?;
            for (k, b) in self.level_blobs(lv, w)? {
                put(&mut e, k, b)?;
            }
            levels.push(e);
        }
        d["levels"] = Value::Array(levels);
        let fp = compute_fingerprint(&d, &|r| payloads.get(&r.offset).cloned().ok_or_else(|| format_err("unknown BLOB")))?;
        d["fingerprint"] = Value::String(fp);
        Ok(d)
    }
}

/// An irregular grid: cells with polygon geometry, stored in a cells table per level.
pub struct IrregularGrid {
    /// `AUTHORITY:CODE`, or a PROJJSON object as canonical JSON text.
    pub crs: String,
    pub crs_epoch: Option<f64>,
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
        if let Some(n) = counts.iter().find(|&&n| n > i32::MAX as usize) {
            bail!("grid level of {n} cells; storage indexes are int32 (SPEC §3.3)");
        }
        Ok(IrregularGrid {
            crs: crs_of(d)?,
            crs_epoch: crs_epoch_of(d)?,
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
        self.decode_cells(level, &read_record(&*self.src, ref_of(self.entry(level)?, "cells")?)?, names)
    }

    fn decode_cells(&self, level: usize, payload: &[u8], names: Option<&[&str]>) -> Result<Table> {
        let t = table::decode_columns(payload, names)?;
        if t.rows != self.counts[level] {
            bail!("level {level} cells table has {} rows, count is {}", t.rows, self.counts[level]);
        }
        Ok(t)
    }

    /// The level's columns of attributes: those the format doesn't define.
    pub fn attributes(&self, level: usize) -> Result<Table> {
        let payload = read_record(&*self.src, ref_of(self.entry(level)?, "cells")?)?;
        let h = table::read_header(&payload)?;
        let names: Vec<&str> = h.columns.iter().map(|c| c.name.as_str()).filter(|n| !CELL_COLUMNS.contains(n)).collect();
        table::decode_columns(&payload, Some(&names))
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
        let p = i32_blob(&*self.src, ref_of(self.entry(level)?, "parent")?, "parent")?;
        if p.len() != self.counts[level - 1] {
            bail!("level {level} parent has {} values, level {} has {} cells", p.len(), level - 1, self.counts[level - 1]);
        }
        // -1: no parent (level-0 cells without geometry; SPEC §3.2)
        if p.iter().any(|&x| x < -1 || (level > 1 && x < 0) || (x >= 0 && x as usize >= self.counts[level])) {
            bail!("level {level} parent refers to a cell outside the level");
        }
        Ok(p)
    }

    /// `[xmin, ymin, xmax, ymax]` over the level-0 cells (SPEC §3.2); None when no cell has
    /// geometry.
    pub fn bbox(&self) -> Result<Option<[f64; 4]>> {
        match self.def.get("bbox") {
            Some(Value::Null) => Ok(None),
            Some(Value::Array(a)) if a.len() == 4 && a.iter().all(Value::is_number) => {
                Ok(Some(std::array::from_fn(|i| a[i].as_f64().unwrap())))
            }
            _ => bail!("irregular grid definition needs a bbox [xmin, ymin, xmax, ymax]"),
        }
    }

    /// Bounding box (xmin, ymin, xmax, ymax; NaN for no geometry) of each row group of the
    /// level's cells table, from its column statistics (SPEC §3.2); None for a table without
    /// row groups.
    pub fn group_bounds(&self, level: usize) -> Result<Option<Vec<[f64; 4]>>> {
        let h = table::read_header(&read_record(&*self.src, ref_of(self.entry(level)?, "cells")?)?)?;
        if h.groups.len() < 2 {
            return Ok(None);
        }
        let mut out = vec![[f64::NAN; 4]; h.groups.len()];
        for (k, name) in ["xmin", "ymin", "xmax", "ymax"].iter().enumerate() {
            let st = h
                .column(name)
                .and_then(|c| c.stats.as_ref())
                .ok_or_else(|| format_err(format!("grouped cells table has no statistics for {name}")))?;
            for (g, (lo, hi)) in st.iter().enumerate() {
                let v = if k < 2 { lo } else { hi };
                out[g][k] = match v {
                    Value::Null => f64::NAN,
                    v => crate::data::Scalar::from_json(v)?.as_f64(),
                };
            }
        }
        Ok(Some(out))
    }

    /// Storage indexes of the level's cells whose bounding boxes meet `[xmin, ymin, xmax,
    /// ymax]`, decoding only the row groups whose boxes meet it.
    pub fn cells_in_bbox(&self, level: usize, bbox: [f64; 4]) -> Result<Vec<usize>> {
        let payload = read_record(&*self.src, ref_of(self.entry(level)?, "cells")?)?;
        let h = table::read_header(&payload)?;
        let mut groups: Vec<usize> = (0..h.groups.len()).collect();
        for (name, lo, hi) in [
            ("xmax", bbox[0], f64::INFINITY),
            ("ymax", bbox[1], f64::INFINITY),
            ("xmin", f64::NEG_INFINITY, bbox[2]),
            ("ymin", f64::NEG_INFINITY, bbox[3]),
        ] {
            let hit = h.groups_meeting(name, lo, hi);
            groups.retain(|g| hit.contains(g));
        }
        let t = table::decode_groups(&payload, &h, Some(&["xmin", "ymin", "xmax", "ymax"]), &groups)?;
        let col = |n: &str| {
            t.column(n).and_then(|c| c.values.as_f64()).ok_or_else(|| format_err(format!("cells table has no numeric {n} column")))
        };
        let (x0, y0, x1, y1) = (col("xmin")?, col("ymin")?, col("xmax")?, col("ymax")?);
        let mut out = Vec::new();
        let mut i = 0;
        for &g in &groups {
            let start: usize = h.groups[..g].iter().sum();
            for r in 0..h.groups[g] {
                if x1[i] >= bbox[0] && y1[i] >= bbox[1] && x0[i] <= bbox[2] && y0[i] <= bbox[3] {
                    out.push(start + r);
                }
                i += 1;
            }
        }
        Ok(out)
    }

    /// The level-0 storage index of each id (None for ids not in the grid), through the
    /// `id_index` when the grid has one, else from the whole `id` column.
    pub fn find_ids(&self, ids: &[i64]) -> Result<Vec<Option<usize>>> {
        let Some(r) = Ref::opt(&self.def, "id_index")? else {
            let all = self.ids(0)?;
            let map: HashMap<i64, usize> = all.iter().enumerate().map(|(i, &id)| (id, i)).collect();
            return Ok(ids.iter().map(|id| map.get(id).copied()).collect());
        };
        let payload = read_record(&*self.src, r)?;
        let h = table::read_header(&payload)?;
        let mut groups: Vec<usize> = Vec::new();
        for &id in ids {
            for g in h.groups_meeting("id", id as f64, id as f64) {
                if !groups.contains(&g) {
                    groups.push(g);
                }
            }
        }
        groups.sort_unstable();
        let t = table::decode_groups(&payload, &h, Some(&["id", "cell"]), &groups)?;
        let (Some(id), Some(cell)) = (t.column("id").and_then(|c| c.values.as_i64()), t.column("cell").and_then(|c| c.values.as_i64()))
        else {
            bail!("id_index needs columns id and cell");
        };
        let n = self.counts[0];
        ids.iter()
            .map(|x| match id.binary_search(x) {
                Ok(i) if (0..n as i64).contains(&cell[i]) => Ok(Some(cell[i] as usize)),
                Ok(i) => bail!("id_index refers to cell {} outside the grid", cell[i]),
                Err(_) => Ok(None),
            })
            .collect()
    }

    /// Geometry of every cell of a topology grid (`None` for cells without geometry).
    pub fn topology_geometries(&self, level: usize) -> Result<Vec<Option<MultiPolygon>>> {
        let Some(t) = &self.topology else { bail!("grid has no topology") };
        let quantum = t.get("quantum").and_then(Value::as_f64).ok_or_else(|| format_err("topology has no quantum"))?;
        let o = t.get("origin").and_then(Value::as_array).ok_or_else(|| format_err("topology has no origin"))?;
        let origin = [o.first().and_then(Value::as_f64).unwrap_or(f64::NAN), o.get(1).and_then(Value::as_f64).unwrap_or(f64::NAN)];
        let entry = self.entry(level)?;
        let [cells, arcs] = read_records(&*self.src, [ref_of(entry, "cells")?, ref_of(entry, "arcs")?])?;
        let cells = self.decode_cells(level, &cells, Some(&["faces"]))?;
        let faces = cells.column("faces").ok_or_else(|| format_err("cells table has no faces column"))?;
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

    /// Whether the grid's CRS is geographic (see `is_geographic_crs`): its areas, and so
    /// area-weighted overviews and projections, are in square degrees.
    pub fn is_geographic(&self) -> bool {
        is_geographic_crs(self.crs())
    }

    pub fn crs_epoch(&self) -> Option<f64> {
        match self {
            Grid::Regular(g) => g.crs_epoch,
            Grid::Irregular(g) => g.crs_epoch,
            Grid::Subset(s) => s.grid.crs_epoch(),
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
            Grid::Regular(g) => g.max_levels(),
            Grid::Irregular(g) => g.levels(),
            Grid::Subset(_) => 0,
        }
    }

    /// The overview depth new arrays get by default.
    pub fn default_levels(&self) -> usize {
        match self {
            Grid::Regular(g) => g.default_levels,
            g => g.levels(),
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

#[cfg(test)]
mod area_tests {
    use super::*;

    #[test]
    fn spec_example_fingerprint() {
        let d = serde_json::json!({"type": "regular", "crs": "EPSG:32615",
            "transform": [100.0, 0.0, 500000.0, 0.0, -100.0, 3260000.0], "shape": [600, 1000], "mask": null});
        let fp = compute_fingerprint(&d, &|_| unreachable!()).unwrap();
        assert_eq!(fp, "gulfo1-sha256:d03b987efa4021befd6fffc6214a414ad08e57c59f87a935d454c1805e76ce22");
    }

    #[test]
    fn pixel_area_and_geographic() {
        let g = RegularGrid::new("EPSG:32615", [100.0, 0.0, 0.0, 0.0, -100.0, 0.0], (2, 2), None, None).unwrap();
        assert_eq!(g.pixel_area(), 10_000.0);
        // rotated by 30°: still 100 m pixels
        let (s, c) = 30f64.to_radians().sin_cos();
        let g = RegularGrid::new("EPSG:32615", [100.0 * c, 100.0 * s, 0.0, 100.0 * s, -100.0 * c, 0.0], (2, 2), None, None).unwrap();
        assert!((g.pixel_area() - 10_000.0).abs() < 1e-9);
        // sheared: |a·e − b·d|
        let g = RegularGrid::new("EPSG:32615", [2.0, 1.0, 0.0, 0.0, -3.0, 0.0], (2, 2), None, None).unwrap();
        assert_eq!(g.pixel_area(), 6.0);
        assert!(is_geographic_crs("EPSG:4326") && is_geographic_crs("OGC:CRS84"));
        assert!(!is_geographic_crs("EPSG:32615"));
        assert!(is_geographic_crs(r#"{"type": "GeographicCRS", "name": "x"}"#));
        assert!(is_geographic_crs(r#"{"type": "BoundCRS", "source_crs": {"type": "GeographicCRS"}}"#));
        assert!(!is_geographic_crs(r#"{"type": "ProjectedCRS", "name": "x"}"#));
    }
}
