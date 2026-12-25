//! Vector tiles, styles and OGC API Features, checked against the files.
#![cfg(feature = "ows")]

mod library;

use std::collections::{BTreeMap, HashMap};

use gulfo::{File, Grid, Grids};
use gulfo_render::{Cells, Crs, Frame, NONE, Transform};
use gulfo_server::Config;
use library::{ZONES, common, error, get, get_from, raw, server, start, text};
use serde_json::{Value, json};

fn doc(path: &str) -> Value {
    serde_json::from_str(&text(path)).unwrap()
}

/// The fields of a protobuf message: number, and a whole number or bytes.
fn fields(mut b: &[u8]) -> Vec<(u32, u64, &[u8])> {
    fn varint(b: &mut &[u8]) -> u64 {
        let (mut n, mut shift) = (0, 0);
        loop {
            let x = b[0];
            *b = &b[1..];
            n |= u64::from(x & 127) << shift;
            shift += 7;
            if x < 128 {
                return n;
            }
        }
    }
    let mut out = vec![];
    while !b.is_empty() {
        let k = varint(&mut b);
        let n = match k & 7 {
            0 => {
                out.push(((k >> 3) as u32, varint(&mut b), &b[..0]));
                continue;
            }
            1 => 8,
            2 => varint(&mut b) as usize,
            5 => 4,
            t => panic!("wire type {t}"),
        };
        out.push(((k >> 3) as u32, 0, &b[..n]));
        b = &b[n..];
    }
    out
}

fn numbers(b: &[u8]) -> Vec<u32> {
    let mut out = vec![];
    let mut n = 0u64;
    let mut shift = 0;
    for x in b {
        n |= u64::from(x & 127) << shift;
        shift += 7;
        if *x < 128 {
            out.push(n as u32);
            (n, shift) = (0, 0);
        }
    }
    out
}

type Polygon = Vec<Vec<[f64; 2]>>;

struct Feature {
    id: Option<u64>,
    /// In the tile's units, y down.
    parts: Vec<Polygon>,
    /// Of a point.
    at: Option<[f64; 2]>,
    tags: HashMap<String, Value>,
}

/// A tile's one layer; nothing for an empty tile.
fn tile(path: &str, name: &str) -> Vec<Feature> {
    let (status, body) = get(path);
    assert_eq!(status, 200, "{path}: {}", String::from_utf8_lossy(&body));
    let layers = fields(&body);
    let Some(l) = layers.first() else { return vec![] };
    assert_eq!(layers.len(), 1);
    layer(l.2, name)
}

/// The features of an encoded layer, called `name`.
fn layer(layer: &[u8], name: &str) -> Vec<Feature> {
    let f = fields(layer);
    let all = |n: u32| f.iter().filter(move |x| x.0 == n).map(|x| x.2);
    assert_eq!(all(1).next().unwrap(), name.as_bytes());
    let keys: Vec<String> = all(3).map(|k| String::from_utf8(k.to_vec()).unwrap()).collect();
    let value = |b: &[u8]| {
        let v = fields(b)[0];
        match v.0 {
            1 => String::from_utf8(v.2.to_vec()).unwrap().into(),
            2 => json!(f32::from_le_bytes(v.2.try_into().unwrap()).to_string().parse::<f64>().unwrap()),
            3 => f64::from_le_bytes(v.2.try_into().unwrap()).into(),
            6 => ((v.1 >> 1) as i64 ^ -((v.1 & 1) as i64)).into(),
            n => panic!("value {n}"),
        }
    };
    let values: Vec<Value> = all(4).map(value).collect();
    all(2)
        .map(|b| {
            let f = fields(b);
            let one = |n: u32| f.iter().find(|x| x.0 == n);
            let (mut at, mut i, mut parts, g) = ([0i64; 2], 0, Vec::<Polygon>::new(), numbers(one(4).unwrap().2));
            let mut ring: Vec<[f64; 2]> = vec![];
            while i < g.len() {
                let (id, n) = (g[i] & 7, g[i] >> 3);
                i += 1;
                if id == 7 {
                    let area: f64 =
                        (0..ring.len()).map(|k| (ring[k], ring[(k + 1) % ring.len()])).map(|(a, b)| a[0] * b[1] - b[0] * a[1]).sum();
                    ring.push(ring[0]);
                    let ring = std::mem::take(&mut ring);
                    if area > 0.0 {
                        parts.push(vec![ring])
                    } else {
                        parts.last_mut().unwrap().push(ring)
                    }
                    continue;
                }
                for _ in 0..n {
                    let back = |n: u32| i64::from((n >> 1) as i32 ^ -((n & 1) as i32));
                    at = [at[0] + back(g[i]), at[1] + back(g[i + 1])];
                    ring.push(at.map(|x| x as f64));
                    i += 2;
                }
            }
            let tags = numbers(one(2).unwrap().2).chunks(2).map(|t| (keys[t[0] as usize].clone(), values[t[1] as usize].clone())).collect();
            Feature { id: one(1).map(|x| x.1), parts, at: (one(3).unwrap().1 == 1).then(|| ring[0]), tags }
        })
        .collect()
}

