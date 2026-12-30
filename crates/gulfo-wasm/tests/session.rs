//! `session` on local files; the JavaScript side is tested in explorer/packages/client.

#[path = "../../gulfo/tests/common/mod.rs"]
mod common;

use std::sync::Arc;

use gulfo::data::{DType, Data};
use gulfo::{ArraySpec, Collection, File, Grid, GridSource, Grids, HttpOptions, LibraryOptions, NewGrid, ReadOptions};
use gulfo_wasm::session::{Session, crs, styles};
use serde_json::{Value, json};

fn library(name: &str) -> std::path::PathBuf {
    let d = common::scratch(name);
    common::write_regular(&d.join("reg.gulfo"), false);
    std::fs::copy(common::topo(), d.join("topo.grid.gulfo")).unwrap();
    common::write_irregular(&d.join("irr.gulfo"), "reference");
    common::write_irregular(&d.join("sub.gulfo"), "subset");
    let o = LibraryOptions { title: Some("Test".into()), ..LibraryOptions::default() };
    gulfo::write_library(&d, &o).unwrap();
    d
}

fn read(s: &Session, req: Value) -> Value {
    let v = s.state(&req).unwrap();
    assert!(v["read"].is_object(), "{v}");
    v["read"].clone()
}

#[test]
fn libraries_describe_themselves_and_their_datasets() {
    let d = library("wasm-library");
    let s = Session::open(d.to_str().unwrap(), &[], HttpOptions::default()).unwrap();
    let i = s.info();
    assert_eq!((&i["kind"], &i["title"], &i["served"]), (&json!("library"), &json!("Test"), &json!(false)), "{i}");
    assert!(i["library"]["datasets"].is_number(), "{i}");
    let a = s.about("reg", "v").unwrap();
    assert_eq!(a["dataset"]["record"]["id"], "reg");
    assert_eq!(a["array"]["dtype"], "float32");
    assert_eq!(a["array"]["shape"], json!([3, 4, 300, 200]));
    let dims: Vec<&str> = a["dims"].as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap()).collect();
    assert_eq!(dims, ["entry", "year", "y", "x"]);
    assert_eq!(a["dims"][1]["values"], json!([2020, 2030, 2040, 2050]));
    assert_eq!(a["catalog"]["columns"][0]["values"], json!(["a", "b", "c"]));
    let c = a["array"]["coverage"].as_f64().unwrap();
    assert!(c > 0.0 && c < 1.0, "{c}");
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn regular_grids_have_an_extent_and_no_cells() {
    let d = library("wasm-regular");
    let s = Session::open(d.join("reg.gulfo").to_str().unwrap(), &[], HttpOptions::default()).unwrap();
    let id = s.state(&json!({"array": "v"})).unwrap()["selection"]["dataset"].as_str().unwrap_or_default().to_string();
    let g = s.grid(&id, "v").unwrap();
    assert_eq!(g["extent"], json!([0.0, 0.0, 2000.0, 3000.0]));
    assert_eq!(g["sizes"][0], 10.0);
    assert_eq!(g["crs"]["epsg"], 32615);
    assert!(g["crs"]["proj4"].as_str().unwrap().contains("+proj="), "{g}");
    assert!(s.cells(&id, "v", 0, None).is_err());
    assert!(s.ids(&id, "v", 0).is_err());
    std::fs::remove_dir_all(d).unwrap();
}

