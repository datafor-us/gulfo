//! Evaluating an analysis (ANALYSIS §9): each node computes a region of its dims from the
//! regions of its inputs that it needs, and reads only those.

use std::collections::HashMap;

use crate::data::{DType, Data, NdArray, SharedOut};
use crate::error::Result;
use crate::grid::Grid;

use super::err;
use super::eval;
use super::plan::{Analysis, AxisSel, CellSel, LeafSrc, NodeOp, OperandMap, Output};
use super::value::{Arr, Col, ColBuf, V};

/// Positions along each dim of a node: entries, axes, spatial dims.
#[derive(Clone, Debug)]
pub struct Region {
    pub entries: Vec<usize>,
    pub axes: Vec<Vec<usize>>,
    pub spatial: Vec<Vec<usize>>,
}

impl Region {
    fn from_idx(idx: &[Vec<usize>], n_axes: usize) -> Region {
        Region { entries: idx[0].clone(), axes: idx[1..1 + n_axes].to_vec(), spatial: idx[1 + n_axes..].to_vec() }
    }

    fn idx(&self) -> Vec<Vec<usize>> {
        let mut v = vec![self.entries.clone()];
        v.extend(self.axes.iter().cloned());
        v.extend(self.spatial.iter().cloned());
        v
    }

    pub(super) fn shape(&self) -> Vec<usize> {
        self.idx().iter().map(Vec::len).collect()
    }
}

/// Distinct values in order of first appearance, and each value's index among them.
pub(super) fn dedup(v: &[usize]) -> (Vec<usize>, Vec<usize>) {
    let mut seen: HashMap<usize, usize> = HashMap::new();
    let mut uniq = Vec::new();
    let inv = v
        .iter()
        .map(|&x| {
            *seen.entry(x).or_insert_with(|| {
                uniq.push(x);
                uniq.len() - 1
            })
        })
        .collect();
    (uniq, inv)
}

/// Gather `idx` along dim `dim` of a value.
fn take_dim(v: V, dim: usize, idx: &[usize]) -> V {
    let outer: usize = v.shape[..dim].iter().product();
    let n = v.shape[dim];
    let inner: usize = v.shape[dim + 1..].iter().product();
    let mut flat = Vec::with_capacity(outer * idx.len() * inner);
    for o in 0..outer {
        for &i in idx {
            let base = (o * n + i) * inner;
            flat.extend(base..base + inner);
        }
    }
    let mut shape = v.shape.clone();
    shape[dim] = idx.len();
    V { col: v.col.take(&flat), shape }
}

/// Reorder dims: output dim `k` is input dim `perm[k]`.
fn transpose(v: V, perm: &[usize]) -> V {
    if perm.iter().enumerate().all(|(k, &p)| k == p) {
        return v;
    }
    let shape: Vec<usize> = perm.iter().map(|&p| v.shape[p]).collect();
    let mut strides = vec![1; v.shape.len()];
    for d in (0..v.shape.len().saturating_sub(1)).rev() {
        strides[d] = strides[d + 1] * v.shape[d + 1];
    }
    let n: usize = shape.iter().product();
    let mut idx = Vec::with_capacity(n);
    let mut pos = vec![0usize; shape.len()];
    for _ in 0..n {
        idx.push(pos.iter().zip(perm).map(|(&i, &p)| i * strides[p]).sum());
        for d in (0..shape.len()).rev() {
            pos[d] += 1;
            if pos[d] < shape[d] {
                break;
            }
            pos[d] = 0;
        }
    }
    V { col: v.col.take(&idx), shape }
}

/// Mark elements invalid where `keep` (one flag per spatial position) is false.
pub(super) fn mask_spatial(mut v: V, keep: &[bool]) -> V {
    let ns = keep.len();
    if keep.iter().all(|&k| k) {
        return v;
    }
    let mut valid = match v.col.valid.take() {
        Some(x) => x,
        None => v.col.validity(),
    };
    for row in valid.chunks_mut(ns) {
        for (ok, &k) in row.iter_mut().zip(keep) {
            *ok &= k;
        }
    }
    v.col = Col::new(v.col.arr, Some(valid));
    v
}

