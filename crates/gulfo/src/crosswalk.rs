//! Crosswalks between grids (SPEC §1.7, §3.8, §3.9): which cells of one grid overlap which
//! cells of another, and by how much, so values can be projected from one grid onto the other.
//!
//! - `overlay` (irregular → irregular): overlapping cell pairs and their intersection areas,
//!   stored in a crosswalk file;
//! - `zones` (regular → irregular): the target cell of each source pixel, stored in a
//!   crosswalk file as an int32 array on the source grid;
//! - `resample` (regular → regular, same CRS): not stored; derived from the grid definitions.
//!
//! Each serves both directions. Writing crosswalk files needs polygon intersection and is
//! done in the Python bindings (`gulfo.write_crosswalk`).

use std::path::Path;
use std::sync::Arc;

use crate::container::{Ref, read_record};
use crate::data::{DType, Data, NdArray, Scalar};
use crate::error::{Result, bail, format_err, value_err};
use crate::file::{File, Grids};
use crate::grid::{Grid, RegularGrid};
use crate::table;

/// Pairs gathered at once while projecting (the block boundaries fix the summation order).
pub const PAIR_BLOCK: usize = 1 << 22;
/// The most distinct values `mode` projects.
pub const MAX_MODE_VALUES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Overlay,
    Zones,
    Resample,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Overlay => "overlay",
            Kind::Zones => "zones",
            Kind::Resample => "resample",
        }
    }
}

/// How values of overlapping cells combine (SPEC §3.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// Weighted by overlap area.
    Mean,
    /// Each value allocated by the fraction of its cell that overlaps the target.
    Sum,
    Min,
    Max,
    /// Valid values that overlap.
    Count,
    /// The value with the largest overlap area (the smallest such value on ties).
    Mode,
}

impl Method {
    pub fn parse(s: &str) -> Result<Method> {
        Ok(match s {
            "mean" => Method::Mean,
            "sum" => Method::Sum,
            "min" => Method::Min,
            "max" => Method::Max,
            "count" => Method::Count,
            "mode" => Method::Mode,
            _ => return Err(value_err(format!("unknown method {s:?}; use one of mean, sum, min, max, count, mode"))),
        })
    }
}

/// Overlapping intervals of two 1-D pixel edges: (source index, target index, length).
#[derive(Default)]
struct Overlaps {
    s: Vec<usize>,
    t: Vec<usize>,
    len: Vec<f64>,
}

/// One block of pairs: source and target cell indexes, overlap area, and overlap / source
/// cell area.
#[derive(Default)]
struct Block {
    s: Vec<usize>,
    t: Vec<usize>,
    area: Vec<f64>,
    frac: Vec<f64>,
}

/// An overlay crosswalk's pairs with cell ids and the fraction of each cell they cover.
pub struct OverlayTable {
    pub source_id: Vec<i64>,
    pub target_id: Vec<i64>,
    pub area: Vec<f64>,
    pub source_fraction: Vec<f64>,
    pub target_fraction: Vec<f64>,
}

/// Pairs of overlapping cells of a `source` and a `target` grid.
pub struct Crosswalk {
    pub kind: Kind,
    pub source: Arc<Grid>,
    pub target: Arc<Grid>,
    /// Pairs projected at once (default `PAIR_BLOCK`); it fixes the summation order.
    pub pair_block: usize,
    /// overlay: (source, target, area), sorted by (source, target).
    pairs: Option<(Vec<i32>, Vec<i32>, Vec<f64>)>,
    /// zones: the crosswalk file and the name of its zone array.
    zone: Option<(File, String)>,
    /// zones: source pixels per target cell.
    pixels: Option<Vec<i64>>,
    x: Overlaps,
    y: Overlaps,
}

fn regular(g: &Grid) -> Option<&RegularGrid> {
    match g {
        Grid::Regular(r) => Some(r),
        _ => None,
    }
}

fn check_unrotated(g: &RegularGrid) -> Result<()> {
    if g.transform[1] != 0.0 || g.transform[3] != 0.0 {
        return Err(value_err("crosswalks need north-up (unrotated) regular grids"));
    }
    Ok(())
}

fn pixel_area(g: &RegularGrid) -> f64 {
    g.pixel_area()
}

fn n_cells(g: &Grid) -> usize {
    g.spatial_shape(0).iter().product()
}

