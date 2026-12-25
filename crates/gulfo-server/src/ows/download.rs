//! Downloads (SERVER.md §8.7): an array's stored values, over any choice of its dimensions
//! and part of its grid, as a file.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gulfo::Grid;
use gulfo::analysis::levels::Prefer;
use gulfo::data::{Data, NdArray};
use gulfo::library::cell_json;
use gulfo::table::ColType;
use gulfo_browse::Several;
use gulfo_browse::selection::{select_many, text};
use gulfo_render::Crs;
use sha2::{Digest, Sha256};

use super::blocks::{self, Block};
use super::draw::transform;
use super::ogc::edr::POINTS;
use super::params::Params;
use super::rows::Lines;
use super::view::{View, takes};
use super::{geotiff, subset};
use crate::{ApiError, ApiResult, Snapshot};

/// The files an array's data can be had as.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Csv,
    Ndjson,
    GeoTiff,
    Parquet,
    Gulfo,
}

impl Format {
    pub const ALL: [Format; 5] = [Format::Csv, Format::Ndjson, Format::GeoTiff, Format::Parquet, Format::Gulfo];

    pub fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Ndjson => "ndjson",
            Format::GeoTiff => "tif",
            Format::Parquet => "parquet",
            Format::Gulfo => "gulfo",
        }
    }

    pub fn of(file: &str) -> Option<Format> {
        let ext = file.strip_prefix("data.")?;
        Format::ALL.into_iter().find(|f| f.extension() == ext)
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Format::Csv => "text/csv; charset=utf-8",
            Format::Ndjson => "application/x-ndjson",
            Format::GeoTiff => "image/tiff; application=geotiff; profile=cloud-optimized",
            Format::Parquet => PARQUET,
            Format::Gulfo => GULFO,
        }
    }
}

pub const PARQUET: &str = "application/vnd.apache.parquet";
pub const GULFO: &str = "application/vnd.gulfo";

/// Part of an array.
pub struct Part {
    pub view: Arc<View>,
    pub chosen: Several,
    pub level: usize,
    /// Positions along each of the grid's dimensions at `level`, in stored order; or when
    /// there are `points`, those of each point's cell, in the points' order.
    pub spatial: Vec<Vec<usize>>,
    /// The numbers of the points it's of, of those asked for, that are on the grid.
    pub points: Option<Vec<usize>>,
    /// Whether that's all of the grid.
    pub whole: bool,
}

/// How a request wants its answer sent.
#[derive(Clone, Default)]
pub struct Sending {
    /// The bytes it asks for.
    range: Option<String>,
    /// What they must be bytes of, or it wants the whole thing.
    of: Option<String>,
}

impl Sending {
    pub fn new(method: &Method, headers: &HeaderMap) -> Sending {
        let text = |h: header::HeaderName| headers.get(h).and_then(|r| r.to_str().ok()).map(String::from);
        let range = text(header::RANGE).filter(|_| method == Method::GET);
        Sending { range, of: text(header::IF_RANGE) }
    }

    /// The bytes to send of something with the strong tag `etag`, if it has one.
    pub fn range(&self, etag: Option<&str>) -> Option<&str> {
        self.range.as_deref().filter(|_| self.of.is_none() || self.of.as_deref() == etag)
    }
}

impl Part {
    pub fn count(&self) -> usize {
        self.dims().iter().fold(1, |n, d| n.saturating_mul(d.len()))
    }

    /// The positions it has along each dimension: entries, axes, then those of the grid, or
    /// the points.
    pub fn dims(&self) -> Vec<&[usize]> {
        let mut dims = self.across();
        match &self.points {
            Some(p) => dims.push(p),
            None => dims.extend(self.spatial.iter().map(Vec::as_slice)),
        }
        dims
    }

    /// The positions along the dimensions that aren't the grid's.
    fn across(&self) -> Vec<&[usize]> {
        std::iter::once(&self.chosen.entries).chain(&self.chosen.positions).map(Vec::as_slice).collect()
    }

