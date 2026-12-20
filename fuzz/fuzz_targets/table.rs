//! Decode a table payload (SPEC §2.5).
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = gulfo::table::decode(data);
});