/// Flags for the spatial positions of a region: whether each is selected.
fn cell_flags(grid: &Grid, sel: &CellSel, spatial: &[Vec<usize>], level: usize) -> Result<Vec<bool>> {
    match (grid, sel) {
        (Grid::Regular(g), CellSel::Windows(ws)) => {
            let k = 1u64 << level;
            let ws: Vec<[[u64; 2]; 2]> =
                ws.iter().map(|w| [[w[0][0] / k, w[0][1].div_ceil(k)], [w[1][0] / k, w[1][1].div_ceil(k)]]).collect();
            let _ = g;
            Ok(spatial[0]
                .iter()
                .flat_map(|&r| spatial[1].iter().map(move |&c| (r as u64, c as u64)))
                .map(|(r, c)| ws.iter().any(|w| r >= w[0][0] && r < w[0][1] && c >= w[1][0] && c < w[1][1]))
                .collect())
        }
        (Grid::Regular(g), CellSel::Bbox(b)) => {
            let [a, _, c, _, e, f] = g.level_transform(level);
            let (h, w) = g.spatial_shape(level);
            // columns and rows whose pixels intersect the box (north-up grids)
            let x = |col: usize| (c + a * col as f64, c + a * (col + 1) as f64);
            let y = |row: usize| (f + e * row as f64, f + e * (row + 1) as f64);
            let hits = |(p, q): (f64, f64), lo: f64, hi: f64| p.min(q) <= hi && p.max(q) >= lo;
            let cols: Vec<bool> = (0..w).map(|i| hits(x(i), b[0], b[2])).collect();
            let rows: Vec<bool> = (0..h).map(|i| hits(y(i), b[1], b[3])).collect();
            Ok(spatial[0].iter().flat_map(|&r| spatial[1].iter().map(move |&cc| (r, cc))).map(|(r, cc)| rows[r] && cols[cc]).collect())
        }
        (Grid::Irregular(g), CellSel::Bbox(b)) => {
            let mut sel = vec![false; g.counts[level]];
            for i in g.cells_in_bbox(level, *b)? {
                sel[i] = true;
            }
            Ok(spatial[0].iter().map(|&i| sel[i]).collect())
        }
        (Grid::Irregular(g), CellSel::Cells(cells)) => {
            let mut sel = vec![false; g.counts[0]];
            for &i in cells {
                sel[i] = true;
            }
            for lv in 1..=level {
                let parent = g.parent(lv)?;
                let mut up = vec![false; g.counts[lv]];
                for (i, &p) in parent.iter().enumerate() {
                    if sel[i] && p >= 0 {
                        up[p as usize] = true;
                    }
                }
                sel = up;
            }
            Ok(spatial[0].iter().map(|&i| sel[i]).collect())
        }
        _ => Err(err("this cell selection doesn't apply to the grid")),
    }
}

/// Output elements a block holds at most, unless one chunk is larger.
pub(super) const BLOCK: usize = 1 << 20;

/// The block shape: the chunk shape (within the array's shape), grown along entries and axes
/// (the first `n_lead` dims) to at most `BLOCK` elements.
fn block_shape(chunks: &[usize], shape: &[usize], n_lead: usize) -> Vec<usize> {
    let mut b: Vec<usize> = chunks.iter().zip(shape).map(|(&c, &n)| c.clamp(1, n.max(1))).collect();
    for d in 0..n_lead {
        while b[d] < shape[d] && b.iter().product::<usize>() * 2 <= BLOCK {
            b[d] = (b[d] * 2).min(shape[d]);
        }
    }
    b
}

