//! Maps drawn by the server, checked pixel by pixel against the files.
#![cfg(feature = "ows")]

mod library;

use std::collections::HashSet;

use gulfo::analysis::plan::Dataset;
use gulfo::{File, Grid, Grids, HttpOptions};
use gulfo_render::image::Pixels;
use gulfo_render::style::FALLBACK;
use gulfo_render::{Cells, Crs, Frame, NONE, Painter, Transform};
use library::{common, data, error, image, raw, server, text};
use serde_json::{Value, json};

const CLEAR: [u8; 4] = [0; 4];

/// Entry `e` of `v` in `reg` at a year's position and level: per cell, its value or NaN
/// where it's missing or masked.
fn v(e: usize, y: usize, level: usize) -> (Vec<f64>, usize, usize) {
    let f = File::open(data().join("reg.gulfo"), &Grids::none()).unwrap();
    let shape = f.grid.spatial_shape(level);
    let idx = vec![vec![e], vec![y], (0..shape[0]).collect(), (0..shape[1]).collect()];
    let mut out = f.read("v", &idx, level).unwrap().data.to_f64();
    let Grid::Regular(g) = &*f.grid else { panic!() };
    out.iter_mut().zip(g.mask(level).unwrap().unwrap().iter()).filter(|(_, m)| !**m).for_each(|(x, _)| *x = f64::NAN);
    (out, shape[0], shape[1])
}

fn viridis(lo: f64, hi: f64) -> Painter {
    Painter::spread(&FALLBACK, lo, hi, 1.0)
}

fn colors(values: &[f64], p: &Painter) -> Pixels {
    values.iter().map(|&x| if x.is_nan() { CLEAR } else { p.color(x) }).collect()
}

fn assert_same(got: &[[u8; 4]], want: &[[u8; 4]], what: &str) {
    assert_eq!(got.len(), want.len(), "{what}");
    let bad: Vec<usize> = (0..got.len()).filter(|&i| got[i] != want[i]).collect();
    assert!(bad.is_empty(), "{what}: {} pixels differ, first {} is {:?}, not {:?}", bad.len(), bad[0], got[bad[0]], want[bad[0]]);
}

#[test]
fn regular_grids_are_exact() {
    let full = "bbox=0,0,2000,3000&width=200&height=300";
    let (values, ..) = v(1, 1, 0);
    let (px, w, h) = image(&format!("ows/reg/v/map.png?scenario=b&year=2030&{full}&range=0,100"));
    assert_eq!((w, h), (200, 300));
    assert_same(&px, &colors(&values, &viridis(0.0, 100.0)), "one pixel a cell");
    assert!(px.contains(&CLEAR) && px.iter().any(|p| p[3] == 255));
    // spread over the values' own range by default, whatever part is drawn
    let finite = || values.iter().copied().filter(|x| !x.is_nan());
    let own = viridis(finite().fold(f64::INFINITY, f64::min), finite().fold(f64::NEG_INFINITY, f64::max));
    let (px, ..) = image("ows/reg/v/map.png?scenario=b&year=2030&bbox=500,1000,600,1050&width=20&height=10");
    let part: Vec<f64> = (0..200).map(|i| values[(195 + i / 20 / 2) * 200 + 50 + i % 20 / 2]).collect();
    assert_same(&px, &colors(&part, &own), "two pixels a cell");
    // no bbox: the whole extent, 512 pixels on the longer side; the grid's defaults
    let (_, w, h) = image("ows/reg/v/map.png");
    assert_eq!((w, h), (341, 512));
    // outside the grid
    let (px, ..) = image("ows/reg/v/map.png?bbox=-100,2900,100,3100&width=20&height=20&range=0,100");
    let (values, ..) = v(0, 0, 0);
    for (i, p) in px.iter().enumerate() {
        let (r, c) = (i / 20, i % 20);
        let want = if r < 10 || c < 10 { f64::NAN } else { values[(r - 10) * 200 + c - 10] };
        assert_same(&[*p], &colors(&[want], &viridis(0.0, 100.0)), &format!("pixel {i}"));
    }
}

#[test]
fn overviews_are_used() {
    let (values, rows, cols) = v(0, 3, 1);
    assert_eq!((rows, cols), (150, 100));
    let (px, ..) = image("ows/reg/v/map.png?bbox=0,0,2000,3000&width=100&height=150&year=2050&range=0,100");
    assert_same(&px, &colors(&values, &viridis(0.0, 100.0)), "level 1");
}

