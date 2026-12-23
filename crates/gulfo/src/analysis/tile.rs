//! Evaluating a block tile by tile (ANALYSIS §9.1). A node is first *prepared* for a block's
//! region: inputs are read and decoded, reductions and projections computed (a broadcast
//! keeps one value per zone and spreads it onto each tile). Its values are
//! then produced a tile (a run of a few thousand elements in row-major order) at a time, each
//! from its sources' tiles, so the intermediate values of a calculation stay in a core's
//! cache instead of crossing memory once per operation.

use std::ops::Range;

use crate::data::{DType, Data, Scalar};
use crate::error::Result;

use super::err;
use super::eval::{self, Program};
use super::value::{Col, ColBuf, V};

/// Elements per tile: a tile's temporaries stay in a core's cache.
pub(super) const TILE: usize = 1 << 14;

/// A node prepared over a region, its values computed a tile at a time.
pub(super) enum Prep<'a> {
    /// Decoded stored values, converted a tile at a time; `keep` holds a flag per spatial
    /// position, false where the grid mask leaves the cell out.
    Stored {
        data: Data,
        fill: Option<Scalar>,
        keep: Option<Vec<bool>>,
    },
    /// Values computed for the whole region.
    Whole(Col),
    /// A broadcast, spread from its zones a tile at a time.
    Spread(super::project::Spread),
    /// The source's values, missing where `keep` (a flag per spatial position) is false.
    Masked {
        src: Box<Prep<'a>>,
        keep: Vec<bool>,
    },
    Cast {
        src: Box<Prep<'a>>,
        dtype: DType,
        saturate: bool,
        label: &'a str,
    },
    /// A program on its leaves; `leaves[k]` is the source of the program's leaf `k`.
    Calc {
        srcs: Vec<Src<'a>>,
        leaves: Vec<usize>,
        prog: &'a Program,
        label: &'a str,
        shape: Vec<usize>,
    },
}

/// A source of a calculation's leaves.
pub(super) enum Src<'a> {
    /// Over the calculation's region, element for element.
    Full(Prep<'a>),
    /// Gathered from values over another region.
    Gather(Gather),
}

/// Values over one region read at the positions of another: the element at position
/// `(p0, p1, ...)` of the region is element `offs[0][p0] + offs[1][p1] + ...` of `col`.
pub(super) struct Gather {
    col: Col,
    offs: Vec<Vec<usize>>,
    /// Whether that is element for element.
    plain: bool,
}

impl Gather {
    pub(super) fn new(col: Col, offs: Vec<Vec<usize>>) -> Gather {
        let shape: Vec<usize> = offs.iter().map(Vec::len).collect();
        let st = crate::data::strides(&shape);
        let plain = col.len() == shape.iter().product::<usize>()
            && offs.iter().zip(&st).all(|(o, &s)| o.iter().enumerate().all(|(i, &x)| x == i * s));
        Gather { col, offs, plain }
    }

    /// A value broadcast to `to` (which every dim of length > 1 matches).
    pub(super) fn broadcast(v: V, to: &[usize]) -> Gather {
        let st = crate::data::strides(&v.shape);
        let offs = to.iter().enumerate().map(|(d, &n)| (0..n).map(|i| if v.shape[d] == 1 { 0 } else { i * st[d] }).collect()).collect();
        Gather::new(v.col, offs)
    }

