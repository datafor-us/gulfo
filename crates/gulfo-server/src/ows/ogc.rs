//! OGC API: the library's arrays as collections. Features (OGC 17-069r4) with coordinate
//! reference systems (OGC 18-058r1) give the cells of irregular grids; Maps (20-058) and Tiles
//! (20-057) draw any array, and Environmental Data Retrieval (19-086r6) gives its values.

pub(super) mod edr;
mod maps;

use std::fmt::Write;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use gulfo_browse::ranges::seconds;
use gulfo_browse::urls::{encode, with_query};
use gulfo_render::vector::Tag;
use gulfo_render::{Cells, Crs};
use serde_json::{Map, Value, json};

use super::doc;
use super::draw::{Look, MAX_SIDE};
use super::features::{Features, irregular};
use super::params::{self, Params};
use super::tiles::WEB;
use super::view::View;
use crate::{ApiError, ApiResult, S, Snapshot, cached_get_as, json_response};

const CRS84: &str = "http://www.opengis.net/def/crs/OGC/1.3/CRS84";
pub(super) const GEOJSON: &str = "application/geo+json";
/// Features a page holds unless the request says, and at most.
const PAGE: usize = 1000;
const MOST: usize = 10_000;

const CONFORMANCE: [&str; 23] = [
    "http://www.opengis.net/spec/ogcapi-common-1/1.0/conf/core",
    "http://www.opengis.net/spec/ogcapi-common-1/1.0/conf/json",
    "http://www.opengis.net/spec/ogcapi-common-1/1.0/conf/oas30",
    "http://www.opengis.net/spec/ogcapi-common-2/1.0/conf/collections",
    "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/core",
    "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/geojson",
    "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/oas30",
    "http://www.opengis.net/spec/ogcapi-features-2/1.0/conf/crs",
    "https://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/core",
    "https://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/collection-map",
    "https://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/png",
    "http://www.opengis.net/spec/ogcapi-tiles-1/1.0/conf/core",
    "http://www.opengis.net/spec/ogcapi-tiles-1/1.0/conf/tileset",
    "http://www.opengis.net/spec/ogcapi-tiles-1/1.0/conf/tilesets-list",
    "http://www.opengis.net/spec/ogcapi-tiles-1/1.0/conf/geodata-tilesets",
    "http://www.opengis.net/spec/ogcapi-tiles-1/1.0/conf/png",
    "http://www.opengis.net/spec/ogcapi-tiles-1/1.0/conf/mvt",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/core",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/collections",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/json",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/covjson",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/oas30",
    "http://www.opengis.net/spec/ogcapi-edr-1/1.1/conf/queries",
];

pub(super) const OPENAPI: &str = "application/vnd.oai.openapi+json;version=3.0";

/// What every link and answer of a request needs.
struct Request {
    params: Params,
    /// The API's root, ending in `/`.
    root: String,
    /// The server's.
    base: String,
}

