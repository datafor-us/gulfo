//! Write a library of made-up data to try the Explorer on, and to test it with:
//! `cargo run --release -p gulfo-wasm --example demo -- DIRECTORY`

use std::path::Path;

use gulfo::data::{DType, Data, NdArray, Scalar};
use gulfo::grid::{NewCells, NewIrregular, NewLevel};
use gulfo::overview::Method;
use gulfo::table::{ColType, Column, Table, Values};
use gulfo::{ArraySpec, File, LibraryOptions, NewGrid, RegularGrid, Result};
use serde_json::json;

const SCENARIOS: [&str; 2] = ["low", "high"];
const YEARS: [i64; 6] = [2025, 2030, 2035, 2040, 2045, 2050];
const DAYS: usize = 365;

/// The estuary's pixels, 30 m wide.
const SHAPE: (usize, usize) = (900, 1300);
const ORIGIN: [f64; 2] = [430_000.0, 6_010_000.0];
const PIXEL: f64 = 30.0;

fn ints(name: &str, v: &[i64]) -> Column {
    Column::new(name, ColType::Prim(DType::Int64), Values::Prim(Data::Int64(v.to_vec())))
}

fn strings(name: &str, v: &[&str]) -> Column {
    let data = v.iter().flat_map(|x| x.bytes()).collect();
    Column::new(name, ColType::String, Values::Bytes { lens: v.iter().map(|x| x.len() as i32).collect(), data })
}

fn table(c: Column) -> Table {
    Table { rows: c.len(), columns: vec![c] }
}

/// Days since 1970 of the first of month `m` (from 0) of 2024.
fn month(m: usize) -> i64 {
    const DAYS: [i64; 12] = [0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335];
    19_723 + DAYS[m]
}

/// Smooth noise from -1 to 1: a few waves of different directions and lengths.
fn waves(x: f64, y: f64) -> f64 {
    let w = |a: f64, b: f64, p: f64| (a * x + b * y + p).sin();
    (w(3.1, 1.7, 0.3) + w(-2.3, 4.1, 1.9) + 0.6 * w(7.9, 6.1, 4.0) + 0.4 * w(-13.0, 17.0, 2.2) + 0.2 * w(41.0, 29.0, 0.7)) / 3.2
}

/// Land surface in metres at a place in the estuary, `x` and `y` from 0 to 1: a channel
/// winding to the sea in the west, marsh beside it, and hills in the east.
fn surface(x: f64, y: f64, sinking: f64) -> f64 {
    let channel = 0.5 + 0.18 * (x * 7.0).sin() * (1.0 - 0.4 * x);
    let width = 0.02 + 0.16 * (1.0 - x).powi(3);
    let d = (y - channel).abs() / width;
    let bank = 6.0 * (x * x) + 1.4 * waves(x * 4.0, y * 3.0) * (0.3 + x);
    let v = if d < 1.0 { -6.0 * (1.0 - d * d) * (1.0 - 0.5 * x) } else { (bank * (1.0 - (-0.35 * (d - 1.0)).exp())).max(-1.5) };
    v - sinking * (1.0 - x)
}

fn place(r: usize, c: usize) -> (f64, f64) {
    ((c as f64 + 0.5) / SHAPE.1 as f64, (r as f64 + 0.5) / SHAPE.0 as f64)
}

fn sinking(s: usize, t: usize) -> f64 {
    [0.12, 0.35][s] * t as f64
}

fn estuary() -> Result<NewGrid> {
    let (h, w) = SHAPE;
    // a rounded study area
    let mask = (0..h * w).map(|i| {
        let (x, y) = place(i / w, i % w);
        (2.0 * x - 1.0).powi(4) + (2.0 * y - 1.0).powi(4) < 0.96
    });
    let t = [PIXEL, 0.0, ORIGIN[0], 0.0, -PIXEL, ORIGIN[1]];
    Ok(NewGrid::Regular(RegularGrid::new("EPSG:25832", t, SHAPE, Some(mask.collect()), None)?))
}

fn dimensions() -> serde_json::Value {
    json!([
        {"name": "scenario", "long_name": "Scenario", "labels": [
            {"value": "low", "label": "Slow sinking", "description": "Land sinks 24 mm a year"},
            {"value": "high", "label": "Fast sinking", "description": "Land sinks 70 mm a year"}]},
        {"name": "year", "long_name": "Year"}
    ])
}

