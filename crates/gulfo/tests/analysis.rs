//! Analyses over a small synthetic file, checked against values computed directly.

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
use gulfo::table::Table;
use gulfo::{File, Grids};

const H: usize = 3;
const W: usize = 2;

fn stage(e: usize, y: usize, i: usize) -> f64 {
    (e * 100 + y * 10 + i) as f64 / 4.0
}

fn elev(i: usize) -> i64 {
    i as i64 * 250 - 500
}

fn cover(e: usize, y: usize, i: usize) -> i64 {
    ((e + y + i) % 3) as i64 + 1
}

/// `stage` (float32; scenario, run; year 2020-2022), `elev` (int16, one entry, no catalog)
/// and `cover` (int8, fill -1; scenario; year 2021-2023), on a 3 x 2 grid.
fn write(p: &Path) {
    let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, 30.0, 0.0, -10.0], (H, W), None, None).unwrap();
    let mut f = File::create(p, NewGrid::Regular(g), json!({}), false).unwrap();
    let n = H * W;
    f.create_array("stage", ArraySpec::new(DType::Float32, &[1, 3, H, W]).axis("year", ints("year", &[2020, 2021, 2022]), Some(true)))
        .unwrap();
    let mut v = Vec::new();
    for e in 0..2 {
        for y in 0..3 {
            for i in 0..n {
                v.push(stage(e, y, i) as f32);
            }
        }
    }
    let cat = table(vec![strings("scenario", &["low", "high"]), ints("run", &[7, 7])]);
    f.array_mut("stage").unwrap().append(&cat, Some(&NdArray::new(vec![2, 3, H, W], Data::Float32(v)).unwrap())).unwrap();
    f.create_array("elev", ArraySpec::new(DType::Int16, &[1, H, W]).fill(Scalar::Int(-32768))).unwrap();
    let v: Vec<i16> = (0..n).map(|i| elev(i) as i16).collect();
    f.array_mut("elev")
        .unwrap()
        .append(&Table { rows: 1, columns: vec![] }, Some(&NdArray::new(vec![1, H, W], Data::Int16(v)).unwrap()))
        .unwrap();
    f.create_array(
        "cover",
        ArraySpec::new(DType::Int8, &[1, 3, H, W]).fill(Scalar::Int(-1)).axis("year", ints("year", &[2021, 2022, 2023]), Some(true)),
    )
    .unwrap();
    let mut v = Vec::new();
    for e in 0..2 {
        for y in 0..3 {
            for i in 0..n {
                // one missing value
                v.push(if (e, y, i) == (1, 0, 5) { -1 } else { cover(e, y, i) as i8 });
            }
        }
    }
    let cat = table(vec![strings("scenario", &["high", "low"])]);
    f.array_mut("cover").unwrap().append(&cat, Some(&NdArray::new(vec![2, 3, H, W], Data::Int8(v)).unwrap())).unwrap();
    f.close().unwrap();
}

fn setup(name: &str) -> std::path::PathBuf {
    let dir = scratch(&format!("analysis-{name}"));
    write(&dir.join("d.gulfo"));
    dir
}

fn build(dir: &Path, yaml: &str) -> gulfo::Result<plan::Analysis> {
    let d = doc::parse(yaml, false)?;
    let r = plan::Paths { base: dir.to_path_buf(), grids: Arc::new(Grids::none()), library: None };
    plan::build(d, &r, &Map::new())
}

fn f64s(a: &NdArray) -> Vec<f64> {
    match &a.data {
        Data::Float64(v) => v.clone(),
        Data::Float32(v) => v.iter().map(|&x| x as f64).collect(),
        d => panic!("{:?}", d.dtype()),
    }
}

fn i64s(a: &NdArray) -> Vec<i64> {
    match &a.data {
        Data::Int64(v) => v.clone(),
        Data::Int16(v) => v.iter().map(|&x| x as i64).collect(),
        Data::Int8(v) => v.iter().map(|&x| x as i64).collect(),
        d => panic!("{:?}", d.dtype()),
    }
}

