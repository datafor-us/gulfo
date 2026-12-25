//! Drawing a view: which cell each pixel shows, their values, and the colors of those.

use std::collections::HashSet;
use std::sync::Arc;

use axum::body::Bytes;
use gulfo::Grid;
use gulfo::grid::IrregularGrid;
use gulfo::library::cell_json;
use gulfo_browse::{level, style as styles};
use gulfo_render::image::Pixels;
use gulfo_render::style;
use gulfo_render::{Cells, Crs, Frame, NONE, Painter, Transform, image, regular};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::cache::Item;
use super::params::Params;
use super::view::View;
use super::wms::Probe;
use crate::{ApiError, ApiResult, Snapshot};

/// The most pixels an image may have across or down.
pub const MAX_SIDE: usize = 4096;
/// Stretch ranges come from the coarsest level with at least this many cells.
const ENOUGH: usize = 250_000;
/// The most values read to find one.
const MOST: usize = 1 << 20;

/// The most bytes of a style written in a request.
const LONGEST: usize = 8192;

/// A style other than the array's own.
#[derive(Debug, PartialEq)]
pub struct Style {
    /// How requests ask for it: its name among the array's `styles`, or itself, as JSON.
    text: String,
    /// What `gulfo_browse::style` made of it.
    resolved: Value,
}

impl Style {
    /// The style of `v` that `asked` names or is; None (empty or `default`) for its own.
    pub fn of(v: &View, asked: &str) -> ApiResult<Option<Arc<Style>>> {
        let asked = asked.trim();
        if asked.is_empty() || asked.eq_ignore_ascii_case("default") {
            return Ok(None);
        }
        let attrs = &v.schema.attrs;
        let (text, style) = if asked.starts_with('{') {
            if asked.len() > LONGEST {
                return Err(ApiError::bad(format!("a style can have {LONGEST} bytes, not {}", asked.len())));
            }
            let s: Value = serde_json::from_str(asked).map_err(|e| ApiError::bad(format!("the style is not JSON: {e}")))?;
            (s.to_string(), s)
        } else {
            let named = attrs["styles"].as_object().into_iter().flatten();
            let named: Vec<_> = named.filter(|(n, _)| n.eq_ignore_ascii_case(asked)).collect();
            let Some((n, s)) = named.iter().find(|(n, _)| *n == asked).or(named.first()) else {
                let names: Vec<String> = style_names(v).into_iter().map(|(n, _)| n).collect();
                return Err(ApiError::bad(format!(
                    "no style {asked:?} of {}: there are {}, or one written as JSON",
                    v.name(),
                    names.join(", ")
                )));
            };
            (n.to_string(), (*s).clone())
        };
        let resolved = styles::resolve_style(attrs, &style).map_err(|e| ApiError::bad(format!("the style can't be used: {e}")))?;
        Ok(Some(Arc::new(Style { text, resolved })))
    }
}

/// How a request asks for its colors.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Look {
    /// None for the array's own.
    pub style: Option<Arc<Style>>,
    /// The range colors are spread over, instead of the style's.
    pub range: Option<[f64; 2]>,
    /// The color behind the data; None for transparent.
    pub background: Option<[u8; 3]>,
}

impl Look {
    /// The style of `v` that `style` asks for, with the request's other options.
    pub fn new(v: &View, style: &str, p: &Params) -> ApiResult<Look> {
        Ok(Look { style: Style::of(v, style)?, ..Look::plain(p)? })
    }

    /// The request's options, with arrays in their own styles.
    pub fn plain(p: &Params) -> ApiResult<Look> {
        let range = p.numbers::<2>("range")?;
        if range.is_some_and(|[a, b]| a >= b) {
            return Err(ApiError::bad("range must be low,high"));
        }
        Ok(Look { style: None, range, background: background(p)? })
    }

    pub fn key(&self) -> String {
        let style = self.style.as_ref().map(|s| format!("{:x}", Sha256::digest(&s.text)));
        format!("{style:?}{:?}{:?}", self.range, self.background)
    }

    /// The style it draws `v` in.
    pub fn style<'a>(&'a self, v: &'a View) -> &'a Value {
        self.style.as_ref().map_or(&v.style, |s| &s.resolved)
    }

