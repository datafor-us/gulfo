//! Low-level container: header, typed records, footer, trailer, journal (SPEC §2, §4.3, §6, §7).

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::error::{Result, bail, format_err};

pub const MAGIC: &[u8; 8] = b"GULF\x00\r\n\x1a";
pub const TRAILER_MAGIC: &[u8; 8] = b"GULF_END";
pub const VERSION: (u16, u16) = (0, 1);
pub const HEADER_SIZE: u64 = 64;
pub const RECORD_HEADER_SIZE: u64 = 16;
pub const TRAILER_SIZE: u64 = 32;
/// Header flag bits this implementation supports (SPEC §2.6): none are defined yet.
pub const SUPPORTED_FLAGS: u32 = 0;
/// Cap on the nesting depth of JSON read from a file (SPEC §6.3).
pub const MAX_JSON_DEPTH: usize = 64;

/// Caps on what a reader decodes from one object of a file (SPEC §6.3), so that a hostile
/// file fails instead of exhausting memory. Files over them are rejected; raise them with
/// `set_limits` for files you trust that need more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Decoded bytes of the manifest, a table header or other JSON (default 256 MiB).
    pub json_bytes: usize,
    /// Decoded bytes of one table, estimated as 8 bytes per value (default 2 GiB).
    pub table_bytes: usize,
    /// Decoded bytes of one chunk (default 1 GiB).
    pub chunk_bytes: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { json_bytes: 256 << 20, table_bytes: 2 << 30, chunk_bytes: 1 << 30 }
    }
}

static LIMITS: Mutex<Option<Limits>> = Mutex::new(None);

/// Set the process-wide reader limits.
pub fn set_limits(l: Limits) {
    *LIMITS.lock().unwrap() = Some(l);
}

/// The process-wide reader limits.
pub fn limits() -> Limits {
    LIMITS.lock().unwrap().unwrap_or_default()
}
const SCAN_BLOCK: u64 = 1 << 20;

/// A record's location: offset and full length (record header included).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ref {
    pub offset: u64,
    pub length: u64,
}

impl Ref {
    pub fn new(offset: u64, length: u64) -> Ref {
        Ref { offset, length }
    }

    pub fn from_json(v: &Value) -> Result<Ref> {
        let get = |k: &str| v.get(k).and_then(Value::as_u64).ok_or_else(|| format_err(format!("bad ref {v}")));
        Ok(Ref { offset: get("offset")?, length: get("length")? })
    }

    /// The ref under `key` of a JSON object; None when missing or null.
    pub fn opt(v: &Value, key: &str) -> Result<Option<Ref>> {
        match v.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(r) => Ref::from_json(r).map(Some),
        }
    }

    pub fn to_json(self) -> Value {
        json!({"offset": self.offset, "length": self.length})
    }
}

/// The fixed 64-byte header (SPEC §2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub major: u16,
    pub minor: u16,
    pub flags: u32,
    pub footer_offset: u64,
    pub footer_length: u64,
    pub footer_crc: u32,
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

pub fn unpack_header(b: &[u8]) -> Result<Header> {
    if b.len() < HEADER_SIZE as usize || &b[..8] != MAGIC {
        bail!("not a Gulfo file (bad magic)");
    }
    let h = Header {
        major: u16_at(b, 8),
        minor: u16_at(b, 10),
        flags: u32_at(b, 12),
        footer_offset: u64_at(b, 16),
        footer_length: u64_at(b, 24),
        footer_crc: u32_at(b, 32),
    };
    if h.major != VERSION.0 {
        bail!("unsupported major version {}", h.major);
    }
    if h.flags & !SUPPORTED_FLAGS != 0 {
        bail!("unsupported required flags {:#x}", h.flags & !SUPPORTED_FLAGS);
    }
    Ok(h)
}

pub fn pack_header(footer_offset: u64, footer_length: u64, footer_crc: u32) -> [u8; 64] {
    let mut h = [0u8; 64];
    h[..8].copy_from_slice(MAGIC);
    h[8..10].copy_from_slice(&VERSION.0.to_le_bytes());
    h[10..12].copy_from_slice(&VERSION.1.to_le_bytes());
    h[16..24].copy_from_slice(&footer_offset.to_le_bytes());
    h[24..32].copy_from_slice(&footer_length.to_le_bytes());
    h[32..36].copy_from_slice(&footer_crc.to_le_bytes());
    h
}

/// A record's FourCC, payload length and CRC.
pub fn unpack_record_header(b: &[u8]) -> ([u8; 4], u64, u32) {
    (b[..4].try_into().unwrap(), u64_at(b, 4), u32_at(b, 12))
}

/// Split a whole record into its type and payload, checking the CRC if `verify`.
pub fn unpack_record(b: &[u8], verify: bool) -> Result<([u8; 4], &[u8])> {
    if b.len() < RECORD_HEADER_SIZE as usize {
        bail!("truncated record");
    }
    let (rtype, n, crc) = unpack_record_header(b);
    let start = RECORD_HEADER_SIZE as usize;
    if (b.len() - start) as u64 != n {
        bail!("truncated record");
    }
    let payload = &b[start..];
    if verify && crc32fast::hash(payload) != crc {
        bail!("CRC mismatch in {:?} record", String::from_utf8_lossy(&rtype));
    }
    Ok((rtype, payload))
}

pub fn pack_record(rtype: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + payload.len());
    out.extend_from_slice(rtype);
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// The key at the start of a CHNK or SLCE payload (SPEC §2.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkKey {
    pub array_id: u16,
    pub level: u8,
    pub coords: Vec<u32>,
}

fn parse_key(p: &[u8], n_extra: usize) -> Result<(ChunkKey, Vec<u32>, usize)> {
    if p.len() < 4 {
        bail!("truncated chunk key");
    }
    let nd = p[3] as usize;
    let end = 4 + 4 * nd * (1 + n_extra);
    if p.len() < end + 1 {
        bail!("truncated chunk key");
    }
    let v: Vec<u32> = (0..nd * (1 + n_extra)).map(|i| u32_at(p, 4 + 4 * i)).collect();
    let key = ChunkKey { array_id: u16_at(p, 0), level: p[2], coords: v[..nd].to_vec() };
    Ok((key, v[nd..].to_vec(), end))
}

