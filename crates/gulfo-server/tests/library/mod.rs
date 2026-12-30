//! A library of small datasets, and a server over it.
#![allow(dead_code)]

#[path = "../../../gulfo/tests/common/mod.rs"]
pub mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use gulfo::data::{DType, Data, NdArray};
use gulfo::grid::{NewCells, NewIrregular, NewLevel};
use gulfo::table::{ColType, Column, Values};
use gulfo::{ArraySpec, File, Grids, HttpOptions, LibraryOptions, NewGrid, RegularGrid, Request};
use gulfo_render::image::{Pixels, decode};
use gulfo_server::{Config, Server, serve};
use serde_json::{Value, json};

const DOUBLE: &str = "gulfo_analysis: 1
title: Doubled
params:
  k: {type: float, default: 2.0}
inputs:
  v: {dataset: reg, array: v}
steps:
  - calculate: v * $k
outputs:
  doubled: {}
";

const DIFF: &str = "gulfo_analysis: 1
title: Difference
params:
  a: {type: value, of: v.year}
  b: {type: value, of: v.year}
inputs:
  v: {dataset: reg, array: v}
steps:
  - calculate: \"v[year = $a] - v[year = $b]\"
outputs:
  difference: {}
";

/// A dimension tool, which works on any dataset.
const CHANGE: &str = "gulfo_analysis: 1
title: Change
params:
  data: {type: dataset}
  dim: {type: dimension, of: data}
  arr: {type: array, of: data}
  a: {type: value, of: data.dim}
  b: {type: value, of: data.dim}
inputs:
  v: {dataset: $data, array: $arr}
steps:
  - calculate: \"v[$dim = $a] - v[$dim = $b]\"
outputs:
  change: {}
";

/// A file on a 20 × 10 grid whose array `cover` holds categories 1 to 4 (4 without a class),
/// at dates.
pub fn write_cover(p: &Path) {
    let g = RegularGrid::new("EPSG:4326", [0.1, 0.0, -90.0, 0.0, -0.1, 30.0], (10, 20), None, None).unwrap();
    let mut f = File::create(
        p,
        NewGrid::Regular(g),
        json!({"title": "Land cover", "attribution": {"text": "A & B", "url": "https://example.org/?a=1&b=2"}}),
        false,
    )
    .unwrap();
    let attrs = json!({"categories": [
        {"value": 1, "label": "Water", "color": "#0000ff"},
        {"value": 2, "label": "Marsh", "color": "#00aa00"},
        {"value": 3, "label": "Land", "color": "#aa5500"}]});
    let mut spec = ArraySpec::new(DType::UInt8, &[1, 10, 20]);
    spec.attrs = attrs;
    f.create_array("cover", spec).unwrap();
    let data: Vec<u8> = (0..400).map(|i| (i % 4 + i / 200) as u8 % 4 + 1).collect();
    let data = NdArray::new(vec![2, 10, 20], Data::UInt8(data)).unwrap();
    f.array_mut("cover").unwrap().append(&common::table(vec![common::ints("bbox", &[7, 8])]), Some(&data)).unwrap();
    f.close().unwrap();
}

/// The zones' polygons, a list of parts each, whose first ring is the outside: one with a
/// hole, one of two parts, one plain, one without geometry.
pub fn zones() -> Vec<Vec<Vec<Vec<[f64; 2]>>>> {
    let sq = |x: f64, y: f64, s: f64| vec![[x, y], [x + s, y], [x + s, y + s], [x, y + s], [x, y]];
    vec![
        vec![vec![sq(0.0, 0.0, 900.0), sq(300.0, 300.0, 300.0)]],
        vec![vec![sq(1000.0, 0.0, 400.0)], vec![sq(1000.0, 600.0, 400.0)]],
        vec![vec![sq(0.0, 1000.0, 1400.0)]],
        vec![],
    ]
}

