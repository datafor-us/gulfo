//! What a map URL shows: one array of a dataset or analysis, at one choice of each of its
//! dimensions.

use std::sync::{Arc, OnceLock};

use axum::http::StatusCode;
use gulfo::Grid;
use gulfo::analysis::levels::Prefer;
use gulfo::analysis::plan::Schema;
use gulfo::data::{DType, NdArray};
use gulfo::grid::IrregularGrid;
use gulfo_browse::cascade::cascade;
use gulfo_browse::urls::{array_url, query_string, with_query};
use gulfo_browse::{Display, Selection, Target, facets, selection, style};
use gulfo_render::{Crs, Painter, Transform, regular};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::draw::Look;
use super::params::Params;
use crate::{ApiError, ApiResult, Snapshot};

pub struct View {
    pub dataset: String,
    pub array: String,
    /// The dataset's library record.
    pub record: Value,
    pub target: Arc<Target>,
    pub schema: Schema,
    pub selection: Selection,
    /// The selection parameters given (an analysis's, then dimensions), in a fixed order.
    pub given: Vec<(String, String)>,
    /// Names the values it shows, among all of a revision's.
    pub key: String,
    /// Names its grid: the same for every array on it.
    pub grid_key: String,
    pub crs: Crs,
    /// The style its attributes ask for.
    pub style: Value,
    /// The units its values are shown in.
    pub display: Display,
    extent: OnceLock<Option<[f64; 4]>>,
    dimensions: OnceLock<Vec<Dimension>>,
}

impl Snapshot {
    /// The view of an array that `params` selects.
    pub(super) fn view(&self, dataset: &str, array: &str, params: &Params) -> ApiResult<Arc<View>> {
        let asked: Vec<(String, String)> = params.selection();
        let cache_key = json!([dataset, array, asked]).to_string();
        if let Some(v) = self.views.lock().unwrap_or_else(|e| e.into_inner()).get(&cache_key) {
            return Ok(v.clone());
        }
        let v = Arc::new(self.make_view(dataset, array, &asked)?);
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        // anyone can ask for any number of them
        if views.len() >= 4096 {
            views.clear();
        }
        views.insert(cache_key, v.clone());
        Ok(v)
    }

    fn make_view(&self, dataset: &str, array: &str, asked: &[(String, String)]) -> ApiResult<View> {
        let not_found = |m: String| ApiError::new(StatusCode::NOT_FOUND, "not_found", m);
        let (_, record) = self.lib.dataset_by_id(dataset)?.ok_or_else(|| not_found(format!("no dataset {dataset:?} in the library")))?;
        let (values, mut given) = selection::parameters(&record["params"], asked).map_err(ApiError::bad)?;
        let named = if values.is_empty() {
            json!({"id": dataset})
        } else {
            let h = self.post_analysis(&json!({"id": dataset, "params": values}))?;
            json!({"analysis": h["handle"]})
        };
        let target = self.target(named.as_object().expect("an object"))?;
        if !target.array_names().iter().any(|a| a == array) {
            return Err(not_found(format!("no array {array:?} in {dataset:?}: there are {}", target.array_names().join(", "))));
        }
        // an analysis's parameters aren't its dimensions, whatever their names
        let rest: Vec<(String, String)> = asked.iter().filter(|(k, _)| !takes(&record["params"], k)).cloned().collect();
        let schema = target.schema(array)?;
        let coverage = target.coverage(array)?;
        let selection = selection::select(&schema, coverage.as_deref(), &rest).map_err(ApiError::bad)?;
        let key = json!([dataset, values, array, selection.key(), selection.missing.is_some()]).to_string();
        given.extend(selection.given.iter().cloned());
        let grid_key = match (&*schema.grid, schema.grid.fingerprint()) {
            (Grid::Subset(s), fp) => {
                let mut h = Sha256::new();
                h.update(fp.map_or_else(|| format!("{}/{dataset}/{array}", self.revision), String::from));
                s.indexes.iter().for_each(|i| h.update((*i as u64).to_le_bytes()));
                format!("subset:{:x}", h.finalize())
            }
            (_, Some(fp)) => fp.to_string(),
            (_, None) => format!("{}/{}", self.revision, json!([dataset, values, array])),
        };
        Ok(View {
            crs: Crs::parse(schema.grid.crs()),
            style: style::resolve(&schema.attrs),
            display: Display::of(&schema.attrs),
            dataset: dataset.to_string(),
            array: array.to_string(),
            record,
            target,
            schema,
            selection,
            given,
            key,
            grid_key,
            extent: OnceLock::new(),
            dimensions: OnceLock::new(),
        })
    }
}