    /// Its stored values, and which of them hold data: of shape (entries, *axes, *spatial).
    pub fn read(&self, s: &Snapshot) -> ApiResult<(NdArray, Vec<bool>)> {
        self.read_block(s, self.level, &self.spatial, &self.dims().iter().map(|d| 0..d.len()).collect())
    }

    /// The same for a block of it, at places `spatial` of `level`.
    pub fn read_block(&self, s: &Snapshot, level: usize, spatial: &[Vec<usize>], block: &Block) -> ApiResult<(NdArray, Vec<bool>)> {
        s.timed()?;
        let v = &self.view;
        let dims = std::iter::once(&self.chosen.entries).chain(&self.chosen.positions).chain(spatial);
        let idx: Vec<Vec<usize>> = dims.zip(block).map(|(d, r)| d[r.clone()].to_vec()).collect();
        let spatial = &idx[idx.len() - spatial.len()..];
        let a = if idx.iter().any(Vec::is_empty) {
            let shape: Vec<usize> = idx.iter().map(Vec::len).collect();
            NdArray::new(shape, gulfo::data::Data::zeroed(v.schema.dtype, 0))?
        } else {
            let read = || v.target.read(&v.array, &idx, level, Prefer::default());
            // a large download would fill the cache with chunks that nobody comes back for
            if self.count() > s.base.cfg.download_block { gulfo::cache::keeping_nothing(read)? } else { read()? }
        };
        let mut ok = a.data.valid(v.schema.fill);
        if let Grid::Regular(g) = &*v.schema.grid
            && let Some(m) = g.mask(level)?
        {
            let width = g.spatial_shape(level).1;
            let inside: Vec<bool> =
                spatial[0].iter().flat_map(|r| spatial[1].iter().map(|c| m[r * width + c]).collect::<Vec<_>>()).collect();
            if !inside.is_empty() {
                ok.iter_mut().zip(inside.iter().cycle()).for_each(|(ok, inside)| *ok &= inside);
            }
        }
        s.timed()?;
        Ok((a, ok))
    }

    /// The stored values of a block of its points, and which of them hold data.
    pub fn read_points(&self, s: &Snapshot, block: &Block) -> ApiResult<(Data, Vec<bool>)> {
        let dtype = self.view.schema.dtype;
        let (chunks, across) = (&self.view.schema.chunks, self.across());
        let (points, ahead) = block.split_last().expect("points are a dimension");
        let n = points.len();
        let total = ahead.iter().map(|r| r.len()).product::<usize>() * n;
        let (mut out, mut ok) = (vec![0; total * dtype.size()], vec![false; total]);
        // read the points of each chunk together, but not the cells between those of others
        let chunk = |i: usize| -> Vec<usize> { self.spatial.iter().zip(&chunks[ahead.len()..]).map(|(p, c)| p[i] / c).collect() };
        let mut groups: BTreeMap<Vec<usize>, Vec<usize>> = BTreeMap::new();
        for i in points.clone() {
            groups.entry(chunk(i)).or_default().push(i);
        }
        for group in groups.values() {
            let spatial: Vec<Vec<usize>> =
                self.spatial.iter().map(|p| group.iter().map(|&i| p[i]).collect::<BTreeSet<_>>().into_iter().collect()).collect();
            let place = |i: usize| {
                self.spatial.iter().zip(&spatial).fold(0, |n, (p, u)| n * u.len() + u.binary_search(&p[i]).expect("it's one of them"))
            };
            let places: Vec<(usize, usize)> = group.iter().map(|&i| (i - points.start, place(i))).collect();
            let size: usize = spatial.iter().map(Vec::len).product();
            let all: Vec<usize> = (0..size).collect();
            let mut dims: Vec<&[usize]> = across.iter().zip(ahead).map(|(d, r)| &d[r.clone()]).collect();
            dims.push(&all);
            let steps = [&chunks[..ahead.len()], &[size]].concat();
            let mut first = 0;
            for b in blocks::in_order(&dims, &steps, Some(ahead.len()), s.base.cfg.download_block) {
                let mut b: Block = b.iter().zip(ahead).map(|(b, r)| r.start + b.start..r.start + b.end).collect();
                b.extend(spatial.iter().map(|u| 0..u.len()));
                let (a, valid) = self.read_block(s, self.level, &spatial, &b)?;
                let (bytes, w) = (a.data.le_bytes(), dtype.size());
                let combinations = valid.len() / size;
                for c in 0..combinations {
                    for &(to, from) in &places {
                        let (to, from) = ((first + c) * n + to, c * size + from);
                        out[to * w..(to + 1) * w].copy_from_slice(&bytes[from * w..(from + 1) * w]);
                        ok[to] = valid[from];
                    }
                }
                first += combinations;
            }
        }
        Ok((Data::from_le_bytes(dtype, &out)?, ok))
    }