/// Positions grouped by the block of `size` they fall in, in order of first appearance:
/// each group's positions and their places in the request.
pub(super) fn group_positions(pos: &[usize], size: usize) -> Vec<(Vec<usize>, Vec<usize>)> {
    let mut index: HashMap<usize, usize> = HashMap::new();
    let mut groups: Vec<(Vec<usize>, Vec<usize>)> = Vec::new();
    for (k, &p) in pos.iter().enumerate() {
        let g = *index.entry(p / size).or_insert_with(|| {
            groups.push((Vec::new(), Vec::new()));
            groups.len() - 1
        });
        groups[g].0.push(p);
        groups[g].1.push(k);
    }
    groups
}

impl Analysis {
    /// Evaluate node `n` over a region of its dims at `level`.
    pub fn eval_node(&self, n: usize, r: &Region, level: usize) -> Result<V> {
        let node = &self.nodes[n];
        if level > node.fast {
            return Err(err(format!("{}: level {level} is beyond the {} overview levels of the inputs", node.label, node.fast)));
        }
        match &node.op {
            NodeOp::Input { ds, array } => {
                let data = ds.read(array, &r.idx(), level)?;
                let col = Col::from_data(&data.data, node.schema.fill)?;
                let mut v = V { col, shape: r.shape() };
                if let Grid::Regular(g) = &*node.schema.grid
                    && let Some(m) = g.mask(level)?
                {
                    let w = g.spatial_shape(level).1;
                    let m = &m;
                    let keep: Vec<bool> = r.spatial[0].iter().flat_map(|&y| r.spatial[1].iter().map(move |&x| m[y * w + x])).collect();
                    v = mask_spatial(v, &keep);
                }
                Ok(v)
            }
            NodeOp::Select { src, entries, axes, cells } => {
                let mut sr =
                    Region { entries: r.entries.iter().map(|&e| entries[e]).collect(), axes: Vec::new(), spatial: r.spatial.clone() };
                let mut j = 0;
                for a in axes {
                    match a {
                        AxisSel::Keep(p) => {
                            sr.axes.push(r.axes[j].iter().map(|&i| p[i]).collect());
                            j += 1;
                        }
                        AxisSel::Drop(p) => sr.axes.push(vec![*p]),
                    }
                }
                let mut v = self.eval_node(*src, &sr, level)?;
                v.shape = r.shape();
                if let Some(c) = cells {
                    let keep = cell_flags(&node.schema.grid, c, &r.spatial, level)?;
                    v = mask_spatial(v, &keep);
                }
                Ok(v)
            }
            NodeOp::Calc { operands, leaves, prog } => {
                let ndim = node.schema.ndim();
                let n_axes = node.schema.axes.len();
                let mut vals: Vec<V> = operands.iter().map(|m| self.operand(m, r, n_axes, level)).collect::<Result<_>>()?;
                // an operand moves to its last leaf, and is copied only for the ones before
                let mut uses = vec![0usize; vals.len()];
                for l in leaves {
                    if let LeafSrc::Operand(i) = l {
                        uses[*i] += 1;
                    }
                }
                let mut ls = Vec::with_capacity(leaves.len());
                for l in leaves {
                    ls.push(match l {
                        LeafSrc::Operand(i) => {
                            uses[*i] -= 1;
                            if uses[*i] == 0 {
                                std::mem::replace(&mut vals[*i], V { col: Col::new(Arr::Null(0), None), shape: vec![] })
                            } else {
                                vals[*i].clone()
                            }
                        }
                        LeafSrc::Axis(i) => {
                            let col = Col::from_column(&node.schema.axes[*i].values)?.take(&r.axes[*i]);
                            eval::along(col, 1 + i, ndim)
                        }
                        LeafSrc::Catalog(i) => {
                            let col = Col::from_column(&node.schema.catalog.columns[*i])?.take(&r.entries);
                            eval::along(col, 0, ndim)
                        }
                        LeafSrc::Cell => {
                            let col = Col::new(Arr::Int(r.spatial[0].iter().map(|&c| c as i64).collect()), None);
                            eval::along(col, ndim - 1, ndim)
                        }
                    });
                }
                let shape = r.shape();
                let col = calc(prog, ls, ndim, &shape).map_err(|e| err(format!("{}: {e}", node.label)))?;
                Ok(V { col, shape })
            }
            NodeOp::Cast { src, saturate } => {
                let v = self.eval_node(*src, r, level)?;
                let col = eval::cast_col(&v.col, node.schema.dtype, *saturate).map_err(|e| err(format!("{}: {e}", node.label)))?;
                Ok(V { col, shape: v.shape })
            }
            NodeOp::Reduce { .. } => super::reduce::eval(self, n, r, level),
            NodeOp::Project { .. } => super::project::eval(self, n, r),
        }
    }