impl Snapshot {
    /// The view a layer's name, `dataset/array`, and `params` select.
    pub(super) fn layer(&self, name: &str, params: &Params) -> ApiResult<Arc<View>> {
        let no = || ApiError::bad(format!("no layer {name:?}: layers are named dataset/array"));
        let (d, a) = name.rsplit_once('/').filter(|(d, _)| !d.is_empty()).ok_or_else(no)?;
        self.view(d, a, params)
    }

    /// Every array of the library's at its defaults, by dataset. What can't be drawn is left
    /// out.
    pub(super) fn layers(&self) -> ApiResult<Vec<Vec<Arc<View>>>> {
        let none = Params(vec![]);
        let list = self.browser.datasets();
        let mut out = vec![];
        for id in list.as_array().into_iter().flatten().filter_map(|d| d["id"].as_str()) {
            self.timed()?;
            let t = match self.target(json!({"id": id}).as_object().expect("an object")) {
                Ok(t) => t,
                Err(e) => {
                    self.left_out(id, &e);
                    continue;
                }
            };
            let mut views = vec![];
            for a in t.array_names() {
                match self.view(id, &a, &none).and_then(|v| v.extent().map(|_| v)) {
                    Ok(v) => views.push(v),
                    Err(e) => self.left_out(&format!("{id}/{a}"), &e),
                }
            }
            if !views.is_empty() {
                out.push(views);
            }
        }
        Ok(out)
    }

    pub(super) fn left_out(&self, name: &str, e: &ApiError) {
        eprintln!("gulfo-server: left {name} out of the map services: {}", self.base.scrub(&e.message));
    }
}

/// Whether `name` is one of an analysis's parameters, `params`.
pub(super) fn takes(params: &Value, name: &str) -> bool {
    !selection::reserved(name) && params.as_object().is_some_and(|p| p.keys().any(|k| k.eq_ignore_ascii_case(name)))
}

/// A dimension a map can be asked for at any value of.
pub struct Dimension {
    /// The catalog column's or axis's name.
    pub name: String,
    pub units: Option<String>,
    /// Its value here, as it's written in a URL.
    pub default: String,
    pub values: Vec<String>,
    /// Whether it's the one `time` chooses along.
    pub time: bool,
}

impl View {
    /// The layer's name: that of its dataset and array.
    pub fn name(&self) -> String {
        format!("{}/{}", self.dataset, self.array)
    }

    /// The layer's title: its dataset's, with the array's if there are several.
    pub fn title(&self) -> String {
        let t = self.dataset_title();
        if self.target.array_names().len() == 1 { t } else { format!("{t}: {}", self.array_title()) }
    }

    pub fn description(&self) -> Option<String> {
        let of = |v: &Value| v["description"].as_str().map(String::from);
        of(&self.schema.attrs).or_else(|| of(&self.record)).or_else(|| of(&self.record["attrs"]))
    }

    /// Whom maps should credit: the array's or dataset's `attribution`.
    pub fn attribution(&self) -> Option<String> {
        let of = |v: &Value| v["attribution"].as_str().map(String::from);
        of(&self.schema.attrs).or_else(|| of(&self.record["attrs"]))
    }

    /// The dimensions there's a choice of, in the order they're chosen.
    pub fn dimensions(&self) -> ApiResult<&[Dimension]> {
        match self.dimensions.get() {
            Some(d) => Ok(d),
            None => self.find_dimensions().map(|d| &**self.dimensions.get_or_init(|| d)),
        }
    }

    fn find_dimensions(&self) -> ApiResult<Vec<Dimension>> {
        let (sc, cov) = (&self.schema, self.target.coverage(&self.array)?);
        let dims = cascade(&sc.catalog, &sc.axes, sc.catalog.rows, cov.as_deref(), &sc.attrs, &self.selection.dims.selection);
        let one = |c: &Value| {
            let name = c["key"].as_str()?.to_string();
            let mut values: Vec<String> = c["options"].as_array()?.iter().map(|o| selection::text(&o["value"])).collect();
            let time = self.selection.time.as_ref() == Some(&name);
            if time {
                values.sort_unstable();
            }
            Some(Dimension {
                units: c["units"].as_str().filter(|u| !u.is_empty()).map(String::from),
                default: selection::text(&c["value"]),
                values,
                time,
                name,
            })
        };
        Ok(dims.choices.iter().filter_map(one).collect())
    }

    /// The names of all of its dimensions, with or without a choice.
    pub fn dimension_names(&self) -> Vec<String> {
        self.selection.dims.selection.keys().cloned().collect()
    }

    /// The URL of its legend in `look`.
    pub fn legend_url(&self, look: &Look, base: &str) -> String {
        let mut q = self.given.clone();
        q.extend(look.given());
        with_query(&format!("{}legend.png", array_url(base, &self.dataset, &self.array)), &q)
    }

    /// A value of the array's as text, in the units it's shown in.
    pub fn number(&self, x: f64) -> String {
        self.display.text(x, self.schema.dtype == DType::Float32)
    }

