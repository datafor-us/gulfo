//! Helpers shared by the writer tests here and the C ABI tests (`gulfo-c`, through `#[path]`):
//! the test data, the Rust writer sessions the other writers mirror, and a summary of what
//! the reader sees in a file.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use gulfo::data::{DType, Data, NdArray, Scalar};
use gulfo::overview::Method;
use gulfo::table::{ColType, Column, Table, Values};
use gulfo::{ArraySpec, File, Grid, GridSource, Grids, NewGrid, RegularGrid};

pub fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

pub fn topo() -> PathBuf {
    repo().join("conformance/files/topo.grid.gulfo")
}

pub fn grids() -> Grids {
    Grids::new(vec![GridSource::path(topo())])
}

/// A fresh scratch directory for one test.
pub fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("gulfo-writer-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

// --- data, as in the Python script ---------------------------------------------------------------

pub fn v_data(e0: usize, n: usize, ys: &[usize], r0: usize, h: usize, c0: usize, w: usize) -> NdArray {
    let mut out = Vec::with_capacity(n * ys.len() * h * w);
    for e in e0..e0 + n {
        for &y in ys {
            for r in r0..r0 + h {
                for c in c0..c0 + w {
                    let v = ((e * 7 + y * 13 + r * 31 + c * 17) % 1000) as f32 / 10.0;
                    out.push(if e == 1 && r < 64 && c < 64 { f32::NAN } else { v });
                }
            }
        }
    }
    NdArray::new(vec![n, ys.len(), h, w], Data::Float32(out)).unwrap()
}

pub fn n_data(e0: usize, n: usize, h: usize, w: usize) -> NdArray {
    let mut out = Vec::with_capacity(n * h * w);
    for e in e0..e0 + n {
        for r in 0..h {
            for c in 0..w {
                out.push(if (r + c) % 5 == 0 { -1 } else { ((e * 5 + r * 3 + c) % 200) as i16 });
            }
        }
    }
    NdArray::new(vec![n, h, w], Data::Int16(out)).unwrap()
}

pub fn w_data(e0: usize, n: usize, k: usize, m: usize) -> NdArray {
    let mut out = Vec::with_capacity(n * k * m);
    for e in e0..e0 + n {
        for j in 0..k {
            for i in 0..m {
                out.push(if i % 9 == 0 { f64::NAN } else { ((e * 11 + j * 7 + i * 13) % 500) as f64 / 4.0 });
            }
        }
    }
    NdArray::new(vec![n, k, m], Data::Float64(out)).unwrap()
}

pub fn mask() -> Vec<bool> {
    (0..300).flat_map(|r| (0..200).map(move |c| !(r >= 250 && c >= 150) && (r * 3 + c) % 11 != 0)).collect()
}

pub fn ints(name: &str, v: &[i64]) -> Column {
    Column::new(name, ColType::Prim(DType::Int64), Values::Prim(Data::Int64(v.to_vec())))
}

pub fn strings(name: &str, v: &[&str]) -> Column {
    Column::new(
        name,
        ColType::String,
        Values::Bytes { lens: v.iter().map(|x| x.len() as i32).collect(), data: v.iter().flat_map(|x| x.bytes()).collect() },
    )
}

pub fn table(columns: Vec<Column>) -> Table {
    Table { rows: columns[0].len(), columns }
}

// --- writing, as in the Python script ------------------------------------------------------------

pub fn write_regular(p: &Path, stream: bool) {
    let g = RegularGrid::new("EPSG:32615", [10.0, 0.0, 0.0, 0.0, -10.0, 3000.0], (300, 200), Some(mask()), None).unwrap();
    let mut f = File::create(p, NewGrid::Regular(g), json!({"title": "t"}), stream).unwrap();
    f.create_array(
        "v",
        ArraySpec::new(DType::Float32, &[1, 2, 64, 64]).axis("year", ints("year", &[2020, 2030, 2040]), None).overview(Method::Mean),
    )
    .unwrap();
    f.create_array("n", ArraySpec::new(DType::Int16, &[2, 128, 128]).fill(Scalar::Int(-1)).overview(Method::Max)).unwrap();
    let v = f.array_mut("v").unwrap();
    v.append(&table(vec![strings("scenario", &["a", "b"]), ints("n", &[1, 2])]), Some(&v_data(0, 2, &[0, 1, 2], 0, 300, 0, 200))).unwrap();
    f.array_mut("n").unwrap().append(&table(vec![ints("id", &[1, 2, 3])]), Some(&n_data(0, 3, 300, 200))).unwrap();
    let v = f.array_mut("v").unwrap();
    v.append(&table(vec![strings("scenario", &["c"]), ints("n", &[3])]), None).unwrap();
    v.write(&v_data(2, 1, &[0, 1, 2], 100, 40, 30, 50), 2, &[], (100, 30)).unwrap();
    v.write(&v_data(2, 1, &[1], 5, 10, 5, 10), 2, &[("year", 1)], (5, 5)).unwrap();
    v.extend_axis("year", &ints("year", &[2050])).unwrap();
    v.write(&v_data(0, 1, &[3], 0, 300, 0, 200), 0, &[("year", 3)], (0, 0)).unwrap();
    f.close().unwrap();
}

pub fn append_regular(p: &Path) {
    append_regular_with(p, None, false);
}

/// The append session, compacting in place on close per `threshold` and `merge_full`.
pub fn append_regular_with(p: &Path, threshold: Option<f64>, merge_full: bool) {
    let mut f = File::open_append(p, &Grids::none()).unwrap();
    f.compact_threshold = threshold;
    f.merge_full = merge_full;
    let v = f.array_mut("v").unwrap();
    v.append(&table(vec![strings("scenario", &["d"]), ints("n", &[4])]), Some(&v_data(3, 1, &[0, 1, 2, 3], 0, 300, 0, 200))).unwrap();
    v.write(&v_data(1, 1, &[3], 200, 64, 64, 64), 1, &[("year", 3)], (200, 64)).unwrap();
    f.close().unwrap();
}

pub fn write_irregular(p: &Path, how: &str) {
    let g = File::open(topo(), &Grids::none()).unwrap().grid.clone();
    let ng = match how {
        "embed" => NewGrid::Embed(g),
        "reference" => NewGrid::Reference(g),
        _ => {
            let Grid::Irregular(ig) = &*g else { panic!("not irregular") };
            let ids: Vec<i64> = ig.ids(0).unwrap().into_iter().step_by(3).collect();
            NewGrid::Subset(g.clone(), ids)
        }
    };
    let mut f = File::create(p, ng, json!({}), false).unwrap();
    let m = f.grid.spatial_shape(0)[0];
    let k = Column::new("k", ColType::String, strings("k", &["x", "z", "y"]).values);
    let mut spec = ArraySpec::new(DType::Float64, &[1, 2, 64]).axis("k", k, None);
    if how != "subset" {
        spec = spec.overview(Method::Mean);
    }
    let w = f.create_array("w", spec).unwrap();
    w.append(&table(vec![ints("run", &[10, 20])]), Some(&w_data(0, 2, 3, m))).unwrap();
    f.close().unwrap();
}

/// What the Rust reader sees in a file, for comparison with another file and with Python's
/// summary: per array, each level's shape and data hash, the coverage rows and the
/// catalog's digest.
pub fn rust_summary(p: &Path) -> Value {
    let f = File::open(p, &grids()).unwrap();
    let mut arrays = serde_json::Map::new();
    for a in &f.arrays {
        let levels: Vec<Value> = (0..=a.levels)
            .map(|lv| {
                let d = a.read(lv).unwrap();
                json!([d.shape, hex(&Sha256::digest(d.data.to_le_bytes()))])
            })
            .collect();
        let cat = a.catalog().unwrap();
        arrays.insert(
            a.name.clone(),
            json!({"levels": levels, "coverage": a.coverage().unwrap(),
                   "catalog": if cat.rows > 0 { Value::from(cat.digest().unwrap()) } else { Value::Null }}),
        );
    }
    json!({"fingerprint": f.grid.fingerprint(), "attrs": f.attrs(), "arrays": arrays})
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).unwrap().len()
}

