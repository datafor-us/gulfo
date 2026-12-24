//! A SpatioTemporal Asset Catalog of the library (SERVER.md §8.9), as a STAC API 1.0: a
//! collection for each dataset, with an item for each catalog entry of its arrays, which
//! can be searched by place, time and the values of the catalog's columns.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use gulfo::Grid;
use gulfo::library::cell_json;
use gulfo::table::{ColType, Column};
use gulfo_browse::selection::{parameter, text};
use gulfo_browse::urls::{WEB, array_path, array_url, encode, with_query};
use gulfo_render::Crs;
use serde_json::{Map, Value, json};

use super::doc;
use super::download::Format;
use super::ogc::edr::Area;
use super::ogc::{GEOJSON, OPENAPI, link, rfc3339};
use super::params::{self, Params};
use super::view::View;
use crate::{ApiError, ApiResult, S, Snapshot, cached_get_as, job, json_response};

const VERSION: &str = "1.1.0";
const PROJECTION: &str = "https://stac-extensions.github.io/projection/v2.0.0/schema.json";
const WEB_MAPS: &str = "https://stac-extensions.github.io/web-map-links/v1.3.0/schema.json";
/// Items a page holds unless the request says, and at most.
const PAGE: usize = 10;
const MOST: usize = 10_000;

const CONFORMANCE: [&str; 8] = [
    "https://api.stacspec.org/v1.0.0/core",
    "https://api.stacspec.org/v1.0.0/collections",
    "https://api.stacspec.org/v1.0.0/ogcapi-features",
    "https://api.stacspec.org/v1.0.0/item-search",
    "https://api.stacspec.org/v1.0.0/item-search#query",
    "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/core",
    "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/geojson",
    "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/oas30",
];

/// The catalog's collections and items, without their URLs.
pub struct Index {
    /// The datasets, as the views of their arrays.
    datasets: Vec<Dataset>,
    items: Vec<Item>,
}

struct Dataset {
    id: String,
    views: Vec<Arc<View>>,
}

struct Item {
    id: String,
    /// The number of its dataset.
    dataset: usize,
    /// Its array, at the defaults.
    view: Arc<View>,
    /// Its row of the array's catalog.
    entry: usize,
    /// The parameters that choose it in a URL.
    query: Vec<(String, String)>,
    /// Its first time and last.
    times: [String; 2],
    seconds: [f64; 2],
    /// Its longitudes and latitudes.
    bbox: Option<[f64; 4]>,
}

/// Every GET under `/stac/`.
pub async fn handle(State(s): S, headers: HeaderMap, uri: Uri) -> ApiResult<Response> {
    let p = Params::parse(&uri)?;
    let path = params::segments(&uri, "/stac")?;
    let path: Vec<String> = path.into_iter().filter(|p| !p.is_empty()).collect();
    let base = doc::base_url(s.base.cfg.public_url.as_deref(), &headers);
    cached_get_as(s, headers, &format!("-s{}", env!("CARGO_PKG_VERSION")), move |s| {
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        let c = Catalog { s, index: s.stac()?, base };
        let answer = match &path[..] {
            [] => c.landing(),
            ["conformance"] => json!({"conformsTo": CONFORMANCE}),
            ["api"] => return Ok(doc::answer(OPENAPI, openapi(&s.browser.title(), &c.url("")).to_string())),
            ["collections"] => json!({
                "collections": (0..c.index.datasets.len()).map(|i| c.collection(i)).collect::<Vec<_>>(),
                "links": [c.root(), link("self", "application/json", "This document", c.url("collections"))],
            }),
            ["search"] => return c.search(&asked(&p)?, "search", None, false),
            // an id may itself hold a slash, which comes encoded or not
            ["collections", id @ .., "items"] if !id.is_empty() => {
                let d = c.find(id)?;
                return c.search(&asked(&p)?, &format!("collections/{}/items", encode(&c.index.datasets[d].id)), Some(d), false);
            }
            ["collections", id @ .., "items", item] if !id.is_empty() => {
                let d = c.find(id)?;
                let i = c.index.items.iter().find(|i| i.dataset == d && i.id == *item);
                return Ok(doc::answer(GEOJSON, c.item(i.ok_or_else(|| nothing(format!("no item {item:?}")))?).to_string()));
            }
            ["collections", id @ ..] => c.collection(c.find(id)?),
            _ => return Err(nothing("no such resource".into())),
        };
        Ok(json_response(&answer))
    })
    .await
}

/// `POST /stac/search`.
pub async fn post(State(s): S, headers: HeaderMap, body: Bytes) -> ApiResult<Response> {
    let asked: Value = serde_json::from_slice(&body).map_err(|e| ApiError::bad(format!("the body must be JSON: {e}")))?;
    let Value::Object(asked) = asked else { return Err(ApiError::bad("the body must be a JSON object")) };
    let base = doc::base_url(s.base.cfg.public_url.as_deref(), &headers);
    job(s.current(), move |s| Catalog { s, index: s.stac()?, base }.search(&asked, "search", None, true)).await
}

fn nothing(m: String) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found", m)
}