/// The (lo, hi) of `n` pixels starting at `origin`, `step` wide.
fn intervals(origin: f64, step: f64, n: usize) -> (Vec<f64>, Vec<f64>) {
    let edges: Vec<f64> = (0..=n).map(|i| origin + step * i as f64).collect();
    edges.windows(2).map(|w| (w[0].min(w[1]), w[0].max(w[1]))).unzip()
}

/// Every pair of intervals that overlap with positive length, by target and then by source
/// start. The sources are of equal width.
fn overlaps_1d(src: (Vec<f64>, Vec<f64>), dst: (Vec<f64>, Vec<f64>)) -> Overlaps {
    let (s_lo, s_hi) = src;
    let (d_lo, d_hi) = dst;
    let mut order: Vec<usize> = (0..s_lo.len()).collect();
    order.sort_by(|&a, &b| s_lo[a].total_cmp(&s_lo[b]));
    let lo_sorted: Vec<f64> = order.iter().map(|&i| s_lo[i]).collect();
    let hi_sorted: Vec<f64> = order.iter().map(|&i| s_hi[i]).collect();
    let mut o = Overlaps::default();
    for t in 0..d_lo.len() {
        let i0 = hi_sorted.partition_point(|&h| h <= d_lo[t]);
        let i1 = lo_sorted.partition_point(|&l| l < d_hi[t]);
        for &s in order.get(i0..i1.max(i0)).unwrap_or_default() {
            let len = s_hi[s].min(d_hi[t]) - s_lo[s].max(d_lo[t]);
            if len > 0.0 {
                o.s.push(s);
                o.t.push(t);
                o.len.push(len);
            }
        }
    }
    o
}

/// Sums accumulated block by block: each block's sums start from zero and are then added to
/// the totals, so results don't depend on how pairs are split among threads.
struct Acc {
    total: Vec<f64>,
    block: Vec<f64>,
    stamp: Vec<u32>,
    touched: Vec<usize>,
    id: u32,
}

impl Acc {
    fn new(n: usize) -> Acc {
        Acc { total: vec![0.0; n], block: Vec::new(), stamp: Vec::new(), touched: Vec::new(), id: 0 }
    }

    /// Start a block. The first accumulates straight into the totals (all zero).
    fn start(&mut self) {
        self.id += 1;
        if self.id == 2 {
            self.block = vec![0.0; self.total.len()];
            self.stamp = vec![0; self.total.len()];
        }
    }

    #[inline]
    fn add(&mut self, k: usize, x: f64) {
        if self.id <= 1 {
            self.total[k] += x;
        } else {
            if self.stamp[k] != self.id {
                self.stamp[k] = self.id;
                self.block[k] = 0.0;
                self.touched.push(k);
            }
            self.block[k] += x;
        }
    }

    fn finish(&mut self) {
        for &k in &self.touched {
            self.total[k] += self.block[k];
        }
        self.touched.clear();
    }
}

impl Crosswalk {
    /// The crosswalk between two regular grids in the same CRS (SPEC §3.8): pixel pairs
    /// whose rectangles overlap, computed from the grid definitions. With `check_crs`, the
    /// CRS strings must be equal (callers that can compare CRSs semantically pass false).
    pub fn resample(source: Arc<Grid>, target: Arc<Grid>, check_crs: bool) -> Result<Crosswalk> {
        let (Some(s), Some(t)) = (regular(&source), regular(&target)) else {
            return Err(value_err("resample needs two regular grids"));
        };
        check_unrotated(s)?;
        check_unrotated(t)?;
        if check_crs && s.crs != t.crs {
            return Err(value_err(format!("grids are in different CRSs ({}, {})", s.crs, t.crs)));
        }
        let x = overlaps_1d(intervals(s.transform[2], s.transform[0], s.shape.1), intervals(t.transform[2], t.transform[0], t.shape.1));
        let y = overlaps_1d(intervals(s.transform[5], s.transform[4], s.shape.0), intervals(t.transform[5], t.transform[4], t.shape.0));
        Ok(Crosswalk { kind: Kind::Resample, source, target, pair_block: PAIR_BLOCK, pairs: None, zone: None, pixels: None, x, y })
    }

    /// Open a crosswalk file (a path or URL). `grids` finds the target grid, and the source
    /// grid when the file references it.
    pub fn open(path: impl AsRef<Path>, grids: &Grids) -> Result<Crosswalk> {
        Crosswalk::from_file(File::open(path, grids)?, grids)
    }