fn elevation(p: &Path) -> Result<()> {
    let attrs = json!({"title": "Land surface", "source": "Made-up data", "attribution": {"text": "Example Survey", "url": "https://example.org/survey"}, "facets": {"area": "estuary", "variable": "elevation"}});
    let mut f = File::create(p, estuary()?, attrs, false)?;
    let mut spec = ArraySpec::new(DType::Int16, &[1, 3, 256, 256]).axis("year", ints("year", &YEARS), None).fill(Scalar::Int(-32768));
    spec = spec.overview(Method::Mean);
    spec.attrs = json!({
        "long_name": "Surface elevation", "units": "cm", "display": {"units": "m", "scale": 0.01, "decimals": 2},
        "dimensions": dimensions(), "default": {"scenario": "high", "year": 2050},
        "style": {"type": "ramp", "stops": [[-600, "#08306b"], [-100, "#4292c6"], [0, "#c6dbef"], [1, "#74a57f"], [200, "#d9d28b"], [600, "#a0724a"]]},
        "styles": {
            "bands": {"title": "Bands", "type": "classes", "breaks": [-1000, -200, 0, 100, 300, 2000],
                      "colors": ["#08519c", "#6baed6", "#a1d99b", "#fee391", "#cc4c02"],
                      "labels": ["Deep water", "Shallow water", "Marsh", "Low land", "High land"]},
            "grey": {"title": "Greys", "type": "stretch", "colors": ["#111111", "#eeeeee"], "percentiles": [2, 98]}}});
    f.create_array("elevation", spec)?;
    for (s, name) in SCENARIOS.iter().enumerate() {
        let data = (0..YEARS.len() * SHAPE.0 * SHAPE.1).map(|i| {
            let (x, y) = place(i / SHAPE.1 % SHAPE.0, i % SHAPE.1);
            (surface(x, y, sinking(s, i / (SHAPE.0 * SHAPE.1))) * 100.0).round() as i16
        });
        let data = NdArray::new(vec![1, YEARS.len(), SHAPE.0, SHAPE.1], Data::Int16(data.collect()))?;
        f.array_mut("elevation").unwrap().append(&table(strings("scenario", &[name])), Some(&data))?;
    }
    f.close()
}

fn cover(p: &Path) -> Result<()> {
    let attrs = json!({"title": "Land cover", "source": "Made-up data", "facets": {"area": "estuary", "variable": "cover"}});
    let mut f = File::create(p, estuary()?, attrs, false)?;
    let mut spec = ArraySpec::new(DType::UInt8, &[1, 3, 256, 256]).axis("year", ints("year", &YEARS), None).fill(Scalar::UInt(0));
    spec = spec.overview(Method::Mode);
    spec.attrs = json!({
        "long_name": "Land cover", "dimensions": dimensions(),
        "categories": [
            {"value": 1, "label": "Open water", "color": "#3f7fbf"}, {"value": 2, "label": "Mudflat", "color": "#b8a07a"},
            {"value": 3, "label": "Marsh", "color": "#6fae5c"}, {"value": 4, "label": "Farmland", "color": "#e5cf73"},
            {"value": 5, "label": "Woodland", "color": "#2f6b3a"}]});
    f.create_array("cover", spec)?;
    for (s, name) in SCENARIOS.iter().enumerate() {
        let data = (0..YEARS.len() * SHAPE.0 * SHAPE.1).map(|i| {
            let (x, y) = place(i / SHAPE.1 % SHAPE.0, i % SHAPE.1);
            match surface(x, y, sinking(s, i / (SHAPE.0 * SHAPE.1))) {
                v if v < -0.8 => 1,
                v if v < 0.0 => 2,
                v if v < 1.0 => 3,
                _ if waves(x * 9.0, y * 6.0) > 0.25 => 5,
                _ => 4,
            }
        });
        let data = NdArray::new(vec![1, YEARS.len(), SHAPE.0, SHAPE.1], Data::UInt8(data.collect()))?;
        f.array_mut("cover").unwrap().append(&table(strings("scenario", &[name])), Some(&data))?;
    }
    f.close()
}

