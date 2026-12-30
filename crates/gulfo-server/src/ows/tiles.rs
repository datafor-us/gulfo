//! Web Mercator tiles (OGC's WebMercatorQuad), and TileJSON to describe them.

use std::f64::consts::PI;
use std::sync::Arc;

use axum::response::Response;
use gulfo::Grid;
use gulfo_browse::urls::{self, with_query};
use gulfo_render::{Crs, Frame, Transform};
use serde_json::{Value, json};

use super::doc;
use super::draw::Look;
use super::view::View;
use crate::{ApiError, ApiResult, Snapshot};

/// Pixels across and down a tile.
const SIZE: usize = 256;
pub use gulfo_browse::urls::WEB;
/// Zoom levels end here, where a tile is about 2 m wide.
pub const DEEPEST: usize = 24;
/// Levels past the one that shows a regular grid's cells a pixel each.
const CLOSER: usize = 2;
/// Polygons are worth drawing to this level at least, about 0.3 m a pixel: their outlines
/// are finer than their sizes tell.
const OUTLINES: usize = 19;
/// Half the width of the world.
pub const HALF: f64 = PI * 6_378_137.0;

/// The extent of a tile.
pub fn tile(z: u32, x: u32, y: u32) -> ApiResult<Frame> {
    if z as usize > DEEPEST {
        return Err(ApiError::bad(format!("there are zoom levels 0 to {DEEPEST}")));
    }
    let n = 1u32 << z;
    if x >= n || y >= n {
        return Err(ApiError::bad(format!("level {z} has {n} × {n} tiles")));
    }
    let side = 2.0 * HALF / f64::from(n);
    // from the same products as its neighbours, so that edges meet
    let at = |i: u32| f64::from(i) * side;
    Ok(Frame { bbox: [at(x) - HALF, HALF - at(y + 1), at(x + 1) - HALF, HALF - at(y)], width: SIZE, height: SIZE })
}

impl Snapshot {
    /// A PNG of the tile at a zoom level, column and row.
    pub(super) fn tile(&self, v: &Arc<View>, look: Look, [z, x, y]: [u32; 3]) -> ApiResult<Response> {
        let (f, web) = (tile(z, x, y)?, Crs::web_mercator());
        super::draw::transform(&web, &v.crs)?;
        Ok(doc::answer("image/png", self.map(&[(v.clone(), look)], &web, &f)?))
    }

    /// The deepest useful zoom level: past it, clients enlarge its tiles.
    pub(super) fn deepest(&self, v: &View) -> ApiResult<usize> {
        let web = Crs::web_mercator();
        let size = self.cell_sizes(v)?.first().copied().unwrap_or(0.0);
        let (Some(b), Some(t)) = (v.extent()?, Transform::new(&v.crs, &web)) else { return Ok(0) };
        let f = Frame { bbox: [0.0, 0.0, size, size], width: 1, height: 1 };
        let px = f.pixel_at(&t, [(b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0]).filter(|p| *p > 0.0 && p.is_finite());
        let least = if matches!(&*v.schema.grid, Grid::Regular(_)) { 0 } else { OUTLINES };
        let zoom = px.map_or(DEEPEST as f64, |px| (2.0 * HALF / SIZE as f64 / px).log2().ceil() + CLOSER as f64);
        Ok(zoom.clamp(least as f64, DEEPEST as f64) as usize)
    }

    /// TileJSON 3.0 of the array's Web Mercator tiles.
    pub(super) fn tilejson(&self, v: &Arc<View>, look: &Look, base: &str) -> ApiResult<Value> {
        super::draw::transform(&v.crs, &Crs::web_mercator())?;
        let mut q = v.given.clone();
        q.extend(look.given());
        let url = urls::array_url(base, &v.dataset, &v.array);
        let mut d = json!({
            "tilejson": "3.0.0",
            "name": v.title(),
            "scheme": "xyz",
            "tiles": [with_query(&format!("{url}tiles/{WEB}/{{z}}/{{x}}/{{y}}.png"), &q)],
            "minzoom": 0,
            "maxzoom": self.deepest(v)?,
        });
        d["legend"] = format!("<img src=\"{}\" alt=\"\">", doc::esc(&v.legend_url(look, base))).into();
        if let Some(t) = v.description() {
            d["description"] = t.into();
        }
        let credits: Vec<String> = v
            .attribution()
            .iter()
            .map(|a| match &a.url {
                Some(u) => format!("<a href=\"{}\">{}</a>", doc::esc(u), doc::esc(&a.text)),
                None => doc::esc(&a.text),
            })
            .collect();
        if !credits.is_empty() {
            d["attribution"] = credits.join(", ").into();
        }
        if let Some(b) = v.bounds(&Crs::lon_lat())? {
            // web maps end at the latitudes that make Web Mercator square
            let lat = |y: f64| y.clamp(-85.05112877980659, 85.05112877980659);
            d["bounds"] = json!([b[0].max(-180.0), lat(b[1]), b[2].min(180.0), lat(b[3])]);
        }
        Ok(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles() {
        assert_eq!(tile(0, 0, 0).unwrap().bbox, [-HALF, -HALF, HALF, HALF]);
        // tiles meet exactly
        let (a, b) = (tile(12, 1000, 1700).unwrap(), tile(12, 1001, 1701).unwrap());
        assert_eq!((a.bbox[2], a.bbox[1]), (b.bbox[0], b.bbox[3]));
        assert!(tile(24, 0, 0).is_ok() && tile(25, 0, 0).is_err() && tile(1, 2, 0).is_err());
    }
}
