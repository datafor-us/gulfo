//! Overview levels of derived arrays (ANALYSIS §10): the methods for which evaluating on
//! the inputs' overview values is exact, and exact reads that build overview levels from
//! a lower level with the output's method, one block at a time.

use std::collections::HashMap;

use crate::data::{DType, NdArray, Scalar};
use crate::error::Result;
use crate::grid::Grid;
use crate::overview::{Method, aggregate_irregular, aggregate_regular};

use super::err;
use super::exec::{BLOCK, Region, Sink, gather, group_positions};
use super::plan::{Analysis, LeafSrc, Node, NodeOp, Output, Schema};
use super::reduce::Agg;
use super::tile::{TILE, keep_flags, mask};

/// How a read at an overview level is computed (ANALYSIS §10).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Prefer {
    /// The analysis evaluated on the inputs' overview values, exact or not.
    Speed,
    /// The values a materialized result's overviews would hold.
    #[default]
    Exact,
}

impl Prefer {
    pub fn parse(s: &str) -> Result<Prefer> {
        match s {
            "speed" => Ok(Prefer::Speed),
            "exact" => Ok(Prefer::Exact),
            _ => Err(err(format!("prefer is \"speed\" or \"exact\", not {s:?}"))),
        }
    }
}

/// The overview methods for which evaluating a new node on its sources' level-k values
/// gives the method's level-k overview of its level-0 result. This is a subset of the
/// methods ANALYSIS §10 allows.
pub(super) fn infer(nodes: &[Node], op: &NodeOp, schema: &Schema) -> Vec<Method> {
    use Method::*;
    match op {
        NodeOp::Input { .. } => match schema.overview.as_deref().map(Method::parse) {
            Some(Ok(m)) if schema.levels > 0 => vec![m],
            _ => vec![],
        },
        // a cell selection keeps a parent when any of its children is selected, which isn't
        // the overview of the selection
        NodeOp::Select { src, cells, .. } => match cells {
            Some(_) => vec![],
            None => nodes[*src].exact.clone(),
        },
        // `cell` is the level-k cell, not the level-0 cell nearest samples
        NodeOp::Calc { operands, leaves, .. } => {
            let per_cell = !leaves.iter().any(|l| matches!(l, LeafSrc::Cell));
            if per_cell && !operands.is_empty() && operands.iter().all(|o| nodes[o.node].exact.contains(&Nearest)) {
                vec![Nearest]
            } else {
                vec![]
            }
        }
        // a widening cast with the same missing values is one-to-one and keeps the order
        NodeOp::Cast { src, .. } => {
            let s = &nodes[*src].schema;
            let order = widens(s.dtype, schema.dtype) && effective(s.fill, s.dtype) == effective(schema.fill, schema.dtype);
            nodes[*src].exact.iter().copied().filter(|&m| m == Nearest || (order && matches!(m, Min | Max | Mode))).collect()
        }
        NodeOp::Reduce { src, agg, min_count, .. } => nodes[*src]
            .exact
            .iter()
            .copied()
            .filter(|&m| m == Nearest || (*min_count <= 1 && ((m == Max && *agg == Agg::Max) || (m == Min && *agg == Agg::Min))))
            .collect(),
        // a pixel's value is its cell's, wherever the pixel is sampled
        NodeOp::Project { proj, .. } if proj.broadcast().is_some() => vec![Nearest],
        NodeOp::Project { .. } => vec![],
    }
}

/// Whether every value of `a` is a value of `b`, in the same order.
fn widens(a: DType, b: DType) -> bool {
    use DType::*;
    let bits = |d: DType| 8 * d.size();
    let signed = |d: DType| matches!(d, Int8 | Int16 | Int32 | Int64);
    let unsigned = |d: DType| matches!(d, UInt8 | UInt16 | UInt32 | UInt64);
    let mantissa = |d: DType| if d == Float32 { 24 } else { 53 };
    a == b
        || a == Bool
        || match (a, b) {
            (_, Float32 | Float64) if signed(a) || unsigned(a) => bits(a) <= mantissa(b),
            (Float32, Float64) => true,
            _ if signed(a) && signed(b) => bits(a) < bits(b),
            _ if unsigned(a) && unsigned(b) => bits(a) < bits(b),
            _ if unsigned(a) && signed(b) => bits(a) < bits(b),
            _ => false,
        }
}

