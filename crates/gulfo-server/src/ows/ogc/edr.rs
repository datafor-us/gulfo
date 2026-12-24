//! Environmental Data Retrieval (OGC 19-086r6): a collection's values at points, in polygons
//! and in boxes, over its dimensions, as CoverageJSON.

use std::collections::HashMap;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::Response;
use gulfo::Grid;
use gulfo::data::{DType, Data, NdArray};
use gulfo_browse::selection::parameter;
use gulfo_render::{Crs, Frame, NONE, regular};
use serde_json::{Map, Value, json};

use super::maps::{both, upright};
use super::{Request, asked_crs, one_box, rfc3339, uri_of};
use crate::ows::doc;
use crate::ows::download::{Part, window};
use crate::ows::rows::number;
use crate::ows::view::View;
use crate::{ApiError, ApiResult, Snapshot};

pub const COVJSON: &str = "application/prs.coverage+json";
/// The most values an answer holds: they're written as text.
const MOST: usize = 1 << 22;
/// The most points a request can name.
pub const POINTS: usize = 1000;
/// Turns of the globe that a place may be from where a grid has it.
const TURNS: [f64; 3] = [0.0, 360.0, -360.0];

/// Say what a collection can be asked for.
pub(super) fn describe(v: &View, q: &Request, d: &mut Value) -> ApiResult<()> {
    d["output_formats"] = json!(["CoverageJSON"]);
    d["parameter_names"] = json!({v.array.clone(): describe_parameter(v, &|t| t.into())});
    for (what, title) in
        [("position", "Values at points"), ("area", "Values of the cells with centres in polygons"), ("cube", "Values in a box")]
    {
        let mut o = json!({
            "title": title, "query_type": what, "output_formats": ["CoverageJSON"], "default_output_format": "CoverageJSON",
        });
        if what == "cube" {
            o["height_units"] = json!([]);
        }
        let href = q.with(&format!("{}/{what}", q.collection(v)), Some(v), &[]);
        d["data_queries"][what] = json!({"link": {"rel": "data", "type": COVJSON, "title": title, "href": href, "variables": o}});
    }
    let mut custom = vec![];
    for dim in v.dimensions()? {
        if dim.time && d["extent"]["temporal"].is_object() {
            let times: Vec<String> = dim.values.iter().filter_map(|t| rfc3339(t)).collect();
            d["extent"]["temporal"]["values"] = times.into();
        } else if let (Some(a), Some(b)) = (dim.values.first(), dim.values.last()) {
            custom.push(json!({
                "id": parameter(&dim.name), "interval": [[a, b]], "values": dim.values,
                "reference": dim.units.as_deref().unwrap_or(&dim.name),
            }));
        }
    }
    if !custom.is_empty() {
        d["extent"]["custom"] = custom.into();
    }
    Ok(())
}

/// An array as a parameter; `text` makes a text what its format has.
fn describe_parameter(v: &View, text: &dyn Fn(String) -> Value) -> Value {
    let name = v.schema.attrs["long_name"].as_str().unwrap_or(&v.array).to_string();
    let mut p = json!({
        "type": "Parameter",
        "description": text(v.description().unwrap_or_else(|| name.clone())),
        "observedProperty": {"label": text(name)},
    });
    let classes = v.style["classes"].as_array().filter(|_| v.style["kind"] == "categories");
    if let Some(c) = classes.filter(|c| c.iter().all(|c| c["value"].is_i64())) {
        p["observedProperty"]["categories"] = c
            .iter()
            .map(|c| json!({"id": c["value"].to_string(), "label": text(c["label"].as_str().unwrap_or_default().to_string())}))
            .collect();
        p["categoryEncoding"] = c.iter().map(|c| (c["value"].to_string(), c["value"].clone())).collect::<Map<_, _>>().into();
    } else if let Some(u) = v.schema.attrs["units"].as_str().filter(|u| !u.is_empty()) {
        p["unit"] = json!({"label": text(u.to_string()), "symbol": u});
    }
    p
}

