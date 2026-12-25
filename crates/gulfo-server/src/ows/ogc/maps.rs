//! Maps (OGC 20-058) and tiles (OGC 20-057) of collections.

use std::sync::Arc;

use axum::http::HeaderValue;
use axum::response::Response;
use gulfo::Grid;
use gulfo_render::{Crs, Transform};
use serde_json::{Value, json};

use super::{Request, link, one_box, rfc3339, uri_of};
use crate::ows::draw::transform;
use crate::ows::tiles::{DEEPEST, HALF, WEB};
use crate::ows::view::View;
use crate::ows::{doc, frame, vector};
use crate::{ApiError, ApiResult, Snapshot};

pub const SCHEMES: &str = "http://www.opengis.net/def/rel/ogc/1.0/tiling-schemes";
const SCHEME: &str = "http://www.opengis.net/def/rel/ogc/1.0/tiling-scheme";
const MATRIX_SET: &str = "http://www.opengis.net/def/tilematrixset/OGC/1.0/WebMercatorQuad";
const MERCATOR: &str = "http://www.opengis.net/def/crs/EPSG/0/3857";

/// The zoom level, column and row of a tile whose path gives its level, row and column.
pub fn place(z: &str, row: &str, col: &str) -> Option<[u32; 3]> {
    Some([z.parse().ok()?, col.parse().ok()?, row.parse().ok()?])
}

/// The id in the path of tiles, and whether they are tiles of a map.
pub fn of_map<'a, 'b>(path: &'a [&'b str]) -> (&'a [&'b str], bool) {
    match path {
        [id @ .., "map"] if !id.is_empty() => (id, true),
        _ => (path, false),
    }
}

pub fn matrix_sets(q: &Request) -> Value {
    let url = q.with(&format!("{}tileMatrixSets/{WEB}", q.root), None, &[]);
    let one = json!({
        "id": WEB, "title": "Google Maps Compatible for the World", "uri": MATRIX_SET, "crs": MERCATOR,
        "links": [link("self", "application/json", "The tile matrix set", url)],
    });
    json!({"tileMatrixSets": [one]})
}

/// WebMercatorQuad, as OGC 17-083r4 writes it.
pub fn matrix_set() -> Value {
    // a pixel of a screen is 0.28 mm
    let cell = |z: usize| 2.0 * HALF / 256.0 / (1u64 << z) as f64;
    let matrices: Vec<Value> = (0..=DEEPEST)
        .map(|z| {
            json!({
                "id": z.to_string(), "scaleDenominator": cell(z) / 0.00028, "cellSize": cell(z),
                "pointOfOrigin": [-HALF, HALF], "tileWidth": 256, "tileHeight": 256,
                "matrixWidth": 1u64 << z, "matrixHeight": 1u64 << z,
            })
        })
        .collect();
    json!({
        "id": WEB, "title": "Google Maps Compatible for the World", "uri": MATRIX_SET, "crs": MERCATOR,
        "orderedAxes": ["X", "Y"],
        "wellKnownScaleSet": "http://www.opengis.net/def/wkss/OGC/1.0/GoogleMapsCompatible",
        "tileMatrices": matrices,
    })
}

/// A collection's links to its maps and tiles.
pub fn links(v: &View, q: &Request) -> Vec<Value> {
    let url = q.collection(v);
    let to = |path: &str| q.with(&format!("{url}/{path}"), Some(v), &[]);
    let mut out = vec![
        link("https://www.opengis.net/def/rel/ogc/1.0/map", "image/png", "The map", to("map")),
        link("http://www.opengis.net/def/rel/ogc/1.0/tilesets-map", "application/json", "Tiles of the map", to("map/tiles")),
    ];
    if v.cells().is_some() {
        out.push(link(
            "http://www.opengis.net/def/rel/ogc/1.0/tilesets-vector",
            "application/json",
            "Vector tiles of the cells",
            to("tiles"),
        ));
    }
    out
}

