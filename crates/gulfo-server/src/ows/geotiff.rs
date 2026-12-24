//! GeoTIFF: a regular grid's cells as they're stored, laid out for reading over HTTP (Cloud
//! Optimized GeoTIFF), with the array's overviews when it holds all of a level.

use std::fs::File;
use std::io::{BufWriter, Seek, Write};
use std::path::Path;

use flate2::write::ZlibEncoder;
use gulfo::Grid;
use gulfo::data::{DType, Data, Scalar};
use gulfo::pool::{deadline, with_deadline};
use gulfo_render::Crs;

use super::blocks;
use super::doc::esc;
use super::download::Part;
use super::parallel::each;
use super::params::Params;
use crate::{ApiError, ApiResult, Snapshot};

const TILE: usize = 512;
/// The value of a GeoKey for a CRS that isn't an EPSG one.
const USER_DEFINED: u16 = 32767;

/// How tiles are compressed. Higher levels take much longer for files little smaller.
#[derive(Clone, Copy)]
enum Compression {
    Zstd,
    Deflate,
}

impl Compression {
    fn of(p: &Params) -> ApiResult<Compression> {
        match p.get("compression").map(str::to_ascii_lowercase).as_deref() {
            None | Some("zstd") => Ok(Compression::Zstd),
            Some("deflate") => Ok(Compression::Deflate),
            Some(c) => Err(ApiError::bad(format!("compression must be zstd or deflate, not {c:?}"))),
        }
    }

    /// Its number in a TIFF.
    fn code(self) -> u16 {
        match self {
            Compression::Zstd => 50000,
            Compression::Deflate => 8,
        }
    }

    fn compress(self, tile: &[u8]) -> std::io::Result<Vec<u8>> {
        match self {
            Compression::Zstd => zstd::bulk::compress(tile, 1),
            Compression::Deflate => {
                let mut out = ZlibEncoder::new(Vec::new(), flate2::Compression::new(4));
                out.write_all(tile)?;
                out.finish()
            }
        }
    }
}

/// One resolution of the file.
struct Image {
    level: usize,
    /// The rows and columns of the level it has.
    spatial: Vec<Vec<usize>>,
    /// Where each tile is and its size: a band's tiles by row, then the next one's.
    tiles: Vec<(u32, u32)>,
}

impl Image {
    fn height(&self) -> usize {
        self.spatial[0].len()
    }

    fn width(&self) -> usize {
        self.spatial[1].len()
    }

    /// The tiles across it and down.
    fn across(&self) -> usize {
        self.width().div_ceil(TILE)
    }

    fn down(&self) -> usize {
        self.height().div_ceil(TILE)
    }
}

/// How cells are written.
struct Cells {
    dtype: DType,
    nodata: Option<Scalar>,
    predictor: u16,
    compression: Compression,
}