/// CHNK payload -> (key, pipeline index, encoded data).
pub fn parse_chunk_payload(p: &[u8]) -> Result<(ChunkKey, usize, &[u8])> {
    let (key, _, o) = parse_key(p, 0)?;
    Ok((key, p[o] as usize, &p[o + 1..]))
}

/// A parsed SLCE payload: a box in chunk-local coordinates.
pub struct SlicePayload<'a> {
    pub key: ChunkKey,
    pub box_start: Vec<usize>,
    pub box_shape: Vec<usize>,
    pub pipeline: usize,
    pub data: &'a [u8],
}

pub fn parse_slice_payload(p: &[u8]) -> Result<SlicePayload<'_>> {
    let (key, rest, o) = parse_key(p, 2)?;
    let nd = key.coords.len();
    Ok(SlicePayload {
        box_start: rest[..nd].iter().map(|&x| x as usize).collect(),
        box_shape: rest[nd..].iter().map(|&x| x as usize).collect(),
        key,
        pipeline: p[o] as usize,
        data: &p[o + 1..],
    })
}

impl SlicePayload<'_> {
    /// Check that the box lies inside a chunk of shape `chunk` (SPEC §6.3).
    pub fn check_box(&self, chunk: &[usize]) -> Result<()> {
        let inside = self.box_start.len() == chunk.len()
            && self.box_shape.len() == chunk.len()
            && (0..chunk.len()).all(|a| self.box_start[a].checked_add(self.box_shape[a]).is_some_and(|e| e <= chunk[a]));
        if !inside {
            bail!("slice box {:?} at {:?} outside chunk shape {chunk:?}", self.box_shape, self.box_start);
        }
        Ok(())
    }
}

pub fn chunk_payload(array_id: u16, level: u8, coords: &[u32], pipeline: u8, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + 4 * coords.len() + data.len());
    out.extend_from_slice(&array_id.to_le_bytes());
    out.push(level);
    out.push(coords.len() as u8);
    for c in coords {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out.push(pipeline);
    out.extend_from_slice(data);
    out
}

/// SLCE payload: chunk key, box start and shape (chunk-local), pipeline index, data.
pub fn slice_payload(array_id: u16, level: u8, coords: &[u32], start: &[u32], shape: &[u32], pipeline: u8, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + 12 * coords.len() + data.len());
    out.extend_from_slice(&array_id.to_le_bytes());
    out.push(level);
    out.push(coords.len() as u8);
    for c in coords.iter().chain(start).chain(shape) {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out.push(pipeline);
    out.extend_from_slice(data);
    out
}

/// Manifest and record JSON: keys sorted, no whitespace. Non-finite numbers can't be held in
/// a `Value`; callers store them as the strings "NaN", "Infinity" and "-Infinity".
/// JSON for container records (manifest, grid and schema records): keys sorted, so equal
/// content gives equal bytes.
pub fn dumps(v: &Value) -> Vec<u8> {
    let mut out = String::new();
    py_json(v, true, &mut out);
    out.into_bytes()
}

/// JSON with keys in insertion order (table headers).
pub fn dumps_ordered(v: &Value) -> Vec<u8> {
    let mut out = String::new();
    py_json(v, false, &mut out);
    out.into_bytes()
}

/// Python's `json.dumps(v, separators=(",", ":"), sort_keys=sorted)`: ASCII output with
/// `\uXXXX` escapes, and floats as Python's `repr`.
fn py_json(v: &Value, sorted: bool, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => out.push_str(&i.to_string()),
            (_, Some(u), _) => out.push_str(&u.to_string()),
            (_, _, Some(f)) => out.push_str(&py_float(f)),
            _ => out.push_str(&n.to_string()),
        },
        Value::String(s) => py_string(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                py_json(x, sorted, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            if sorted {
                keys.sort(); // UTF-8 byte order is code point order, as Python sorts str
            }
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                py_string(k, out);
                out.push(':');
                py_json(&m[k], sorted, out);
            }
            out.push('}');
        }
    }
}

fn py_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{u:04x}"));
                }
            }
        }
    }
    out.push('"');
}

