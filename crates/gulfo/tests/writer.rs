//! Cross-language checks of the writer: the Rust writer and the Python one (run with
//! `uv run` in `reference/`) write the same files through the same operations, and
//! each language reads both. Reads must agree exactly, overviews included, as must grid
//! fingerprints and catalogs. Compaction is checked both ways too.

mod common;

use common::*;

use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

use gulfo::{File, Grids, Merge, compact};

const SCRIPT: &str = r#"
import hashlib, json, sys
import numpy as np
import polars as pl
import gulfo_reference
from gulfo_reference import coverage as cov, table as T

NAN = np.float32(np.nan)


def V(e0, n, ys, r0, h, c0, w):
    e = np.arange(e0, e0 + n)[:, None, None, None]
    y = np.asarray(ys)[None, :, None, None]
    r = np.arange(r0, r0 + h)[None, None, :, None]
    c = np.arange(c0, c0 + w)[None, None, None, :]
    v = ((e * 7 + y * 13 + r * 31 + c * 17) % 1000).astype(np.float32) / np.float32(10)
    hole = (e == 1) & (r < 64) & (c < 64)
    return np.where(np.broadcast_to(hole, v.shape), NAN, v).astype(np.float32)


def N(e0, n, h, w):
    e = np.arange(e0, e0 + n)[:, None, None]
    r = np.arange(h)[None, :, None]
    c = np.arange(w)[None, None, :]
    v = ((e * 5 + r * 3 + c) % 200).astype(np.int16)
    return np.where((r + c) % 5 == 0, np.int16(-1), v).astype(np.int16)


def W(e0, n, k, m):
    e = np.arange(e0, e0 + n)[:, None, None]
    j = np.arange(k)[None, :, None]
    i = np.arange(m)[None, None, :]
    v = ((e * 11 + j * 7 + i * 13) % 500).astype(np.float64) / 4
    return np.where(np.broadcast_to(i % 9 == 0, v.shape), np.nan, v)


def mask():
    r = np.arange(300)[:, None]
    c = np.arange(200)[None, :]
    return ~((r >= 250) & (c >= 150)) & ((r * 3 + c) % 11 != 0)


def write_regular(p, stream):
    g = gulfo_reference.RegularGrid("EPSG:32615", [0, 10, 0, 3000, 0, -10], (300, 200), mask=mask())
    f = gulfo_reference.create(p, g, attrs={"title": "t"}, stream=stream)
    v = f.create_array("v", "float32", axes={"year": [2020, 2030, 2040]}, chunks=(1, 2, 64, 64), overview="mean")
    n = f.create_array("n", "int16", chunks=(2, 128, 128), fill_value=-1, overview="max")
    v.append(pl.DataFrame({"scenario": ["a", "b"], "n": [1, 2]}), V(0, 2, [0, 1, 2], 0, 300, 0, 200))
    n.append(pl.DataFrame({"id": [1, 2, 3]}), N(0, 3, 300, 200))
    v.append(pl.DataFrame({"scenario": ["c"], "n": [3]}))
    v.write(V(2, 1, [0, 1, 2], 100, 40, 30, 50), entry=2, window_origin=(100, 30))
    v.write(V(2, 1, [1], 5, 10, 5, 10), entry=2, window_origin=(5, 5), year=1)
    v.extend_axis("year", [2050])
    v.write(V(0, 1, [3], 0, 300, 0, 200), entry=0, year=3)
    f.close()


def append_regular(p, threshold=None, merge_full=False):
    f = gulfo_reference.open_file(p, "a", compact_threshold=threshold, merge_full=merge_full)
    f["v"].append(pl.DataFrame({"scenario": ["d"], "n": [4]}), V(3, 1, [0, 1, 2, 3], 0, 300, 0, 200))
    f["v"].write(V(1, 1, [3], 200, 64, 64, 64), entry=1, window_origin=(200, 64), year=3)
    f.close()