impl Snapshot {
    pub(super) fn collection_map(&self, v: &Arc<View>, q: &Request) -> ApiResult<Response> {
        let p = &q.params;
        let crs = if p.get("crs").is_some() { super::asked_crs(p, "crs")? } else { v.crs.clone() };
        transform(&crs, &v.crs)?;
        let none = || ApiError::bad("the map has no extent in this CRS: give bbox");
        let b = match one_box(p, super::asked_crs(p, "bbox-crs")?)? {
            Some((b, from)) => transform(&from, &crs)?.bbox(b).ok_or_else(none)?,
            None => v.bounds(&crs)?.ok_or_else(none)?,
        };
        let f = frame(b, p.number("width")?, p.number("height")?)?;
        let mut r = doc::answer("image/png", self.map(&[(v.clone(), q.look(v)?)], &crs, &f)?);
        let [x0, y0, x1, y1] = f.bbox;
        let corners = if crs.north_first() { [y0, x0, y1, x1] } else { [x0, y0, x1, y1] };
        let time = v.selection.time.as_ref().and_then(|t| v.selection.dims.selection.get(t));
        let time = time.and_then(|t| rfc3339(&gulfo_browse::selection::text(t)));
        let heads = [
            ("content-crs", uri_of(&crs).map(|u| format!("<{u}>"))),
            ("content-bbox", Some(corners.map(|x| x.to_string()).join(","))),
            ("content-datetime", time),
        ];
        for (name, value) in heads {
            if let Some(h) = value.and_then(|t| HeaderValue::from_str(&t).ok()) {
                r.headers_mut().insert(name, h);
            }
        }
        Ok(r)
    }

    /// The tilesets of the map, or of the cells.
    pub(super) fn tilesets(&self, v: &Arc<View>, map: bool, q: &Request) -> ApiResult<Value> {
        let own = self.tileset(v, map, q)?;
        let mut short = json!({"links": own["links"].as_array().expect("a list")[..2]});
        for k in ["title", "dataType", "crs", "tileMatrixSetURI"] {
            short[k] = own[k].clone();
        }
        let url = q.with(&format!("{}/{}tiles", q.collection(v), if map { "map/" } else { "" }), Some(v), &[]);
        Ok(json!({"links": [link("self", "application/json", "This document", url)], "tilesets": [short]}))
    }

    pub(super) fn tileset(&self, v: &Arc<View>, map: bool, q: &Request) -> ApiResult<Value> {
        let web = Crs::web_mercator();
        let to_web = transform(&v.crs, &web)?;
        let (kind, deepest) = if map {
            ("image/png", self.deepest(v)?)
        } else {
            crate::ows::features::irregular(v)?;
            (vector::TYPE, self.vector_deepest(v)?)
        };
        let look = q.look(v)?.given();
        let mut given: Vec<(&str, String)> = vec![];
        if map {
            given.extend(look.iter().map(|(k, x)| (k.as_ref(), x.clone())));
        } else if q.params.flag("series") {
            given.push(("series", "true".into()));
        }
        let url = format!("{}/{}tiles/{WEB}", q.collection(v), if map { "map/" } else { "" });
        let mut item = link("item", kind, "The tiles", q.with(&format!("{url}/{{tileMatrix}}/{{tileRow}}/{{tileCol}}"), Some(v), &given));
        item["templated"] = true.into();
        let mut d = json!({
            "title": v.title(),
            "dataType": if map { "map" } else { "vector" },
            "crs": MERCATOR,
            "tileMatrixSetURI": MATRIX_SET,
            "links": [
                link("self", "application/json", "This document", q.with(&url, Some(v), &given)),
                link(SCHEME, "application/json", "The tile matrix set", format!("{}tileMatrixSets/{WEB}", q.root)),
                item,
            ],
        });
        if let Some(b) = v.extent()?.and_then(|b| to_web.bbox(b)) {
            d["tileMatrixSetLimits"] = (0..=deepest).map(|z| limits(z, b)).collect();
        }
        if let Some(b) = v.bounds(&Crs::lon_lat())? {
            d["boundingBox"] = json!({"lowerLeft": [b[0], b[1]], "upperRight": [b[2], b[3]], "crs": super::CRS84});
        }
        if !map {
            d["layers"] = json!([{"id": v.array, "title": v.array_title(), "dataType": "vector", "geometryDimension": 2}]);
        }
        Ok(d)
    }
}

/// The tiles of a zoom level that box `b` meets.
fn limits(z: usize, b: [f64; 4]) -> Value {
    let n = (1u64 << z) as f64;
    let at = |x: f64| ((x + HALF) / (2.0 * HALF) * n).floor().clamp(0.0, n - 1.0) as u64;
    json!({
        "tileMatrix": z.to_string(),
        "minTileRow": at(-b[3]), "maxTileRow": at(-b[1]),
        "minTileCol": at(b[0]), "maxTileCol": at(b[2]),
    })
}

/// A way from a grid's CRS to one asked for, and back.
pub fn both(v: &View, crs: &Crs) -> ApiResult<(Transform, Transform)> {
    Ok((transform(&v.crs, crs)?, transform(crs, &v.crs)?))
}

/// Whether an array's grid has rows and columns along its CRS's axes.
pub fn upright(v: &View) -> bool {
    matches!(&*v.schema.grid, Grid::Regular(g) if g.transform[1] == 0.0 && g.transform[3] == 0.0)
}
