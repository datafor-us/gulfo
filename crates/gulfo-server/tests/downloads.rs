//! Downloads, checked against the files they're from.
#![cfg(feature = "ows")]

mod library;

use std::path::PathBuf;

use gulfo::analysis::plan::Dataset;
use gulfo::data::NdArray;
use gulfo::{File, Grid, GridSource, Grids};
use library::{common, data, error, get, raw, text};
use serde_json::Value;

/// A downloaded file, opened with the grids of `grids`.
fn open(path: &str, name: &str, grids: &Grids) -> gulfo::Result<File> {
    let (status, body) = get(path);
    assert_eq!(status, 200, "{path}: {}", String::from_utf8_lossy(&body));
    let dir = common::scratch("server-downloads");
    std::fs::create_dir_all(&dir).unwrap();
    let p: PathBuf = dir.join(format!("{name}-{}.gulfo", std::process::id()));
    std::fs::write(&p, body).unwrap();
    File::open(&p, grids)
}

fn topo() -> Grids {
    Grids::new(vec![GridSource::path(common::topo())])
}

fn local(file: &str) -> File {
    File::open(data().join(file), &topo()).unwrap()
}

fn same(a: &NdArray, b: &NdArray, what: &str) {
    assert_eq!(a.shape, b.shape, "{what}");
    let bits = |a: &NdArray| a.data.to_f64().iter().map(|x| x.to_bits()).collect::<Vec<_>>();
    assert!(a.data.dtype() == b.data.dtype() && bits(a) == bits(b), "{what}: the values differ");
}

fn to(n: usize) -> Vec<usize> {
    (0..n).collect()
}

#[test]
fn rows() {
    let csv = text("ows/zones/w/data.csv");
    assert_eq!(csv, "run,year,cell,x,y,value\nr,2020,40,100.0,100.0,0.1\nr,2020,30,700.0,1700.0,7.5\nr,2020,20,,,1.0\n");
    let csv = text("ows/zones/w/data.csv?year=*&wide=year&missing=true&attributes=true");
    let want = "run,cell,x,y,name,cell_value,2020,2030,2040
r,40,100.0,100.0,A,5,0.1,1.1,2.1
r,10,1200.0,200.0,Bb,6,,,3.3
r,30,700.0,1700.0,,7,7.5,,
r,20,,,Ddd,8,1.0,2.0,
";
    assert_eq!(csv, want);
    let lines = text("ows/zones/w/data.ndjson?year=2030,2040&cell=10,20");
    let rows: Vec<Value> = lines.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let short: Vec<_> = rows.iter().map(|r| (r["year"].as_i64(), r["cell"].as_i64(), r["value"].as_f64())).collect();
    assert_eq!(short, [(Some(2030), Some(20), Some(2.0)), (Some(2040), Some(10), Some(3.3))]);
}

#[test]
fn every_value_is_in_the_rows() {
    let f = local("reg.gulfo");
    let a = f["v"].read(0).unwrap().data.to_f64();
    let Grid::Regular(g) = &*f.grid else { panic!() };
    let mask = g.mask(0).unwrap().unwrap();
    let csv = text("ows/reg/v/data.csv?all=true");
    let mut lines = csv.lines();
    assert_eq!(lines.next(), Some("scenario,n,year,row,col,x,y,value"));
    let mut n = 0;
    for l in lines {
        let c: Vec<&str> = l.split(',').collect();
        let e = ["a", "b", "c"].iter().position(|s| *s == c[0]).unwrap();
        let year: usize = c[2].parse().unwrap();
        let (row, col): (usize, usize) = (c[3].parse().unwrap(), c[4].parse().unwrap());
        assert_eq!(c[5].parse::<f64>().unwrap(), 10.0 * col as f64 + 5.0);
        assert_eq!(c[6].parse::<f64>().unwrap(), 2995.0 - 10.0 * row as f64);
        let at = ((e * 4 + (year - 2020) / 10) * 300 + row) * 200 + col;
        assert!(mask[row * 200 + col]);
        assert_eq!(f64::from(c[7].parse::<f32>().unwrap()), a[at], "{l}");
        n += 1;
    }
    let given = a.iter().enumerate().filter(|(i, x)| !x.is_nan() && mask[i % 60_000]).count();
    assert_eq!(n, given);
}