#[test]
fn projected_maps_match_the_grid() {
    let (values, ..) = v(0, 0, 0);
    let painter = viridis(0.0, 100.0);
    let grid = Crs::parse("EPSG:32615");
    for code in ["EPSG:3857", "EPSG:4326", "CRS:84"] {
        let crs = Crs::parse(code);
        let b = Transform::new(&grid, &crs).unwrap().bbox([0.0, 0.0, 2000.0, 3000.0]).unwrap();
        let (w, h) = (600, 900);
        let bbox = b.map(|x| x.to_string()).join(",");
        let (px, ..) = image(&format!("ows/reg/v/map.png?crs={code}&bbox={bbox}&width={w}&height={h}&range=0,100"));
        let f = Frame { bbox: b, width: w, height: h };
        let t = Transform::new(&crs, &grid).unwrap();
        let mut off = 0;
        for (i, p) in px.iter().enumerate() {
            let [cx, cy] = f.centre(i % w, i / w);
            let [x, y] = t.point(cx, cy).unwrap();
            // the cells within a quarter of a pixel
            let near = [-1.0, 0.0, 1.0].iter().flat_map(|dx| [-1.0, 0.0, 1.0].map(|dy| (x + dx * 0.9, y + dy * 0.9)));
            let ok = near.map(|(x, y)| {
                let (r, c) = ((3000.0 - y) / 10.0, x / 10.0);
                let inside = (0.0..300.0).contains(&r) && (0.0..200.0).contains(&c);
                if inside { values[r as usize * 200 + c as usize] } else { f64::NAN }
            });
            off += !ok.map(|x| if x.is_nan() { CLEAR } else { painter.color(x) }).any(|c| c == *p) as usize;
        }
        assert_eq!(off, 0, "{code}");
    }
}

#[test]
fn irregular_grids_are_exact() {
    let topo = File::open(common::topo(), &Grids::none()).unwrap();
    let Grid::Irregular(g) = &*topo.grid else { panic!() };
    let b = g.bbox().unwrap().unwrap();
    let crs = Crs::parse(topo.grid.crs());
    // one has no geometry
    let m = topo.grid.spatial_shape(0)[0] - 1;
    let frame = Frame { bbox: b, width: 400, height: 400 };
    let cells = Cells::build(g, 0, &Transform::new(&crs, &crs).unwrap()).unwrap().rasterize(&frame);
    assert_eq!(cells.iter().filter(|&&c| c != NONE).collect::<HashSet<_>>().len(), m, "every cell is drawn");
    let bbox = b.map(|x| x.to_string()).join(",");
    let query = format!("run=20&k=y&bbox={bbox}&width=400&height=400&range=0,125");
    // run 20 is entry 1, and y the third of k
    let value = |i: usize| if i.is_multiple_of(9) { f64::NAN } else { ((11 + 2 * 7 + i * 13) % 500) as f64 / 4.0 };
    let want: Vec<f64> = cells.iter().map(|&c| if c == NONE { f64::NAN } else { value(c as usize) }).collect();
    assert_same(&image(&format!("ows/irr/w/map.png?{query}")).0, &colors(&want, &viridis(0.0, 125.0)), "irregular");
    // every third cell, with values by position in the subset
    let want: Vec<f64> = cells.iter().map(|&c| if c == NONE || c % 3 != 0 { f64::NAN } else { value(c as usize / 3) }).collect();
    assert_same(&image(&format!("ows/sub/w/map.png?{query}")).0, &colors(&want, &viridis(0.0, 125.0)), "subset");
}

#[test]
fn categories_have_their_colors() {
    let at = |entry: &str| image(&format!("ows/deep/er/cover/cover/map.png?bbox=-90,29,-88,30&width=20&height=10{entry}")).0;
    let class = [[0, 0, 255, 255], [0, 0xaa, 0, 255], [0xaa, 0x55, 0, 255], CLEAR];
    let want = |e: usize| -> Pixels { (0..200).map(|i| class[(i + e) % 4]).collect() };
    assert_same(&at(""), &want(0), "the first entry");
    // the column `bbox` shares its name with a service parameter
    assert_same(&at("&dim_bbox=8"), &want(1), "the second entry");
    let (status, m) = error("ows/deep/er/cover/cover/map.png?range=0,9");
    assert!(status == 400 && m.contains("categories"), "{m}");
}

#[test]
fn analyses_take_parameters() {
    let full = "bbox=0,0,2000,3000&width=200&height=300";
    let (a, ..) = v(0, 1, 0);
    let twice: Vec<f64> = a.iter().map(|x| x * 3.0).collect();
    let (px, ..) = image(&format!("ows/double/doubled/map.png?k=3&year=2030&{full}&range=0,300"));
    assert_same(&px, &colors(&twice, &viridis(0.0, 300.0)), "doubled");
    let (b, ..) = v(0, 0, 0);
    let diff: Vec<f64> = a.iter().zip(&b).map(|(a, b)| f64::from(*a as f32 - *b as f32)).collect();
    let (px, ..) = image(&format!("ows/diff/difference/map.png?a=2030&b=2020&{full}&range=-100,100"));
    let p = viridis(-100.0, 100.0);
    let far = px.iter().zip(colors(&diff, &p)).filter(|(a, b)| (0..4).any(|k| a[k].abs_diff(b[k]) > 1)).count();
    assert_eq!(far, 0, "difference");
}