/// Everything under `/ogc/`.
pub async fn handle(State(s): S, headers: HeaderMap, uri: Uri) -> ApiResult<Response> {
    let params = Params::parse(&uri)?;
    let path = params::segments(&uri, "/ogc")?;
    let path: Vec<String> = path.into_iter().filter(|p| !p.is_empty()).collect();
    let base = doc::base_url(s.base.cfg.public_url.as_deref(), &headers);
    let q = Request { params, root: format!("{base}ogc/"), base };
    let tag = format!("-o{}", env!("CARGO_PKG_VERSION"));
    cached_get_as(s, headers, &tag, move |s| {
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        let none = || Err(ApiError::new(StatusCode::NOT_FOUND, "not_found", "no such resource"));
        let json = |v: Value| q.answers("json").map(|()| json_response(&v));
        match &path[..] {
            [] => json(s.landing(&q)),
            ["conformance"] => json(json!({"conformsTo": CONFORMANCE})),
            ["api"] => q.answers("json").map(|()| doc::answer(OPENAPI, openapi(&s.browser.title(), &q.root).to_string())),
            ["tileMatrixSets"] => json(maps::matrix_sets(&q)),
            ["tileMatrixSets", WEB] => json(maps::matrix_set()),
            ["collections"] => q.answers("json").and_then(|()| s.collections(&q)),
            // an id may itself hold a slash, which comes encoded or not
            ["collections", id @ .., "items"] if !id.is_empty() => {
                q.answers("json").and_then(|()| s.items(&s.collection(id, &q.choice()?)?, &q))
            }
            ["collections", id @ .., "items", fid] if !id.is_empty() => {
                q.answers("json").and_then(|()| s.item(&s.collection(id, &q.choice()?)?, fid, &q))
            }
            ["collections", id @ .., "map"] if !id.is_empty() => {
                q.answers("png").and_then(|()| s.collection_map(&s.collection(id, &q.choice()?)?, &q))
            }
            ["collections", id @ .., what @ ("position" | "area" | "cube")] if !id.is_empty() => {
                q.answers("json").and_then(|()| s.coverage_of(&s.collection(id, &Params(q.params.selection()))?, what, &q))
            }
            ["collections", id @ .., "tiles", WEB, z, row, col] => {
                let Some(at) = maps::place(z, row, col) else { return none() };
                let (id, map) = maps::of_map(id);
                let v = s.collection(id, &q.choice()?)?;
                q.answers(if map { "png" } else { "mvt" })?;
                if map { s.tile(&v, q.look(&v)?, at) } else { s.vector_tile(&v, at, q.params.flag("series")) }
            }
            ["collections", id @ .., "tiles", WEB] => {
                let (id, map) = maps::of_map(id);
                json(s.tileset(&s.collection(id, &q.choice()?)?, map, &q)?)
            }
            ["collections", id @ .., "tiles"] => {
                let (id, map) = maps::of_map(id);
                json(s.tilesets(&s.collection(id, &q.choice()?)?, map, &q)?)
            }
            ["collections", id @ ..] => json(s.describe(&s.collection(id, &q.choice()?)?, &q)?),
            _ => none(),
        }
    })
    .await
}

pub(super) fn link(rel: &str, kind: &str, title: &str, href: String) -> Value {
    json!({"rel": rel, "type": kind, "title": title, "href": href})
}

/// A collection's id: its dataset's and array's, with `:` for `/`, which clients don't
/// always encode.
fn id_of(v: &View) -> String {
    v.name().replace('/', ":")
}

/// The URI of a CRS; None for one that has none.
fn uri_of(crs: &Crs) -> Option<String> {
    match (crs.epsg()?, crs.code.starts_with("CRS:")) {
        (4326, true) => Some(CRS84.to_string()),
        (4269, true) => Some("http://www.opengis.net/def/crs/OGC/1.3/CRS83".into()),
        (4267, true) => Some("http://www.opengis.net/def/crs/OGC/1.3/CRS27".into()),
        (n, _) => Some(format!("http://www.opengis.net/def/crs/EPSG/0/{n}")),
    }
}

/// The CRSs a collection's features can be asked for in, its grid's first after the default.
fn crs_list(v: &View) -> Vec<String> {
    let mut out = vec![CRS84.to_string()];
    for c in [v.crs.clone(), Crs::parse("EPSG:4326"), Crs::web_mercator()] {
        out.extend(uri_of(&c).filter(|u| !out.contains(u)));
    }
    out
}

/// A time as RFC 3339 writes it, from a year, a date or a time.
pub(super) fn rfc3339(t: &str) -> Option<String> {
    if t.len() == 4 && t.bytes().all(|b| b.is_ascii_digit()) {
        return Some(format!("{t}-01-01T00:00:00Z"));
    }
    seconds(t)?;
    let t = t.trim_end_matches('Z');
    Some(if t.contains('T') { format!("{t}Z") } else { format!("{t}T00:00:00Z") })
}

/// `datetime` as the `time` that chooses a view: `..` or nothing is an open end.
fn time(datetime: &str) -> ApiResult<String> {
    let open = |t: &str, end: &str| if matches!(t.trim(), "" | "..") { end.to_string() } else { t.trim().to_string() };
    match datetime.split('/').collect::<Vec<_>>()[..] {
        [t] => Ok(t.trim().to_string()),
        [a, b] => Ok(format!("{}/{}", open(a, "0000"), open(b, "9999"))),
        _ => Err(ApiError::bad(format!("datetime must be a time or start/end, not {datetime:?}"))),
    }
}

impl Request {
    /// An error unless the format asked for, if any, is `kind`.
    fn answers(&self, kind: &str) -> ApiResult<()> {
        match self.params.get("f") {
            Some(f) if !f.to_ascii_lowercase().contains(kind) => Err(ApiError::bad(format!("f: this is {kind} only, not {f:?}"))),
            _ => Ok(()),
        }
    }

