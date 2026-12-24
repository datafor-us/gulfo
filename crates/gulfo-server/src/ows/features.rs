//! An irregular grid's cells as features: their ids, attributes and values, for every
//! service that gives features.

use std::sync::Arc;

use gulfo::Grid;
use gulfo::data::DType;
use gulfo::library::cell_json;
use gulfo::table::{ColType, Column, Table};
use gulfo_browse::{level, selection};
use gulfo_render::vector::Tag;
use gulfo_render::{Crs, Frame, Transform};
use serde_json::Value;

use super::cache::Item;
use super::draw;
use super::view::View;
use crate::{ApiError, ApiResult, Snapshot};

/// Some of a level's cells.
pub struct Features {
    pub level: usize,
    /// The cells, as places in the grid's level.
    pub cells: Vec<u32>,
    /// The level's ids and attributes, a row per cell of the grid.
    table: Arc<Table>,
    /// Per cell, NaN where the data is missing.
    pub values: Vec<f64>,
    /// The same at each value along the time axis, by name.
    pub series: Vec<(String, Vec<f64>)>,
    labels: Vec<Option<String>>,
    dtype: DType,
}

fn tag(c: &Column, row: usize) -> Option<Tag> {
    match cell_json(c, row) {
        Value::Null => None,
        Value::Bool(b) => Some(Tag::Bool(b)),
        Value::String(s) => Some(Tag::Text(s)),
        Value::Number(n) => match n.as_i64() {
            Some(i) if !n.is_f64() => Some(Tag::Int(i)),
            _ => n.as_f64().map(Tag::Double),
        },
        v => Some(Tag::Text(v.to_string())),
    }
}

impl Features {
    pub fn id(&self, i: usize) -> Option<i64> {
        cell_json(self.table.column("id")?, self.cells[i] as usize).as_i64()
    }

    fn attributes(&self) -> impl Iterator<Item = &Column> {
        self.table.columns.iter().filter(|c| c.name != "id")
    }

    /// The names of the features' properties. The grid's attributes come under their own
    /// names, or `cell_{name}` where that's taken.
    pub fn keys(&self) -> Vec<String> {
        let mut out: Vec<String> = ["value", "label", "cell"].map(String::from).to_vec();
        let series = || self.series.iter().map(|(n, _)| n.clone());
        for c in self.attributes() {
            let taken = out.contains(&c.name) || series().any(|n| n == c.name);
            out.push(if taken { format!("cell_{}", c.name) } else { c.name.clone() });
        }
        out.extend(series());
        out
    }

    fn number(&self, x: f64) -> Option<Tag> {
        match self.dtype {
            _ if x.is_nan() => None,
            DType::Float32 => Some(Tag::Float(x as f32)),
            DType::Float64 => Some(Tag::Double(x)),
            _ => Some(Tag::Int(x as i64)),
        }
    }

    /// For each of `keys`, what kind of values it has: `Number`, `String` or `Boolean`.
    pub fn kinds(&self) -> Vec<&'static str> {
        let attributes = self.attributes().map(|c| match &c.ty {
            ColType::Prim(DType::Bool) => "Boolean",
            ColType::Prim(_) => "Number",
            _ => "String",
        });
        ["Number", "String", "Number"].into_iter().chain(attributes).chain(self.series.iter().map(|_| "Number")).collect()
    }

    /// The properties of feature `i`, in the order of `keys`.
    pub fn tags(&self, i: usize) -> impl Iterator<Item = Option<Tag>> + '_ {
        let row = self.cells[i] as usize;
        // ids belong to the cells themselves, not to an overview's groups of them
        let id = self.id(i).filter(|_| self.level == 0).map(Tag::Int);
        [self.number(self.values[i]), self.labels[i].clone().map(Tag::Text), id]
            .into_iter()
            .chain(self.attributes().map(move |c| tag(c, row)))
            .chain(self.series.iter().map(move |(_, v)| self.number(v[i])))
    }

    /// Whether there's data for feature `i`.
    pub fn has_data(&self, i: usize) -> bool {
        !self.values[i].is_nan() || self.series.iter().any(|(_, v)| !v[i].is_nan())
    }
}