#[test]
fn choices() {
    let years = |q: &str| {
        let t = text(&format!("ows/zones/w/data.csv?missing=true&cell=40&{q}"));
        t.lines().skip(1).map(|l| l.split(',').nth(1).unwrap().to_string()).collect::<Vec<_>>().join(",")
    };
    assert_eq!(years("year=*"), "2020,2030,2040");
    assert_eq!(years("year=2020,2040"), "2020,2040");
    assert_eq!(years("time=2030/.."), "2030,2040");
    assert_eq!(years("time=/2030"), "2020,2030");
    assert_eq!(years("all=true&year=2030"), "2030");
    assert_eq!(years(""), "2020");
    // the cells a box overlaps, whatever CRS it's in
    let cells = |q: &str| {
        let t = text(&format!("ows/zones/w/data.csv?missing=true&{q}"));
        t.lines().skip(1).map(|l| l.split(',').nth(2).unwrap().to_string()).collect::<Vec<_>>().join(",")
    };
    assert_eq!(cells("bbox=950,50,1350,150"), "10");
    assert_eq!(cells("bbox=850,50,1350,150"), "40,10");
    assert_eq!(cells("bbox=-180,-90,180,90&bbox-crs=CRS:84"), "40,10,30");
    assert_eq!(cells("bbox=9000,9000,9001,9001"), "");
    let t = text("ows/reg/n/data.csv?missing=true&bbox=10,2970,30,2990");
    let at: Vec<String> = t.lines().skip(1).map(|l| l.split(',').skip(1).take(2).collect::<Vec<_>>().join(":")).collect();
    assert_eq!(at, ["1:1", "1:2", "2:1", "2:2"]);

    for (q, status, says) in [
        ("reg/v/data.csv?year=1999", 404, "1999"),
        ("reg/v/data.csv?cell=1", 400, "bbox"),
        ("reg/v/data.csv?overview=2", 400, "overview"),
        ("reg/v/data.csv?bbox=3,2,1,0", 400, "bbox"),
        ("reg/v/data.csv?wide=cell", 400, "cell"),
        ("zones/w/data.csv?cell=40,41", 404, "no cell 41"),
        ("zones/w/data.csv?cell=a", 400, "cell"),
        ("zones/w/data.tif", 400, "regular grid"),
        ("reg/v/data.csv?points=1", 400, "x,y;x,y"),
        ("reg/v/data.csv?points=1,2&bbox=0,0,1,1", 400, "leave out"),
        ("reg/v/data.csv?columns=value,cell", 400, "there are scenario, n, year, row, col, x, y, value"),
        ("zones/w/data.csv?columns=geometry", 400, "only Parquet"),
        ("reg/v/data.tif?points=1,2", 400, "points is for"),
        ("zones/w/data.gulfo?columns=value", 400, "columns is for"),
        ("reg/v/data.tif?compression=lzw", 400, "zstd or deflate"),
        ("irr/w/data.gulfo?overview=1", 400, "overview"),
        ("reg/v/data.gulfo?bbox=9000,9000,9001,9001", 400, "no cells"),
    ] {
        let (code, message) = error(&format!("ows/{q}"));
        assert!(code == status && message.contains(says), "{q}: {code} {message}");
    }
}

