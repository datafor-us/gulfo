//! Zarr stores, whose chunks are checked against the files they're from.
#![cfg(feature = "ows")]

mod library;

use gulfo::data::Data;
use gulfo::{File, GridSource, Grids};
use library::{common, data, error, get, raw, text};
use serde_json::{Value, json};

fn local(file: &str) -> File {
    File::open(data().join(file), &Grids::new(vec![GridSource::path(common::topo())])).unwrap()
}

fn doc(path: &str) -> Value {
    serde_json::from_str(&text(path)).unwrap()
}

/// An array's metadata, and its values as bytes: the chunks put together, those that aren't
/// there filled. Also the number that weren't.
fn values(path: &str) -> (Value, Vec<u8>, usize) {
    let m = doc(&format!("{path}/zarr.json"));
    let ints = |v: &Value| v.as_array().unwrap().iter().map(|n| n.as_u64().unwrap() as usize).collect::<Vec<_>>();
    let shape = ints(&m["shape"]);
    let chunks = ints(&m["chunk_grid"]["configuration"]["chunk_shape"]);
    let (fill, size): (Vec<u8>, usize) = match (m["data_type"].as_str().unwrap(), &m["fill_value"]) {
        ("float32", f) => (f.as_f64().map_or(f32::NAN, |x| x as f32).to_le_bytes().to_vec(), 4),
        ("float64", f) => (f.as_f64().unwrap_or(f64::NAN).to_le_bytes().to_vec(), 8),
        ("int64", f) => (f.as_i64().unwrap().to_le_bytes().to_vec(), 8),
        ("int32", f) => ((f.as_i64().unwrap() as i32).to_le_bytes().to_vec(), 4),
        ("int16", f) => ((f.as_i64().unwrap() as i16).to_le_bytes().to_vec(), 2),
        ("uint8", f) => (vec![f.as_u64().unwrap() as u8], 1),
        (t, _) => panic!("{t}"),
    };
    let mut out = fill.repeat(shape.iter().product());
    let counts: Vec<usize> = shape.iter().zip(&chunks).map(|(n, c)| n.div_ceil(*c)).collect();
    let mut absent = 0;
    for k in 0..counts.iter().product() {
        let at = place(k, &counts);
        let key = at.iter().map(|i| format!("/{i}")).collect::<String>();
        let (status, body) = get(&format!("{path}/c{key}"));
        if status == 404 {
            absent += 1;
            continue;
        }
        assert_eq!(status, 200, "{path}/c{key}");
        let n: usize = chunks.iter().product();
        let body = zstd::bulk::decompress(&body, n * size).unwrap();
        assert_eq!(body.len(), n * size, "{path}/c{key}");
        for (i, x) in body.chunks(size).enumerate() {
            let cell: Vec<usize> = place(i, &chunks).iter().zip(&at).zip(&chunks).map(|((i, k), c)| k * c + i).collect();
            if cell.iter().zip(&shape).all(|(i, n)| i < n) {
                let to = cell.iter().zip(&shape).fold(0, |a, (i, n)| a * n + i) * size;
                out[to..to + size].copy_from_slice(x);
            } else {
                assert_eq!(x, fill, "{path}/c{key} is padded with the fill value");
            }
        }
    }
    (m, out, absent)
}

/// Where the `k`th of a box is.
fn place(mut k: usize, shape: &[usize]) -> Vec<usize> {
    let mut at = vec![0; shape.len()];
    for d in (0..shape.len()).rev() {
        at[d] = k % shape[d];
        k /= shape[d];
    }
    at
}

fn floats(path: &str) -> Vec<f64> {
    values(path).1.chunks(8).map(|b| f64::from_le_bytes(b.try_into().unwrap())).collect()
}

fn ints(path: &str) -> Vec<i64> {
    values(path).1.chunks(8).map(|b| i64::from_le_bytes(b.try_into().unwrap())).collect()
}

fn strings(path: &str) -> Vec<String> {
    let (status, body) = get(&format!("{path}/c/0"));
    assert_eq!(status, 200);
    let b = zstd::bulk::decompress(&body, 1 << 16).unwrap();
    let int = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    let mut at = 4;
    let read = |_| {
        let n = int(at);
        at += 4 + n;
        String::from_utf8(b[at - n..at].to_vec()).unwrap()
    };
    (0..int(0)).map(read).collect()
}