impl Snapshot {
    /// The ids and attributes of a level's cells.
    fn table(&self, v: &View, level: usize) -> ApiResult<Arc<Table>> {
        // files on one grid may have attributes of their own for it
        let key = format!("table|{}|{}|{}|{level}", self.revision, v.dataset, v.geometry_key());
        let r = self.base.maps.or_make(&key, || {
            let (g, _) = irregular(v)?;
            let mut t = g.attributes(level)?;
            t.columns.extend(g.cell_columns(level, Some(&["id"]))?.columns);
            Ok(Item::Table(Arc::new(t)))
        })?;
        match r {
            Item::Table(t) => Ok(t),
            _ => Err(ApiError::bad("no cells")),
        }
    }

    /// The features of `cells`, places in the grid's `level`, that the view has: a subset has
    /// only some. With `series`, their values along the time axis, too.
    pub(super) fn features(&self, v: &View, level: usize, mut cells: Vec<u32>, series: bool) -> ApiResult<Features> {
        let (_, only) = irregular(v)?;
        let table = self.table(v, level)?;
        let stored: Vec<usize> = match only {
            None => cells.iter().map(|&c| c as usize).collect(),
            Some(o) => {
                let at: Vec<Option<usize>> = cells.iter().map(|&c| o.binary_search(&(c as usize)).ok()).collect();
                let mut kept = at.iter();
                cells.retain(|_| kept.next().is_some_and(Option::is_some));
                at.into_iter().flatten().collect()
            }
        };
        let n = stored.len();
        let axis = v.schema.axes.iter().position(|a| series && Some(&a.name) == v.selection.time.as_ref());
        let names: Vec<String> = axis.map_or_else(Vec::new, |k| {
            let a = &v.schema.axes[k].values;
            (0..a.len()).map(|i| selection::text(&cell_json(a, i))).collect()
        });
        let count = n.saturating_mul(names.len());
        if count > self.base.cfg.max_elements {
            return Err(ApiError::limit(count, self.base.cfg.max_elements));
        }
        let nothing = n == 0 || v.selection.missing.is_some();
        let values = if nothing { vec![f64::NAN; n] } else { self.values(v, vec![stored.clone()], level)? };
        let series = match axis {
            Some(k) if !nothing => {
                let a = v.read_along(Some(k), vec![stored], level)?;
                self.timed()?;
                let ok = a.data.valid(v.schema.fill);
                let all: Vec<f64> = a.data.to_f64().into_iter().zip(ok).map(|(x, ok)| if ok { x } else { f64::NAN }).collect();
                names.into_iter().zip(all.chunks(n).map(<[f64]>::to_vec)).collect()
            }
            _ => names.into_iter().map(|m| (m, vec![f64::NAN; n])).collect(),
        };
        let labels = if v.style["kind"] == "categories" {
            let p = gulfo_render::Painter::new(&v.style, None);
            values.iter().map(|&x| p.label(x).map(String::from)).collect()
        } else {
            vec![None; n]
        };
        Ok(Features { level, cells, table, values, series, labels, dtype: v.schema.dtype })
    }

    /// The pixels that a typical cell of each level is wide, `width` of which span
    /// `span` units of `crs`, in the middle of the array; empty when it has no extent.
    pub(super) fn cell_pixels(&self, v: &View, crs: &Crs, span: f64, width: usize) -> ApiResult<Vec<f64>> {
        let t: Transform = draw::transform(crs, &v.crs)?;
        let Some(b) = v.bounds(crs)? else { return Ok(vec![]) };
        let f = Frame { bbox: [0.0, 0.0, span, span], width, height: width };
        let Some(px) = f.pixel_at(&t, [(b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0]).filter(|p| *p > 0.0) else { return Ok(vec![]) };
        Ok(self.cell_sizes(v)?.iter().map(|s| s / px).collect())
    }
}

/// The coarsest level whose typical cell isn't over `most` pixels wide, by `cell_pixels`.
pub fn level_of(pixels: &[f64], most: f64) -> usize {
    level::level_for(pixels, 1.0, most)
}

/// The irregular grid under a view, and which of its cells it has.
pub fn irregular(v: &View) -> ApiResult<(&gulfo::grid::IrregularGrid, Option<&[usize]>)> {
    v.cells().ok_or_else(|| {
        let what = if matches!(&*v.schema.grid, Grid::Regular(_)) { "a regular" } else { "a subset of a regular" };
        ApiError::bad(format!("{:?} is on {what} grid, whose cells aren't given as features: use its map tiles", v.name()))
    })
}