    fn look(&self, v: &View) -> ApiResult<Look> {
        Look::new(v, self.params.get("style").unwrap_or_default(), &self.params)
    }

    /// The parameters that select a view.
    fn choice(&self) -> ApiResult<Params> {
        let mut p = self.params.selection();
        if let Some(t) = self.params.get("datetime") {
            p.push(("time".into(), time(t)?));
        }
        Ok(Params(p))
    }

    fn collection(&self, v: &View) -> String {
        format!("{}collections/{}", self.root, encode(&id_of(v)))
    }

    /// A URL that keeps the choices made on the way to it.
    fn with(&self, url: &str, v: Option<&View>, more: &[(&str, String)]) -> String {
        let mut q = v.map_or_else(|| self.params.selection(), |v| v.given.clone());
        q.extend(more.iter().map(|(k, x)| (k.to_string(), x.clone())));
        with_query(url, &q)
    }
}

impl Snapshot {
    fn landing(&self, q: &Request) -> Value {
        let title = self.browser.title();
        let of = |path: &str| q.with(&format!("{}{path}", q.root), None, &[]);
        json!({
            "title": title,
            "description": format!("The data of {title}, as maps, tiles, values and the cells of its grids."),
            "links": [
                link("self", "application/json", "This document", of("")),
                link("service-desc", OPENAPI, "The API's definition", of("api")),
                link("conformance", "application/json", "What the API conforms to", of("conformance")),
                link("data", "application/json", "The collections", of("collections")),
                link(maps::SCHEMES, "application/json", "The tiles' matrix sets", of("tileMatrixSets")),
            ],
        })
    }

    /// The collections there are: every array that can be drawn.
    fn collections(&self, q: &Request) -> ApiResult<Response> {
        let mut list = vec![];
        for v in self.layers()?.into_iter().flatten() {
            // choices that aren't of this array leave it at its defaults
            let v = match q.params.selection().is_empty() {
                true => v,
                false => self.view(&v.dataset, &v.array, &Params(q.params.selection())).unwrap_or(v),
            };
            match self.describe(&v, q) {
                Ok(d) => list.push(d),
                Err(e) => self.left_out(&v.name(), &e),
            }
        }
        let url = q.with(&format!("{}collections", q.root), None, &[]);
        Ok(json_response(&json!({"links": [link("self", "application/json", "This document", url)], "collections": list})))
    }

    /// The view a collection's id and the parameters `choice` select.
    fn collection(&self, id: &[&str], choice: &Params) -> ApiResult<Arc<View>> {
        let id = id.join(":").replace('/', ":");
        let list = self.browser.datasets();
        for d in list.as_array().into_iter().flatten().filter_map(|d| d["id"].as_str()) {
            let array = id.strip_prefix(&d.replace('/', ":")).and_then(|r| r.strip_prefix(':'));
            let Some(array) = array.filter(|a| !a.is_empty()) else { continue };
            match self.view(d, array, choice) {
                // the id may be that of a longer one's
                Err(e) if e.status == StatusCode::NOT_FOUND => {}
                r => return r,
            }
        }
        Err(ApiError::new(StatusCode::NOT_FOUND, "not_found", format!("no collection {id:?}")))
    }