    /// A crosswalk from an open crosswalk file, checked as SPEC §3.8 says.
    pub fn from_file(f: File, grids: &Grids) -> Result<Crosswalk> {
        let d = f.crosswalk().cloned().ok_or_else(|| format_err(format!("{} is not a crosswalk file", f.path.display())))?;
        if matches!(*f.grid, Grid::Subset(_)) {
            bail!("a crosswalk's source can't be a cell subset");
        }
        let fp = d.get("target").and_then(|v| v.as_str()).ok_or_else(|| format_err("crosswalk has no target fingerprint"))?;
        let target = grids.resolve(fp)?;
        let source = f.grid.clone();
        let cells = |g: &Grid| match g {
            Grid::Irregular(ig) => Some(ig.counts[0]),
            _ => None,
        };
        let empty = Overlaps::default;
        match d.get("kind").and_then(|v| v.as_str()) {
            Some("overlay") => {
                let (Some(ns), Some(nt)) = (cells(&source), cells(&target)) else {
                    bail!("an overlay crosswalk is between irregular grids and has no arrays")
                };
                if !f.arrays.is_empty() {
                    bail!("an overlay crosswalk is between irregular grids and has no arrays");
                }
                let r = Ref::opt(&d, "pairs")?.ok_or_else(|| format_err("overlay crosswalk has no pairs"))?;
                let t = table::decode(&read_record(&**f.source(), r)?)?;
                let col = |k: &str| t.column(k).ok_or_else(|| format_err(format!("overlay pairs have no {k:?} column")));
                let int = |k: &str| col(k)?.values.as_i64().ok_or_else(|| format_err(format!("overlay {k:?} must be integers")));
                let (s, tt) = (int("source")?, int("target")?);
                let area = col("area")?.values.as_f64().ok_or_else(|| format_err("overlay \"area\" must be numeric"))?;
                let count = d.get("count").and_then(|v| v.as_u64());
                if count != Some(s.len() as u64) {
                    bail!("{} pairs, count says {}", s.len(), d.get("count").unwrap_or(&serde_json::Value::Null));
                }
                let in_range = |v: &[i64], n: usize| v.iter().all(|&x| x >= 0 && (x as usize) < n);
                if !in_range(&s, ns) || !in_range(&tt, nt) || !area.iter().all(|&a| a > 0.0) {
                    bail!("overlay pairs out of range");
                }
                let key = |i: usize| s[i] as i128 * nt as i128 + tt[i] as i128;
                if (1..s.len()).any(|i| key(i) <= key(i - 1)) {
                    bail!("overlay pairs must be sorted by (source, target) without duplicates");
                }
                let pairs = (s.iter().map(|&x| x as i32).collect(), tt.iter().map(|&x| x as i32).collect(), area);
                Ok(Crosswalk {
                    kind: Kind::Overlay,
                    source,
                    target,
                    pair_block: PAIR_BLOCK,
                    pairs: Some(pairs),
                    zone: None,
                    pixels: None,
                    x: empty(),
                    y: empty(),
                })
            }
            Some("zones") => {
                let (Some(_), Some(nt)) = (regular(&source), cells(&target)) else {
                    bail!("a zones crosswalk is from a regular to an irregular grid")
                };
                let name = d.get("array").and_then(|v| v.as_str()).unwrap_or_default().to_string();
                let ok = f.arrays.len() == 1
                    && f.array(&name).is_some_and(|z| {
                        z.dtype == DType::Int32
                            && z.axes.is_empty()
                            && z.n_entries == 1
                            && (z.levels == 0 || z.overview_method.as_deref() == Some("nearest"))
                    });
                if !ok {
                    bail!("a zones crosswalk has one int32 array with one entry, no axes, and no overviews or nearest ones");
                }
                let r = Ref::opt(&d, "pixels")?.ok_or_else(|| format_err("zones crosswalk has no pixels"))?;
                let crate::data::Data::Int64(pixels) =
                    crate::table::decode_single(&read_record(&**f.source(), r)?, "pixels", crate::data::DType::Int64)?
                else {
                    unreachable!()
                };
                if pixels.len() != nt {
                    bail!("{} pixel counts for {nt} target cells", pixels.len());
                }
                Ok(Crosswalk {
                    kind: Kind::Zones,
                    source,
                    target,
                    pair_block: PAIR_BLOCK,
                    pairs: None,
                    zone: Some((f, name)),
                    pixels: Some(pixels),
                    x: empty(),
                    y: empty(),
                })
            }
            k => bail!("unknown crosswalk kind {}", k.map_or("(none)".into(), |k| format!("{k:?}"))),
        }
    }

