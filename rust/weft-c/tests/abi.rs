//! The C interface, from C (`tests/c/regular.c`, built with the system C compiler) and from
//! Fortran (`tests/fortran/regular.f90`, when `gfortran` is installed): each writes the
//! regular-grid file of the writer tests, which must read exactly like the one the Rust API
//! writes (and so like Python's: see `weft/tests/writer.rs`), and checks what it reads back.

#[path = "../../weft/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;

fn here() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// libweft_c.a, built now: `cargo test` builds the library for Rust only.
fn static_lib() -> PathBuf {
    static LIB: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    LIB.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = run(Command::new(cargo).current_dir(here()).args(["build", "--quiet", "-p", "weft-c", "--message-format=json"]));
        out.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == "weft_c")
            .flat_map(|m| m["filenames"].as_array().cloned().unwrap_or_default())
            .filter_map(|f| f.as_str().map(PathBuf::from))
            .find(|f| f.extension().is_some_and(|e| e == "a"))
            .expect("cargo built no libweft_c.a")
    })
    .clone()
}

fn has(tool: &str) -> bool {
    Command::new(tool).arg("--version").output().is_ok_and(|o| o.status.success())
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
        let ours = dir.join(format!("prog-{stream}.weft"));
        let reference = dir.join(format!("rust-{stream}.weft"));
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

#[test]
fn c_irregular() {
    let dir = scratch("abi-c-irregular");
    let exe = dir.join("irregular");
    cc("irregular.c", &exe);
    for how in ["embed", "reference", "subset"] {
        let ours = dir.join(format!("c-{how}.weft"));
        let reference = dir.join(format!("rust-{how}.weft"));
        assert_eq!(run(Command::new(&exe).arg(&ours).arg(topo()).arg(how)).trim(), "ok");
        write_irregular(&reference, how);
        let want = rust_summary(&reference);
        assert_eq!(rust_summary(&ours), want, "{how}");
        let compacted = dir.join(format!("c-{how}.weft.c.weft"));
        assert_eq!(rust_summary(&compacted), want, "{how}, compacted");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fortran() {
    if !has("gfortran") {
        eprintln!("skipped: gfortran is not installed");
        return;
    }
    let dir = scratch("abi-fortran");
    let exe = dir.join("regular");
    run(Command::new("gfortran")
        .args(["-std=f2018", "-Wall", "-O1", "-J"])
        .arg(&dir)
        .arg("-o")
        .arg(&exe)
        .arg(here().join("fortran/weft.f90"))
        .arg(here().join("tests/fortran/regular.f90"))
        .arg(static_lib())
        .args(SYS_LIBS));
    check_program(&exe, &dir);
    let _ = std::fs::remove_dir_all(&dir);
}