    /// The names and values of its dimensions, for each combination of entry and axis
    /// positions, in stored order.
    pub fn combinations(&self) -> Vec<Vec<(String, String)>> {
        let sc = &self.view.schema;
        let cols: Vec<_> = sc.catalog.columns.iter().filter(|c| !matches!(c.ty, ColType::List(_))).collect();
        let mut out: Vec<Vec<(String, String)>> =
            self.chosen.entries.iter().map(|&e| cols.iter().map(|c| (c.name.clone(), text(&cell_json(c, e)))).collect()).collect();
        for (a, at) in sc.axes.iter().zip(&self.chosen.positions) {
            let texts: Vec<String> = at.iter().map(|&i| text(&cell_json(&a.values, i))).collect();
            out = out
                .into_iter()
                .flat_map(|o| {
                    texts.iter().map(move |t| {
                        let mut o = o.clone();
                        o.push((a.name.clone(), t.clone()));
                        o
                    })
                })
                .collect();
        }
        out
    }

    /// A name for a file of it: its dataset, array, an analysis's parameters and the choices
    /// of its dimensions.
    fn filename(&self, f: Format) -> String {
        let v = &self.view;
        let mut parts = vec![v.dataset.clone()];
        // an analysis's one output often has its name
        if v.dataset.rsplit('/').next() != Some(&v.array) {
            parts.push(v.array.clone());
        }
        let is_param = |k: &str| k.starts_with("param_") || takes(&v.record["params"], k);
        for (k, t) in v.given.iter().filter(|(k, _)| is_param(k)).chain(&self.chosen.given) {
            let k = k.strip_prefix("param_").or_else(|| k.strip_prefix("dim_")).unwrap_or(k);
            parts.push(format!("{k}-{}", if t == "*" { "all" } else { t }));
        }
        file_name(&parts.join("_"), f.extension())
    }
}

/// The longest name of a file, without its extension: most file systems allow 255 bytes, and
/// programs add to names.
const LONGEST: usize = 180;

/// `name` in characters that any file system takes. A longer one than `LONGEST` is cut, and
/// ends in a digest of the whole, so that files of different things have different names.
fn file_name(name: &str, extension: &str) -> String {
    let safe = |c: char| match c {
        '/' => '_',
        c if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') => c,
        _ => '-',
    };
    let mut out: String = name.chars().map(safe).collect();
    if out.len() > LONGEST {
        let digest = format!("{:x}", Sha256::digest(name));
        out.truncate(LONGEST - 9);
        out = format!("{out}_{}", &digest[..8]);
    }
    format!("{out}.{extension}")
}

/// The points of `points=x,y;x,y`.
fn places(t: &str) -> ApiResult<Vec<[f64; 2]>> {
    let one = |t: &str| {
        let (x, y) = t.split_once(',')?;
        let of = |t: &str| t.trim().parse::<f64>().ok().filter(|x| x.is_finite());
        Some([of(x)?, of(y)?])
    };
    let at: Option<Vec<_>> = t.trim_end_matches(';').split(';').map(one).collect();
    let at = at.ok_or_else(|| ApiError::bad("points must be x,y;x,y;…"))?;
    if at.len() > POINTS {
        return Err(ApiError::bad(format!("points can name {POINTS} points, not {}", at.len())));
    }
    Ok(at)
}