/// The members of a search's body that a query string gives.
fn asked(p: &Params) -> ApiResult<Map<String, Value>> {
    let mut out = Map::new();
    let list = |t: &str| -> Vec<String> { t.split(',').map(|x| x.trim().to_string()).collect() };
    let of_json = |k: &str, t: &str| serde_json::from_str::<Value>(t).map_err(|_| ApiError::bad(format!("{k} must be JSON")));
    for k in ["collections", "ids", "bbox", "datetime", "limit", "offset", "intersects", "query"] {
        let Some(t) = p.get(k) else { continue };
        let v = match k {
            "collections" | "ids" => json!(list(t)),
            "bbox" => list(t).iter().map(|x| of_json(k, x)).collect::<ApiResult<Vec<_>>>()?.into(),
            "datetime" => t.into(),
            _ => of_json(k, t)?,
        };
        out.insert(k.into(), v);
    }
    Ok(out)
}

impl Snapshot {
    /// The library's catalog, made when it's first asked for.
    fn stac(&self) -> ApiResult<Arc<Index>> {
        if let Some(i) = self.stac.get() {
            return Ok(i.clone());
        }
        let mut index = Index { datasets: vec![], items: vec![] };
        for views in self.layers()? {
            let n = index.datasets.len();
            let mut ids = HashSet::new();
            for v in &views {
                self.timed()?;
                match self.entries(v, n, &mut ids) {
                    Ok(items) => index.items.extend(items),
                    Err(e) => self.left_out(&v.name(), &e),
                }
            }
            index.datasets.push(Dataset { id: views[0].dataset.replace('/', ":"), views });
        }
        Ok(self.stac.get_or_init(|| Arc::new(index)).clone())
    }

    /// The items of an array. `ids` are those its dataset has already.
    fn entries(&self, v: &Arc<View>, dataset: usize, ids: &mut HashSet<String>) -> ApiResult<Vec<Item>> {
        let bbox = v.bounds(&Crs::lon_lat())?;
        let columns = columns(v);
        let texts: Vec<Vec<String>> =
            columns.iter().map(|c| (0..v.schema.catalog.rows).map(|e| text(&cell_json(c, e))).collect()).collect();
        let varying: Vec<usize> = (0..columns.len()).filter(|&i| texts[i].iter().any(|t| *t != texts[i][0])).collect();
        let time = v.selection.time.as_deref();
        let along = v.schema.axes.iter().find(|a| Some(a.name.as_str()) == time).map(|a| {
            let mut t: Vec<String> = (0..a.len()).filter_map(|i| rfc3339(&text(&cell_json(&a.values, i)))).collect();
            t.sort_unstable();
            t
        });
        let column = columns.iter().position(|c| Some(c.name.as_str()) == time);
        let updated = v.record["updated"].as_str().or(self.lib.data["updated"].as_str()).unwrap_or("1970-01-01T00:00:00Z");
        let mut out = vec![];
        for entry in 0..v.schema.catalog.rows {
            let mut id = varying.iter().fold(v.array.clone(), |id, &i| format!("{id}_{}", texts[i][entry]));
            // it's part of a URL, of lists, and of the names some programs give files
            id = id.replace(|c: char| c.is_control() || r#"/\,:*?"<>|"#.contains(c), "_");
            while !ids.insert(id.clone()) {
                id = format!("{id}_{entry}");
            }
            let times = match (&along, column) {
                (Some(t), _) => t.first().cloned().zip(t.last().cloned()),
                (_, Some(c)) => rfc3339(&texts[c][entry]).map(|t| (t.clone(), t)),
                _ => None,
            };
            let [a, b] = times.map_or_else(|| [updated.to_string(), updated.to_string()], |(a, b)| [a, b]);
            let seconds = [instant(&a), instant(&b)].map(|t| t.unwrap_or(f64::NAN));
            let query = varying.iter().map(|&i| (parameter(&columns[i].name), texts[i][entry].clone())).collect();
            out.push(Item { id, dataset, view: v.clone(), entry, query, times: [a, b], seconds, bbox });
        }
        Ok(out)
    }
}

/// The columns of an array's catalog that dimensions are of.
fn columns(v: &View) -> Vec<&Column> {
    v.schema.catalog.columns.iter().filter(|c| !matches!(c.ty, ColType::List(_))).collect()
}

/// The catalog as one request sees it.
struct Catalog<'a> {
    s: &'a Snapshot,
    index: Arc<Index>,
    /// The server's URL.
    base: String,
}

