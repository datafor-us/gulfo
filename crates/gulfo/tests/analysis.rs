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
    let mut spec = ArraySpec::new(DType::Float32, &[1, 3, H, W]).axis("year", ints("year", &[2020, 2021, 2022]), Some(true));
    spec.attrs = json!({
        "units": "m",
        "dimensions": [{"name": "scenario", "labels": [{"value": "low", "label": "Low"}]}, "year", "run"],
        "default": {"scenario": "low", "year": 2021},
        "style": {"type": "ramp", "stops": [[0, "#000000"], [1, "#ffffff"]]},
    });
    f.create_array("stage", spec).unwrap();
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
    let mut spec =
        ArraySpec::new(DType::Int8, &[1, 3, H, W]).fill(Scalar::Int(-1)).axis("year", ints("year", &[2021, 2022, 2023]), Some(true));
    spec.attrs =
        json!({"dimensions": [{"name": "scenario", "long_name": "Cover scenario"}], "default": {"scenario": "high", "year": 2023}});
    f.create_array("cover", spec).unwrap();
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
    let r = plan::Paths::new(dir.to_path_buf(), Arc::new(Grids::none()), None);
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
fn outputs_inherit_display_attrs() {
    let dir = setup("display");
    let a = build(
        &dir,
        "gulfo_analysis: 1
inputs:
  stage: {href: d.gulfo, array: stage}
  cover: {href: d.gulfo, array: cover}
steps:
  - calculate: stage * cover
    as: sc
  - calculate: cover * stage
    as: cs
  - reduce: {axis: year, aggregate: max}
outputs:
  sc: {from: sc}
  cs: {from: cs}
  peak: {attrs: {units: m, default: {run: 7}}}
  same: {from: stage}",
    )
    .unwrap();
    let attrs = |o: &str| a.schema(o).unwrap().attrs.clone();
    let low = json!({"name": "scenario", "labels": [{"value": "low", "label": "Low"}]});
    let cover = json!({"name": "scenario", "long_name": "Cover scenario"});
    // the first operand gives each name; style and units don't carry over
    assert_eq!(attrs("sc"), json!({"dimensions": [low, "year", "run"], "default": {"scenario": "low", "year": 2021}}));
    assert_eq!(attrs("cs"), json!({"dimensions": [cover, "year", "run"], "default": {"scenario": "high", "year": 2023}}));
    // only kept names; the output's own keys win
    assert_eq!(attrs("peak"), json!({"units": "m", "dimensions": [cover, "run"], "default": {"run": 7}}));
    // a passed-through input keeps its attrs
    assert_eq!(attrs("same")["style"]["type"], json!("ramp"));
    assert_eq!(attrs("same")["units"], json!("m"));
}