/// Which of the rows and columns of a level of a regular grid overlap `b`, in its CRS.
pub fn window(t: [f64; 6], shape: (usize, usize), b: [f64; 4]) -> (Vec<usize>, Vec<usize>) {
    let [a, b_, c, d, e, f] = t;
    let det = a * e - b_ * d;
    let mut lim = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for (x, y) in [(b[0], b[1]), (b[0], b[3]), (b[2], b[1]), (b[2], b[3])] {
        let (x, y) = (x - c, y - f);
        let (col, row) = ((e * x - b_ * y) / det, (a * y - d * x) / det);
        lim = [lim[0].min(row), lim[1].min(col), lim[2].max(row), lim[3].max(col)];
    }
    // a box along cells' edges doesn't take in the ones beyond, for all that rounding does
    let span = |lo: f64, hi: f64, n: usize| {
        let (lo, hi) = ((lo + 1e-6).floor().max(0.0), (hi - 1e-6).ceil().min(n as f64));
        if lo < hi { (lo as usize..hi as usize).collect() } else { vec![] }
    };
    (span(lim[0], lim[2], shape.0), span(lim[1], lim[3], shape.1))
}

impl Snapshot {
    /// What `asked` choose of the dimensions of `v`'s array, each of which may have several
    /// values.
    pub(super) fn chosen(&self, v: &View, asked: &[(String, String)], all: bool) -> ApiResult<Several> {
        let asked: Vec<(String, String)> = asked.iter().filter(|(k, _)| !takes(&v.record["params"], k)).cloned().collect();
        let coverage = v.target.coverage(&v.array)?;
        let chosen = select_many(&v.schema, coverage.as_deref(), &asked, all).map_err(ApiError::bad)?;
        match &chosen.missing {
            Some(m) => Err(ApiError::new(StatusCode::NOT_FOUND, "not_found", m.clone())),
            None => Ok(chosen),
        }
    }