/// Values of `w` in `zones.gulfo`, by year and zone; None is missing.
pub const ZONES: [[Option<f32>; 4]; 3] =
    [[Some(0.1), None, Some(7.5), Some(1.0)], [Some(1.1), None, None, Some(2.0)], [Some(2.1), Some(3.3), None, None]];

/// Four zones with attributes, and values at three years.
pub fn write_zones(p: &Path) {
    let wkb = |parts: Vec<Vec<Vec<[f64; 2]>>>| {
        let mut b = vec![1u8, 6, 0, 0, 0];
        b.extend((parts.len() as u32).to_le_bytes());
        for rings in parts {
            b.extend([1u8, 3, 0, 0, 0]);
            b.extend((rings.len() as u32).to_le_bytes());
            for r in rings {
                b.extend((r.len() as u32).to_le_bytes());
                r.iter().flatten().for_each(|x| b.extend(x.to_le_bytes()));
            }
        }
        b
    };
    let geometry: Vec<Option<Vec<u8>>> = zones().into_iter().map(|g| (!g.is_empty()).then(|| wkb(g))).collect();
    let nan = f64::NAN;
    let mut name = Column::new("name", ColType::String, Values::Bytes { lens: vec![1, 2, 0, 3], data: b"ABbDdd".to_vec() });
    name.validity = Some(vec![true, true, false, true]);
    let level = NewLevel {
        ids: vec![40, 10, 30, 20],
        area: vec![720_000.0, 320_000.0, 1_960_000.0, 5.0],
        x: vec![100.0, 1200.0, 700.0, nan],
        y: vec![100.0, 200.0, 1700.0, nan],
        bounds: [
            vec![0.0, 1000.0, 0.0, nan],
            vec![0.0, 0.0, 1000.0, nan],
            vec![900.0, 1400.0, 1400.0, nan],
            vec![900.0, 1000.0, 2400.0, nan],
        ],
        parent: None,
        cells: NewCells::Wkb(geometry),
        attributes: vec![name, common::ints("value", &[5, 6, 7, 8])],
    };
    let g = NewIrregular {
        crs: "EPSG:32615".into(),
        crs_epoch: None,
        topology: None,
        order: json!({"curve": "hilbert", "bits": 16, "bbox": [0.0, 0.0, 1400.0, 2400.0]}),
        group_rows: 1024,
        levels: vec![level],
    };
    let mut f = File::create(
        p,
        NewGrid::Irregular(g),
        json!({"title": "Zones", "attribution": ["<b>Zoners</b>", {"text": "C", "url": "https://c.example/"}]}),
        false,
    )
    .unwrap();
    let mut spec = ArraySpec::new(DType::Float32, &[1, 3, 4]).axis("year", common::ints("year", &[2020, 2030, 2040]), None);
    spec.attrs = json!({"units": "m", "style": {"type": "stretch", "min": 0, "max": 10}});
    f.create_array("w", spec).unwrap();
    let data = ZONES.iter().flatten().map(|x| x.unwrap_or(f32::NAN)).collect();
    f.array_mut("w")
        .unwrap()
        .append(&common::table(vec![common::strings("run", &["r"])]), Some(&NdArray::new(vec![1, 3, 4], Data::Float32(data)).unwrap()))
        .unwrap();
    f.close().unwrap();
}

/// The styles that the arrays of `reg` offer besides their own.
pub fn styles() -> Value {
    json!({
        "magma": {"title": "Dark to light", "type": "stretch", "colors": ["#000004", "#b73779", "#fcfdbf"]},
        "grey": {"type": "stretch", "colors": ["#000000", "#ffffff"]},
        "steps": {"type": "classes", "breaks": [0, 50, 100, 200, 300],
                  "colors": ["#111111", "#eeeeee", "#111111", "#222222"], "labels": ["odd", "even", "odd", "high"]},
        "with, comma": {"type": "stretch"},
        "broken": {"type": "stretch", "colors": ["red"]}})
}

