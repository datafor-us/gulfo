//! Analyses over regions of several tiles (ANALYSIS §9.1: blocks are evaluated a few
//! thousand elements at a time), checked against values computed directly.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::*;
use serde_json::{Map, json};

use gulfo::analysis::{doc, plan};
use gulfo::array::ArraySpec;
use gulfo::data::{DType, Data, NdArray, Scalar};
use gulfo::file::NewGrid;
use gulfo::grid::RegularGrid;
use gulfo::{File, Grids};

const N: usize = 200;
const E: usize = 3;
const Y: usize = 4;
const YEARS: [i64; Y] = [2020, 2021, 2022, 2023];

/// `v` (float32, NaN for missing) and `k` (int16, fill -1), each `E` entries of `Y` years.
fn v(e: usize, y: usize, i: usize) -> f32 {
    if (e * 7 + y * 3 + i).is_multiple_of(23) { f32::NAN } else { ((e * 31 + y * 17 + i * 13) % 101) as f32 / 8.0 }
}

fn k(e: usize, y: usize, i: usize) -> i16 {
    if (e + y * 5 + i).is_multiple_of(19) { -1 } else { ((e * 11 + y * 7 + i) % 97) as i16 }
}

fn write(p: &Path) {
    let g = RegularGrid::new("EPSG:32615", [10.0, 0.0, 0.0, 0.0, -10.0, N as f64 * 10.0], (N, N), None, None).unwrap();
    let mut f = File::create(p, NewGrid::Regular(g), json!({}), false).unwrap();
    let n = N * N;
    let cat = table(vec![strings("scenario", &["a", "b", "c"])]);
    let year = || ints("year", &YEARS);
    f.create_array("v", ArraySpec::new(DType::Float32, &[1, Y, 64, 64]).axis("year", year(), Some(true))).unwrap();
    let vs: Vec<f32> = (0..E * Y * n).map(|j| v(j / (Y * n), j / n % Y, j % n)).collect();
    f.array_mut("v").unwrap().append(&cat, Some(&NdArray::new(vec![E, Y, N, N], Data::Float32(vs)).unwrap())).unwrap();
    f.create_array("k", ArraySpec::new(DType::Int16, &[2, 1, 128, 128]).fill(Scalar::Int(-1)).axis("year", year(), Some(true))).unwrap();
    let ks: Vec<i16> = (0..E * Y * n).map(|j| k(j / (Y * n), j / n % Y, j % n)).collect();
    f.array_mut("k").unwrap().append(&cat, Some(&NdArray::new(vec![E, Y, N, N], Data::Int16(ks)).unwrap())).unwrap();
    f.close().unwrap();
}

fn build(dir: &Path, steps: &str) -> plan::Analysis {
    let text = format!(
        "gulfo_analysis: 1\ninputs:\n  v: {{href: d.gulfo, array: v}}\n  k: {{href: d.gulfo, array: k}}\nsteps:\n{steps}\noutputs:\n  out: {{}}\n"
    );
    let r = plan::Paths::new(dir.to_path_buf(), Arc::new(Grids::none()), None);
    plan::build(doc::parse(&text, false).unwrap(), &r, &Map::new()).unwrap()
}

fn f64s(a: &NdArray) -> Vec<f64> {
    match &a.data {
        Data::Float64(x) => x.clone(),
        d => panic!("{:?}", d.dtype()),
    }
}

fn i64s(a: &NdArray) -> Vec<i64> {
    match &a.data {
        Data::Int64(x) => x.clone(),
        d => panic!("{:?}", d.dtype()),
    }
}

/// Bitwise equality, NaN equal to NaN.
fn same(got: &[f64], want: &[f64]) {
    assert_eq!(got.len(), want.len());
    for (j, (g, w)) in got.iter().zip(want).enumerate() {
        assert!(g.to_bits() == w.to_bits() || (g.is_nan() && w.is_nan()), "element {j}: {g} != {w}");
    }
}