/// Browsing clients get the URLs of what they show.
#[test]
fn states_have_map_urls() {
    let b = gulfo_browse::Browser::open(server(), HttpOptions::default()).unwrap();
    let urls = |sel: Value| {
        let st = b.state(&sel).unwrap();
        assert!(st["maps"].is_object(), "{st}");
        let u = |k: &str| st["maps"][k].as_str().unwrap().strip_prefix(server()).unwrap().to_string();
        (u("image"), u("tilejson"), u("wms"))
    };
    let (img, tj, wms) = urls(json!({"dataset": "reg", "array": "v", "dims": {"scenario": "b", "year": 2030}}));
    assert!(img.starts_with("ows/reg/v/map.png?") && img.ends_with("&year=2030") && img.contains("scenario=b"), "{img}");
    let full = "&bbox=0,0,2000,3000&width=200&height=300";
    let (values, ..) = v(1, 1, 0);
    assert_same(&image(&format!("{img}{full}&range=0,100")).0, &colors(&values, &viridis(0.0, 100.0)), "state");
    let d: Value = serde_json::from_str(&text(&tj)).unwrap();
    assert!(d["tiles"][0].as_str().unwrap().contains("year=2030"));
    assert!(text(&format!("{wms}&service=WMS&request=GetCapabilities")).contains("<Name>reg/v</Name>"));
    // a dimension tool's result, and the ids with slashes and columns with services' names
    let tool = json!({"id": "change", "dimension": "year", "params": {"a": 2030, "b": 2020}});
    let (img, ..) = urls(json!({"dataset": "reg", "array": "v", "dims": {"scenario": "a"}, "tool": tool}));
    assert!(img.starts_with("ows/change/change/map.png?data=reg&dim=year&arr=v&a=2030&b=2020&"), "{img}");
    let same = image(&format!("ows/diff/difference/map.png?a=2030&b=2020{full}&range=-100,100")).0;
    assert_same(&image(&format!("{img}{full}&range=-100,100")).0, &same, "tool");
    let (img, ..) = urls(json!({"dataset": "deep/er/cover", "dims": {"bbox": 8}}));
    assert!(img.contains("ows/deep/er/cover/cover/map.png?dim_bbox=8"), "{img}");
    // none of files
    let b = gulfo_browse::Browser::open(data(), HttpOptions::default()).unwrap();
    assert!(b.state(&json!({"dataset": "reg"})).unwrap()["maps"].is_null());
}

#[test]
fn looks() {
    let q = "ows/reg/v/map.png?bbox=0,2990,20,3000&width=2&height=1";
    let (values, ..) = v(0, 0, 0);
    let grey = |x: f64| Painter::spread(&[[0, 0, 0, 255], [255; 4]], 0.0, 100.0, 1.0).color(x);
    // the first cell is masked, the second not
    assert!(values[0].is_nan() && !values[1].is_nan());
    assert_eq!(image(&format!("{q}&style=grey&range=0,100")).0, [CLEAR, grey(values[1])]);
    assert_eq!(image(&format!("{q}&STYLES=Grey&range=0,100&bgcolor=0xff0000")).0, [[255, 0, 0, 255], grey(values[1])]);
    assert_eq!(image(&format!("{q}&style=grey&range=0,100&bgcolor=0xff0000&transparent=TRUE")).0, [CLEAR, grey(values[1])]);
    assert_eq!(image(&format!("{q}&style=grey&range=0,100&transparent=false")).0[0], [255; 4]);
}

/// Styles written in the request, wherever a style's name can be.
#[test]
fn styles_can_be_written_in_requests() {
    let url = |path: &str, st: &Value| format!("{path}style={}", gulfo_browse::urls::encode(&st.to_string()));
    let full = "bbox=0,0,2000,3000&width=200&height=300";
    let (values, ..) = v(0, 0, 0);
    let map = |st: &Value, more: &str| image(&format!("{}{more}", url(&format!("ows/reg/v/map.png?{full}&"), st))).0;
    let diverging = json!({"type": "stretch", "colors": ["#d53e4f", "#ffffff", "#3288bd"], "min": -50, "max": 50});
    let p = |lo, hi| Painter::spread(&[[0xd5, 0x3e, 0x4f, 255], [255; 4], [0x32, 0x88, 0xbd, 255]], lo, hi, 1.0);
    assert_same(&map(&diverging, ""), &colors(&values, &p(-50.0, 50.0)), "a stretch");
    assert_same(&map(&diverging, "&range=0,80"), &colors(&values, &p(0.0, 80.0)), "over a range");
    // the stops of a ramp keep their places in a range
    let ramp = |a: f64, b: f64, c: f64| json!({"type": "ramp", "stops": [[a, "#000000"], [b, "#ff0000"], [c, "#ffffff"]]});
    assert_same(&map(&ramp(0.0, 1.0, 4.0), "&range=0,80"), &map(&ramp(0.0, 20.0, 80.0), ""), "a ramp");
    // the same as the named one
    let steps = image(&format!("ows/reg/v/map.png?{full}&style=Steps")).0;
    assert_same(&map(&library::styles()["steps"], ""), &steps, "classes");
    // categories take the labels of the array's own
    let st = json!({"type": "categories", "categories": [{"value": 1, "color": "#123456"}, {"value": 2, "label": "Wet"}]});
    let d: Value = serde_json::from_str(&text(&url("ows/deep/er/cover/cover/legend.json?", &st))).unwrap();
    assert_eq!(d["entries"][0], json!({"value": 1, "label": "Water", "color": "#123456"}));
    assert_eq!(d["entries"][1]["label"], "Wet");
    // WMS, and TileJSON whose tiles repeat it
    let wms = url(&format!("ows/reg/v/wms?request=GetMap&{GRID}&transparent=true&"), &diverging).replace("&style=", "&styles=");
    assert_same(&image(&wms).0, &map(&diverging, ""), "WMS");
    let d: Value = serde_json::from_str(&text(&url("ows/reg/v/tilejson.json?", &diverging))).unwrap();
    let tile = d["tiles"][0].as_str().unwrap().replace(server(), "");
    assert!(!tile.contains("%7Bz") && tile.contains("style=%7B%22type"), "{tile}");
    let (px, ..) = image(&tile.replace("{z}", "14").replace("{x}", "3755").replace("{y}", "8191"));
    assert!(px.iter().any(|p| p[3] == 255));
    let long = json!({"type": "stretch", "title": "x".repeat(9000)});
    let (s, m) = error(&url("ows/reg/v/map.png?", &long));
    assert!(s == 400 && m.contains("8192"), "{m}");
}

