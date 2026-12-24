//! Vector tiles of irregular grids, and MapLibre styles that draw arrays.

use std::sync::Arc;

use axum::response::Response;
use gulfo::Grid;
use gulfo_browse::urls::{self, with_query};
use gulfo_render::vector::{Layer, polygons};
use gulfo_render::{Crs, Painter};
use serde_json::{Value, json};

use super::cache::Item;
use super::doc;
use super::draw::Look;
use super::features::{irregular, level_of};
use super::tiles::{self, HALF};
use super::view::View;
use crate::{ApiError, ApiResult, Snapshot};

pub const TYPE: &str = "application/vnd.mapbox-vector-tile";
/// The pixels clients draw a vector tile at.
pub const SIZE: usize = 512;
/// Overviews are used while their cells are no wider than this many pixels.
const COARSE: f64 = 2.0;
/// Zoom levels go on until a typical cell is this many pixels wide, as past that its
/// outline has all the detail it needs, and at least to `LEAST`.
const FINE: f64 = 16.0;
const LEAST: usize = 15;
const DEEPEST: usize = 22;

/// The units vertices are rounded to, for cells of a width in pixels: finer than anyone
/// sees, so that cells of hardly a pixel don't fill tiles.
pub fn snap(pixels: f64) -> u32 {
    match pixels {
        p if p < 1.0 => 16,
        p if p < 4.0 => 8,
        p if p < 16.0 => 4,
        _ => 1,
    }
}

/// The deepest useful zoom level of cells that are `pixels` wide at level 0.
pub fn deepest(pixels: Option<f64>) -> usize {
    pixels.map_or(0.0, |px| (FINE / px).log2().ceil()).clamp(LEAST as f64, DEEPEST as f64) as usize
}

impl Snapshot {
    /// The vector tile at a zoom level, column and row.
    pub(super) fn vector_tile(&self, v: &Arc<View>, [z, x, y]: [u32; 3], series: bool) -> ApiResult<Response> {
        let bbox = tiles::tile(z, x, y)?.bbox;
        irregular(v)?;
        let key = format!("mvt|{}|{}|{z}/{x}/{y}|{series}", self.revision, v.key);
        let r = self.base.maps.or_make(&key, || Ok(Item::Bytes(self.make_vector_tile(v, bbox, series)?.into())))?;
        match r {
            Item::Bytes(b) => Ok(doc::answer(TYPE, b)),
            _ => Err(ApiError::bad("no tile")),
        }
    }

    fn make_vector_tile(&self, v: &View, bbox: [f64; 4], series: bool) -> ApiResult<Vec<u8>> {
        let web = Crs::web_mercator();
        let pixels = self.cell_pixels(v, &web, bbox[2] - bbox[0], SIZE)?;
        if pixels.is_empty() || v.selection.missing.is_some() {
            return Ok(vec![]);
        }
        // every tile of a zoom level takes the same, so that they fit together
        let level = level_of(&pixels, COARSE);
        let cells = self.cells(v, level, &web)?;
        self.timed()?;
        let shown = polygons(&cells, bbox, snap(pixels[level]));
        self.timed()?;
        let f = self.features(v, level, shown.iter().map(|(c, _)| *c).collect(), series)?;
        let mut layer = Layer::new(&v.array, f.keys());
        let mut geometry = shown.iter();
        for i in 0..f.cells.len() {
            let (_, g) = geometry.find(|(c, _)| *c == f.cells[i]).expect("in the same order");
            if f.has_data(i) {
                layer.feature(f.id(i).and_then(|id| id.try_into().ok()), g, f.tags(i));
            }
        }
        Ok(layer.finish())
    }

    /// The deepest useful zoom level of the vector tiles.
    pub(super) fn vector_deepest(&self, v: &View) -> ApiResult<usize> {
        Ok(deepest(self.cell_pixels(v, &Crs::web_mercator(), 2.0 * HALF, SIZE)?.first().copied()))
    }

    /// TileJSON of the vector tiles.
    pub(super) fn vector_tilejson(&self, v: &Arc<View>, look: &Look, series: bool, base: &str) -> ApiResult<Value> {
        irregular(v)?;
        let mut d = self.tilejson(v, look, base)?;
        let mut q = v.given.clone();
        if series {
            q.push(("series".into(), "true".into()));
        }
        let url = urls::array_url(base, &v.dataset, &v.array);
        d["tiles"] = json!([with_query(&format!("{url}tiles/{}/{{z}}/{{x}}/{{y}}.mvt", tiles::WEB), &q)]);
        d["maxzoom"] = self.vector_deepest(v)?.into();
        let f = self.features(v, 0, vec![], series)?;
        let mut fields = serde_json::Map::new();
        for (k, kind) in f.keys().into_iter().zip(f.kinds()) {
            fields.insert(k, kind.into());
        }
        let mut layer = json!({"id": v.array, "fields": fields, "minzoom": 0, "maxzoom": d["maxzoom"]});
        if let Some(t) = v.description() {
            layer["description"] = t.into();
        }
        d["vector_layers"] = json!([layer]);
        Ok(d)
    }