#[test]
fn every_level_is_whole() {
    let check = |file: &str, id: &str, array: &str| {
        let f = local(file);
        let a = &f[array];
        let levels = a.levels;
        for level in 0..=levels {
            let want = a.read(level).unwrap();
            let mut paths = vec![];
            if level == 0 {
                paths.push(format!("zarr/{id}/{array}/{array}"));
            }
            if levels > 0 {
                paths.push(format!("zarr/{id}/{array}/overviews/{level}/{array}"));
            }
            for p in paths {
                let (m, got, _) = values(&p);
                assert_eq!(m["shape"], json!(want.shape), "{p}");
                assert_eq!(m["data_type"], want.data.dtype().name(), "{p}");
                assert!(got == *want.data.le_bytes(), "{p}: the values differ");
            }
        }
    };
    std::thread::scope(|s| {
        s.spawn(|| check("reg.gulfo", "reg", "v"));
        s.spawn(|| check("reg.gulfo", "reg", "n"));
        s.spawn(|| check("irr.gulfo", "irr", "w"));
        s.spawn(|| check("sub.gulfo", "sub", "w"));
        s.spawn(|| check("deep/er/cover.gulfo", "deep/er/cover", "cover"));
        s.spawn(|| check("zones.gulfo", "zones", "w"));
    });
}

#[test]
fn groups() {
    let g = doc("zarr/reg/v/zarr.json");
    assert_eq!((&g["zarr_format"], &g["node_type"]), (&json!(3), &json!("group")));
    let a = &g["attributes"];
    assert_eq!(a["spatial:transform"], json!([10.0, 0.0, 0.0, 0.0, -10.0, 3000.0]));
    assert_eq!(a["spatial:shape"], json!([300, 200]));
    let inside = g["consolidated_metadata"]["metadata"].as_object().unwrap();
    // what's listed is what's there
    for (k, m) in inside {
        assert_eq!(&doc(&format!("zarr/reg/v/{k}/zarr.json")), m, "{k}");
    }
    assert_eq!(inside["v"]["dimension_names"], json!(["entry", "year", "y", "x"]));
    assert_eq!(inside["v"]["attributes"]["coordinates"], "scenario n spatial_ref");
    assert_eq!(inside["spatial_ref"]["attributes"]["GeoTransform"], "0 10 0 3000 0 -10");

    // a dataset's arrays are the groups they are alone, without their overviews
    let all = doc("zarr/reg/zarr.json");
    let nodes = all["consolidated_metadata"]["metadata"].as_object().unwrap();
    assert!(nodes.contains_key("n") && nodes.contains_key("n/n") && nodes["v"]["node_type"] == "group");
    assert!(inside.iter().all(|(k, m)| nodes[&format!("v/{k}")] == *m));
    assert!(!nodes.keys().any(|k| k.contains("overviews")));

    let o = doc("zarr/reg/v/overviews/zarr.json");
    let scales = &o["attributes"]["multiscales"];
    assert_eq!(scales["layout"].as_array().unwrap().len(), 2);
    assert_eq!(scales["layout"][1]["derived_from"], "0");
    assert_eq!(scales["layout"][1]["spatial:shape"], json!([150, 100]));
    let one = doc("zarr/reg/v/overviews/1/zarr.json");
    assert_eq!(one["attributes"]["spatial:transform"], json!([20.0, 0.0, 0.0, 0.0, -20.0, 3000.0]));
    assert_eq!(o["consolidated_metadata"]["metadata"]["1/v"], one["consolidated_metadata"]["metadata"]["v"]);
}