/// The part of a grid an answer covers.
struct Place {
    /// The positions to read.
    spatial: Vec<Vec<usize>>,
    /// Where each of the answer's cells is in what's read, if it's not all of them in order.
    pick: Option<Vec<Option<usize>>>,
    axes: Axes,
    /// The CRS of its coordinates.
    crs: Crs,
    /// The ids of an irregular grid's cells.
    ids: Option<Vec<Option<i64>>>,
}

enum Axes {
    /// The centres of columns and rows.
    Grid(Vec<f64>, Vec<f64>),
    Point([f64; 2]),
    Points(Vec<[f64; 2]>),
}

impl Snapshot {
    /// The answer to a `position`, `area` or `cube` query.
    pub(super) fn coverage_of(&self, v: &Arc<View>, what: &str, q: &Request) -> ApiResult<Response> {
        let p = &q.params;
        if let Some(n) = p.get("parameter-name")
            && n.split(',').any(|n| n.trim() != v.array)
        {
            return Err(ApiError::bad(format!("parameter-name: the collection has {:?} only, not {n:?}", v.array)));
        }
        let mut asked = p.selection();
        if let Some(t) = &v.selection.time {
            if let Some(d) = p.get("datetime") {
                asked.push((format!("dim_{t}"), d.to_string()));
            } else if !v.given.iter().any(|(k, _)| *k == parameter(t)) {
                asked.push((format!("dim_{t}"), "*".into()));
            }
        }
        let chosen = self.chosen(v, &asked, false)?;
        let combined = chosen.positions.iter().fold(chosen.entries.len(), |n, p| n.saturating_mul(p.len()));
        let crs = asked_crs(p, "crs")?;
        let need = |name: &str| ApiError::bad(format!("{what} needs {name}"));
        let place = match what {
            "cube" => {
                let (b, crs) = one_box(p, crs)?.ok_or_else(|| need("bbox"))?;
                self.boxed(v, b, None, crs, combined)?
            }
            _ => {
                let text = p.get("coords").ok_or_else(|| need("coords"))?;
                let flip = crs.north_first();
                match (what, wkt(text)?) {
                    ("position", Shape::Points(mut at, one)) => {
                        at.iter_mut().filter(|_| flip).for_each(|p| p.reverse());
                        self.points(v, at, one, crs)?
                    }
                    ("area", Shape::Rings(mut rings)) => {
                        rings.iter_mut().flatten().filter(|_| flip).for_each(|p| p.reverse());
                        let a = Area::new(&rings).ok_or_else(|| ApiError::bad("coords: the polygon has no area"))?;
                        self.boxed(v, a.bbox, Some(a), crs, combined)?
                    }
                    ("position", _) => return Err(ApiError::bad("coords must be a POINT or MULTIPOINT")),
                    _ => return Err(ApiError::bad("coords must be a POLYGON or MULTIPOLYGON")),
                }
            }
        };
        let part = Part { chosen, level: 0, whole: false, spatial: place.spatial.clone(), points: None, view: v.clone() };
        self.few(part.count())?;
        let (data, ok) = part.read(self)?;
        let body = write(v, &part, &place, &data, &ok);
        Ok(doc::answer(COVJSON, body))
    }