const HALF: f64 = std::f64::consts::PI * 6_378_137.0;

/// The tile over a point of Web Mercator, and its bounding box.
fn over(p: [f64; 2], z: u32) -> (u32, u32, [f64; 4]) {
    let side = 2.0 * HALF / f64::from(1u32 << z);
    let (x, y) = (((p[0] + HALF) / side).floor(), ((HALF - p[1]) / side).floor());
    (x as u32, y as u32, [x * side - HALF, HALF - (y + 1.0) * side, (x + 1.0) * side - HALF, HALF - y * side])
}

#[test]
fn vector_tiles_have_the_cells_and_values() {
    let topo = File::open(common::topo(), &Grids::none()).unwrap();
    let Grid::Irregular(g) = &*topo.grid else { panic!() };
    let (crs, web) = (Crs::parse(topo.grid.crs()), Crs::web_mercator());
    let cells = Cells::build(g, 0, &Transform::new(&crs, &web).unwrap()).unwrap();
    let ids = g.ids(0).unwrap();
    let b = cells.bounds(None).unwrap();
    let same = Transform::new(&web, &web).unwrap();
    // cells fill many pixels here, so their own level is read
    let size = ((b[2] - b[0]) / (2.0 * HALF)).log2();
    let z = (-size).ceil() as u32 + 3;
    let mut seen = 0;
    for (l, step) in [("irr", 1), ("sub", 3)] {
        for at in [[0.5, 0.5], [0.3, 0.6], [0.05, 0.9]] {
            let (x, y, bbox) = over([b[0] + (b[2] - b[0]) * at[0], b[1] + (b[3] - b[1]) * at[1]], z);
            let got = tile(&format!("ows/{l}/w/tiles/WebMercatorQuad/{z}/{x}/{y}.mvt?run=20&k=y"), "w");
            for f in &got {
                let i = ids.iter().position(|id| *id as u64 == f.id.unwrap()).unwrap();
                assert_eq!(i % step, 0);
                let i = i / step;
                assert_ne!(i % 9, 0, "missing values are left out");
                assert_eq!(f.tags["value"], ((11 + 2 * 7 + i * 13) % 500) as f64 / 4.0);
                assert_eq!(f.tags["cell"].as_u64(), f.id);
            }
            // drawn, they show what the cells do
            let up = |p: &[f64; 2]| [p[0], 4096.0 - p[1]];
            let drawn = got.iter().map(|f| Some(f.parts.iter().map(|p| p.iter().map(|r| r.iter().map(up).collect()).collect()).collect()));
            let drawn = Cells::new(drawn, &same).rasterize(&Frame { bbox: [0.0, 0.0, 4096.0, 4096.0], width: 200, height: 200 });
            let real = cells.rasterize(&Frame { bbox, width: 200, height: 200 });
            let id = |c: u32| if c == NONE { None } else { got[c as usize].id };
            let want = |c: u32| {
                let c = c as usize;
                (c != NONE as usize && c.is_multiple_of(step) && !(c / step).is_multiple_of(9)).then(|| ids[c] as u64)
            };
            let same = drawn.iter().zip(&real).filter(|(a, b)| id(**a) == want(**b)).count();
            assert!(same > 39_600, "{l} {z}/{x}/{y}: {same}");
            seen += got.len();
        }
    }
    assert!(seen > 20, "{seen}");
    // the whole grid in a pixel or so: an overview, or little
    assert!(tile("ows/irr/w/tiles/WebMercatorQuad/0/0/0.mvt", "w").len() <= 4);
    assert!(tile(&format!("ows/irr/w/tiles/WebMercatorQuad/{z}/0/0.mvt"), "w").is_empty());
}