impl Catalog<'_> {
    fn url(&self, path: &str) -> String {
        format!("{}stac/{path}", self.base)
    }

    fn root(&self) -> Value {
        link("root", "application/json", &self.s.browser.title(), self.url(""))
    }

    fn collection_url(&self, d: usize) -> String {
        self.url(&format!("collections/{}", encode(&self.index.datasets[d].id)))
    }

    /// The number of the dataset whose collection's id is in a path.
    fn find(&self, id: &[&str]) -> ApiResult<usize> {
        let id = id.join(":").replace('/', ":");
        self.index.datasets.iter().position(|d| d.id == id).ok_or_else(|| nothing(format!("no collection {id:?}")))
    }

    fn landing(&self) -> Value {
        let title = self.s.browser.title();
        let mut links = vec![
            link("self", "application/json", "This document", self.url("")),
            self.root(),
            link("service-desc", OPENAPI, "The API's definition", self.url("api")),
            link("conformance", "application/json", "What the API conforms to", self.url("conformance")),
            link("data", "application/json", "The collections", self.url("collections")),
        ];
        for method in ["GET", "POST"] {
            let mut l = link("search", GEOJSON, "Search for items", self.url("search"));
            l["method"] = method.into();
            links.push(l);
        }
        for (i, d) in self.index.datasets.iter().enumerate() {
            links.push(link("child", "application/json", &d.views[0].dataset_title(), self.collection_url(i)));
        }
        json!({
            "type": "Catalog", "stac_version": VERSION, "id": "gulfo", "title": title,
            "description": format!("The datasets of {title}."),
            "conformsTo": CONFORMANCE, "links": links,
        })
    }

    fn collection(&self, i: usize) -> Value {
        let d = &self.index.datasets[i];
        let v = &d.views[0];
        let attrs = &v.record["attrs"];
        let items: Vec<&Item> = self.index.items.iter().filter(|x| x.dataset == i).collect();
        let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        for x in items.iter().filter_map(|x| x.bbox) {
            b = [b[0].min(x[0]), b[1].min(x[1]), b[2].max(x[2]), b[3].max(x[3])];
        }
        if b[0] > b[2] {
            b = [-180.0, -90.0, 180.0, 90.0];
        }
        // they're alike in form, so they sort as text
        let first = items.iter().map(|x| &x.times[0]).min();
        let last = items.iter().map(|x| &x.times[1]).max();
        let own = |k: &str| v.record[k].as_str().or(attrs[k].as_str());
        let license = own("license").filter(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b"-.+_".contains(&b)));
        let url = self.collection_url(i);
        let mut c = json!({
            "type": "Collection", "stac_version": VERSION, "stac_extensions": [],
            "id": d.id, "title": v.dataset_title(),
            "description": own("description").filter(|t| !t.is_empty()).map_or_else(|| v.dataset_title(), String::from),
            "license": license.unwrap_or("other"),
            "extent": {"spatial": {"bbox": [b]}, "temporal": {"interval": [[first, last]]}},
            "links": [
                link("self", "application/json", "This collection", url.clone()),
                self.root(),
                link("parent", "application/json", &self.s.browser.title(), self.url("")),
                link("items", GEOJSON, "The items", format!("{url}/items")),
            ],
        });
        let words = attrs["facets"].as_object().into_iter().flatten().filter(|(_, x)| !x.is_null());
        let mut keywords = vec![];
        for (k, x) in words {
            c[format!("gulfo:{k}")] = x.clone();
            keywords.push(text(x));
        }
        if !keywords.is_empty() {
            c["keywords"] = keywords.into();
        }
        let mut summaries = Map::new();
        for v in &d.views {
            for col in columns(v) {
                let list = summaries.entry(format!("gulfo:{}", col.name)).or_insert_with(|| json!([]));
                let list = list.as_array_mut().expect("a list");
                let mut had: BTreeSet<String> = list.iter().map(Value::to_string).collect();
                list.extend((0..v.schema.catalog.rows).map(|e| cell_json(col, e)).filter(|x| !x.is_null() && had.insert(x.to_string())));
            }
        }
        summaries.insert("gulfo:array".into(), d.views.iter().map(|v| v.array.as_str()).collect());
        summaries.retain(|_, x| x.as_array().is_some_and(|x| !x.is_empty()));
        c["summaries"] = summaries.into();
        let zarr: Vec<String> = v.dataset.split('/').map(encode).collect();
        c["assets"]["zarr"] = json!({
            "href": format!("{}zarr/{}", self.base, zarr.join("/")),
            "type": "application/vnd.zarr; version=3", "title": "All of its arrays, as Zarr", "roles": ["data"],
        });
        if let Some(href) = self.file(v) {
            c["assets"]["gulfo"] = json!({"href": href, "type": super::GULFO, "title": "The Gulfo file", "roles": ["data"]});
        }
        c
    }

    /// The URL of a dataset's own file, if the server gives it.
    fn file(&self, v: &View) -> Option<String> {
        if !self.s.base.cfg.files || v.record["kind"] != "file" {
            return None;
        }
        let (at, _) = self.s.lib.dataset_by_id(&v.dataset).ok()??;
        let root = self.s.lib.location.parent()?;
        let path = at.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
        Some(format!("{}{}", self.base, path.split('/').map(encode).collect::<Vec<_>>().join("/")))
    }

    fn properties(&self, i: &Item) -> Map<String, Value> {
        let v = &i.view;
        let mut p = Map::new();
        let names: Vec<&str> = i.query.iter().map(|(_, x)| x.as_str()).collect();
        let title = if names.is_empty() { v.title() } else { format!("{} ({})", v.title(), names.join(", ")) };
        p.insert("title".into(), title.into());
        let [a, b] = &i.times;
        if a == b {
            p.insert("datetime".into(), a.as_str().into());
        } else {
            p.insert("datetime".into(), Value::Null);
            p.insert("start_datetime".into(), a.as_str().into());
            p.insert("end_datetime".into(), b.as_str().into());
        }
        if let Some(t) = v.record["updated"].as_str() {
            p.insert("updated".into(), t.into());
        }
        if let Some(t) = v.description() {
            p.insert("description".into(), t.into());
        }
        match gulfo::grid::crs_json(v.schema.grid.crs()) {
            Ok(crs @ Value::Object(_)) => {
                p.insert("proj:code".into(), Value::Null);
                p.insert("proj:projjson".into(), crs);
            }
            Ok(crs) => _ = p.insert("proj:code".into(), crs),
            Err(_) => {}
        }
        if let Ok(Some(b)) = v.extent() {
            p.insert("proj:bbox".into(), json!(b));
        }
        if let Grid::Regular(g) = &*v.schema.grid {
            p.insert("proj:shape".into(), json!([g.shape.0, g.shape.1]));
            p.insert("proj:transform".into(), json!(g.transform));
        }
        for (k, x) in v.record["attrs"]["facets"].as_object().into_iter().flatten().filter(|(_, x)| !x.is_null()) {
            p.insert(format!("gulfo:{k}"), x.clone());
        }
        for c in columns(v) {
            p.insert(format!("gulfo:{}", c.name), cell_json(c, i.entry));
        }
        p.insert("gulfo:array".into(), v.array.as_str().into());
        p
    }

    fn item(&self, i: &Item) -> Value {
        let v = &i.view;
        let at = array_url(&self.base, &v.dataset, &v.array);
        let to = |path: &str, more: &[(&str, String)]| {
            let more = more.iter().map(|(k, x)| (k.to_string(), x.clone()));
            with_query(&format!("{at}{path}"), &i.query.iter().cloned().chain(more).collect::<Vec<_>>())
        };
        let most = self.s.base.cfg.max_download;
        let mut assets = json!({
            "thumbnail": {"href": to("map.png", &[]), "type": "image/png", "title": "A map", "roles": ["thumbnail", "overview"]},
            "legend": {"href": to("legend.png", &[]), "type": "image/png", "title": "The map's legend", "roles": ["metadata"]},
            "zarr": {
                "href": format!("{}zarr/{}", self.base, array_path(&v.dataset, &v.array).trim_end_matches('/')),
                "type": "application/vnd.zarr; version=3", "title": "All of the array, as Zarr", "roles": ["data"],
            },
        });
        let mut data = |key: &str, format: Format, title: String, more: &[(&str, String)]| {
            assets[key] = json!({
                "href": to(&format!("data.{}", format.extension()), more), "type": format.content_type(), "title": title, "roles": ["data"],
            });
        };
        let cells = |level: usize| v.schema.grid.spatial_shape(level).iter().product::<usize>();
        if v.cells().is_some() {
            // all of the times, if that's not too much for a file
            let time = v.schema.axes.iter().find(|a| Some(&a.name) == v.selection.time.as_ref());
            let time = time.filter(|a| cells(0).saturating_mul(a.len()) <= most).map(|a| (parameter(&a.name), "*".to_string()));
            let more: Vec<(&str, String)> = time.iter().map(|(k, x)| (k.as_str(), x.clone())).collect();
            if cells(0) <= most {
                data("csv", Format::Csv, "The values, as CSV".into(), &more);
                if cfg!(feature = "parquet") {
                    data("parquet", Format::Parquet, "The values, as Parquet".into(), &more);
                }
            }
        } else if let Some(level) = (0..=v.schema.levels).find(|&l| cells(l) <= most) {
            let title = if level == 0 { "The values, as GeoTIFF".into() } else { format!("The values of overview {level}, as GeoTIFF") };
            let more = if level == 0 { vec![] } else { vec![("overview", level.to_string())] };
            data("geotiff", Format::GeoTiff, title, &more);
            if let (1.., Grid::Regular(g)) = (level, &*v.schema.grid) {
                assets["geotiff"]["proj:shape"] = json!(g.spatial_shape(level));
                assets["geotiff"]["proj:transform"] = json!(g.level_transform(level));
            }
        }
        if let Some(u) = v.schema.attrs["units"].as_str().filter(|u| !u.is_empty()) {
            for k in ["geotiff", "csv", "parquet", "zarr"] {
                if assets[k].is_object() {
                    assets[k]["unit"] = u.into();
                }
            }
        }
        let collection = self.collection_url(i.dataset);
        let mut wms = link("wms", "image/png", "The map, as WMS", format!("{at}wms"));
        wms["wms:layers"] = json!([v.name()]);
        wms["wms:transparent"] = true.into();
        if !i.query.is_empty() {
            wms["wms:dimensions"] = i.query.iter().map(|(k, x)| (k.clone(), Value::from(x.as_str()))).collect::<Map<_, _>>().into();
        }
        let title = self.index.datasets[i.dataset].views[0].dataset_title();
        let mut d = json!({
            "type": "Feature", "stac_version": VERSION, "stac_extensions": [PROJECTION, WEB_MAPS],
            "id": i.id, "collection": self.index.datasets[i.dataset].id, "geometry": null,
            "properties": self.properties(i),
            "links": [
                link("self", GEOJSON, "This item", format!("{collection}/items/{}", encode(&i.id))),
                self.root(),
                link("parent", "application/json", &title, collection.clone()),
                link("collection", "application/json", &title, collection.clone()),
                link("xyz", "image/png", "The map's tiles", to(&format!("tiles/{WEB}/{{z}}/{{x}}/{{y}}.png"), &[])),
                link("tilejson", "application/json", "The map's tiles, as TileJSON", to("tilejson.json", &[])),
                wms,
            ],
            "assets": assets,
        });
        if let Some([x0, y0, x1, y1]) = i.bbox {
            d["bbox"] = json!([x0, y0, x1, y1]);
            d["geometry"] = json!({"type": "Polygon", "coordinates": [[[x0, y0], [x1, y0], [x1, y1], [x0, y1], [x0, y0]]]});
        }
        d
    }

    /// A page of the items (of one dataset) that `asked` describes. `path` is where it was
    /// asked for, and `body` whether in one.
    fn search(&self, asked: &Map<String, Value>, path: &str, of: Option<usize>, body: bool) -> ApiResult<Response> {
        let q = Search::parse(asked)?;
        let mut found = vec![];
        for (n, i) in self.index.items.iter().enumerate() {
            if n % 256 == 0 {
                self.s.timed()?;
            }
            let here = of.is_none_or(|d| d == i.dataset)
                && q.collections.as_ref().is_none_or(|c| c.contains(&self.index.datasets[i.dataset].id))
                && q.meets(i)
                && (q.query.is_empty() || matches(&q.query, &self.properties(i)));
            if here {
                found.push(i);
            }
        }
        let mut page = vec![];
        for i in found.iter().skip(q.offset).take(q.limit) {
            self.s.timed()?;
            page.push(self.item(i));
        }
        let to = |rel: &str, title: &str, offset: usize| {
            if body {
                let mut l = link(rel, GEOJSON, title, self.url(path));
                l["method"] = "POST".into();
                l["body"] = json!({"offset": offset});
                l["merge"] = true.into();
                return l;
            }
            let mut query: Vec<(String, String)> = vec![];
            for (k, x) in asked.iter().filter(|(k, _)| *k != "offset") {
                let list = |x: &Vec<Value>| x.iter().map(text).collect::<Vec<_>>().join(",");
                query.push((k.clone(), x.as_array().map_or_else(|| text(x), list)));
            }
            if offset > 0 {
                query.push(("offset".into(), offset.to_string()));
            }
            let mut l = link(rel, GEOJSON, title, with_query(&self.url(path), &query));
            l["method"] = "GET".into();
            l
        };
        let mut links = vec![self.root(), to("self", "This page", q.offset)];
        if let Some(d) = of {
            links.push(link("collection", "application/json", "The collection", self.collection_url(d)));
        }
        if q.offset + page.len() < found.len() && !page.is_empty() {
            links.push(to("next", "The next page", q.offset + q.limit));
        }
        if q.offset > 0 {
            links.push(to("prev", "The page before", q.offset.saturating_sub(q.limit)));
        }
        let d = json!({
            "type": "FeatureCollection", "numberMatched": found.len(), "numberReturned": page.len(), "features": page, "links": links,
        });
        Ok(doc::answer(GEOJSON, d.to_string()))
    }
}

