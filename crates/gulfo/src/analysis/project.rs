//! `project` (ANALYSIS §4.6): values moved to another grid through a crosswalk, or to the
//! one-cell `domain` grid. Each target cell folds its source cells in the crosswalk's order
//! (§9.3), and a region of target cells reads only the source cells paired with them.

use std::ops::Range;
use std::sync::{Arc, Mutex};

use crate::crosswalk::{ByTarget, Crosswalk, PairWeights};
use crate::data::DType;
use crate::error::Result;
use crate::grid::{Grid, RegularGrid};

use super::doc::ProjectSpec;
use super::err;
use super::exec::Region;
use super::plan::{Analysis, NodeOp, Schema, default_fill};
use super::reduce::{Acc, Agg, Src, int_or_bool, is_valid};
use super::tile::TILE;
use super::value::{Arr, Col, V};

/// Elements of source values a projection reads at a time (at least one entry).
const BATCH: usize = 1 << 22;

/// Where a projection's pairs come from.
pub enum Target {
    /// Every source cell to the one target cell, with its area.
    Domain,
    Crosswalk {
        xw: Arc<Crosswalk>,
        reverse: bool,
    },
}

/// A built projection: its pairs are computed on first use (a zones crosswalk reads its
/// zone array), then shared.
pub struct Projection {
    pub target: Target,
    pub agg: Agg,
    /// An unweighted integer sum (every pair covers its whole source cell).
    pub int_sum: bool,
    pairs: Mutex<Option<Arc<ByTarget>>>,
}

impl Projection {
    /// A zones crosswalk used in reverse (irregular → regular): each pixel takes the value
    /// of the one cell it lies in. It reads the zone array window by window, and commutes
    /// with `nearest` overviews.
    pub(super) fn broadcast(&self) -> Option<&Crosswalk> {
        match &self.target {
            Target::Crosswalk { xw, reverse: true } if xw.kind == crate::crosswalk::Kind::Zones => Some(xw),
            _ => None,
        }
    }

    fn pairs(&self, src: &Grid) -> Result<Arc<ByTarget>> {
        let mut g = self.pairs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = &*g {
            return Ok(p.clone());
        }
        let p = Arc::new(match &self.target {
            Target::Crosswalk { xw, reverse } => xw.by_target(*reverse)?,
            Target::Domain => domain_pairs(src)?,
        });
        *g = Some(p.clone());
        Ok(p)
    }
}

/// The method names of §4.6, as aggregates.
fn method(m: &str) -> Result<Agg> {
    Ok(match m {
        "mean" => Agg::Mean,
        "sum" => Agg::Sum,
        "min" => Agg::Min,
        "max" => Agg::Max,
        "mode" => Agg::Mode,
        "count" => Agg::Count,
        _ => return Err(err(format!("unknown method {m:?}; use one of mean, sum, min, max, mode, count"))),
    })
}

/// `[xmin, ymin, xmax, ymax]` of a grid's cells.
fn bbox(g: &Grid) -> Result<[f64; 4]> {
    match g {
        Grid::Regular(r) => {
            let t = &r.transform;
            if t[1] != 0.0 || t[3] != 0.0 {
                return Err(err("domain needs a north-up (unrotated) regular grid"));
            }
            let (xa, xb) = (t[2], t[2] + t[0] * r.shape.1 as f64);
            let (ya, yb) = (t[5], t[5] + t[4] * r.shape.0 as f64);
            Ok([xa.min(xb), ya.min(yb), xa.max(xb), ya.max(yb)])
        }
        Grid::Irregular(ig) => ig.bbox()?.ok_or_else(|| err("domain needs a grid whose cells have geometry")),
        Grid::Subset(s) => bbox(&s.grid),
    }
}

/// The one-cell grid covering `g`'s box, in its CRS.
fn domain_grid(g: &Grid) -> Result<Grid> {
    let [x0, y0, x1, y1] = bbox(g)?;
    let (w, h) = ((x1 - x0).max(f64::MIN_POSITIVE), (y1 - y0).max(f64::MIN_POSITIVE));
    Ok(Grid::Regular(RegularGrid::new(g.crs(), [w, 0.0, x0, 0.0, -h, y1], (1, 1), None, Some(0))?))
}