/// A fill value as a number to compare, NaN as None (floats without one fill with NaN).
fn effective(fill: Option<Scalar>, dtype: DType) -> Option<u64> {
    match fill {
        Some(f) if !f.as_f64().is_nan() => Some(f.as_f64().to_bits()),
        Some(_) => None,
        None if dtype.is_float() => None,
        None => Some(u64::MAX),
    }
}

/// The fill value reads write for missing values: NaN for floats without one.
pub(super) fn read_fill(s: &Schema) -> Option<Scalar> {
    s.fill.or(if s.dtype.is_float() { Some(Scalar::Float(f64::NAN)) } else { None })
}

/// Flat positions of the cross product of per-dim positions in an array of `shape`.
fn cross(shape: &[usize], idx: &[Vec<usize>]) -> Vec<usize> {
    let mut flat = vec![0usize];
    for (d, p) in idx.iter().enumerate() {
        flat = flat.iter().flat_map(|&f| p.iter().map(move |&i| f * shape[d] + i)).collect();
    }
    flat
}

impl Analysis {
    /// Whether a read of output `name` at `level` gives exact values (ANALYSIS §10).
    pub fn is_exact(&self, name: &str, level: usize, prefer: Prefer) -> Result<bool> {
        let o = self.output(name)?;
        Ok(level == 0 || prefer == Prefer::Exact || (o.exact && level <= o.fast))
    }

    /// Read the cross product of per-dim positions of an output (ANALYSIS §9.2, §10), with
    /// missing values as its fill value.
    pub fn read_with(&self, name: &str, idx: &[Vec<usize>], level: usize, prefer: Prefer) -> Result<NdArray> {
        let o = self.output(name)?;
        let s = &self.nodes[o.node].schema;
        if level > s.levels {
            return Err(err(format!("level {level} is beyond the {} overview levels of {name:?}", s.levels)));
        }
        let shape = s.shape(level);
        if idx.len() != shape.len() {
            return Err(err(format!("{} position lists for {} dims", idx.len(), shape.len())));
        }
        for (d, (p, &n)) in idx.iter().zip(&shape).enumerate() {
            if let Some(bad) = p.iter().find(|&&i| i >= n) {
                return Err(err(format!("position {bad} is out of range for dim {d} (length {n})")));
            }
        }
        let fast_exact = o.exact && level <= o.fast;
        if prefer == Prefer::Exact
            && level > 0
            && !fast_exact
            && let Some(f) = self.materialized()
            && let Some(a) = f.array(name)
            && a.levels >= level
        {
            return a.read_positions(idx, level);
        }
        let base = match prefer {
            Prefer::Speed => level.min(o.fast),
            Prefer::Exact if o.exact => level.min(o.fast),
            Prefer::Exact => 0,
        };
        if base == level { self.eval_positions(o, idx, level) } else { self.build_up(o, idx, base, level) }
    }

    /// Flags per spatial position of a region where output values are kept, as a read
    /// returns them (None when all are): masked cells are missing where the output has a fill
    /// value, and a `nearest` overview cell is missing where the level-0 cell it samples is
    /// masked (SPEC §1.6).
    fn output_keep(&self, o: &Output, r: &Region, level: usize) -> Result<Option<Vec<bool>>> {
        let s = &self.nodes[o.node].schema;
        if read_fill(s).is_none() {
            return Ok(None);
        }
        let Grid::Regular(g) = &*s.grid else { return Ok(None) };
        let sample = o.method == Method::Nearest && level > 0;
        let Some(m) = g.mask(if sample { 0 } else { level })? else { return Ok(None) };
        let w = g.spatial_shape(if sample { 0 } else { level }).1;
        let sh = if sample { level } else { 0 };
        let m = &m;
        Ok(keep_flags(r.spatial[0].iter().flat_map(|&y| r.spatial[1].iter().map(move |&x| m[(y << sh) * w + (x << sh)])).collect()))
    }