struct Search {
    collections: Option<HashSet<String>>,
    ids: Option<HashSet<String>>,
    boxes: Option<Vec<[f64; 4]>>,
    shape: Option<Vec<Shape>>,
    times: Option<[f64; 2]>,
    query: Map<String, Value>,
    limit: usize,
    offset: usize,
}

impl Search {
    fn parse(asked: &Map<String, Value>) -> ApiResult<Search> {
        let get = |k: &str| asked.get(k).filter(|v| !v.is_null());
        let names = |k: &str| -> ApiResult<Option<HashSet<String>>> {
            let bad = || ApiError::bad(format!("{k} must be a list of ids"));
            let of = |v: &Value| v.as_array()?.iter().map(|x| x.as_str().map(String::from)).collect::<Option<HashSet<_>>>();
            get(k).map(|v| of(v).ok_or_else(bad)).transpose()
        };
        let whole = |k: &str, least: u64| -> ApiResult<Option<usize>> {
            let bad = || ApiError::bad(format!("{k} must be a whole number of at least {least}"));
            get(k).map(|v| v.as_u64().filter(|n| *n >= least).map(|n| n as usize).ok_or_else(bad)).transpose()
        };
        if get("bbox").is_some() && get("intersects").is_some() {
            return Err(ApiError::bad("give bbox or intersects, not both"));
        }
        let query = match get("query") {
            None => Map::new(),
            Some(Value::Object(q)) => q.clone(),
            Some(_) => return Err(ApiError::bad("query must be an object")),
        };
        for (k, ops) in &query {
            let ops = ops.as_object().ok_or_else(|| ApiError::bad(format!("query: {k} must be an object of operators")))?;
            for (op, x) in ops {
                let ok = match op.as_str() {
                    "eq" | "neq" | "lt" | "lte" | "gt" | "gte" => !x.is_array() && !x.is_object(),
                    "startsWith" | "endsWith" | "contains" => x.is_string(),
                    "in" => x.is_array(),
                    _ => return Err(ApiError::bad(format!("query: there's no operator {op:?}"))),
                };
                if !ok {
                    return Err(ApiError::bad(format!("query: {op} can't take {x}")));
                }
            }
        }
        Ok(Search {
            collections: names("collections")?,
            ids: names("ids")?,
            boxes: get("bbox").map(boxes).transpose()?,
            shape: get("intersects").map(shapes).transpose()?,
            times: get("datetime").map(interval).transpose()?,
            query,
            limit: whole("limit", 1)?.unwrap_or(PAGE).min(MOST),
            offset: whole("offset", 0)?.unwrap_or(0),
        })
    }