    /// What `params` select of `view`'s array.
    pub(super) fn part(&self, view: Arc<View>, p: &Params) -> ApiResult<Part> {
        let v = &view;
        let chosen = self.chosen(v, &p.selection(), p.flag("all"))?;
        let level = p.number("overview")?.unwrap_or(0);
        if level > v.schema.levels {
            return Err(ApiError::bad(format!("overview must be 0 to {}, not {level}", v.schema.levels)));
        }
        let shape = v.schema.grid.spatial_shape(level);
        let bbox = p.numbers::<4>("bbox")?;
        if bbox.is_some_and(|b| b[0] > b[2] || b[1] > b[3]) {
            return Err(ApiError::bad("bbox must be xmin,ymin,xmax,ymax"));
        }
        let crs = p.get("bbox-crs").map_or_else(|| v.crs.clone(), |c| Crs::parse(c.trim_matches(['[', ']'])));
        let ids = p.get("cell").map(|t| t.split(',').map(|x| x.trim().parse::<i64>()).collect::<Result<Vec<_>, _>>());
        let ids = ids.transpose().map_err(|_| ApiError::bad("cell must be cell ids separated by commas"))?;
        let mut spatial: Vec<Vec<usize>> = Vec::new();
        let mut points = None;
        if let Some(t) = p.get("points") {
            if bbox.is_some() || ids.is_some() {
                return Err(ApiError::bad("points choose the cells: leave out bbox and cell"));
            }
            let at = places(t)?;
            let crs = p.get("points-crs").map_or_else(Crs::lon_lat, |c| Crs::parse(c.trim_matches(['[', ']'])));
            let found = self.locate(v, level, &at, &crs)?;
            spatial = (0..shape.len()).map(|k| found.iter().flatten().map(|f| f[k]).collect()).collect();
            points = Some((0..at.len()).filter(|&i| found[i].is_some()).collect());
        } else if let Grid::Regular(g) = &*v.schema.grid {
            if ids.is_some() {
                return Err(ApiError::bad("the cells of a regular grid have no ids: give bbox"));
            }
            match bbox {
                Some(b) => {
                    let b = transform(&crs, &v.crs)?.bbox(b);
                    let w = b.map(|b| window(g.level_transform(level), g.spatial_shape(level), b)).unwrap_or_default();
                    spatial.extend([w.0, w.1]);
                }
                None => spatial.extend(shape.iter().map(|&n| (0..n).collect())),
            }
        } else {
            let (g, only) = v.cells().ok_or_else(|| ApiError::bad("subsets of regular grids can't be downloaded"))?;
            // places in the grid's level, then in what the array has of it
            let mut cells: Option<Vec<usize>> = None;
            if let Some(b) = bbox {
                let c = self.cells(v, level, &crs)?;
                cells = Some(c.meeting(&b).filter(|&i| c.touches(i, &b)).collect());
            }
            if let Some(ids) = ids {
                if level > 0 {
                    return Err(ApiError::bad("cell chooses the grid's own cells, not an overview's"));
                }
                let found = g.find_ids(&ids)?;
                if let Some(k) = found.iter().position(|f| f.is_none_or(|i| only.is_some_and(|o| o.binary_search(&i).is_err()))) {
                    return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found", format!("no cell {}", ids[k])));
                }
                let found: std::collections::HashSet<usize> = found.into_iter().flatten().collect();
                cells = Some(match cells {
                    Some(c) => c.into_iter().filter(|i| found.contains(i)).collect(),
                    None => found.into_iter().collect(),
                });
            }
            spatial.push(match (cells, only) {
                (None, _) => (0..shape[0]).collect(),
                (Some(mut c), only) => {
                    if let Some(o) = only {
                        c = c.into_iter().filter_map(|i| o.binary_search(&i).ok()).collect();
                    }
                    c.sort_unstable();
                    c.dedup();
                    c
                }
            });
        }
        let whole = points.is_none() && spatial.iter().zip(&shape).all(|(s, n)| s.len() == *n);
        let part = Part { chosen, level, spatial, points, whole, view };
        let (n, most) = (part.count(), self.base.cfg.max_download);
        if n > most {
            let m = format!("the download is of {n} values; the limit is {most}: choose fewer, a bbox, or an overview");
            return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "limit", m));
        }
        Ok(part)
    }

    pub(super) fn download(self: &Arc<Self>, view: Arc<View>, format: Format, p: &Params, sending: &Sending) -> ApiResult<Response> {
        if let Some(k) = ["points", "columns", "units"].into_iter().find(|k| p.get(k).is_some())
            && matches!(format, Format::GeoTiff | Format::Gulfo)
        {
            return Err(ApiError::bad(format!("{k} is for files of rows: CSV, NDJSON and Parquet")));
        }
        let part = self.part(view, p)?;
        let name = part.filename(format);
        let mut r = match format {
            Format::Csv | Format::Ndjson => Lines::new(self, part, p, format == Format::Ndjson)?.body().into_response(),
            _ => {
                let key = serde_json::json!([self.revision, format.extension(), part.view.name(), p.0]).to_string();
                let file = self.base.files.or_make(self, &key, |path| match format {
                    Format::GeoTiff => geotiff::write(self, &part, p, path),
                    Format::Gulfo => subset::write(self, &part, p, path),
                    #[cfg(feature = "parquet")]
                    _ => super::parquet::write(self, &part, p, path),
                    #[cfg(not(feature = "parquet"))]
                    _ => Err(ApiError::new(StatusCode::NOT_IMPLEMENTED, "unsupported", "this server was built without Parquet")),
                })?;
                let etag = format!("\"{}{}.{}\"", self.revision, super::TAG, file.name);
                // one that isn't kept is sent whole, rather than made again for each piece
                let range = sending.range(Some(&etag)).filter(|_| file.stays);
                let mut r = pieces(file.len, range, |from, to| file.body(from, to)).map_err(gulfo::Error::from)?;
                r.headers_mut().insert(header::ETAG, HeaderValue::from_str(&etag).expect("ascii"));
                r
            }
        };
        let h = r.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static(format.content_type()));
        h.insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")).expect("ascii"));
        Ok(r)
    }
}

/// The bytes of `b` that a `Range` header asks for, or all of them.
pub(super) fn ranged(b: Bytes, range: Option<&str>) -> Response {
    let of = |from, to| Ok::<_, std::convert::Infallible>(b.slice(from as usize..to as usize).into());
    let Ok(r) = pieces(b.len() as u64, range, of);
    r
}