pub fn data() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let d = common::scratch("server-ows");
        common::write_regular(&d.join("reg.gulfo"), false);
        let mut f = File::open_append(d.join("reg.gulfo"), &Grids::none()).unwrap();
        for a in ["v", "n"] {
            f.array_mut(a).unwrap().attrs["styles"] = styles();
        }
        f.close().unwrap();
        std::fs::copy(common::topo(), d.join("topo.grid.gulfo")).unwrap();
        common::write_irregular(&d.join("irr.gulfo"), "reference");
        common::write_irregular(&d.join("sub.gulfo"), "subset");
        std::fs::create_dir_all(d.join("deep/er")).unwrap();
        write_cover(&d.join("deep/er/cover.gulfo"));
        write_zones(&d.join("zones.gulfo"));
        std::fs::write(d.join("double.gulfo-analysis.yaml"), DOUBLE).unwrap();
        std::fs::write(d.join("diff.gulfo-analysis.yaml"), DIFF).unwrap();
        std::fs::write(d.join("change.gulfo-analysis.yaml"), CHANGE).unwrap();
        gulfo::write_library(&d, &LibraryOptions { title: Some("Test & maps".into()), ..LibraryOptions::default() }).unwrap();
        d
    })
}

/// The URL of a server over the test data, shared by the tests.
pub fn server() -> &'static str {
    static URL: OnceLock<String> = OnceLock::new();
    URL.get_or_init(|| start(Config::new(data().to_str().unwrap())))
}

/// The URL of a server of its own.
pub fn start(cfg: Config) -> String {
    let server = Arc::new(Server::new(cfg).unwrap());
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        rt.block_on(async move { serve(server, tokio::net::TcpListener::from_std(l).unwrap()).await.unwrap() });
    });
    format!("http://{addr}/")
}

pub fn get(path: &str) -> (u16, Vec<u8>) {
    get_from(server(), path)
}

pub fn get_from(server: &str, path: &str) -> (u16, Vec<u8>) {
    let t = gulfo::transport_for(&HttpOptions::default()).unwrap();
    let r = t.fetch(&[Request::get(format!("{server}{path}"), None)]).pop().unwrap().unwrap();
    (r.status, r.body)
}

pub fn image(path: &str) -> (Pixels, usize, usize) {
    let (status, body) = get(path);
    assert_eq!(status, 200, "{path}: {}", String::from_utf8_lossy(&body));
    decode(&body).unwrap()
}

pub fn error(path: &str) -> (u16, String) {
    let (status, body) = get(path);
    let v: Value = serde_json::from_slice(&body).unwrap_or_else(|_| panic!("{path}: {status} {}", String::from_utf8_lossy(&body)));
    (status, v["error"].as_str().unwrap_or_else(|| panic!("{v}")).to_string())
}

/// A response's head and body, sent `headers` too.
pub fn raw(path: &str, headers: &str) -> (String, Vec<u8>) {
    send(server(), &format!("GET /{path}"), headers, "")
}

pub fn post(path: &str, body: &Value) -> (u16, Value) {
    let body = body.to_string();
    let headers = format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len());
    let (head, answer) = send(server(), &format!("POST /{path}"), &headers, &body);
    (head[9..12].parse().unwrap(), serde_json::from_slice(&answer).unwrap())
}

/// The head and body of the answer to `what`, a method and path.
pub fn send(server: &str, what: &str, headers: &str, body: &str) -> (String, Vec<u8>) {
    use std::io::{Read, Write};
    let addr = server.trim_start_matches("http://").trim_end_matches('/');
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    write!(s, "{what} HTTP/1.1\r\nHost: {addr}\r\n{headers}Connection: close\r\n\r\n{body}").unwrap();
    let mut r = Vec::new();
    s.read_to_end(&mut r).unwrap();
    let end = r.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    (String::from_utf8_lossy(&r[..end]).to_ascii_lowercase(), r[end + 4..].to_vec())
}

pub fn text(path: &str) -> String {
    let (status, body) = get(path);
    let t = String::from_utf8(body).unwrap();
    assert_eq!(status, 200, "{path}: {t}");
    t
}