/// Write the file at `path`: its directories, with places for what's known at the end, then
/// the tiles, as they're made.
pub fn write(s: &Snapshot, part: &Part, p: &Params, path: &Path) -> ApiResult<()> {
    let v = &part.view;
    let Grid::Regular(g) = &*v.schema.grid else {
        return Err(ApiError::bad(format!("{:?} isn't on a regular grid, so it has no GeoTIFF: use CSV or Parquet", v.name())));
    };
    let compression = Compression::of(p)?;
    let overviews = p.get("overviews").is_none() || p.flag("overviews");
    let bands = part.combinations();
    if bands.len() > usize::from(u16::MAX) {
        return Err(ApiError::bad(format!("a GeoTIFF has at most {} bands, not {}: choose fewer values", u16::MAX, bands.len())));
    }
    let (rows, cols) = (&part.spatial[0], &part.spatial[1]);
    if rows.is_empty() || cols.is_empty() {
        return Err(ApiError::bad("the bbox is outside the array"));
    }
    let image = |level: usize, spatial: Vec<Vec<usize>>| {
        let mut i = Image { level, spatial, tiles: vec![] };
        i.tiles = vec![(0, 0); bands.len() * i.down() * i.across()];
        i
    };
    let mut images = vec![image(part.level, part.spatial.clone())];
    if part.whole && overviews {
        images.extend((part.level + 1..=v.schema.levels).map(|level| {
            let (height, width) = g.spatial_shape(level);
            image(level, vec![(0..height).collect(), (0..width).collect()])
        }));
    }
    let dtype = v.schema.dtype;
    let predictor = match (dtype.is_float(), dtype.size()) {
        (true, _) => 3,
        (_, 8) => 1,
        _ => 2,
    };
    let cells = Cells { dtype, nodata: nodata(s, part, &images)?, predictor, compression };

    let mut head = vec![];
    let [a, b, c, d, e, f] = g.level_transform(part.level);
    let (row, col) = (rows[0] as f64, cols[0] as f64);
    let (c, f) = (c + a * col + b * row, f + d * col + e * row);
    if b == 0.0 && d == 0.0 && a > 0.0 && e < 0.0 {
        head.push(Tag::doubles(33550, &[a, -e, 0.0]));
        head.push(Tag::doubles(33922, &[0.0, 0.0, 0.0, c, f, 0.0]));
    } else {
        head.push(Tag::doubles(34264, &[a, b, 0.0, c, d, e, 0.0, f, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0]));
    }
    head.extend(geokeys(&v.crs.code, g.crs.as_str()));
    head.push(Tag::ascii(42112, &metadata(&bands, v.schema.attrs["units"].as_str())));

    let failed = |e: std::io::Error| ApiError::from(gulfo::Error::from(e));
    let front = directories(&images, bands.len(), &head, &cells);
    let mut out = BufWriter::new(File::create(path).map_err(failed)?);
    out.write_all(&front).map_err(failed)?;
    let mut at = front.len();
    // readers of the whole area start with the coarsest
    for i in images.iter_mut().rev() {
        let blocks = cut(s, part, i);
        let (all_down, all_across) = (i.down(), i.across());
        let Image { level, spatial, tiles: places } = i;
        let (level, spatial) = (*level, &*spatial);
        let lens: Vec<usize> = part.dims().iter().map(|d| d.len()).collect();
        std::thread::scope(|threads| -> ApiResult<()> {
            // one block is read while the last one is compressed
            let (send, blocks_read) = std::sync::mpsc::sync_channel(0);
            let limit = deadline();
            threads.spawn(move || {
                with_deadline(limit, || {
                    for block in blocks {
                        let read = part.read_block(s, level, spatial, &block);
                        let failed = read.is_err();
                        if send.send((block, read)).is_err() || failed {
                            return;
                        }
                    }
                })
            });
            for (block, read) in blocks_read {
                let (data, ok) = read?;
                let lead = block.len() - 2;
                // the block's bands, among all
                let mut of = vec![0];
                for (n, r) in lens[..lead].iter().zip(&block) {
                    of = of.iter().flat_map(|b| r.clone().map(move |i| b * n + i)).collect();
                }
                let (row, col) = (block[lead].start / TILE, block[lead + 1].start / TILE);
                let shape = (block[lead].len(), block[lead + 1].len());
                let data = cells.filled(data.data, &ok);
                let (down, across) = (shape.0.div_ceil(TILE), shape.1.div_ceil(TILE));
                for (k, t) in tiles(s, &data, of.len(), shape, &cells)?.into_iter().enumerate() {
                    let (band, r, c) = (of[k / (down * across)], row + k / across % down, col + k % across);
                    places[(band * all_down + r) * all_across + c] = (at as u32, t.len() as u32);
                    at += t.len();
                    if u32::try_from(at).is_err() {
                        return Err(ApiError::new(
                            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
                            "limit",
                            "the GeoTIFF is over 4 GB: choose less",
                        ));
                    }
                    out.write_all(&t).map_err(failed)?;
                }
            }
            Ok(())
        })?;
    }
    let last = directories(&images, bands.len(), &head, &cells);
    debug_assert_eq!(last.len(), front.len());
    out.rewind().map_err(failed)?;
    out.write_all(&last).map_err(failed)?;
    out.flush().map_err(failed)
}

/// The blocks an image of `part` is read in, of whole tiles.
fn cut(s: &Snapshot, part: &Part, i: &Image) -> Vec<blocks::Block> {
    let lead = part.chosen.positions.len() + 1;
    let mut lens: Vec<usize> = part.dims().iter().map(|d| d.len()).collect();
    lens.splice(lead.., [i.height(), i.width()]);
    let mut natural = part.view.schema.chunks.clone();
    natural[lead..].iter_mut().for_each(|c| *c = c.next_multiple_of(TILE));
    let mut least = vec![1; lens.len()];
    least[lead..].fill(TILE);
    blocks::boxes(&lens, &natural, &least, s.base.cfg.download_block)
}

