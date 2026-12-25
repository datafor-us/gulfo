//! Maps for any GIS or web map (SERVER.md §8): images of an array, drawn by the server at a
//! choice of its dimensions given in the URL, and downloads of its values.
//!
//! A URL's path names a dataset (library ids may hold `/`), an array and a service, and its
//! query the choice, alike for every service.

mod blocks;
mod cache;
mod doc;
mod download;
mod draw;
mod features;
mod files;
mod geotiff;
mod grids;
mod legend;
pub mod ogc;
mod parallel;
mod params;
#[cfg(feature = "parquet")]
mod parquet;
mod rows;
pub mod stac;
mod subset;
mod tiles;
mod vector;
mod view;
mod wms;
pub mod zarr;

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use gulfo_render::{Crs, Frame};

pub use cache::Cache;
pub use doc::base_url;
use download::{Format, Sending};
pub use download::{GULFO, PARQUET};
use draw::{Look, MAX_SIDE};
pub use files::Store;
use params::Params;
use view::View;

use crate::{ApiError, ApiResult, S, Snapshot, cached_get_as, json_response};

/// What answers under `/ows/` depend on besides the files.
const TAG: &str = concat!("-m", env!("CARGO_PKG_VERSION"));

pub type Views = std::sync::Mutex<std::collections::HashMap<String, Arc<View>>>;

/// What a URL under `/ows/` asks for.
#[derive(Debug, PartialEq)]
enum Service {
    Map,
    TileJson,
    /// A zoom level, column and row.
    Tile([u32; 3]),
    VectorTile([u32; 3]),
    Style,
    Legend,
    LegendJson,
    /// Of the grid with a fingerprint, for any array on it.
    GridTile(String, [u32; 3]),
    GridTileJson(String),
    Wms,
    Data(Format),
}

/// The dataset and array that a path names (None for a service of the whole library), and
/// the service.
fn route(segments: &[String]) -> Option<(Option<(String, String)>, Service)> {
    let s: Vec<&str> = segments.iter().map(String::as_str).collect();
    // fingerprints have a colon, which tells these from a dataset called `grids`
    if let ["grids", fp, rest @ ..] = &s[..]
        && fp.contains(':')
    {
        match rest {
            ["tilejson.json"] => return Some((None, Service::GridTileJson(fp.to_string()))),
            ["tiles", tiles::WEB, z, x, y] => {
                let at = [z.parse().ok()?, x.parse().ok()?, y.strip_suffix(".mvt")?.parse().ok()?];
                return Some((None, Service::GridTile(fp.to_string(), at)));
            }
            _ => {}
        }
    }
    let (head, service) = match &s[..] {
        [head @ .., "map.png"] => (head, Service::Map),
        [head @ .., "tilejson.json"] => (head, Service::TileJson),
        [head @ .., "tiles", tiles::WEB, z, x, y] => {
            let (y, kind) = y.rsplit_once('.')?;
            let at = [z.parse().ok()?, x.parse().ok()?, y.parse().ok()?];
            let service = match kind {
                "png" => Service::Tile(at),
                "mvt" => Service::VectorTile(at),
                _ => return None,
            };
            (head, service)
        }
        [head @ .., "style.json"] => (head, Service::Style),
        [head @ .., "legend.png"] => (head, Service::Legend),
        [head @ .., "legend.json"] => (head, Service::LegendJson),
        [head @ .., "wms"] => (head, Service::Wms),
        [head @ .., file] if Format::of(file).is_some() => (head, Service::Data(Format::of(file)?)),
        _ => return None,
    };
    if head.is_empty() {
        return (service == Service::Wms).then_some((None, service));
    }
    let (array, dataset) = head.split_last()?;
    (!dataset.is_empty()).then(|| (Some((dataset.join("/"), array.to_string())), service))
}