/// Hexagons over the estuary: one with a hole, one of two parts and one without a shape.
fn hexagons() -> (NewIrregular, Vec<[f64; 2]>) {
    const R: f64 = 700.0;
    let (w, h) = (SHAPE.1 as f64 * PIXEL, SHAPE.0 as f64 * PIXEL);
    let hexagon = |x: f64, y: f64, r: f64| -> Vec<[f64; 2]> {
        (0..=6).map(|k| f64::from(k % 6) * std::f64::consts::FRAC_PI_3).map(|a| [x + r * a.cos(), y + r * a.sin()]).collect()
    };
    let mut parts: Vec<Vec<Vec<Vec<[f64; 2]>>>> = Vec::new();
    let mut at = Vec::new();
    for i in 0..(w / (1.5 * R)) as usize {
        for j in 0..(h / (3f64.sqrt() * R)) as usize {
            let x = R * (1.0 + 1.5 * i as f64);
            let y = 3f64.sqrt() * R * (j as f64 + 0.5 + 0.5 * (i % 2) as f64);
            let (u, v) = (2.0 * x / w - 1.0, 2.0 * y / h - 1.0);
            if u.powi(4) + v.powi(4) < 0.8 {
                at.push([x / w, y / h]);
                parts.push(vec![vec![hexagon(ORIGIN[0] + x, ORIGIN[1] - y, R)]]);
            }
        }
    }
    let n = parts.len();
    let [x, y] = parts[n / 2][0][0][0];
    parts[n / 2][0].push(hexagon(x - R, y, R / 2.0));
    let island = hexagon(ORIGIN[0] + 1500.0, ORIGIN[1] - 1500.0, R / 2.0);
    parts[0].push(vec![island]);
    parts[n - 1].clear();
    let area = |r: &[[f64; 2]]| (r.windows(2).map(|p| p[0][0] * p[1][1] - p[1][0] * p[0][1]).sum::<f64>() / 2.0).abs();
    let areas = parts.iter().map(|c| c.iter().map(|p| area(&p[0]) - p[1..].iter().map(|r| area(r)).sum::<f64>()).sum::<f64>().max(1.0));
    let bound = |k: usize, f: fn(f64, f64) -> f64| -> Vec<f64> {
        parts.iter().map(|c| c.iter().flatten().flatten().map(|p| p[k]).fold(f64::NAN, f)).collect()
    };
    const PLACES: [&str; 8] = ["Heron", "Reed", "Otter", "Gull", "Willow", "Sand", "Mussel", "Seal"];
    const KINDS: [&str; 5] = ["Marsh", "Bank", "Channel", "Flat", "Point"];
    let names: Vec<String> = (0..n)
        .map(|i| match i / 40 {
            0 => format!("{} {}", PLACES[i % 8], KINDS[i % 5]),
            k => format!("{} {} {}", PLACES[i % 8], KINDS[i % 5], k + 1),
        })
        .collect();
    let level = NewLevel {
        ids: (0..n as i64).map(|i| 1001 + i).collect(),
        area: areas.collect(),
        x: parts.iter().map(|c| c.first().map_or(f64::NAN, |p| p[0][0][0] - R / 4.0)).collect(),
        y: parts.iter().map(|c| c.first().map_or(f64::NAN, |p| p[0][0][1])).collect(),
        bounds: [bound(0, f64::min), bound(1, f64::min), bound(0, f64::max), bound(1, f64::max)],
        parent: None,
        cells: NewCells::Wkb(parts.iter().map(|c| (!c.is_empty()).then(|| wkb(c))).collect()),
        attributes: vec![
            strings("name", &names.iter().map(String::as_str).collect::<Vec<_>>()),
            strings(
                "shore",
                &at.iter()
                    .map(|&[x, _]| {
                        if x < 1.0 / 3.0 {
                            "West"
                        } else if x < 2.0 / 3.0 {
                            "Middle"
                        } else {
                            "East"
                        }
                    })
                    .collect::<Vec<_>>(),
            ),
            ints("elevation", &at.iter().map(|&[x, y]| surface(x, y, 0.0).round() as i64).collect::<Vec<_>>()),
        ],
    };
    let bbox = [ORIGIN[0], ORIGIN[1] - h, ORIGIN[0] + w, ORIGIN[1]];
    let g = NewIrregular {
        crs: "EPSG:25832".into(),
        crs_epoch: None,
        topology: None,
        order: json!({"curve": "hilbert", "bits": 16, "bbox": bbox}),
        group_rows: 1024,
        levels: vec![level],
    };
    (g, at)
}

