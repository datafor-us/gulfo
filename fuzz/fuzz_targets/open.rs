//! Open a file from bytes and read what a reader can read; errors are fine, panics are not.
#![no_main]

use std::sync::Arc;

use gulfo::{File, Grids, StreamReader};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(f) = File::from_source("fuzz.gulfo", Arc::new(data.to_vec()), &Grids::none()) {
        for a in &f.arrays {
            let _ = a.catalog();
            let _ = a.coverage();
            for lv in 0..=a.levels.min(4) {
                let shape = a.shape(lv);
                if shape.iter().try_fold(1usize, |n, &d| n.checked_mul(d)).is_some_and(|n| n <= 1 << 20) {
                    let _ = a.read(lv);
                }
                let _ = a.index_range(lv, None);
            }
        }
    }
    for ev in StreamReader::new(data, Arc::new(Grids::none()), true).take(1000) {
        if ev.is_err() {
            break;
        }
    }
});