/// Python's `repr` of a float: the shortest digits that round-trip, positional for decimal
/// exponents -4..16 (with ".0" when integral), otherwise `d.ddde+XX`.
fn py_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let sci = format!("{f:e}"); // shortest round-trip digits, e.g. "-1.5e16"
    let (mant, exp) = sci.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let (sign, mant) = mant.strip_prefix('-').map_or(("", mant), |m| ("-", m));
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    if (-4..16).contains(&exp) {
        let n = digits.len() as i32;
        let body = if exp < 0 {
            format!("0.{}{digits}", "0".repeat((-exp - 1) as usize))
        } else if exp + 1 >= n {
            format!("{digits}{}.0", "0".repeat((exp + 1 - n) as usize))
        } else {
            format!("{}.{}", &digits[..(exp + 1) as usize], &digits[(exp + 1) as usize..])
        };
        format!("{sign}{body}")
    } else {
        let m = if digits.len() > 1 { format!("{}.{}", &digits[..1], &digits[1..]) } else { digits };
        format!("{sign}{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    }
}

/// The content of exactly one zstd frame with no dictionary and nothing after it (SPEC §2),
/// failing once it would exceed `max` bytes (SPEC §6.3).
pub fn zstd_decompress_max(b: &[u8], max: usize) -> Result<Vec<u8>> {
    if b.len() < 4 || u32_at(b, 0) != 0xFD2F_B528 {
        bail!("zstd data is not a zstd frame");
    }
    match zstd::zstd_safe::find_frame_compressed_size(b) {
        Ok(n) if n == b.len() => {}
        Ok(_) => bail!("zstd data must be exactly one frame"),
        Err(e) => bail!("zstd: {}", zstd::zstd_safe::get_error_name(e)),
    }
    let hint = match zstd::zstd_safe::get_frame_content_size(b) {
        Ok(Some(n)) if n > max as u64 => bail!("zstd frame of {n} bytes exceeds the limit of {max}"),
        Ok(Some(n)) => n as usize,
        _ => 0,
    };
    if hint > 0 {
        // the frame gives its size: decode it in one call into the output, with this
        // thread's context
        thread_local! {
            static DCTX: std::cell::RefCell<zstd::zstd_safe::DCtx<'static>> = std::cell::RefCell::new(zstd::zstd_safe::DCtx::create());
        }
        let mut out = Vec::with_capacity(hint);
        DCTX.with(|d| d.borrow_mut().decompress(&mut out, b))
            .map_err(|e| format_err(format!("zstd: {}", zstd::zstd_safe::get_error_name(e))))?;
        if out.len() != hint {
            bail!("zstd frame holds {} bytes, expected {hint}", out.len());
        }
        return Ok(out);
    }
    let mut out = Vec::new();
    let dec = zstd::stream::read::Decoder::with_buffer(b).map_err(|e| format_err(format!("zstd: {e}")))?.single_frame();
    dec.take(max as u64 + 1).read_to_end(&mut out).map_err(|e| format_err(format!("zstd: {e}")))?;
    if out.len() > max {
        bail!("zstd frame exceeds the limit of {max} bytes");
    }
    Ok(out)
}

/// The content of one zstd frame that must decode to exactly `n` bytes.
pub fn zstd_decompress_exact(b: &[u8], n: usize) -> Result<Vec<u8>> {
    let out = zstd_decompress_max(b, n)?;
    if out.len() != n {
        bail!("zstd frame holds {} bytes, expected {n}", out.len());
    }
    Ok(out)
}

/// The content of one zstd frame of JSON, capped at `Limits::json_bytes`.
pub fn zstd_decompress(b: &[u8]) -> Result<Vec<u8>> {
    zstd_decompress_max(b, limits().json_bytes)
}

/// Parse JSON read from a file, rejecting deeper nesting than `MAX_JSON_DEPTH` (SPEC §6.3).
pub fn parse_json(b: &[u8]) -> Result<Value> {
    let (mut depth, mut max, mut in_str, mut esc) = (0usize, 0usize, false, false);
    for &c in b {
        if in_str {
            match (esc, c) {
                (true, _) => esc = false,
                (false, b'\\') => esc = true,
                (false, b'"') => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            b'"' => in_str = true,
            b'[' | b'{' => {
                depth += 1;
                max = max.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    if max > MAX_JSON_DEPTH {
        bail!("JSON nested deeper than {MAX_JSON_DEPTH} levels");
    }
    Ok(serde_json::from_slice(b)?)
}

// --- sources --------------------------------------------------------------------------------

/// Random-access reads from a file or other byte source.
pub trait Source: Send + Sync {
    fn size(&self) -> u64;
    /// Up to `length` bytes at `offset`; fewer at the end of the source.
    fn read_at(&self, offset: u64, length: u64) -> Result<Vec<u8>>;

    /// Several ranges; remote sources may merge and parallelise them.
    fn read_many(&self, ranges: &[Ref]) -> Result<Vec<Vec<u8>>> {
        ranges.iter().map(|r| self.read_at(r.offset, r.length)).collect()
    }

    /// Whether reads are remote requests: such sources trust a valid trailer (one less
    /// read on open), and chunk reads are batched through `read_many`.
    fn remote(&self) -> bool {
        false
    }

    /// Reads and requests so far, for benchmarking (zero for sources that don't count).
    fn stats(&self) -> IoStats {
        IoStats::default()
    }
}

/// I/O counters of a source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoStats {
    /// Ranges asked for.
    pub reads: u64,
    /// Reads actually issued (HTTP requests or `pread` calls), after caching and merging.
    pub requests: u64,
    /// Bytes those requests returned.
    pub bytes_read: u64,
}

impl std::ops::AddAssign for IoStats {
    fn add_assign(&mut self, o: IoStats) {
        self.reads += o.reads;
        self.requests += o.requests;
        self.bytes_read += o.bytes_read;
    }
}

/// A local file.
pub struct FileSource {
    file: fs::File,
    size: u64,
    reads: AtomicU64,
    bytes_read: AtomicU64,
}

impl FileSource {
    pub fn open(path: impl AsRef<Path>) -> Result<FileSource> {
        let file = fs::File::open(path)?;
        let size = file.metadata()?.len();
        Ok(FileSource { file, size, reads: AtomicU64::new(0), bytes_read: AtomicU64::new(0) })
    }
}

#[cfg(unix)]
fn pread(f: &fs::File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(f, buf, off)
}

#[cfg(windows)]
fn pread(f: &fs::File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(f, buf, off)
}

// elsewhere (WebAssembly), through the file's cursor
#[cfg(not(any(unix, windows)))]
fn pread(mut f: &fs::File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    use std::io::{Read, Seek};
    f.seek(std::io::SeekFrom::Start(off))?;
    f.read(buf)
}

impl Source for FileSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, offset: u64, length: u64) -> Result<Vec<u8>> {
        let n = length.min(self.size.saturating_sub(offset)) as usize;
        let mut buf = vec![0u8; n];
        let mut done = 0;
        while done < n {
            let k = pread(&self.file, &mut buf[done..], offset + done as u64)?;
            if k == 0 {
                break;
            }
            done += k;
        }
        buf.truncate(done);
        self.reads.fetch_add(1, Relaxed);
        self.bytes_read.fetch_add(done as u64, Relaxed);
        Ok(buf)
    }

    fn stats(&self) -> IoStats {
        let reads = self.reads.load(Relaxed);
        IoStats { reads, requests: reads, bytes_read: self.bytes_read.load(Relaxed) }
    }
}

/// An in-memory source.
impl Source for Vec<u8> {
    fn size(&self) -> u64 {
        self.len() as u64
    }

    fn read_at(&self, offset: u64, length: u64) -> Result<Vec<u8>> {
        let lo = (offset as usize).min(self.len());
        let hi = (offset.saturating_add(length) as usize).min(self.len());
        Ok(self[lo..hi].to_vec())
    }
}

/// Check that `r` lies after the header and inside a source of `size` bytes (SPEC §6.3).
pub fn check_ref(r: Ref, size: u64) -> Result<()> {
    if r.offset < HEADER_SIZE || r.length < RECORD_HEADER_SIZE || r.offset.checked_add(r.length).is_none_or(|e| e > size) {
        bail!("reference {{offset: {}, length: {}}} lies outside the file", r.offset, r.length);
    }
    Ok(())
}

/// Check a whole record read through reference `r`: its type is `rtype`, its length is the
/// reference's, and its CRC holds (SPEC §2.2). Returns the payload.
pub fn check_record<'a>(b: &'a [u8], r: Ref, rtype: &[u8; 4]) -> Result<&'a [u8]> {
    if b.len() < RECORD_HEADER_SIZE as usize {
        bail!("record at {} is truncated", r.offset);
    }
    let (t, n, _) = unpack_record_header(b);
    if &t != rtype {
        bail!("record at {} is {:?}, expected {:?}", r.offset, String::from_utf8_lossy(&t), String::from_utf8_lossy(rtype));
    }
    if n.checked_add(RECORD_HEADER_SIZE) != Some(r.length) {
        bail!("record at {} has length {}, but its reference says {}", r.offset, n.saturating_add(RECORD_HEADER_SIZE), r.length);
    }
    Ok(unpack_record(b, true)?.1)
}