#[test]
fn calculate_broadcasts_and_aligns() {
    let dir = setup("calc");
    let a = build(
        &dir,
        "gulfo_analysis: 1
inputs:
  stage: {href: d.gulfo, array: stage}
  elev: {href: d.gulfo, array: elev}
steps:
  - calculate: stage - elev / 1000.0
outputs:
  depth: {}",
    )
    .unwrap();
    let s = a.schema("depth").unwrap();
    assert_eq!(s.dtype, DType::Float64);
    assert_eq!(s.shape(0), vec![2, 3, H, W]);
    assert_eq!(s.catalog.names(), vec!["scenario", "run"]);
    let got = f64s(&a.read("depth", 0).unwrap());
    let mut k = 0;
    for e in 0..2 {
        for y in 0..3 {
            for i in 0..H * W {
                assert_eq!(got[k], stage(e, y, i) - elev(i) as f64 / 1000.0, "{e} {y} {i}");
                k += 1;
            }
        }
    }
    // a subset reads the same values
    let sub = f64s(&a.read_positions("depth", &[vec![1], vec![2, 0], vec![1, 2], vec![0]], 0).unwrap());
    let at = |e: usize, y: usize, r: usize, c: usize| got[((e * 3 + y) * H + r) * W + c];
    assert_eq!(sub, vec![at(1, 2, 1, 0), at(1, 2, 2, 0), at(1, 0, 1, 0), at(1, 0, 2, 0)]);
}