    fn meets(&self, i: &Item) -> bool {
        self.ids.as_ref().is_none_or(|x| x.contains(&i.id))
            && self.times.is_none_or(|[a, b]| i.seconds[0] <= b && a <= i.seconds[1])
            && self.boxes.as_ref().is_none_or(|bs| {
                let meets = |a: &[f64; 4], b: &[f64; 4]| a[0] <= b[2] && b[0] <= a[2] && a[1] <= b[3] && b[1] <= a[3];
                i.bbox.is_some_and(|b| bs.iter().any(|a| meets(a, &b)))
            })
            && self.shape.as_ref().is_none_or(|s| i.bbox.is_some_and(|b| s.iter().any(|s| s.meets(b))))
    }
}

/// `bbox` as boxes: two for one that crosses the antimeridian.
fn boxes(v: &Value) -> ApiResult<Vec<[f64; 4]>> {
    let n: Option<Vec<f64>> = v.as_array().and_then(|v| v.iter().map(Value::as_f64).collect());
    let [x0, y0, x1, y1] = match n.as_deref() {
        Some(&[a, b, c, d]) | Some(&[a, b, _, c, d, _]) => [a, b, c, d],
        _ => return Err(ApiError::bad("bbox must be 4 or 6 numbers")),
    };
    if y0 > y1 {
        return Err(ApiError::bad("bbox must be the southwest corner, then the northeast"));
    }
    Ok(if x0 > x1 { vec![[x0, y0, 180.0, y1], [-180.0, y0, x1, y1]] } else { vec![[x0, y0, x1, y1]] })
}