#[test]
fn points() {
    // cells in the points' order, one of them twice, without the point that's outside
    let csv = text("ows/zones/w/data.csv?points=700,1700;9999,9999;105,105;100,100&points-crs=EPSG:32615&year=2030/2040");
    assert_eq!(
        csv,
        "run,year,point,cell,x,y,value\nr,2030,2,40,100.0,100.0,1.1\nr,2030,3,40,100.0,100.0,1.1\nr,2040,2,40,100.0,100.0,2.1\nr,2040,3,40,100.0,100.0,2.1\n"
    );
    let csv = text("ows/zones/w/data.csv?points=700,1700;105,105&points-crs=EPSG:32615&year=*&wide=year&columns=2040,point,name,2020");
    assert_eq!(csv, "2040,point,name,2020\n,0,,7.5\n2.1,1,A,0.1\n");
    assert_eq!(text("ows/zones/w/data.csv?points=0,0").lines().count(), 1);
    // many, all over a regular grid, have the values that all of it has
    let whole = text("ows/reg/v/data.csv?all=true&missing=true");
    let at: Vec<(usize, usize)> = (0..200).map(|i| (i * 7919 % 300, i * 104_729 % 200)).collect();
    let points: Vec<String> = at.iter().map(|(r, c)| format!("{},{}", c * 10 + 3, 2997 - *r as i64 * 10)).collect();
    let few = text(&format!("ows/reg/v/data.csv?all=true&missing=true&points-crs=EPSG:32615&points={}", points.join(";")));
    let whole: Vec<&str> = whole.lines().skip(1).collect();
    let few: Vec<&str> = few.lines().skip(1).collect();
    assert_eq!(few.len(), 12 * at.len());
    for (i, l) in few.iter().enumerate() {
        let (r, c) = at[i % at.len()];
        let mut l: Vec<&str> = l.split(',').collect();
        assert_eq!(l.remove(3), (i % at.len()).to_string());
        assert_eq!(l.join(","), whole[i / at.len() * 60_000 + r * 200 + c]);
    }
    // in longitude and latitude by default, on any turn of the globe, and in an overview
    let one = |q: &str| text(&format!("ows/deep/er/cover/cover/data.csv?columns=row,col&{q}"));
    let cell = one("points=-89.95,29.95");
    assert_eq!(cell.lines().count(), 2);
    assert_eq!(one("points=270.05,29.95"), cell);
    assert_eq!(text("ows/reg/v/data.csv?overview=1&points=105,2950&points-crs=EPSG:32615&columns=row,col,x"), "row,col,x\n2,5,110.0\n");
}

#[test]
fn columns() {
    // without values there's a row for each combination of what the columns say
    let of = |q: &str| text(&format!("ows/zones/w/data.csv?{q}"));
    assert_eq!(of("columns=cell,name"), "cell,name\n40,A\n10,Bb\n30,\n20,Ddd\n");
    assert_eq!(of("columns=year&all=true"), "year\n2020\n2030\n2040\n");
    assert_eq!(of("columns=year,cell&year=2020,2030&cell=10,20"), "year,cell\n2020,10\n2020,20\n2030,10\n2030,20\n");
    assert_eq!(of("columns=point,cell&points=105,105;700,1700&points-crs=EPSG:32615&all=true"), "point,cell\n0,40\n1,30\n");
    assert_eq!(of("columns=value,cell"), "value,cell\n0.1,40\n7.5,30\n1.0,20\n");
    assert_eq!(text("ows/zones/w/data.ndjson?columns=value,cell&cell=40"), "{\"value\":0.1,\"cell\":40}\n");
    // rows without data in the columns given are left out
    assert_eq!(of("columns=cell,2040&all=true&wide=year"), "cell,2040\n40,2.1\n10,3.3\n");
    assert_eq!(text("ows/reg/v/data.csv?columns=col&bbox=0,0,30,3000"), "col\n0\n1\n2\n");
}

#[test]
fn analyses() {
    let t = text("ows/double/doubled/data.csv?all=true&k=3");
    let v = text("ows/reg/v/data.csv?all=true");
    assert_eq!(t.lines().count(), v.lines().count());
    let last = |l: &str| l.rsplit(',').next().unwrap().parse::<f32>().unwrap();
    for (a, b) in t.lines().zip(v.lines()).skip(1).step_by(997) {
        assert!((last(a) - 3.0 * last(b)).abs() < 1e-3, "{a} {b}");
    }
}