/// The value that says a cell is missing; None when none are and the array has no value for
/// it.
fn nodata(s: &Snapshot, part: &Part, images: &[Image]) -> ApiResult<Option<Scalar>> {
    let sc = &part.view.schema;
    let dtype = sc.dtype;
    if sc.fill.is_some() {
        return Ok(sc.fill);
    }
    if dtype.is_float() {
        return Ok(Some(Scalar::Float(f64::NAN)));
    }
    // only the grid says where there's no data
    let Grid::Regular(g) = &*sc.grid else { return Ok(None) };
    let mut missing = false;
    for i in images {
        if let Some(m) = g.mask(i.level)? {
            let width = g.spatial_shape(i.level).1;
            missing |= i.spatial[0].iter().any(|r| i.spatial[1].iter().any(|c| !m[r * width + c]));
        }
    }
    if !missing {
        return Ok(None);
    }
    let (lo, hi) = match dtype {
        DType::Bool => return Ok(Some(Scalar::UInt(255))),
        DType::Int8 => (i8::MIN.into(), i8::MAX.into()),
        DType::Int16 => (i16::MIN.into(), i16::MAX.into()),
        DType::Int32 => (i32::MIN.into(), i32::MAX.into()),
        DType::Int64 => (i64::MIN.into(), i64::MAX.into()),
        DType::UInt8 => (0, u8::MAX.into()),
        DType::UInt16 => (0, u16::MAX.into()),
        DType::UInt32 => (0, u32::MAX.into()),
        _ => (0, i128::from(u64::MAX)),
    };
    // a value no cell has: the lowest, or one of the highest
    let mut low = false;
    let mut high = vec![false; (hi - lo + 1).min(1 << 16) as usize];
    for i in images {
        for block in cut(s, part, i) {
            let (data, ok) = part.read_block(s, i.level, &i.spatial, &block)?;
            for (k, _) in ok.iter().enumerate().filter(|(_, ok)| **ok) {
                let x = match data.data.scalar(k) {
                    Scalar::UInt(x) => i128::from(x),
                    x => i128::from(x.as_i64()),
                };
                low |= x == lo;
                if let Some(h) = usize::try_from(hi - x).ok().and_then(|k| high.get_mut(k)) {
                    *h = true;
                }
            }
        }
    }
    let free = match high.iter().position(|used| !used) {
        Some(k) if k > 0 && !low => lo,
        Some(k) => hi - k as i128,
        None if !low => lo,
        None => return Err(ApiError::bad("the cells use too many of their type's values to find one to mark missing ones: use CSV")),
    };
    Ok(Some(i64::try_from(free).map_or(Scalar::UInt(free as u64), Scalar::Int)))
}

impl Cells {
    /// `data` as it's written: with the value for missing cells where there's no data.
    fn filled(&self, mut data: Data, ok: &[bool]) -> Data {
        let x = self.nodata.unwrap_or(Scalar::UInt(0));
        if let Data::Bool(v) = &data {
            // GeoTIFF has bytes for them
            let x = x.as_f64() as u8;
            return Data::UInt8(v.iter().zip(ok).map(|(&b, &ok)| if ok { b } else { x }).collect());
        }
        if self.nodata.is_some() {
            data.mask_with(ok, x);
        }
        data
    }
}

/// What each band is, as GDAL reads it.
fn metadata(bands: &[Vec<(String, String)>], units: Option<&str>) -> String {
    let mut out = String::from("<GDALMetadata>\n");
    // a description says what tells the bands apart
    let differs = |k: usize| bands.iter().any(|b| b[k].1 != bands[0][k].1);
    let telling: Vec<usize> = (0..bands[0].len()).filter(|&k| bands.len() == 1 || differs(k)).collect();
    for (i, b) in bands.iter().enumerate() {
        let name: Vec<String> = telling.iter().map(|&k| format!("{}={}", b[k].0, b[k].1)).collect();
        if !name.is_empty() {
            out += &format!("  <Item name=\"DESCRIPTION\" sample=\"{i}\" role=\"description\">{}</Item>\n", esc(&name.join(", ")));
        }
        for (k, x) in b {
            out += &format!("  <Item name=\"{}\" sample=\"{i}\">{}</Item>\n", esc(k), esc(x));
        }
        if let Some(u) = units {
            out += &format!("  <Item name=\"UNITTYPE\" sample=\"{i}\" role=\"unittype\">{}</Item>\n", esc(u));
        }
    }
    out + "</GDALMetadata>\n"
}