def write_irregular(p, how, topo):
    g = gulfo_reference.open_file(topo).grid
    if how == "embed":
        f = gulfo_reference.create(p, g)
    elif how == "reference":
        f = gulfo_reference.create(p, grid_file=g)
    else:
        f = gulfo_reference.create(p, grid_file=g, cells=g.ids(0)[::3])
    m = f.grid.spatial_shape(0)[0]
    ov = {} if how == "subset" else {"overview": "mean"}
    w = f.create_array("w", "float64", axes={"k": ["x", "z", "y"]}, chunks=(1, 2, 64), **ov)
    w.append(pl.DataFrame({"run": [10, 20]}), W(0, 2, 3, m))
    f.close()


def summary(p, topo):
    f = gulfo_reference.open_file(p, grids=topo)
    out = {"fingerprint": f.grid.fingerprint, "attrs": f.attrs, "arrays": {}}
    for name, a in sorted(f.arrays.items()):
        levels = []
        for lv in range(a.levels + 1):
            d = np.ascontiguousarray(a.read(level=lv).data)
            levels.append([list(d.shape), hashlib.sha256(d.astype(d.dtype.newbyteorder("<")).tobytes()).hexdigest()])
        k = len(a.axes)
        rows = np.asarray(cov.encode(a._cov[: a.n_entries], k), np.int64).reshape(-1, 2 + 2 * k).tolist()
        out["arrays"][name] = {
            "levels": levels,
            "coverage": rows,
            "catalog": T.digest(a.catalog) if len(a.catalog) else None,
            "axes": {x.name: x.values.tolist() for x in a.axes},
        }
    return out


cmd = sys.argv[1]
if cmd == "regular":
    write_regular(sys.argv[2], sys.argv[3] == "stream")
elif cmd == "append":
    threshold = float(sys.argv[3]) if len(sys.argv) > 3 and sys.argv[3] != "-" else None
    append_regular(sys.argv[2], threshold, len(sys.argv) > 4 and sys.argv[4] == "full")
elif cmd == "irregular":
    write_irregular(sys.argv[2], sys.argv[3], sys.argv[4])
elif cmd == "compact":
    merge = {"all": True, "none": False, "full": "full"}[sys.argv[4]]
    gulfo_reference.compact(sys.argv[2], None if sys.argv[3] == "-" else sys.argv[3], merge=merge, grids=sys.argv[5])
elif cmd == "summary":
    print(json.dumps(summary(sys.argv[2], sys.argv[3])))
"#;

