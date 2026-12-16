//! Low-level container: header, typed records, footer, trailer, journal (SPEC §2, §4.3, §6, §7).

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use serde_json::{Value, json};

use crate::error::{Result, bail, format_err};

pub const MAGIC: &[u8; 8] = b"GULF\x00\r\n\x1a";
pub const TRAILER_MAGIC: &[u8; 8] = b"GULF_END";
pub const VERSION: (u16, u16) = (0, 1);
pub const HEADER_SIZE: u64 = 64;
pub const RECORD_HEADER_SIZE: u64 = 16;
pub const TRAILER_SIZE: u64 = 24;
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
/// JSON for container records (manifest, grid and schema records): keys sorted, as the
/// reference implementation writes them, so both write the same bytes.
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

pub fn zstd_decompress(b: &[u8]) -> Result<Vec<u8>> {
    zstd::stream::decode_all(b).map_err(|e| format_err(format!("zstd: {e}")))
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

/// The payload of the record at `r`, CRC checked.
pub fn read_record(src: &dyn Source, r: Ref) -> Result<Vec<u8>> {
    let b = src.read_at(r.offset, r.length)?;
    let (_, p) = unpack_record(&b, true)?;
    Ok(p.to_vec())
}

// --- footer lookup -------------------------------------------------------------------------

fn footer_from_trailer(src: &dyn Source) -> Result<Option<Ref>> {
    let size = src.size();
    if size < HEADER_SIZE + TRAILER_SIZE {
        return Ok(None);
    }
    let t = src.read_at(size - TRAILER_SIZE, TRAILER_SIZE)?;
    let (fo, fl) = (u64_at(&t, 0), u64_at(&t, 8));
    if &t[16..24] != TRAILER_MAGIC || fo.checked_add(fl).and_then(|x| x.checked_add(TRAILER_SIZE)) != Some(size) {
        return Ok(None);
    }
    Ok(Some(Ref::new(fo, fl)))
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
            if &t[16..24] != TRAILER_MAGIC || (u64_at(&t, 0), u64_at(&t, 8)) != (pos, end - pos) {
                break;
            }
            found = Some(Ref::new(pos, end - pos));
            end += TRAILER_SIZE;
        }
        pos = end;
    }
    Ok(found)
}

/// Locate the committed footer: the header's pointer; if it is zero (a file written as a
/// stream), the trailer at EOF; if there is none (an unfinished stream), the last commit
/// point found by walking the records (SPEC §2.1, §7).
pub fn find_footer(src: &dyn Source) -> Result<Ref> {
    // a remote reader trusts a trailer that points at a footer ending at it (SPEC §6.1): the
    // tail read on open holds it, while the header would be another request
    let trusted = if src.remote() { footer_from_trailer(src)? } else { None };
    let loc = match trusted {
        Some(r) => r,
        None => {
            let h = unpack_header(&src.read_at(0, HEADER_SIZE)?)?;
            match Ref::new(h.footer_offset, h.footer_length) {
                r if r.offset != 0 => r,
                _ => match footer_from_trailer(src)? {
                    Some(r) => r,
                    None => last_commit(src)?.ok_or_else(|| format_err("file has no committed footer"))?,
                },
            }
        }
    };
    if loc.offset.checked_add(loc.length).is_none_or(|end| end > src.size()) {
        bail!("footer pointer lies past the end of the file");
    }
    Ok(loc)
}