fn wkb(parts: &[Vec<Vec<[f64; 2]>>]) -> Vec<u8> {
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
}

fn water(grid: &Path, p: &Path) -> Result<()> {
    let (g, at) = hexagons();
    let grids = File::create(grid, NewGrid::Irregular(g), json!({"title": "Zones of the estuary"}), false)?;
    let g = grids.grid.clone();
    grids.close()?;
    let attrs = json!({"title": "Water level", "source": "Made-up data", "facets": {"area": "estuary", "variable": "water"}});
    let mut f = File::create(p, NewGrid::Reference(g), attrs, false)?;
    let days = (0..DAYS as i32).map(|d| month(0) as i32 + d).collect();
    let day = Column::new("day", ColType::Date32, Values::Prim(Data::Int32(days)));
    let mut spec = ArraySpec::new(DType::Float32, &[1, 73, 256]).axis("day", day, None);
    spec.attrs = json!({
        "long_name": "Water level", "units": "m", "display": {"decimals": 2},
        "dimensions": [{"name": "scenario", "long_name": "Scenario"}, {"name": "day", "long_name": "Day"}],
        "style": {"type": "stretch", "min": -1, "max": 2, "colors": ["#fff7bc", "#7fcdbb", "#225ea8", "#081d58"]}});
    f.create_array("level", spec)?;
    for (s, name) in SCENARIOS.iter().enumerate() {
        let mut data = Vec::with_capacity(DAYS * at.len());
        for d in 0..DAYS {
            let t = d as f64;
            let tide = 0.7 * (t / 14.77 * std::f64::consts::TAU).cos() + 0.4 * (t / 365.0 * std::f64::consts::TAU).cos();
            for &[x, y] in &at {
                let v = tide * (1.0 - 0.8 * x) + 1.1 * x + 0.25 * waves(x * 2.0 + t / 9.0, y * 2.0) + 0.3 * s as f64;
                data.push(if surface(x, y, 0.0) > 4.0 { f32::NAN } else { (v * 100.0).round() as f32 / 100.0 });
            }
        }
        let data = NdArray::new(vec![1, DAYS, at.len()], Data::Float32(data))?;
        f.array_mut("level").unwrap().append(&table(strings("scenario", &[name])), Some(&data))?;
    }
    f.close()
}

/// A world grid in longitude and latitude, without a style.
fn world(p: &Path) -> Result<()> {
    let g = RegularGrid::new("EPSG:4326", [1.0, 0.0, -180.0, 0.0, -1.0, 90.0], (180, 360), None, None)?;
    let attrs = json!({"title": "Air temperature", "source": "Made-up data", "attribution": "Example <Weather> Office", "facets": {"area": "world", "variable": "temperature"}});
    let mut f = File::create(p, NewGrid::Regular(g), attrs, false)?;
    let months = (0..12).map(|m| month(m) * 86_400).collect();
    let time = Column::new("time", ColType::Timestamp("s".into()), Values::Prim(Data::Int64(months)));
    let mut spec = ArraySpec::new(DType::Float64, &[1, 12, 90, 90]).axis("time", time, None).overview(Method::Mean);
    spec.attrs = json!({"long_name": "Mean air temperature", "units": "degC"});
    f.create_array("temperature", spec)?;
    let data = (0..12 * 180 * 360).map(|i| {
        let (m, lat, lon) = ((i / 64_800) as f64, 89.5 - (i / 360 % 180) as f64, (i % 360) as f64);
        let season = ((m - 6.5) / 12.0 * std::f64::consts::TAU).cos();
        let v = 28.0 - (lat / 90.0).powi(2) * 55.0 + season * lat / 90.0 * 18.0 + 4.0 * waves((lon.to_radians()).cos() * 2.0, lat / 30.0);
        (v * 10.0).round() / 10.0
    });
    let data = NdArray::new(vec![1, 12, 180, 360], Data::Float64(data.collect()))?;
    f.array_mut("temperature").unwrap().append(&table(ints("run", &[1])), Some(&data))?;
    f.close()
}

