//! Overview aggregation (SPEC §1.6): each overview cell from the cells under it at the
//! level below. The arithmetic follows the reference implementation exactly, so both write
//! the same overview values.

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

    fn rounds(self) -> bool {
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

/// Results to `dtype`: rounded to `decimals` (floats), fill where nothing was valid,
/// integers rounded half to even.
fn finish(mut out: Vec<f64>, has: &[bool], fill: Option<Scalar>, dtype: DType, decimals: Option<i32>) -> Data {
    let fill = fill.map_or(0.0, Scalar::as_f64);
    for (o, &h) in out.iter_mut().zip(has) {
        if let (Some(d), true) = (decimals, dtype.is_float()) {
            *o = round_decimals(*o, d) + 0.0;
        }
        if !h {
            *o = fill;
        }
        if dtype.is_int() {
            *o = o.round_ties_even();
        }
    }
    Data::from_f64(dtype, &out)
}

/// numpy's pairwise sum (the inner loop of `add.reduce`).
fn pairwise(a: &[f64]) -> f64 {
    let n = a.len();
    if n < 8 {
        let mut r = 0.0;
        for &x in a {
            r += x;
        }
        r
    } else if n <= 128 {
        let mut r = [0.0; 8];
        r.copy_from_slice(&a[..8]);
        let mut i = 8;
        while i < n - n % 8 {
            for j in 0..8 {
                r[j] += a[i + j];
            }
            i += 8;
        }
        let mut res = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
        while i < n {
            res += a[i];
            i += 1;
        }
        res
    } else {
        let mut n2 = n / 2;
        n2 -= n2 % 8;
        pairwise(&a[..n2]) + pairwise(&a[n2..])
    }
}

/// numpy's `add.reduceat` of one segment: the first value plus the pairwise sum of the rest.
fn segment_sum(a: &[f64]) -> f64 {
    match a.len() {
        0 => 0.0,
        1 => a[0],
        _ => a[0] + pairwise(&a[1..]),
    }
}

/// 2×2 reduction over the last two axes of `values` (validity `valid`) to `out_shape`;
/// invalid children are ignored. `decimals` rounds float mean and sum results.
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
    let mut out = vec![0.0; n_out];
    let mut has = vec![false; n_out];
    // read the typed values directly: no f64 copy of the input
    with_data!(&values.data, v => reduce(v, valid, method, (lead, h, w), (h2, w2), &mut out, &mut has));
    let mut shape = values.shape[..nd - 2].to_vec();
    shape.extend([h2, w2]);
    let decimals = if method.rounds() { decimals } else { None };
    NdArray::new(shape, finish(out, &has, fill, values.dtype(), decimals))
}