    /// zones: the number of source pixels in each target cell.
    pub fn pixels(&self) -> Option<&[i64]> {
        self.pixels.as_deref()
    }

    /// overlay: the pairs as (source index, target index, area).
    pub fn pairs(&self) -> Option<(&[i32], &[i32], &[f64])> {
        self.pairs.as_ref().map(|(s, t, a)| (s.as_slice(), t.as_slice(), a.as_slice()))
    }

    /// overlay: the pairs as cell ids, with the fraction of the source and of the target
    /// cell each overlap is.
    pub fn table(&self) -> Result<OverlayTable> {
        let (Some((s, t, area)), Grid::Irregular(sg), Grid::Irregular(tg)) = (&self.pairs, &*self.source, &*self.target) else {
            return Err(value_err("table() is for overlay crosswalks"));
        };
        let (sid, tid, sa, ta) = (sg.ids(0)?, tg.ids(0)?, sg.area(0)?, tg.area(0)?);
        Ok(OverlayTable {
            source_id: s.iter().map(|&i| sid[i as usize]).collect(),
            target_id: t.iter().map(|&i| tid[i as usize]).collect(),
            area: area.clone(),
            source_fraction: s.iter().zip(area).map(|(&i, a)| a / sa[i as usize]).collect(),
            target_fraction: t.iter().zip(area).map(|(&i, a)| a / ta[i as usize]).collect(),
        })
    }

    /// Call `f` with the pairs, block by block, with source and target swapped when `reverse`.
    fn blocks(&self, reverse: bool, f: &mut dyn FnMut(&Block) -> Result<()>) -> Result<()> {
        match self.kind {
            Kind::Overlay => {
                let (s, t, area) = self.pairs.as_ref().expect("overlay pairs");
                let (s, t) = if reverse { (t, s) } else { (s, t) };
                let src = if reverse { &self.target } else { &self.source };
                let Grid::Irregular(g) = &**src else { unreachable!() };
                let src_area = g.area(0)?;
                let pb = self.pair_block.max(1);
                for i in (0..s.len()).step_by(pb) {
                    let j = (i + pb).min(s.len());
                    let ss: Vec<usize> = s[i..j].iter().map(|&x| x as usize).collect();
                    let frac = ss.iter().zip(&area[i..j]).map(|(&k, a)| a / src_area[k]).collect();
                    let tt = t[i..j].iter().map(|&x| x as usize).collect();
                    f(&Block { s: ss, t: tt, area: area[i..j].to_vec(), frac })?;
                }
            }
            Kind::Zones => {
                let (file, name) = self.zone.as_ref().expect("zones array");
                let z = file.array(name).expect("zones array");
                let g = regular(&self.source).expect("regular source");
                let pa = pixel_area(g);
                let pixels = self.pixels.as_ref().expect("zones pixels");
                let (h, w) = g.shape;
                let ch = z.chunks[1].max(1);
                for r0 in (0..h).step_by(ch) {
                    let r1 = (r0 + ch).min(h);
                    let band = z.read_positions(&[vec![0], (r0..r1).collect(), (0..w).collect()], 0)?;
                    let Data::Int32(band) = band.data else { bail!("zones array must be int32") };
                    let mut b = Block::default();
                    for (i, &zz) in band.iter().enumerate() {
                        if zz < 0 {
                            continue;
                        }
                        if zz as usize >= pixels.len() {
                            bail!("zone {zz} out of range");
                        }
                        let px = r0 * w + i;
                        b.area.push(pa);
                        if reverse {
                            b.s.push(zz as usize);
                            b.t.push(px);
                            b.frac.push(1.0 / pixels[zz as usize] as f64);
                        } else {
                            b.s.push(px);
                            b.t.push(zz as usize);
                            b.frac.push(1.0);
                        }
                    }
                    f(&b)?;
                }
            }
            Kind::Resample => {
                let (src, dst) = if reverse { (&self.target, &self.source) } else { (&self.source, &self.target) };
                let (src, dst) = (regular(src).unwrap(), regular(dst).unwrap());
                let (mut xs, mut xt, xl) = (&self.x.s, &self.x.t, &self.x.len);
                let (mut ys, mut yt, yl) = (&self.y.s, &self.y.t, &self.y.len);
                if reverse {
                    (xs, xt, ys, yt) = (xt, xs, yt, ys);
                }
                let (sw, tw) = (src.shape.1, dst.shape.1);
                let per = (self.pair_block / xs.len().max(1)).max(1);
                let src_cell = pixel_area(src);
                for i in (0..ys.len()).step_by(per) {
                    let j = (i + per).min(ys.len());
                    let n = (j - i) * xs.len();
                    let mut b = Block {
                        s: Vec::with_capacity(n),
                        t: Vec::with_capacity(n),
                        area: Vec::with_capacity(n),
                        frac: Vec::with_capacity(n),
                    };
                    for k in i..j {
                        for m in 0..xs.len() {
                            let a = yl[k] * xl[m];
                            b.s.push(ys[k] * sw + xs[m]);
                            b.t.push(yt[k] * tw + xt[m]);
                            b.area.push(a);
                            b.frac.push(a / src_cell);
                        }
                    }
                    f(&b)?;
                }
            }
        }
        Ok(())
    }