/// The committed manifest (SPEC §2.4) and the footer's location.
pub fn read_manifest(src: &dyn Source) -> Result<(Value, Ref)> {
    let r = find_footer(src)?;
    let b = src.read_at(r.offset, r.length)?;
    let (rtype, payload) = unpack_record(&b, true)?;
    if &rtype != b"FOOT" {
        bail!("footer pointer does not point at a FOOT record");
    }
    let man: Value = serde_json::from_slice(&zstd_decompress(payload)?)?;
    if !man.is_object() {
        bail!("manifest is not a JSON object");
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

/// Finish an interrupted in-place compaction. A journal is only trusted once complete (its
/// CRC checks); an incomplete journal means the target file was never touched, and is
/// deleted. Returns whether the journal was applied.
/// `verify: false` skips the CRC pass, for the process that has just written the journal.
pub fn replay_journal(path: impl AsRef<Path>, verify: bool) -> Result<bool> {
    let path = path.as_ref();
    let jp = journal_path(path);
    let mut j = match fs::File::open(&jp) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let jsize = j.metadata()?.len();
    let mut h = vec![0u8; JOURNAL_HEADER_SIZE as usize];
    let mut ok = jsize >= JOURNAL_HEADER_SIZE && j.read_exact(&mut h).is_ok();
    let mut info = None;
    if ok {
        let (cut, n, crc) = (u64_at(&h, 8), u64_at(&h, 16), u32_at(&h, 24));
        let (fo, fl, fc) = (u64_at(&h, 28), u64_at(&h, 36), u32_at(&h, 44));
        let d = journal_data_offset(cut);
        ok = &h[..8] == JOURNAL_MAGIC && d.checked_add(n) == Some(jsize);
        if ok && verify {
            j.seek(SeekFrom::Start(d))?;
            let mut hasher = crc32fast::Hasher::new();
            let mut buf = vec![0u8; 1 << 22];
            loop {
                let k = j.read(&mut buf)?;
                if k == 0 {
                    break;
                }
                hasher.update(&buf[..k]);
            }
            ok = hasher.finalize() == crc;
        }
        info = Some((cut, n, d, fo, fl, fc));
    }
    if ok {
        let (cut, n, d, fo, fl, fc) = info.unwrap();
        let mut f = fs::OpenOptions::new().read(true).write(true).open(path)?;
        f.set_len(cut)?;
        f.seek(SeekFrom::Start(cut))?;
        j.seek(SeekFrom::Start(d))?;
        let copied = std::io::copy(&mut (&mut j).take(n), &mut f)?;
        if copied != n {
            bail!("journal shorter than its header says");
        }
        f.sync_all()?;
        f.seek(SeekFrom::Start(16))?;
        let mut p = Vec::with_capacity(20);
        p.extend_from_slice(&fo.to_le_bytes());
        p.extend_from_slice(&fl.to_le_bytes());
        p.extend_from_slice(&fc.to_le_bytes());
        f.write_all(&p)?;
        f.sync_all()?;
    }
    drop(j);
    fs::remove_file(&jp)?;
    Ok(ok)
}

// --- writing --------------------------------------------------------------------------------

#[cfg(unix)]
fn pwrite(f: &fs::File, buf: &[u8], off: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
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
    target: Target,
    closed: bool,
}

/// Append-only record writer. A commit writes FOOT and its trailer, then the header pointer
/// (SPEC §2, §6). Positions are absolute offsets in the target file. Records written so far
/// can be read back (it is a `Source`).
pub struct Writer {
    path: PathBuf,
    state: Mutex<WriterState>,
}

impl Writer {
    /// A new file (any old one is replaced). With `stream`, the header is never rewritten:
    /// each commit is found through its trailer (SPEC §7).
    pub fn create(path: impl AsRef<Path>, stream: bool) -> Result<Writer> {
        let path = path.as_ref().to_path_buf();
        let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path)?;
        pwrite(&file, &pack_header(0, 0, 0), 0)?;
        let state = WriterState { file, pos: HEADER_SIZE, target: Target::File { stream }, closed: false };
        Ok(Writer { path, state: Mutex::new(state) })
    }

    /// Append to an existing file: anything after the committed footer's trailer is dropped
    /// (SPEC §6).
    pub fn append(path: impl AsRef<Path>) -> Result<Writer> {
        let path = path.as_ref().to_path_buf();
        let fo = find_footer(&FileSource::open(&path)?)?;
        let file = fs::OpenOptions::new().read(true).write(true).open(&path)?;
        let pos = fo.offset + fo.length + TRAILER_SIZE;
        file.set_len(pos)?;
        let state = WriterState { file, pos, target: Target::File { stream: false }, closed: false };
        Ok(Writer { path, state: Mutex::new(state) })
    }

    /// Records that will replace `path` from offset `cut` onward, written to its journal;
    /// `replay_journal` moves them into place.
    pub fn tail(path: impl AsRef<Path>, cut: u64) -> Result<Writer> {
        let path = path.as_ref().to_path_buf();
        let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(journal_path(&path))?;
        let data = journal_data_offset(cut);
        file.set_len(data)?;
        let original = fs::File::open(&path)?;
        let target = Target::Tail { cut, data, crc: crc32fast::Hasher::new(), original };
        Ok(Writer { path, state: Mutex::new(WriterState { file, pos: cut, target, closed: false }) })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The offset the next record will get.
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

    /// Commit `manifest`: FOOT, trailer, then the header pointer (or, for a tail, the
    /// journal header, after which the writer is closed).
    pub fn commit(&self, manifest: &Value) -> Result<Ref> {
        let payload = zstd::bulk::compress(&dumps(manifest), 9)?;
        let rec = pack_record(b"FOOT", &payload);
        let mut st = self.state.lock().unwrap();
        let foot = Ref::new(st.pos, rec.len() as u64);
        Writer::put(&mut st, &rec)?;
        let mut t = Vec::with_capacity(24);
        t.extend_from_slice(&foot.offset.to_le_bytes());
        t.extend_from_slice(&foot.length.to_le_bytes());
        t.extend_from_slice(TRAILER_MAGIC);
        Writer::put(&mut st, &t)?;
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
