//! `project` (ANALYSIS §4.6): values moved to another grid through a crosswalk, or to the
//! one-cell `domain` grid. Each target cell folds its source cells in the crosswalk's order
//! (§9.3), and a region of target cells reads only the source cells paired with them.

use std::sync::{Arc, Mutex};

use crate::crosswalk::{ByTarget, Crosswalk, PairWeights};
use crate::data::DType;
use crate::error::Result;
use crate::grid::{Grid, RegularGrid};

use super::doc::ProjectSpec;
use super::err;
use super::exec::Region;
use super::plan::{Analysis, NodeOp, Schema, default_fill};
use super::reduce::{Acc, Agg, Src, is_valid};
use super::tile::TILE;
use super::value::{Col, V};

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
    // overviews of a projection are not inferred yet: level 0 only
    s.levels = 0;
    s.overview = None;
    s.attrs = serde_json::Value::Object(serde_json::Map::new());
    Ok((Projection { target, agg, int_sum, pairs: Mutex::new(None) }, s))
}

/// Evaluate project node `n` over region `r` (level 0).
/// Maps a source cell to its position in the source region.
type Placer = Box<dyn Fn(u32) -> usize + Sync>;

pub(super) fn eval(a: &Analysis, n: usize, r: &Region) -> Result<V> {
    let node = &a.nodes[n];
    let NodeOp::Project { src, proj } = &node.op else { unreachable!() };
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
    // cells outside the target grid's mask are missing
    if let Grid::Regular(g) = &*node.schema.grid
        && let Some(m) = g.mask(0)?
    {
        let mut valid = col.validity();
        for (j, ok) in valid.iter_mut().enumerate() {
            *ok &= m[tcells[j % n_t]];
        }
        col = Col::new(col.arr, Some(valid));
    }
    Ok(V { col, shape })
}