#[test]
fn reductions_over_tiles() {
    let dir = scratch("analysis-tiles");
    write(&dir.join("d.gulfo"));
    let n = N * N;
    let mean = |vals: Vec<f64>| -> f64 {
        let ok: Vec<f64> = vals.into_iter().filter(|x| !x.is_nan()).collect();
        if ok.is_empty() { f64::NAN } else { ok.iter().sum::<f64>() / ok.len() as f64 }
    };

    // over entries: a mean of floats, folded in entry order
    let a = build(&dir, "  - reduce: {by: [], aggregate: mean, of: v}");
    let want: Vec<f64> = (0..Y * n).map(|j| mean((0..E).map(|e| v(e, j / n, j % n) as f64).collect())).collect();
    same(&f64s(&a.read("out", 0).unwrap()), &want);

    // over an axis: an integer sum, the fill skipped; and min_count
    let b = build(&dir, "  - reduce: {axis: year, aggregate: sum, of: k}");
    let ksum = |e: usize, i: usize| (0..Y).map(|y| k(e, y, i)).filter(|&x| x >= 0).map(i64::from).sum::<i64>();
    let want: Vec<i64> = (0..E * n).map(|j| ksum(j / n, j % n)).collect();
    assert_eq!(i64s(&b.read("out", 0).unwrap()), want);
    let c = build(&dir, "  - reduce: {axis: year, aggregate: count, of: k, min_count: 4}");
    let counts = i64s(&c.read("out", 0).unwrap());
    for (j, &got) in counts.iter().enumerate() {
        let full = (0..Y).all(|y| k(j / n, y, j % n) >= 0);
        if full {
            assert_eq!(got, 4, "element {j}");
        } else {
            assert_ne!(got, 4, "element {j}");
        }
    }

    // argmax: the first year of the largest value
    let d = build(&dir, "  - reduce: {axis: year, aggregate: argmax, of: v}");
    let got = i64s(&d.read("out", 0).unwrap());
    for (j, &g) in got.iter().enumerate() {
        let (e, i) = (j / n, j % n);
        let mut best: Option<(f32, usize)> = None;
        for y in 0..Y {
            let x = v(e, y, i);
            if !x.is_nan() && best.is_none_or(|(b, _)| x > b) {
                best = Some((x, y));
            }
        }
        if let Some((_, y)) = best {
            assert_eq!(g, YEARS[y], "element {j}");
        }
    }

    // std over entries (Welford, in entry order) and an integer range over years
    let s = build(&dir, "  - reduce: {dimension: scenario, aggregate: std, of: v}");
    let std = |vals: Vec<f64>| -> f64 {
        let (mut w, mut mean, mut m2) = (0.0f64, 0.0f64, 0.0f64);
        for x in vals.into_iter().filter(|x| !x.is_nan()) {
            w += 1.0;
            let d = x - mean;
            mean += d * (1.0 / w);
            m2 += d * (x - mean);
        }
        if w > 0.0 { (m2.max(0.0) / w).sqrt() } else { f64::NAN }
    };
    let want: Vec<f64> = (0..Y * n).map(|j| std((0..E).map(|e| v(e, j / n, j % n) as f64).collect())).collect();
    same(&f64s(&s.read("out", 0).unwrap()), &want);
    let r = build(&dir, "  - reduce: {dimension: year, aggregate: range, of: k}");
    let got = i64s(&r.read("out", 0).unwrap());
    for (j, &g) in got.iter().enumerate() {
        let ok: Vec<i64> = (0..Y).map(|y| k(j / n, y, j % n)).filter(|&x| x >= 0).map(i64::from).collect();
        if !ok.is_empty() {
            assert_eq!(g, ok.iter().max().unwrap() - ok.iter().min().unwrap(), "element {j}");
        }
    }

    // a reduction broadcast back over the entries it reduced
    let f = build(&dir, "  - reduce: {by: [], aggregate: mean, of: v}\n    as: m\n  - calculate: v - m");
    let m: Vec<f64> = (0..Y * n).map(|j| mean((0..E).map(|e| v(e, j / n, j % n) as f64).collect())).collect();
    let want: Vec<f64> = (0..E * Y * n).map(|j| v(j / (Y * n), j / n % Y, j % n) as f64 - m[j % (Y * n)]).collect();
    same(&f64s(&f.read("out", 0).unwrap()), &want);

    // projected to the domain: an integer sum, and an area-weighted mean in cell order
    let g = build(&dir, "  - project: {of: k, to: domain, method: sum}");
    let want: Vec<i64> = (0..E * Y).map(|j| (0..n).map(|i| k(j / Y, j % Y, i)).filter(|&x| x >= 0).map(i64::from).sum()).collect();
    assert_eq!(i64s(&g.read("out", 0).unwrap()), want);
    let h = build(&dir, "  - project: {of: v, to: domain, method: mean}");
    let want: Vec<f64> = (0..E * Y)
        .map(|j| {
            let (mut s, mut w) = (0.0, 0.0);
            for i in 0..n {
                let x = v(j / Y, j % Y, i) as f64;
                if !x.is_nan() {
                    s += 100.0 * x;
                    w += 100.0;
                }
            }
            s / w
        })
        .collect();
    same(&f64s(&h.read("out", 0).unwrap()), &want);
}