/// The tile that holds all of `zones`.
const HERE: &str = "ows/zones/w/tiles/WebMercatorQuad/13";

fn zones_tiles(query: &str) -> BTreeMap<u64, HashMap<String, Value>> {
    let t = Transform::new(&Crs::parse("EPSG:32615"), &Crs::web_mercator()).unwrap();
    let mut out = BTreeMap::new();
    for p in [[200.0, 200.0], [1300.0, 200.0], [200.0, 2300.0], [1300.0, 2300.0]] {
        let (x, y, _) = over(t.point(p[0], p[1]).unwrap(), 13);
        out.extend(tile(&format!("{HERE}/{x}/{y}.mvt?{query}"), "w").into_iter().map(|f| (f.id.unwrap(), f.tags)));
    }
    out
}

#[test]
fn vector_tiles_have_attributes_and_series() {
    let t = zones_tiles("year=2030");
    assert_eq!(t.keys().copied().collect::<Vec<_>>(), [40]);
    let want = json!({"value": 1.1, "cell": 40, "name": "A", "cell_value": 5});
    assert_eq!(json!(t[&40]), want);
    let t = zones_tiles("year=2030&series=true");
    assert_eq!(t.keys().copied().collect::<Vec<_>>(), [10, 30, 40]);
    assert_eq!(json!(t[&40]), json!({"value": 1.1, "cell": 40, "name": "A", "cell_value": 5, "2020": 0.1, "2030": 1.1, "2040": 2.1}));
    assert_eq!(json!(t[&10]), json!({"cell": 10, "name": "Bb", "cell_value": 6, "2040": 3.3}));
    assert_eq!(json!(t[&30]), json!({"cell": 30, "cell_value": 7, "2020": 7.5}));
    assert!(zones_tiles("year=1999").is_empty());
    let (status, message) = error("ows/reg/v/tiles/WebMercatorQuad/0/0/0.mvt");
    assert!(status == 400 && message.contains("regular grid"), "{message}");
    assert!(raw(&format!("{HERE}/0/0.mvt"), "").0.contains("content-type: application/vnd.mapbox-vector-tile"));
}