/// The payload of the record of type `rtype` at `r`, checked as `check_record` does.
pub fn read_typed(src: &dyn Source, r: Ref, rtype: &[u8; 4]) -> Result<Vec<u8>> {
    check_ref(r, src.size())?;
    let b = src.read_at(r.offset, r.length)?;
    Ok(check_record(&b, r, rtype)?.to_vec())
}

/// The payloads of several BLOBs, read together.
pub(crate) fn read_records<const N: usize>(src: &dyn Source, refs: [Ref; N]) -> Result<[Vec<u8>; N]> {
    refs.iter().try_for_each(|&r| check_ref(r, src.size()))?;
    let mut out = src.read_many(&refs)?;
    for (b, &r) in out.iter_mut().zip(&refs) {
        *b = check_record(b, r, b"BLOB")?.to_vec();
    }
    Ok(out.try_into().expect("one for each"))
}

/// The payload of the BLOB at `r`, checked as `check_record` does.
pub fn read_record(src: &dyn Source, r: Ref) -> Result<Vec<u8>> {
    read_typed(src, r, b"BLOB")
}

// --- footer lookup -------------------------------------------------------------------------

/// A trailer (SPEC §2.1): the footer it points at and the commit's open offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trailer {
    pub footer: Ref,
    pub open: u64,
}

impl Trailer {
    pub fn pack(&self) -> [u8; TRAILER_SIZE as usize] {
        let mut t = [0u8; TRAILER_SIZE as usize];
        t[..8].copy_from_slice(&self.footer.offset.to_le_bytes());
        t[8..16].copy_from_slice(&self.footer.length.to_le_bytes());
        t[16..24].copy_from_slice(&self.open.to_le_bytes());
        t[24..].copy_from_slice(TRAILER_MAGIC);
        t
    }

    /// The trailer in `t` if it ends at `end` and points at a footer that ends where it
    /// starts, with an open offset between the header and the footer.
    pub fn unpack(t: &[u8], end: u64) -> Option<Trailer> {
        if t.len() != TRAILER_SIZE as usize || &t[24..] != TRAILER_MAGIC {
            return None;
        }
        let (fo, fl, open) = (u64_at(t, 0), u64_at(t, 8), u64_at(t, 16));
        let ok = fo >= HEADER_SIZE
            && fl >= RECORD_HEADER_SIZE
            && fo.checked_add(fl).and_then(|x| x.checked_add(TRAILER_SIZE)) == Some(end)
            && (HEADER_SIZE..=fo).contains(&open);
        ok.then_some(Trailer { footer: Ref::new(fo, fl), open })
    }
}

/// The trailer at the end of the source, if there is a valid one.
pub fn read_trailer(src: &dyn Source) -> Result<Option<Trailer>> {
    let size = src.size();
    if size < HEADER_SIZE + RECORD_HEADER_SIZE + TRAILER_SIZE {
        return Ok(None);
    }
    Ok(Trailer::unpack(&src.read_at(size - TRAILER_SIZE, TRAILER_SIZE)?, size))
}

fn footer_from_trailer(src: &dyn Source) -> Result<Option<Ref>> {
    Ok(read_trailer(src)?.map(|t| t.footer))
}

/// Walk the records of an unfinished stream and return its last commit point: a FOOT
/// record followed by a trailer that points at it (SPEC §7). Only record headers are read.
fn last_commit(src: &dyn Source) -> Result<Option<Ref>> {
    let size = src.size();
    let mut found = None;
    let mut pos = HEADER_SIZE;
    let mut buf: Vec<u8> = Vec::new();
    let mut base = HEADER_SIZE;
    let mut get = |off: u64, n: u64| -> Result<Vec<u8>> {
        if !(base <= off && off + n <= base + buf.len() as u64) {
            base = off;
            buf = src.read_at(off, n.max(SCAN_BLOCK).min(size - off))?;
        }
        let lo = (off - base) as usize;
        Ok(buf[lo..lo + n as usize].to_vec())
    };
    while pos + RECORD_HEADER_SIZE <= size {
        let (rtype, n, _) = unpack_record_header(&get(pos, RECORD_HEADER_SIZE)?);
        let Some(mut end) = (pos + RECORD_HEADER_SIZE).checked_add(n) else { break };
        if end > size {
            break;
        }
        if &rtype == b"FOOT" {
            if end + TRAILER_SIZE > size {
                break;
            }
            let t = get(end, TRAILER_SIZE)?;
            if Trailer::unpack(&t, end + TRAILER_SIZE).is_none_or(|t| t.footer != Ref::new(pos, end - pos)) {
                break;
            }
            found = Some(Ref::new(pos, end - pos));
            end += TRAILER_SIZE;
        }
        pos = end;
    }
    Ok(found)
}