/// Every source cell paired with the one target cell, with its area.
fn domain_pairs(g: &Grid) -> Result<ByTarget> {
    let n: usize = g.spatial_shape(0).iter().product();
    let src: Vec<u32> = (0..n)
        .map(|i| u32::try_from(i).map_err(|_| err("grids of more than 2^32 cells can't be projected here")))
        .collect::<Result<_>>()?;
    let area = match g {
        Grid::Regular(r) => PairWeights::Const(r.pixel_area()),
        Grid::Irregular(ig) => PairWeights::Each(ig.area(0)?),
        Grid::Subset(s) => {
            let Grid::Irregular(ig) = &*s.grid else { unreachable!() };
            let a = ig.area(0)?;
            PairWeights::Each(s.indexes.iter().map(|&i| a[i]).collect())
        }
    };
    Ok(ByTarget { start: vec![0, n], src, area, frac: PairWeights::Const(1.0) })
}

/// The projection a `project` step does on a source with schema `sch` to the grid `to`
/// resolved to (None for `domain`), with the crosswalk found for it, and the result's
/// schema.
pub(super) fn build(sch: &Schema, p: &ProjectSpec, to: Option<Arc<Grid>>, xw: Option<Crosswalk>) -> Result<(Projection, Schema)> {
    let agg = method(&p.method)?;
    let (target, grid, whole) = match to {
        None => (Target::Domain, Arc::new(domain_grid(&sch.grid)?), true),
        Some(to) => {
            if matches!(*sch.grid, Grid::Subset(_)) {
                return Err(err("a cell subset can only be projected to domain"));
            }
            let xw = match xw {
                Some(x) => x,
                None => match (&*sch.grid, &*to) {
                    (Grid::Regular(_), Grid::Regular(_)) => Crosswalk::resample(sch.grid.clone(), to.clone(), true)?,
                    _ => {
                        let fp = |g: &Grid| g.fingerprint().unwrap_or("(none)").to_string();
                        return Err(err(format!(
                            "no crosswalk between grids {} and {} in the library: write one (write_crosswalk) or name it with \"crosswalk\"",
                            fp(&sch.grid),
                            fp(&to)
                        )));
                    }
                },
            };
            let fp = |g: &Grid| g.fingerprint().map(String::from);
            let same = |a: &Grid, b: &Grid| fp(a).is_some() && fp(a) == fp(b);
            let reverse = if xw.kind == crate::crosswalk::Kind::Resample || (same(&xw.source, &sch.grid) && same(&xw.target, &to)) {
                false
            } else if same(&xw.target, &sch.grid) && same(&xw.source, &to) {
                true
            } else {
                return Err(err("the crosswalk is not between the operand's grid and the target grid"));
            };
            let whole = xw.whole_sources(reverse)?;
            (Target::Crosswalk { xw: Arc::new(xw), reverse }, to, whole)
        }
    };
    let int_sum = agg == Agg::Sum && whole && !sch.dtype.is_float();
    let dtype = match agg {
        Agg::Count => DType::Int64,
        Agg::Sum if int_sum => DType::Int64,
        Agg::Sum | Agg::Mean => DType::Float64,
        _ => sch.dtype,
    };
    let mut s = sch.clone();
    let n_lead = 1 + sch.axes.len();
    s.chunks.truncate(n_lead);
    s.chunks.extend(grid.spatial_shape(0).iter().map(|&n| n.clamp(1, if grid.spatial_dims().len() == 1 { 4096 } else { 512 })));
    s.fill = if dtype == sch.dtype { sch.fill.or_else(|| default_fill(dtype)) } else { default_fill(dtype) };
    s.dtype = dtype;
    s.grid = grid;
    s.attrs = serde_json::Value::Object(serde_json::Map::new());
    let proj = Projection { target, agg, int_sum, pairs: Mutex::new(None) };
    // a broadcast evaluates at the target grid's levels as `nearest` overviews (ANALYSIS
    // §10); other projections at level 0 only
    if proj.broadcast().is_some() {
        s.levels = s.grid.default_levels();
        s.overview = Some("nearest".into());
    } else {
        s.levels = 0;
        s.overview = None;
    }
    Ok((proj, s))
}