#[test]
fn grids_have_tiles_of_their_own() {
    // one that's a file of the library's, one in a dataset, before anything opens it
    let own = start(Config::new(library::data().to_str().unwrap()));
    let state = |d: &str| {
        let (status, st) = library::post("api/v1/state", &json!({"dataset": d}));
        assert_eq!(status, 200);
        st["maps"]["cells"].as_str().map(|u| u.strip_prefix(server()).unwrap().to_string())
    };
    assert_eq!(state("reg"), None);
    assert_eq!(state("irr"), state("sub"), "arrays on the cells of one grid share its tiles");
    let zones = state("zones").unwrap();
    let at = |z: u32, x: u32, y: u32| zones.replace("{z}", &z.to_string()).replace("{x}", &x.to_string()).replace("{y}", &y.to_string());
    let t = Transform::new(&Crs::parse("EPSG:32615"), &Crs::web_mercator()).unwrap();
    let place = |p: [f64; 2]| over(t.point(p[0], p[1]).unwrap(), 14);
    let (mut areas, mut labels) = (BTreeMap::new(), vec![]);
    // points of the cells, and of the far part of the second
    for p in [[100.0, 100.0], [1200.0, 200.0], [700.0, 1700.0], [1200.0, 800.0]] {
        let (x, y, bbox) = place(p);
        let (status, body) = get_from(&own, &at(14, x, y));
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        assert_eq!(body, get(&at(14, x, y)).1);
        let layers = fields(&body);
        for f in layer(layers[0].2, "cells") {
            assert_eq!(f.tags["cell"].as_u64(), f.id);
            assert!(f.at.is_none() && f.tags.len() == 1);
            *areas.entry(f.id.unwrap()).or_insert(0) += f.parts.len();
        }
        for f in layers.get(1).map(|l| layer(l.2, "labels")).unwrap_or_default() {
            assert_eq!(f.tags["cell"].as_u64(), f.id);
            let at = f.at.unwrap();
            let size = (bbox[2] - bbox[0]) / 4096.0;
            labels.push((f.id.unwrap(), [bbox[0] + at[0] * size, bbox[3] - at[1] * size]));
        }
    }
    assert_eq!(areas.keys().copied().collect::<Vec<_>>(), [10, 30, 40], "20 has no geometry");
    labels.sort_by_key(|l| l.0);
    labels.dedup();
    assert_eq!(labels.iter().map(|l| l.0).collect::<Vec<_>>(), [10, 30, 40], "a label per cell");
    for ((_, got), p) in labels.iter().zip([[1200.0, 200.0], [700.0, 1700.0], [100.0, 100.0]]) {
        let want = t.point(p[0], p[1]).unwrap();
        assert!((got[0] - want[0]).abs() < 1.0 && (got[1] - want[1]).abs() < 1.0, "{got:?} {want:?}");
    }
    let head = raw(&at(0, 0, 0), "").0;
    assert!(head.contains("immutable") && head.contains("content-type: application/vnd.mapbox-vector-tile"), "{head}");
    let d = doc(&zones.replace("tiles/WebMercatorQuad/{z}/{x}/{y}.mvt", "tilejson.json"));
    assert_eq!(d["tiles"][0], format!("{}{zones}", server()));
    assert_eq!((&d["vector_layers"][0]["id"], &d["vector_layers"][1]["id"]), (&json!("cells"), &json!("labels")));
    let (b, want) = (&d["bounds"], doc("ows/zones/w/tilejson.json")["bounds"].clone());
    assert!((0..4).all(|i| (b[i].as_f64().unwrap() - want[i].as_f64().unwrap()).abs() < 1e-3), "{b} {want}");
    assert_eq!(error("ows/grids/gulfo1-sha256:00/tiles/WebMercatorQuad/0/0/0.mvt").0, 404);
    let st = library::post("api/v1/state", &json!({"dataset": "reg"})).1;
    let fp = st["array"]["grid"]["fingerprint"].as_str().unwrap();
    let (status, message) = error(&format!("ows/grids/{fp}/tiles/WebMercatorQuad/0/0/0.mvt"));
    assert!(status == 400 && message.contains("regular"), "{message}");
}