/// The payload of the FOOT record at `r`, if it is one whose CRC holds (and is `crc`, when
/// given).
fn try_footer(src: &dyn Source, r: Ref, crc: Option<u32>) -> Result<Option<Vec<u8>>> {
    if check_ref(r, src.size()).is_err() {
        return Ok(None);
    }
    let b = src.read_at(r.offset, r.length)?;
    match check_record(&b, r, b"FOOT") {
        Ok(p) if crc.is_none_or(|c| crc32fast::hash(p) == c) => Ok(Some(p.to_vec())),
        _ => Ok(None),
    }
}

/// Locate and read the committed footer: the header's pointer; if it is zero (a file written
/// as a stream) or doesn't locate a FOOT record with the header's CRC (a torn header write),
/// the trailer at EOF; if there is none (an unfinished stream), the last commit point found
/// by walking the records (SPEC §2.1, §6, §7). Returns the footer's location, its payload,
/// and the header if it was read.
pub fn read_footer(src: &dyn Source) -> Result<(Ref, Vec<u8>, Option<Header>)> {
    // a remote reader trusts a trailer that points at a footer ending at it (SPEC §6.1): the
    // tail read on open holds it, while the header would be another request
    if src.remote()
        && let Some(r) = footer_from_trailer(src)?
        && let Some(p) = try_footer(src, r, None)?
    {
        return Ok((r, p, None));
    }
    let h = unpack_header(&src.read_at(0, HEADER_SIZE)?)?;
    if h.footer_offset != 0 {
        let r = Ref::new(h.footer_offset, h.footer_length);
        if let Some(p) = try_footer(src, r, Some(h.footer_crc))? {
            return Ok((r, p, Some(h)));
        }
    }
    if let Some(r) = footer_from_trailer(src)?
        && let Some(p) = try_footer(src, r, None)?
    {
        return Ok((r, p, Some(h)));
    }
    if let Some(r) = last_commit(src)?
        && let Some(p) = try_footer(src, r, None)?
    {
        return Ok((r, p, Some(h)));
    }
    bail!("file has no committed footer")
}

/// The committed footer's location (see `read_footer`).
pub fn find_footer(src: &dyn Source) -> Result<Ref> {
    Ok(read_footer(src)?.0)
}

/// The committed manifest (SPEC §2.4) and the footer's location.
pub fn read_manifest(src: &dyn Source) -> Result<(Value, Ref)> {
    let (r, payload, header) = read_footer(src)?;
    let man = parse_json(&zstd_decompress(&payload)?)?;
    if !man.is_object() {
        bail!("manifest is not a JSON object");
    }
    if man.get("format").and_then(Value::as_str) != Some("gulfo") {
        bail!("manifest format is not \"gulfo\"");
    }
    let major = man.get("version").and_then(|v| v.get(0)).and_then(Value::as_u64);
    if major != Some(VERSION.0 as u64) {
        bail!("unsupported manifest version {}", man.get("version").unwrap_or(&Value::Null));
    }
    if let Some(h) = header
        && Some(h.major as u64) != major
    {
        bail!("header and manifest give different major versions");
    }
    Ok((man, r))
}

// --- journal (SPEC §4.3) --------------------------------------------------------------------

pub const JOURNAL_MAGIC: &[u8; 8] = b"GULFJRNL";
pub const JOURNAL_HEADER_SIZE: u64 = 48;
const BLOCK: u64 = 4096;

pub fn journal_path(path: impl AsRef<Path>) -> PathBuf {
    let mut s = path.as_ref().as_os_str().to_owned();
    s.push(".gulfo-journal");
    PathBuf::from(s)
}

/// Where the tail bytes start in a journal: the first offset past the header with the
/// same remainder modulo 4096 as `cut`.
pub fn journal_data_offset(cut: u64) -> u64 {
    JOURNAL_HEADER_SIZE + (cut.wrapping_sub(JOURNAL_HEADER_SIZE)) % BLOCK
}

/// What a journal says: the file from `cut` onward is the `n` bytes at `data` in the
/// journal, and the footer is at `footer`.
#[derive(Clone, Copy, Debug)]
struct JournalInfo {
    cut: u64,
    n: u64,
    data: u64,
    footer: [u8; 20],
}

enum Journal {
    None,
    Incomplete,
    Complete(fs::File, JournalInfo),
}

/// Read the journal of `path` (SPEC §4.3), checking its CRC when `verify`.
fn read_journal(path: &Path, verify: bool) -> Result<Journal> {
    let mut j = match fs::File::open(journal_path(path)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Journal::None),
        Err(e) => return Err(e.into()),
    };
    let jsize = j.metadata()?.len();
    let mut h = vec![0u8; JOURNAL_HEADER_SIZE as usize];
    if jsize < JOURNAL_HEADER_SIZE || j.read_exact(&mut h).is_err() || &h[..8] != JOURNAL_MAGIC {
        return Ok(Journal::Incomplete);
    }
    let (cut, n, crc) = (u64_at(&h, 8), u64_at(&h, 16), u32_at(&h, 24));
    let data = journal_data_offset(cut);
    if cut < HEADER_SIZE || data.checked_add(n) != Some(jsize) {
        return Ok(Journal::Incomplete);
    }
    if verify {
        j.seek(SeekFrom::Start(data))?;
        let mut hasher = crc32fast::Hasher::new();
        let mut buf = vec![0u8; 1 << 22];
        loop {
            let k = j.read(&mut buf)?;
            if k == 0 {
                break;
            }
            hasher.update(&buf[..k]);
        }
        if hasher.finalize() != crc {
            return Ok(Journal::Incomplete);
        }
    }
    let footer: [u8; 20] = h[28..48].try_into().unwrap();
    Ok(Journal::Complete(j, JournalInfo { cut, n, data, footer }))
}