/// Maps a source cell to its position in the source region.
type Placer = Box<dyn Fn(u32) -> usize + Sync>;

/// Evaluate project node `n` over region `r` at `level` (0 unless it is a broadcast).
pub(super) fn eval(a: &Analysis, n: usize, r: &Region, level: usize) -> Result<V> {
    let node = &a.nodes[n];
    let NodeOp::Project { src, proj } = &node.op else { unreachable!() };
    if let Some(xw) = proj.broadcast() {
        return broadcast(a, n, xw, r, level);
    }
    let ss = &a.nodes[*src].schema;
    let pairs = proj.pairs(&ss.grid)?;
    // target cells of the region, row-major
    let dst_w = match &*node.schema.grid {
        Grid::Regular(g) => Some(g.shape.1),
        _ => None,
    };
    let tcells: Vec<usize> = match dst_w {
        Some(w) => r.spatial[0].iter().flat_map(|&y| r.spatial[1].iter().map(move |&x| y * w + x)).collect(),
        None => r.spatial[0].clone(),
    };
    // the source cells they need, as a region, and each source cell's place in it
    let mut need: Vec<u32> = tcells.iter().flat_map(|&t| pairs.src[pairs.start[t]..pairs.start[t + 1]].iter().copied()).collect();
    need.sort_unstable();
    need.dedup();
    let (spatial, place): (Vec<Vec<usize>>, Placer) = match &*ss.grid {
        Grid::Regular(g) => {
            let w = g.shape.1;
            let mut rows: Vec<usize> = need.iter().map(|&c| c as usize / w).collect();
            rows.dedup();
            let mut cols: Vec<usize> = need.iter().map(|&c| c as usize % w).collect();
            cols.sort_unstable();
            cols.dedup();
            let mut rp = vec![usize::MAX; g.shape.0];
            let mut cp = vec![usize::MAX; w];
            for (i, &y) in rows.iter().enumerate() {
                rp[y] = i;
            }
            for (i, &x) in cols.iter().enumerate() {
                cp[x] = i;
            }
            let nc = cols.len();
            (vec![rows, cols], Box::new(move |c| rp[c as usize / w] * nc + cp[c as usize % w]))
        }
        _ => {
            let cells: Vec<usize> = need.iter().map(|&c| c as usize).collect();
            let need = need.clone();
            (vec![cells], Box::new(move |c| need.binary_search(&c).unwrap()))
        }
    };
    let n_src: usize = spatial.iter().map(Vec::len).product();
    let per_entry: usize = r.axes.iter().map(Vec::len).product();
    let n_t = tcells.len();
    let shape = r.shape();
    let total: usize = shape.iter().product();
    let float = ss.dtype.is_float();
    let finish = |acc: Acc| acc.finish(node.schema.dtype, 0, None).map_err(|e| err(format!("{}: {e}", node.label)));
    let mut col = if n_src > 0 && per_entry > 0 && n_t > 0 {
        let batch = (BATCH / (per_entry * n_src)).max(1);
        // each target's pairs as (place in the source region, weight)
        let pl: Vec<Vec<(usize, f64)>> = tcells
            .iter()
            .map(|&t| {
                (pairs.start[t]..pairs.start[t + 1])
                    .map(|p| {
                        let w = match proj.agg {
                            Agg::Mean | Agg::Mode => pairs.area.at(p),
                            Agg::Sum if !proj.int_sum => pairs.frac.at(p),
                            _ => 1.0,
                        };
                        (place(pairs.src[p]), w)
                    })
                    .collect()
            })
            .collect();
        // when each target's pairs are in source order, the source is folded a tile at a
        // time: each target still receives its values in pair order. Each source place's
        // targets and weights are `bk[bs[i]..bs[i + 1]]` and `bw[...]`.
        let by_src: Option<(Vec<usize>, Vec<usize>, Vec<f64>)> = pl.iter().all(|ps| ps.windows(2).all(|w| w[0].0 < w[1].0)).then(|| {
            let mut bs = vec![0usize; n_src + 1];
            for ps in &pl {
                for &(i, _) in ps {
                    bs[i + 1] += 1;
                }
            }
            for i in 0..n_src {
                bs[i + 1] += bs[i];
            }
            let mut fill = bs.clone();
            let (mut bk, mut bw) = (vec![0usize; bs[n_src]], vec![0f64; bs[n_src]]);
            for (k, ps) in pl.iter().enumerate() {
                for &(i, w) in ps {
                    (bk[fill[i]], bw[fill[i]]) = (k, w);
                    fill[i] += 1;
                }
            }
            (bs, bk, bw)
        });
        // batches of entries are independent: each folds into its own rows
        let mut out: Option<Col> = None;
        crate::pool::ordered(
            crate::pool::lanes(crate::pool::default_workers(), None, 0),
            |entries: &[usize]| -> Result<Col> {
                let sr = Region { entries: entries.to_vec(), axes: r.axes.clone(), spatial: spatial.clone() };
                let rows = entries.len() * per_entry;
                let mut acc = Acc::new(proj.agg, float, proj.int_sum, rows * n_t);
                if let Some((bs, bk, bw)) = &by_src {
                    let p = a.prepare(*src, &sr, 0)?;
                    let n = rows * n_src;
                    for s0 in (0..n).step_by(TILE) {
                        let e = (s0 + TILE).min(n);
                        let c = p.tile(s0..e)?;
                        let s = Src::of(&c);
                        let mut f = s0;
                        while f < e {
                            let (bo, i0) = (f / n_src * n_t, f % n_src);
                            let len = (n_src - i0).min(e - f);
                            let one = bs[i0 + 1..=i0 + len].iter().zip(&bs[i0..i0 + len]).all(|(b, a)| b - a == 1);
                            if one {
                                acc.fold_run(&c, &s, f - s0, len, 0, |j| (bo + bk[bs[i0 + j]], bw[bs[i0 + j]]))?;
                            } else {
                                for j in 0..len {
                                    let at = f - s0 + j;
                                    if is_valid(&c, &s, at) {
                                        for q in bs[i0 + j]..bs[i0 + j + 1] {
                                            acc.fold(bo + bk[q], &s, at, bw[q], 0)?;
                                        }
                                    }
                                }
                            }
                            f += len;
                        }
                    }
                    return finish(acc);
                }
                let v = a.eval_node(*src, &sr, 0)?;
                let s = Src::of(&v.col);
                for l in 0..rows {
                    let (bi, bo) = (l * n_src, l * n_t);
                    for (k, ps) in pl.iter().enumerate() {
                        for &(i, w) in ps {
                            if is_valid(&v.col, &s, bi + i) {
                                acc.fold(bo + k, &s, bi + i, w, 0)?;
                            }
                        }
                    }
                }
                finish(acc)
            },
            |c: Col| {
                out = Some(match out.take() {
                    None => c,
                    Some(o) => o.append(c).ok_or_else(|| err(format!("{}: batch types differ", node.label)))?,
                });
                Ok(())
            },
            |push| r.entries.chunks(batch).try_for_each(push),
        )?;
        out.expect("at least one batch")
    } else {
        finish(Acc::new(proj.agg, float, proj.int_sum, total))?
    };
    col = mask_target(&node.schema.grid, col, &tcells)?;
    Ok(V { col, shape })
}

