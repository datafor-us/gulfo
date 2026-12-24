//! Values shown in other units than those they're stored in (SPEC §2.8).
#![cfg(feature = "ows")]

mod library;

use std::sync::OnceLock;

use gulfo::data::Scalar;
use gulfo::data::{DType, Data, NdArray};
use gulfo::{ArraySpec, File, LibraryOptions, NewGrid, RegularGrid};
use gulfo_server::Config;
use library::{common, get_from, start};
use serde_json::{Value, json};

/// A 4 × 5 grid of heights of 100 m cells in whole millimetres, from -500 in steps of 250,
/// shown in metres. The last is missing.
fn server() -> &'static str {
    static URL: OnceLock<String> = OnceLock::new();
    URL.get_or_init(|| {
        let d = common::scratch("server-display");
        std::fs::create_dir_all(&d).unwrap();
        let g = RegularGrid::new("EPSG:32615", [100.0, 0.0, 0.0, 0.0, -100.0, 400.0], (4, 5), None, None).unwrap();
        let mut f = File::create(d.join("dem.gulfo"), NewGrid::Regular(g), json!({"title": "Heights"}), false).unwrap();
        let mut spec = ArraySpec::new(DType::Int32, &[1, 4, 5]).fill(Scalar::Int(-9999));

        spec.attrs = json!({"units": "mm", "display": {"units": "m", "scale": 0.001, "decimals": 2},
            "style": {"type": "stretch", "min": 0, "max": 4000}});
        f.create_array("z", spec).unwrap();
        let v = (0..20).map(|i| if i == 19 { -9999 } else { i * 250 - 500 }).collect();
        let v = NdArray::new(vec![1, 4, 5], Data::Int32(v)).unwrap();
        f.array_mut("z").unwrap().append(&common::table(vec![common::strings("run", &["r"])]), Some(&v)).unwrap();
        f.close().unwrap();
        gulfo::write_library(&d, &LibraryOptions::default()).unwrap();
        start(Config::new(d.to_str().unwrap()))
    })
}

fn text(path: &str) -> String {
    let (status, body) = get_from(server(), path);
    let t = String::from_utf8(body).unwrap();
    assert_eq!(status, 200, "{path}: {t}");
    t
}

fn data(path: &str) -> Value {
    serde_json::from_str(&text(path)).unwrap()
}

#[test]
fn legends_are_in_the_units_shown() {
    let d = data("ows/dem/z/legend.json");
    assert_eq!((&d["title"], &d["units"], &d["scale"], &d["decimals"]), (&json!("z (m)"), &json!("m"), &json!(0.001), &json!(2)));
    // colors are for the values as they're stored
    assert_eq!((&d["stops"][0]["value"], &d["ticks"][0]), (&json!(0.0), &json!({"value": 0.0, "label": "0"})));
    let last = d["ticks"].as_array().unwrap().last().unwrap();
    assert_eq!(last, &json!({"value": 4000.0, "label": "4"}));
}

#[test]
fn the_value_at_a_point_is_in_the_units_shown() {
    let at = |i: usize, how: &str| {
        text(&format!("ows/dem/z/wms?request=GetFeatureInfo&crs=EPSG:32615&bbox=0,0,500,400&width=5&height=4&i={i}&j=0&info_format={how}"))
    };
    let d: Value = serde_json::from_str(&at(1, "application/json")).unwrap();
    let p = &d["features"][0]["properties"];
    assert_eq!((&p["value"], &p["units"]), (&json!(-0.25), &json!("m")));
    assert!(at(1, "text/plain").contains("-0.25 m"), "{}", at(1, "text/plain"));
}

#[test]
fn downloads_are_in_the_units_stored_unless_asked() {
    let rows =
        |q: &str| -> Vec<String> { text(&format!("ows/dem/z/data.csv?columns=value{q}")).lines().skip(1).map(String::from).collect() };
    assert_eq!(rows("")[..3], ["-500", "-250", "0"]);
    assert_eq!(rows("&units=stored"), rows(""));
    assert_eq!(rows("&units=display")[..4], ["-0.5", "-0.25", "0.0", "0.25"]);
    assert_eq!(rows("&units=display").len(), 19);
    for (path, says) in [("data.csv?units=feet", "stored or display"), ("data.tif?units=display", "files of rows")] {
        let (status, body) = get_from(server(), &format!("ows/dem/z/{path}"));
        let body = String::from_utf8_lossy(&body).to_string();
        assert!(status == 400 && body.contains(says), "{path}: {status} {body}");
    }
}

#[cfg(feature = "parquet")]
#[test]
fn parquet_says_which_units() {
    use arrow_array::cast::AsArray;
    use arrow_array::types::{Float64Type, Int32Type};
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    let read = |q: &str| {
        let (status, body) = get_from(server(), &format!("ows/dem/z/data.parquet?columns=value{q}"));
        assert_eq!(status, 200);
        let mut r = ParquetRecordBatchReaderBuilder::try_new(axum::body::Bytes::from(body)).unwrap().build().unwrap();
        r.next().unwrap().unwrap()
    };
    let units = |b: &arrow_array::RecordBatch| b.schema().field(0).metadata().get("units").cloned();
    let (b, d) = (read(""), read("&units=display"));
    assert_eq!((b["value"].as_primitive::<Int32Type>().value(1), units(&b).as_deref()), (-250, Some("mm")));
    assert_eq!((d["value"].as_primitive::<Float64Type>().value(1), units(&d).as_deref()), (-0.25, Some("m")));
}