/// Finish an interrupted in-place compaction; only a writer holding the write lock may call
/// it (SPEC §4.3, §6.2). A complete journal (its CRC checks) is copied into place; an
/// incomplete one means the file was never touched, and is deleted. Returns whether the
/// journal was applied. `verify: false` skips the CRC pass, for the process that has just
/// written the journal.
pub fn replay_journal(path: impl AsRef<Path>, verify: bool) -> Result<bool> {
    let path = path.as_ref();
    let applied = match read_journal(path, verify)? {
        Journal::None => return Ok(false),
        Journal::Incomplete => false,
        Journal::Complete(mut j, JournalInfo { cut, n, data, footer }) => {
            let mut f = fs::OpenOptions::new().read(true).write(true).open(path)?;
            f.set_len(cut)?;
            f.seek(SeekFrom::Start(cut))?;
            j.seek(SeekFrom::Start(data))?;
            let copied = std::io::copy(&mut (&mut j).take(n), &mut f)?;
            if copied != n {
                bail!("journal shorter than its header says");
            }
            f.sync_all()?;
            pwrite(&f, &footer, 16)?;
            f.sync_all()?;
            true
        }
    };
    fs::remove_file(journal_path(path))?;
    Ok(applied)
}

/// A local file as a complete journal describes it while an in-place compaction is running
/// or was interrupted (SPEC §4.3): bytes before `cut` from the file, the rest from the
/// journal, and the header's footer pointer from the journal. Neither file is modified, and
/// both stay open, so reads go on after the writer deletes the journal.
pub struct JournalSource {
    file: FileSource,
    journal: fs::File,
    info: JournalInfo,
}

impl Source for JournalSource {
    fn size(&self) -> u64 {
        self.info.cut + self.info.n
    }

    fn read_at(&self, offset: u64, length: u64) -> Result<Vec<u8>> {
        let end = offset.saturating_add(length).min(self.size());
        if offset >= end {
            return Ok(Vec::new());
        }
        let cut = self.info.cut;
        let mut out = if offset < cut { self.file.read_at(offset, end.min(cut) - offset)? } else { Vec::new() };
        if end > cut {
            let from = offset.max(cut);
            let got = pread_exact(&self.journal, (end - from) as usize, self.info.data + from - cut)?;
            out.extend_from_slice(&got);
        }
        // the footer pointer, at bytes 16..36 of the header
        for (i, &b) in self.info.footer.iter().enumerate() {
            let at = 16 + i as u64;
            if at >= offset && at < offset + out.len() as u64 {
                out[(at - offset) as usize] = b;
            }
        }
        Ok(out)
    }

    fn stats(&self) -> IoStats {
        self.file.stats()
    }
}

/// A local file for reading: through its journal when it has a complete one (SPEC §4.3).
pub fn open_local(path: impl AsRef<Path>) -> Result<Arc<dyn Source>> {
    let path = path.as_ref();
    let file = FileSource::open(path)?;
    Ok(match read_journal(path, true)? {
        Journal::Complete(journal, info) => Arc::new(JournalSource { file, journal, info }),
        _ => Arc::new(file),
    })
}

// --- write lock (SPEC §6.2) -------------------------------------------------------------------

static LOCK_WAIT: AtomicBool = AtomicBool::new(false);

/// Whether writers wait for another writer's lock (true) or fail at once (false, the default).
pub fn set_lock_wait(wait: bool) {
    LOCK_WAIT.store(wait, Relaxed);
}

/// The write lock of a file (SPEC §6.2), held until dropped: `flock(LOCK_EX)` on the file on
/// Unix, and on Windows an exclusive `LockFileEx` lock on the one byte at `LOCK_BYTE`.
/// Taking it finishes an interrupted compaction (`replay_journal`).
pub struct WriteLock {
    file: fs::File,
}

/// The offset of the byte that Windows writers lock (SPEC §6.2): far past the end of any file,
/// so the lock, which Windows enforces, never blocks reading or writing the file's bytes.
pub const LOCK_BYTE: u64 = (1 << 63) - 1;

impl WriteLock {
    /// Lock the file at `path`, creating it (empty) with `create`.
    pub fn acquire(path: impl AsRef<Path>, create: bool) -> Result<WriteLock> {
        let path = path.as_ref();
        loop {
            let file = fs::OpenOptions::new().read(true).write(true).create(create).truncate(false).open(path)?;
            if !lock_file(&file, LOCK_WAIT.load(Relaxed))? {
                return Err(format_err(format!("{} is locked by another writer", path.display())));
            }
            // a copy compaction may have renamed another file over the path meanwhile
            if same_file(&file, path)? {
                if !create {
                    replay_journal(path, true)?;
                }
                return Ok(WriteLock { file });
            }
        }
    }
}

/// Take the write lock on `file`, waiting for it with `wait`; false if another writer holds it.
#[cfg(not(windows))]
fn lock_file(file: &fs::File, wait: bool) -> Result<bool> {
    if wait {
        file.lock()?;
        return Ok(true);
    }
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(fs::TryLockError::WouldBlock) => Ok(false),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

#[cfg(windows)]
fn lock_file(file: &fs::File, wait: bool) -> Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx};
    let mut ov = lock_overlapped();
    let flags = LOCKFILE_EXCLUSIVE_LOCK | if wait { 0 } else { LOCKFILE_FAIL_IMMEDIATELY };
    // SAFETY: the handle is open for the call, and `ov` outlives it (the handle isn't
    // overlapped, so the call completes before returning).
    if unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut ov) } != 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if !wait && e.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        return Ok(false);
    }
    Err(e.into())
}

#[cfg(windows)]
fn lock_overlapped() -> windows_sys::Win32::System::IO::OVERLAPPED {
    // SAFETY: OVERLAPPED is plain data, valid when zeroed.
    let mut ov: windows_sys::Win32::System::IO::OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = LOCK_BYTE as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (LOCK_BYTE >> 32) as u32;
    ov
}