    fn few(&self, n: usize) -> ApiResult<()> {
        let most = MOST.min(self.base.cfg.max_elements);
        if n <= most {
            return Ok(());
        }
        let m = format!("the answer is of {n} values; the limit is {most}: ask for a smaller place or fewer times, or download a file");
        Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "limit", m))
    }

    /// Where the array stores the cell of `level` that each of `at` is in, along each of the
    /// grid's dimensions; None for points outside the grid.
    pub(in crate::ows) fn locate(&self, v: &View, level: usize, at: &[[f64; 2]], crs: &Crs) -> ApiResult<Vec<Option<Vec<usize>>>> {
        let (_, t) = both(v, crs)?;
        // a pixel around the point, small enough that nothing else is in it
        let tiny = if crs.is_geographic() { 1e-9 } else { 1e-4 };
        let frame = |[x, y]: [f64; 2]| Frame { bbox: [x - tiny, y - tiny, x + tiny, y + tiny], width: 1, height: 1 };
        if let Grid::Regular(g) = &*v.schema.grid {
            let one = |p: &[f64; 2]| {
                let s = regular::sample(g, level, &frame(*p), &t);
                (!s.is_empty()).then(|| vec![s.rows[0], s.cols[0]])
            };
            return Ok(at.iter().map(one).collect());
        }
        let (_, only) = v.cells().ok_or_else(|| ApiError::bad("subsets of regular grids have no positions"))?;
        let cells = self.cells(v, level, crs)?;
        let turns = if crs.is_geographic() { &TURNS[..] } else { &TURNS[..1] };
        let one = |&[x, y]: &[f64; 2]| {
            let cell = turns.iter().map(|s| cells.rasterize(&frame([x + s, y]))[0]).find(|c| *c != NONE)? as usize;
            only.map_or(Some(cell), |o| o.binary_search(&cell).ok()).map(|c| vec![c])
        };
        Ok(at.iter().map(one).collect())
    }

    fn points(&self, v: &View, at: Vec<[f64; 2]>, one: bool, crs: Crs) -> ApiResult<Place> {
        if at.len() > POINTS {
            return Err(ApiError::bad(format!("coords can have {POINTS} points, not {}", at.len())));
        }
        let found = self.locate(v, 0, &at, &crs)?;
        let ids = match v.cells() {
            Some((g, only)) => {
                let all = g.ids(0)?;
                Some(found.iter().map(|f| f.as_ref().and_then(|f| all.get(only.map_or(f[0], |o| o[f[0]])).copied())).collect())
            }
            None => None,
        };
        if found.iter().all(Option::is_none) {
            let here = if at.len() == 1 { "the point is" } else { "all of the points are" };
            return Err(nothing(&format!("{here} outside the grid")));
        }
        // read each row and column once
        let dims = found.iter().flatten().next().expect("one is found").len();
        let spatial: Vec<Vec<usize>> = (0..dims)
            .map(|k| {
                let mut u: Vec<usize> = found.iter().flatten().map(|f| f[k]).collect();
                u.sort_unstable();
                u.dedup();
                u
            })
            .collect();
        let of = |f: &Vec<usize>| f.iter().zip(&spatial).fold(0, |n, (i, u)| n * u.len() + u.binary_search(i).expect("listed"));
        let pick = Some(found.iter().map(|f| f.as_ref().map(of)).collect());
        let axes = if one { Axes::Point(at[0]) } else { Axes::Points(at) };
        Ok(Place { spatial, pick, axes, crs, ids })
    }

    /// The cells that box `b` meets, or of those, the ones with centres in `area`. The answer
    /// has `times` values for each.
    fn boxed(&self, v: &View, b: [f64; 4], area: Option<Area>, crs: Crs, times: usize) -> ApiResult<Place> {
        let (out, back) = both(v, &crs)?;
        let turns = if crs.is_geographic() { &TURNS[..] } else { &TURNS[..1] };
        let turned = |s: f64| [b[0] + s, b[1], b[2] + s, b[3]];
        let inside = |a: &Area, x: f64, y: f64| out.point(x, y).is_some_and(|[x, y]| turns.iter().any(|s| a.contains(x + s, y)));
        let none = || match &area {
            Some(_) => nothing("no cell has its centre in the area"),
            None => nothing("the grid has no cells in the box"),
        };
        if let Grid::Regular(g) = &*v.schema.grid {
            let (mut rows, mut cols) = (vec![], vec![]);
            for s in turns {
                let (r, c) = back.bbox(turned(*s)).map(|b| window(g.transform, g.shape, b)).unwrap_or_default();
                if !r.is_empty() && !c.is_empty() {
                    rows.extend(r);
                    cols.extend(c);
                }
            }
            for v in [&mut rows, &mut cols] {
                v.sort_unstable();
                v.dedup();
            }
            if rows.is_empty() {
                return Err(none());
            }
            self.few(rows.len().saturating_mul(cols.len()).saturating_mul(times))?;
            let [a, b, c, d, e, f] = g.transform;
            let mid = |i: usize| i as f64 + 0.5;
            let at = |r: usize, k: usize| [a * mid(k) + b * mid(r) + c, d * mid(k) + e * mid(r) + f];
            let mut pick = None;
            if let Some(area) = &area {
                let mut p = Vec::with_capacity(rows.len() * cols.len());
                for &r in &rows {
                    self.timed()?;
                    for &k in &cols {
                        let [x, y] = at(r, k);
                        p.push(inside(area, x, y).then_some(p.len()));
                    }
                }
                if p.iter().all(Option::is_none) {
                    return Err(none());
                }
                pick = Some(p);
            }
            if upright(v) {
                let xs = cols.iter().map(|&k| at(0, k)[0]).collect();
                let ys = rows.iter().map(|&r| at(r, 0)[1]).collect();
                return Ok(Place { spatial: vec![rows, cols], pick, axes: Axes::Grid(xs, ys), crs: v.crs.clone(), ids: None });
            }
            let all: Vec<Option<usize>> = pick.unwrap_or_else(|| (0..rows.len() * cols.len()).map(Some).collect());
            let pick: Vec<Option<usize>> = all.into_iter().filter(Option::is_some).collect();
            let centre = |i: &Option<usize>| i.map(|i| at(rows[i / cols.len()], cols[i % cols.len()])).expect("inside");
            let points = pick.iter().map(centre).collect();
            return Ok(Place { spatial: vec![rows, cols], pick: Some(pick), axes: Axes::Points(points), crs: v.crs.clone(), ids: None });
        }
        let (g, only) = v.cells().ok_or_else(|| ApiError::bad("subsets of regular grids have no areas"))?;
        let t = g.cell_columns(0, Some(&["id", "x", "y"]))?;
        let of = |n: &str| t.column(n).and_then(|c| c.values.as_f64()).ok_or_else(|| ApiError::bad("the grid's cells have no centres"));
        let (xs, ys) = (of("x")?, of("y")?);
        let mut cells: Vec<usize> = if let Some(a) = &area {
            (0..xs.len()).filter(|&i| !xs[i].is_nan() && inside(a, xs[i], ys[i])).collect()
        } else {
            let c = self.cells(v, 0, &crs)?;
            turns.iter().map(|s| turned(*s)).flat_map(|b| c.meeting(&b).filter(|&i| c.touches(i, &b)).collect::<Vec<_>>()).collect()
        };
        cells.retain(|c| only.is_none_or(|o| o.binary_search(c).is_ok()));
        cells.sort_unstable();
        cells.dedup();
        if cells.is_empty() {
            return Err(none());
        }
        self.few(cells.len().saturating_mul(times))?;
        // centres in the CRS asked for; the grid's own where that has no place for one
        let points: Option<Vec<[f64; 2]>> = cells.iter().map(|&i| out.point(xs[i], ys[i])).collect();
        let (points, crs) = match points {
            Some(p) => (p, crs),
            None => (cells.iter().map(|&i| [xs[i], ys[i]]).collect(), v.crs.clone()),
        };
        let all = g.ids(0)?;
        let ids = Some(cells.iter().map(|&i| all.get(i).copied()).collect());
        let stored = match only {
            Some(o) => cells.iter().map(|c| o.binary_search(c).expect("kept if found")).collect(),
            None => cells,
        };
        Ok(Place { spatial: vec![stored], pick: None, axes: Axes::Points(points), crs, ids })
    }
}

