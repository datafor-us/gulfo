//! OGC API Maps, Tiles and Environmental Data Retrieval (SERVER.md §8.6).
#![cfg(feature = "ows")]

mod library;

use library::{error, get, image, raw, server, text};
use serde_json::{Value, json};

fn doc(path: &str) -> Value {
    serde_json::from_str(&text(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

const UTM: &str = "crs=http://www.opengis.net/def/crs/EPSG/0/32615";

#[test]
fn maps() {
    // the whole array in its own CRS, as map.png draws it
    let (_, w, h) = image("ogc/collections/reg:v/map?width=100&scenario=b");
    assert_eq!((w, h), (100, 150));
    let a = get("ogc/collections/reg:v/map?width=50&height=60&bbox=500,600,1000,1200&bbox-crs=EPSG:32615&scenario=b&datetime=2030");
    let b = get("ows/reg/v/map.png?width=50&height=60&bbox=500,600,1000,1200&crs=EPSG:32615&scenario=b&year=2030");
    assert_eq!(a.0, 200);
    assert!(a == b);
    let (head, _) = raw("ogc/collections/reg:v/map?width=100&datetime=2030-01-01T00:00:00Z", "Origin: http://x\r\n");
    for h in [
        "content-type: image/png",
        "content-crs: <http://www.opengis.net/def/crs/epsg/0/32615>",
        "content-bbox: 0,0,2000,3000",
        "content-datetime: 2030-01-01t00:00:00z",
    ] {
        assert!(head.contains(h), "{h}: {head}");
    }
    // a dataset in folders, and a box with latitudes first
    let a = get("ogc/collections/deep:er:cover:cover/map?width=40&height=20&bbox=29,-90,30,-88&bbox-crs=EPSG:4326&crs=EPSG:4326");
    let b = get("ogc/collections/deep/er/cover:cover/map?width=40&height=20&bbox=-90,29,-88,30");
    assert_eq!(a.0, 200);
    assert!(a == b);
    assert_eq!(error("ogc/collections/reg:v/map?bbox=1,2,3").0, 400);
    assert_eq!(error("ogc/collections/reg:v/map?f=jpeg").0, 400);
    assert_eq!(error("ogc/collections/reg:q/map").0, 404);
}

#[test]
fn tiles() {
    let sets = doc("ogc/tileMatrixSets");
    assert_eq!(sets["tileMatrixSets"][0]["id"], "WebMercatorQuad");
    let m = doc("ogc/tileMatrixSets/WebMercatorQuad");
    assert_eq!((&m["tileMatrices"][0]["id"], &m["tileMatrices"][3]["matrixWidth"]), (&json!("0"), &json!(8)));
    let c = doc("ogc/collections/irr:w?run=20");
    let rel = |r: &str| {
        let l = c["links"].as_array().unwrap().iter().find(|l| l["rel"].as_str().unwrap().ends_with(r));
        l.unwrap_or_else(|| panic!("{r}: {c}"))["href"].as_str().unwrap().replace(server(), "")
    };
    for (r, dir, own) in [("/tilesets-map", "map/tiles", "png"), ("/tilesets-vector", "tiles", "mvt")] {
        assert_eq!(rel(r), format!("ogc/collections/irr:w/{dir}?run=20"));
        let list = doc(&rel(r));
        let set = list["tilesets"][0]["links"][0]["href"].as_str().unwrap().replace(server(), "");
        let set = doc(&set);
        let tiles = set["links"].as_array().unwrap().iter().find(|l| l["rel"] == "item").unwrap()["href"].as_str().unwrap();
        assert!(tiles.ends_with("/{tileMatrix}/{tileRow}/{tileCol}?run=20"), "{tiles}");
        // rows come before columns
        let l = &set["tileMatrixSetLimits"][12];
        let (row, col) = (&l["minTileRow"], &l["minTileCol"]);
        let of = tiles.replace(server(), "").replace("{tileMatrix}", "12");
        let of = of.replace("{tileRow}", &row.to_string()).replace("{tileCol}", &col.to_string());
        let (a, b) = (get(&of), get(&format!("ows/irr/w/tiles/WebMercatorQuad/12/{col}/{row}.{own}?run=20")));
        assert_eq!(a.0, 200);
        assert!(!a.1.is_empty() && a == b, "{of}");
    }
    assert_eq!(error("ogc/collections/reg:v/map/tiles/WebMercatorQuad/1/2/0").0, 400);
    assert_eq!(error("ogc/collections/reg:v/map/tiles/Other/0/0/0").0, 404);
}

/// A query's coverages, and the values of the first.
fn values(path: &str) -> (Value, Value) {
    let d = doc(path);
    let c = if d["type"] == "CoverageCollection" { d["coverages"][0].clone() } else { d.clone() };
    let v = c["ranges"].as_object().unwrap().values().next().unwrap()["values"].clone();
    (d, v)
}

#[test]
fn values_at_points() {
    let (d, v) = values(&format!("ogc/collections/reg:v/position?coords=POINT(105 2950)&{UTM}").replace(' ', "%20"));
    assert_eq!(d["domain"]["domainType"], "PointSeries");
    let close = |v: &Value, want: &[Option<f64>]| {
        let v = v.as_array().unwrap();
        v.len() == want.len()
            && v.iter()
                .zip(want)
                .all(|(a, b)| a.as_f64().is_some() == b.is_some() && (a.as_f64().unwrap_or(0.0) - b.unwrap_or(0.0)).abs() < 1e-3)
    };
    assert!(close(&v, &[Some(32.5), Some(33.8), Some(35.1), Some(36.4)]), "{v}");
    // the same number as a download has
    let row = text("ows/reg/v/data.csv?year=2040&bbox=101,2941,109,2949");
    assert!(row.contains("35.1"), "{row}");
    let (_, v) = values(&format!("ogc/collections/reg:v/position?coords=POINT(105%202950)&{UTM}&datetime=2030/2040"));
    assert!(close(&v, &[Some(33.8), Some(35.1)]), "{v}");
    // one is outside
    let (_, v) = values(&format!("ogc/collections/zones:w/position?coords=MULTIPOINT(105%20105,9999%209999)&{UTM}"));
    assert!(close(&v, &[Some(0.1), None, Some(1.1), None, Some(2.1), None]), "{v}");
    // another turn of the globe, and latitudes first
    let at = |q: &str| values(&format!("ogc/collections/deep:er:cover:cover/position?coords=POINT({q}")).1;
    let one = at("-89.95%2029.95)");
    assert_eq!(one, json!([1]));
    assert_eq!(at("270.05%2029.95)"), one);
    assert_eq!(at("29.95%20-89.95)&crs=EPSG:4326"), one);
    let bad = |q: &str| error(&format!("ogc/collections/reg:v/{q}")).0;
    assert_eq!(bad("position"), 400);
    assert_eq!(bad("position?coords=POINT(1)"), 400);
    assert_eq!(bad("position?coords=POLYGON((0%200,1%200,1%201,0%200))"), 400);
    assert_eq!(bad("position?coords=POINT(10%2010)"), 404);
    assert_eq!(bad("position?coords=POINT(-97.48%200.01)&parameter-name=other"), 400);
    assert_eq!(bad("position?coords=POINT(-97.48%200.01)&f=csv"), 400);
}

#[test]
fn values_in_areas() {
    let cube = doc("ogc/collections/deep:er:cover:cover/cube?bbox=-89.949,29.751,-89.751,29.949");
    let axes = |d: &Value| ["x", "y"].map(|k| d["domain"]["axes"][k]["values"].as_array().map_or(0, Vec::len));
    assert_eq!((&cube["domain"]["domainType"], axes(&cube)), (&json!("Grid"), [3, 3]));
    // the same cells as a download of the box
    let rows = text("ows/deep/er/cover/cover/data.csv?bbox=-89.949,29.751,-89.751,29.949&bbox-crs=CRS:84");
    let want: Vec<i64> = rows.lines().skip(1).map(|l| l.rsplit(',').next().unwrap().parse().unwrap()).collect();
    let got: Vec<i64> = cube["ranges"]["cover"]["values"].as_array().unwrap().iter().filter_map(Value::as_i64).collect();
    assert_eq!(got, want);
    // cells with centres in a triangle: those outside it are null
    let area = doc("ogc/collections/deep:er:cover:cover/area?coords=POLYGON((-90%2029.7,-89.7%2029.7,-90%2030,-90%2029.7))");
    let v = area["ranges"]["cover"]["values"].as_array().unwrap();
    assert!(v.iter().any(Value::is_null) && v.iter().any(Value::is_i64), "{area}");
    // an irregular grid's
    let of = |q: &str| text(&format!("ogc/collections/zones:w/{q}&{UTM}"));
    let cell = |t: &str| t.contains("[40]") && !t.contains("20");
    let d: Value = serde_json::from_str(&of("cube?bbox=0,0,500,500&datetime=2020")).unwrap();
    assert!(d.to_string().contains("[40]"), "{d}");
    assert!(!cell(&of("area?coords=POLYGON((0%201000,1400%201000,1400%202400,0%201000))&datetime=2020")));
    assert_eq!(error(&format!("ogc/collections/zones:w/cube?bbox=5000,5000,6000,6000&{UTM}")).0, 404);
    assert_eq!(error("ogc/collections/zones:w/cube").0, 400);
}

#[test]
fn a_collection_says_what_it_can_be_asked() {
    let c = doc("ogc/collections/reg:v?scenario=b");
    let of = |k: &str| c["data_queries"][k]["link"]["href"].as_str().unwrap().replace(server(), "");
    for k in ["position", "area", "cube"] {
        assert_eq!(of(k), format!("ogc/collections/reg:v/{k}?scenario=b"));
    }
    assert_eq!(c["extent"]["temporal"]["values"].as_array().unwrap().len(), 4);
    assert_eq!(c["extent"]["custom"][0]["values"], json!(["a", "b", "c"]));
    assert!(c["parameter_names"]["v"].is_object());
    let api = doc("ogc/api");
    for p in ["map", "map/tiles", "tiles", "position", "area", "cube"] {
        assert!(api["paths"][format!("/collections/{{collectionId}}/{p}")].is_object(), "{p}");
    }
    let all = doc("ogc/conformance")["conformsTo"].to_string();
    for s in ["ogcapi-maps-1", "ogcapi-tiles-1", "ogcapi-edr-1", "ogcapi-features-1"] {
        assert!(all.contains(s), "{s}");
    }
}

#[test]
fn data_is_credited() {
    let credits = |path: &str| doc(path)["attribution"].clone();
    // TileJSON's is HTML: the text of the data is escaped
    let link = "<a href=\"https://example.org/?a=1&amp;b=2\">A &amp; B</a>";
    assert_eq!(credits("ows/deep/er/cover/cover/tilejson.json"), json!(link));
    assert_eq!(credits("ows/zones/w/tilejson.json"), json!("&lt;b&gt;Zoners&lt;/b&gt;, <a href=\"https://c.example/\">C</a>"));
    assert_eq!(credits("ows/reg/v/tilejson.json"), Value::Null);
    assert_eq!(credits("ogc/collections/deep:er:cover:cover"), json!("A & B"));
    assert_eq!(credits("ogc/collections/zones:w"), json!("<b>Zoners</b>, C"));
    let wms = |a: &str| text(&format!("ows/{a}/wms?service=WMS&request=GetCapabilities"));
    let one = "<Attribution><Title>A &amp; B</Title><OnlineResource xlink:type=\"simple\" xlink:href=\"https://example.org/?a=1&amp;b=2\"/></Attribution>";
    assert!(wms("deep/er/cover/cover").contains(one));
    assert!(wms("zones/w").contains("<Attribution><Title>&lt;b&gt;Zoners&lt;/b&gt;, C</Title></Attribution>"));
    assert!(!wms("reg/v").contains("<Attribution>"));
}