/// An answer with the part of something `n` bytes long that a `Range` header asks for, or all
/// of it, as `body` has them: one range is answered, and anything else (RFC 9110 §14.2) is as
/// if it weren't there.
fn pieces<E>(n: u64, range: Option<&str>, body: impl FnOnce(u64, u64) -> Result<Body, E>) -> Result<Response, E> {
    let asked = range.and_then(|r| r.trim().strip_prefix("bytes=")).filter(|r| !r.contains(',')).and_then(|r| {
        let (from, to) = r.trim().split_once('-')?;
        Some(match (from.trim(), to.trim()) {
            ("", last) => (n.saturating_sub(last.parse().ok()?), n),
            (from, "") => (from.parse().ok()?, n),
            (from, to) => {
                let (from, to): (u64, u64) = (from.parse().ok()?, to.parse().ok()?);
                if from > to {
                    return None;
                }
                (from, to.saturating_add(1).min(n))
            }
        })
    });
    let length = |n: u64| [(header::CONTENT_LENGTH, HeaderValue::from(n))];
    let mut r = match asked {
        None => (length(n), body(0, n)?).into_response(),
        Some((from, to)) if from < to => {
            let head = [(header::CONTENT_RANGE, format!("bytes {from}-{}/{n}", to - 1))];
            (StatusCode::PARTIAL_CONTENT, head, length(to - from), body(from, to)?).into_response()
        }
        Some(_) => (StatusCode::RANGE_NOT_SATISFIABLE, [(header::CONTENT_RANGE, format!("bytes */{n}"))]).into_response(),
    };
    r.headers_mut().insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        assert_eq!(file_name("a/b_v_year-2020,2030_x-é \"", "csv"), "a_b_v_year-2020-2030_x----.csv");
        let name = |last: &str| file_name(&format!("{}{last}", "x".repeat(400)), "tif");
        assert_eq!(name("a").len(), LONGEST + 4);
        assert_ne!(name("a"), name("b"));
    }

    #[test]
    fn windows() {
        let t = [10.0, 0.0, 100.0, 0.0, -10.0, 200.0];
        assert_eq!(window(t, (5, 6), [110.0, 170.0, 130.0, 190.0]), (vec![1, 2], vec![1, 2]));
        assert_eq!(window(t, (5, 6), [115.0, 0.0, 116.0, 165.0]), (vec![3, 4], vec![1]));
        assert_eq!(window(t, (5, 6), [500.0, 0.0, 600.0, 165.0]).1, Vec::<usize>::new());
        // a grid turned a quarter: rows run along x
        assert_eq!(window([0.0, 10.0, 0.0, 10.0, 0.0, 0.0], (4, 4), [0.0, 10.0, 10.0, 30.0]), (vec![0], vec![1, 2]));
    }

    #[test]
    fn ranges() {
        let of = |r: Option<&str>| {
            let r = ranged(Bytes::from_static(b"0123456789"), r);
            let range = r.headers().get(header::CONTENT_RANGE).map(|v| v.to_str().unwrap().to_string());
            (r.status().as_u16(), range.unwrap_or_default())
        };
        assert_eq!(of(None).0, 200);
        assert_eq!(of(Some("bytes=2-4")), (206, "bytes 2-4/10".into()));
        assert_eq!(of(Some("bytes=8-")), (206, "bytes 8-9/10".into()));
        assert_eq!(of(Some("bytes=-3")), (206, "bytes 7-9/10".into()));
        assert_eq!(of(Some("bytes=-30")), (206, "bytes 0-9/10".into()));
        assert_eq!(of(Some("bytes=5-99")), (206, "bytes 5-9/10".into()));
        assert_eq!(of(Some("bytes=10-")), (416, "bytes */10".into()));
        for r in ["bytes=1-2,4-5", "bytes=4-2", "cells=1-2", "bytes=a-b"] {
            assert_eq!(of(Some(r)).0, 200, "{r}");
        }
    }
}