fn nothing(why: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found", why)
}

/// The coverage's values along its times, at one choice of the other dimensions.
struct Series {
    dims: Vec<(String, String)>,
    /// Each time, and the combination of dimensions that has its values.
    times: Vec<(String, usize)>,
    /// The combination, when there are no times.
    only: usize,
}

/// `part`'s combinations of dimensions, by the ones that aren't times.
fn series(v: &View, part: &Part) -> Vec<Series> {
    let mut out: Vec<Series> = vec![];
    let mut last: HashMap<Vec<(String, String)>, usize> = HashMap::new();
    for (i, mut dims) in part.combinations().into_iter().enumerate() {
        let at = dims.iter().position(|(k, _)| Some(k) == v.selection.time.as_ref());
        let time = at.and_then(|k| rfc3339(&dims[k].1).inspect(|_| drop(dims.remove(k))));
        if let Some(t) = &time
            && let Some(s) = last.get(&dims).map(|&s| &mut out[s])
            && s.times.last().is_some_and(|(l, _)| l < t)
        {
            s.times.push((t.clone(), i));
            continue;
        }
        last.insert(dims.clone(), out.len());
        out.push(Series { dims, times: time.into_iter().map(|t| (t, i)).collect(), only: i });
    }
    out
}

/// The CoverageJSON of `data`, the values of `part`, of which `ok` says which there are.
fn write(v: &View, part: &Part, place: &Place, data: &NdArray, ok: &[bool]) -> String {
    let series = series(v, part);
    let read: usize = part.spatial.iter().map(Vec::len).product();
    let along = series.iter().any(|s| s.times.len() > 1);
    let kind = match (&place.axes, along) {
        (Axes::Grid(..), _) => "Grid",
        (Axes::Point(_), false) => "Point",
        (Axes::Point(_), true) => "PointSeries",
        (Axes::Points(_), false) => "MultiPoint",
        (Axes::Points(_), true) => "MultiPointSeries",
    };
    let label = |t: String| json!({"en": t});
    let parameters = json!({v.array.clone(): describe_parameter(v, &label)});
    let mut system = json!({"type": if place.crs.is_geographic() { "GeographicCRS" } else { "ProjectedCRS" }});
    match uri_of(&place.crs) {
        Some(u) => system["id"] = u.into(),
        None => system["description"] = label(place.crs.code.clone()),
    }
    let mut referencing = vec![json!({
        "coordinates": if place.crs.north_first() { ["y", "x"] } else { ["x", "y"] },
        "system": system,
    })];
    if series.iter().any(|s| !s.times.is_empty()) {
        referencing.push(json!({"coordinates": ["t"], "system": {"type": "TemporalRS", "calendar": "Gregorian"}}));
    }
    let (axes, names, shape): (Value, Vec<&str>, Vec<usize>) = match &place.axes {
        Axes::Grid(x, y) => (json!({"x": {"values": x}, "y": {"values": y}}), vec!["y", "x"], vec![y.len(), x.len()]),
        Axes::Point([x, y]) => (json!({"x": {"values": [x]}, "y": {"values": [y]}}), vec![], vec![]),
        Axes::Points(p) => {
            (json!({"composite": {"dataType": "tuple", "coordinates": ["x", "y"], "values": p}}), vec!["composite"], vec![p.len()])
        }
    };
    let whole = !matches!(v.schema.dtype, DType::Float32 | DType::Float64);
    let several = series.len() != 1;
    let mut out = String::new();
    if several {
        let head = json!({"type": "CoverageCollection", "domainType": kind, "parameters": parameters, "referencing": referencing});
        out = head.to_string();
        out.pop();
        out.push_str(",\"coverages\":[");
    }
    let cells: usize = shape.iter().product();
    let mut text = Vec::new();
    for (i, s) in series.iter().enumerate() {
        let mut domain = json!({"type": "Domain", "axes": axes});
        let (mut names, mut shape) = (names.clone(), shape.clone());
        if !s.times.is_empty() {
            domain["axes"]["t"] = json!({"values": s.times.iter().map(|(t, _)| t).collect::<Vec<_>>()});
            if kind.ends_with("Series") || kind == "Grid" {
                names.insert(0, "t");
                shape.insert(0, s.times.len());
            }
        }
        let mut c = json!({"type": "Coverage"});
        if !several {
            domain["domainType"] = kind.into();
            domain["referencing"] = referencing.clone().into();
            c["parameters"] = parameters.clone();
        }
        c["domain"] = domain;
        c["gulfo:dimensions"] = s.dims.iter().map(|(k, x)| (k.clone(), Value::from(x.as_str()))).collect::<Map<_, _>>().into();
        if let Some(ids) = &place.ids {
            c["gulfo:cells"] = json!(ids);
        }
        let mut range = json!({"type": "NdArray", "dataType": if whole { "integer" } else { "float" }});
        if !names.is_empty() {
            range["axisNames"] = json!(names);
            range["shape"] = json!(shape);
        }
        if i > 0 {
            out.push(',');
        }
        let (mut c, mut range) = (c.to_string(), range.to_string());
        c.pop();
        range.pop();
        out.push_str(&format!("{c},\"ranges\":{{{}:{range},\"values\":[", Value::from(v.array.as_str())));
        text.clear();
        let combinations: Vec<usize> = if s.times.is_empty() { vec![s.only] } else { s.times.iter().map(|(_, i)| *i).collect() };
        for i in combinations {
            for k in 0..cells {
                if !text.is_empty() {
                    text.push(b',');
                }
                let at = place.pick.as_ref().map_or(Some(k), |p| p[k]).map(|k| i * read + k).filter(|&at| ok[at]);
                match (at, &data.data) {
                    (None, _) => text.extend(b"null"),
                    (Some(at), Data::Bool(b)) => text.push(if b[at] != 0 { b'1' } else { b'0' }),
                    (Some(at), d) => number(&mut text, d, at, true),
                }
            }
        }
        out.push_str(std::str::from_utf8(&text).expect("numbers are ASCII"));
        out.push_str("]}}}");
    }
    if several {
        out.push_str("]}");
    }
    out
}