    fn describe(&self, v: &Arc<View>, q: &Request) -> ApiResult<Value> {
        let url = q.collection(v);
        let mut links = vec![link("self", "application/json", "This collection", q.with(&url, Some(v), &[]))];
        let mut d = json!({"id": id_of(v), "title": v.title()});
        if let Some(t) = v.description() {
            d["description"] = t.into();
        }
        let credits: Vec<String> = v.attribution().into_iter().map(|a| a.text).collect();
        if !credits.is_empty() {
            d["attribution"] = credits.join(", ").into();
        }
        if let Some(b) = v.bounds(&Crs::lon_lat())? {
            d["extent"]["spatial"] = json!({"bbox": [b], "crs": CRS84});
        }
        let dims = v.dimensions()?;
        if let Some(t) = dims.iter().find(|d| d.time)
            && let (Some(a), Some(b)) = (t.values.first().and_then(|t| rfc3339(t)), t.values.last().and_then(|t| rfc3339(t)))
        {
            d["extent"]["temporal"] = json!({"interval": [[a, b]], "trs": "http://www.opengis.net/def/uom/ISO-8601/0/Gregorian"});
        }
        d["dimensions"] = dims
            .iter()
            .map(|d| {
                let name = gulfo_browse::selection::parameter(&d.name);
                let mut o = json!({"parameter": name, "default": d.default, "values": d.values});
                if let Some(u) = &d.units {
                    o["units"] = u.as_str().into();
                }
                o
            })
            .collect();
        d["crs"] = crs_list(v).into();
        if let Some(u) = uri_of(&v.crs) {
            d["storageCrs"] = u.into();
        }
        if v.cells().is_some() {
            d["itemType"] = "feature".into();
            links.push(link("items", GEOJSON, "The cells as GeoJSON", q.with(&format!("{url}/items"), Some(v), &[])));
        } else {
            // clients of features look no further
            d["layerDataType"] = "Coverage".into();
        }
        links.extend(maps::links(v, q));
        links.push(link("preview", "image/png", "A map", q.with(&format!("{}map.png", at(q, v)), Some(v), &[])));
        links.push(link("legend", "image/png", "The map's legend", v.legend_url(&Look::default(), &q.base)));
        edr::describe(v, q, &mut d)?;
        d["links"] = links.into();
        Ok(d)
    }

    fn items(&self, v: &Arc<View>, q: &Request) -> ApiResult<Response> {
        let (g, only) = irregular(v)?;
        let p = &q.params;
        let limit = p.number("limit")?.unwrap_or(PAGE);
        if limit == 0 {
            return Err(ApiError::bad("limit must be at least 1"));
        }
        let (limit, offset) = (limit.min(MOST), p.number("offset")?.unwrap_or(0));
        let crs = asked_crs(p, "crs")?;
        let cells = self.cells(v, 0, &crs)?;
        // those the array has, in the order it stores them
        let has = |c: usize| only.is_none_or(|o| o.binary_search(&c).is_ok());
        let found: Vec<u32> = match bbox(p)? {
            Some(boxes) => {
                let inside = self.cells(v, 0, &asked_crs(p, "bbox-crs")?)?;
                let mut found: Vec<u32> = boxes
                    .iter()
                    .flat_map(|b| inside.meeting(b).filter(|&c| has(c) && inside.touches(c, b)).map(|c| c as u32).collect::<Vec<_>>())
                    .collect();
                found.sort_unstable();
                found.dedup();
                found
            }
            None => match only {
                Some(o) => o.iter().map(|&c| c as u32).collect(),
                None => (0..g.counts[0] as u32).collect(),
            },
        };
        self.timed()?;
        let page: Vec<u32> = found.iter().skip(offset).take(limit).copied().collect();
        let n = page.len();
        let f = self.features(v, 0, page, p.flag("series"))?;
        let url = format!("{}/items", q.collection(v));
        // everything but the choices, which the view has
        let mut rest: Vec<(&str, String)> = vec![];
        for k in ["bbox", "bbox-crs", "crs", "series"] {
            rest.extend(p.get(k).map(|x| (k, x.to_string())));
        }
        let page_at = |offset: usize| {
            let mut m = rest.clone();
            m.extend([("limit", limit.to_string()), ("offset", offset.to_string())]);
            q.with(&url, Some(v), &m)
        };
        let mut links = vec![
            link("self", GEOJSON, "This page", page_at(offset)),
            link("collection", "application/json", "The collection", q.with(&q.collection(v), Some(v), &[])),
        ];
        if offset + n < found.len() {
            links.push(link("next", GEOJSON, "The next page", page_at(offset + limit)));
        }
        if offset > 0 {
            links.push(link("prev", GEOJSON, "The page before", page_at(offset.saturating_sub(limit))));
        }
        let mut out = String::from("{\"type\":\"FeatureCollection\",\"features\":[");
        let keys = f.keys();
        for i in 0..n {
            if i > 0 {
                out.push(',');
            }
            feature(&mut out, &f, &keys, i, &cells, &crs, None);
        }
        let _ = write!(out, "],\"numberMatched\":{},\"numberReturned\":{n},\"links\":{}}}", found.len(), Value::from(links));
        Ok(geojson(out, &crs))
    }