    /// The parameters that ask for it.
    pub fn given(&self) -> Vec<(String, String)> {
        let mut q = vec![];
        if let Some(s) = &self.style {
            q.push(("style".to_string(), s.text.clone()));
        }
        if let Some([a, b]) = self.range {
            q.push(("range".into(), format!("{a},{b}")));
        }
        if let Some([r, g, b]) = self.background {
            q.push(("bgcolor".into(), format!("0x{r:02x}{g:02x}{b:02x}")));
        }
        q
    }
}

/// The names and titles of the styles an array can be drawn in: `default` first.
pub fn style_names(v: &View) -> Vec<(String, String)> {
    let own = ("default".to_string(), "Default".to_string());
    std::iter::once(own).chain(styles::offered(&v.schema.attrs)).collect()
}

/// `bgcolor`, if the request wants an opaque image: `transparent=false`, or `bgcolor`
/// without `transparent=true`.
fn background(p: &Params) -> ApiResult<Option<[u8; 3]>> {
    let color = p
        .get("bgcolor")
        .map(|t| {
            let h = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).or_else(|| t.strip_prefix('#')).unwrap_or(t);
            let n = u32::from_str_radix(h, 16).ok().filter(|_| h.len() == 6);
            n.map(|n| [(n >> 16) as u8, (n >> 8) as u8, n as u8]).ok_or_else(|| ApiError::bad(format!("bgcolor {t:?} is not 0xRRGGBB")))
        })
        .transpose()?;
    Ok(match p.get("transparent").map(str::to_ascii_lowercase).as_deref() {
        Some("true" | "1") => None,
        Some(_) => Some(color.unwrap_or([255; 3])),
        None => color,
    })
}

/// The cells under an image's pixels, with their values.
#[derive(Default)]
struct Picture {
    /// Per pixel, a position in `values`, or `NONE`.
    index: Vec<u32>,
    /// NaN where the data is missing.
    values: Vec<f64>,
}

impl Snapshot {
    /// The style asked for, ready to color values.
    pub(super) fn painter(&self, v: &View, look: &Look) -> ApiResult<Painter> {
        let st = look.style(v);
        match (st["kind"].as_str(), look.range) {
            (Some("categories" | "classes"), None) => return Ok(Painter::new(st, None)),
            (Some(k @ ("categories" | "classes")), Some(_)) => {
                return Err(ApiError::bad(format!("range spreads the colors of a ramp, and this style of {:?} has {k}", v.array)));
            }
            (Some("ramp"), range) => {
                let mut p = Painter::new(st, None);
                if let (Painter::Ramp { stops, .. }, Some([lo, hi])) = (&mut p, range) {
                    let (a, b) = (stops[0].0, stops[stops.len() - 1].0);
                    stops.iter_mut().for_each(|s| s.0 = lo + (s.0 - a) / (b - a) * (hi - lo));
                }
                return Ok(p);
            }
            _ => {}
        }
        let mut st = st.clone();
        if let Some([lo, hi]) = look.range {
            (st["min"], st["max"]) = (lo.into(), hi.into());
            st["center"] = Value::Null;
        }
        let stats = match style::needs(&st) {
            Some(p) => self.stretch(v, p)?,
            None => None,
        };
        Ok(Painter::new(&st, stats))
    }

    /// The values at percentiles `p` of all of the view's, from an overview when there's a
    /// fine enough one, so that every tile is colored alike.
    fn stretch(&self, v: &View, p: [f64; 2]) -> ApiResult<Option<[f64; 2]>> {
        if v.selection.missing.is_some() {
            return Ok(None);
        }
        let key = format!("range|{}|{}|{p:?}", self.revision, v.key);
        let r = self.base.maps.or_make(&key, || {
            let count = |l: usize| v.schema.grid.spatial_shape(l).iter().product::<usize>();
            let level = (0..=v.schema.levels).rev().find(|&l| count(l) >= ENOUGH).unwrap_or(0);
            let shape = v.schema.grid.spatial_shape(level);
            let step = if shape.len() == 2 {
                ((count(level) as f64 / MOST as f64).sqrt().ceil() as usize).max(1)
            } else {
                count(level).div_ceil(MOST).max(1)
            };
            let spatial: Vec<Vec<usize>> = shape.iter().map(|&n| (step / 2..n).step_by(step).collect()).collect();
            let spatial = if spatial.iter().any(Vec::is_empty) { shape.iter().map(|&n| (0..n).collect()).collect() } else { spatial };
            Ok(Item::Range(style::percentiles(self.values(v, spatial, level)?, p)))
        })?;
        match r {
            Item::Range(r) => Ok(r),
            _ => Ok(None),
        }
    }