/// The outlines of polygons, to look up points in.
pub struct Area {
    pub bbox: [f64; 4],
    edges: Vec<[f64; 4]>,
    /// The edges that reach into each of equal steps from the bottom of the box to its top.
    steps: Vec<Vec<u32>>,
}

impl Area {
    /// None for rings that hold nothing.
    pub fn new(rings: &[Vec<[f64; 2]>]) -> Option<Area> {
        let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        let mut edges = vec![];
        for r in rings {
            for (p, q) in r.iter().zip(r.iter().cycle().skip(1)) {
                b = [b[0].min(p[0]), b[1].min(p[1]), b[2].max(p[0]), b[3].max(p[1])];
                edges.push([p[0], p[1], q[0], q[1]]);
            }
        }
        if !(b[0] < b[2] && b[1] < b[3]) {
            return None;
        }
        let mut a = Area { bbox: b, steps: vec![vec![]; edges.len().min(512)], edges };
        for i in 0..a.edges.len() {
            let [_, y0, _, y1] = a.edges[i];
            for s in a.step(y0.min(y1))..=a.step(y0.max(y1)) {
                a.steps[s].push(i as u32);
            }
        }
        Some(a)
    }

    fn step(&self, y: f64) -> usize {
        let n = self.steps.len();
        (((y - self.bbox[1]) / (self.bbox[3] - self.bbox[1]) * n as f64) as usize).min(n - 1)
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        let b = self.bbox;
        if !(b[0] <= x && x <= b[2] && b[1] <= y && y <= b[3]) {
            return false;
        }
        let crosses = |i: &&u32| {
            let [x0, y0, x1, y1] = self.edges[**i as usize];
            (y0 > y) != (y1 > y) && x < x0 + (y - y0) / (y1 - y0) * (x1 - x0)
        };
        self.steps[self.step(y)].iter().filter(crosses).count() % 2 == 1
    }
}