/// Run the Python script with `args`; returns its stdout.
fn py(dir: &Path, args: &[&str]) -> String {
    let script = dir.join("interop.py");
    if !script.exists() {
        std::fs::write(&script, SCRIPT).unwrap();
    }
    let out = Command::new("uv")
        .current_dir(repo())
        .args(["run", "--quiet", "--project", "reference", "python"])
        .arg(&script)
        .args(args)
        .output()
        .expect("running uv");
    assert!(out.status.success(), "python {args:?} failed:\n{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn py_summary(dir: &Path, p: &Path) -> Value {
    serde_json::from_str(&py(dir, &["summary", s(p), s(&topo())])).unwrap()
}

// --- reading ------------------------------------------------------------------------------

/// Python's summary without the fields the Rust one lacks.
fn comparable(mut v: Value) -> Value {
    for a in v["arrays"].as_object_mut().unwrap().values_mut() {
        a.as_object_mut().unwrap().remove("axes");
    }
    v
}

/// Both readers agree on both files, which hold the same content.
fn check_pair(dir: &Path, rs: &Path, pyf: &Path) -> Value {
    let a = rust_summary(rs);
    let b = rust_summary(pyf);
    assert_eq!(a, b, "Rust reads the Rust-written and Python-written files differently");
    let c = py_summary(dir, rs);
    let d = py_summary(dir, pyf);
    assert_eq!(c, d, "Python reads the Rust-written and Python-written files differently");
    assert_eq!(comparable(c.clone()), a, "Rust and Python read the same file differently");
    c
}

#[test]
fn regular() {
    let dir = scratch("regular");
    let (rs, pyf) = (dir.join("rs.gulfo"), dir.join("py.gulfo"));
    write_regular(&rs, false);
    py(&dir, &["regular", s(&pyf), "file"]);
    let sum = check_pair(&dir, &rs, &pyf);
    assert_eq!(sum["arrays"]["v"]["axes"]["year"], json!([2020, 2030, 2040, 2050]));
    assert_eq!(sum["arrays"]["v"]["levels"].as_array().unwrap().len(), 2);
    assert!(sum["fingerprint"].as_str().is_some_and(|s| !s.is_empty()));

    // An append session in each language, on each file.
    let (rs2, py2) = (dir.join("rs2.gulfo"), dir.join("py2.gulfo"));
    std::fs::copy(&rs, &rs2).unwrap();
    std::fs::copy(&pyf, &py2).unwrap();
    let (rs3, py3) = (dir.join("rs3.gulfo"), dir.join("py3.gulfo"));
    std::fs::copy(&rs, &rs3).unwrap();
    std::fs::copy(&pyf, &py3).unwrap();
    append_regular(&rs);
    py(&dir, &["append", s(&pyf)]);
    append_regular(&py2);
    py(&dir, &["append", s(&rs2)]);
    let sum = check_pair(&dir, &rs, &pyf);
    assert_eq!(check_pair(&dir, &rs2, &py2), sum);

    // Append sessions that compact in place on close (merging full chunks only).
    for (name, threshold, full) in [("threshold", Some(1.0), false), ("merge_full", None, true)] {
        let r = dir.join(format!("rs-{name}.gulfo"));
        std::fs::copy(&rs3, &r).unwrap();
        append_regular_with(&r, threshold, full);
        let q = dir.join(format!("py-{name}.gulfo"));
        std::fs::copy(&py3, &q).unwrap();
        let t = threshold.map_or("-".to_string(), |t| t.to_string());
        py(&dir, &["append", s(&q), &t, if full { "full" } else { "-" }]);
        assert_eq!(check_pair(&dir, &r, &q), sum, "{name}");
        let (a, b) = (file_len(&r) as f64, file_len(&q) as f64);
        assert!((a - b).abs() <= 0.01 * b, "{name}: {a} vs {b} bytes");
        // the same session without compaction (`rs`) leaves another layout
        assert_ne!(file_len(&r), file_len(&rs), "{name}: not compacted");
    }

    // Compaction: Rust compacts its own file and Python's, in place and to a copy, and
    // Python compacts Rust's; every result reads the same.
    for (merge, name) in [(Merge::All, "all"), (Merge::Full, "full"), (Merge::None, "none")] {
        let rd = dir.join(format!("rs-{name}.gulfo"));
        let pd = dir.join(format!("py-{name}.gulfo"));
        compact(&rs, Some(&rd), 0.01, merge, &Grids::none()).unwrap();
        py(&dir, &["compact", s(&pyf), s(&pd), name, s(&topo())]);
        assert_eq!(check_pair(&dir, &rd, &pd), sum, "merge={name}");
        // Not byte-identical (JSON layout, codec ties), but the same size within a little.
        let (a, b) = (file_len(&rd) as f64, file_len(&pd) as f64);
        assert!((a - b).abs() <= 0.01 * b, "merge={name}: {a} vs {b} bytes");
    }
    let before = file_len(&py2);
    let st = compact(&py2, None, 0.01, Merge::All, &Grids::none()).unwrap();
    assert_eq!(st.size_before, before);
    assert_eq!(st.size_after, file_len(&py2));
    py(&dir, &["compact", s(&rs2), "-", "all", s(&topo())]);
    assert_eq!(check_pair(&dir, &rs2, &py2), sum);
    // Merged files compacted again: nothing left to merge, still the same content.
    compact(&rs2, None, 0.01, Merge::All, &Grids::none()).unwrap();
    assert_eq!(rust_summary(&rs2), rust_summary(&py2));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stream() {
    let dir = scratch("stream");
    let (rs, pyf) = (dir.join("rs.gulfo"), dir.join("py.gulfo"));
    write_regular(&rs, true);
    py(&dir, &["regular", s(&pyf), "stream"]);
    let sum = check_pair(&dir, &rs, &pyf);
    // A stream's header has no footer pointer (SPEC §7).
    let b = std::fs::read(&rs).unwrap();
    let f = File::open(&rs, &Grids::none()).unwrap();
    assert_eq!(f.header().unwrap().footer_offset, 0, "{} bytes", b.len());
    // Appending to a stream commits normally, in either language.
    append_regular(&rs);
    py(&dir, &["append", s(&pyf)]);
    let after = check_pair(&dir, &rs, &pyf);
    assert_ne!(after, sum);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn irregular() {
    let dir = scratch("irregular");
    let grid_fp = File::open(topo(), &Grids::none()).unwrap().grid.fingerprint().unwrap().to_string();
    for how in ["embed", "reference", "subset"] {
        let (rs, pyf) = (dir.join(format!("rs-{how}.gulfo")), dir.join(format!("py-{how}.gulfo")));
        write_irregular(&rs, how);
        py(&dir, &["irregular", s(&pyf), how, s(&topo())]);
        let sum = check_pair(&dir, &rs, &pyf);
        let levels = sum["arrays"]["w"]["levels"].as_array().unwrap().len();
        assert_eq!(levels, if how == "subset" { 1 } else { 3 }, "{how}");
        if how != "subset" {
            assert_eq!(sum["fingerprint"], json!(grid_fp), "{how}");
        }
        let rd = dir.join(format!("rs-{how}-c.gulfo"));
        compact(&pyf, Some(&rd), 0.01, Merge::All, &grids()).unwrap();
        assert_eq!(py_summary(&dir, &rd), sum, "{how}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn grids_are_resolved_once() {
    use gulfo::{Error, GridSource, GridTarget};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = scratch("grids");
    for how in ["reference", "subset"] {
        write_irregular(&dir.join(format!("{how}.gulfo")), how);
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let n = calls.clone();
    let grids = Grids::new(vec![GridSource::Lookup(Arc::new(move |_| {
        n.fetch_add(1, Ordering::SeqCst);
        Ok(Some(GridTarget::Path(topo())))
    }))]);
    for name in ["reference", "subset", "reference"] {
        File::open(dir.join(format!("{name}.gulfo")), &grids).unwrap();
    }
    let fp = File::open(topo(), &Grids::none()).unwrap().grid.fingerprint().unwrap().to_string();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(grids.cached(), vec![fp.clone()]);

    // a target with another fingerprint is an error; a lookup's own error comes through
    let other = dir.join("reference.gulfo");
    let regular = topo().with_file_name("regular.gulfo");
    let wrong = Grids::new(vec![GridSource::Map([(fp.clone(), GridTarget::Path(regular.clone()))].into())]);
    assert!(matches!(File::open(&other, &wrong), Err(Error::Format(_))));
    let wrong = Grids::new(vec![GridSource::Path(regular)]);
    assert!(matches!(File::open(&other, &wrong), Err(Error::GridNotFound(_))));
    let failing = Grids::new(vec![GridSource::Lookup(Arc::new(|_| Err(Error::External("offline".into()))))]);
    assert!(matches!(File::open(&other, &failing), Err(Error::External(e)) if e.to_string() == "offline"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn regular_mask_is_read_on_first_use() {
    use gulfo::Grid;
    use gulfo::container::{FileSource, Ref, read_manifest};

    let dir = scratch("lazy-mask");
    let p = dir.join("regular.gulfo");
    std::fs::copy(repo().join("conformance/files/regular.gulfo"), &p).unwrap();
    let (man, _) = read_manifest(&FileSource::open(&p).unwrap()).unwrap();
    let r = Ref::from_json(&man["grid"]["mask"]).unwrap();
    // corrupt the mask record: opening and reading values don't need it, the mask does
    let mut b = std::fs::read(&p).unwrap();
    b[(r.offset + r.length / 2) as usize] ^= 0xff;
    std::fs::write(&p, b).unwrap();
    let f = File::open(&p, &Grids::none()).unwrap();
    for a in &f.arrays {
        a.read(0).unwrap();
    }
    let Grid::Regular(g) = &*f.grid else { panic!("not a regular grid") };
    assert!(g.mask(0).is_err());
    assert!(File::open(repo().join("conformance/files/regular.gulfo"), &Grids::none()).is_ok_and(|f| match &*f.grid {
        Grid::Regular(g) => g.mask(1).unwrap().is_some(),
        _ => false,
    }));
    let _ = std::fs::remove_dir_all(&dir);
}
