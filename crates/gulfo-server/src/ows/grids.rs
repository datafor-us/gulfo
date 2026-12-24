//! Vector tiles of a grid's cells without values, which every array on the grid shares: they
//! never change, so clients and caches keep them, and only fetch values.

use std::sync::Arc;

use axum::http::{HeaderValue, header};
use axum::response::Response;
use gulfo::Grid;
use gulfo::data::Data;
use gulfo::grid::IrregularGrid;
use gulfo::table::Values;
use gulfo_browse::{level, urls};
use gulfo_render::vector::{EXTENT, Layer, Tag, polygons};
use gulfo_render::{Crs, Frame};
use serde_json::{Value, json};

use super::cache::Item;
use super::tiles::{self, HALF};
use super::vector::{SIZE, TYPE, deepest, snap};
use super::{doc, draw};
use crate::{ApiError, ApiResult, FOREVER, Snapshot};

fn irregular(g: &Grid) -> ApiResult<&IrregularGrid> {
    match g {
        Grid::Irregular(g) => Ok(g),
        _ => Err(ApiError::bad("the grid is a regular one, whose cells aren't given as features")),
    }
}

impl Snapshot {
    /// The tile of the cells of the grid with fingerprint `fp` at a zoom level, column and row.
    pub(super) fn grid_tile(&self, fp: &str, [z, x, y]: [u32; 3]) -> ApiResult<Response> {
        let bbox = tiles::tile(z, x, y)?.bbox;
        let r = self.base.maps.or_make(&format!("grid|{fp}|{z}/{x}/{y}"), || {
            let g = self.grid(fp)?;
            Ok(Item::Bytes(self.make_grid_tile(irregular(&g)?, fp, &Crs::parse(g.crs()), bbox)?.into()))
        })?;
        let Item::Bytes(b) = r else { return Err(ApiError::bad("no tile")) };
        let mut r = doc::answer(TYPE, b);
        r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(FOREVER));
        Ok(r)
    }

    /// Always of the grid's own cells, as those of overviews have no ids to join values to.
    /// Cells too small to see are left out, so this stays small far out, too.
    fn make_grid_tile(&self, g: &IrregularGrid, fp: &str, own: &Crs, bbox: [f64; 4]) -> ApiResult<Vec<u8>> {
        let web = Crs::web_mercator();
        let Some(pixels) = self.grid_pixels(g, fp, own, bbox[2] - bbox[0])? else { return Ok(vec![]) };
        let cells = self.grid_cells(g, fp, own, 0, &web)?;
        self.timed()?;
        let shown = polygons(&cells, bbox, snap(pixels));
        if shown.is_empty() {
            return Ok(vec![]);
        }
        let t = match self
            .base
            .maps
            .or_make(&format!("points|{fp}"), || Ok(Item::Table(Arc::new(g.cell_columns(0, Some(&["id", "x", "y"]))?))))?
        {
            Item::Table(t) => t,
            _ => return Err(ApiError::bad("no cells")),
        };
        let [ids, xs, ys] = ["id", "x", "y"].map(|n| match t.column(n).map(|c| &c.values) {
            Some(Values::Prim(d)) => Some(d),
            _ => None,
        });
        let (Some(Data::Int64(ids)), Some(Data::Float64(xs)), Some(Data::Float64(ys))) = (ids, xs, ys) else {
            return Err(ApiError::bad("the grid's cells have no ids or points"));
        };
        let to = draw::transform(own, &web)?;
        let layer = |name| Layer::new(name, vec!["cell".into()]);
        let (mut areas, mut labels) = (layer("cells"), layer("labels"));
        let n = f64::from(EXTENT);
        for (c, geometry) in &shown {
            let c = *c as usize;
            let id = u64::try_from(ids[c]).ok();
            let tag = || [Some(Tag::Int(ids[c]))].into_iter();
            areas.feature(id, geometry, tag());
            // in one tile only, so that no label is drawn twice
            let Some(p) =
                to.point(xs[c], ys[c]).map(|p| [(p[0] - bbox[0]) / (bbox[2] - bbox[0]) * n, (bbox[3] - p[1]) / (bbox[3] - bbox[1]) * n])
            else {
                continue;
            };
            let p = p.map(f64::floor);
            if p.iter().all(|x| (0.0..n).contains(x)) {
                labels.point(id, p.map(|x| x as i32), tag());
            }
        }
        let mut out = areas.finish();
        out.extend(labels.finish());
        Ok(out)
    }

    /// How many pixels a typical cell is wide where a tile's `SIZE` span `span` metres of Web
    /// Mercator; None for a grid without geometry.
    fn grid_pixels(&self, g: &IrregularGrid, fp: &str, own: &Crs, span: f64) -> ApiResult<Option<f64>> {
        let t = draw::transform(&Crs::web_mercator(), own)?;
        let Some(b) = self.grid_cells(g, fp, own, 0, &Crs::web_mercator())?.bounds(None) else { return Ok(None) };
        let sizes =
            self.base.maps.or_make(&format!("sizes|{fp}|0"), || Ok(Item::Numbers(Arc::new(level::cell_sizes(&*self.grid(fp)?, 0)?))))?;
        let Item::Numbers(sizes) = sizes else { return Ok(None) };
        let f = Frame { bbox: [0.0, 0.0, span, span], width: SIZE, height: SIZE };
        let px = f.pixel_at(&t, [(b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0]).filter(|p| *p > 0.0);
        Ok(sizes.first().zip(px).map(|(s, px)| s / px))
    }

    /// TileJSON of a grid's tiles.
    pub(super) fn grid_tilejson(&self, fp: &str, base: &str) -> ApiResult<Value> {
        let grid = self.grid(fp)?;
        let g = irregular(&grid)?;
        let (own, web) = (Crs::parse(grid.crs()), Crs::web_mercator());
        let zoom = deepest(self.grid_pixels(g, fp, &own, 2.0 * HALF)?);
        let layer = |id: &str| json!({"id": id, "fields": {"cell": "Number"}, "minzoom": 0, "maxzoom": zoom});
        let mut d = json!({
            "tilejson": "3.0.0",
            "name": fp,
            "scheme": "xyz",
            "tiles": [urls::grid_tiles(&format!("{base}ows/"), fp)],
            "minzoom": 0,
            "maxzoom": zoom,
            "vector_layers": [layer("cells"), layer("labels")],
        });
        let b = self.grid_cells(g, fp, &own, 0, &web)?.bounds(None);
        if let Some(b) = b.and_then(|b| draw::transform(&web, &Crs::lon_lat()).ok()?.bbox(b)) {
            d["bounds"] = json!(b);
        }
        Ok(d)
    }
}