/// Windows releases a closed handle's locks only eventually, so unlock at once.
#[cfg(windows)]
impl Drop for WriteLock {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        let mut ov = lock_overlapped();
        // SAFETY: as in `lock_file`.
        unsafe { windows_sys::Win32::Storage::FileSystem::UnlockFileEx(self.file.as_raw_handle(), 0, 1, 0, &mut ov) };
    }
}

#[cfg(unix)]
fn same_file(f: &fs::File, path: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let (a, b) = (
        f.metadata()?,
        match fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        },
    );
    Ok(a.dev() == b.dev() && a.ino() == b.ino())
}

#[cfg(not(unix))]
fn same_file(_: &fs::File, path: &Path) -> Result<bool> {
    Ok(path.exists())
}

// --- writing --------------------------------------------------------------------------------

#[cfg(unix)]
fn pwrite(f: &fs::File, buf: &[u8], off: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
}

#[cfg(not(any(unix, windows)))]
fn pwrite(mut f: &fs::File, buf: &[u8], off: u64) -> std::io::Result<()> {
    use std::io::{Seek, Write};
    f.seek(std::io::SeekFrom::Start(off))?;
    f.write_all(buf)
}

#[cfg(windows)]
fn pwrite(f: &fs::File, mut buf: &[u8], mut off: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        let k = std::os::windows::fs::FileExt::seek_write(f, buf, off)?;
        buf = &buf[k..];
        off += k as u64;
    }
    Ok(())
}

fn pread_exact(f: &fs::File, n: usize, off: u64) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    let mut done = 0;
    while done < n {
        let k = pread(f, &mut buf[done..], off + done as u64)?;
        if k == 0 {
            break;
        }
        done += k;
    }
    buf.truncate(done);
    Ok(buf)
}

enum Target {
    /// The file itself; `stream` files never rewrite their header.
    File { stream: bool },
    /// A journal holding the bytes that replace the file from `cut` onward (SPEC §4.3).
    Tail { cut: u64, data: u64, crc: crc32fast::Hasher, original: fs::File },
}

struct WriterState {
    file: fs::File,
    pos: u64,
    /// Where the open block of the next commit starts, once the writer has begun it.
    open: Option<u64>,
    target: Target,
    closed: bool,
}

/// Append-only record writer. A commit writes FOOT and its trailer, then the header pointer
/// (SPEC §2, §6). Positions are absolute offsets in the target file. Records written so far
/// can be read back (it is a `Source`).
pub struct Writer {
    path: PathBuf,
    state: Mutex<WriterState>,
    /// Encode with core steps only (SPEC §5): never `pcodec`.
    core_only: AtomicBool,
    /// The file's write lock, held while the writer lives (SPEC §6.2).
    _lock: Arc<WriteLock>,
}

impl Writer {
    /// A new file (any old one is replaced). With `stream`, the header is never rewritten:
    /// each commit is found through its trailer (SPEC §7).
    pub fn create(path: impl AsRef<Path>, stream: bool) -> Result<Writer> {
        let path = path.as_ref().to_path_buf();
        let lock = Arc::new(WriteLock::acquire(&path, true)?);
        let jp = journal_path(&path);
        if jp.exists() {
            fs::remove_file(jp)?; // a journal for a file we are replacing
        }
        lock.file.set_len(0)?;
        let file = fs::OpenOptions::new().read(true).write(true).open(&path)?;
        pwrite(&file, &pack_header(0, 0, 0), 0)?;
        let state = WriterState { file, pos: HEADER_SIZE, open: None, target: Target::File { stream }, closed: false };
        Ok(Writer { path, state: Mutex::new(state), core_only: AtomicBool::new(false), _lock: lock })
    }

    /// Append to an existing file: anything after the committed footer's trailer is dropped
    /// (SPEC §6).
    pub fn append(path: impl AsRef<Path>) -> Result<Writer> {
        let lock = Arc::new(WriteLock::acquire(&path, false)?);
        Writer::append_locked(path, lock)
    }

    /// `append` with the file's write lock already held.
    pub fn append_locked(path: impl AsRef<Path>, lock: Arc<WriteLock>) -> Result<Writer> {
        let path = path.as_ref().to_path_buf();
        let fo = find_footer(&FileSource::open(&path)?)?;
        let file = fs::OpenOptions::new().read(true).write(true).open(&path)?;
        let pos = fo.offset + fo.length + TRAILER_SIZE;
        file.set_len(pos)?;
        let state = WriterState { file, pos, open: None, target: Target::File { stream: false }, closed: false };
        Ok(Writer { path, state: Mutex::new(state), core_only: AtomicBool::new(false), _lock: lock })
    }

