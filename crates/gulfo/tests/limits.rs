//! Limits (SPEC §6.3) are process-wide, so this test has its own binary: lowering one while
//! other tests write or read files in the same process makes them fail.

mod common;

use common::*;
use gulfo::File;

/// Lowering a limit makes files that need more fail to open.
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
