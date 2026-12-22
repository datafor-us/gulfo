//! Materializing an analysis streams: peak memory depends on the window and block sizes, not on
//! the size of the result (ANALYSIS §11.1). A counting allocator measures it, so this test has
//! its own binary (other tests would allocate in the same process).

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use common::*;
use serde_json::{Map, json};

use gulfo::analysis::{doc, plan};
use gulfo::array::ArraySpec;
use gulfo::data::{DType, Data, NdArray};
use gulfo::file::NewGrid;
use gulfo::grid::RegularGrid;
use gulfo::{File, Grids};

struct Counting;

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            PEAK.fetch_max(NOW.fetch_add(l.size(), Relaxed) + l.size(), Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        NOW.fetch_sub(l.size(), Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, size) };
        if !q.is_null() {
            if size > l.size() {
                PEAK.fetch_max(NOW.fetch_add(size - l.size(), Relaxed) + size - l.size(), Relaxed);
            } else {
                NOW.fetch_sub(l.size() - size, Relaxed);
            }
        }
        q
    }
}

#[global_allocator]
static A: Counting = Counting;

const N: usize = 512;

/// `depth` (float32) with `entries` entries of N x N, written a few entries at a time.
fn write(p: &Path, entries: usize) {
    let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, N as f64 * 10.0, 0.0, -10.0], (N, N), None, None).unwrap();
    let mut f = File::create(p, NewGrid::Regular(g), json!({}), false).unwrap();
    f.create_array("depth", ArraySpec::new(DType::Float32, &[1, 256, 256])).unwrap();
    for e0 in (0..entries).step_by(8) {
        let n = 8.min(entries - e0);
        let v: Vec<f32> = (0..n * N * N).map(|i| ((i * 7 + e0) % 1000) as f32 / 100.0).collect();
        let cat = table(vec![ints("run", &(e0..e0 + n).map(|e| e as i64).collect::<Vec<_>>())]);
        f.array_mut("depth").unwrap().append(&cat, Some(&NdArray::new(vec![n, N, N], Data::Float32(v)).unwrap())).unwrap();
    }
    f.close().unwrap();
}

/// Peak bytes allocated, above those live before, while materializing `depth * 2 + 1` over
/// `entries` entries.
fn peak(dir: &Path, entries: usize) -> usize {
    let src = dir.join(format!("d{entries}.gulfo"));
    write(&src, entries);
    let d = doc::parse(
        "gulfo_analysis: 1\ninputs:\n  depth: {href: SRC, array: depth}\nsteps:\n  - calculate: depth * 2 + 1\noutputs:\n  out: {}\n"
            .replace("SRC", &format!("d{entries}.gulfo"))
            .as_str(),
        false,
    )
    .unwrap();
    let r = plan::Paths::new(dir.to_path_buf(), Arc::new(Grids::none()), None);
    let a = plan::build(d, &r, &Map::new()).unwrap();
    let out = dir.join(format!("out{entries}.gulfo"));
    let base = NOW.load(Relaxed);
    PEAK.store(base, Relaxed);
    a.materialize(&out).unwrap();
    let p = PEAK.load(Relaxed) - base;
    // the result is all there
    let grids = Grids::none();
    grids.add(&File::open(&src, &Grids::none()).unwrap().grid);
    let f = File::open(&out, &grids).unwrap();
    assert_eq!(f.array("out").unwrap().n_entries, entries);
    p
}

#[test]
fn materialize_streams() {
    let dir = scratch("analysis-memory");
    let (small, large) = (8, 48);
    let (ps, pl) = (peak(&dir, small), peak(&dir, large));
    let out_bytes = large * N * N * 8;
    eprintln!("peak: {} MB for {small} entries, {} MB for {large} ({} MB of output)", ps >> 20, pl >> 20, out_bytes >> 20);
    assert!(pl < out_bytes / 2, "peak {pl} for {out_bytes} bytes of output");
    assert!(pl < ps + ps / 2 + (16 << 20), "peak grows with the result: {ps} -> {pl}");
    let _ = std::fs::remove_dir_all(&dir);
}