#[test]
fn legends_show_equal_entries_once() {
    let height = |q: &str| image(&format!("ows/reg/v/legend.png?{q}")).2;
    let three = r##"{"type":"classes","breaks":[0,1,2,3],"colors":["#111111","#eeeeee","#222222"],"labels":["a","b","c"]}"##;
    assert_eq!(height("style=steps"), height(&format!("style={}", gulfo_browse::urls::encode(three))));
    let d: Value = serde_json::from_str(&text("ows/reg/v/legend.json?style=steps")).unwrap();
    assert_eq!(d["entries"].as_array().unwrap().len(), 4);
}

#[test]
fn combinations_without_data_are_clear() {
    for q in ["year=1999", "scenario=a&n=2", "scenario=zz", "scenario=c&year=2050"] {
        let (px, ..) = image(&format!("ows/reg/v/map.png?{q}&width=20&height=30"));
        assert!(px.iter().all(|p| *p == CLEAR), "{q}");
    }
}

#[test]
fn errors_say_what_is_wrong() {
    for (path, status, says) in [
        ("ows/nope/v/map.png", 404, "no dataset"),
        ("ows/reg/nope/map.png", 404, "there are n, v"),
        ("ows/reg/v/map.jpg", 404, "no such service"),
        ("ows/v/map.png", 404, "no such service"),
        ("ows/reg/v/map.png?dim_bogus=1", 400, "no dimension \"bogus\""),
        ("ows/reg/v/map.png?bbox=0,0,1", 400, "4 numbers"),
        ("ows/reg/v/map.png?bbox=0,0,nan,1", 400, "4 numbers"),
        ("ows/reg/v/map.png?bbox=5,0,1,1", 400, "xmin,ymin,xmax,ymax"),
        ("ows/reg/v/map.png?width=99999", 400, "1 to 4096"),
        ("ows/reg/v/map.png?width=0", 400, "1 to 4096"),
        ("ows/reg/v/map.png?style=nope", 400, "there are default, grey, magma, steps, with, comma, or one"),
        // the server has no ramps of its own
        ("ows/irr/w/map.png?style=viridis", 400, "there are default, or one"),
        ("ows/reg/v/map.png?style=broken", 400, "can't be used"),
        ("ows/reg/v/map.png?style=steps&range=0,1", 400, "has classes"),
        ("ows/reg/v/map.png?style=%7Btype", 400, "not JSON"),
        ("ows/reg/v/map.png?style=%7B%22type%22:%22x%22%7D", 400, "unknown style type"),
        ("ows/reg/v/map.png?range=5,1", 400, "low,high"),
        ("ows/reg/v/map.png?crs=EPSG:999999&bbox=0,0,1,1", 400, "EPSG:999999"),
        ("ows/diff/difference/map.png?param_c=1", 400, "no parameter \"c\""),
    ] {
        let (s, m) = error(path);
        assert!(s == status && m.contains(says), "{path}: {s} {m}");
    }
}

#[test]
fn answers_are_tagged() {
    use std::io::{Read, Write};
    let addr = server().trim_start_matches("http://").trim_end_matches('/');
    let head = |h: &str| {
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        write!(s, "GET /ows/reg/v/map.png?width=9 HTTP/1.1\r\nHost: {addr}\r\n{h}Connection: close\r\n\r\n").unwrap();
        let mut r = Vec::new();
        s.read_to_end(&mut r).unwrap();
        String::from_utf8_lossy(&r).to_string()
    };
    let r = head("");
    assert!(r.contains("content-type: image/png"), "{r}");
    let tag = r.lines().find_map(|l| l.strip_prefix("etag: ")).unwrap().trim().to_string();
    assert!(head(&format!("If-None-Match: {tag}\r\n")).starts_with("HTTP/1.1 304"));
}

/// What's between the first `<tag>` and its end after `from` in a document.
fn between<'a>(doc: &'a str, from: &str, tag: &str) -> &'a str {
    let d = &doc[doc.find(from).unwrap_or_else(|| panic!("no {from}"))..];
    let d = &d[d.find(&format!("<{tag}>")).unwrap_or_else(|| panic!("no {tag}")) + tag.len() + 2..];
    &d[..d.find(&format!("</{tag}>")).unwrap()]
}