/// The CRS, by its EPSG code or, for one without, its name.
fn geokeys(code: &str, crs: &str) -> Vec<Tag> {
    let epsg = Crs::epsg_named(crs);
    let geographic = Crs::parse(code).is_geographic() || gulfo::grid::is_geographic_crs(crs);
    let mut keys: Vec<[u16; 4]> = vec![[1024, 0, 1, if geographic { 2 } else { 1 }], [1025, 0, 1, 1]];
    let mut text = String::new();
    if epsg.is_none() {
        let name = serde_json::from_str::<serde_json::Value>(crs).ok().and_then(|v| v["name"].as_str().map(String::from));
        text = name.unwrap_or_else(|| crs.to_string()).chars().filter(|c| c.is_ascii() && *c != '|').take(1000).collect::<String>() + "|";
        keys.push([1026, 34737, text.len() as u16, 0]);
    }
    keys.push([if geographic { 2048 } else { 3072 }, 0, 1, epsg.unwrap_or(USER_DEFINED)]);
    let head = [1, 1, 0, keys.len() as u16];
    let all: Vec<u16> = head.into_iter().chain(keys.into_iter().flatten()).collect();
    let mut out = vec![Tag::shorts(34735, &all)];
    if !text.is_empty() {
        out.push(Tag::ascii(34737, &text));
    }
    out
}

/// An entry of a TIFF directory.
#[derive(Clone)]
struct Tag {
    id: u16,
    kind: u16,
    count: u32,
    bytes: Vec<u8>,
}

impl Tag {
    fn shorts(id: u16, v: &[u16]) -> Tag {
        Tag { id, kind: 3, count: v.len() as u32, bytes: v.iter().flat_map(|x| x.to_le_bytes()).collect() }
    }

    fn longs(id: u16, v: &[u32]) -> Tag {
        Tag { id, kind: 4, count: v.len() as u32, bytes: v.iter().flat_map(|x| x.to_le_bytes()).collect() }
    }

    fn doubles(id: u16, v: &[f64]) -> Tag {
        Tag { id, kind: 12, count: v.len() as u32, bytes: v.iter().flat_map(|x| x.to_le_bytes()).collect() }
    }

    fn ascii(id: u16, s: &str) -> Tag {
        let bytes = [s.as_bytes(), &[0]].concat();
        Tag { id, kind: 2, count: bytes.len() as u32, bytes }
    }

    /// Bytes it takes after its directory, whose entries hold up to four themselves.
    fn outside(&self) -> usize {
        if self.bytes.len() > 4 { self.bytes.len().next_multiple_of(2) } else { 0 }
    }
}

/// The front of the file: the directory of each image, the finest first.
fn directories(images: &[Image], bands: usize, head: &[Tag], cells: &Cells) -> Vec<u8> {
    let dtype = cells.dtype;
    let format = if dtype.is_float() {
        3
    } else if matches!(dtype, DType::Int8 | DType::Int16 | DType::Int32 | DType::Int64) {
        2
    } else {
        1
    };
    let mut dirs: Vec<Vec<Tag>> = vec![];
    for (k, i) in images.iter().enumerate() {
        let (offsets, sizes): (Vec<u32>, Vec<u32>) = i.tiles.iter().copied().unzip();
        let mut d = vec![
            Tag::longs(254, &[u32::from(k > 0)]),
            Tag::longs(256, &[i.width() as u32]),
            Tag::longs(257, &[i.height() as u32]),
            Tag::shorts(258, &vec![dtype.size() as u16 * 8; bands]),
            Tag::shorts(259, &[cells.compression.code()]),
            Tag::shorts(262, &[1]),
            Tag::shorts(277, &[bands as u16]),
            Tag::shorts(284, &[if bands > 1 { 2 } else { 1 }]),
            Tag::shorts(317, &[cells.predictor]),
            Tag::shorts(322, &[TILE as u16]),
            Tag::shorts(323, &[TILE as u16]),
            Tag::longs(324, &offsets),
            Tag::longs(325, &sizes),
            Tag::shorts(339, &vec![format; bands]),
        ];
        if bands > 1 {
            d.push(Tag::shorts(338, &vec![0; bands - 1]));
        }
        if let Some(n) = cells.nodata {
            let t = match n {
                Scalar::Float(x) if x.is_nan() => "nan".into(),
                Scalar::Float(x) => format!("{x:?}"),
                Scalar::UInt(x) => x.to_string(),
                x => x.as_i64().to_string(),
            };
            d.push(Tag::ascii(42113, &t));
        }
        if k == 0 {
            d.extend(head.iter().cloned());
        }
        d.sort_by_key(|t| t.id);
        dirs.push(d);
    }
    let size = |d: &[Tag]| 2 + d.len() * 12 + 4 + d.iter().map(Tag::outside).sum::<usize>();
    let mut out = vec![];
    out.extend(b"II*\0");
    out.extend(8u32.to_le_bytes());
    for (k, d) in dirs.iter().enumerate() {
        let start = out.len();
        let mut outside = start + 2 + d.len() * 12 + 4;
        out.extend((d.len() as u16).to_le_bytes());
        for t in d {
            out.extend(t.id.to_le_bytes());
            out.extend(t.kind.to_le_bytes());
            out.extend(t.count.to_le_bytes());
            if t.outside() == 0 {
                let mut b = t.bytes.clone();
                b.resize(4, 0);
                out.extend(b);
            } else {
                out.extend((outside as u32).to_le_bytes());
                outside += t.outside();
            }
        }
        let next = if k + 1 < dirs.len() { start + size(d) } else { 0 };
        out.extend((next as u32).to_le_bytes());
        for t in d.iter().filter(|t| t.outside() > 0) {
            out.extend(&t.bytes);
            out.resize(out.len() + t.outside() - t.bytes.len(), 0);
        }
    }
    out
}