    /// Elements `r` of the region, in row-major order.
    fn range(&self, r: Range<usize>) -> Col {
        if self.col.len() == 1 {
            return self.col.clone();
        }
        if self.plain {
            return self.col.slice(r);
        }
        let nd = self.offs.len();
        let last = &self.offs[nd - 1];
        let w = last.len();
        let mut pos = vec![0usize; nd];
        let mut rest = r.start;
        for d in (0..nd).rev() {
            pos[d] = rest % self.offs[d].len();
            rest /= self.offs[d].len();
        }
        let mut idx = Vec::with_capacity(r.len());
        let mut left = r.len();
        while left > 0 {
            let base: usize = (0..nd - 1).map(|d| self.offs[d][pos[d]]).sum();
            let n = (w - pos[nd - 1]).min(left);
            idx.extend(last[pos[nd - 1]..pos[nd - 1] + n].iter().map(|&o| base + o));
            left -= n;
            // the next row
            pos[nd - 1] = 0;
            for d in (0..nd - 1).rev() {
                pos[d] += 1;
                if pos[d] < self.offs[d].len() {
                    break;
                }
                pos[d] = 0;
            }
        }
        self.col.take(&idx)
    }
}

/// Mark elements `s..` of a region invalid where `keep` (a flag per spatial position) is false.
pub(super) fn mask(mut c: Col, keep: &[bool], s: usize) -> Col {
    let ns = keep.len();
    let mut valid = c.valid.take().unwrap_or_else(|| vec![true; c.len()]);
    let mut j = s % ns;
    for ok in &mut valid {
        *ok &= keep[j];
        j += 1;
        if j == ns {
            j = 0;
        }
    }
    Col::new(c.arr, Some(valid))
}

/// Flags for spatial positions, or None when all are kept.
pub(super) fn keep_flags(keep: Vec<bool>) -> Option<Vec<bool>> {
    keep.iter().any(|&k| !k).then_some(keep)
}