#[test]
fn tiles_match_maps() {
    let half = std::f64::consts::PI * 6_378_137.0;
    // the tile that holds the grid's middle, and its neighbour
    let t = Transform::new(&Crs::parse("EPSG:32615"), &Crs::web_mercator()).unwrap();
    let [x, y] = t.point(1000.0, 1500.0).unwrap();
    let z = 14;
    let side = 2.0 * half / f64::from(1 << z);
    let (c, r) = (((x + half) / side) as u32, ((half - y) / side) as u32);
    let q = "scenario=b&year=2030&range=0,100";
    for c in [c, c + 1] {
        let (x0, y1) = (f64::from(c) * side - half, half - f64::from(r) * side);
        let (tile, w, h) = image(&format!("ows/reg/v/tiles/WebMercatorQuad/{z}/{c}/{r}.png?{q}"));
        assert_eq!((w, h), (256, 256));
        let bbox = format!("{x0},{},{},{y1}", y1 - side, x0 + side);
        let map = image(&format!("ows/reg/v/map.png?crs=EPSG:3857&bbox={bbox}&width=256&height=256&{q}")).0;
        assert_same(&tile, &map, "a web tile");
        assert!(tile.contains(&CLEAR));
    }
}

#[test]
fn tilejson_repeats_the_choice() {
    let d: Value = serde_json::from_str(&text("ows/reg/v/tilejson.json?YEAR=2030&style=magma&width=3")).unwrap();
    assert_eq!(d["tiles"], json!([format!("{}ows/reg/v/tiles/WebMercatorQuad/{{z}}/{{x}}/{{y}}.png?year=2030&style=magma", server())]));
    assert_eq!((&d["tilejson"], &d["scheme"], &d["minzoom"]), (&json!("3.0.0"), &json!("xyz"), &json!(0)));
    // 10 m cells are a pixel wide at zoom 14
    assert_eq!(d["maxzoom"], 16);
    let b: Vec<f64> = serde_json::from_value(d["bounds"].clone()).unwrap();
    assert!((b[0] + 97.4887).abs() < 1e-3 && (b[3] - 0.02706).abs() < 1e-3, "{b:?}");
    // polygons' outlines are finer than the polygons
    let d2: Value = serde_json::from_str(&text("ows/irr/w/tilejson.json")).unwrap();
    assert!(d2["maxzoom"].as_u64().unwrap() >= 19, "{d2}");
}

#[test]
fn tiles_have_limits() {
    assert_eq!(error("ows/reg/v/tiles/WebMercatorQuad/25/0/0.png").0, 400);
    assert_eq!(error("ows/reg/v/tiles/WebMercatorQuad/1/2/0.png").0, 400);
    assert_eq!(error("ows/reg/v/tiles/other/0/0/0.png").0, 404);
}

#[test]
fn urls_follow_proxies() {
    let h = "X-Forwarded-Proto: https\r\nX-Forwarded-Host: maps.example.org\r\nX-Forwarded-Prefix: /gulfo\r\n";
    let (_, body) = raw("ows/reg/v/tilejson.json", h);
    let d: Value = serde_json::from_slice(&body).unwrap();
    assert!(d["tiles"][0].as_str().unwrap().starts_with("https://maps.example.org/gulfo/ows/reg/v/tiles/"), "{d}");
    let (head, body) = raw("ows/wms", "Accept-Encoding: gzip\r\n");
    assert!(head.contains("content-encoding: gzip") && head.contains("etag"), "{head}");
    let whole = text("ows/wms");
    assert!(body.len() * 4 < whole.len());
    let (head, body) = raw("ows/wms", "Accept-Encoding: gzip, deflate, br, zstd\r\n");
    assert!(head.contains("content-encoding: zstd") && body.len() * 4 < whole.len(), "{head}");
    assert!(!raw("ows/reg/v/map.png", "Accept-Encoding: gzip\r\n").0.contains("content-encoding"));
}

const GRID: &str = "crs=EPSG:32615&bbox=0,0,2000,3000&width=200&height=300";

#[test]
fn wms_draws_the_same_maps() {
    let q = "scenario=b&range=0,100";
    let want = image(&format!("ows/reg/v/map.png?{q}&year=2030&{GRID}&transparent=false")).0;
    let get = "VERSION=1.3.0&REQUEST=GetMap&STYLES=&FORMAT=image/png";
    assert_same(&image(&format!("ows/wms?{get}&layers=reg/v&{GRID}&dim_scenario=b&TIME=2030&range=0,100")).0, &want, "the library's");
    for l in ["", "&layers=v", "&layers=reg/v"] {
        assert_same(&image(&format!("ows/reg/v/wms?{q}&year=2030&{get}{l}&{GRID}")).0, &want, "an array's");
    }
    // clear only when asked, unlike map.png
    let clear = image(&format!("ows/reg/v/map.png?{q}&year=2030&{GRID}")).0;
    let wms = format!("ows/reg/v/wms?{q}&year=2030&{get}&{GRID}");
    assert_same(&image(&format!("{wms}&TRANSPARENT=TRUE")).0, &clear, "transparent");
    let red: Pixels = clear.iter().map(|p| if *p == CLEAR { [255, 0, 0, 255] } else { *p }).collect();
    assert_same(&image(&format!("{wms}&BGCOLOR=0xff0000")).0, &red, "over red");
    // a style in the URL stays while the client names none, and gives way when it does
    let of = |s: &str| image(&format!("ows/reg/v/wms?style=magma&request=GetMap&{GRID}&styles={s}")).0;
    let plain = |s: &str| image(&format!("ows/reg/v/map.png?{GRID}&transparent=false&style={s}")).0;
    assert_same(&of(""), &plain("magma"), "the URL's style");
    assert_same(&of("grey"), &plain("grey"), "the client's style");
}