    /// The view's values at `spatial` positions of `level`, NaN where they're missing.
    pub(super) fn values(&self, v: &View, spatial: Vec<Vec<usize>>, level: usize) -> ApiResult<Vec<f64>> {
        self.timed()?;
        let mask = match &*v.schema.grid {
            Grid::Regular(g) => g.mask(level)?.map(|m| (m, g.spatial_shape(level).1)),
            _ => None,
        };
        let a = v.read(spatial.clone(), level)?;
        self.timed()?;
        let mut out = a.data.to_f64();
        for (x, ok) in out.iter_mut().zip(a.data.valid(v.schema.fill)) {
            if !ok {
                *x = f64::NAN;
            }
        }
        if let Some((m, width)) = mask {
            let cells = spatial[0].iter().flat_map(|r| spatial[1].iter().map(move |c| r * width + c));
            for (x, i) in out.iter_mut().zip(cells) {
                if !m[i] {
                    *x = f64::NAN;
                }
            }
        }
        Ok(out)
    }

    /// The coarsest level whose cells are no larger than the image's pixels at `at`.
    fn level(&self, v: &View, f: &Frame, crs: &Crs, t: &Transform, at: [f64; 2]) -> ApiResult<usize> {
        if v.schema.levels == 0 {
            return Ok(0);
        }
        let sizes = self.cell_sizes(v)?;
        let px = f.pixel_at(t, at).unwrap_or_else(|| f.pixel()[0].min(f.pixel()[1]) * crs.metres_per_unit() / v.crs.metres_per_unit());
        Ok(level::level_for(&sizes, px, 1.0))
    }

    /// The typical cell size of each of the array's levels.
    pub(super) fn cell_sizes(&self, v: &View) -> ApiResult<Arc<Vec<f64>>> {
        let (grid, levels) = match &*v.schema.grid {
            Grid::Subset(s) => (&*s.grid, 0),
            g => (g, v.schema.levels),
        };
        let key = format!("sizes|{}|{levels}", v.geometry_key());
        match self.base.maps.or_make(&key, || Ok(Item::Numbers(Arc::new(level::cell_sizes(grid, levels)?))))? {
            Item::Numbers(n) => Ok(n),
            _ => Ok(Arc::default()),
        }
    }

    /// The polygons of an irregular grid's level, in `crs`.
    pub(super) fn cells(&self, v: &View, level: usize, crs: &Crs) -> ApiResult<Arc<Cells>> {
        let (g, _) = v.cells().ok_or_else(|| ApiError::bad("not an irregular grid"))?;
        self.grid_cells(g, v.geometry_key(), &v.crs, level, crs)
    }

    /// The same of a grid, which `key` names and is in `own`.
    pub(super) fn grid_cells(&self, g: &IrregularGrid, key: &str, own: &Crs, level: usize, crs: &Crs) -> ApiResult<Arc<Cells>> {
        let key = format!("cells|{key}|{level}|{}", crs.code);
        let r = self.base.maps.or_make(&key, || Ok(Item::Cells(Arc::new(Cells::build(g, level, &transform(own, crs)?)?))))?;
        match r {
            Item::Cells(c) => Ok(c),
            _ => Err(ApiError::bad("not an irregular grid")),
        }
    }

