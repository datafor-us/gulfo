//! Hostile files (SPEC §6.3): mutated copies of valid files must give errors, not panics.
//!
//! The mutations keep the container valid so that they reach the decoders: record payloads
//! edited in place with their CRC fixed, the manifest edited and committed again, and table
//! headers edited and appended with the manifest pointing at the new copy. Set
//! `GULFO_HOSTILE_ITERS` for a longer run and `GULFO_HOSTILE_LOG=1` to print each case's seed
//! before it runs (to find one that hangs or aborts); `GULFO_HOSTILE_SEED=n` runs case n alone
//! and leaves the file in the temporary directory as `hostile-case.gulfo`.

mod common;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::{Arc, Mutex};

use common::*;
use serde_json::{Value, json};

use gulfo::container::{HEADER_SIZE, RECORD_HEADER_SIZE, Ref, TRAILER_SIZE, Trailer, pack_header, pack_record};
use gulfo::{File, Grid, StreamReader};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// A record: (offset, type, payload range).
type Record = (usize, [u8; 4], std::ops::Range<usize>);

/// The records of a committed file, and the footer's index.
fn records(b: &[u8]) -> (Vec<Record>, usize) {
    let mut out = Vec::new();
    let mut pos = HEADER_SIZE as usize;
    let end = b.len() - TRAILER_SIZE as usize;
    while pos < end {
        let t: [u8; 4] = b[pos..pos + 4].try_into().unwrap();
        let n = u64::from_le_bytes(b[pos + 4..pos + 12].try_into().unwrap()) as usize;
        let s = pos + RECORD_HEADER_SIZE as usize;
        out.push((pos, t, s..s + n));
        pos = s + n;
        // a trailer after an earlier commit
        if pos + 32 <= end && &b[pos + 24..pos + 32] == b"GULF_END" {
            pos += 32;
        }
    }
    let foot = out.iter().rposition(|r| &r.1 == b"FOOT").unwrap();
    (out, foot)
}

/// `b` with the last commit replaced: `extra` records after the old ones, then `manifest`.
fn recommit(b: &[u8], foot_at: usize, extra: &[Vec<u8>], manifest: &Value) -> Vec<u8> {
    let open = u64::from_le_bytes(b[b.len() - 16..b.len() - 8].try_into().unwrap());
    let mut out = b[..foot_at].to_vec();
    for r in extra {
        out.extend_from_slice(r);
    }
    let payload = zstd::bulk::compress(&serde_json::to_vec(manifest).unwrap(), 3).unwrap();
    let foot = Ref::new(out.len() as u64, RECORD_HEADER_SIZE + payload.len() as u64);
    out.extend_from_slice(&pack_record(b"FOOT", &payload));
    out.extend_from_slice(&Trailer { footer: foot, open: open.min(foot.offset) }.pack());
    let h = pack_header(foot.offset, foot.length, crc32fast::hash(&payload));
    out[16..36].copy_from_slice(&h[16..36]);
    out
}

fn interesting(r: &mut Rng, old: &Value) -> Value {
    let n = old.as_f64().unwrap_or(1.0);
    match r.below(20) {
        0 => json!(0),
        1 => json!(-1),
        2 => json!(1),
        3 => json!(1u64 << 31),
        4 => json!(1u64 << 32),
        5 => json!(1u64 << 53),
        6 => json!(u64::MAX),
        7 => json!(1e300),
        8 => json!(-1e300),
        9 => json!(0.5),
        10 => json!(""),
        11 => json!("x"),
        12 => Value::Null,
        13 => json!(true),
        14 => json!([]),
        15 => json!({}),
        16 => json!(n + 1.0),
        17 => json!(n - 1.0),
        18 => json!(n * 1048576.0),
        _ => match old {
            Value::Array(a) if !a.is_empty() => {
                let mut a = a.clone();
                if r.below(2) == 0 {
                    a.pop();
                } else {
                    let x = a[r.below(a.len())].clone();
                    a.push(x);
                }
                Value::Array(a)
            }
            Value::Number(_) => json!(n as i64 + 1),
            _ => json!(-7),
        },
    }
}