/// `datetime`: a time or a range of them, in seconds since 1970.
fn interval(v: &Value) -> ApiResult<[f64; 2]> {
    let bad = || ApiError::bad(format!("datetime must be an RFC 3339 time, such as 2030-01-01T00:00:00Z, or start/end, not {v}"));
    let parts: Vec<&str> = v.as_str().ok_or_else(bad)?.split('/').collect();
    let open = |t: &str| matches!(t, "" | "..");
    let r = match parts[..] {
        [t] => [t, t].map(instant),
        [a, b] if open(a) && open(b) => return Err(bad()),
        [a, b] => [if open(a) { Some(f64::NEG_INFINITY) } else { instant(a) }, if open(b) { Some(f64::INFINITY) } else { instant(b) }],
        _ => return Err(bad()),
    };
    match r {
        [Some(a), Some(b)] if a <= b => Ok([a, b]),
        _ => Err(bad()),
    }
}

/// Seconds since 1970 of an RFC 3339 time.
fn instant(t: &str) -> Option<f64> {
    let t = t.to_ascii_uppercase();
    let (date, time) = t.split_at_checked(10)?;
    let time = time.strip_prefix('T')?;
    let (clock, rest) = time.split_at_checked(8)?;
    let zone = rest.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let fraction = &rest[..rest.len() - zone.len()];
    let fraction: f64 = match fraction.strip_prefix('.') {
        None if fraction.is_empty() => 0.0,
        Some(d) if !d.is_empty() && !d.contains('.') => fraction.parse().ok()?,
        _ => return None,
    };
    let two = |s: &str| (s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse::<i64>().expect("digits"));
    let offset = if zone == "Z" {
        0
    } else {
        let sign = if zone.starts_with('+') { 1 } else { -1 };
        let (h, m) = zone.strip_prefix(['+', '-'])?.split_once(':')?;
        sign * (two(h).filter(|h| *h < 24)? * 3600 + two(m).filter(|m| *m < 60)? * 60)
    };
    let of = gulfo_browse::ranges::seconds(&format!("{date}T{clock}"))?;
    let year: i64 = date[..4].parse().ok()?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match &date[5..7] {
        "02" => 28 + i64::from(leap),
        "04" | "06" | "09" | "11" => 30,
        _ => 31,
    };
    let ok = (1..=days).contains(&two(&date[8..])?) && two(&clock[..2])? < 24 && two(&clock[3..5])? < 60 && two(&clock[6..])? <= 60;
    ok.then_some((of - offset) as f64 + fraction)
}