#[test]
fn wms_axes_follow_the_version() {
    let want = image("ows/reg/v/map.png?crs=EPSG:4326&bbox=-97.488,0.001,-97.472,0.026&width=160&height=250&transparent=false").0;
    let size = "request=GetMap&layers=v&width=160&height=250";
    let (lon, lat) = ("bbox=-97.488,0.001,-97.472,0.026", "bbox=0.001,-97.488,0.026,-97.472");
    for q in [
        format!("version=1.3.0&crs=EPSG:4326&{lat}"),
        format!("crs=EPSG:4326&{lat}"),
        format!("version=1.1.1&srs=EPSG:4326&{lon}"),
        format!("srs=EPSG:4326&{lon}"),
        format!("version=1.3.0&crs=CRS:84&{lon}"),
    ] {
        assert_same(&image(&format!("ows/reg/v/wms?{size}&{q}")).0, &want, &q);
    }
}

#[test]
fn wms_stacks_layers() {
    let one = |l: &str, q: &str| image(&format!("ows/{l}/map.png?{GRID}{q}")).0;
    // each takes the choices it has
    let (under, over) = (one("reg/v", "&scenario=b&year=2030"), one("reg/n", "&id=2&style=magma"));
    let want: Pixels = under.iter().zip(&over).map(|(u, o)| if *o == CLEAR { *u } else { *o }).collect();
    let q = "request=GetMap&layers=reg/v,reg/n&styles=,magma&transparent=true&dim_scenario=b&time=2030&dim_id=2";
    assert_same(&image(&format!("ows/wms?{q}&{GRID}")).0, &want, "both");
    // the top one is described first, and query_layers picks
    let info = format!("ows/wms?{q}&{GRID}&request=GetFeatureInfo&info_format=application/json&i=33&j=44&query_layers=");
    let ids = |l: &str| -> Vec<Value> {
        let d: Value = serde_json::from_str(&text(&format!("{info}{l}"))).unwrap();
        d["features"].as_array().unwrap().iter().map(|f| f["id"].clone()).collect()
    };
    assert_eq!(ids("reg/v,reg/n"), ["reg/n", "reg/v"]);
    assert_eq!(ids("reg/v"), ["reg/v"]);
}

#[test]
fn wms_errors_are_reports() {
    let map = |q: &str| format!("ows/wms?request=GetMap&layers=reg/v&{GRID}&{q}");
    for (path, code, says) in [
        ("ows/wms?request=GetTile".to_string(), "OperationNotSupported", "GetFeatureInfo"),
        ("ows/wms?service=WMTS".into(), "", "not a WMTS"),
        ("ows/nope/v/wms".into(), "", "no dataset"),
        ("ows/wms?request=GetMap".into(), "LayerNotDefined", "needs layers"),
        (map("layers=reg/nope"), "LayerNotDefined", "there are n, v"),
        (map("layers=reg/v,nope"), "LayerNotDefined", "nope"),
        ("ows/reg/v/wms?request=GetMap&layers=reg/n".into(), "LayerNotDefined", "no layer"),
        (map("styles=nope"), "StyleNotDefined", "magma"),
        (map("styles=grey,grey"), "StyleNotDefined", "2 styles"),
        (map("styles=%7B%7D"), "StyleNotDefined", "unknown style type"),
        (map("layers=reg/v,reg/n&styles=%7B%7D"), "StyleNotDefined", "one layer"),
        (map("format=image/jpeg"), "InvalidFormat", "image/png"),
        (map("crs=EPSG:999999"), "InvalidCRS", "999999"),
        ("ows/wms?request=GetMap&layers=reg/v&bbox=0,0,1,1".into(), "InvalidCRS", "needs crs"),
        (map("bbox=0,0,0,1"), "", "lower corner"),
        (map("width=5000"), "", "1 to 4096"),
        (map("dim_bogus=1"), "InvalidDimensionValue", "bogus"),
        (map("dim_scenario=zz&exceptions=XML"), "InvalidDimensionValue", ""),
        (map("request=GetFeatureInfo&i=200&j=1"), "InvalidPoint", "0 to 199"),
        (map("request=GetFeatureInfo&i=1"), "InvalidPoint", "needs j"),
        (map("request=GetFeatureInfo&i=1&j=1&info_format=text/xml"), "InvalidFormat", "application/json"),
    ] {
        let (head, body) = raw(&path, "");
        let body = String::from_utf8_lossy(&body).to_string();
        assert!(head.starts_with("http/1.1 200") && !head.contains("etag") && head.contains("no-store"), "{path}: {head}");
        let code = if code.is_empty() { "<ServiceException>".into() } else { format!("<ServiceException code=\"{code}\">") };
        assert!(body.contains(&code) && body.contains(says), "{path}: {body}");
    }
    // as images, of the size asked for
    let (px, w, h) = image(&map("styles=nope&exceptions=application/vnd.ogc.se_blank"));
    assert!((w, h) == (200, 300) && px.iter().all(|p| *p == [255; 4]));
    assert!(image(&map("styles=nope&exceptions=BLANK&transparent=true")).0.iter().all(|p| *p == CLEAR));
    assert!(image(&map("styles=nope&exceptions=INIMAGE")).0.iter().any(|p| p[0] < 100));
    // a gap isn't an error unless the client asks for exceptions
    assert!(image(&map("dim_scenario=zz&transparent=true")).0.iter().all(|p| *p == CLEAR));
}