    fn item(&self, v: &Arc<View>, fid: &str, q: &Request) -> ApiResult<Response> {
        let (g, _) = irregular(v)?;
        let none = || ApiError::new(StatusCode::NOT_FOUND, "not_found", format!("no cell {fid:?}"));
        let id: i64 = fid.parse().map_err(|_| none())?;
        let cell = g.find_ids(&[id])?[0].ok_or_else(none)?;
        let f = self.features(v, 0, vec![cell as u32], q.params.flag("series"))?;
        if f.cells.is_empty() {
            return Err(none());
        }
        let crs = asked_crs(&q.params, "crs")?;
        let cells = self.cells(v, 0, &crs)?;
        let url = q.with(&format!("{}/items/{id}", q.collection(v)), Some(v), &[]);
        let links = json!([
            link("self", GEOJSON, "This cell", url),
            link("collection", "application/json", "The collection", q.with(&q.collection(v), Some(v), &[])),
        ]);
        let mut out = String::new();
        feature(&mut out, &f, &f.keys(), 0, &cells, &crs, Some(&links));
        Ok(geojson(out, &crs))
    }
}

/// The URL of a view's map services, ending in `/`.
fn at(q: &Request, v: &View) -> String {
    gulfo_browse::urls::array_url(&q.base, &v.dataset, &v.array)
}

fn asked_crs(p: &Params, name: &str) -> ApiResult<Crs> {
    let Some(c) = p.get(name) else { return Ok(Crs::lon_lat()) };
    let crs = Crs::parse(c.trim_matches(['<', '>', '[', ']']));
    if !crs.known() {
        return Err(ApiError::bad(format!("{name}: the CRS {c:?} isn't known")));
    }
    Ok(crs)
}

/// The box asked for and its CRS, x first. One that crosses the antimeridian ends past 180.
fn one_box(p: &Params, crs: Crs) -> ApiResult<Option<([f64; 4], Crs)>> {
    let Some(t) = p.get("bbox") else { return Ok(None) };
    let [a, b, c, d] = if t.split(',').count() == 6 {
        let [a, b, _, c, d, _] = p.numbers::<6>("bbox")?.expect("given");
        [a, b, c, d]
    } else {
        p.numbers::<4>("bbox")?.expect("given")
    };
    let [x0, y0, x1, y1] = if crs.north_first() { [b, a, d, c] } else { [a, b, c, d] };
    if y0 > y1 || (x0 > x1 && !crs.is_geographic()) {
        return Err(ApiError::bad("bbox must be the lower corner, then the upper"));
    }
    Ok(Some(([x0, y0, if x0 > x1 { x1 + 360.0 } else { x1 }, y1], crs)))
}

/// The boxes to look in: two where the one asked for crosses the antimeridian.
fn bbox(p: &Params) -> ApiResult<Option<Vec<[f64; 4]>>> {
    let Some(([x0, y0, x1, y1], crs)) = one_box(p, asked_crs(p, "bbox-crs")?)? else { return Ok(None) };
    let crosses = crs.is_geographic() && x0 <= 180.0 && x1 > 180.0;
    Ok(Some(if crosses { vec![[x0, y0, 180.0, y1], [-180.0, y0, x1 - 360.0, y1]] } else { vec![[x0, y0, x1, y1]] }))
}

fn geojson(body: String, crs: &Crs) -> Response {
    let mut r = doc::answer(GEOJSON, body);
    if let Some(v) = uri_of(crs).and_then(|u| HeaderValue::from_str(&format!("<{u}>")).ok()) {
        r.headers_mut().insert("content-crs", v);
    }
    r.into_response()
}

/// Write feature `i` of `f` as GeoJSON, with the outline that `cells` has.
fn feature(out: &mut String, f: &Features, keys: &[String], i: usize, cells: &Cells, crs: &Crs, links: Option<&Value>) {
    out.push_str("{\"type\":\"Feature\"");
    if let Some(id) = f.id(i) {
        let _ = write!(out, ",\"id\":{id}");
    }
    out.push_str(",\"geometry\":");
    geometry(out, cells, f.cells[i] as usize, crs);
    let props: Map<String, Value> =
        keys.iter().zip(f.tags(i)).filter(|(k, t)| *k != "label" || t.is_some()).map(|(k, t)| (k.clone(), json_of(t))).collect();
    let _ = write!(out, ",\"properties\":{}", Value::Object(props));
    if let Some(l) = links {
        let _ = write!(out, ",\"links\":{l}");
    }
    out.push('}');
}