#[test]
fn outputs_credit_their_inputs() {
    let dir = setup("credits");
    let (a, b) = (json!({"text": "A", "url": "https://a.example/"}), json!("B"));
    std::fs::copy(dir.join("d.gulfo"), dir.join("e.gulfo")).unwrap();
    for (file, credit) in [("d.gulfo", &a), ("e.gulfo", &json!([b, a]))] {
        let mut f = File::open_append(dir.join(file), &gulfo::Grids::none()).unwrap();
        f.attrs_mut()["attribution"] = credit.clone();
        f.array_mut("cover").unwrap().attrs["attribution"] = json!("C");
        f.close().unwrap();
    }
    let doc = |attrs: &str| {
        format!(
            "gulfo_analysis: 1
{attrs}inputs:
  d: {{href: d.gulfo, array: stage}}
  e: {{href: e.gulfo, array: stage}}
  c: {{href: d.gulfo, array: cover}}
steps:
  - calculate: d - e
    as: de
  - calculate: c * d
    as: cd
outputs:
  own: {{from: d, attrs: {{attribution: Mine}}}}
  same: {{from: d}}
  de: {{from: de}}
  cd: {{from: cd}}
  cover: {{from: c}}"
        )
    };
    let x = build(&dir, &doc("")).unwrap();
    let of = |o: &str| x.schema(o).unwrap().attrs["attribution"].clone();
    assert_eq!(of("own"), json!("Mine"));
    // an array's comes before its file's; each is given once
    assert_eq!((of("same"), of("de"), of("cd"), of("cover")), (a.clone(), json!([a, b]), json!(["C", a]), json!("C")));
    // the analysis's own holds for all its outputs
    let x = build(&dir, &doc("attrs: {attribution: Us}\n")).unwrap();
    assert!(x.schema("de").unwrap().attrs.get("attribution").is_none());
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
fn reduce_spread() {
    let dir = setup("reduce-spread");
    let n = H * W;
    // a dimension that is an axis
    let a = reduce(&dir, "stage", "{dimension: year, aggregate: range}").unwrap();
    let s = a.schema("r").unwrap();
    assert_eq!((s.dtype, s.shape(0)), (DType::Float64, vec![2, H, W]));
    assert!(f64s(&a.read("r", 0).unwrap()).iter().all(|&v| v == 5.0));
    let b = reduce(&dir, "stage", "{dimension: year, aggregate: std}").unwrap();
    let want = (12.5f64 / 3.0).sqrt();
    assert!(f64s(&b.read("r", 0).unwrap()).iter().all(|&v| (v - want).abs() < 1e-12));
    // a dimension that is a catalog column
    let c = reduce(&dir, "stage", "{dimension: scenario, aggregate: range}").unwrap();
    let s = c.schema("r").unwrap();
    assert_eq!((s.dtype, s.shape(0)), (DType::Float64, vec![1, 3, H, W]));
    assert_eq!(s.catalog.names(), vec!["run"]);
    assert!(f64s(&c.read("r", 0).unwrap()).iter().all(|&v| v == 25.0));
    // weighted population std: weights 1 and 3, 25 apart
    let d = reduce(&dir, "stage", "{dimension: scenario, aggregate: std, weight: {scenario: {low: 1, high: 3}}}").unwrap();
    let want = 117.1875f64.sqrt();
    assert!(f64s(&d.read("r", 0).unwrap()).iter().all(|&v| (v - want).abs() < 1e-12));
    // integer ranges stay integers and skip missing values; one value gives 0
    let e = reduce(&dir, "cover", "{dimension: year, aggregate: range}").unwrap();
    assert_eq!(e.schema("r").unwrap().dtype, DType::Int64);
    let got = i64s(&e.read("r", 0).unwrap());
    for k in 0..2 {
        for i in 0..n {
            let v: Vec<i64> = (0..3).filter(|&y| (k, y, i) != (1, 0, 5)).map(|y| cover(k, y, i)).collect();
            assert_eq!(got[k * n + i], v.iter().max().unwrap() - v.iter().min().unwrap());
        }
    }
    let f = reduce(&dir, "cover", "{by: [], aggregate: std}").unwrap();
    let got = f64s(&f.read("r", 0).unwrap());
    assert_eq!(got[5], 0.0);
    assert_eq!(got[n + 5], (cover(0, 1, 5) - cover(1, 1, 5)).abs() as f64 / 2.0);
}

#[test]
fn reduce_errors() {
    let dir = setup("reduce-errors");
    for (step, msg) in [
        ("{by: [], aggregate: max, weight: run}", "ignores weights"),
        ("{by: [], aggregate: argmin}", "give \"axis\""),
        ("{axis: depth, aggregate: sum}", "no axis"),
        ("{by: [], aggregate: median}", "median"),
        ("{dimension: depth, aggregate: std}", "neither a catalog column nor an axis"),
        ("{dimension: year, axis: year, aggregate: std}", "exactly one"),
        ("{by: [], aggregate: range, weight: run}", "ignores weights"),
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

/// Opens inputs as `Paths` does, keeping the files so their reads can be counted.
struct Tracking {
    paths: plan::Paths,
    files: std::sync::Mutex<Vec<Arc<File>>>,
}

impl plan::Resolver for Tracking {
    fn dataset(&self, id: &str) -> gulfo::Result<Arc<dyn plan::Dataset>> {
        self.paths.dataset(id)
    }
    fn href(&self, href: &str) -> gulfo::Result<Arc<dyn plan::Dataset>> {
        let f = Arc::new(File::open(self.paths.base.join(href), &self.paths.grids)?);
        self.files.lock().unwrap().push(f.clone());
        Ok(f)
    }
    fn grid(&self, fingerprint: &str) -> gulfo::Result<Arc<gulfo::grid::Grid>> {
        self.paths.grid(fingerprint)
    }
    fn record(&self, id: &str) -> gulfo::Result<serde_json::Value> {
        self.paths.record(id)
    }
    fn crosswalk(
        &self,
        a: &Arc<gulfo::grid::Grid>,
        b: &Arc<gulfo::grid::Grid>,
        name: Option<&str>,
    ) -> gulfo::Result<Option<gulfo::crosswalk::Crosswalk>> {
        self.paths.crosswalk(a, b, name)
    }
}

/// Reads of a selection touch only the input chunks it needs (ANALYSIS §6).
#[test]
fn reads_push_down() {
    const S: usize = 64;
    let dir = scratch("analysis-pushdown");
    let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, S as f64 * 10.0, 0.0, -10.0], (S, S), None, None).unwrap();
    let mut f = File::create(dir.join("p.gulfo"), NewGrid::Regular(g), json!({}), false).unwrap();
    // 4 entries x 2 years; chunks of one entry, both years and 16 x 16 cells: 16 per entry
    f.create_array("v", ArraySpec::new(DType::Float32, &[1, 2, 16, 16]).axis("year", ints("year", &[2030, 2040]), Some(true))).unwrap();
    let v: Vec<f32> = (0..4 * 2 * S * S).map(|i| (i % 97) as f32).collect();
    let cat = table(vec![strings("scenario", &["a", "a", "b", "b"])]);
    f.array_mut("v").unwrap().append(&cat, Some(&NdArray::new(vec![4, 2, S, S], Data::Float32(v)).unwrap())).unwrap();
    f.close().unwrap();
    let doc = "gulfo_analysis: 1
inputs:
  v: {href: p.gulfo, array: v}
steps:
  - select: {scenario: b}
  - calculate: v * 2
outputs:
  out: {}";
    // reads of the input by an analysis read at `idx`, on a newly opened input
    let analysis_reads = |idx: &[Vec<usize>]| {
        let t = Tracking { paths: plan::Paths::new(dir.clone(), Arc::new(Grids::none()), None), files: Default::default() };
        let a = plan::build(doc::parse(doc, false).unwrap(), &t, &Map::new()).unwrap();
        let file = t.files.lock().unwrap()[0].clone();
        let r0 = file.source().stats().reads;
        let out = a.read_positions("out", idx, 0).unwrap();
        (file.source().stats().reads - r0, out.shape)
    };
    // reads by a direct read of the input at `idx`
    let direct_reads = |idx: &[Vec<usize>]| {
        let file = File::open(dir.join("p.gulfo"), &Grids::none()).unwrap();
        let r0 = file.source().stats().reads;
        file.array("v").unwrap().read_positions(idx, 0).unwrap();
        file.source().stats().reads - r0
    };
    let (rows, cols): (Vec<usize>, Vec<usize>) = ((10..30).collect(), (14..34).collect());
    let all: Vec<usize> = (0..S).collect();
    // one entry of scenario b (the input's entry 3), one year, a window across 2 x 2 chunks
    let (window, shape) = analysis_reads(&[vec![1], vec![0], rows.clone(), cols.clone()]);
    assert_eq!(shape, [1, 1, 20, 20]);
    assert_eq!(window, direct_reads(&[vec![3], vec![0], rows, cols]));
    // the whole output: the input's entries 2 and 3
    let (whole, _) = analysis_reads(&[vec![0, 1], vec![0, 1], all.clone(), all.clone()]);
    assert_eq!(whole, direct_reads(&[vec![2, 3], vec![0, 1], all.clone(), all]));
    assert!(window * 4 < whole, "{window} reads for a window, {whole} for all");
    let _ = std::fs::remove_dir_all(&dir);
}

fn with_params(dir: &Path, params: &str, body: &str, values: serde_json::Value) -> gulfo::Result<plan::Analysis> {
    let text =
        format!("gulfo_analysis: 1\nparams:\n{params}\ninputs:\n  x: {{href: d.gulfo, array: stage}}\nsteps:\n{body}\noutputs:\n  r: {{}}");
    let d = doc::parse(&text, false)?;
    let r = plan::Paths::new(dir.to_path_buf(), Arc::new(Grids::none()), None);
    plan::build(d, &r, values.as_object().unwrap())
}

#[test]
fn values_parameters() {
    let dir = setup("values");
    let n = H * W;
    let ys = "  ys: {type: values, of: x.year}";
    // in a selector, in a select step, and through a dimension parameter
    for (params, body) in [
        (ys.to_string(), "  - calculate: \"x[year in $ys]\""),
        (ys.to_string(), "  - select: {year: $ys}"),
        (format!("{ys}\n  d: {{type: dimension, of: x, default: year}}"), "  - calculate: \"x[$d in $ys]\""),
    ] {
        let a = with_params(&dir, &params, body, json!({"ys": [2020, 2022]})).unwrap();
        let s = a.schema("r").unwrap();
        assert_eq!((s.shape(0), s.axes[0].len()), (vec![2, 2, H, W], 2), "{body}");
        // entry 1 (high), year 2022
        let got = f64s(&a.read("r", 0).unwrap());
        assert_eq!(got[3 * n + 4], stage(1, 2, 4), "{body}");
    }
    // on a catalog column, then a mean over the chosen values
    let a = with_params(
        &dir,
        "  ss: {type: values, of: x.scenario}",
        "  - select: {where: \"scenario in $ss\"}\n  - reduce: {dimension: scenario, aggregate: mean}",
        json!({"ss": ["high"]}),
    )
    .unwrap();
    assert_eq!(f64s(&a.read("r", 0).unwrap())[0], stage(1, 0, 0));
    // the values are checked
    for (body, v, msg) in [
        ("  - select: {year: $ys}", json!({"ys": []}), "at least one value"),
        ("  - select: {year: $ys}", json!({"ys": [2020, 2020]}), "listed twice"),
        ("  - select: {year: $ys}", json!({"ys": [2019]}), "2019 is not a value of \"year\""),
        ("  - select: {year: $ys}", json!({"ys": 2020}), "expected a list"),
        ("  - calculate: \"x[year = $ys]\"", json!({"ys": [2020]}), "use it after \"in\""),
    ] {
        let e = with_params(&dir, ys, body, v.clone()).err().unwrap_or_else(|| panic!("{v} built")).to_string();
        assert!(e.contains(msg), "{v}: {e}");
    }
}

#[test]
fn after_parameters() {
    let dir = setup("after");
    let params = "  a: {type: value, of: x.year, after: b}\n  b: {type: value, of: x.year}";
    let body = "  - calculate: \"x[year = $a] - x[year = $b]\"";
    let a = with_params(&dir, params, body, json!({"a": 2022, "b": 2020})).unwrap();
    assert!(f64s(&a.read("r", 0).unwrap()).iter().all(|&v| v == 5.0));
    for v in [json!({"a": 2020, "b": 2022}), json!({"a": 2021, "b": 2021})] {
        let e = with_params(&dir, params, body, v.clone()).err().unwrap().to_string();
        assert!(e.contains("must come after") && e.contains("\"b\""), "{v}: {e}");
    }
    // `after` names another value parameter of the same column or axis
    for (params, msg) in [
        ("  a: {type: value, of: x.year, after: c}\n  b: {type: value, of: x.year}", "no parameter \"c\""),
        ("  a: {type: value, of: x.year, after: b}\n  b: {type: value, of: x.scenario}", "same \"of\""),
        ("  a: {type: value, of: x.year, after: a}", "another value parameter"),
        ("  a: {type: int, after: b}\n  b: {type: int}", "only value parameters"),
    ] {
        let e = with_params(&dir, params, body, json!({})).err().unwrap().to_string();
        assert!(e.contains(msg), "{params}: {e}");
    }
}