    /// Project `values` from the source grid to the target grid (SPEC §3.9), or from the
    /// target to the source with `reverse`. `values` has the source's level-0 spatial dims
    /// last, after any leading dims. `fill` marks missing data (NaN always does).
    ///
    /// `mean` and `sum` return float64 with NaN where nothing valid overlaps; `count`
    /// returns int64; `min`, `max` and `mode` keep the dtype of float values, or of any
    /// values with a `fill` (which marks cells without data), and return float64 with NaN
    /// otherwise. Cells outside the destination grid's mask get that fill value.
    pub fn project(&self, values: &NdArray, method: Method, fill: Option<Scalar>, reverse: bool) -> Result<NdArray> {
        let (src, dst) = if reverse { (&self.target, &self.source) } else { (&self.source, &self.target) };
        let sshape = src.spatial_shape(0);
        let nd = values.shape.len();
        if nd < sshape.len() || values.shape[nd - sshape.len()..] != sshape[..] {
            let which = if reverse { "target" } else { "source" };
            return Err(value_err(format!("values must end with the {which} grid's shape {sshape:?}")));
        }
        let lead = &values.shape[..nd - sshape.len()];
        let n_lead: usize = lead.iter().product();
        let (n_src, n_out) = (n_cells(src), n_cells(dst));
        let size = n_lead * n_out;
        let v = values.data.to_f64();
        let mut ok = values.data.valid(fill);
        if let Some(m) = regular(src).map(|g| g.mask(0)).transpose()?.flatten() {
            for (i, o) in ok.iter_mut().enumerate() {
                *o &= m[i % n_src];
            }
        }
        let cats: Vec<f64> = if method == Method::Mode {
            let mut c: Vec<f64> = v.iter().zip(&ok).filter(|(_, o)| **o).map(|(x, _)| *x).collect();
            c.sort_by(f64::total_cmp);
            c.dedup_by(|a, b| a == b);
            if c.len() > MAX_MODE_VALUES {
                return Err(value_err(format!("mode supports at most {MAX_MODE_VALUES} distinct values")));
            }
            c
        } else {
            Vec::new()
        };
        let nc = cats.len().max(1);
        let mut n = vec![0i64; size];
        let mut a0 = Acc::new(match method {
            Method::Mean | Method::Sum => size,
            Method::Mode => size * nc,
            _ => 0,
        });
        let mut a1 = Acc::new(if method == Method::Mean { size } else { 0 });
        let mut ext = match method {
            Method::Min => vec![f64::INFINITY; size],
            Method::Max => vec![f64::NEG_INFINITY; size],
            _ => Vec::new(),
        };
        self.blocks(reverse, &mut |b| {
            if b.s.is_empty() {
                return Ok(());
            }
            a0.start();
            a1.start();
            for r in 0..n_lead {
                let (vr, okr) = (&v[r * n_src..(r + 1) * n_src], &ok[r * n_src..(r + 1) * n_src]);
                let base = r * n_out;
                for (p, &s) in b.s.iter().enumerate() {
                    if !okr[s] {
                        continue;
                    }
                    let (x, k) = (vr[s], base + b.t[p]);
                    n[k] += 1;
                    match method {
                        Method::Mean => {
                            a0.add(k, x * b.area[p]);
                            a1.add(k, b.area[p]);
                        }
                        Method::Sum => a0.add(k, x * b.frac[p]),
                        Method::Min => ext[k] = ext[k].min(x),
                        Method::Max => ext[k] = ext[k].max(x),
                        Method::Mode => a0.add(k * nc + cats.partition_point(|&c| c < x), b.area[p]),
                        Method::Count => {}
                    }
                }
            }
            a0.finish();
            a1.finish();
            Ok(())
        })?;
        let mut shape = lead.to_vec();
        shape.extend(dst.spatial_shape(0));
        let (mut data, out_fill) = if method == Method::Count {
            (Data::Int64(n), Scalar::Int(0))
        } else {
            let res: Vec<f64> = match method {
                Method::Mean => (0..size).map(|k| a0.total[k] / if n[k] > 0 { a1.total[k] } else { 1.0 }).collect(),
                Method::Sum => a0.total,
                Method::Min | Method::Max => ext,
                _ if cats.is_empty() => vec![0.0; size],
                _ => a0
                    .total
                    .chunks_exact(nc)
                    .map(|c| {
                        let best = c.iter().enumerate().fold(0, |b, (i, &x)| if x > c[b] { i } else { b });
                        cats[best]
                    })
                    .collect(),
            };
            let dtype = values.dtype();
            let keep = matches!(method, Method::Min | Method::Max | Method::Mode) && (dtype.is_float() || fill.is_some());
            if keep {
                let f = fill.unwrap_or(Scalar::Float(f64::NAN));
                let fv = f.as_f64();
                let out: Vec<f64> = res.iter().zip(&n).map(|(&x, &c)| if c > 0 { x } else { fv }).collect();
                (Data::from_f64(dtype, &out), f)
            } else {
                (Data::Float64(res.iter().zip(&n).map(|(&x, &c)| if c > 0 { x } else { f64::NAN }).collect()), Scalar::Float(f64::NAN))
            }
        };
        if let Some(m) = regular(dst).map(|g| g.mask(0)).transpose()?.flatten() {
            let keep: Vec<bool> = (0..size).map(|k| m[k % n_out]).collect();
            data.mask_with(&keep, out_fill);
        }
        NdArray::new(shape, data)
    }
}