fn json_of(t: Option<Tag>) -> Value {
    match t {
        None => Value::Null,
        Some(Tag::Text(s)) => s.into(),
        // at the precision it's stored in
        Some(Tag::Float(x)) => serde_json::from_str(&x.to_string()).unwrap_or(Value::Null),
        Some(Tag::Double(x)) => x.into(),
        Some(Tag::Int(n)) => n.into(),
        Some(Tag::Bool(b)) => b.into(),
    }
}

/// Write a cell's outline as a GeoJSON geometry; null without one.
fn geometry(out: &mut String, cells: &Cells, cell: usize, crs: &Crs) {
    if cells.bbox(cell).is_none() {
        return out.push_str("null");
    }
    let several = cells.rings(cell).filter(|(outer, _)| *outer).count() > 1;
    out.push_str(if several { "{\"type\":\"MultiPolygon\",\"coordinates\":[" } else { "{\"type\":\"Polygon\",\"coordinates\":" });
    let flip = crs.north_first();
    for (k, (outer, ring)) in cells.rings(cell).enumerate() {
        out.push_str(match (outer, k) {
            (true, 0) => "[[",
            (true, _) => "],[[",
            _ => ",[",
        });
        let ring = if ring.len() > 1 && ring.first() == ring.last() { &ring[1..] } else { ring };
        // outsides go counterclockwise, and holes the other way
        let turned = ring
            .iter()
            .zip(ring.iter().cycle().skip(1))
            .map(|(a, b)| (a[0] - ring[0][0]) * (b[1] - ring[0][1]) - (b[0] - ring[0][0]) * (a[1] - ring[0][1]))
            .sum::<f64>();
        let mut write = |p: &[f64; 2], first: bool| {
            let [a, b] = if flip { [p[1], p[0]] } else { *p };
            let _ = write!(out, "{}[{a},{b}]", if first { "" } else { "," });
        };
        out_ring(ring, (turned > 0.0) == outer, &mut write);
        out.push(']');
    }
    out.push_str(if several { "]]}" } else { "]}" });
}

/// Give a ring's points in order (or backwards), closed.
fn out_ring(ring: &[[f64; 2]], forwards: bool, write: &mut impl FnMut(&[f64; 2], bool)) {
    let n = ring.len();
    for i in 0..=n {
        let k = if forwards { i % n } else { (n - i) % n };
        write(&ring[k], i == 0);
    }
}