/// What `coords` names.
#[derive(Debug, PartialEq)]
enum Shape {
    /// Points, and whether it's a `POINT`.
    Points(Vec<[f64; 2]>, bool),
    /// The rings of all polygons.
    Rings(Vec<Vec<[f64; 2]>>),
}

/// Well-known text of points or polygons. Heights and measures are left out.
fn wkt(text: &str) -> ApiResult<Shape> {
    let bad = || ApiError::bad(format!("coords must be well-known text, like POINT(-90 30), not {text:?}"));
    let open = text.find('(').ok_or_else(bad)?;
    let kind = text[..open].trim().to_ascii_uppercase();
    let kind = kind.split_whitespace().next().unwrap_or_default().to_string();
    // the points in each innermost pair of parentheses
    let mut lists: Vec<Vec<[f64; 2]>> = vec![];
    let (mut depth, mut deepest, mut from) = (0usize, 0usize, None);
    for (i, c) in text.char_indices().skip_while(|(i, _)| *i < open) {
        match c {
            '(' => {
                depth += 1;
                deepest = deepest.max(depth);
                from = Some(i + 1);
            }
            ')' => {
                depth = depth.checked_sub(1).ok_or_else(bad)?;
                if let Some(from) = from.take() {
                    let point = |t: &str| {
                        let n: Vec<f64> =
                            t.split_whitespace().map(|x| x.parse().ok().filter(|x: &f64| x.is_finite())).collect::<Option<_>>()?;
                        matches!(n.len(), 2..=4).then(|| [n[0], n[1]])
                    };
                    lists.push(text[from..i].split(',').map(point).collect::<Option<Vec<_>>>().ok_or_else(bad)?);
                }
            }
            _ if depth == 0 && !c.is_whitespace() => return Err(bad()),
            _ => {}
        }
    }
    if depth != 0 {
        return Err(bad());
    }
    match (kind.as_str(), deepest) {
        ("POINT", 1) if lists.len() == 1 && lists[0].len() == 1 => Ok(Shape::Points(lists.concat(), true)),
        ("MULTIPOINT", 1 | 2) => Ok(Shape::Points(lists.concat(), false)),
        ("POLYGON", 2) | ("MULTIPOLYGON", 3) if lists.iter().all(|r| r.len() >= 3) => Ok(Shape::Rings(lists)),
        _ => Err(bad()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn well_known_text() {
        assert_eq!(wkt("POINT(-90 30.5)").unwrap(), Shape::Points(vec![[-90.0, 30.5]], true));
        assert_eq!(wkt("point z ( 1 2 3 )").unwrap(), Shape::Points(vec![[1.0, 2.0]], true));
        let two = Shape::Points(vec![[1.0, 2.0], [3.0, 4.0]], false);
        assert_eq!(wkt("MULTIPOINT(1 2, 3 4)").unwrap(), two);
        assert_eq!(wkt("MULTIPOINT((1 2),(3 4))").unwrap(), two);
        let Shape::Rings(r) = wkt("MULTIPOLYGON(((0 0,1 0,1 1,0 0)),((5 5,6 5,6 6,5 5),(1 1,2 1,2 2,1 1)))").unwrap() else { panic!() };
        assert_eq!((r.len(), r[1][0]), (3, [5.0, 5.0]));
        for t in [
            "",
            "POINT",
            "POINT()",
            "POINT(1)",
            "POINT(1 2",
            "POINT(1 2))",
            "POINT(1 2, 3 4)",
            "POINT(1 x)",
            "LINESTRING(1 2,3 4)",
            "POLYGON(1 2,3 4,5 6)",
            "POLYGON((1 2,3 4))",
            "POINT(1 inf)",
            "é(1 2)",
        ] {
            assert!(wkt(t).is_err(), "{t}");
        }
    }

    #[test]
    fn areas() {
        let sq = |x: f64, s: f64| vec![[x, x], [x + s, x], [x + s, x + s], [x, x + s], [x, x]];
        let a = Area::new(&[sq(0.0, 10.0), sq(4.0, 2.0)]).unwrap();
        assert!(a.contains(1.0, 1.0) && a.contains(3.9, 5.0) && a.contains(9.9, 9.9));
        assert!(!a.contains(5.0, 5.0) && !a.contains(11.0, 5.0) && !a.contains(5.0, -1.0));
        assert!(Area::new(&[vec![[1.0, 1.0], [2.0, 1.0], [1.0, 1.0]]]).is_none());
    }
}