#[cfg(feature = "analysis")]
/// A weight per pair, or one for all.
pub(crate) enum PairWeights {
    Const(f64),
    Each(Vec<f64>),
}

#[cfg(feature = "analysis")]
impl PairWeights {
    #[inline]
    pub(crate) fn at(&self, p: usize) -> f64 {
        match self {
            PairWeights::Const(w) => *w,
            PairWeights::Each(v) => v[p],
        }
    }

    fn compact(v: Vec<f64>) -> PairWeights {
        match v.first() {
            Some(&w) if v.iter().all(|&x| x == w) => PairWeights::Const(w),
            _ => PairWeights::Each(v),
        }
    }
}

#[cfg(feature = "analysis")]
/// Pairs grouped by destination cell: those of cell `t` are `start[t]..start[t + 1]`, in the
/// crosswalk's order, with their source cell, overlap area and overlap / source cell area.
pub(crate) struct ByTarget {
    pub start: Vec<usize>,
    pub src: Vec<u32>,
    pub area: PairWeights,
    pub frac: PairWeights,
}

#[cfg(feature = "analysis")]
impl ByTarget {
    /// Group `(target, source, area, frac)` pairs by target, keeping their order.
    pub(crate) fn new(n_dst: usize, t: &[u32], s: &[u32], area: &[f64], frac: &[f64]) -> ByTarget {
        let mut start = vec![0usize; n_dst + 1];
        for &x in t {
            start[x as usize + 1] += 1;
        }
        for i in 0..n_dst {
            start[i + 1] += start[i];
        }
        let mut at = start.clone();
        let n = t.len();
        let (mut src, mut ar, mut fr) = (vec![0u32; n], vec![0.0; n], vec![0.0; n]);
        for p in 0..n {
            let k = &mut at[t[p] as usize];
            (src[*k], ar[*k], fr[*k]) = (s[p], area[p], frac[p]);
            *k += 1;
        }
        ByTarget { start, src, area: PairWeights::compact(ar), frac: PairWeights::compact(fr) }
    }
}