/// Replace one random node of `v` (the root excepted).
fn mutate_json(r: &mut Rng, v: &mut Value) {
    fn count(v: &Value) -> usize {
        1 + match v {
            Value::Array(a) => a.iter().map(count).sum(),
            Value::Object(o) => o.values().map(count).sum(),
            _ => 0,
        }
    }
    fn nth<'a>(v: &'a mut Value, k: &mut usize) -> Option<&'a mut Value> {
        if *k == 0 {
            return Some(v);
        }
        *k -= 1;
        match v {
            Value::Array(a) => a.iter_mut().find_map(|x| nth(x, k)),
            Value::Object(o) => o.values_mut().find_map(|x| nth(x, k)),
            _ => None,
        }
    }
    let n = count(v);
    if n < 2 {
        return;
    }
    let mut k = 1 + r.below(n - 1);
    let node = nth(v, &mut k).unwrap();
    *node = interesting(r, node);
}

fn replace_refs(v: &mut Value, old: Ref, new: Ref) {
    match v {
        Value::Object(o) => {
            if o.get("offset").and_then(Value::as_u64) == Some(old.offset) && o.get("length").and_then(Value::as_u64) == Some(old.length) {
                o.insert("offset".into(), json!(new.offset));
                o.insert("length".into(), json!(new.length));
            }
            o.values_mut().for_each(|x| replace_refs(x, old, new));
        }
        Value::Array(a) => a.iter_mut().for_each(|x| replace_refs(x, old, new)),
        _ => {}
    }
}

fn mutate(r: &mut Rng, b: &[u8]) -> Vec<u8> {
    let (recs, foot) = records(b);
    let (foot_at, _, fr) = recs[foot].clone();
    let manifest: Value = serde_json::from_slice(&zstd::decode_all(&b[fr]).unwrap()).unwrap();
    match r.below(3) {
        // a record payload, edited in place
        0 => {
            let mut out = b.to_vec();
            let (at, _, pr) = recs[r.below(foot)].clone();
            if pr.is_empty() {
                return out;
            }
            for _ in 0..1 + r.below(3) {
                let i = pr.start + r.below(pr.len());
                match r.below(4) {
                    0 => out[i] ^= 1 << r.below(8),
                    1 => out[i] = r.next() as u8,
                    2 => {
                        let v = [0u32, 1, 0x7FFF_FFFF, u32::MAX, 0x8000_0000, 255][r.below(6)];
                        let k = i.min(pr.end.saturating_sub(4)).max(pr.start);
                        let e = (k + 4).min(pr.end);
                        out[k..e].copy_from_slice(&v.to_le_bytes()[..e - k]);
                    }
                    _ => {
                        let v = [0u64, u64::MAX, 1 << 40, 1 << 62][r.below(4)];
                        let k = i.min(pr.end.saturating_sub(8)).max(pr.start);
                        let e = (k + 8).min(pr.end);
                        out[k..e].copy_from_slice(&v.to_le_bytes()[..e - k]);
                    }
                }
            }
            let crc = crc32fast::hash(&out[pr.clone()]);
            out[at + 12..at + 16].copy_from_slice(&crc.to_le_bytes());
            out
        }
        // the manifest
        1 => {
            let mut m = manifest;
            for _ in 0..1 + r.below(2) {
                mutate_json(r, &mut m);
            }
            recommit(b, foot_at, &[], &m)
        }
        // a table header, in a copy of its BLOB the manifest then points at
        _ => {
            let tables: Vec<_> = recs[..foot]
                .iter()
                .filter(|(_, t, p)| {
                    let p = &b[p.clone()];
                    t == b"BLOB"
                        && p.len() >= 8
                        && &p[4..8] == b"\x28\xb5\x2f\xfd"
                        && 4 + u32::from_le_bytes(p[..4].try_into().unwrap()) as usize <= p.len()
                })
                .cloned()
                .collect();
            if tables.is_empty() {
                return b.to_vec();
            }
            let (at, _, pr) = tables[r.below(tables.len())].clone();
            let p = &b[pr.clone()];
            let n = u32::from_le_bytes(p[..4].try_into().unwrap()) as usize;
            let Ok(mut h) = serde_json::from_slice::<Value>(&zstd::decode_all(&p[4..4 + n]).unwrap()) else {
                return b.to_vec();
            };
            mutate_json(r, &mut h);
            let hz = zstd::bulk::compress(&serde_json::to_vec(&h).unwrap(), 3).unwrap();
            let mut np = (hz.len() as u32).to_le_bytes().to_vec();
            np.extend_from_slice(&hz);
            np.extend_from_slice(&p[4 + n..]);
            let rec = pack_record(b"BLOB", &np);
            let old = Ref::new(at as u64, (pr.end - at) as u64);
            let new = Ref::new(foot_at as u64, rec.len() as u64);
            let mut m = manifest;
            replace_refs(&mut m, old, new);
            recommit(b, foot_at, &[rec], &m)
        }
    }
}