    /// The label of a value that's a category.
    pub fn label(&self, x: f64) -> Option<String> {
        Painter::new(&self.style, None).label(x).map(String::from)
    }

    /// The dataset's title.
    pub fn dataset_title(&self) -> String {
        facets::title(&self.record)
    }

    /// The array's name for people.
    pub fn array_name(&self) -> &str {
        self.schema.attrs["long_name"].as_str().unwrap_or(&self.array)
    }

    /// The units its values are shown in, if they have any.
    pub fn units(&self) -> Option<&str> {
        self.display.units.as_deref()
    }

    /// The array's name for people, with its units.
    pub fn array_title(&self) -> String {
        style::title(&self.schema.attrs, &self.array)
    }

    /// The selection parameters given, as a query string (without `?`).
    pub fn query(&self) -> String {
        query_string(&self.given)
    }

    /// The irregular grid under it, and which of its cells it has (all of them for None).
    pub fn cells(&self) -> Option<(&IrregularGrid, Option<&[usize]>)> {
        match &*self.schema.grid {
            Grid::Irregular(g) => Some((g, None)),
            Grid::Subset(s) => match &*s.grid {
                Grid::Irregular(g) => Some((g, Some(&s.indexes))),
                _ => None,
            },
            Grid::Regular(_) => None,
        }
    }

    /// The fingerprint-based key of the whole grid under it, whose geometry it's drawn from.
    pub fn geometry_key(&self) -> &str {
        match (&*self.schema.grid, self.schema.grid.fingerprint()) {
            (Grid::Subset(_), Some(fp)) => fp,
            _ => &self.grid_key,
        }
    }

    /// The bounding box of the array's cells, in the grid's CRS.
    pub fn extent(&self) -> ApiResult<Option<[f64; 4]>> {
        match self.extent.get() {
            Some(b) => Ok(*b),
            None => self.find_extent().map(|b| *self.extent.get_or_init(|| b)),
        }
    }

    fn find_extent(&self) -> ApiResult<Option<[f64; 4]>> {
        let (g, only) = match &*self.schema.grid {
            Grid::Regular(g) => return Ok(Some(regular::bounds(g))),
            _ => self.cells().ok_or_else(|| ApiError::bad("subsets of regular grids aren't drawn"))?,
        };
        let Some(only) = only else { return Ok(g.bbox()?) };
        let t = g.cell_columns(0, Some(&["xmin", "ymin", "xmax", "ymax"]))?;
        let cols: Vec<Vec<f64>> =
            ["xmin", "ymin", "xmax", "ymax"].iter().filter_map(|n| t.column(n).and_then(|c| c.values.as_f64())).collect();
        let [x0, y0, x1, y1] = &cols[..] else { return Ok(g.bbox()?) };
        let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        for &i in only {
            // NaN (no geometry) leaves them as they are
            b = [b[0].min(x0[i]), b[1].min(y0[i]), b[2].max(x1[i]), b[3].max(y1[i])];
        }
        Ok((b[0] <= b[2]).then_some(b))
    }

    /// The bounding box of the array's cells in `crs`; None where it has none, or there's no
    /// way from its CRS to `crs`.
    pub fn bounds(&self, crs: &Crs) -> ApiResult<Option<[f64; 4]>> {
        let (Some(b), Some(t)) = (self.extent()?, Transform::new(&self.crs, crs)) else { return Ok(None) };
        let b = t.bbox(b);
        // longitudes past the antimeridian are drawn a turn away, too
        let turned = crs.is_geographic() && b.is_some_and(|b| b[0] < -180.0 || b[2] > 180.0);
        Ok(b.map(|b| if turned { [b[0].min(-180.0), b[1], b[2].max(180.0), b[3]] } else { b }))
    }

    /// Read the selected values at `spatial` positions of `level`.
    pub fn read(&self, spatial: Vec<Vec<usize>>, level: usize) -> ApiResult<NdArray> {
        self.read_along(None, spatial, level)
    }

    /// The same, at every position of axis `along`.
    pub fn read_along(&self, along: Option<usize>, spatial: Vec<Vec<usize>>, level: usize) -> ApiResult<NdArray> {
        let dims = &self.selection.dims;
        let positions = dims.positions.iter().map(|p| p.map(|p| vec![p]).ok_or_else(|| ApiError::bad("the array is empty")));
        let mut idx = vec![vec![dims.entry.ok_or_else(|| ApiError::bad("the array is empty"))?]];
        idx.extend(positions.collect::<ApiResult<Vec<_>>>()?);
        if let Some(k) = along {
            idx[k + 1] = (0..self.schema.axes[k].len()).collect();
        }
        idx.extend(spatial);
        Ok(self.target.read(&self.array, &idx, level, Prefer::default())?)
    }
}