    /// An operand's values over the output region, laid out in the output's dims (length 1
    /// along output axes it doesn't have).
    fn operand(&self, m: &OperandMap, r: &Region, n_axes: usize, level: usize) -> Result<V> {
        let (ue, ie) = dedup(&r.entries.iter().map(|&e| m.entries[e]).collect::<Vec<_>>());
        let mut sr = Region { entries: ue, axes: Vec::new(), spatial: r.spatial.clone() };
        let mut inv = Vec::new();
        for (o, map) in &m.axes {
            let (u, i) = dedup(&r.axes[*o].iter().map(|&p| map[p]).collect::<Vec<_>>());
            sr.axes.push(u);
            inv.push(i);
        }
        let mut v = self.eval_node(m.node, &sr, level)?;
        // repeat entries and positions that several output elements share
        // (one distinct position stays length 1 and broadcasts)
        let identity = |i: &[usize]| i.iter().enumerate().all(|(a, &b)| a == b);
        if sr.entries.len() > 1 && !identity(&ie) {
            v = take_dim(v, 0, &ie);
        }
        for (k, i) in inv.iter().enumerate() {
            if sr.axes[k].len() > 1 && !identity(i) {
                v = take_dim(v, 1 + k, i);
            }
        }
        // order the operand's axes as the output's, then add length-1 dims for the others
        let own: Vec<usize> = m.axes.iter().map(|(o, _)| *o).collect();
        let mut order: Vec<usize> = (0..own.len()).collect();
        order.sort_by_key(|&k| own[k]);
        let ns = r.spatial.len();
        let mut perm = vec![0];
        perm.extend(order.iter().map(|&k| 1 + k));
        perm.extend((0..ns).map(|s| 1 + own.len() + s));
        v = transpose(v, &perm);
        let mut shape = vec![v.shape[0]];
        for o in 0..n_axes {
            shape.push(match own.iter().position(|&x| x == o) {
                Some(k) => v.shape[1 + order.iter().position(|&q| q == k).unwrap()],
                None => 1,
            });
        }
        shape.extend_from_slice(&v.shape[1 + own.len()..]);
        v.shape = shape;
        Ok(v)
    }

    /// Output `o` evaluated at `level` over the cross product of per-dim positions, block by
    /// block (§9.1).
    pub(super) fn eval_positions(&self, o: &Output, idx: &[Vec<usize>], level: usize) -> Result<NdArray> {
        let s = &self.nodes[o.node].schema;
        let blk = block_shape(&s.chunks, &s.shape(level), 1 + s.axes.len());
        let groups: Vec<Vec<(Vec<usize>, Vec<usize>)>> = idx.iter().zip(&blk).map(|(p, &b)| group_positions(p, b)).collect();
        gather(s.dtype, &groups, |pos: &[Vec<usize>]| self.level_values(o, &Region::from_idx(pos, s.axes.len()), level))
    }

    /// Read the cross product of per-dim positions of an output, exactly (ANALYSIS §10),
    /// with missing values as its fill value.
    pub fn read_positions(&self, name: &str, idx: &[Vec<usize>], level: usize) -> Result<NdArray> {
        self.read_with(name, idx, level, super::levels::Prefer::Exact)
    }