fn openapi(title: &str, root: &str) -> Value {
    let query = |name: &str, about: &str, schema: Value| json!({"name": name, "in": "query", "description": about, "required": false, "schema": schema, "style": "form", "explode": false});
    let path = |name: &str| json!({"name": name, "in": "path", "required": true, "schema": {"type": "string"}});
    let get = |about: &str, parameters: Vec<Value>, kind: &str| {
        json!({"get": {"summary": about, "parameters": parameters, "responses": {
            "200": {"description": "OK", "content": {kind: {"schema": {"type": "object"}}}},
            "400": {"description": "A parameter is wrong"}, "404": {"description": "There's no such resource"}}}})
    };
    let text = || json!({"type": "string"});
    let numbers = json!({"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 6});
    let choice = query(
        "choice",
        "Values of the collection's dimensions, each by its own name",
        json!({"type": "object", "additionalProperties": {"type": "string"}}),
    );
    let mut choice = choice;
    choice["explode"] = true.into();
    let series = query("series", "Add the values along the time axis", json!({"type": "boolean", "default": false}));
    let crs = query("crs", "The CRS of the answer's coordinates", text());
    let when = || query("datetime", "The time of the values: one, or the first in a range", text());
    let look = || {
        [
            query("style", "A style's name, or a style as JSON", text()),
            query(
                "range",
                "The values colors are spread over",
                json!({"type": "array", "items": {"type": "number"}, "minItems": 2, "maxItems": 2}),
            ),
        ]
    };
    let size = |name: &str| query(name, "Pixels", json!({"type": "integer", "minimum": 1, "maximum": MAX_SIDE}));
    let tile = || ["tileMatrix", "tileRow", "tileCol"].map(path).to_vec();
    let id = || path("collectionId");
    let of = |more: Vec<Value>, last: Vec<Value>| [vec![id()], more, vec![when(), choice.clone()], last].concat();
    let edr = |about: &str, first: Vec<Value>| {
        let mut own = vec![
            query("datetime", "The times of the values: one, a range, or several; all of them if it's not given", text()),
            query("parameter-name", "The collection's parameter", text()),
            query("crs", "The CRS of the place asked for", text()),
            query("f", "The answer's format", json!({"type": "string", "enum": ["CoverageJSON"]})),
            choice.clone(),
        ];
        own.splice(0..0, [vec![id()], first].concat());
        get(about, own, edr::COVJSON)
    };
    let mut coords = query("coords", "The place asked for, as well-known text", text());
    coords["required"] = true.into();
    json!({
        "openapi": "3.0.3",
        "info": {"title": title, "version": env!("CARGO_PKG_VERSION")},
        "servers": [{"url": root.trim_end_matches('/')}],
        "paths": {
            "/": get("What the API has", vec![], "application/json"),
            "/conformance": get("What the API conforms to", vec![], "application/json"),
            "/collections": get("The collections", vec![], "application/json"),
            "/collections/{collectionId}": get("A collection", vec![path("collectionId"), choice.clone()], "application/json"),
            "/collections/{collectionId}/items": get("Its cells", vec![
                path("collectionId"),
                query("limit", "Cells on a page", json!({"type": "integer", "minimum": 1, "maximum": MOST, "default": PAGE})),
                query("offset", "Cells before the page", json!({"type": "integer", "minimum": 0, "default": 0})),
                query("bbox", "Only cells that meet the box", numbers.clone()),
                query("bbox-crs", "The CRS of bbox", text()),
                when(), crs.clone(), series.clone(), choice.clone(),
            ], GEOJSON),
            "/collections/{collectionId}/items/{featureId}": get("A cell", vec![
                path("collectionId"), path("featureId"), crs.clone(), series.clone(), choice.clone(),
            ], GEOJSON),
            "/collections/{collectionId}/map": get("A map", of([vec![
                query("bbox", "What it covers", numbers.clone()), query("bbox-crs", "The CRS of bbox", text()), crs,
                size("width"), size("height"),
                query("bgcolor", "The color behind the data, as 0xRRGGBB", text()),
                query("transparent", "Whether nothing is behind the data", json!({"type": "boolean"})),
            ], look().to_vec()].concat(), vec![]), "image/png"),
            "/collections/{collectionId}/map/tiles": get("The sets of map tiles", of(vec![], vec![]), "application/json"),
            "/collections/{collectionId}/map/tiles/WebMercatorQuad": get("The map tiles", of(look().to_vec(), vec![]), "application/json"),
            "/collections/{collectionId}/map/tiles/WebMercatorQuad/{tileMatrix}/{tileRow}/{tileCol}":
                get("A map tile", of([tile(), look().to_vec()].concat(), vec![]), "image/png"),
            "/collections/{collectionId}/tiles": get("The sets of vector tiles", of(vec![], vec![]), "application/json"),
            "/collections/{collectionId}/tiles/WebMercatorQuad": get("The vector tiles", of(vec![], vec![series.clone()]), "application/json"),
            "/collections/{collectionId}/tiles/WebMercatorQuad/{tileMatrix}/{tileRow}/{tileCol}":
                get("A vector tile", of(tile(), vec![series.clone()]), super::vector::TYPE),
            "/collections/{collectionId}/position": edr("Values at points", vec![coords.clone()]),
            "/collections/{collectionId}/area": edr("Values of the cells with centres in polygons", vec![coords]),
            "/collections/{collectionId}/cube": edr("Values in a box", vec![
                {let mut b = query("bbox", "The box", numbers); b["required"] = true.into(); b}
            ]),
            "/tileMatrixSets": get("The tile matrix sets", vec![], "application/json"),
            "/tileMatrixSets/WebMercatorQuad": get("The tiles' matrix set", vec![], "application/json"),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(rfc3339("2030").as_deref(), Some("2030-01-01T00:00:00Z"));
        assert_eq!(rfc3339("2030-02-01").as_deref(), Some("2030-02-01T00:00:00Z"));
        assert_eq!(rfc3339("2030-02-01T06:00:00Z").as_deref(), Some("2030-02-01T06:00:00Z"));
        assert_eq!(rfc3339("7"), None);
        assert_eq!(time("../2030-01-01").ok().as_deref(), Some("0000/2030-01-01"));
        assert_eq!(time("2030/").ok().as_deref(), Some("2030/9999"));
        assert!(time("a/b/c").is_err());
    }
}