    /// Records that will replace `path` from offset `cut` onward, written to its journal;
    /// `replay_journal` moves them into place. The caller holds the file's write lock.
    pub fn tail(path: impl AsRef<Path>, cut: u64, lock: Arc<WriteLock>) -> Result<Writer> {
        let path = path.as_ref().to_path_buf();
        let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(journal_path(&path))?;
        let data = journal_data_offset(cut);
        file.set_len(data)?;
        let original = fs::File::open(&path)?;
        let target = Target::Tail { cut, data, crc: crc32fast::Hasher::new(), original };
        Ok(Writer {
            path,
            state: Mutex::new(WriterState { file, pos: cut, open: None, target, closed: false }),
            core_only: AtomicBool::new(false),
            _lock: lock,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The offset the next record will get.
    /// Whether this writer encodes with core steps only (SPEC §5).
    pub fn core_only(&self) -> bool {
        self.core_only.load(Relaxed)
    }

    /// Encode with core steps only from now on: never `pcodec`, in chunks or tables.
    pub fn set_core_only(&self, core: bool) {
        self.core_only.store(core, Relaxed);
    }

    pub fn pos(&self) -> u64 {
        self.state.lock().unwrap().pos
    }

    fn put(st: &mut WriterState, b: &[u8]) -> Result<()> {
        if st.closed {
            bail!("writer is closed");
        }
        let off = match &mut st.target {
            Target::File { .. } => st.pos,
            Target::Tail { cut, data, crc, .. } => {
                crc.update(b);
                *data + (st.pos - *cut)
            }
        };
        pwrite(&st.file, b, off)?;
        st.pos += b.len() as u64;
        Ok(())
    }

    /// Write an already-packed record (copying between files).
    pub fn write_raw(&self, rec: &[u8]) -> Result<Ref> {
        let mut st = self.state.lock().unwrap();
        let off = st.pos;
        Writer::put(&mut st, rec)?;
        Ok(Ref::new(off, rec.len() as u64))
    }

    pub fn write_record(&self, rtype: &[u8; 4], payload: &[u8]) -> Result<Ref> {
        self.write_raw(&pack_record(rtype, payload))
    }

    /// Mark the start of the open block (SPEC §2.4): records written from here up to the next
    /// commit are what opening the file needs. The next commit records it in its trailer.
    pub fn begin_open_block(&self) {
        let mut st = self.state.lock().unwrap();
        st.open = Some(st.pos);
    }

    /// Write a FREE record that pads the file so the next record starts at a multiple of
    /// `align` (SPEC §2.2). Gaps under 16 bytes pad to the following boundary.
    pub fn pad_to(&self, align: u64) -> Result<()> {
        let pos = self.pos();
        if align <= 1 || pos.is_multiple_of(align) {
            return Ok(());
        }
        let mut gap = align - pos % align;
        while gap < RECORD_HEADER_SIZE {
            gap += align;
        }
        self.write_record(b"FREE", &vec![0u8; (gap - RECORD_HEADER_SIZE) as usize])?;
        Ok(())
    }

    /// Commit `manifest`: FOOT, trailer, then the header pointer (or, for a tail, the
    /// journal header, after which the writer is closed).
    pub fn commit(&self, manifest: &Value) -> Result<Ref> {
        let payload = zstd::bulk::compress(&dumps(manifest), 9)?;
        let rec = pack_record(b"FOOT", &payload);
        let mut st = self.state.lock().unwrap();
        let foot = Ref::new(st.pos, rec.len() as u64);
        let open = st.open.take().unwrap_or(foot.offset);
        Writer::put(&mut st, &rec)?;
        Writer::put(&mut st, &Trailer { footer: foot, open }.pack())?;
        st.file.sync_all()?;
        let fcrc = crc32fast::hash(&payload);
        let pos = st.pos;
        match &st.target {
            Target::File { stream: true } => {}
            Target::File { stream: false } => {
                let mut h = Vec::with_capacity(20);
                h.extend_from_slice(&foot.offset.to_le_bytes());
                h.extend_from_slice(&foot.length.to_le_bytes());
                h.extend_from_slice(&fcrc.to_le_bytes());
                pwrite(&st.file, &h, 16)?;
                st.file.sync_all()?;
            }
            Target::Tail { cut, crc, .. } => {
                let mut h = Vec::with_capacity(JOURNAL_HEADER_SIZE as usize);
                h.extend_from_slice(JOURNAL_MAGIC);
                h.extend_from_slice(&cut.to_le_bytes());
                h.extend_from_slice(&(pos - cut).to_le_bytes());
                h.extend_from_slice(&crc.clone().finalize().to_le_bytes());
                h.extend_from_slice(&foot.offset.to_le_bytes());
                h.extend_from_slice(&foot.length.to_le_bytes());
                h.extend_from_slice(&fcrc.to_le_bytes());
                pwrite(&st.file, &h, 0)?;
                st.file.sync_all()?;
                st.closed = true;
            }
        }
        Ok(foot)
    }
}

impl Source for Writer {
    fn size(&self) -> u64 {
        self.pos()
    }

    fn read_at(&self, offset: u64, length: u64) -> Result<Vec<u8>> {
        let st = self.state.lock().unwrap();
        let n = length.min(st.pos.saturating_sub(offset));
        match &st.target {
            Target::File { .. } => pread_exact(&st.file, n as usize, offset),
            Target::Tail { cut, data, original, .. } => {
                if offset >= *cut {
                    pread_exact(&st.file, n as usize, data + (offset - cut))
                } else {
                    let below = n.min(cut - offset);
                    let mut b = pread_exact(original, below as usize, offset)?;
                    if below < n {
                        b.extend(pread_exact(&st.file, (n - below) as usize, *data)?);
                    }
                    Ok(b)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_round_trip() {
        let r = pack_record(b"BLOB", b"hello");
        let (t, p) = unpack_record(&r, true).unwrap();
        assert_eq!((&t, p), (b"BLOB", &b"hello"[..]));
        let mut bad = r.clone();
        bad[17] ^= 1;
        assert!(unpack_record(&bad, true).is_err());
        assert!(unpack_record(&r[..10], true).is_err());
    }

    #[test]
    fn chunk_keys() {
        let p = chunk_payload(3, 1, &[0, 2, 5], 1, b"xyz");
        let (k, pi, d) = parse_chunk_payload(&p).unwrap();
        assert_eq!((k.array_id, k.level, k.coords, pi, d), (3, 1, vec![0, 2, 5], 1, &b"xyz"[..]));
    }

    #[test]
    fn dumps_matches_python_json() {
        // expected strings are json.dumps(..., sort_keys=True, separators=(",", ":")) output
        let v = serde_json::json!({"b": [1e-05, 1e16, 0.1, 100.0, 1.2345678901234568e17, -0.0, 0.0001, 123.456, -7], "a": "caf\u{e9} \u{1f30a} \"\n\u{1}"});
        assert_eq!(
            String::from_utf8(dumps(&v)).unwrap(),
            r#"{"a":"caf\u00e9 \ud83c\udf0a \"\n\u0001","b":[1e-05,1e+16,0.1,100.0,1.2345678901234568e+17,-0.0,0.0001,123.456,-7]}"#
        );
        assert_eq!(String::from_utf8(dumps_ordered(&serde_json::json!({"z": 1, "a": 2}))).unwrap(), r#"{"z":1,"a":2}"#);
    }
}