/// Whether an item's properties are as `query` says.
fn matches(query: &Map<String, Value>, p: &Map<String, Value>) -> bool {
    query.iter().all(|(k, ops)| {
        let k = k.strip_prefix("properties.").unwrap_or(k);
        // `scenario` for `gulfo:scenario`
        let has = p.get(k).or_else(|| p.get(&format!("gulfo:{k}"))).unwrap_or(&Value::Null);
        let same = |x: &Value| if let (Some(a), Some(b)) = (has.as_f64(), x.as_f64()) { a == b } else { has == x };
        let order = |x: &Value| match (has, x) {
            (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
            _ => has.as_f64()?.partial_cmp(&x.as_f64()?),
        };
        let both = |x: &Value, f: fn(&str, &str) -> bool| has.as_str().zip(x.as_str()).is_some_and(|(a, b)| f(a, b));
        ops.as_object().into_iter().flatten().all(|(op, x)| match op.as_str() {
            "eq" => same(x),
            "neq" => !same(x),
            "lt" => order(x).is_some_and(|o| o.is_lt()),
            "lte" => order(x).is_some_and(|o| o.is_le()),
            "gt" => order(x).is_some_and(|o| o.is_gt()),
            "gte" => order(x).is_some_and(|o| o.is_ge()),
            "startsWith" => both(x, |a, b| a.starts_with(b)),
            "endsWith" => both(x, |a, b| a.ends_with(b)),
            "contains" => both(x, |a, b| a.contains(b)),
            _ => x.as_array().is_some_and(|x| x.iter().any(same)),
        })
    })
}

/// A part of a geometry.
enum Shape {
    Point([f64; 2]),
    Line(Vec<[f64; 2]>),
    Polygon(Vec<Vec<[f64; 2]>>, Area),
}

impl Shape {
    fn meets(&self, b: [f64; 4]) -> bool {
        let line = |l: &[[f64; 2]]| l.windows(2).any(|w| crosses(w[0], w[1], b));
        match self {
            Shape::Point([x, y]) => b[0] <= *x && *x <= b[2] && b[1] <= *y && *y <= b[3],
            Shape::Line(l) => line(l),
            // where no side meets the box, it's all inside or all outside
            Shape::Polygon(rings, area) => rings.iter().any(|r| line(r)) || area.contains(b[0], b[1]),
        }
    }
}

/// Whether the line from `p` to `q` meets box `b` (Liang–Barsky).
fn crosses(p: [f64; 2], q: [f64; 2], b: [f64; 4]) -> bool {
    let (mut from, mut to) = (0.0f64, 1.0f64);
    for k in 0..2 {
        let d = q[k] - p[k];
        let (lo, hi) = (b[k] - p[k], b[k + 2] - p[k]);
        if d == 0.0 {
            if lo > 0.0 || hi < 0.0 {
                return false;
            }
            continue;
        }
        let (a, z) = if d > 0.0 { (lo / d, hi / d) } else { (hi / d, lo / d) };
        (from, to) = (from.max(a), to.min(z));
    }
    from <= to
}

/// The parts of a GeoJSON geometry.
fn shapes(g: &Value) -> ApiResult<Vec<Shape>> {
    let bad = |why: &str| ApiError::bad(format!("intersects must be a GeoJSON geometry: {why}"));
    let kind = g["type"].as_str().ok_or_else(|| bad("it has no type"))?;
    if kind == "GeometryCollection" {
        let list = g["geometries"].as_array().ok_or_else(|| bad("it has no geometries"))?;
        return Ok(list.iter().map(shapes).collect::<ApiResult<Vec<_>>>()?.into_iter().flatten().collect());
    }
    let point = |v: &Value| match v.as_array().map(Vec::as_slice) {
        Some([x, y] | [x, y, _]) => Some([x.as_f64()?, y.as_f64()?]),
        _ => None,
    };
    let at = &g["coordinates"];
    let line = |v: &Value, least: usize| -> ApiResult<Vec<[f64; 2]>> {
        let l: Option<Vec<[f64; 2]>> = v.as_array().and_then(|v| v.iter().map(point).collect());
        l.filter(|l| l.len() >= least).ok_or_else(|| bad("its coordinates are wrong"))
    };
    let list = |v: &Value| v.as_array().cloned().ok_or_else(|| bad("its coordinates are wrong"));
    let polygon = |v: &Value| -> ApiResult<Shape> {
        let rings = list(v)?.iter().map(|r| line(r, 4)).collect::<ApiResult<Vec<_>>>()?;
        if rings.iter().any(|r| r.first() != r.last()) {
            return Err(bad("a polygon's rings must end where they start"));
        }
        let area = Area::new(&rings).ok_or_else(|| bad("the polygon has no area"))?;
        Ok(Shape::Polygon(rings, area))
    };
    match kind {
        "Point" => Ok(vec![Shape::Point(point(at).ok_or_else(|| bad("its coordinates are wrong"))?)]),
        "MultiPoint" => Ok(line(at, 0)?.into_iter().map(Shape::Point).collect()),
        "LineString" => Ok(vec![Shape::Line(line(at, 2)?)]),
        "MultiLineString" => list(at)?.iter().map(|l| line(l, 2).map(Shape::Line)).collect(),
        "Polygon" => Ok(vec![polygon(at)?]),
        "MultiPolygon" => list(at)?.iter().map(polygon).collect(),
        _ => Err(bad(&format!("there's no type {kind:?}"))),
    }
}

fn openapi(title: &str, root: &str) -> Value {
    let query = |name: &str, about: &str, schema: Value| json!({"name": name, "in": "query", "description": about, "required": false, "schema": schema, "style": "form", "explode": false});
    let path = |name: &str| json!({"name": name, "in": "path", "required": true, "schema": {"type": "string"}});
    let answers = |kind: &str| {
        json!({
            "200": {"description": "OK", "content": {kind: {"schema": {"type": "object"}}}},
            "400": {"description": "A parameter is wrong"}, "404": {"description": "There's no such resource"},
        })
    };
    let get = |about: &str, parameters: Vec<Value>, kind: &str| json!({"get": {"summary": about, "parameters": parameters, "responses": answers(kind)}});
    let names = json!({"type": "array", "items": {"type": "string"}});
    let members = [
        ("limit", "Items on a page", json!({"type": "integer", "minimum": 1, "maximum": MOST, "default": PAGE})),
        ("offset", "Items before the page", json!({"type": "integer", "minimum": 0, "default": 0})),
        ("bbox", "Only items that meet the box", json!({"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 6})),
        ("datetime", "Only items of the time or start/end", json!({"type": "string"})),
        ("ids", "Only items with one of the ids", names.clone()),
        ("query", "Only items whose properties are as it says", json!({"type": "object"})),
        ("intersects", "Only items that meet the GeoJSON geometry", json!({"type": "object"})),
        ("collections", "Only items of the collections", names),
    ];
    let all: Vec<Value> = members.iter().map(|(n, about, schema)| query(n, about, schema.clone())).collect();
    let mut search = get("Search for items", all.clone(), GEOJSON);
    let body: Map<String, Value> = members.iter().map(|(n, _, schema)| (n.to_string(), schema.clone())).collect();
    search["post"] = json!({
        "summary": "Search for items",
        "requestBody": {"content": {"application/json": {"schema": {"type": "object", "properties": body}}}},
        "responses": answers(GEOJSON),
    });
    let mut items = vec![path("collectionId")];
    items.extend_from_slice(&all[..all.len() - 1]);
    json!({
        "openapi": "3.0.3",
        "info": {"title": title, "version": env!("CARGO_PKG_VERSION")},
        "servers": [{"url": root.trim_end_matches('/')}],
        "paths": {
            "/": get("The catalog", vec![], "application/json"),
            "/conformance": get("What the API conforms to", vec![], "application/json"),
            "/search": search,
            "/collections": get("The collections", vec![], "application/json"),
            "/collections/{collectionId}": get("A collection", vec![path("collectionId")], "application/json"),
            "/collections/{collectionId}/items": get("Its items", items, GEOJSON),
            "/collections/{collectionId}/items/{featureId}": get("An item", vec![path("collectionId"), path("featureId")], GEOJSON),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(instant("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(instant("1970-01-01t01:00:00.25+01:00"), Some(0.25));
        assert_eq!(instant("2024-02-29T00:00:00-00:30"), Some(1_709_164_800.0 + 1800.0));
        for t in [
            "1985-04-12",
            "2023-02-29T00:00:00Z",
            "1937-01-01T12:00:27.87+0100",
            "37-01-01T12:00:27.87Z",
            "1985-12-12T23:20:50.52",
            "21985-12-12T23:20:50.52Z",
            "1985-13-12T23:20:50.52Z",
            "1985-12-01T25:20:50Z",
            "1985-12-01T00:60:50Z",
            "1985-12-01T00:06:61Z",
            "1985-04-12T23:20:50.Z",
            "1985-04-12T23:20:50,5Z",
            "é985-04-12T23:20:50Z",
            "",
        ] {
            assert_eq!(instant(t), None, "{t}");
        }
        let of = |t: &str| interval(&t.into()).ok();
        assert_eq!(of("1970-01-01T00:00:00Z/.."), Some([0.0, f64::INFINITY]));
        assert_eq!(of("/1970-01-01T00:00:00Z"), Some([f64::NEG_INFINITY, 0.0]));
        for t in ["../..", "/", "1970-01-02T00:00:00Z/1970-01-01T00:00:00Z", "1970-01-01T00:00:00Z/a/b"] {
            assert_eq!(of(t), None, "{t}");
        }
    }

    #[test]
    fn geometries() {
        let meets = |g: Value, b: [f64; 4]| shapes(&g).unwrap().iter().any(|s| s.meets(b));
        let b = [0.0, 0.0, 2.0, 1.0];
        assert!(meets(json!({"type": "Point", "coordinates": [2, 1]}), b) && !meets(json!({"type": "Point", "coordinates": [3, 1]}), b));
        // past a corner, and through without an end inside
        assert!(!meets(json!({"type": "LineString", "coordinates": [[-1, 0.5], [0.5, 2.1]]}), b));
        assert!(meets(json!({"type": "LineString", "coordinates": [[-1, 0.5], [3, 0.6]]}), b));
        let ring = |x: f64, s: f64| json!([[x, x], [x + s, x], [x + s, x + s], [x, x + s], [x, x]]);
        assert!(meets(json!({"type": "Polygon", "coordinates": [ring(-5.0, 20.0)]}), b));
        // in its hole
        assert!(!meets(json!({"type": "Polygon", "coordinates": [ring(-5.0, 20.0), ring(-1.0, 9.0)]}), b));
        assert!(meets(json!({"type": "GeometryCollection", "geometries": [{"type": "MultiPoint", "coordinates": [[9, 9], [1, 1]]}]}), b));
        for g in [
            json!({"type": "Point"}),
            json!({"type": "Circle", "coordinates": [1, 2]}),
            json!({"type": "Polygon", "coordinates": [[[0, 0], [1, 1], [0, 0]]]}),
            json!({"type": "Polygon", "coordinates": [[[0, 0], [1, 0], [1, 1], [0, 1]]]}),
            json!([1]),
        ] {
            assert!(shapes(&g).is_err(), "{g}");
        }
    }

    #[test]
    fn queries() {
        let p = json!({"gulfo:run": 10, "title": "Water depth", "gulfo:none": null});
        let is = |q: Value| matches(q.as_object().unwrap(), p.as_object().unwrap());
        assert!(is(json!({"gulfo:run": {"eq": 10.0, "gte": 10, "lt": 11}, "title": {"startsWith": "Water", "contains": "de"}})));
        assert!(is(json!({"run": {"in": [9, 10]}, "properties.title": {"neq": "x", "endsWith": "depth"}})));
        assert!(!is(json!({"run": {"gt": 9, "lt": 10}})) && !is(json!({"run": {"eq": "10"}})) && !is(json!({"gone": {"lt": 5}})));
    }
}