#[test]
fn gulfo_files() {
    // whole arrays: values, overviews, catalog and axes, with grids in the files
    for (url, file, array) in [
        ("reg/v", "reg.gulfo", "v"),
        ("reg/n", "reg.gulfo", "n"),
        ("irr/w", "irr.gulfo", "w"),
        ("zones/w", "zones.gulfo", "w"),
        ("deep/er/cover/cover", "deep/er/cover.gulfo", "cover"),
    ] {
        let a = local(file);
        let b = open(&format!("ows/{url}/data.gulfo?all=true"), &url.replace('/', "-"), &Grids::none()).unwrap();
        let (a, b) = (&a[array], &b[array]);
        assert_eq!(a.grid.fingerprint(), b.grid.fingerprint(), "{url}");
        assert_eq!(a.levels, b.levels, "{url}");
        for l in 0..=a.levels {
            same(&a.read(l).unwrap(), &b.read(l).unwrap(), &format!("{url} level {l}"));
        }
        assert_eq!(a.attrs, b.attrs, "{url}");
    }
    // some of a regular grid, on a grid of its own
    let whole = local("reg.gulfo");
    let f = open("ows/reg/v/data.gulfo?scenario=a,b&year=2030/2040&bbox=203,1004,887,2333", "window", &Grids::none()).unwrap();
    let Grid::Regular(g) = &*f.grid else { panic!() };
    assert_eq!((g.transform, g.shape), ([10.0, 0.0, 200.0, 0.0, -10.0, 2340.0], (134, 69)));
    let idx = [vec![0, 1], vec![1, 2], (66..200).collect(), (20..89).collect()];
    same(&whole.read("v", &idx, 0).unwrap(), &f["v"].read(0).unwrap(), "window");
    // some of an irregular one's cells refer to its grid, as does all of it with grid=false
    let irr = local("irr.gulfo");
    let Grid::Irregular(g) = &*irr.grid else { panic!() };
    let ids = g.ids(0).unwrap();
    let url = format!("ows/irr/w/data.gulfo?all=true&cell={},{}", ids[40], ids[3]);
    assert!(open(&url, "cells", &Grids::none()).is_err());
    let f = open(&url, "cells", &topo()).unwrap();
    let shape = irr["w"].shape(0);
    same(&irr.read("w", &[to(shape[0]), to(shape[1]), vec![3, 40]], 0).unwrap(), &f["w"].read(0).unwrap(), "cells");
    assert!(open("ows/irr/w/data.gulfo?grid=false", "whole", &Grids::none()).is_err());
    // a subset's cells
    let (a, b) = (local("sub.gulfo"), open("ows/sub/w/data.gulfo?all=true", "sub", &topo()).unwrap());
    same(&a["w"].read(0).unwrap(), &b["w"].read(0).unwrap(), "sub");
}

#[test]
fn in_pieces() {
    let path = "ows/reg/v/data.tif?scenario=b&year=2030";
    let (_, whole) = get(path);
    assert_eq!(whole[..4], *b"II*\0");
    let (head, part) = raw(path, "Range: bytes=100-299\r\n");
    assert!(head.starts_with("http/1.1 206") && head.contains(&format!("content-range: bytes 100-299/{}", whole.len())), "{head}");
    assert_eq!(part, whole[100..300]);
    assert!(raw(path, "Range: bytes=99999999-\r\n").0.starts_with("http/1.1 416"));
    let (head, _) = raw(path, "");
    assert!(head.contains("content-disposition: attachment; filename=\"reg_v_scenario-b_year-2030.tif\""), "{head}");
    assert!(head.contains("content-type: image/tiff"), "{head}");
}