/// The 2×2 reduction of `aggregate_regular` into `out` and `has`.
fn reduce<T: Element>(
    vf: &[T],
    valid: &[bool],
    method: Method,
    (lead, h, w): (usize, usize, usize),
    (h2, w2): (usize, usize),
    out: &mut [f64],
    has: &mut [bool],
) {
    let mut kv = [0.0; 4];
    let mut ok = [false; 4];
    for l in 0..lead {
        for r in 0..h2 {
            for c in 0..w2 {
                // children UL, UR, LL, LR; padding is 0 and invalid
                for (k, (i, j)) in [(0, 0), (0, 1), (1, 0), (1, 1)].into_iter().enumerate() {
                    let (rr, cc) = (2 * r + i, 2 * c + j);
                    if rr < h && cc < w {
                        let p = (l * h + rr) * w + cc;
                        kv[k] = vf[p].to_f64();
                        ok[k] = valid[p];
                    } else {
                        kv[k] = 0.0;
                        ok[k] = false;
                    }
                }
                let o = (l * h2 + r) * w2 + c;
                has[o] = ok.iter().any(|&b| b);
                out[o] = match method {
                    Method::Mean | Method::Sum => {
                        let mut s = if ok[0] { kv[0] } else { 0.0 };
                        let mut n = ok[0] as i64;
                        for k in 1..4 {
                            s += if ok[k] { kv[k] } else { 0.0 };
                            n += ok[k] as i64;
                        }
                        if method == Method::Mean { s / n.max(1) as f64 } else { s }
                    }
                    Method::Min | Method::Max => {
                        let bad = if method == Method::Min { f64::INFINITY } else { f64::NEG_INFINITY };
                        let mut s = if ok[0] { kv[0] } else { bad };
                        for k in 1..4 {
                            let x = if ok[k] { kv[k] } else { bad };
                            s = if method == Method::Min { s.min(x) } else { s.max(x) };
                        }
                        s
                    }
                    Method::Nearest => {
                        let mut s = kv[3];
                        for k in (0..3).rev() {
                            if ok[k] {
                                s = kv[k];
                            }
                        }
                        s
                    }
                    Method::Mode => {
                        let mut best = (0, i64::MIN);
                        for k in 0..4 {
                            let n = if ok[k] { (0..4).filter(|&j| ok[j] && kv[j] == kv[k]).count() as i64 } else { -1 };
                            if n > best.1 {
                                best = (k, n);
                            }
                        }
                        kv[best.0]
                    }
                };
            }
        }
    }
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
    let vf = values.data.to_f64();
    let cats: Vec<f64> = if method == Method::Mode {
        let mut c: Vec<f64> = (0..lead)
            .flat_map(|l| segs.iter().flat_map(move |(_, s)| s.iter().map(move |&i| l * n + i)))
            .filter(|&p| valid[p])
            .map(|p| vf[p])
            .collect();
        c.sort_by(|a, b| a.partial_cmp(b).unwrap());
        c.dedup_by(|a, b| a == b);
        if c.len() > 1024 {
            return Err(value_err("mode overviews support at most 1024 distinct values"));
        }
        c
    } else {
        Vec::new()
    };
    let mut out = vec![0.0; lead * n_out];
    let mut has = vec![false; lead * n_out];
    let mut buf = Vec::new();
    let mut wbuf = Vec::new();
    for l in 0..lead {
        let row = l * n;
        for (p, seg) in &segs {
            let o = l * n_out + p;
            has[o] = seg.iter().any(|&i| valid[row + i]);
            out[o] = match method {
                Method::Mean | Method::Sum => {
                    buf.clear();
                    wbuf.clear();
                    for &i in seg {
                        let ok = valid[row + i];
                        let x = vf[row + i] * if method == Method::Mean { weights[i] } else { 1.0 };
                        buf.push(if ok { x } else { 0.0 });
                        wbuf.push(if ok { weights[i] } else { 0.0 });
                    }
                    let s = segment_sum(&buf);
                    if method == Method::Mean { s / segment_sum(&wbuf).max(1e-300) } else { s }
                }
                Method::Min => seg.iter().map(|&i| if valid[row + i] { vf[row + i] } else { f64::INFINITY }).fold(f64::INFINITY, f64::min),
                Method::Max => {
                    seg.iter().map(|&i| if valid[row + i] { vf[row + i] } else { f64::NEG_INFINITY }).fold(f64::NEG_INFINITY, f64::max)
                }
                Method::Nearest => {
                    let mut best = (seg[0], f64::NEG_INFINITY);
                    for &i in seg {
                        let s = if valid[row + i] { weights[i] } else { -1.0 };
                        if s > best.1 {
                            best = (i, s);
                        }
                    }
                    vf[row + best.0]
                }
                Method::Mode => {
                    let mut vw: Vec<(f64, f64)> = seg.iter().filter(|&&i| valid[row + i]).map(|&i| (vf[row + i], weights[i])).collect();
                    vw.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
                    let (mut best, mut val) = (-1.0, 0.0);
                    let mut j = 0;
                    while j < vw.len() {
                        let c = vw[j].0;
                        while j < vw.len() && vw[j].0 == c {
                            j += 1;
                        }
                        let all: Vec<f64> =
                            seg.iter().map(|&i| if valid[row + i] && vf[row + i] == c { weights[i] } else { 0.0 }).collect();
                        let wc = segment_sum(&all);
                        if wc > best {
                            best = wc;
                            val = c;
                        }
                    }
                    // every category scores 0 here: the reference's first category wins
                    if best <= 0.0 && !cats.is_empty() { cats[0] } else { val }
                }
            };
        }
    }
    let mut shape = values.shape[..nd - 1].to_vec();
    shape.push(n_out);
    let decimals = if method.rounds() { decimals } else { None };
    NdArray::new(shape, finish(out, &has, fill, values.dtype(), decimals))
}