static LOG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn step(what: &str) {
    if LOG.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("  {what}");
    }
}

/// Read everything a reader can read from `p`; errors are fine.
fn exercise(p: &Path, bytes: &[u8]) -> (bool, usize, usize) {
    const MAX_CELLS: usize = 1 << 22;
    let (mut ok, mut err) = (0, 0);
    let mut tally = |r: bool| if r { ok += 1 } else { err += 1 };
    let opened = File::open(p, &grids());
    let is_open = opened.is_ok();
    if let Ok(f) = opened {
        step("let _ = f.space()");
        let _ = f.space();
        match &*f.grid {
            Grid::Regular(g) => {
                for l in 0..g.max_levels().min(6) {
                    step("let _ = g.mask(l)");
                    let _ = g.mask(l);
                }
            }
            Grid::Irregular(g) => {
                step("let _ = g.compute_fingerprint()");
                let _ = g.compute_fingerprint();
                step("let _ = g.find_ids(&[0, 1, 100, -1])");
                let _ = g.find_ids(&[0, 1, 100, -1]);
                step("let _ = g.bbox()");
                let _ = g.bbox();
                for l in 0..g.levels().min(8) {
                    step("tally(g.cells(l).is_ok())");
                    tally(g.cells(l).is_ok());
                    step("let _ = g.area(l)");
                    let _ = g.area(l);
                    step("let _ = g.ids(l)");
                    let _ = g.ids(l);
                    step("let _ = g.parent(l)");
                    let _ = g.parent(l);
                    step("let _ = g.group_bounds(l)");
                    let _ = g.group_bounds(l);
                    step("let _ = g.cells_in_bbox(l, [0.0, 0.0, 1e6, 1e7])");
                    let _ = g.cells_in_bbox(l, [0.0, 0.0, 1e6, 1e7]);
                    step("let _ = g.topology_geometries(l)");
                    let _ = g.topology_geometries(l);
                    step("let _ = g.geometries_wkb(l)");
                    let _ = g.geometries_wkb(l);
                }
            }
            Grid::Subset(_) => {}
        }
        for a in &f.arrays {
            step("tally(a.catalog().is_ok())");
            tally(a.catalog().is_ok());
            step("let _ = a.coverage()");
            let _ = a.coverage();
            for lv in 0..=a.levels.min(8) {
                let shape = a.shape(lv);
                let cells = shape.iter().try_fold(1usize, |n, &d| n.checked_mul(d));
                if cells.is_some_and(|n| n <= MAX_CELLS) {
                    step("tally(a.read(lv).is_ok())");
                    tally(a.read(lv).is_ok());
                }
                let first = vec![0; shape.len()];
                step("let _ = a.read_chunk(&first, lv)");
                let _ = a.read_chunk(&first, lv);
                step("let _ = a.chunk_records(&first, lv)");
                let _ = a.chunk_records(&first, lv);
                step("let _ = a.index_range(lv, None)");
                let _ = a.index_range(lv, None);
                step("let _ = a.index_range(lv, Some(0))");
                let _ = a.index_range(lv, Some(0));
                step("let _ = a.chunks_meeting_range(lv, None, 0.0, 10.0)");
                let _ = a.chunks_meeting_range(lv, None, 0.0, 10.0);
                if shape.iter().all(|&d| d > 0) {
                    let idx: Vec<Vec<usize>> = shape.iter().map(|&d| vec![0, d - 1]).collect();
                    step("let _ = a.read_positions(&idx, lv)");
                    let _ = a.read_positions(&idx, lv);
                }
            }
        }
    }
    for ev in StreamReader::new(bytes, Arc::new(grids()), true).take(10_000) {
        if ev.is_err() {
            break;
        }
    }
    (is_open, ok, err)
}