    /// Output values at `level` over a region, as a read returns them.
    pub(super) fn level_values(&self, o: &Output, r: &Region, level: usize) -> Result<NdArray> {
        let s = &self.nodes[o.node].schema;
        let mut col = self.eval_node(o.node, r, level)?.col;
        if let Some(k) = self.output_keep(o, r, level)? {
            col = mask(col, &k, 0);
        }
        NdArray::new(r.shape(), col.to_data(s.dtype, read_fill(s))?)
    }

    /// [`Analysis::level_values`] written to a block's [`Sink`] a tile at a time.
    pub(super) fn level_into(&self, o: &Output, r: &Region, level: usize, sink: &Sink) -> Result<()> {
        let s = &self.nodes[o.node].schema;
        let fill = read_fill(s);
        let keep = self.output_keep(o, r, level)?;
        let p = self.prepare(o.node, r, level)?;
        let n: usize = r.shape().iter().product();
        for st in (0..n).step_by(TILE) {
            let mut c = p.tile(st..(st + TILE).min(n))?;
            if let Some(k) = &keep {
                c = mask(c, k, st);
            }
            sink.write(st, &c.to_data(s.dtype, fill)?)?;
        }
        Ok(())
    }

    /// Exact values at `level`: values at `base`, then levels `base+1..=level` built with the
    /// output's method, block by block.
    fn build_up(&self, o: &Output, idx: &[Vec<usize>], base: usize, level: usize) -> Result<NdArray> {
        let s = &self.nodes[o.node].schema;
        let fill = read_fill(s);
        let decimals = o.decimals.map(|d| d as i32);
        let n = idx.len();
        let lead_groups: Vec<Vec<(Vec<usize>, Vec<usize>)>> =
            idx[..n - s.grid.spatial_dims().len()].iter().zip(&s.chunks).map(|(p, &c)| group_positions(p, c.max(1))).collect();
        let lead: usize = lead_groups.iter().map(|g| g.iter().map(|x| x.0.len()).max().unwrap_or(1)).product::<usize>().max(1);
        let d = level - base;
        match &*s.grid {
            Grid::Regular(g) => {
                // a tile of t×t cells at `level` is (t·2^d)² cells at `base`
                // base tiles cover whole chunks where they can, so no chunk is decoded twice
                let side = ((BLOCK / lead) as f64).sqrt() as usize;
                let ch = s.chunks[n - 2].max(s.chunks[n - 1]).max(1);
                let side = if side >= ch { side / ch * ch } else { (1..=side.max(1)).rev().find(|k| ch.is_multiple_of(*k)).unwrap_or(1) };
                let t = (side >> d).max(1);
                let mut groups = lead_groups;
                groups.push(group_positions(&idx[n - 2], t));
                groups.push(group_positions(&idx[n - 1], t));
                let (hk, wk) = g.spatial_shape(level);
                let (hb, wb) = g.spatial_shape(base);
                gather(s.dtype, &groups, |pos: &[Vec<usize>]| {
                    let (rows, cols) = (&pos[n - 2], &pos[n - 1]);
                    let (tr, tc) = (rows[0] / t * t, cols[0] / t * t);
                    let (r1, c1) = ((tr + t).min(hk), (tc + t).min(wk));
                    let region = Region {
                        entries: pos[0].clone(),
                        axes: pos[1..n - 2].to_vec(),
                        spatial: vec![(tr << d..(r1 << d).min(hb)).collect(), (tc << d..(c1 << d).min(wb)).collect()],
                    };
                    let mut nd = self.level_values(o, &region, base)?;
                    let (mut y0, mut x0) = (tr << d, tc << d);
                    for lv in base + 1..=level {
                        let (h, w) = (nd.shape[n - 2], nd.shape[n - 1]);
                        let mut valid = nd.data.valid(fill);
                        if let Some(m) = g.mask(lv - 1)? {
                            let gw = g.spatial_shape(lv - 1).1;
                            let win: Vec<bool> =
                                (y0..y0 + h).flat_map(|y| (x0..x0 + w).map(move |x| (y, x))).map(|(y, x)| m[y * gw + x]).collect();
                            for (i, ok) in valid.iter_mut().enumerate() {
                                *ok &= win[i % win.len()];
                            }
                        }
                        nd = aggregate_regular(&nd, &valid, o.method, fill, (h.div_ceil(2), w.div_ceil(2)), decimals)?;
                        (y0, x0) = (y0 / 2, x0 / 2);
                    }
                    let mut pick: Vec<Vec<usize>> = pos[..n - 2].iter().map(|p| (0..p.len()).collect()).collect();
                    pick.push(rows.iter().map(|r| r - tr).collect());
                    pick.push(cols.iter().map(|c| c - tc).collect());
                    NdArray::new(pos.iter().map(Vec::len).collect(), nd.data.take(&cross(&nd.shape, &pick)))
                })
            }
            Grid::Irregular(g) => {
                // children of each cell, areas and parents, at the levels built
                let mut children: HashMap<usize, Vec<Vec<u32>>> = HashMap::new();
                let mut parents: HashMap<usize, Vec<i32>> = HashMap::new();
                let mut areas: HashMap<usize, Vec<f64>> = HashMap::new();
                for lv in base + 1..=level {
                    let p = g.parent(lv)?;
                    let mut ch = vec![Vec::new(); g.counts[lv]];
                    for (i, &q) in p.iter().enumerate() {
                        if q >= 0 && (q as usize) < ch.len() {
                            ch[q as usize].push(i as u32);
                        }
                    }
                    children.insert(lv, ch);
                    parents.insert(lv, p);
                    areas.insert(lv - 1, g.area(lv - 1)?);
                }
                let size = ((BLOCK / lead) >> (2 * d)).max(1);
                let mut groups = lead_groups;
                groups.push(group_positions(&idx[n - 1], size));
                gather(s.dtype, &groups, |pos: &[Vec<usize>]| {
                    let mut top = pos[n - 1].clone();
                    top.sort_unstable();
                    top.dedup();
                    let mut lists = vec![top];
                    for lv in (base + 1..=level).rev() {
                        let mut below: Vec<usize> =
                            lists.last().unwrap().iter().flat_map(|&c| children[&lv][c].iter().map(|&x| x as usize)).collect();
                        below.sort_unstable();
                        lists.push(below);
                    }
                    lists.reverse(); // lists[i] holds the cells at level base + i
                    let region = Region { entries: pos[0].clone(), axes: pos[1..n - 1].to_vec(), spatial: vec![lists[0].clone()] };
                    let mut nd = self.level_values(o, &region, base)?;
                    for lv in base + 1..=level {
                        let (cells, up) = (&lists[lv - 1 - base], &lists[lv - base]);
                        let valid = nd.data.valid(fill);
                        let parent: Vec<i64> =
                            cells.iter().map(|&c| up.binary_search(&(parents[&lv][c] as usize)).map_or(-1, |i| i as i64)).collect();
                        let weights: Vec<f64> = cells.iter().map(|&c| areas[&(lv - 1)][c]).collect();
                        nd = aggregate_irregular(&nd, &valid, &parent, &weights, up.len(), o.method, fill, decimals)?;
                    }
                    let top = &lists[d];
                    let mut pick: Vec<Vec<usize>> = pos[..n - 1].iter().map(|p| (0..p.len()).collect()).collect();
                    pick.push(pos[n - 1].iter().map(|c| top.binary_search(c).unwrap()).collect());
                    NdArray::new(pos.iter().map(Vec::len).collect(), nd.data.take(&cross(&nd.shape, &pick)))
                })
            }
            Grid::Subset(_) => Err(err("a cell subset has no overview levels")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widening() {
        use DType::*;
        assert!(widens(Int8, Int16) && widens(UInt8, Int16) && widens(Int32, Float64) && widens(Bool, UInt8));
        assert!(!widens(Int16, Int8) && !widens(Int8, UInt16) && !widens(Int32, Float32) && !widens(Float64, Float32));
        assert!(!widens(UInt16, Int16) && widens(Float32, Float64));
        assert_eq!(cross(&[2, 3], &[vec![1], vec![2, 0]]), vec![5, 3]);
    }
}
