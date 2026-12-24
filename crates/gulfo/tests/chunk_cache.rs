//! The decoded-chunk cache (`gulfo::cache`). It is process-wide, so these checks live in
//! their own test binary, in one test.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use common::*;
use gulfo::cache::{chunk_cache_stats, keeping_nothing, set_chunk_cache};
use gulfo::data::{DType, Data, NdArray};
use gulfo::{Array, ArraySpec, File, Grids, HttpOptions, NewGrid, RegularGrid, Request, Response, Transport};
use serde_json::json;

/// Serves one file's bytes for any URL, counting requests: after a while, or not at all, if
/// it's told to.
struct Bytes(Vec<u8>, AtomicUsize, AtomicBool, AtomicBool);

impl Transport for Bytes {
    fn fetch(&self, requests: &[Request]) -> Vec<gulfo::Result<Response>> {
        self.1.fetch_add(requests.len(), Ordering::Relaxed);
        if self.2.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if self.3.load(Ordering::Relaxed) {
            return requests.iter().map(|_| Err(gulfo::Error::Format("no".into()))).collect();
        }
        let n = self.0.len() as u64;
        requests
            .iter()
            .map(|r| {
                let spec = r.range.as_deref().and_then(|s| s.strip_prefix("bytes=")).expect("a byte range");
                let (a, b) = match spec.split_once('-').unwrap() {
                    ("", k) => (n.saturating_sub(k.parse().unwrap()), n - 1),
                    (a, b) => (a.parse().unwrap(), b.parse::<u64>().unwrap().min(n - 1)),
                };
                Ok(Response {
                    status: 206,
                    content_range: Some(format!("bytes {a}-{b}/{n}")),
                    body: self.0[a as usize..=b as usize].to_vec(),
                })
            })
            .collect()
    }
}

/// What the reads below return, as bytes: each level whole, a pixel's series (one chunk's
/// box), scattered positions across chunks and one chunk.
fn reads(a: &Array) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for lv in 0..=a.levels {
        out.push(a.read(lv).unwrap().data.to_le_bytes());
    }
    let shape = a.shape(0);
    let mut pixel: Vec<Vec<usize>> = shape.iter().map(|_| vec![0]).collect();
    pixel[1] = (0..shape[1].min(a.chunks[1])).collect();
    *pixel.last_mut().unwrap() = vec![shape.last().unwrap() / 2];
    if shape.len() > 3 {
        pixel[2] = vec![shape[2] / 3];
    }
    out.push(a.read_positions(&pixel, 0).unwrap().data.to_le_bytes());
    let spread: Vec<Vec<usize>> = shape.iter().map(|&n| (0..n).step_by(n.div_ceil(3).max(1)).collect()).collect();
    out.push(a.read_positions(&spread, 0).unwrap().data.to_le_bytes());
    out.push(a.read_chunk(&vec![0; shape.len()], 0).unwrap().data.to_le_bytes());
    out
}

/// A small part of a chunk that's decoded as it's read is read alone the first time, and the
/// chunk kept the second.
fn parts_first(p: &std::path::Path) {
    let g = RegularGrid::new("EPSG:32615", [10.0, 0.0, 0.0, 0.0, -10.0, 3000.0], (128, 64), None, None).unwrap();
    let mut f = File::create(p, NewGrid::Regular(g), json!({}), false).unwrap();
    let years: Vec<i64> = (0..8).collect();
    let i = f.create_array("i", ArraySpec::new(DType::Int32, &[1, 8, 64, 64]).axis("year", ints("year", &years), None)).unwrap();
    let data = Data::Int32((0..8 * 128 * 64).map(|k| k * 7919 % 1000).collect());
    i.append(&table(vec![ints("id", &[1])]), Some(&NdArray::new(vec![1, 8, 128, 64], data).unwrap())).unwrap();
    f.close().unwrap();

    set_chunk_cache(0);
    let f = File::open(p, &Grids::none()).unwrap();
    let i = &f.arrays[0];
    let series = |rows: &[usize]| i.read_positions(&[vec![0], (0..8).collect(), rows.to_vec(), vec![9]], 0).unwrap().data.to_le_bytes();
    // in one chunk, and in two
    for rows in [&[5][..], &[5, 70]] {
        let plain = series(rows);
        set_chunk_cache(64 << 20);
        for (chunks, hits) in [(0, 0), (rows.len(), 0), (rows.len(), rows.len() as u64)] {
            let before = chunk_cache_stats().hits;
            assert_eq!(series(rows), plain);
            let s = chunk_cache_stats();
            assert_eq!((s.chunks, s.hits - before), (chunks, hits));
        }
        set_chunk_cache(0);
    }
    // a part that isn't small keeps its chunk at once, and one too large for the cache is never kept
    let year = || i.read_positions(&[vec![0], vec![0, 1], (0..64).collect(), (0..64).collect()], 0).unwrap();
    set_chunk_cache(64 << 20);
    year();
    assert_eq!(chunk_cache_stats().chunks, 1);
    set_chunk_cache(0);
    set_chunk_cache(1 << 17);
    let before = chunk_cache_stats().misses;
    year();
    assert_eq!((chunk_cache_stats().chunks, chunk_cache_stats().misses), (0, before));
    set_chunk_cache(0);
}