    /// A MapLibre style that draws the array alone.
    pub(super) fn style_json(&self, v: &Arc<View>, look: &Look, base: &str) -> ApiResult<Value> {
        super::draw::transform(&v.crs, &Crs::web_mercator())?;
        let vector = !matches!(&*v.schema.grid, Grid::Regular(_));
        let mut q = v.given.clone();
        let url = format!("{}tilejson.json", urls::array_url(base, &v.dataset, &v.array));
        let (source, layer) = if vector {
            irregular(v)?;
            q.push(("format".into(), "mvt".into()));
            let color = fill(&self.painter(v, look)?);
            (
                json!({"type": "vector", "url": with_query(&url, &q)}),
                json!({"id": v.array, "type": "fill", "source": "gulfo", "source-layer": v.array,
                       "filter": ["has", "value"], "paint": {"fill-color": color}}),
            )
        } else {
            q.extend(look.given());
            (
                json!({"type": "raster", "url": with_query(&url, &q), "tileSize": 256}),
                json!({"id": v.array, "type": "raster", "source": "gulfo", "paint": {"raster-resampling": "nearest"}}),
            )
        };
        let mut style = json!({
            "version": 8,
            "name": v.title(),
            "metadata": {"legend": v.legend_url(look, base)},
            "sources": {"gulfo": source},
            "layers": [layer],
        });
        if let Some(b) = v.bounds(&Crs::lon_lat())? {
            style["center"] = json!([(b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0]);
            // the world is 512 pixels wide at level 0
            let turn = ((b[2] - b[0]) / 360.0).max((b[3] - b[1]) / 180.0).max(1e-7);
            style["zoom"] = json!(((-turn.log2()).clamp(0.0, 22.0) * 10.0).floor() / 10.0);
        }
        Ok(style)
    }
}

/// The color of a cell by its `value`, as a MapLibre expression: a `case` of comparisons, the one
/// form QGIS converts with its colors and their opacity (it drops `interpolate` and `step`). A
/// ramp becomes bands within 3/255 of its colors. A cell without a value isn't drawn at all: see
/// the layer's filter.
fn fill(p: &Painter) -> Value {
    let color = |[r, g, b, a]: [u8; 4]| Value::from(format!("rgba({r},{g},{b},{})", (f64::from(a) / 255.0 * 1000.0).round() / 1000.0));
    let mut e = vec![Value::from("case")];
    let mut when = |op: &str, x: f64, c: [u8; 4]| e.extend([json!([op, ["get", "value"], x]), color(c)]);
    let clear = [0; 4];
    let other = match p {
        Painter::Categories { numbers, entries, .. } => {
            let mut seen: Vec<f64> = vec![];
            for (n, entry) in numbers.iter().zip(entries) {
                let Some(n) = n.filter(|n| !seen.contains(n)) else { continue };
                seen.push(n);
                when("==", n, entry.color);
            }
            clear
        }
        Painter::Ramp { stops, clip } => {
            let (Some(first), Some(last)) = (stops.first(), stops.last()) else { return color(clear) };
            when("<", first.0, if *clip { clear } else { first.1 });
            for w in stops.windows(2) {
                let ((x0, c0), (x1, c1)) = (w[0], w[1]);
                if x1 <= x0 {
                    continue; // a jump in color
                }
                let apart = (0..4).map(|i| c0[i].abs_diff(c1[i])).max().unwrap_or(0);
                let n = apart.div_ceil(6).max(1);
                for i in 0..n {
                    let end = if i + 1 == n { x1 } else { x0 + (x1 - x0) * f64::from(i + 1) / f64::from(n) };
                    let mid = (f64::from(i) + 0.5) / f64::from(n);
                    let mix = |k: usize| (f64::from(c0[k]) + (f64::from(c1[k]) - f64::from(c0[k])) * mid).round() as u8;
                    when("<", end, [mix(0), mix(1), mix(2), mix(3)]);
                }
            }
            when("<=", last.0, last.1);
            if *clip { clear } else { last.1 }
        }
        Painter::Classes { breaks, entries } => {
            let (Some(last), Some(top)) = (breaks.last(), entries.last()) else { return color(clear) };
            for (i, b) in breaks.iter().enumerate() {
                when("<", *b, i.checked_sub(1).and_then(|i| entries.get(i)).map_or(clear, |x| x.color));
            }
            when("<=", *last, top.color);
            clear
        }
    };
    // `case` needs a condition
    if e.len() == 1 {
        return color(other);
    }
    e.push(color(other));
    e.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors() {
        let v = || json!(["get", "value"]);
        let p = Painter::Ramp { stops: vec![(0.0, [0, 0, 0, 255]), (1.0, [12, 0, 0, 255]), (1.0, [255, 0, 0, 0])], clip: false };
        assert_eq!(
            fill(&p),
            json!([
                "case",
                ["<", v(), 0.0],
                "rgba(0,0,0,1)",
                ["<", v(), 0.5],
                "rgba(3,0,0,1)",
                ["<", v(), 1.0],
                "rgba(9,0,0,1)",
                ["<=", v(), 1.0],
                "rgba(255,0,0,0)",
                "rgba(255,0,0,0)"
            ])
        );
        let entry = |c| gulfo_render::style::Entry { label: String::new(), color: [c, 0, 0, 255] };
        let mut p = Painter::Categories {
            values: vec![],
            numbers: vec![Some(1.0), None, Some(1.0), Some(2.5)],
            entries: (0..4).map(entry).collect(),
        };
        assert_eq!(fill(&p), json!(["case", ["==", v(), 1.0], "rgba(0,0,0,1)", ["==", v(), 2.5], "rgba(3,0,0,1)", "rgba(0,0,0,0)"]));
        if let Painter::Categories { numbers, .. } = &mut p {
            numbers.fill(None);
        }
        assert_eq!(fill(&p), json!("rgba(0,0,0,0)"));
        let p = Painter::Classes { breaks: vec![0.0, 5.0], entries: vec![entry(7)] };
        assert_eq!(
            fill(&p),
            json!([
                "case",
                ["<", v(), 0.0],
                "rgba(0,0,0,0)",
                ["<", v(), 5.0],
                "rgba(7,0,0,1)",
                ["<=", v(), 5.0],
                "rgba(7,0,0,1)",
                "rgba(0,0,0,0)"
            ])
        );
    }
}