/// Target cells outside the grid's level-0 mask are missing. `tcells` are the level-0
/// cells of the region's values (at an overview level, those a `nearest` overview samples).
fn mask_target(grid: &Grid, col: Col, tcells: &[usize]) -> Result<Col> {
    let Grid::Regular(g) = grid else { return Ok(col) };
    let Some(m) = g.mask(0)? else { return Ok(col) };
    let n_t = tcells.len();
    let mut valid = col.validity();
    for (j, ok) in valid.iter_mut().enumerate() {
        *ok &= m[tcells[j % n_t]];
    }
    Ok(Col::new(col.arr, Some(valid)))
}

/// Whether the pixels over `rows`×`cols` at `level` are kept by the grid's level-0 mask at
/// the level-0 pixel they sample; None when all are.
fn keep_pixels(grid: &Grid, rows: &[usize], cols: &[usize], level: usize) -> Result<Option<Vec<bool>>> {
    let Grid::Regular(g) = grid else { return Ok(None) };
    let Some(m) = g.mask(0)? else { return Ok(None) };
    let (w0, m) = (g.shape.1, &*m);
    Ok(Some(rows.iter().flat_map(|&y| cols.iter().map(move |&x| m[(y << level) * w0 + (x << level)])).collect()))
}

/// A pixel's slot: masked out by the grid.
const MASKED: u32 = u32::MAX;
/// A pixel's slot: no source cell (a valid 0 for a count, else missing).
const EMPTY: u32 = u32::MAX - 1;