/// Everything under `/ows/`.
pub async fn handle(State(s): S, method: Method, headers: HeaderMap, uri: Uri) -> ApiResult<Response> {
    let params = Params::parse(&uri)?;
    let segments = params::segments(&uri, "/ows/")?;
    let (at, service) = route(&segments).ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found", "no such service"))?;
    let base = doc::base_url(s.base.cfg.public_url.as_deref(), &headers);
    let sending = Sending::new(&method, &headers);
    cached_get_as(s, headers, TAG, move |s| {
        let at = at.as_ref().map(|(d, a)| (d.as_str(), a.as_str()));
        let view = || at.map(|(d, a)| s.view(d, a, &params)).expect("a service of an array");
        let look = |v: &View| Look::new(v, params.get("style").or_else(|| params.get("styles")).unwrap_or_default(), &params);
        match &service {
            Service::Map => {
                let v = view()?;
                map_png(s, &v, look(&v)?, &params)
            }
            Service::Tile(at) => {
                let v = view()?;
                s.tile(&v, look(&v)?, *at)
            }
            Service::VectorTile(at) => s.vector_tile(&view()?, *at, params.flag("series")),
            Service::TileJson => {
                let v = view()?;
                let l = look(&v)?;
                let mvt = params.get("format").is_some_and(|f| f.eq_ignore_ascii_case("mvt"));
                let d = if mvt { s.vector_tilejson(&v, &l, params.flag("series"), &base) } else { s.tilejson(&v, &l, &base) };
                Ok(json_response(&d?))
            }
            Service::Style => {
                let v = view()?;
                Ok(json_response(&s.style_json(&v, &look(&v)?, &base)?))
            }
            Service::Legend => {
                let v = view()?;
                let mut l = look(&v)?;
                // its text is dark
                if params.get("transparent").is_none() {
                    l.background.get_or_insert([255; 3]);
                }
                Ok(doc::answer("image/png", s.legend(&v, &l)?))
            }
            Service::LegendJson => {
                let v = view()?;
                Ok(json_response(&s.legend_json(&v, &look(&v)?)?))
            }
            Service::GridTile(fp, at) => s.grid_tile(fp, *at),
            Service::GridTileJson(fp) => Ok(json_response(&s.grid_tilejson(fp, &base)?)),
            Service::Wms => Ok(s.wms(at, &params, &base)),
            Service::Data(f) => s.download(view()?, *f, &params, &sending),
        }
    })
    .await
}

fn map_png(s: &Snapshot, v: &Arc<View>, look: Look, p: &Params) -> ApiResult<Response> {
    let crs = p.get("crs").or_else(|| p.get("srs")).map_or_else(|| v.crs.clone(), Crs::parse);
    draw::transform(&crs, &v.crs)?;
    let bbox = match p.numbers::<4>("bbox")? {
        Some(b) => b,
        None => v.bounds(&crs)?.ok_or_else(|| ApiError::bad("the array has no extent in this CRS: give bbox"))?,
    };
    let f = frame(bbox, p.number("width")?, p.number("height")?)?;
    Ok(doc::answer("image/png", s.map(&[(v.clone(), look)], &crs, &f)?))
}

/// An image over `bbox` (`[xmin, ymin, xmax, ymax]`), with square pixels where its width or
/// height isn't given, and 512 of them across its longer side where neither is.
fn frame(bbox: [f64; 4], width: Option<usize>, height: Option<usize>) -> ApiResult<Frame> {
    let (w, h) = (bbox[2] - bbox[0], bbox[3] - bbox[1]);
    if !(w > 0.0 && h > 0.0) {
        return Err(ApiError::bad("bbox must be xmin,ymin,xmax,ymax, with an area"));
    }
    let side = |x: f64| (x.round() as usize).clamp(1, MAX_SIDE);
    let (width, height) = match (width, height) {
        (Some(a), Some(b)) => (a, b),
        (Some(a), None) => (a, side(a as f64 * h / w)),
        (None, Some(b)) => (side(b as f64 * w / h), b),
        (None, None) => (side(512.0 * (w / h).min(1.0)), side(512.0 * (h / w).min(1.0))),
    };
    if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
        return Err(ApiError::bad(format!("an image has 1 to {MAX_SIDE} pixels a side")));
    }
    Ok(Frame { bbox, width, height })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes() {
        let of = |p: &str| route(&p.split('/').map(String::from).collect::<Vec<_>>());
        let at = |d: &str, a: &str| Some((d.to_string(), a.to_string()));
        assert_eq!(of("a/b/v/map.png"), Some((at("a/b", "v"), Service::Map)));
        assert_eq!(of("a/v/tiles/WebMercatorQuad/3/2/1.png"), Some((at("a", "v"), Service::Tile([3, 2, 1]))));
        assert_eq!(of("a/v/tiles/WebMercatorQuad/3/2/1.mvt"), Some((at("a", "v"), Service::VectorTile([3, 2, 1]))));
        assert_eq!(of("a/v/data.tif"), Some((at("a", "v"), Service::Data(Format::GeoTiff))));
        let fp = "gulfo1-sha256:0a";
        assert_eq!(of(&format!("grids/{fp}/tiles/WebMercatorQuad/3/2/1.mvt")), Some((None, Service::GridTile(fp.into(), [3, 2, 1]))));
        assert_eq!(of("grids/v/tiles/WebMercatorQuad/3/2/1.mvt"), Some((at("grids", "v"), Service::VectorTile([3, 2, 1]))));
        assert_eq!(of("wms"), Some((None, Service::Wms)));
        assert_eq!(of("a/v/wms"), Some((at("a", "v"), Service::Wms)));
        for p in [
            "",
            "legend.png",
            "grids/a:b/tiles/WebMercatorQuad/3/2/1.png",
            "v/wms",
            "map.png",
            "v/map.png",
            "v/data.csv",
            "a/v/data.xls",
            "a/v/tiles/WebMercatorQuad/3/2/1.jpg",
            "a/v/tiles/WebMercatorQuad/3/-2/1.png",
            "a/v/tiles/w/3/2/1.png",
        ] {
            assert!(of(p).is_none(), "{p}");
        }
    }
}