    /// Read a whole level of an output.
    pub fn read(&self, name: &str, level: usize) -> Result<NdArray> {
        let s = self.schema(name)?;
        let idx: Vec<Vec<usize>> = s.shape(level).iter().map(|&n| (0..n).collect()).collect();
        self.read_positions(name, &idx, level)
    }
}

/// The cross product of positions in `groups` (per dim: each group's positions and their
/// places in the result), computed one group combination at a time by `f` on the workers.
pub(super) fn gather(
    dtype: DType,
    groups: &[Vec<(Vec<usize>, Vec<usize>)>],
    f: impl Fn(&[Vec<usize>]) -> Result<NdArray> + Sync,
) -> Result<NdArray> {
    let out_shape: Vec<usize> = groups.iter().map(|g| g.iter().map(|x| x.0.len()).sum()).collect();
    let n_blocks: usize = groups.iter().map(Vec::len).product();
    if n_blocks == 1 {
        let pos: Vec<Vec<usize>> = groups.iter().map(|g| g[0].0.clone()).collect();
        return f(&pos);
    }
    let n_out: usize = out_shape.iter().product();
    let mut out = NdArray::new(out_shape.clone(), Data::zeroed(dtype, n_out))?;
    if n_blocks == 0 {
        return Ok(out);
    }
    let block = |k: usize| -> (Vec<Vec<usize>>, Vec<Vec<usize>>) {
        let (mut pos, mut at) = (Vec::new(), Vec::new());
        let mut rest = k;
        let mut picks = vec![0; groups.len()];
        for d in (0..groups.len()).rev() {
            picks[d] = rest % groups[d].len();
            rest /= groups[d].len();
        }
        for (d, &g) in picks.iter().enumerate() {
            pos.push(groups[d][g].0.clone());
            at.push(groups[d][g].1.clone());
        }
        (pos, at)
    };
    // each block is copied into `out` on its worker: blocks' places in `out` are disjoint, as
    // each group of a dim has its own places
    let shared = SharedOut::new(&out_shape, out.data.as_mut());
    crate::pool::ordered(
        crate::pool::lanes(crate::pool::default_workers(), None, 0),
        |k: usize| -> Result<()> {
            let (pos, at) = block(k);
            let b = f(&pos)?;
            let spos: Vec<Vec<usize>> = b.shape.iter().map(|&n| (0..n).collect()).collect();
            // SAFETY: block `k` alone writes places `at`
            unsafe { shared.scatter(&b, &spos, &at) }.map_err(|_| err("block dtype differs"))
        },
        |()| Ok(()),
        |push| (0..n_blocks).try_for_each(push),
    )?;
    drop(shared);
    Ok(out)
}

/// Elements per tile of a calculation: its temporaries stay in a core's cache.
const TILE: usize = 1 << 14;

