//! Decode chunk data with every pipeline a writer makes (SPEC §5). The first byte picks the
//! dtype, the next two the shape, the rest is the encoded data.
#![no_main]

use gulfo::codecs::{decode, default_pipelines};
use gulfo::data::DType;
use libfuzzer_sys::fuzz_target;

const DTYPES: [&str; 11] = ["int8", "int16", "int32", "int64", "uint8", "uint16", "uint32", "uint64", "float32", "float64", "bool"];

fuzz_target!(|data: &[u8]| {
    if data.len() < 3 {
        return;
    }
    let dtype = DType::parse(DTYPES[data[0] as usize % DTYPES.len()]).unwrap();
    let shape = [1 + data[1] as usize % 16, 1 + data[2] as usize];
    for axis in [None, Some(1)] {
        for core in [false, true] {
            for p in default_pipelines(dtype, axis, None, core) {
                let _ = decode(&data[3..], &p, dtype, &shape);
            }
        }
    }
});