    /// What the pixels of `f`, in `crs`, show; None when that's nothing.
    fn picture(&self, v: &View, crs: &Crs, f: &Frame, level: Option<usize>) -> ApiResult<Option<Picture>> {
        let t = transform(crs, &v.crs)?;
        if v.selection.missing.is_some() {
            return Ok(None);
        }
        let Some(b) = v.bounds(crs)? else { return Ok(None) };
        // a pixel around it, as the edges of a transformed box are only followed so closely
        let [px, py] = f.pixel();
        let b = [b[0] - px, b[1] - py, b[2] + px, b[3] + py];
        let seen = [b[0].max(f.bbox[0]), b[1].max(f.bbox[1]), b[2].min(f.bbox[2]), b[3].min(f.bbox[3])];
        if seen[0] > seen[2] || seen[1] > seen[3] {
            return Ok(None);
        }
        let level = match level {
            Some(l) => l,
            None => self.level(v, f, crs, &t, [(seen[0] + seen[2]) / 2.0, (seen[1] + seen[3]) / 2.0])?,
        };
        if let Grid::Regular(g) = &*v.schema.grid {
            let s = regular::sample(g, level, f, &t);
            if s.is_empty() {
                return Ok(None);
            }
            let values = self.values(v, vec![s.rows, s.cols], level)?;
            return Ok(Some(Picture { index: s.index, values }));
        }
        let key = format!("pixels|{}|{level}|{}|{:?}|{}x{}", v.geometry_key(), crs.code, f.bbox, f.width, f.height);
        let pixels = self.base.maps.or_make(&key, || {
            let p = self.cells(v, level, crs)?.rasterize(f);
            Ok(Item::Pixels(Arc::new(if p.iter().all(|&c| c == NONE) { vec![] } else { p })))
        })?;
        let Item::Pixels(pixels) = pixels else { return Ok(None) };
        let only = v.cells().and_then(|(_, only)| only);
        let mut shown: Vec<u32> = pixels.iter().copied().filter(|&c| c != NONE).collect::<HashSet<u32>>().into_iter().collect();
        if let Some(only) = only {
            shown.retain(|&c| only.binary_search(&(c as usize)).is_ok());
        }
        if shown.is_empty() {
            return Ok(None);
        }
        shown.sort_unstable();
        // each grid cell's place among those shown
        let mut place = vec![NONE; *shown.last().expect("not empty") as usize + 1];
        shown.iter().enumerate().for_each(|(i, &c)| place[c as usize] = i as u32);
        let index = pixels.iter().map(|&c| place.get(c as usize).copied().unwrap_or(NONE)).collect();
        let stored = |c: u32| only.map_or(c as usize, |o| o.binary_search(&(c as usize)).expect("kept if found"));
        let values = self.values(v, vec![shown.iter().map(|&c| stored(c)).collect()], level)?;
        Ok(Some(Picture { index, values }))
    }

    /// What the one pixel of `f` shows, at the finest level; None outside the grid. With
    /// `series`, along the time axis too, if there is one.
    pub(super) fn probe(&self, v: &View, crs: &Crs, f: &Frame, series: bool) -> ApiResult<Option<Probe>> {
        let t = transform(crs, &v.crs)?;
        let (spatial, cell) = if let Grid::Regular(g) = &*v.schema.grid {
            let s = regular::sample(g, 0, f, &t);
            if s.is_empty() || s.index[0] == NONE {
                return Ok(None);
            }
            (vec![s.rows, s.cols], None)
        } else {
            let (g, only) = v.cells().ok_or_else(|| ApiError::bad("subsets of regular grids aren't drawn"))?;
            let c = self.cells(v, 0, crs)?.rasterize(f)[0];
            if c == NONE {
                return Ok(None);
            }
            let c = c as usize;
            let Some(stored) = only.map_or(Some(c), |o| o.binary_search(&c).ok()) else { return Ok(None) };
            (vec![vec![stored]], g.ids(0)?.get(c).copied())
        };
        let shown = |x: f64| Some(x).filter(|x| !x.is_nan());
        let value = match v.selection.missing {
            Some(_) => None,
            None => self.values(v, spatial.clone(), 0)?.first().copied().and_then(shown),
        };
        let axis = v.schema.axes.iter().position(|a| series && Some(&a.name) == v.selection.time.as_ref());
        let series = match axis {
            None => None,
            Some(k) => {
                self.timed()?;
                let masked = match &*v.schema.grid {
                    Grid::Regular(g) => g.mask(0)?.is_some_and(|m| !m[spatial[0][0] * g.spatial_shape(0).1 + spatial[1][0]]),
                    _ => false,
                };
                let a = v.read_along(Some(k), spatial, 0)?;
                let values = a.data.to_f64().into_iter().zip(a.data.valid(v.schema.fill));
                let values = values.map(|(x, ok)| shown(x).filter(|_| ok && !masked)).collect();
                let axis = &v.schema.axes[k];
                Some((axis.name.clone(), (0..axis.len()).map(|i| cell_json(&axis.values, i)).collect(), values))
            }
        };
        Ok(Some(Probe { value, cell, series }))
    }