#[test]
fn wms_describes_the_library() {
    let all = text("ows/wms?SERVICE=WMS&REQUEST=GetCapabilities&VERSION=1.1.1");
    assert_eq!(all, text("ows/wms"));
    assert!(all.contains("version=\"1.3.0\"") && between(&all, "", "Title") == "Test &amp; maps");
    for l in ["reg/v", "reg/n", "irr/w", "sub/w", "deep/er/cover/cover", "double/doubled"] {
        assert!(all.contains(&format!("<Name>{l}</Name>")), "{l}");
    }
    assert!(!all.contains("diff/difference"));
    assert!(all.contains("<Style><Name>magma</Name><Title>Dark to light</Title>"));
    assert!(!all.contains("with, comma") && !all.contains("broken") && !all.contains("viridis"));
    assert!(text("ows/diff/difference/wms?a=2030&b=2020").contains("/wms?a=2030&amp;b=2020&amp;"));
    let one = text("ows/reg/v/wms?year=2030");
    assert_eq!(one.matches("queryable=\"1\"").count(), 1);
    assert!(one.contains("<Dimension name=\"time\" units=\"ISO8601\" default=\"2030\">2020,2030,2040,2050</Dimension>"), "{one}");
    assert!(one.contains("<Dimension name=\"scenario\" units=\"\" default=\"a\">a,b,c</Dimension>"), "{one}");
    assert!(one.contains("<BoundingBox CRS=\"EPSG:32615\" minx=\"0\" miny=\"0\" maxx=\"2000\" maxy=\"3000\"/>"));
    // latitude first
    assert!(one.contains("<BoundingBox CRS=\"EPSG:4326\" minx=\"0\" miny=\"-97.4"), "{one}");
    // every legend has the size its document gives, and TileJSON names the same ones
    let mut n = 0;
    for l in all.split("<LegendURL ").skip(1) {
        let part = |from: &str| l.split(from).nth(1).unwrap().split('"').next().unwrap().to_string();
        let href = part("xlink:href=\"");
        let path = href.replace("&amp;", "&").replace(server(), "");
        let (_, w, h) = image(&path);
        assert_eq!((w.to_string(), h.to_string()), (part("width=\""), part("height=\"")), "{path}");
        n += 1;
    }
    assert!(n > 12, "{n}");
    let d: Value = serde_json::from_str(&text("ows/reg/v/tilejson.json?style=magma")).unwrap();
    assert!(d["legend"].as_str().unwrap().contains("ows/reg/v/legend.png?style=magma"), "{d}");
    let lib: Value = serde_json::from_str(&text("gulfo-library.json")).unwrap();
    assert_eq!(lib["server"]["maps"]["wms"], "ows/wms");
}

#[test]
fn feature_info_reads_the_cell() {
    let info = |q: &str| -> Value {
        let d: Value = serde_json::from_str(&text(&format!("{q}&request=GetFeatureInfo&info_format=application/json"))).unwrap();
        d["features"][0]["properties"].clone()
    };
    let series: Vec<Vec<f64>> = (0..4).map(|y| v(1, y, 0).0).collect();
    // zoomed out, it's still the cell under the pixel's centre and not an overview's
    let q = "ows/reg/v/wms?scenario=b&year=2030&crs=EPSG:32615&bbox=0,0,2000,3000&width=20&height=30";
    let (mut some, mut none) = (0, 0);
    for (i, j) in [(0, 0), (3, 4), (7, 20), (12, 9), (19, 29), (18, 28), (5, 5)] {
        let p = info(&format!("{q}&i={i}&j={j}&series=true"));
        let cell = (j * 10 + 5) * 200 + i * 10 + 5;
        let shown = |x: f64| if x.is_nan() { Value::Null } else { json!(x) };
        let same = |a: &Value, b: f64| a.as_f64().map(|x| x as f32) == shown(b).as_f64().map(|x| x as f32);
        assert!(same(&p["value"], series[1][cell]), "{p}");
        assert_eq!((&p["year"], &p["scenario"], &p["series"]["at"]), (&json!(2030), &json!("b"), &json!([2020, 2030, 2040, 2050])));
        let got = p["series"]["values"].as_array().unwrap();
        assert!(got.iter().enumerate().all(|(y, x)| same(x, series[y][cell])), "{p}");
        if series[1][cell].is_nan() { none += 1 } else { some += 1 }
    }
    assert!(some > 0 && none > 0, "{some} {none}");
    // 1.1's names, and a point outside the grid
    let old = "srs=EPSG:32615&bbox=-1000,0,1000,2000&width=20&height=20";
    let ask = |x: usize| text(&format!("ows/wms?version=1.1.1&layers=reg/v&{old}&request=GetFeatureInfo&x={x}&y=3"));
    assert_eq!(ask(2), "nothing here\n");
    assert!(ask(13).contains("year: 2020"), "{}", ask(13));
    let p = info("ows/deep/er/cover/cover/wms?crs=CRS:84&bbox=-90,29,-88,30&width=20&height=10&i=2&j=0");
    assert_eq!((&p["value"], &p["label"], &p["bbox"]), (&json!(3), &json!("Land"), &json!(7)));
    let html = text(
        "ows/deep/er/cover/cover/wms?request=GetFeatureInfo&crs=CRS:84&bbox=-90,29,-88,30&width=20&height=10&i=2&j=0&info_format=text/html",
    );
    assert!(html.contains("<td>Land (3)</td>"), "{html}");
}

