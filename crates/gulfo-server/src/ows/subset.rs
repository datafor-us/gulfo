//! Part of an array as a Gulfo file of its own.

use std::path::Path;

use gulfo::array::{AxisSpec, Decimals};
use gulfo::overview::Method;
use gulfo::{ArraySpec, File, Grid, NewGrid, RegularGrid};
use gulfo_browse::browser::Kind;

use super::blocks;
use super::download::Part;
use super::params::Params;
use crate::{ApiError, ApiResult, Snapshot};

/// Bytes of working memory the writer aims for.
const MEMORY: u64 = 256 << 20;

/// The file holds its grid too, if it's of all of the grid's cells: `grid=false` has it refer
/// to the grid instead, as a file of some of an irregular grid's cells always does.
pub fn write(s: &Snapshot, part: &Part, p: &Params, path: &Path) -> ApiResult<()> {
    let v = &part.view;
    let sc = &v.schema;
    if part.spatial.iter().any(Vec::is_empty) {
        return Err(ApiError::bad("the selection has no cells"));
    }
    let grid = match &*sc.grid {
        Grid::Regular(g) => {
            let (rows, cols) = (&part.spatial[0], &part.spatial[1]);
            let [a, b, c, d, e, f] = g.level_transform(part.level);
            let (row, col) = (rows[0] as f64, cols[0] as f64);
            let t = [a, b, c + a * col + b * row, d, e, f + d * col + e * row];
            let width = g.spatial_shape(part.level).1;
            let mask =
                g.mask(part.level)?.map(|m| rows.iter().flat_map(|r| cols.iter().map(|c| m[r * width + c]).collect::<Vec<_>>()).collect());
            let mut new = RegularGrid::new(&g.crs, t, (rows.len(), cols.len()), mask, None)?;
            new.crs_epoch = g.crs_epoch;
            NewGrid::Regular(new)
        }
        _ if part.level > 0 => {
            return Err(ApiError::bad("an overview of an irregular grid has no grid of its own: use CSV or Parquet"));
        }
        g => {
            let whole = match g {
                Grid::Subset(s) => &s.grid,
                _ => &sc.grid,
            };
            let (cells, only) = v.cells().ok_or_else(|| ApiError::bad("not an irregular grid"))?;
            if whole.fingerprint().is_none() {
                return Err(ApiError::bad("the array's grid has no fingerprint for a file to refer to: use CSV or Parquet"));
            }
            if part.whole && only.is_none() {
                if p.get("grid").is_none() || p.flag("grid") { NewGrid::Embed(whole.clone()) } else { NewGrid::Reference(whole.clone()) }
            } else {
                let ids = cells.ids(0)?;
                let id = |&i: &usize| ids[only.map_or(i, |o| o[i])];
                NewGrid::Subset(whole.clone(), part.spatial[0].iter().map(id).collect())
            }
        }
    };
    let subset = matches!(grid, NewGrid::Subset(..));
    let lens: Vec<usize> = part.dims().iter().map(|d| d.len()).collect();
    let chunks: Vec<usize> = sc.chunks.iter().zip(&lens).map(|(c, n)| (*c).min(*n).max(1)).collect();
    let mut spec = ArraySpec::new(sc.dtype, &chunks);
    for (a, at) in sc.axes.iter().zip(&part.chosen.positions) {
        let mut x = AxisSpec::new(&a.name, a.values.take(at), Some(a.sorted)).attrs(a.attrs.clone());
        if let Some((start, end)) = &a.bounds {
            x = x.bounds(start.take(at), end.take(at));
        }
        spec = spec.axis_spec(x);
    }
    spec.fill_value = sc.fill;
    spec.attrs = sc.attrs.clone();
    if !subset && let Some(m) = &sc.overview {
        spec.overview = Some(Method::parse(m)?);
        // the writer would go by the values of the first block
        spec.overview_decimals = match &v.target.kind {
            Kind::File(f) => f.array(&v.array).map_or(Decimals::Auto, |a| a.overview_decimals()),
            Kind::Collection(c) => c.overview_decimals(&v.array)?,
            Kind::Analysis(a) => {
                let decimals = a.outputs.iter().find(|o| o.name == v.array).and_then(|o| o.decimals);
                decimals.map_or(Decimals::None, |d| Decimals::Places(d as i32))
            }
            Kind::Remote(_) => Decimals::Auto,
        };
        if !matches!(&*sc.grid, Grid::Regular(_)) {
            spec.overview_levels = Some(sc.levels);
        }
    }
    let mut attrs = v.record["attrs"].clone();
    match attrs.as_object_mut() {
        // it's no longer the dataset that has the id
        Some(a) => {
            a.shift_remove("id");
        }
        None => attrs = serde_json::json!({}),
    }

    let mut f = File::create(path, grid, attrs, false)?;
    f.set_max_memory(Some(MEMORY));
    let axes: Vec<&str> = sc.axes.iter().map(|a| a.name.as_str()).collect();
    let a = f.create_array(&v.array, spec)?;
    a.append(&sc.catalog.take(&part.chosen.entries), None)?;
    // whole chunks, each written once
    for b in blocks::boxes(&lens, &chunks, &chunks, s.base.cfg.download_block) {
        let (data, _) = part.read_block(s, part.level, &part.spatial, &b)?;
        let starts: Vec<(&str, usize)> = axes.iter().copied().zip(b[1..].iter().map(|r| r.start)).collect();
        let at = &b[1 + axes.len()..];
        a.write(&data, b[0].start, &starts, (at[0].start, at.get(1).map_or(0, |r| r.start)))?;
    }
    f.close()?;
    s.timed()
}