impl Prep<'_> {
    /// Values of elements `r` of the region.
    pub(super) fn tile(&self, r: Range<usize>) -> Result<Col> {
        match self {
            Prep::Stored { data, fill, keep } => {
                let s = r.start;
                let c = Col::from_data_range(data, r, *fill)?;
                Ok(match keep {
                    Some(k) => mask(c, k, s),
                    None => c,
                })
            }
            Prep::Whole(c) => Ok(c.slice(r)),
            Prep::Spread(s) => Ok(s.range(r)),
            Prep::Masked { src, keep } => {
                let s = r.start;
                Ok(mask(src.tile(r)?, keep, s))
            }
            Prep::Cast { src, dtype, saturate, label } => {
                eval::cast_col(&src.tile(r)?, *dtype, *saturate).map_err(|e| err(format!("{label}: {e}")))
            }
            Prep::Calc { srcs, leaves, prog, label, shape } => {
                let ndim = shape.len();
                let mut tshape = vec![1; ndim];
                tshape[ndim - 1] = r.len();
                // each source's tile once; a source moves to its last leaf
                let mut uses = vec![0usize; srcs.len()];
                for &l in leaves {
                    uses[l] += 1;
                }
                let mut tiles: Vec<Option<V>> = Vec::with_capacity(srcs.len());
                for (s, &u) in srcs.iter().zip(&uses) {
                    tiles.push(match (u, s) {
                        (0, _) => None,
                        (_, Src::Full(p)) => Some(V { col: p.tile(r.clone())?, shape: tshape.clone() }),
                        (_, Src::Gather(g)) => {
                            let col = g.range(r.clone());
                            let sh = if col.len() == 1 { vec![1; ndim] } else { tshape.clone() };
                            Some(V { col, shape: sh })
                        }
                    });
                }
                let ls: Vec<V> = leaves
                    .iter()
                    .map(|&l| {
                        uses[l] -= 1;
                        match uses[l] {
                            0 => tiles[l].take().expect("a source's tile"),
                            _ => tiles[l].clone().expect("a source's tile"),
                        }
                    })
                    .collect();
                let v = eval::eval(prog, &ls, ndim).map_err(|e| err(format!("{label}: {e}")))?;
                Ok(eval::materialize(v, &tshape))
            }
        }
    }

    /// Values of the whole region, of `n` elements, computed tile by tile.
    pub(super) fn into_col(self, n: usize) -> Result<Col> {
        if let Prep::Whole(c) = self {
            return Ok(c);
        }
        if n <= TILE {
            return self.tile(0..n);
        }
        let mut out: Option<ColBuf> = None;
        for s in (0..n).step_by(TILE) {
            let t = self.tile(s..(s + TILE).min(n))?;
            // tiles of different types (one all missing, say): the whole region at once
            if !out.get_or_insert_with(|| ColBuf::new(&t.arr, n)).push(&t) {
                return self.tile(0..n);
            }
        }
        Ok(out.expect("n > TILE").finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::expr::Lit;
    use crate::analysis::value::{Arr, Ty};
    use std::sync::Arc;

    /// Leaves `x` (float), `y` (int), `k` (one float), `s` (string), `d` (date), `b` (bool).
    struct Xy;

    const NAMES: [&str; 6] = ["x", "y", "k", "s", "d", "b"];

    impl eval::Scope for Xy {
        fn name(&mut self, name: &str) -> Result<Option<eval::Leaf>> {
            let tys = [Ty::Float, Ty::Int, Ty::Float, Ty::Str, Ty::Date, Ty::Bool];
            Ok(NAMES.iter().position(|n| *n == name).map(|index| eval::Leaf { index, ty: tys[index] }))
        }
        fn dotted(&mut self, _: &str, _: &str) -> Result<Option<eval::Leaf>> {
            Ok(None)
        }
        fn param(&self, _: &[String]) -> Result<Lit> {
            Err(err("no parameters"))
        }
    }

    /// The leaves over `shape`: some missing, x missing over a stretch longer than a tile, and
    /// y with no flags when `flagless`.
    fn leaves(shape: &[usize], flagless: bool) -> Vec<V> {
        let n: usize = shape.iter().product();
        let x: Vec<f64> =
            (0..n).map(|i| if (TILE..2 * TILE + 3).contains(&i) || i % 7 == 0 { f64::NAN } else { (i % 13) as f64 / 4.0 }).collect();
        let xv: Vec<bool> = x.iter().map(|v| !v.is_nan()).collect();
        let y: Vec<i64> = (0..n as i64).map(|i| i % 5 - 2).collect();
        let yv = (!flagless).then(|| (0..n).map(|i| i % 11 != 0).collect());
        let s: Vec<Arc<str>> = (0..n).map(|i| Arc::from(["a", "bb", "c"][i % 3])).collect();
        let full = |col: Col| V { col, shape: shape.to_vec() };
        // per row (dim 0) only: broadcast along the rest
        let mut dshape = vec![1; shape.len()];
        dshape[0] = shape[0];
        vec![
            full(Col::new(Arr::Float(x), Some(xv))),
            full(Col::new(Arr::Int(y), yv)),
            V::scalar(Col::new(Arr::Float(vec![1.5]), None), shape.len()),
            full(Col::new(Arr::Str(s), None)),
            V { col: Col::new(Arr::Date((0..shape[0] as i32).map(|i| 19000 + i).collect()), None), shape: dshape },
            full(Col::new(Arr::Bool((0..n).map(|i| i % 3 == 0).collect()), Some((0..n).map(|i| i % 4 != 0).collect()))),
        ]
    }

    fn prep<'a>(p: &'a Program, ls: &[V], shape: &[usize]) -> Prep<'a> {
        let srcs = ls
            .iter()
            .map(
                |v| if v.shape == shape { Src::Full(Prep::Whole(v.col.clone())) } else { Src::Gather(Gather::broadcast(v.clone(), shape)) },
            )
            .collect();
        Prep::Calc { srcs, leaves: (0..ls.len()).collect(), prog: p, label: "t", shape: shape.to_vec() }
    }

    fn same(a: &Col, b: &Col, what: &str) {
        let n = b.len();
        assert_eq!(a.len(), n, "{what}");
        assert_eq!(a.validity(), b.validity(), "{what}");
        let valid = b.validity();
        let pick = |c: &Col| -> Vec<Option<String>> { (0..n).map(|i| valid[i].then(|| format!("{:?}", c.arr.take(&[i])))).collect() };
        assert_eq!(pick(a), pick(b), "{what}");
    }

    #[test]
    fn tiles_match_the_whole() {
        for shape in [vec![3, TILE + 7], vec![2, 3, 5], vec![5, 2, TILE / 3]] {
            for flagless in [false, true] {
                let ls = leaves(&shape, flagless);
                for src in [
                    "x",
                    "k",
                    "where(x > k, x * 2, y)",
                    "x > 1",
                    "coalesce(x, y)",
                    "where(x > 1, 1, 0)",
                    "y / 0",
                    "x + y * k",
                    "where(y > 0, x)",
                    "s = 'bb' or b",
                    "where(b, s, 'z')",
                    "where(y > 0, d)",
                    "case when y > 0 then x when y = 0 then k else null end",
                    "x != x",
                ] {
                    let p = eval::bind(&[], src, &mut Xy).unwrap();
                    let whole = eval::materialize(eval::eval(&p, &ls, shape.len()).unwrap(), &shape);
                    let tiled = prep(&p, &ls, &shape).into_col(shape.iter().product()).unwrap();
                    same(&tiled, &whole, &format!("{src} over {shape:?}"));
                    if flagless && src == "y" {
                        assert!(tiled.valid.is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn tile_errors_match_the_whole() {
        let shape = vec![2, TILE + 1];
        let ls = leaves(&shape, false);
        for src in ["y * 9223372036854775807", "y + 9223372036854775806"] {
            let p = eval::bind(&[], src, &mut Xy).unwrap();
            let whole = eval::eval(&p, &ls, 2).map(|_| ()).unwrap_err().to_string();
            let tiled = prep(&p, &ls, &shape).into_col(shape.iter().product()).map(|_| ()).unwrap_err().to_string();
            assert_eq!(tiled, format!("t: {whole}"), "{src}");
        }
    }

    #[test]
    fn gathered_ranges() {
        let check = |g: &Gather, want: Vec<i64>| {
            assert_eq!(g.range(0..want.len()).arr, Arr::Int(want.clone()));
            for s in 0..want.len() {
                for e in s..=want.len() {
                    assert_eq!(g.range(s..e).arr, Arr::Int(want[s..e].to_vec()));
                }
            }
        };
        let v = V { col: Col::new(Arr::Int((0..6).collect()), None), shape: vec![2, 1, 3] };
        check(&Gather::broadcast(v, &[2, 2, 3]), vec![0, 1, 2, 0, 1, 2, 3, 4, 5, 3, 4, 5]);
        // a 2x3 value with its entries repeated (1, 0, 1) and its dims swapped
        let t = Gather::new(Col::new(Arr::Int((0..6).collect()), None), vec![vec![3, 0, 3], vec![0, 1, 2]]);
        check(&t, vec![3, 4, 5, 0, 1, 2, 3, 4, 5]);
        let sw = Gather::new(Col::new(Arr::Int((0..6).collect()), None), vec![vec![0, 1, 2], vec![0, 3]]);
        check(&sw, vec![0, 3, 1, 4, 2, 5]);
        assert!(Gather::new(Col::new(Arr::Int((0..6).collect()), None), vec![vec![0, 3], vec![0, 1, 2]]).plain);
    }

    #[test]
    fn stored_tiles() {
        let data = Data::Int16(vec![1, -1, 3, 4, -1, 6]);
        let p = Prep::Stored { data, fill: Some(Scalar::Int(-1)), keep: Some(vec![true, false, true]) };
        let c = p.into_col(6).unwrap();
        assert_eq!(c.validity(), vec![true, false, true, true, false, true]);
        let flat = Prep::Stored { data: Data::Float32(vec![1.0, 2.0]), fill: None, keep: None };
        assert!(flat.tile(0..2).unwrap().valid.is_none());
    }
}
