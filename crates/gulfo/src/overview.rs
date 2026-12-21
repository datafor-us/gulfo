//! Overview aggregation (SPEC §1.6): each overview cell from the cells under it at the
//! level below. Ties, the order of additions, rounding and clamping follow SPEC §1.6, so
//! that writers store the same overview values.

use crate::data::{DType, Data, Element, NdArray, Scalar, with_data};
use crate::error::{Result, value_err};

/// An overview aggregation method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Mean,
    Sum,
    Min,
    Max,
    Mode,
    Nearest,
}

impl Method {
    pub fn parse(s: &str) -> Result<Method> {
        Ok(match s {
            "mean" => Method::Mean,
            "sum" => Method::Sum,
            "min" => Method::Min,
            "max" => Method::Max,
            "mode" => Method::Mode,
            "nearest" => Method::Nearest,
            _ => return Err(value_err(format!("unknown overview method {s:?}"))),
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Method::Mean => "mean",
            Method::Sum => "sum",
            Method::Min => "min",
            Method::Max => "max",
            Method::Mode => "mode",
            Method::Nearest => "nearest",
        }
    }

    /// `mean` and `sum` compute a value in float64; the others pick a child's value as it is.
    fn computes(self) -> bool {
        matches!(self, Method::Mean | Method::Sum)
    }
}

/// `10^n` as numpy computes it for `round`.
fn power_of_ten(n: i32) -> f64 {
    const P10: [f64; 9] = [1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8];
    if n < 9 {
        return P10[n as usize];
    }
    let mut r = 1e9;
    for _ in 9..n {
        r *= 10.0;
    }
    r
}

/// numpy's `round(x, d)`: scale, round half to even, unscale.
fn round_decimals(x: f64, d: i32) -> f64 {
    if d >= 0 {
        let f = power_of_ten(d);
        (x * f).round_ties_even() / f
    } else {
        let f = power_of_ten(-d);
        (x / f).round_ties_even() * f
    }
}

/// `mean`/`sum` results to `dtype` (SPEC §1.6): float results rounded to `decimals` (-0
/// stored as +0), integer results rounded half to even and clamped to the dtype's range (the
/// saturating cast), and the fill value, exactly, where nothing was valid.
fn finish(mut out: Vec<f64>, has: &[bool], fill: Option<Scalar>, dtype: DType, decimals: Option<i32>) -> Data {
    for o in &mut out {
        if let (Some(d), true) = (decimals, dtype.is_float()) {
            *o = round_decimals(*o, d);
        }
        if dtype.is_int() {
            *o = o.round_ties_even();
        }
        *o += 0.0;
    }
    let mut d = Data::from_f64(dtype, &out);
    d.mask_with(has, fill.unwrap_or(Scalar::Int(0)));
    d
}

/// The values at `idx`, exactly, and the fill value where `has` is false.
fn pick(values: &Data, idx: &[usize], has: &[bool], fill: Option<Scalar>) -> Data {
    let mut d = values.take(idx);
    d.mask_with(has, fill.unwrap_or(Scalar::Int(0)));
    d
}

/// The sum of `a` in order (SPEC §1.6: children are added in child order).
fn ordered_sum(a: impl IntoIterator<Item = f64>) -> f64 {
    a.into_iter().fold(0.0, |s, x| s + x)
}

/// 2×2 reduction over the last two axes of `values` (validity `valid`) to `out_shape`;
/// invalid children are ignored, except by `nearest`, which takes the upper-left child as it
/// is. `decimals` rounds float mean and sum results.
pub fn aggregate_regular(
    values: &NdArray,
    valid: &[bool],
    method: Method,
    fill: Option<Scalar>,
    out_shape: (usize, usize),
    decimals: Option<i32>,
) -> Result<NdArray> {
    let nd = values.shape.len();
    if nd < 2 || valid.len() != values.len() {
        return Err(value_err("aggregate_regular needs values with two spatial dims and a validity per value"));
    }
    let (h, w) = (values.shape[nd - 2], values.shape[nd - 1]);
    let (h2, w2) = out_shape;
    if h > 2 * h2 || w > 2 * w2 {
        return Err(value_err("values larger than twice the output"));
    }
    let lead: usize = values.shape[..nd - 2].iter().product();
    let n_out = lead * h2 * w2;
    let mut has = vec![false; n_out];
    // read the typed values directly: no f64 copy of the input
    let data = if method.computes() {
        let mut out = vec![0.0; n_out];
        with_data!(&values.data, v => compute_regular(v, valid, method, (lead, h, w), (h2, w2), &mut out, &mut has));
        finish(out, &has, fill, values.dtype(), decimals)
    } else {
        let mut idx = vec![0; n_out];
        with_data!(&values.data, v => select_regular(v, valid, method, (lead, h, w), (h2, w2), &mut idx, &mut has));
        pick(&values.data, &idx, &has, fill)
    };
    let mut shape = values.shape[..nd - 2].to_vec();
    shape.extend([h2, w2]);
    NdArray::new(shape, data)
}

/// The positions of the children upper-left, upper-right, lower-left, lower-right of
/// parent `(l, r, c)` and whether each is valid; padding beyond `(h, w)` is invalid.
fn children(valid: &[bool], (l, r, c): (usize, usize, usize), (h, w): (usize, usize)) -> ([usize; 4], [bool; 4]) {
    let (mut pos, mut ok) = ([0; 4], [false; 4]);
    for (k, (i, j)) in [(0, 0), (0, 1), (1, 0), (1, 1)].into_iter().enumerate() {
        let (rr, cc) = (2 * r + i, 2 * c + j);
        if rr < h && cc < w {
            pos[k] = (l * h + rr) * w + cc;
            ok[k] = valid[pos[k]];
        }
    }
    (pos, ok)
}

/// `mean` and `sum` of `aggregate_regular`, in float64, into `out` and `has`.
fn compute_regular<T: Element>(
    vf: &[T],
    valid: &[bool],
    method: Method,
    (lead, h, w): (usize, usize, usize),
    (h2, w2): (usize, usize),
    out: &mut [f64],
    has: &mut [bool],
) {
    for l in 0..lead {
        for r in 0..h2 {
            for c in 0..w2 {
                let (pos, ok) = children(valid, (l, r, c), (h, w));
                let o = (l * h2 + r) * w2 + c;
                has[o] = ok.iter().any(|&b| b);
                let s = ordered_sum((0..4).map(|k| if ok[k] { vf[pos[k]].to_f64() } else { 0.0 }));
                let n = ok.iter().filter(|&&b| b).count();
                out[o] = if method == Method::Mean { s / n.max(1) as f64 } else { s };
            }
        }
    }
}

/// `min`, `max`, `mode` and `nearest` of `aggregate_regular`: the position of the chosen
/// child into `idx`, and into `has` whether there is one.
fn select_regular<T: Element + PartialOrd>(
    vf: &[T],
    valid: &[bool],
    method: Method,
    (lead, h, w): (usize, usize, usize),
    (h2, w2): (usize, usize),
    idx: &mut [usize],
    has: &mut [bool],
) {
    for l in 0..lead {
        for r in 0..h2 {
            for c in 0..w2 {
                let (pos, ok) = children(valid, (l, r, c), (h, w));
                let x = |k: usize| vf[pos[k]];
                let valid_k = (0..4).filter(|&k| ok[k]);
                let chosen = match method {
                    // nearest keeps the upper-left child even when it is invalid (SPEC §1.6)
                    Method::Nearest => ok[0].then_some(0),
                    // the first child in child order with the extreme value
                    Method::Min => valid_k.reduce(|b, k| if x(k) < x(b) { k } else { b }),
                    Method::Max => valid_k.reduce(|b, k| if x(k) > x(b) { k } else { b }),
                    // the most frequent value, first in child order among ties
                    Method::Mode => {
                        let count = |k: usize| (0..4).filter(|&j| ok[j] && x(j) == x(k)).count();
                        valid_k.reduce(|b, k| if count(k) > count(b) { k } else { b })
                    }
                    Method::Mean | Method::Sum => unreachable!(),
                };
                let o = (l * h2 + r) * w2 + c;
                if let Some(k) = chosen {
                    (idx[o], has[o]) = (pos[k], true);
                }
            }
        }
    }
}

/// The child with the largest area, then the lowest storage index (`seg` is in cell order).
fn largest_child(seg: &[usize], weights: &[f64]) -> usize {
    let mut best = (seg[0], f64::NEG_INFINITY);
    for &i in seg {
        if weights[i] > best.1 {
            best = (i, weights[i]);
        }
    }
    best.0
}

/// Aggregate the last axis of `values` from child cells to `n_out` parent cells; `parent`
/// is each child's parent (negative: none) and `weights` its area.
#[allow(clippy::too_many_arguments)]
pub fn aggregate_irregular(
    values: &NdArray,
    valid: &[bool],
    parent: &[i64],
    weights: &[f64],
    n_out: usize,
    method: Method,
    fill: Option<Scalar>,
    decimals: Option<i32>,
) -> Result<NdArray> {
    let nd = values.shape.len();
    let n = *values.shape.last().ok_or_else(|| value_err("aggregate_irregular needs a cell dim"))?;
    if parent.len() != n || weights.len() != n || valid.len() != values.len() {
        return Err(value_err("parent, weights and validity must match the values"));
    }
    if parent.iter().any(|&p| p >= n_out as i64) {
        return Err(value_err("parent out of range"));
    }
    let lead: usize = values.shape[..nd - 1].iter().product();
    // children of each present parent, in cell order
    let mut order: Vec<usize> = (0..n).filter(|&i| parent[i] >= 0).collect();
    order.sort_by_key(|&i| parent[i]);
    let mut segs: Vec<(usize, Vec<usize>)> = Vec::new();
    for i in order {
        let p = parent[i] as usize;
        match segs.last_mut() {
            Some((q, v)) if *q == p => v.push(i),
            _ => segs.push((p, vec![i])),
        }
    }
    let mut has = vec![false; lead * n_out];
    let data = if method.computes() {
        let vf = values.data.to_f64();
        let mut out = vec![0.0; lead * n_out];
        for l in 0..lead {
            let row = l * n;
            for (p, seg) in &segs {
                let o = l * n_out + p;
                let ok = seg.iter().copied().filter(|&i| valid[row + i]);
                has[o] = ok.clone().next().is_some();
                out[o] = if method == Method::Mean {
                    let s = ordered_sum(ok.clone().map(|i| vf[row + i] * weights[i]));
                    s / ordered_sum(ok.map(|i| weights[i])).max(1e-300)
                } else {
                    ordered_sum(ok.map(|i| vf[row + i]))
                };
            }
        }
        finish(out, &has, fill, values.dtype(), decimals)
    } else {
        let mut idx = vec![0; lead * n_out];
        with_data!(&values.data, v => select_irregular(v, valid, weights, &segs, method, (lead, n, n_out), &mut idx, &mut has));
        pick(&values.data, &idx, &has, fill)
    };
    let mut shape = values.shape[..nd - 1].to_vec();
    shape.push(n_out);
    NdArray::new(shape, data)
}

/// `min`, `max`, `mode` and `nearest` of `aggregate_irregular`: the position of the chosen
/// child into `idx`, and into `has` whether there is one.
#[allow(clippy::too_many_arguments)]
fn select_irregular<T: Element + PartialOrd>(
    vf: &[T],
    valid: &[bool],
    weights: &[f64],
    segs: &[(usize, Vec<usize>)],
    method: Method,
    (lead, n, n_out): (usize, usize, usize),
    idx: &mut [usize],
    has: &mut [bool],
) {
    for l in 0..lead {
        let row = l * n;
        let x = |i: usize| vf[row + i];
        for (p, seg) in segs {
            let valid_i = seg.iter().copied().filter(|&i| valid[row + i]);
            let chosen = match method {
                // nearest keeps the largest child even when it is invalid (SPEC §1.6)
                Method::Nearest => Some(largest_child(seg, weights)).filter(|&i| valid[row + i]),
                Method::Min => valid_i.reduce(|b, i| if x(i) < x(b) { i } else { b }),
                Method::Max => valid_i.reduce(|b, i| if x(i) > x(b) { i } else { b }),
                // the smallest of the values with the largest total area (SPEC §1.6)
                Method::Mode => {
                    let area = |i: usize| ordered_sum(seg.iter().filter(|&&j| valid[row + j] && x(j) == x(i)).map(|&j| weights[j]));
                    let mut best: Option<(usize, f64)> = None;
                    for i in valid_i {
                        let a = area(i);
                        if best.is_none_or(|(b, ab)| a > ab || (a == ab && x(i) < x(b))) {
                            best = Some((i, a));
                        }
                    }
                    best.map(|(i, _)| i)
                }
                Method::Mean | Method::Sum => unreachable!(),
            };
            let o = l * n_out + p;
            if let Some(i) = chosen {
                (idx[o], has[o]) = (row + i, true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(d: Data, valid: &[bool], m: Method, fill: Option<Scalar>, dec: Option<i32>) -> Data {
        let n = d.len();
        aggregate_regular(&NdArray::new(vec![2, n / 2], d).unwrap(), valid, m, fill, (1, n / 4), dec).unwrap().data
    }

    fn irr(d: Data, valid: &[bool], parent: &[i64], w: &[f64], m: Method) -> Data {
        let n = d.len();
        let n_out = (*parent.iter().max().unwrap() + 1) as usize;
        aggregate_irregular(&NdArray::new(vec![n], d).unwrap(), valid, parent, w, n_out, m, Some(Scalar::Int(-9)), None).unwrap().data
    }

    #[test]
    fn regular_ties_and_rounding() {
        let t = [true; 4];
        // children UL, UR, LL, LR as a 2×2 block: [UL, UR, LL, LR] in row-major order
        // mode: 7 and 3 both twice; 3 comes first in child order (UR before LL)
        assert_eq!(reg(Data::Int16(vec![5, 3, 7, 3]), &t, Method::Mode, None, None), Data::Int16(vec![3]));
        assert_eq!(reg(Data::Int16(vec![7, 3, 7, 3]), &t, Method::Mode, None, None), Data::Int16(vec![7]));
        // nearest: the upper-left child, even when it is invalid (the parent then gets the fill)
        assert_eq!(reg(Data::Int16(vec![1, 2, 3, 4]), &t, Method::Nearest, None, None), Data::Int16(vec![1]));
        assert_eq!(
            reg(Data::Int16(vec![1, 2, 3, 4]), &[false, true, true, true], Method::Nearest, Some(Scalar::Int(-9)), None),
            Data::Int16(vec![-9])
        );
        // integer mean: ties to even
        assert_eq!(reg(Data::Int16(vec![1, 2, 2, 0]), &t, Method::Mean, None, None), Data::Int16(vec![1])); // 1.25
        assert_eq!(reg(Data::Int16(vec![1, 1, 2, 2]), &t, Method::Mean, None, None), Data::Int16(vec![2])); // 1.5
        assert_eq!(reg(Data::Int16(vec![2, 2, 3, 3]), &t, Method::Mean, None, None), Data::Int16(vec![2])); // 2.5
        // integer sum clamps to the dtype
        assert_eq!(reg(Data::Int8(vec![100, 100, 1, 0]), &t, Method::Sum, None, None), Data::Int8(vec![127]));
        assert_eq!(reg(Data::UInt8(vec![200, 200, 0, 0]), &t, Method::Sum, None, None), Data::UInt8(vec![255]));
        // decimals: rint(v·10^d)/10^d, and -0 stored as +0
        let m = reg(Data::Float64(vec![0.125, 0.0, 0.0, 0.0]), &t, Method::Sum, None, Some(2));
        assert_eq!(m, Data::Float64(vec![0.12]));
        let Data::Float64(z) = reg(Data::Float64(vec![-0.001, 0.0, 0.0, 0.0]), &t, Method::Sum, None, Some(2)) else { panic!() };
        assert!(z[0] == 0.0 && z[0].is_sign_positive());
        // no valid child: the fill value, exactly, even beyond 2^53
        let big = 9_007_199_254_740_993i64;
        let d = reg(Data::Int64(vec![1, 2, 3, 4]), &[false; 4], Method::Mean, Some(Scalar::Int(big)), None);
        assert_eq!(d, Data::Int64(vec![big]));
        // float sums are added in child order
        let v = vec![1e16, 1.0, 1.0, -1e16];
        let want = ((1e16f64 + 1.0) + 1.0) + -1e16;
        assert_eq!(reg(Data::Float64(v), &t, Method::Sum, None, None), Data::Float64(vec![want]));
    }

    #[test]
    fn irregular_ties() {
        let t = [true; 4];
        let p = [0, 0, 0, 0];
        // mode: values 5 (area 1+2) and 2 (area 3) tie on area; the smaller value wins
        assert_eq!(irr(Data::Int32(vec![5, 2, 5, 9]), &t, &p, &[1.0, 3.0, 2.0, 0.5], Method::Mode), Data::Int32(vec![2]));
        // all areas zero: every value ties, the smallest wins
        assert_eq!(irr(Data::Int32(vec![5, 2, 9, 9]), &t, &p, &[0.0; 4], Method::Mode), Data::Int32(vec![2]));
        // nearest: the largest area, then the lowest storage index
        assert_eq!(irr(Data::Int32(vec![1, 2, 3, 4]), &t, &p, &[1.0, 4.0, 4.0, 2.0], Method::Nearest), Data::Int32(vec![2]));
        // even when it is invalid: the parent then gets the fill (-9 in `irr`)
        assert_eq!(
            irr(Data::Int32(vec![1, 2, 3, 4]), &[true, false, true, true], &p, &[1.0, 4.0, 4.0, 2.0], Method::Nearest),
            Data::Int32(vec![-9])
        );
        // children of a parent are added in storage order, whatever order the parents come in
        let v = vec![1e16, 7.0, 1.0, 1.0, -1e16];
        let want = ((1e16f64 + 1.0) + 1.0) + -1e16;
        let d = irr(Data::Float64(v), &[true; 5], &[0, 1, 0, 0, 0], &[1.0; 5], Method::Sum);
        assert_eq!(d, Data::Float64(vec![want, 7.0]));
        // a parent without valid children gets the fill value
        let d = irr(Data::Int32(vec![1, 2]), &[false, true], &[0, 1], &[1.0; 2], Method::Mean);
        assert_eq!(d, Data::Int32(vec![-9, 2]));
    }

    #[test]
    fn selections_are_exact() {
        // int64 values that are equal as float64 (2^53 + 1 rounds to 2^53): the selection
        // methods store a child's value as it is and compare values exactly
        let b = 1i64 << 53;
        let v = || Data::Int64(vec![b + 1, b, b + 3, b + 1]);
        let t = [true; 4];
        assert_eq!(reg(v(), &t, Method::Nearest, None, None), Data::Int64(vec![b + 1]));
        assert_eq!(reg(v(), &t, Method::Min, None, None), Data::Int64(vec![b]));
        assert_eq!(reg(v(), &t, Method::Max, None, None), Data::Int64(vec![b + 3]));
        assert_eq!(reg(Data::Int64(vec![b, b + 1, b + 1, b + 2]), &t, Method::Mode, None, None), Data::Int64(vec![b + 1]));
        let p = [0, 0, 0, 0];
        let w = [1.0, 1.0, 2.0, 1.0];
        assert_eq!(irr(v(), &t, &p, &w, Method::Nearest), Data::Int64(vec![b + 3]));
        assert_eq!(irr(v(), &t, &p, &w, Method::Min), Data::Int64(vec![b]));
        assert_eq!(irr(v(), &t, &p, &w, Method::Max), Data::Int64(vec![b + 3]));
        // b + 1 has area 2, as has b + 3: the smaller wins (as float64 all four would tie)
        assert_eq!(irr(v(), &t, &p, &w, Method::Mode), Data::Int64(vec![b + 1]));
        // and keep -0.0, which `mean` and `sum` store as +0.0
        let Data::Float64(z) = reg(Data::Float64(vec![-0.0, 1.0, 1.0, 1.0]), &t, Method::Nearest, None, None) else { panic!() };
        assert!(z[0] == 0.0 && z[0].is_sign_negative());
    }
}