#[test]
fn styles_and_tilejson_describe_vector_tiles() {
    let d = doc("ows/zones/w/tilejson.json?format=mvt&year=2030&series=true");
    assert_eq!(d["tiles"][0], format!("{}ows/zones/w/tiles/WebMercatorQuad/{{z}}/{{x}}/{{y}}.mvt?year=2030&series=true", server()));
    assert_eq!(d["maxzoom"], 15);
    assert_eq!(d["vector_layers"][0]["id"], "w");
    assert_eq!(
        d["vector_layers"][0]["fields"],
        json!({"value": "Number", "label": "String", "cell": "Number", "name": "String", "cell_value": "Number",
               "2020": "Number", "2030": "Number", "2040": "Number"})
    );
    let s = doc(
        "ows/zones/w/style.json?year=2030&style=%7B%22type%22:%22stretch%22,%22min%22:0,%22max%22:10,%22colors%22:[%22%23000004%22,%22%23fcfdbf%22]%7D",
    );
    assert_eq!(s["sources"]["gulfo"]["type"], "vector");
    let url = s["sources"]["gulfo"]["url"].as_str().unwrap();
    assert_eq!(
        doc(&url.replace(server(), ""))["tiles"][0],
        format!("{}{}", server(), "ows/zones/w/tiles/WebMercatorQuad/{z}/{x}/{y}.mvt?year=2030")
    );
    let color = &s["layers"][0]["paint"]["fill-color"];
    let e = color.as_array().unwrap();
    assert_eq!((&e[0], &e[1]), (&json!("case"), &json!(["<", ["get", "value"], 0.0])));
    assert_eq!((&e[2], &e[e.len() - 3]), (&json!("rgba(0,0,4,1)"), &json!(["<=", ["get", "value"], 10.0])));
    assert_eq!(s["layers"][0]["filter"], json!(["has", "value"]));
    let s = doc("ows/deep/er/cover/cover/style.json");
    assert_eq!((&s["layers"][0]["type"], &s["sources"]["gulfo"]["type"]), (&json!("raster"), &json!("raster")));
}

#[test]
fn the_api_describes_itself() {
    let root = doc("ogc/?run=20");
    assert_eq!(doc("ogc"), doc("ogc/"));
    let href = |d: &Value, rel: &str| {
        let l = d["links"].as_array().unwrap().iter().find(|l| l["rel"] == rel).unwrap_or_else(|| panic!("{rel}: {d}"));
        l["href"].as_str().unwrap().replace(server(), "")
    };
    assert!(doc(&href(&root, "conformance"))["conformsTo"].as_array().unwrap().len() >= 4);
    assert_eq!(doc(&href(&root, "service-desc"))["openapi"], "3.0.3");
    let list = doc(&href(&root, "data"));
    let of =
        |id: &str| list["collections"].as_array().unwrap().iter().find(|c| c["id"] == id).unwrap_or_else(|| panic!("{id}: {list}")).clone();
    let c = of("zones:w");
    assert_eq!(c["title"], "Zones");
    assert_eq!(c["extent"]["temporal"]["interval"], json!([["2020-01-01T00:00:00Z", "2040-01-01T00:00:00Z"]]));
    assert_eq!(c["dimensions"], json!([{"parameter": "year", "default": "2020", "values": ["2020", "2030", "2040"]}]));
    assert_eq!(c["storageCrs"], "http://www.opengis.net/def/crs/EPSG/0/32615");
    assert_eq!(c["crs"][1], c["storageCrs"]);
    // the choice made at the landing page stays
    assert_eq!(href(&of("irr:w"), "items"), "ogc/collections/irr:w/items?run=20");
    assert_eq!(doc(&href(&c, "self"))["id"], "zones:w");
    assert_eq!(error("ogc/collections/zones:q").0, 404);
    assert_eq!(error("ogc/nothing").0, 404);
}