#[test]
fn names() {
    let name = |path: &str| {
        let (head, _) = raw(path, "");
        let from = head.find("filename=\"").unwrap_or_else(|| panic!("{path}: {head}")) + 10;
        head[from..].split('"').next().unwrap().to_string()
    };
    assert_eq!(name("ows/deep/er/cover/cover/data.tif?bbox=-90,29.5,-89,30"), "deep_er_cover.tif");
    assert_eq!(name("ows/zones/w/data.csv?year=*"), "zones_w_year-all.csv");
    assert_eq!(name("ows/zones/w/data.csv?year=2020,2040"), "zones_w_year-2020-2040.csv");
    assert_eq!(
        name("ows/diff/difference/data.csv?a=2030&b=2020&scenario=a&bbox=0,2900,50,3000"),
        "diff_difference_a-2030_b-2020_scenario-a.csv"
    );
    let url = "ows/change/change/data.csv?data=deep/er/cover&dim=bbox&arr=cover&a=7&b=8";
    assert_eq!(name(url), "change_data-deep_er_cover_dim-bbox_arr-cover_a-7_b-8.csv");
}

#[cfg(not(feature = "parquet"))]
#[test]
fn parquet_is_optional() {
    let (code, message) = error("ows/reg/v/data.parquet");
    assert!(code == 501 && message.contains("without Parquet"), "{message}");
}

#[cfg(feature = "parquet")]
#[test]
fn parquet() {
    use arrow_array::cast::AsArray;
    use arrow_array::types::{Float32Type, Int64Type};
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    let read = |path: &str| {
        let (status, body) = get(path);
        assert_eq!(status, 200, "{path}");
        let b = ParquetRecordBatchReaderBuilder::try_new(axum::body::Bytes::from(body)).unwrap();
        let meta = b.metadata().file_metadata().key_value_metadata().cloned().unwrap_or_default();
        let geo = meta.into_iter().find(|k| k.key == "geo").map(|k| serde_json::from_str::<Value>(&k.value.unwrap()).unwrap());
        (b.build().unwrap().map(Result::unwrap).collect::<Vec<_>>(), geo)
    };
    // the rows of the CSV, over more than one batch
    let (batches, geo) = read("ows/reg/v/data.parquet?all=true");
    assert!(geo.is_none());
    let csv = text("ows/reg/v/data.csv?all=true");
    let mut lines = csv.lines().skip(1);
    for b in &batches {
        let (s, row, v) =
            (b["scenario"].as_string::<i32>(), b["row"].as_primitive::<Int64Type>(), b["value"].as_primitive::<Float32Type>());
        for i in 0..b.num_rows() {
            let c: Vec<&str> = lines.next().unwrap().split(',').collect();
            assert_eq!((c[0], c[3].parse().unwrap(), c[7].parse().unwrap()), (s.value(i), row.value(i), v.value(i)));
        }
    }
    assert!(lines.next().is_none());
    // cells with their outlines
    let (b, geo) = read("ows/zones/w/data.parquet?missing=true");
    assert_eq!(geo.unwrap()["columns"]["geometry"]["encoding"], "WKB");
    let g = b[0]["geometry"].as_binary::<i32>();
    let nulls: Vec<bool> = (0..4).map(|i| arrow_array::Array::is_null(g, i)).collect();
    assert_eq!(nulls, [false, false, false, true]);
    assert_eq!(g.value(0)[..9], [1, 3, 0, 0, 0, 2, 0, 0, 0]);
    let (b, geo) = read("ows/zones/w/data.parquet?all=true&columns=geometry,cell&points=700,1700&points-crs=EPSG:32615");
    assert!(geo.is_some() && b[0].num_rows() == 1);
    let names: Vec<_> = b[0].schema().fields().iter().map(|f| f.name().clone()).collect();
    assert_eq!((names, b[0]["cell"].as_primitive::<Int64Type>().value(0)), (vec!["geometry".into(), "cell".into()], 30));
    let (b, _) = read("ows/zones/w/data.parquet?year=2030&columns=value");
    assert_eq!((b[0].num_columns(), b[0].num_rows()), (1, 2));
    // a row per cell and year has none unless asked
    assert!(read("ows/zones/w/data.parquet?all=true").1.is_none());
    assert!(read("ows/zones/w/data.parquet?all=true&geometry=true").1.is_some());
}