/// The shapes of a subset are those of its cells in the whole grid.
#[test]
fn meshes_number_cells_as_the_array_does() {
    let d = library("wasm-cells");
    let s = Session::open(d.to_str().unwrap(), &[], HttpOptions::default()).unwrap();
    let (all, sub) = (s.cells("irr", "w", 0, None).unwrap(), s.cells("sub", "w", 0, None).unwrap());
    let (ids, some) = (s.ids("irr", "w", 0).unwrap(), s.ids("sub", "w", 0).unwrap());
    assert_eq!((all.cells, sub.cells), (ids.len(), some.len()));
    assert_eq!(some, ids.iter().copied().step_by(3).collect::<Vec<_>>());
    let rings = |m: &gulfo_wasm::session::Mesh, cell: usize| -> Vec<(u8, Vec<[f64; 2]>)> {
        (0..m.ends.len())
            .filter(|&i| m.cell[i] as usize == cell)
            .map(|i| {
                let a = if i == 0 { 0 } else { m.ends[i - 1] as usize };
                let p = (a..m.ends[i] as usize).map(|k| [0, 1].map(|j| (f64::from(m.xy[2 * k + j]) + m.origin[j]).round()));
                (m.hole[i], p.collect())
            })
            .collect()
    };
    for i in 0..some.len() {
        assert_eq!(rings(&sub, i), rings(&all, 3 * i), "cell {i}");
    }
    let b = all.bounds.unwrap();
    assert!(b[0] < all.origin[0] && all.origin[0] < b[2]);
    // in another CRS
    let m = s.cells("irr", "w", 0, Some("EPSG:3857")).unwrap();
    assert_eq!(m.ends.len(), all.ends.len());
    assert_ne!(m.origin, all.origin);
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn attributes_are_of_the_arrays_own_cells() {
    let d = common::scratch("wasm-attributes");
    let g = NewGrid::Irregular(common::small_grid(false, [0.0, 0.0], 1.0, true));
    let f = File::create(d.join("grid.gulfo"), g, json!({}), false).unwrap();
    let grid = f.grid.clone();
    f.close().unwrap();
    let Grid::Irregular(whole) = &*grid else { panic!("not irregular") };
    let ids = whole.ids(0).unwrap();
    let some: Vec<i64> = ids.iter().copied().step_by(3).collect();
    for (name, g) in [("all", NewGrid::Embed(grid.clone())), ("some", NewGrid::Subset(grid.clone(), some.clone()))] {
        let mut f = File::create(d.join(format!("{name}.gulfo")), g, json!({}), false).unwrap();
        f.create_array("a", ArraySpec::new(DType::Float64, &[1, 64])).unwrap();
        f.close().unwrap();
    }
    let grids = [d.join("grid.gulfo").to_string_lossy().into_owned()];
    let open = |name: &str| Session::open(d.join(format!("{name}.gulfo")).to_str().unwrap(), &grids, HttpOptions::default()).unwrap();
    let zone = |id: i64| json!(format!("zone {}", (19 - (id - 100) / 7) % 3));
    let s = open("all");
    let all = s.attributes("", "a", 0, None, None).unwrap();
    assert_eq!(all, json!({"zone": ids.iter().map(|&i| zone(i)).collect::<Vec<_>>()}));
    // the second time from memory
    assert_eq!(
        s.attributes("", "a", 0, Some(&[5, 2]), Some(&["zone".into(), "area".into()])).unwrap(),
        json!({"zone": [zone(ids[5]), zone(ids[2])]})
    );
    assert_eq!(s.attributes("", "a", 0, None, Some(&[])).unwrap(), json!({}));
    assert!(s.attributes("", "a", 0, Some(&[20]), None).is_err());
    // overview cells have none
    assert_eq!(s.attributes("", "a", 1, None, None).unwrap(), json!({}));
    let s = open("some");
    assert_eq!(s.attributes("", "a", 0, None, None).unwrap(), json!({"zone": some.iter().map(|&i| zone(i)).collect::<Vec<_>>()}));
    assert!(s.attributes("", "a", 0, Some(&[some.len()]), None).is_err());
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn series_run_along_axes_and_catalog_columns() {
    let d = library("wasm-series");
    let s = Session::open(d.to_str().unwrap(), &[], HttpOptions::default()).unwrap();
    let f = File::open(d.join("reg.gulfo"), &Grids::none()).unwrap();
    let r = read(&s, json!({"dataset": "reg", "array": "v", "dims": {"scenario": "a", "year": 2030}}));
    let got = s.series(&r, "year", &[120, 90]).unwrap();
    assert_eq!(got.info["values"], json!([2020, 2030, 2040, 2050]));
    assert_eq!(got.info["labels"], json!(["2020", "2030", "2040", "2050"]));
    let want = f.array("v").unwrap().read_positions(&[vec![0], vec![0, 1, 2, 3], vec![120], vec![90]], 0).unwrap();
    assert_eq!(got.data.to_f64(), want.data.to_f64());
    let r = read(&s, json!({"dataset": "reg", "array": "n", "dims": {"id": 2}}));
    let got = s.series(&r, "id", &[121, 90]).unwrap();
    let want = f.array("n").unwrap().read_positions(&[vec![0, 1, 2], vec![121], vec![90]], 0).unwrap();
    assert!(matches!(got.data, Data::Int16(_)));
    assert_eq!(got.data.to_f64(), want.data.to_f64());
    // `scenario` can't change alone: each entry has its own `n`
    let r = read(&s, json!({"dataset": "reg", "array": "v"}));
    assert_eq!(s.series(&r, "scenario", &[120, 90]).unwrap().info["values"].as_array().unwrap().len(), 1);
    assert!(s.series(&r, "nope", &[0, 0]).is_err());
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn storage_counts_what_the_file_holds() {
    let d = library("wasm-storage");
    let s = Session::open(d.to_str().unwrap(), &[], HttpOptions::default()).unwrap();
    let r = read(&s, json!({"dataset": "reg", "array": "v", "dims": {"scenario": "a", "year": 2030}}));
    let v = s.storage(&r).unwrap();
    assert_eq!(v["file"]["size"].as_u64().unwrap(), common::file_len(&d.join("reg.gulfo")));
    assert_eq!(v["array"]["chunks"], json!([1, 2, 64, 64]));
    let l = &v["levels"][0];
    // 5 × 4 chunks of 64 pixels, for two pairs of years
    assert_eq!(l["chunks"], 40, "{v}");
    assert!(l["bytes"].as_u64().unwrap() < l["raw"].as_u64().unwrap(), "{l}");
    let c = s.chunks(&r, 0).unwrap();
    let c = c.as_array().unwrap();
    assert_eq!(c.len(), 20);
    assert_eq!((&c[19]["from"], &c[19]["to"]), (&json!([256, 192]), &json!([300, 200])));
    assert!(c[0]["bytes"].as_u64().unwrap() > 0);
    assert!(s.chunks(&r, 99).is_err());
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn storage_of_a_collection_is_that_of_the_member_with_the_entry() {
    let files = common::repo().join("conformance/files");
    let grid = files.join("cgrid.grid.gulfo");
    assert!(Session::open(files.join("c.gulfoc").to_str().unwrap(), &[], HttpOptions::default()).is_err());
    let grids = [grid.to_string_lossy().into_owned()];
    let s = Session::open(files.join("c.gulfoc").to_str().unwrap(), &grids, HttpOptions::default()).unwrap();
    let r = read(&s, json!({}));
    let v = s.storage(&r).unwrap();
    let c =
        Collection::open_with(files.join("c.gulfoc"), Arc::new(Grids::new(vec![GridSource::path(grid)])), ReadOptions::default()).unwrap();
    let a = c.array(r["array"].as_str().unwrap()).unwrap();
    let m = c.member_paths()[a.member[r["entry"].as_u64().unwrap() as usize]];
    assert_eq!(v["file"]["location"], m.to_string_lossy().as_ref());
    assert!(
        !s.about(r["dataset"].as_str().unwrap(), r["array"].as_str().unwrap()).unwrap()["dataset"]["members"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn percentiles_skip_missing_values() {
    let d = library("wasm-percentiles");
    let s = Session::open(d.to_str().unwrap(), &[], HttpOptions::default()).unwrap();
    let r = read(&s, json!({"dataset": "reg", "array": "n", "dims": {"id": 1}}));
    let p = s.percentiles(&r, [0.0, 100.0]).unwrap().unwrap();
    assert_eq!(p, [0.0, 199.0]);
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn reads_give_the_stored_type() {
    let d = library("wasm-read");
    let s = Session::open(d.to_str().unwrap(), &[], HttpOptions::default()).unwrap();
    let r = read(&s, json!({"dataset": "reg", "array": "n", "dims": {"id": 1}}));
    let a = s.read(&r, 0, &[(10, 12), (20, 23)], false).unwrap();
    // the first has no value, and the last is outside the grid's mask
    assert_eq!(a.data.to_f64(), [-1.0, 51.0, 52.0, 53.0, 54.0, -1.0]);
    assert!(s.is_exact(&r, 0).unwrap());
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn styles_and_crs_need_no_data() {
    let v =
        styles(&json!({"styles": {"grey": {"title": "Grey", "type": "stretch", "colors": ["#000000", "#ffffff"]}, "bad": {"type": "?"}}}));
    assert_eq!(v[0]["name"], "grey");
    assert_eq!(v[0]["style"]["colors"][1], json!([255, 255, 255, 255]));
    assert_eq!(crs("EPSG:4326")["geographic"], true);
    assert_eq!(crs("LOCAL:1")["known"], false);
}
