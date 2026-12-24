//! The decoded-chunk cache (`gulfo::cache`). It is process-wide, so these checks live in
//! their own test binary, in one test.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::*;
use gulfo::cache::{chunk_cache_stats, set_chunk_cache};
use gulfo::{Array, File, Grids, HttpOptions, Request, Response, Transport};

/// Serves one file's bytes for any URL, counting requests.
struct Bytes(Vec<u8>, AtomicUsize);

impl Transport for Bytes {
    fn fetch(&self, requests: &[Request]) -> Vec<gulfo::Result<Response>> {
        self.1.fetch_add(requests.len(), Ordering::Relaxed);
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

    // another handle on the same file shares the chunks
    let g = File::open(&p, &grids()).unwrap();
    assert_eq!(g.arrays.iter().map(reads).collect::<Vec<_>>(), plain);
    assert_eq!(chunk_cache_stats().misses, s2.misses);

    // over HTTP: a second read sends no requests for chunks
    let http = |t: &Arc<Bytes>| HttpOptions { transport: Some(t.clone()), cache: 0, ..HttpOptions::default() };
    let t = Arc::new(Bytes(std::fs::read(&p).unwrap(), AtomicUsize::new(0)));
    let r = File::open_with("https://data.example/r.gulfo", &grids(), &http(&t)).unwrap();
    assert_eq!(r.arrays.iter().map(reads).collect::<Vec<_>>(), plain);
    let sent = t.1.load(Ordering::Relaxed);
    assert_eq!(r.arrays.iter().map(reads).collect::<Vec<_>>(), plain);
    assert_eq!(t.1.load(Ordering::Relaxed), sent);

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