#[test]
fn selectors_joins_and_axes() {
    let dir = setup("join");
    // the high scenario against the low one: one entry, keyed on run
    let a = build(
        &dir,
        "gulfo_analysis: 1
inputs: {stage: {href: d.gulfo, array: stage}}
steps:
  - calculate: \"stage[scenario = 'high'] - stage[scenario = 'low']\"
outputs: {diff: {}}",
    )
    .unwrap();
    let s = a.schema("diff").unwrap();
    assert_eq!(s.shape(0), vec![1, 3, H, W]);
    assert_eq!(s.catalog.names(), vec!["run"]);
    assert!(f64s(&a.read("diff", 0).unwrap()).iter().all(|&x| x == 25.0));

    // cover joins stage on scenario (in cover's order: it comes first), and the years intersect
    let a = build(
        &dir,
        "gulfo_analysis: 1
inputs:
  stage: {href: d.gulfo, array: stage}
  cover: {href: d.gulfo, array: cover}
steps:
  - calculate: cover * 10 + stage + axis.year * 0
outputs: {x: {}}",
    )
    .unwrap();
    let s = a.schema("x").unwrap();
    assert_eq!(s.shape(0), vec![2, 2, H, W]);
    assert_eq!(s.catalog.names(), vec!["scenario", "run"]);
    let got = f64s(&a.read("x", 0).unwrap());
    let mut k = 0;
    for e in 0..2 {
        let se = 1 - e; // stage lists low first
        for (ys, yc) in [(1, 0), (2, 1)] {
            for i in 0..H * W {
                let want = if (e, yc, i) == (1, 0, 5) { f64::NAN } else { cover(e, yc, i) as f64 * 10.0 + stage(se, ys, i) };
                assert!(got[k] == want || (got[k].is_nan() && want.is_nan()), "{e} {ys} {i}: {} vs {want}", got[k]);
                k += 1;
            }
        }
    }

    // the base year against every year
    let a = build(
        &dir,
        "gulfo_analysis: 1
inputs: {cover: {href: d.gulfo, array: cover}}
steps: [{calculate: \"cover[year = 2021] * 10 + cover\"}]
outputs: {x: {}}",
    )
    .unwrap();
    let got = i64s(&a.read("x", 0).unwrap());
    assert_eq!(a.schema("x").unwrap().fill, Some(Scalar::Int(i64::MIN)));
    assert_eq!(got[(3 + 2) * H * W + 1], cover(1, 0, 1) * 10 + cover(1, 2, 1));
    // the missing base value makes the whole column missing
    assert_eq!(got[(3 + 2) * H * W + 5], i64::MIN);
}

#[test]
fn steps_mask_cast_select() {
    let dir = setup("steps");
    let a = build(
        &dir,
        "gulfo_analysis: 1
inputs:
  stage: {href: d.gulfo, array: stage, select: {scenario: [high], year: {min: 2021}}}
steps:
  - mask: value > 30
  - select: {cells: [[0, 2], [0, 1]]}
    as: west
  - calculate: \"coalesce(west, -1.0)\"
outputs:
  masked: {from: west}
  filled: {dtype: int16, saturate: true}",
    )
    .unwrap();
    let s = a.schema("masked").unwrap();
    assert_eq!(s.shape(0), vec![1, 2, H, W]);
    let got = f64s(&a.read("masked", 0).unwrap());
    let filled = i64s(&a.read("filled", 0).unwrap());
    let mut k = 0;
    for y in 1..3 {
        for r in 0..H {
            for c in 0..W {
                let v = stage(1, y, r * W + c);
                let keep = v > 30.0 && r < 2 && c < 1;
                assert!(if keep { got[k] == v } else { got[k].is_nan() }, "{y} {r} {c}");
                assert_eq!(filled[k], if keep { v.trunc() as i64 } else { -1 });
                k += 1;
            }
        }
    }
    assert_eq!(a.schema("filled").unwrap().fill, Some(Scalar::Int(-32768)));
    assert!(a.hash.starts_with("sha256:"));
}

#[test]
fn errors() {
    let dir = setup("errors");
    let cases = [
        ("steps: [{calculate: \"stage + cover2\"}]", "line 6, column 9 (/steps/0): undefined name \"cover2\""),
        ("steps: [{calculate: \"stage[scenario = 'mid']\"}]", "no entry has scenario = \"mid\""),
        ("steps: [{calculate: \"stage[year = 1999]\"}]", "no position 1999"),
        ("steps: [{calculate: \"stage = 'a'\"}]", "compare"),
        ("steps: [{calculate: \"stage + 0 * length(catalog.scenario)\"}]", "length"),
        ("steps: [{calculate: \"where(stage > 0, catalog.scenario)\"}]", "string values"),
        ("steps: [{cast: {of: elev, dtype: int8}}]", "step 1 (cast): value -500 is out of the range of int8"),
    ];
    for (steps, msg) in cases {
        let y = format!(
            "gulfo_analysis: 1
inputs:
  stage: {{href: d.gulfo, array: stage, select: {{run: 7}}}}
  stage2: {{href: d.gulfo, array: stage, select: {{run: [7]}}}}
  elev: {{href: d.gulfo, array: elev}}
{steps}
outputs: {{o: {{}}}}"
        );
        let e = match build(&dir, &y) {
            Err(e) => e.to_string(),
            Ok(a) => a.read("o", 0).map(|_| "no error".to_string()).unwrap_or_else(|e| e.to_string()),
        };
        assert!(e.contains(msg), "{steps}: {e}");
    }
}

fn reduce(dir: &Path, input: &str, step: &str) -> gulfo::Result<plan::Analysis> {
    build(
        dir,
        &format!(
            "gulfo_analysis: 1
inputs:
  x: {{href: d.gulfo, array: {input}}}
steps:
  - reduce: {step}
outputs:
  r: {{}}"
        ),
    )
}

#[test]
fn reduce_entries() {
    let dir = setup("reduce-entries");
    let n = H * W;
    let a = reduce(&dir, "stage", "{by: [], aggregate: mean}").unwrap();
    let s = a.schema("r").unwrap();
    assert_eq!((s.dtype, s.shape(0)), (DType::Float64, vec![1, 3, H, W]));
    assert_eq!(s.catalog.names(), vec!["run"]);
    let got = f64s(&a.read("r", 0).unwrap());
    for y in 0..3 {
        for i in 0..n {
            assert_eq!(got[y * n + i], (stage(0, y, i) + stage(1, y, i)) / 2.0);
        }
    }
    // over is the complement of by
    let b = reduce(&dir, "stage", "{over: [scenario], aggregate: max}").unwrap();
    assert_eq!(f64s(&b.read("r", 0).unwrap()), (0..3 * n).map(|k| stage(1, k / n, k % n)).collect::<Vec<_>>());
    // weights from a map of catalog values
    let c = reduce(&dir, "stage", "{by: [], aggregate: mean, weight: {scenario: {low: 1, high: 3}}}").unwrap();
    let got = f64s(&c.read("r", 0).unwrap());
    for (k, g) in got.iter().enumerate() {
        let (y, i) = (k / n, k % n);
        assert!((g - (stage(0, y, i) + 3.0 * stage(1, y, i)) / 4.0).abs() < 1e-12);
    }
    // grouping by a column keeps each group
    let d = reduce(&dir, "cover", "{by: [scenario], aggregate: count}").unwrap();
    let s = d.schema("r").unwrap();
    assert_eq!((s.dtype, s.shape(0)[0]), (DType::Int64, 2));
    let got = i64s(&d.read("r", 0).unwrap());
    assert_eq!(got.iter().filter(|&&v| v == 0).count(), 1);
    assert_eq!(got[3 * n + 5], 0);
}

#[test]
fn reduce_axis() {
    let dir = setup("reduce-axis");
    let n = H * W;
    let a = reduce(&dir, "stage", "{axis: year, aggregate: sum}").unwrap();
    let s = a.schema("r").unwrap();
    assert_eq!((s.dtype, s.shape(0)), (DType::Float64, vec![2, H, W]));
    let got = f64s(&a.read("r", 0).unwrap());
    for e in 0..2 {
        for i in 0..n {
            assert_eq!(got[e * n + i], (0..3).map(|y| stage(e, y, i)).sum::<f64>());
        }
    }
    // integer sums stay integers; the missing value is skipped
    let b = reduce(&dir, "cover", "{axis: year, aggregate: sum}").unwrap();
    assert_eq!(b.schema("r").unwrap().dtype, DType::Int64);
    let got = i64s(&b.read("r", 0).unwrap());
    for e in 0..2 {
        for i in 0..n {
            let want: i64 = (0..3).filter(|&y| (e, y, i) != (1, 0, 5)).map(|y| cover(e, y, i)).sum();
            assert_eq!(got[e * n + i], want);
        }
    }
    // min_count leaves too-sparse sums missing
    let c = reduce(&dir, "cover", "{axis: year, aggregate: sum, min_count: 3}").unwrap();
    let fill = c.schema("r").unwrap().fill;
    let got = c.read("r", 0).unwrap();
    assert_eq!(Some(got.data.scalar(n + 5)), fill);
    // binned: the new axis is sorted when its keys increase
    let d = reduce(&dir, "cover", "{axis: year, to: {name: late, key: year >= 2022}, aggregate: max}").unwrap();
    let s = d.schema("r").unwrap();
    assert_eq!((s.dtype, s.shape(0)), (DType::Int8, vec![2, 2, H, W]));
    assert_eq!(s.axes[0].name, "late");
    let got = i64s(&d.read("r", 0).unwrap());
    for e in 0..2 {
        for i in 0..n {
            let early = if (e, i) == (1, 5) { -1 } else { cover(e, 0, i) };
            assert_eq!(got[(e * 2) * n + i], early);
            assert_eq!(got[(e * 2 + 1) * n + i], cover(e, 1, i).max(cover(e, 2, i)));
        }
    }
    // argmax gives the axis's values
    let f = reduce(&dir, "stage", "{axis: year, aggregate: argmax}").unwrap();
    assert_eq!(f.schema("r").unwrap().dtype, DType::Int64);
    assert!(i64s(&f.read("r", 0).unwrap()).iter().all(|&v| v == 2022));
}

#[test]
fn reduce_errors() {
    let dir = setup("reduce-errors");
    for (step, msg) in [
        ("{by: [], aggregate: max, weight: run}", "ignores weights"),
        ("{by: [], aggregate: argmin}", "give \"axis\""),
        ("{axis: depth, aggregate: sum}", "no axis"),
        ("{by: [], aggregate: median}", "median"),
    ] {
        let e = reduce(&dir, "stage", step).err().unwrap_or_else(|| panic!("{step} built")).to_string();
        assert!(e.contains(msg), "{step}: {e}");
    }
}

#[test]
fn blocks_match_one_region() {
    let dir = setup("blocks");
    let doc = |chunks: &str| {
        format!(
            "gulfo_analysis: 1
inputs:
  stage: {{href: d.gulfo, array: stage}}
  cover: {{href: d.gulfo, array: cover}}
steps:
  - calculate: stage * cover
  - reduce: {{by: [], aggregate: mean}}
outputs:
  r: {{{chunks}}}"
        )
    };
    let one = build(&dir, &doc("")).unwrap();
    let many = build(&dir, &doc("chunks: [1, 1, 1, 1]")).unwrap();
    assert_eq!(f64s(&one.read("r", 0).unwrap()), f64s(&many.read("r", 0).unwrap()));
    // positions out of order and repeated, across blocks
    let idx = vec![vec![0], vec![1, 0, 1], vec![2, 0], vec![1, 0, 1]];
    let a = f64s(&one.read_positions("r", &idx, 0).unwrap());
    let b = f64s(&many.read_positions("r", &idx, 0).unwrap());
    assert_eq!(a.len(), 18);
    assert!(a.iter().zip(&b).all(|(x, y)| x.to_bits() == y.to_bits()));
    let full = f64s(&one.read("r", 0).unwrap());
    let at = |y: usize, r: usize, c: usize| full[(y * H + r) * W + c];
    let mut k = 0;
    for &y in &idx[1] {
        for &r in &idx[2] {
            for &c in &idx[3] {
                assert_eq!(a[k].to_bits(), at(y, r, c).to_bits());
                k += 1;
            }
        }
    }
}