/// A broadcast that folds at most one value per pixel, its values produced a run of
/// elements at a time: element `l * n_t + k` takes source element `l * n_src + slot[k]`.
pub(super) struct Spread {
    /// `one_pair`'s per-source values and validity, or None when no pixel has a source.
    vals: Option<(Arr, Vec<bool>)>,
    n_src: usize,
    /// Per pixel of the spatial block: its source's place, or `MASKED`/`EMPTY`.
    slot: Vec<u32>,
    count: bool,
    float_out: bool,
    /// Integer output: as int (else `int_or_bool` of `dtype`).
    int_out: bool,
    dtype: DType,
}

impl Spread {
    /// Elements `r` of the region.
    pub(super) fn range(&self, r: Range<usize>) -> Col {
        let n_t = self.slot.len();
        let n = r.len();
        let mut valid = vec![false; n];
        let mut fo = vec![0.0f64; if self.float_out { n } else { 0 }];
        let mut io = vec![0i64; if self.float_out { 0 } else { n }];
        if n_t == 0 {
            return self.finish(fo, io, valid);
        }
        // a run of pixels within one spatial block at a time
        let (mut o, mut j) = (r.start, 0);
        while j < n {
            let (l, k0) = (o / n_t, o % n_t);
            let m = (n_t - k0).min(n - j);
            let slot = &self.slot[k0..k0 + m];
            let vb = &mut valid[j..j + m];
            match &self.vals {
                None => {
                    for (v, &s) in vb.iter_mut().zip(slot) {
                        *v = s != MASKED && self.count;
                    }
                }
                Some((arr, ok)) => {
                    let ok = &ok[l * self.n_src..(l + 1) * self.n_src];
                    let pick = |s: u32| s < EMPTY && ok[s as usize];
                    for (v, &s) in vb.iter_mut().zip(slot) {
                        *v = if s < EMPTY { ok[s as usize] || self.count } else { s == EMPTY && self.count };
                    }
                    match arr {
                        Arr::Float(x) => {
                            let x = &x[l * self.n_src..(l + 1) * self.n_src];
                            for (f, &s) in fo[j..j + m].iter_mut().zip(slot) {
                                if pick(s) {
                                    *f = x[s as usize];
                                }
                            }
                        }
                        Arr::Int(x) => {
                            let x = &x[l * self.n_src..(l + 1) * self.n_src];
                            for (f, &s) in io[j..j + m].iter_mut().zip(slot) {
                                if pick(s) {
                                    *f = x[s as usize];
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                }
            }
            o += m;
            j += m;
        }
        self.finish(fo, io, valid)
    }

    fn finish(&self, fo: Vec<f64>, io: Vec<i64>, valid: Vec<bool>) -> Col {
        let arr = if self.float_out {
            Arr::Float(fo)
        } else if self.int_out {
            Arr::Int(io)
        } else {
            int_or_bool(io, self.dtype)
        };
        Col::new(arr, Some(valid))
    }
}

/// Evaluate a broadcast (`Projection::broadcast`) over region `r` at `level`: each pixel
/// folds the one source cell its zone names, as the pair-list fold does, so the values are
/// the same bits. An overview pixel takes the zone of the level-0 pixel it samples.
fn broadcast(a: &Analysis, n: usize, xw: &Crosswalk, r: &Region, level: usize) -> Result<V> {
    let shape = r.shape();
    let total: usize = shape.iter().product();
    let col = match prepare(a, n, r, level)? {
        Some(sp) => sp.range(0..total),
        None => argbroadcast(a, n, xw, r, level)?,
    };
    Ok(V { col, shape })
}

/// The zones of a region's pixels, the source cells they name (ascending), and each zone's
/// place among them.
fn zone_cells(xw: &Crosswalk, rows: &[usize], cols: &[usize], level: usize) -> Result<(Vec<i32>, Vec<usize>, Vec<usize>)> {
    let zones = xw.zones_at(rows, cols, level)?;
    let n_cells = xw.pixels().map_or(0, <[i64]>::len);
    let mut place = vec![usize::MAX; n_cells];
    for &z in &zones {
        if z >= 0 {
            place[z as usize] = 0;
        }
    }
    let mut need = Vec::new();
    for (c, p) in place.iter_mut().enumerate() {
        if *p == 0 {
            *p = need.len();
            need.push(c);
        }
    }
    Ok((zones, need, place))
}

/// A broadcast over region `r` at `level` prepared to give its values a run at a time, or
/// None for argmin/argmax (which fold through `Acc`).
pub(super) fn prepare(a: &Analysis, n: usize, r: &Region, level: usize) -> Result<Option<Spread>> {
    let node = &a.nodes[n];
    let NodeOp::Project { src, proj } = &node.op else { unreachable!() };
    let Some(xw) = proj.broadcast() else { return Ok(None) };
    if matches!(proj.agg, Agg::ArgMin | Agg::ArgMax) {
        return Ok(None);
    }
    let ss = &a.nodes[*src].schema;
    let (rows, cols) = (&r.spatial[0], &r.spatial[1]);
    let (zones, need, place) = zone_cells(xw, rows, cols, level)?;
    let total: usize = r.shape().iter().product();
    let float = ss.dtype.is_float();
    let n_src = need.len();
    let mut vals = None;
    if n_src > 0 && !zones.is_empty() && total > 0 {
        let pa = regular_of(&xw.source).pixel_area();
        let pixels = xw.pixels().expect("zones pixels");
        // the weights the pair list gives: area for means and modes, the fraction of the
        // cell for an allocated sum
        let wts: Vec<f64> = need
            .iter()
            .map(|&z| match proj.agg {
                Agg::Mean | Agg::Mode => pa,
                Agg::Sum if !proj.int_sum => 1.0 / pixels[z] as f64,
                _ => 1.0,
            })
            .collect();
        let sr = Region { entries: r.entries.clone(), axes: r.axes.clone(), spatial: vec![need] };
        let v = a.eval_node(*src, &sr, 0)?;
        let s = Src::of(&v.col);
        vals = Some(one_pair(proj.agg, proj.int_sum, float, &v.col, &s, |i| wts[i % n_src]));
    }
    let keep = keep_pixels(&node.schema.grid, rows, cols, level)?;
    let slot = zones
        .iter()
        .enumerate()
        .map(|(k, &z)| match () {
            _ if keep.as_ref().is_some_and(|m| !m[k]) => MASKED,
            _ if z < 0 => EMPTY,
            _ => place[z as usize] as u32,
        })
        .collect();
    let count = proj.agg == Agg::Count;
    Ok(Some(Spread {
        vals,
        n_src,
        slot,
        count,
        float_out: match proj.agg {
            Agg::Count => false,
            Agg::Sum => !proj.int_sum,
            Agg::Mean => true,
            _ => float,
        },
        int_out: count || (proj.agg == Agg::Sum && proj.int_sum),
        dtype: node.schema.dtype,
    }))
}

/// A broadcast's argmin/argmax over region `r`, folded through `Acc`.
fn argbroadcast(a: &Analysis, n: usize, xw: &Crosswalk, r: &Region, level: usize) -> Result<Col> {
    let node = &a.nodes[n];
    let NodeOp::Project { src, proj } = &node.op else { unreachable!() };
    let ss = &a.nodes[*src].schema;
    let (rows, cols) = (&r.spatial[0], &r.spatial[1]);
    let (zones, need, place) = zone_cells(xw, rows, cols, level)?;
    let total: usize = r.shape().iter().product();
    let n_t = zones.len();
    let mut acc = Acc::new(proj.agg, ss.dtype.is_float(), proj.int_sum, total);
    if !need.is_empty() && n_t > 0 && total > 0 {
        let n_src = need.len();
        let sr = Region { entries: r.entries.clone(), axes: r.axes.clone(), spatial: vec![need] };
        let v = a.eval_node(*src, &sr, 0)?;
        let s = Src::of(&v.col);
        let ok: Vec<bool> = (0..v.col.len()).map(|i| is_valid(&v.col, &s, i)).collect();
        for l in 0..total / n_t {
            let (bi, bo) = (l * n_src, l * n_t);
            for (k, &z) in zones.iter().enumerate() {
                if z >= 0 {
                    let i = place[z as usize];
                    if ok[bi + i] {
                        acc.fold(bo + k, &s, bi + i, 1.0, 0)?;
                    }
                }
            }
        }
    }
    let col = acc.finish(node.schema.dtype, 0, None).map_err(|e| err(format!("{}: {e}", node.label)))?;
    Ok(match keep_pixels(&node.schema.grid, rows, cols, level)? {
        Some(m) => {
            let mut valid = col.validity();
            for block in valid.chunks_mut(n_t.max(1)) {
                for (v, &k) in block.iter_mut().zip(&m) {
                    *v &= k;
                }
            }
            Col::new(col.arr, Some(valid))
        }
        None => col,
    })
}

/// The result of a reduction that folds at most one value: each source element's value and
/// validity as `Acc` gives them for an output element that folds just it, with weight
/// `w(i)`. Not for argmin/argmax.
fn one_pair(agg: Agg, int_sum: bool, float: bool, col: &Col, s: &Src, w: impl Fn(usize) -> f64) -> (Arr, Vec<bool>) {
    let n = col.len();
    let ok: Vec<bool> = (0..n).map(|i| is_valid(col, s, i)).collect();
    let val = |i: usize| match s {
        Src::Int(v) => (v[i], v[i] as f64),
        Src::Bool(v) => (v[i] as i64, v[i] as u8 as f64),
        Src::Float(v) => (0, v[i]),
        Src::Null => (0, 0.0),
    };
    let fl = |f: &dyn Fn(usize) -> f64| Arr::Float((0..n).map(|i| if ok[i] { f(i) } else { 0.0 }).collect());
    let it = |f: &dyn Fn(usize) -> i64| Arr::Int((0..n).map(|i| if ok[i] { f(i) } else { 0 }).collect());
    let arr = match agg {
        Agg::Count => it(&|_| 1),
        Agg::Sum if int_sum => it(&|i| val(i).0),
        // the sums start at 0, so -0 folds to 0 as it does there
        Agg::Sum => fl(&|i| 0.0 + w(i) * val(i).1),
        Agg::Mean => fl(&|i| (0.0 + w(i) * val(i).1) / (0.0 + w(i))),
        Agg::Mode if float => fl(&|i| {
            let f = val(i).1;
            if f == 0.0 { 0.0 } else { f }
        }),
        _ if float => fl(&|i| val(i).1),
        _ => it(&|i| val(i).0),
    };
    let mut ok = ok;
    if agg == Agg::Mean {
        for (i, o) in ok.iter_mut().enumerate() {
            *o &= 0.0 + w(i) > 0.0;
        }
    }
    (arr, ok)
}

fn regular_of(g: &Grid) -> &RegularGrid {
    match g {
        Grid::Regular(r) => r,
        _ => unreachable!("a zones crosswalk's source is regular"),
    }
}