/// The tiles of a block of cells, compressed, in the order of an image's.
fn tiles(s: &Snapshot, data: &Data, bands: usize, (height, width): (usize, usize), cells: &Cells) -> ApiResult<Vec<Vec<u8>>> {
    let (down, across) = (height.div_ceil(TILE), width.div_ceil(TILE));
    let size = data.dtype().size();
    let bytes = data.le_bytes();
    let pad = match cells.nodata {
        Some(n) => Data::from_scalars(data.dtype(), &[n]).to_le_bytes(),
        None => vec![0; size],
    };
    let one = |k: usize| -> ApiResult<Vec<u8>> {
        s.timed()?;
        let (band, row, col) = (k / (down * across), k / across % down, k % across);
        let mut tile = Vec::with_capacity(TILE * TILE * size);
        for r in row * TILE..(row + 1) * TILE {
            let from = tile.len();
            if r < height {
                let start = (band * height + r) * width;
                tile.extend(&bytes[(start + col * TILE) * size..(start + ((col + 1) * TILE).min(width)) * size]);
            }
            while tile.len() < from + TILE * size {
                tile.extend(&pad);
            }
            predict(&mut tile[from..], size, cells.predictor);
        }
        Ok(cells.compression.compress(&tile).map_err(gulfo::Error::from)?)
    };
    each(bands * down * across, one)
}

/// Store a row as differences between neighbours (TIFF predictors 2 and 3), which compress
/// better.
fn predict(line: &mut [u8], size: usize, predictor: u16) {
    match (predictor, size) {
        (2, 1) => (1..line.len()).rev().for_each(|i| line[i] = line[i].wrapping_sub(line[i - 1])),
        (2, 2) => differences::<2>(line, |a, b| u16::from_le_bytes(a).wrapping_sub(u16::from_le_bytes(b)).to_le_bytes()),
        (2, 4) => differences::<4>(line, |a, b| u32::from_le_bytes(a).wrapping_sub(u32::from_le_bytes(b)).to_le_bytes()),
        (3, _) => {
            // the numbers' first bytes together, then their second ones, …
            let n = line.len() / size;
            let mut planes = vec![0; line.len()];
            for (i, x) in line.chunks_exact(size).enumerate() {
                for (k, b) in x.iter().rev().enumerate() {
                    planes[k * n + i] = *b;
                }
            }
            (1..planes.len()).rev().for_each(|i| planes[i] = planes[i].wrapping_sub(planes[i - 1]));
            line.copy_from_slice(&planes);
        }
        _ => {}
    }
}

fn differences<const N: usize>(line: &mut [u8], minus: impl Fn([u8; N], [u8; N]) -> [u8; N]) {
    let at = |l: &[u8], i: usize| <[u8; N]>::try_from(&l[i * N..(i + 1) * N]).expect("N bytes");
    for i in (1..line.len() / N).rev() {
        let d = minus(at(line, i), at(line, i - 1));
        line[i * N..(i + 1) * N].copy_from_slice(&d);
    }
}