    /// The view's pixels, transparent where it shows nothing.
    pub(super) fn draw(&self, v: &View, crs: &Crs, f: &Frame, look: &Look) -> ApiResult<Option<Pixels>> {
        let painter = self.painter(v, look)?;
        let Some(p) = self.picture(v, crs, f, None)? else { return Ok(None) };
        let colors: Vec<[u8; 4]> = p.values.iter().map(|&x| if x.is_nan() { [0; 4] } else { painter.color(x) }).collect();
        Ok(Some(p.index.iter().map(|&i| colors.get(i as usize).copied().unwrap_or([0; 4])).collect()))
    }

    /// A PNG of `views`, each over the ones before it.
    pub(super) fn map(&self, views: &[(Arc<View>, Look)], crs: &Crs, f: &Frame) -> ApiResult<Bytes> {
        let size = format!("{}x{}", f.width, f.height);
        let parts: Vec<String> = views.iter().map(|(v, l)| format!("{}|{}", v.key, l.key())).collect();
        let key = format!("map|{}|{}|{:?}|{size}|{}", self.revision, crs.code, f.bbox, parts.join("|"));
        let r = self.base.maps.or_make(&key, || {
            let mut out: Option<Pixels> = None;
            for (v, l) in views {
                let Some(p) = self.draw(v, crs, f, l)? else { continue };
                match &mut out {
                    None => out = Some(p),
                    Some(below) => below.iter_mut().zip(p).for_each(|(b, a)| *b = over(a, *b)),
                }
            }
            let background = views.first().and_then(|(_, l)| l.background);
            encode(out, f, background).map(Item::Bytes)
        })?;
        match r {
            Item::Bytes(b) => Ok(b),
            _ => Err(ApiError::bad("no image")),
        }
    }
}

impl Snapshot {
    /// A document kept under `key`, or made.
    pub(super) fn document(&self, key: &str, make: impl FnOnce() -> ApiResult<String>) -> ApiResult<Bytes> {
        match self.base.maps.or_make(key, || Ok(Item::Bytes(make()?.into())))? {
            Item::Bytes(b) => Ok(b),
            _ => Err(ApiError::bad("no document")),
        }
    }
}

/// A PNG of `pixels` (nothing for None) over `background`.
pub fn encode(pixels: Option<Pixels>, f: &Frame, background: Option<[u8; 3]>) -> ApiResult<Bytes> {
    let mut p = pixels.unwrap_or_else(|| vec![[0; 4]; f.width * f.height]);
    if let Some([r, g, b]) = background {
        p.iter_mut().for_each(|x| *x = over(*x, [r, g, b, 255]));
    }
    Ok(image::png(&p, f.width, f.height)?.into())
}

/// Color `a` over `b`.
pub fn over(a: [u8; 4], b: [u8; 4]) -> [u8; 4] {
    match (a[3], b[3]) {
        (255, _) | (_, 0) => a,
        (0, _) => b,
        (x, y) => {
            let (x, y) = (f64::from(x) / 255.0, f64::from(y) / 255.0);
            let alpha = x + y * (1.0 - x);
            let mix = |k: usize| ((f64::from(a[k]) * x + f64::from(b[k]) * y * (1.0 - x)) / alpha).round() as u8;
            [mix(0), mix(1), mix(2), (alpha * 255.0).round() as u8]
        }
    }
}

/// The transform between two CRSs, or an error that names the one that isn't known.
pub fn transform(src: &Crs, dst: &Crs) -> ApiResult<Transform> {
    Transform::new(src, dst).ok_or_else(|| {
        let unknown = if src.known() { dst } else { src };
        ApiError::bad(format!("there's no transform for the CRS {:?}", unknown.code))
    })
}