/// A 4 × 5 coverage of unit squares (ids 100 + 7·i), with one overview level of 2 × 1
/// rectangles, as topology or as WKB polygons.
pub fn small_grid(topology: bool, origin: [f64; 2], area_scale: f64, attributes: bool) -> gulfo::NewIrregular {
    use gulfo::table::{ColType, Column, Values};
    use gulfo::{NewCells, NewLevel};
    let level = |w: f64, nx: usize, ny: usize, parent: Option<Vec<i32>>, ids: Vec<i64>| {
        let n = nx * ny;
        let mut rings = Vec::new();
        let (mut x0, mut y0, mut x1, mut y1, mut x, mut y) = (vec![], vec![], vec![], vec![], vec![], vec![]);
        for i in 0..n {
            let (cx, cy) = ((i % nx) as f64 * w, (i / nx) as f64);
            rings.push(vec![[cx, cy], [cx + w, cy], [cx + w, cy + 1.0], [cx, cy + 1.0], [cx, cy]]);
            x0.push(cx);
            y0.push(cy);
            x1.push(cx + w);
            y1.push(cy + 1.0);
            x.push(cx + w / 2.0);
            y.push(cy + 0.5);
        }
        let cells = if topology {
            NewCells::Topology {
                coords: rings.concat(),
                coord_ring: (0..n * 5).map(|i| i / 5).collect(),
                ring_part: (0..n).collect(),
                ring_face: (0..n).collect(),
                present: vec![true; n],
            }
        } else {
            NewCells::Wkb(rings.iter().map(|r| Some(gulfo::topology::to_wkb(&vec![vec![r.clone()]]))).collect())
        };
        NewLevel { ids, area: vec![w * area_scale; n], x, y, bounds: [x0, y0, x1, y1], parent, cells, attributes: vec![] }
    };
    let mut l0 = level(1.0, 4, 5, None, (0..20).map(|i| 100 + 7 * (19 - i)).collect());
    if attributes {
        let names: Vec<String> = (0..20).map(|i| format!("zone {}", i % 3)).collect();
        let lens = names.iter().map(|s| s.len() as i32).collect();
        l0.attributes.push(Column::new("zone", ColType::String, Values::Bytes { lens, data: names.concat().into_bytes() }));
    }
    let l1 = level(2.0, 2, 5, Some((0..20).map(|i| i / 2).collect()), (0..10).collect());
    gulfo::NewIrregular {
        crs: "EPSG:32615".into(),
        crs_epoch: None,
        topology: topology.then(|| json!({"quantum": 0.5, "origin": origin})),
        order: json!({"curve": "hilbert", "bits": 8, "bounds": [0.0, 0.0, 5.0, 5.0]}),
        group_rows: 4,
        levels: vec![l0, l1],
    }
}