#[test]
fn features_are_the_cells() {
    let d = doc("ogc/collections/zones:w/items?year=2030&crs=http://www.opengis.net/def/crs/EPSG/0/32615");
    assert_eq!((&d["numberMatched"], &d["numberReturned"]), (&json!(4), &json!(4)));
    let ids: Vec<i64> = d["features"].as_array().unwrap().iter().map(|f| f["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, [40, 10, 30, 20]);
    let kinds: Vec<&Value> = (0..4).map(|i| &d["features"][i]["geometry"]["type"]).collect();
    assert_eq!(kinds, [&json!("Polygon"), &json!("MultiPolygon"), &json!("Polygon"), &Value::Null]);
    for (i, zone) in library::zones().iter().enumerate().take(3) {
        let g = &d["features"][i]["geometry"]["coordinates"];
        let parts = if zone.len() > 1 { g.clone() } else { json!([g]) };
        for (part, want) in parts.as_array().unwrap().iter().zip(zone) {
            assert_eq!(part.as_array().unwrap().len(), want.len());
            for (k, ring) in part.as_array().unwrap().iter().enumerate() {
                let ring: Vec<[f64; 2]> = serde_json::from_value(ring.clone()).unwrap();
                assert_eq!((ring.len(), ring[0]), (5, ring[4]));
                let area: f64 = ring.windows(2).map(|w| w[0][0] * w[1][1] - w[1][0] * w[0][1]).sum();
                assert_eq!(area > 0.0, k == 0, "outsides go counterclockwise");
                assert!(want[k].iter().all(|p| ring.contains(p)), "{ring:?}");
            }
        }
    }
    for (i, f) in d["features"].as_array().unwrap().iter().enumerate() {
        let want = ZONES[1][i].map(|x| x.to_string().parse::<f64>().unwrap());
        assert_eq!(f["properties"]["value"].as_f64(), want);
    }
    assert_eq!(d["features"][2]["properties"], json!({"value": null, "cell": 30, "name": null, "cell_value": 7}));
    let head = raw("ogc/collections/zones:w/items?crs=EPSG:3857", "").0;
    assert!(head.contains("content-type: application/geo+json"));
    assert!(head.contains("content-crs: <http://www.opengis.net/def/crs/epsg/0/3857>"), "{head}");
    // one cell, with the values of every year; latitude first
    let one = doc("ogc/collections/zones:w/items/10?datetime=2040-01-01T00:00:00Z&series=true&crs=EPSG:4326");
    assert_eq!(
        one["properties"],
        json!({"value": 3.3, "cell": 10, "name": "Bb", "cell_value": 6, "2020": null, "2030": null, "2040": 3.3})
    );
    let p = &one["geometry"]["coordinates"][0][0][0];
    assert!(p[0].as_f64().unwrap() < 1.0 && p[1].as_f64().unwrap() < -97.0, "{p}");
    assert_eq!(error("ogc/collections/zones:w/items/11").0, 404);
    assert_eq!(error("ogc/collections/reg:v/items").0, 400);
}

#[test]
fn features_come_in_pages_and_boxes() {
    let ids = |d: &Value| d["features"].as_array().unwrap().iter().map(|f| f["id"].as_i64().unwrap()).collect::<Vec<_>>();
    let box_of = |b: &str| ids(&doc(&format!("ogc/collections/zones:w/items?bbox={b}&bbox-crs=EPSG:32615")));
    assert_eq!(box_of("-10,-10,3000,3000"), [40, 10, 30]);
    // in a hole, and between the parts of a zone
    assert!(box_of("400,400,500,500").is_empty() && box_of("1100,450,1200,550").is_empty());
    assert_eq!(box_of("500,500,650,650"), [40]);
    assert_eq!(box_of("890,0,5,1050,1100,6"), [40, 10, 30]);
    // 1000 at a time, unless less is asked for
    let whole = doc("ogc/collections/irr:w/items?limit=10000");
    let all = ids(&whole);
    assert_eq!(all.len(), whole["numberMatched"].as_u64().unwrap() as usize);
    let mut url = "ogc/collections/irr:w/items?limit=70&run=20".to_string();
    let mut got = vec![];
    loop {
        let d = doc(&url);
        got.extend(ids(&d));
        let Some(next) = d["links"].as_array().unwrap().iter().find(|l| l["rel"] == "next") else { break };
        url = next["href"].as_str().unwrap().replace(server(), "");
        assert!(url.contains("run=20"));
    }
    assert_eq!(got, all);
    assert_eq!(error("ogc/collections/zones:w/items?bbox=1,2,3").0, 400);
    assert_eq!(error("ogc/collections/zones:w/items?limit=0").0, 400);
    assert_eq!(error("ogc/collections/zones:w/items?crs=EPSG:1").0, 400);
}