#[cfg(feature = "analysis")]
impl Crosswalk {
    /// The pairs grouped by destination cell (the source cell with `reverse`).
    pub(crate) fn by_target(&self, reverse: bool) -> Result<ByTarget> {
        let dst = if reverse { &self.source } else { &self.target };
        let (mut t, mut s, mut a, mut f) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let id = |x: usize| u32::try_from(x).map_err(|_| value_err("grids of more than 2^32 cells can't be projected here"));
        self.blocks(reverse, &mut |b| {
            for p in 0..b.s.len() {
                t.push(id(b.t[p])?);
                s.push(id(b.s[p])?);
            }
            a.extend_from_slice(&b.area);
            f.extend_from_slice(&b.frac);
            Ok(())
        })?;
        Ok(ByTarget::new(n_cells(dst), &t, &s, &a, &f))
    }

    /// zones: the zone (target cell, -1 for none) of each pixel of the cross product of
    /// `rows` and `cols` at `level`, row-major, where an overview pixel takes the zone of
    /// the level-0 pixel at its top-left corner, as `nearest` overviews sample (SPEC §1.6).
    /// Reads the zone array's own overview when it has that level, else level-0 positions.
    pub(crate) fn zones_at(&self, rows: &[usize], cols: &[usize], level: usize) -> Result<Vec<i32>> {
        let (file, name) = self.zone.as_ref().ok_or_else(|| value_err("not a zones crosswalk"))?;
        let z = file.array(name).expect("zones array");
        let (rows, cols, lv) = if level <= z.levels {
            (rows.to_vec(), cols.to_vec(), level)
        } else {
            (rows.iter().map(|&r| r << level).collect(), cols.iter().map(|&c| c << level).collect(), 0)
        };
        let band = z.read_positions(&[vec![0], rows, cols], lv)?;
        let Data::Int32(band) = band.data else { bail!("zones array must be int32") };
        let n = self.pixels.as_ref().map_or(0, Vec::len);
        if band.iter().any(|&x| x >= 0 && x as usize >= n) {
            bail!("zone out of range");
        }
        Ok(band)
    }

    /// Whether each pair covers its whole source cell (the target with `reverse`), so a
    /// `sum` adds whole values. Reads no zones array.
    pub(crate) fn whole_sources(&self, reverse: bool) -> Result<bool> {
        let near = |f: f64| (f - 1.0).abs() <= 1e-9;
        Ok(match self.kind {
            Kind::Zones => !reverse || self.pixels.as_ref().is_some_and(|p| p.iter().all(|&n| n <= 1)),
            Kind::Resample => {
                let src = regular(if reverse { &self.target } else { &self.source }).expect("regular grids");
                let (sx, sy) = (src.transform[0].abs(), src.transform[4].abs());
                self.x.len.iter().all(|&l| near(l / sx)) && self.y.len.iter().all(|&l| near(l / sy))
            }
            Kind::Overlay => {
                let (s, t, area) = self.pairs.as_ref().expect("overlay pairs");
                let src = if reverse { &self.target } else { &self.source };
                let Grid::Irregular(g) = &**src else { unreachable!() };
                let sa = g.area(0)?;
                let s = if reverse { t } else { s };
                s.iter().zip(area).all(|(&i, &a)| near(a / sa[i as usize]))
            }
        })
    }
}

/// Open a crosswalk file.
pub fn open_crosswalk(path: impl AsRef<Path>, grids: &Grids) -> Result<Crosswalk> {
    Crosswalk::open(path, grids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlaps_in_target_then_source_order() {
        // equal-width sources out of order; targets [0, 2) and [2, 5); [4, 6) only touches the first
        let src = (vec![3.0, 0.0, 1.5, 4.0], vec![5.0, 2.0, 3.5, 6.0]);
        let o = overlaps_1d(src, (vec![0.0, 2.0], vec![2.0, 5.0]));
        assert_eq!(o.t, [0, 0, 1, 1, 1]);
        assert_eq!(o.s, [1, 2, 2, 0, 3]);
        assert_eq!(o.len, [2.0, 0.5, 1.5, 2.0, 1.0]);
    }

    #[test]
    fn descending_intervals() {
        let (lo, hi) = intervals(10.0, -2.0, 3);
        assert_eq!(lo, [8.0, 6.0, 4.0]);
        assert_eq!(hi, [10.0, 8.0, 6.0]);
    }
}