#[test]
fn keeps_decoded_chunks() {
    let dir = scratch("chunk-cache");
    let p = dir.join("r.gulfo");
    write_regular(&p, false); // with slices over chunks, and constant (unwritten) chunks
    set_chunk_cache(0);
    let f = File::open(&p, &grids()).unwrap();
    let plain: Vec<Vec<Vec<u8>>> = f.arrays.iter().map(reads).collect();

    // the same values from decoded chunks; the second time without decoding any
    set_chunk_cache(64 << 20);
    let s0 = chunk_cache_stats();
    assert_eq!(f.arrays.iter().map(reads).collect::<Vec<_>>(), plain);
    let s1 = chunk_cache_stats();
    assert!(s1.misses > s0.misses && s1.chunks > 0 && s1.bytes > 0);
    assert_eq!(f.arrays.iter().map(reads).collect::<Vec<_>>(), plain);
    let s2 = chunk_cache_stats();
    assert_eq!(s2.misses, s1.misses);
    assert!(s2.hits > s1.hits);

    // a pass over data nobody comes back for uses the chunks that are there and keeps none
    assert_eq!(keeping_nothing(|| f.arrays.iter().map(reads).collect::<Vec<_>>()), plain);
    let s3 = chunk_cache_stats();
    assert_eq!((s3.misses, s3.chunks), (s2.misses, s2.chunks));
    set_chunk_cache(0);
    set_chunk_cache(64 << 20);
    assert_eq!(keeping_nothing(|| f.arrays.iter().map(reads).collect::<Vec<_>>()), plain);
    assert_eq!(chunk_cache_stats().chunks, 0);
    assert_eq!(f.arrays.iter().map(reads).collect::<Vec<_>>(), plain);
    assert!(chunk_cache_stats().chunks > 0);
    let s2 = chunk_cache_stats();

    // another handle on the same file shares the chunks
    let g = File::open(&p, &grids()).unwrap();
    assert_eq!(g.arrays.iter().map(reads).collect::<Vec<_>>(), plain);
    assert_eq!(chunk_cache_stats().misses, s2.misses);

    // over HTTP: a second read sends no requests for chunks
    let http = |t: &Arc<Bytes>| HttpOptions { transport: Some(t.clone()), cache: 0, tail: 64, ..HttpOptions::default() };
    let t = Arc::new(Bytes(std::fs::read(&p).unwrap(), AtomicUsize::new(0), AtomicBool::new(false), AtomicBool::new(false)));
    let r = File::open_with("https://data.example/r.gulfo", &grids(), &http(&t)).unwrap();
    assert_eq!(r.arrays.iter().map(reads).collect::<Vec<_>>(), plain);
    let sent = t.1.load(Ordering::Relaxed);
    assert_eq!(r.arrays.iter().map(reads).collect::<Vec<_>>(), plain);
    assert_eq!(t.1.load(Ordering::Relaxed), sent);

    // threads that want a chunk at the same time decode it once
    set_chunk_cache(0);
    set_chunk_cache(64 << 20);
    let first = vec![0; r.arrays[0].shape(0).len()];
    let sent = t.1.load(Ordering::Relaxed);
    r.arrays[0].read_chunk(&first, 0).unwrap();
    let one = t.1.load(Ordering::Relaxed) - sent;
    assert!(one > 0);
    set_chunk_cache(0);
    set_chunk_cache(64 << 20);
    t.2.store(true, Ordering::Relaxed);
    std::thread::scope(|s| {
        for _ in 0..6 {
            s.spawn(|| r.arrays[0].read_chunk(&first, 0).unwrap());
        }
    });
    assert_eq!((t.1.load(Ordering::Relaxed) - sent, chunk_cache_stats().chunks), (2 * one, 1));
    // and one that fails doesn't leave the others waiting
    set_chunk_cache(0);
    set_chunk_cache(64 << 20);
    t.3.store(true, Ordering::Relaxed);
    std::thread::scope(|s| {
        let all: Vec<_> = (0..4).map(|_| s.spawn(|| r.arrays[0].read_chunk(&first, 0).is_err())).collect();
        assert!(all.into_iter().all(|h| h.join().unwrap()));
    });
    t.3.store(false, Ordering::Relaxed);
    assert!(r.arrays[0].read_chunk(&first, 0).is_ok());

    parts_first(&dir.join("i.gulfo"));

    // a commit makes a new version of the file, whose chunks are its own
    drop((f, g, r));
    append_regular(&p);
    set_chunk_cache(0);
    let after: Vec<Vec<Vec<u8>>> = File::open(&p, &Grids::none()).unwrap().arrays.iter().map(reads).collect();
    assert_ne!(after, plain);
    set_chunk_cache(64 << 20);
    let f = File::open(&p, &grids()).unwrap();
    assert_eq!(f.arrays.iter().map(reads).collect::<Vec<_>>(), after);
    assert_eq!(f.arrays.iter().map(reads).collect::<Vec<_>>(), after);

    // a small budget keeps what fits; none empties the cache
    set_chunk_cache(1 << 16);
    assert!(chunk_cache_stats().bytes <= 1 << 16);
    assert_eq!(f.arrays.iter().map(reads).collect::<Vec<_>>(), after);
    set_chunk_cache(0);
    let s = chunk_cache_stats();
    assert_eq!((s.bytes, s.chunks), (0, 0));
    assert_eq!(f.arrays.iter().map(reads).collect::<Vec<_>>(), after);
}