#[test]
fn feature_info_names_the_polygon() {
    let topo = File::open(common::topo(), &Grids::none()).unwrap();
    let Grid::Irregular(g) = &*topo.grid else { panic!() };
    let crs = Crs::parse(topo.grid.crs());
    let b = g.bbox().unwrap().unwrap();
    let f = Frame { bbox: b, width: 40, height: 40 };
    let cells = Cells::build(g, 0, &Transform::new(&crs, &crs).unwrap()).unwrap().rasterize(&f);
    let ids = g.ids(0).unwrap();
    let q = format!("crs={}&bbox={}&width=40&height=40", topo.grid.crs(), b.map(|x| x.to_string()).join(","));
    let value = |i: usize| if i.is_multiple_of(9) { None } else { Some(((i * 13) % 500) as f64 / 4.0) };
    for at in (0..1600).step_by(37) {
        for (l, step) in [("irr", 1), ("sub", 3)] {
            let url = format!("ows/{l}/w/wms?{q}&request=GetFeatureInfo&info_format=application/json&i={}&j={}", at % 40, at / 40);
            let d: Value = serde_json::from_str(&text(&url)).unwrap();
            let c = cells[at];
            if c == NONE || !(c as usize).is_multiple_of(step) {
                assert_eq!(d["features"], json!([]), "{url}");
            } else {
                let p = &d["features"][0]["properties"];
                assert_eq!(p["cell"], ids[c as usize], "{url}");
                assert_eq!(p["value"].as_f64(), value(c as usize / step), "{url}");
            }
        }
    }
}

#[test]
fn legends_show_the_colors() {
    let (px, w, _) = image("ows/reg/v/legend.png?range=0,100&style=grey");
    assert_eq!(px[0], [255; 4]);
    let column: Vec<u8> = px.iter().skip(12).step_by(w).filter(|p| p[0] == p[1] && p[3] == 255).map(|p| p[0]).collect();
    assert!(column.iter().any(|x| *x < 5) && column.windows(2).filter(|a| a[0] > a[1]).count() > 100, "from light to dark: {column:?}");
    let (px, ..) = image("ows/deep/er/cover/cover/legend.png?transparent=true");
    assert_eq!(px[0], CLEAR);
    for c in [[0, 0, 255, 255], [0, 0xaa, 0, 255], [0xaa, 0x55, 0, 255]] {
        assert!(px.iter().filter(|p| **p == c).count() > 200, "{c:?}");
    }
    let wms = image("ows/wms?request=GetLegendGraphic&layer=reg/v&style=magma&format=image/png").0;
    assert_same(&wms, &image("ows/reg/v/legend.png?style=magma").0, "the same legend");
    assert_eq!(error("ows/reg/v/legend.png?style=nope").0, 400);
}

#[test]
fn legends_are_data_too() {
    let l = |path: &str| -> Value { serde_json::from_str(&library::text(path)).unwrap() };
    let entry = |v: u8, label: &str, color: &str| json!({"value": v, "label": label, "color": color});
    assert_eq!(
        l("ows/deep/er/cover/cover/legend.json"),
        json!({"title": "cover", "name": "cover", "type": "categories",
               "entries": [entry(1, "Water", "#0000ff"), entry(2, "Marsh", "#00aa00"), entry(3, "Land", "#aa5500")]})
    );
    let r = l("ows/zones/w/legend.json?range=0,1&style=%7B%22type%22:%22stretch%22,%22colors%22:[%22%23000000%22,%22%23ffffff%22]%7D");
    assert_eq!((&r["title"], &r["name"], &r["units"], &r["type"]), (&json!("w (m)"), &json!("w"), &json!("m"), &json!("ramp")));
    assert_eq!(r["stops"], json!([{"value": 0.0, "color": "#000000"}, {"value": 1.0, "color": "#ffffff"}]));
    assert_eq!(r["ticks"][1], json!({"value": 0.2, "label": "0.2"}));
    assert_eq!((&r["clip"], r["ticks"].as_array().unwrap().len()), (&json!(false), 6));
    assert_eq!(error("ows/deep/er/cover/cover/legend.json?range=0,1").0, 400);
}