/// A calculation's values over `shape`. When every leaf is full size or one element, it runs
/// tile by tile, so each operation reads and writes cache rather than memory.
fn calc(prog: &eval::Program, mut ls: Vec<V>, ndim: usize, shape: &[usize]) -> Result<Col> {
    if let (true, eval::Node::Leaf(i)) = (prog.lets.is_empty(), &prog.body.node) {
        return Ok(eval::materialize(ls.swap_remove(*i), shape));
    }
    let n: usize = shape.iter().product();
    let full = |v: &V| v.shape == shape && v.col.len() == n;
    let whole = |ls: &[V]| Ok(eval::materialize(eval::eval(prog, ls, ndim)?, shape));
    if n <= TILE || !ls.iter().all(|v| full(v) || v.col.len() == 1) || !ls.iter().any(full) {
        return whole(&ls);
    }
    let mut out: Option<ColBuf> = None;
    let mut tshape = vec![1; ndim];
    for s in (0..n).step_by(TILE) {
        let e = (s + TILE).min(n);
        tshape[ndim - 1] = e - s;
        let tl: Vec<V> = ls
            .iter()
            .map(|v| match full(v) {
                true => V { col: v.col.slice(s..e), shape: tshape.clone() },
                false => v.clone(),
            })
            .collect();
        let t = eval::materialize(eval::eval(prog, &tl, ndim)?, &tshape);
        // tiles of different types (one all missing, say): the whole region at once
        if !out.get_or_insert_with(|| ColBuf::new(&t.arr, n)).push(&t) {
            return whole(&ls);
        }
    }
    Ok(out.expect("n > TILE").finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reshaping() {
        let v = V { col: Col::new(Arr::Int((0..6).collect()), None), shape: vec![2, 3] };
        let t = transpose(v.clone(), &[1, 0]);
        assert_eq!(t.shape, vec![3, 2]);
        assert!(matches!(t.col.arr, Arr::Int(ref x) if x == &[0, 3, 1, 4, 2, 5]));
        let g = take_dim(v, 1, &[2, 2, 0]);
        assert!(matches!(g.col.arr, Arr::Int(ref x) if x == &[2, 2, 0, 5, 5, 3]));
        assert_eq!(dedup(&[3, 1, 3, 2]), (vec![3, 1, 2], vec![0, 1, 0, 2]));
    }

    /// Leaves `x` (float), `y` (int) and `k` (one float).
    struct Xy;

    impl eval::Scope for Xy {
        fn name(&mut self, name: &str) -> Result<Option<eval::Leaf>> {
            use crate::analysis::value::Ty;
            Ok(["x", "y", "k"]
                .iter()
                .position(|n| *n == name)
                .map(|index| eval::Leaf { index, ty: [Ty::Float, Ty::Int, Ty::Float][index] }))
        }
        fn dotted(&mut self, _: &str, _: &str) -> Result<Option<eval::Leaf>> {
            Ok(None)
        }
        fn param(&self, _: &[String]) -> Result<crate::analysis::expr::Lit> {
            Err(err("no parameters"))
        }
    }

    #[test]
    fn tiles_match_the_whole() {
        let shape = [3, TILE + 7];
        let n = shape[0] * shape[1];
        // some missing, and a stretch longer than a tile where x is missing
        let x: Vec<f64> =
            (0..n).map(|i| if (TILE..2 * TILE + 3).contains(&i) || i % 7 == 0 { f64::NAN } else { (i % 13) as f64 / 4.0 }).collect();
        let xv: Vec<bool> = x.iter().map(|v| !v.is_nan()).collect();
        let y: Vec<i64> = (0..n as i64).map(|i| i % 5 - 2).collect();
        let yv: Vec<bool> = (0..n).map(|i| i % 11 != 0).collect();
        let ls = vec![
            V { col: Col::new(Arr::Float(x), Some(xv)), shape: shape.to_vec() },
            V { col: Col::new(Arr::Int(y), Some(yv)), shape: shape.to_vec() },
            V { col: Col::new(Arr::Float(vec![1.5]), None), shape: vec![1, 1] },
        ];
        for src in ["x", "where(x > k, x * 2, y)", "x > 1", "coalesce(x, y)", "where(x > 1, 1, 0)", "y / 0", "x + y * k", "where(y > 0, x)"]
        {
            let p = eval::bind(&[], src, &mut Xy).unwrap();
            let whole = eval::materialize(eval::eval(&p, &ls, 2).unwrap(), &shape);
            let tiled = calc(&p, ls.clone(), 2, &shape).unwrap();
            assert_eq!(tiled.arr.len(), n, "{src}");
            assert_eq!(tiled.validity(), whole.validity(), "{src}");
            let valid = whole.validity();
            let pick = |c: &Col| -> Vec<Option<String>> { (0..n).map(|i| valid[i].then(|| format!("{:?}", c.arr.take(&[i])))).collect() };
            assert_eq!(pick(&tiled), pick(&whole), "{src}");
        }
    }
}