/// A grid around the north pole.
fn arctic(p: &Path) -> Result<()> {
    let g = RegularGrid::new("EPSG:3413", [25_000.0, 0.0, -3_850_000.0, 0.0, -25_000.0, 3_850_000.0], (308, 308), None, None)?;
    let attrs = json!({"title": "Sea ice", "source": "Made-up data", "facets": {"area": "arctic", "variable": "ice"}});
    let mut f = File::create(p, NewGrid::Regular(g), attrs, false)?;
    let mut spec = ArraySpec::new(DType::Int16, &[12, 154, 154]).fill(Scalar::Int(-1)).overview(Method::Mean);
    spec.attrs = json!({
        "long_name": "Ice concentration", "units": "permille", "display": {"units": "%", "scale": 0.1, "decimals": 0},
        "style": {"type": "stretch", "min": 0, "max": 1000, "colors": ["#0b3d5c", "#8fc1dc", "#ffffff"]}});
    f.create_array("ice", spec)?;
    let data = (0..12 * 308 * 308).map(|i| {
        let (m, y, x) = ((i / 94_864) as f64, (i / 308 % 308) as f64 / 154.0 - 1.0, (i % 308) as f64 / 154.0 - 1.0);
        let edge = 0.55 + 0.17 * ((m - 2.0) / 12.0 * std::f64::consts::TAU).cos() + 0.08 * waves(x * 3.0, y * 3.0);
        let v = ((edge - x.hypot(y)) * 12.0).clamp(0.0, 1.0);
        if v > 0.0 { (v * 1000.0).round() as i16 } else { -1 }
    });
    let data = NdArray::new(vec![12, 308, 308], Data::Int16(data.collect()))?;
    f.array_mut("ice").unwrap().append(&table(ints("month", &(1..=12).collect::<Vec<_>>())), Some(&data))?;
    f.close()
}

const DIFFERENCE: &str = "gulfo_analysis: 1
title: Difference
label: 'Difference: A − B'
params:
  data: {type: dataset}
  dim: {type: dimension, of: data}
  arr: {type: array, of: data}
  a: {type: value, of: data.dim, title: A, after: b}
  b: {type: value, of: data.dim, title: B}
inputs:
  v: {dataset: $data, array: $arr}
steps:
  - calculate: \"v[$dim = $a] - v[$dim = $b]\"
outputs:
  difference:
    attrs:
      long_name: Difference
      style: {type: stretch, percentiles: [2, 98], center: 0, colors: ['#b2182b', '#f7f7f7', '#2166ac']}
";

const SUNK: &str = "gulfo_analysis: 1
title: Land lost to the sea
description: Where the surface was above sea level in 2025 and no longer is.
attrs: {facets: {area: estuary, variable: loss}}
inputs:
  z: {dataset: elevation, array: elevation}
steps:
  - calculate: \"case when z[year = 2025] >= 0 and z < 0 then 1 else 0 end\"
outputs:
  lost:
    dtype: uint8
    fill: 255
    attrs:
      long_name: Land lost since 2025
      categories:
        - {value: 0, label: No change, color: '#d9d9d9'}
        - {value: 1, label: Lost, color: '#d7301f'}
";

fn main() -> Result<()> {
    let dir = std::env::args().nth(1).expect("the directory to write to");
    let d = Path::new(&dir);
    std::fs::create_dir_all(d.join("grids"))?;
    let at = |p: &str| d.join(p);
    elevation(&at("elevation.gulfo"))?;
    cover(&at("cover.gulfo"))?;
    water(&at("grids/zones.gulfo"), &at("water.gulfo"))?;
    world(&at("temperature.gulfo"))?;
    arctic(&at("ice.gulfo"))?;
    std::fs::write(at("difference.gulfo-analysis.yaml"), DIFFERENCE)?;
    std::fs::write(at("land-loss.gulfo-analysis.yaml"), SUNK)?;
    let label = |v: &str, l: &str| json!({"value": v, "label": l});
    let options = LibraryOptions {
        title: Some("Gulfo demo".into()),
        description: Some("Made-up data on several kinds of grid.".into()),
        facets: Some(vec![
            json!({"name": "area", "long_name": "Area", "labels": [label("estuary", "Estuary"), label("world", "World"), label("arctic", "Arctic")]}),
            json!({"name": "variable", "long_name": "Variable", "labels": [
                label("elevation", "Land surface"), label("cover", "Land cover"), label("loss", "Land loss"), label("water", "Water level"),
                label("temperature", "Air temperature"), label("ice", "Sea ice")]}),
        ]),
        ..LibraryOptions::default()
    };
    gulfo::write_library(d, &options)?;
    Ok(())
}
