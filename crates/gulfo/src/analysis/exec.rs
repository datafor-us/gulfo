//! Evaluating an analysis (ANALYSIS §9): each node computes a region of its dims from the
//! regions of its inputs that it needs, and reads only those.

use std::collections::HashMap;

use crate::data::{DType, Data, NdArray, SharedOut};
use crate::error::Result;
use crate::grid::Grid;

use super::err;
use super::eval;
use super::plan::{Analysis, AxisSel, CellSel, LeafSrc, NodeOp, OperandMap, Output};
use super::tile::{Gather, Prep, Src, keep_flags};
use super::value::{Arr, Col, V};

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
        let shape = r.shape();
        let col = self.prepare(n, r, level)?.into_col(shape.iter().product())?;
        Ok(V { col, shape })
    }

    /// Prepare node `n` over a region of its dims at `level`, for its values to be computed
    /// tile by tile.
    pub(super) fn prepare(&self, n: usize, r: &Region, level: usize) -> Result<Prep<'_>> {
        let node = &self.nodes[n];
        if level > node.fast {
            return Err(err(format!("{}: level {level} is beyond the {} overview levels of the inputs", node.label, node.fast)));
        }
        Ok(match &node.op {
            NodeOp::Input { ds, array } => {
                let data = ds.read(array, &r.idx(), level)?;
                let mut keep = None;
                if let Grid::Regular(g) = &*node.schema.grid
                    && let Some(m) = g.mask(level)?
                {
                    let w = g.spatial_shape(level).1;
                    let m = &m;
                    keep = keep_flags(r.spatial[0].iter().flat_map(|&y| r.spatial[1].iter().map(move |&x| m[y * w + x])).collect());
                }
                Prep::Stored { data: data.data, fill: node.schema.fill, keep }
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
                let p = self.prepare(*src, &sr, level)?;
                match cells {
                    Some(c) => match keep_flags(cell_flags(&node.schema.grid, c, &r.spatial, level)?) {
                        Some(keep) => Prep::Masked { src: Box::new(p), keep },
                        None => p,
                    },
                    None => p,
                }
            }
            NodeOp::Calc { operands, leaves, prog } => {
                let ndim = node.schema.ndim();
                let n_axes = node.schema.axes.len();
                let mut srcs: Vec<Src> = operands.iter().map(|m| self.operand_src(m, r, n_axes, level)).collect::<Result<_>>()?;
                let mut idx = Vec::with_capacity(leaves.len());
                for l in leaves {
                    let v = match l {
                        LeafSrc::Operand(i) => {
                            idx.push(*i);
                            continue;
                        }
                        LeafSrc::Axis(i) => eval::along(Col::from_column(&node.schema.axes[*i].values)?.take(&r.axes[*i]), 1 + i, ndim),
                        LeafSrc::Catalog(i) => eval::along(Col::from_column(&node.schema.catalog.columns[*i])?.take(&r.entries), 0, ndim),
                        LeafSrc::Cell => {
                            eval::along(Col::new(Arr::Int(r.spatial[0].iter().map(|&c| c as i64).collect()), None), ndim - 1, ndim)
                        }
                    };
                    idx.push(srcs.len());
                    srcs.push(Src::Gather(Gather::broadcast(v, &r.shape())));
                }
                Prep::Calc { srcs, leaves: idx, prog, label: &node.label, shape: r.shape() }
            }
            NodeOp::Cast { src, saturate } => Prep::Cast {
                src: Box::new(self.prepare(*src, r, level)?),
                dtype: node.schema.dtype,
                saturate: *saturate,
                label: &node.label,
            },
            NodeOp::Reduce { .. } => Prep::Whole(super::reduce::eval(self, n, r, level)?.col),
            NodeOp::Project { .. } => match super::project::prepare(self, n, r, level)? {
                Some(s) => Prep::Spread(s),
                None => Prep::Whole(super::project::eval(self, n, r, level)?.col),
            },
        })
    }

    /// A calculation's operand: prepared over the calculation's region when it maps to it
    /// element for element, else evaluated over its own region and broadcast.
    fn operand_src(&self, m: &OperandMap, r: &Region, n_axes: usize, level: usize) -> Result<Src<'_>> {
        let identity = |i: &[usize]| i.iter().enumerate().all(|(a, &b)| a == b);
        let entries: Vec<usize> = r.entries.iter().map(|&e| m.entries[e]).collect();
        let own: Vec<usize> = m.axes.iter().map(|(o, _)| *o).collect();
        if m.axes.len() == n_axes && identity(&own) && dedup(&entries).0.len() == entries.len() {
            let axes: Vec<Vec<usize>> = m.axes.iter().map(|(o, map)| r.axes[*o].iter().map(|&p| map[p]).collect()).collect();
            if axes.iter().all(|a| dedup(a).0.len() == a.len()) {
                return Ok(Src::Full(self.prepare(m.node, &Region { entries, axes, spatial: r.spatial.clone() }, level)?));
            }
        }
        // the operand over its own region (each entry and axis position once), read at
        // each output position
        let (ue, ie) = dedup(&entries);
        let mut sr = Region { entries: ue, axes: Vec::new(), spatial: r.spatial.clone() };
        let mut inv = Vec::new();
        for (o, map) in &m.axes {
            let (u, i) = dedup(&r.axes[*o].iter().map(|&p| map[p]).collect::<Vec<_>>());
            sr.axes.push(u);
            inv.push(i);
        }
        let v = self.eval_node(m.node, &sr, level)?;
        let st = crate::data::strides(&v.shape);
        let scale = |i: &[usize], s: usize| i.iter().map(|&x| x * s).collect::<Vec<_>>();
        let mut offs = vec![scale(&ie, st[0])];
        for (o, ax) in r.axes.iter().enumerate() {
            offs.push(match own.iter().position(|&x| x == o) {
                Some(k) => scale(&inv[k], st[1 + k]),
                None => vec![0; ax.len()],
            });
        }
        for (s, sp) in r.spatial.iter().enumerate() {
            offs.push((0..sp.len()).map(|i| i * st[1 + own.len() + s]).collect());
        }
        Ok(Src::Gather(Gather::new(v.col, offs)))
    }

    /// Output `o` evaluated at `level` over the cross product of per-dim positions, block by
    /// block (§9.1).
    pub(super) fn eval_positions(&self, o: &Output, idx: &[Vec<usize>], level: usize) -> Result<NdArray> {
        let s = &self.nodes[o.node].schema;
        let blk = block_shape(&s.chunks, &s.shape(level), 1 + s.axes.len());
        let groups: Vec<Vec<(Vec<usize>, Vec<usize>)>> = idx.iter().zip(&blk).map(|(p, &b)| group_positions(p, b)).collect();
        gather_into(s.dtype, &groups, |pos: &[Vec<usize>], sink: &Sink| {
            self.level_into(o, &Region::from_idx(pos, s.axes.len()), level, sink)
        })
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

/// Where a block's values go: the output positions of its region (the cross product of
/// `at`), shared with the other blocks' workers.
pub(super) struct Sink<'a, 'b> {
    out: &'a SharedOut<'b>,
    shape: Vec<usize>,
    at: Vec<Vec<usize>>,
}

impl Sink<'_, '_> {
    /// Write elements `start..` (in row-major order) of the block's region.
    pub(super) fn write(&self, start: usize, data: &Data) -> Result<()> {
        // SAFETY: a block alone writes its places `at` (see `gather_into`)
        unsafe { self.out.write_run(data, &self.shape, start, &self.at) }.map_err(|_| err("block dtype differs"))
    }
}

/// The cross product of positions in `groups` (per dim: each group's positions and their
/// places in the result), computed one group combination at a time by `f` on the workers.
pub(super) fn gather(
    dtype: DType,
    groups: &[Vec<(Vec<usize>, Vec<usize>)>],
    f: impl Fn(&[Vec<usize>]) -> Result<NdArray> + Sync,
) -> Result<NdArray> {
    if groups.iter().all(|g| g.len() == 1) {
        let pos: Vec<Vec<usize>> = groups.iter().map(|g| g[0].0.clone()).collect();
        return f(&pos);
    }
    gather_into(dtype, groups, |pos, sink| sink.write(0, &f(pos)?.data))
}

/// As [`gather`], with `f` writing each group combination's values to its [`Sink`].
pub(super) fn gather_into(
    dtype: DType,
    groups: &[Vec<(Vec<usize>, Vec<usize>)>],
    f: impl Fn(&[Vec<usize>], &Sink) -> Result<()> + Sync,
) -> Result<NdArray> {
    let out_shape: Vec<usize> = groups.iter().map(|g| g.iter().map(|x| x.0.len()).sum()).collect();
    let n_blocks: usize = groups.iter().map(Vec::len).product();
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
    // each block writes its values into `out` on its worker: blocks' places in `out` are
    // disjoint, as each group of a dim has its own places
    let shared = SharedOut::new(&out_shape, out.data.as_mut());
    let run = |k: usize| -> Result<()> {
        let (pos, at) = block(k);
        f(&pos, &Sink { out: &shared, shape: pos.iter().map(Vec::len).collect(), at })
    };
    if n_blocks == 1 {
        run(0)?;
    } else {
        crate::pool::ordered(
            crate::pool::lanes(crate::pool::default_workers(), None, 0),
            run,
            |()| Ok(()),
            |push| (0..n_blocks).try_for_each(push),
        )?;
    }
    drop(shared);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedups() {
        assert_eq!(dedup(&[3, 1, 3, 2]), (vec![3, 1, 2], vec![0, 1, 0, 2]));
    }
}