#[test]
fn hostile_files() {
    let dir = scratch("hostile");
    let (reg, irr) = (dir.join("regular.gulfo"), dir.join("irregular.gulfo"));
    write_regular(&reg, false);
    write_irregular(&irr, "embed");
    let fixtures = [std::fs::read(&reg).unwrap(), std::fs::read(&irr).unwrap()];
    let iters: u64 = std::env::var("GULFO_HOSTILE_ITERS").ok().and_then(|s| s.parse().ok()).unwrap_or(300);
    let log = std::env::var_os("GULFO_HOSTILE_LOG").is_some();
    LOG.store(log, std::sync::atomic::Ordering::Relaxed);
    let panics: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = panics.clone();
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info.payload().downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| info.payload().downcast_ref::<String>().cloned());
        // the innermost frame in the library, which a panic inside std doesn't name
        let bt = std::backtrace::Backtrace::force_capture().to_string();
        let ours = bt.lines().find(|l| l.contains("crates/gulfo/src/")).map(|l| l.trim().trim_start_matches("at ").to_string());
        let at = ours.or_else(|| info.location().map(|l| format!("{}:{}", l.file(), l.line()))).unwrap_or_default();
        sink.lock().unwrap().push(format!("{at}: {}", msg.unwrap_or_default()));
    }));
    let p = dir.join("case.gulfo");
    let mut failed = Vec::new();
    let mut stats = [(0usize, 0usize, 0usize); 2];
    let only: Option<u64> = std::env::var("GULFO_HOSTILE_SEED").ok().and_then(|s| s.parse().ok());
    for seed in 1..=iters {
        if only.is_some_and(|o| o != seed) {
            continue;
        }
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let which = (seed % 2) as usize;
        let bytes = mutate(&mut r, &fixtures[which]);
        if log {
            eprintln!("case {seed} (fixture {which})");
        }
        std::fs::write(&p, &bytes).unwrap();
        if only.is_some() {
            std::fs::write(std::env::temp_dir().join("hostile-case.gulfo"), &bytes).unwrap();
        }
        let before = panics.lock().unwrap().len();
        let res = catch_unwind(AssertUnwindSafe(|| exercise(&p, &bytes)));
        if let Ok((o, k, e)) = res {
            stats[which] = (stats[which].0 + o as usize, stats[which].1 + k, stats[which].2 + e);
        }
        if res.is_err() || panics.lock().unwrap().len() > before {
            let msgs = panics.lock().unwrap()[before..].join("; ");
            failed.push(format!("seed {seed}: {msgs}"));
        }
    }
    std::panic::set_hook(prev);
    eprintln!("opened, reads ok, reads failed per fixture: {stats:?}");
    let _ = std::fs::remove_dir_all(&dir);
    // one line per panic site
    let mut sites: Vec<String> = Vec::new();
    for f in &failed {
        let site = f.split(": ").nth(1).unwrap_or("").to_string();
        if !sites.iter().any(|s| s.starts_with(&site)) {
            sites.push(format!("{site} (first: {f})"));
        }
    }
    assert!(failed.is_empty(), "{} of {iters} cases panicked:\n{}", failed.len(), sites.join("\n"));
}

/// Limits are process-wide: lowering one makes files that need more fail to open. (Here,
/// not with the writer tests, since it affects tests running at the same time; the other
/// test of this file only sees more errors.)
#[test]
fn limits() {
    let dir = scratch("limits");
    let p = dir.join("l.gulfo");
    write_regular(&p, false);
    gulfo::set_limits(gulfo::Limits { table_bytes: 8, ..Default::default() });
    let r = File::open(&p, &grids());
    gulfo::set_limits(gulfo::Limits::default());
    assert!(r.err().expect("opened").to_string().contains("limit"));
    assert!(File::open(&p, &grids()).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}