#[test]
fn coordinates() {
    assert_eq!(strings("zarr/reg/v/scenario"), ["a", "b", "c"]);
    assert_eq!(ints("zarr/reg/v/year"), [2020, 2030, 2040, 2050]);
    assert_eq!(ints("zarr/reg/v/entry"), [0, 1, 2]);
    let y = floats("zarr/reg/v/y");
    assert_eq!((y.len(), y[0], y[299]), (300, 2995.0, 5.0));
    let x = floats("zarr/reg/v/overviews/1/x");
    assert_eq!((x.len(), x[0], x[99]), (100, 10.0, 1990.0));

    // the one column tells the entries apart
    let m = doc("zarr/zones/w/w/zarr.json");
    assert_eq!(m["dimension_names"], json!(["run", "year", "cell"]));
    assert_eq!(strings("zarr/zones/w/run"), ["r"]);
    assert_eq!(ints("zarr/zones/w/cell"), [40, 10, 30, 20]);
    let x = floats("zarr/zones/w/x");
    assert!(x[..3] == [100.0, 1200.0, 700.0] && x[3].is_nan());
    // the cells' attributes; a null string is an empty one
    assert_eq!(strings("zarr/zones/w/name"), ["A", "Bb", "", "Ddd"]);
    assert_eq!(ints("zarr/zones/w/value"), [5, 6, 7, 8]);
    let cover = doc("zarr/deep/er/cover/cover/cover/zarr.json");
    assert_eq!(cover["dimension_names"], json!(["bbox", "y", "x"]));
}

#[test]
fn no_data_is_no_chunk() {
    let (m, got, absent) = values("zarr/reg/v/v");
    let have = local("reg.gulfo")["v"].read(0).unwrap();
    let Data::Float32(v) = &have.data else { panic!() };
    // as many as there are chunks without a value
    let ints = |v: &Value| v.as_array().unwrap().iter().map(|n| n.as_u64().unwrap() as usize).collect::<Vec<_>>();
    let (shape, chunks) = (ints(&m["shape"]), ints(&m["chunk_grid"]["configuration"]["chunk_shape"]));
    let counts: Vec<usize> = shape.iter().zip(&chunks).map(|(n, c)| n.div_ceil(*c)).collect();
    let mut full = std::collections::HashSet::new();
    for (i, _) in v.iter().enumerate().filter(|(_, x)| !x.is_nan()) {
        full.insert(place(i, &shape).iter().zip(&chunks).map(|(i, c)| i / c).collect::<Vec<_>>());
    }
    assert_eq!(absent, counts.iter().product::<usize>() - full.len());
    assert_eq!(got.len(), 4 * v.len());
}

#[test]
fn keys_that_arent_there() {
    for k in [
        "nothing/zarr.json",
        "reg/x/zarr.json",
        "reg/v/.zmetadata",
        "reg/v/.zgroup",
        "reg/v/zarr.json/zarr.json",
        "reg/v/v/.zarray",
        "reg/v/v/c/0/0/0",
        "reg/v/v/c/9/0/0/0",
        "reg/v/v/c/18446744073709551615/0/0/0",
        "reg/v/v/c/00/0/0/0",
        "reg/v/year/c/1",
        "reg/v/overviews/2/zarr.json",
        "zones/w/overviews/zarr.json",
        "zones/w/overviews/0/zarr.json",
    ] {
        assert_eq!(error(&format!("zarr/{k}")).0, 404, "{k}");
    }
    // one that has to be told what to compare
    assert_eq!(error("zarr/diff/difference/zarr.json").0, 400);
    assert_eq!(doc("zarr/double/doubled/doubled/zarr.json")["shape"], json!([3, 4, 300, 200]));
}

#[test]
fn sending() {
    let path = "zarr/reg/v/year/c/0";
    let (_, whole) = get(path);
    let (head, part) = raw(path, "Range: bytes=2-5\r\nAccept-Encoding: gzip\r\n");
    assert!(head.contains(" 206 ") && head.contains(&format!("content-range: bytes 2-5/{}", whole.len())), "{head}");
    assert_eq!(part, whole[2..6]);
    let (head, body) = raw(path, "Accept-Encoding: gzip\r\n");
    assert!(head.contains("content-type: application/octet-stream") && !head.contains("content-encoding"), "{head}");
    assert_eq!(body, whole);
    let tag = head.lines().find_map(|l| l.strip_prefix("etag: ")).unwrap().to_string();
    let tag = tag.replace("w/", "W/");
    assert!(raw(path, &format!("If-None-Match: {tag}\r\n")).0.contains(" 304 "));
    assert_eq!(doc("gulfo-library.json")["server"]["zarr"], "zarr/");
}
