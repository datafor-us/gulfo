//! The C interface, from C (`tests/c`, built with the system C compiler) and from Fortran
//! (`tests/fortran`, built with `gfortran` and the module in `fortran/gulfo.f90`). Each program
//! writes a file of the writer tests, the regular-grid one or the irregular-grid one (embedded,
//! referenced or on a subset, then compacted), which must read exactly like the one the Rust
//! API writes (and so like Python's: see `gulfo/tests/writer.rs`).

#[path = "../../gulfo/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;

fn here() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// libgulfo_c.a, built now: `cargo test` builds the library for Rust only.
fn static_lib() -> PathBuf {
    static LIB: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    LIB.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = run(Command::new(cargo).current_dir(here()).args(["build", "--quiet", "-p", "gulfo-c", "--message-format=json"]));
        out.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == "gulfo_c")
            .flat_map(|m| m["filenames"].as_array().cloned().unwrap_or_default())
            .filter_map(|f| f.as_str().map(PathBuf::from))
            .find(|f| f.extension().is_some_and(|e| e == "a"))
            .expect("cargo built no libgulfo_c.a")
    })
    .clone()
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(
        out.status.success(),
        "{cmd:?} failed ({}):\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// Link flags for the static library's system dependencies.
const SYS_LIBS: [&str; 4] = ["-lpthread", "-ldl", "-lm", "-lgcc_s"];

/// Write with the program (`<path> [stream]`) and compare with the Rust API's file.
fn check_program(exe: &Path, dir: &Path) {
    for stream in [false, true] {
        let ours = dir.join(format!("prog-{stream}.gulfo"));
        let reference = dir.join(format!("rust-{stream}.gulfo"));
        let mut cmd = Command::new(exe);
        cmd.arg(&ours);
        if stream {
            cmd.arg("stream");
        }
        assert_eq!(run(&mut cmd).trim(), "ok");
        write_regular(&reference, stream);
        assert_eq!(rust_summary(&ours), rust_summary(&reference), "stream={stream}");
    }
}

/// Build a C test program.
fn cc(src: &str, exe: &Path) {
    run(Command::new("cc")
        .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-O1", "-o"])
        .arg(exe)
        .arg(here().join("tests/c").join(src))
        .arg("-I")
        .arg(here().join("include"))
        .arg(static_lib())
        .args(SYS_LIBS));
}

#[test]
fn c() {
    let dir = scratch("abi-c");
    let exe = dir.join("regular");
    cc("regular.c", &exe);
    check_program(&exe, &dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Run an irregular-grid program for each way of holding the grid, and check the file it
/// writes, and its compacted copy, against the Rust writer's.
fn check_irregular(exe: &Path, dir: &Path) {
    for how in ["embed", "reference", "subset"] {
        let ours = dir.join(format!("prog-{how}.gulfo"));
        let reference = dir.join(format!("rust-{how}.gulfo"));
        assert_eq!(run(Command::new(exe).arg(&ours).arg(topo()).arg(how)).trim(), "ok");
        write_irregular(&reference, how);
        let want = rust_summary(&reference);
        assert_eq!(rust_summary(&ours), want, "{how}");
        assert_eq!(rust_summary(&dir.join(format!("prog-{how}.gulfo.c.gulfo"))), want, "{how}, compacted");
    }
}

/// Build a Fortran test program with the module.
fn gfortran(src: &str, exe: &Path, dir: &Path) {
    run(Command::new("gfortran")
        .args(["-std=f2018", "-Wall", "-Werror", "-O1", "-J"])
        .arg(dir)
        .arg("-o")
        .arg(exe)
        .arg(here().join("fortran/gulfo.f90"))
        .arg(here().join("tests/fortran").join(src))
        .arg(static_lib())
        .args(SYS_LIBS));
}

#[test]
fn c_irregular() {
    let dir = scratch("abi-c-irregular");
    let exe = dir.join("irregular");
    cc("irregular.c", &exe);
    check_irregular(&exe, &dir);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fortran() {
    let dir = scratch("abi-fortran");
    let exe = dir.join("regular");
    gfortran("regular.f90", &exe, &dir);
    check_program(&exe, &dir);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fortran_irregular() {
    let dir = scratch("abi-fortran-irregular");
    let exe = dir.join("irregular");
    gfortran("irregular.f90", &exe, &dir);
    check_irregular(&exe, &dir);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn c_analysis() {
    let dir = scratch("abi-c-analysis");
    let exe = dir.join("analysis");
    cc("analysis.c", &exe);
    assert_eq!(run(Command::new(&exe).arg(&dir)).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fortran_analysis() {
    let dir = scratch("abi-fortran-analysis");
    let exe = dir.join("analysis");
    gfortran("analysis.f90", &exe, &dir);
    assert_eq!(run(Command::new(&exe).arg(&dir)).trim(), "ok");
    let _ = std::fs::remove_dir_all(&dir);
}
