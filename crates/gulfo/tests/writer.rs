//! Checks of the writer through its own reader: what a session writes reads back as written,
//! and append sessions, compaction modes and copies keep the content the same. Files are
//! also checked by the independent Python reader (`reference/`) in the bindings' tests and the
//! conformance corpus.

mod common;

use common::*;

use serde_json::json;

use gulfo::data::Data;
use gulfo::{File, Grids, Merge, compact};

/// Level 0 of `n` is what was written, with masked-out cells at the fill value.
fn check_n(p: &std::path::Path) {
    let f = File::open(p, &Grids::none()).unwrap();
    let got = f.array("n").unwrap().read(0).unwrap();
    let want = n_data(0, 3, 300, 200);
    let m = mask();
    let (Data::Int16(g), Data::Int16(w)) = (&got.data, &want.data) else { panic!("dtype") };
    for (i, (a, b)) in g.iter().zip(w).enumerate() {
        assert_eq!(*a, if m[i % m.len()] { *b } else { -1 }, "n at {i}");
    }
}

#[test]
fn regular() {
    let dir = scratch("regular");
    let rs = dir.join("rs.gulfo");
    write_regular(&rs, false);
    check_n(&rs);
    let sum = rust_summary(&rs);
    assert_eq!(sum["arrays"]["v"]["levels"].as_array().unwrap().len(), 2);
    assert!(sum["fingerprint"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(sum["attrs"]["title"], json!("t"));

    // Compaction keeps the content, in every merge mode, in place and to a copy.
    for (merge, name) in [(Merge::All, "all"), (Merge::Full, "full"), (Merge::None, "none")] {
        let rd = dir.join(format!("rs-{name}.gulfo"));
        compact(&rs, Some(&rd), 0.01, merge, &Grids::none()).unwrap();
        assert_eq!(rust_summary(&rd), sum, "merge={name}");
        let ip = dir.join(format!("in-place-{name}.gulfo"));
        std::fs::copy(&rs, &ip).unwrap();
        let st = compact(&ip, None, 0.01, merge, &Grids::none()).unwrap();
        assert_eq!(st.size_after, file_len(&ip));
        assert_eq!(rust_summary(&ip), sum, "in place, merge={name}");
    }

    // An append session; the same session compacting on close gives the same content.
    let base = dir.join("base.gulfo");
    std::fs::copy(&rs, &base).unwrap();
    append_regular(&rs);
    let after = rust_summary(&rs);
    assert_ne!(after, sum);
    for (name, threshold, full) in [("threshold", Some(1.0), false), ("merge_full", None, true)] {
        let r = dir.join(format!("rs-{name}.gulfo"));
        std::fs::copy(&base, &r).unwrap();
        append_regular_with(&r, threshold, full);
        assert_eq!(rust_summary(&r), after, "{name}");
        assert_ne!(file_len(&r), file_len(&rs), "{name}: not compacted");
    }
    // Appending to a compacted file gives the same content as appending to the original.
    let c = dir.join("compacted.gulfo");
    compact(&base, Some(&c), 0.01, Merge::All, &Grids::none()).unwrap();
    append_regular(&c);
    assert_eq!(rust_summary(&c), after);
    // Merged files compacted again: nothing left to merge, still the same content.
    compact(&c, None, 0.01, Merge::All, &Grids::none()).unwrap();
    assert_eq!(rust_summary(&c), after);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stream() {
    let dir = scratch("stream");
    let (rs, plain) = (dir.join("rs.gulfo"), dir.join("plain.gulfo"));
    write_regular(&rs, true);
    write_regular(&plain, false);
    let sum = rust_summary(&rs);
    assert_eq!(sum, rust_summary(&plain));
    // A stream's header has no footer pointer (SPEC §7).
    let f = File::open(&rs, &Grids::none()).unwrap();
    assert_eq!(f.header().unwrap().footer_offset, 0);
    drop(f);
    // Appending to a stream commits normally.
    append_regular(&rs);
    append_regular(&plain);
    let after = rust_summary(&rs);
    assert_ne!(after, sum);
    assert_eq!(after, rust_summary(&plain));
    assert_ne!(File::open(&rs, &Grids::none()).unwrap().header().unwrap().footer_offset, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn irregular() {
    let dir = scratch("irregular");
    let grid_fp = File::open(topo(), &Grids::none()).unwrap().grid.fingerprint().unwrap().to_string();
    let mut full = None;
    for how in ["embed", "reference", "subset"] {
        let rs = dir.join(format!("rs-{how}.gulfo"));
        write_irregular(&rs, how);
        let sum = rust_summary(&rs);
        let levels = sum["arrays"]["w"]["levels"].as_array().unwrap().len();
        assert_eq!(levels, if how == "subset" { 1 } else { 3 }, "{how}");
        if how != "subset" {
            assert_eq!(sum["fingerprint"], json!(grid_fp), "{how}");
            // embedding or referencing the grid doesn't change the arrays
            let arrays = sum["arrays"].clone();
            assert_eq!(full.get_or_insert(arrays.clone()), &arrays, "{how}");
        }
        let rd = dir.join(format!("rs-{how}-c.gulfo"));
        compact(&rs, Some(&rd), 0.01, Merge::All, &grids()).unwrap();
        assert_eq!(rust_summary(&rd), sum, "{how}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// An array written a window at a time, some cells of an irregular grid each.
#[test]
fn irregular_in_windows() {
    use gulfo::data::{DType, Data, NdArray};
    use gulfo::overview::Method;
    use gulfo::{ArraySpec, NewGrid};

    let dir = scratch("irregular-windows");
    let g = File::open(topo(), &Grids::none()).unwrap().grid.clone();
    let m = g.spatial_shape(0)[0];
    let whole = w_data(0, 2, 3, m);
    let mut sums = vec![];
    for windows in [false, true] {
        let p = dir.join(format!("{windows}.gulfo"));
        let mut f = File::create(&p, NewGrid::Reference(g.clone()), json!({}), false).unwrap();
        let spec = ArraySpec::new(DType::Float64, &[1, 2, 64]).axis("k", strings("k", &["x", "z", "y"]), None).overview(Method::Mean);
        let w = f.create_array("w", spec).unwrap();
        let runs = table(vec![ints("run", &[10, 20])]);
        if windows {
            w.append(&runs, None).unwrap();
            for from in (0..m).step_by(128) {
                let n = 128.min(m - from);
                let data: Vec<f64> = whole.data.to_f64().chunks(m).flat_map(|r| r[from..from + n].to_vec()).collect();
                w.write(&NdArray::new(vec![2, 3, n], Data::Float64(data)).unwrap(), 0, &[], (from, 0)).unwrap();
            }
        } else {
            w.append(&runs, Some(&whole)).unwrap();
        }
        f.close().unwrap();
        sums.push(rust_summary(&p));
    }
    assert_eq!(sums[0], sums[1]);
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

/// Everything an open reads (axis values, catalogs, coverage, page directories) is after the
/// trailer's open-block offset; the index pages, chunks and slices are before it (SPEC §2.4).
fn check_open_block(p: &std::path::Path) {
    use gulfo::container::{FileSource, Ref, read_manifest, read_record, read_trailer};
    use gulfo::table::decode_i64;

    let src = FileSource::open(p).unwrap();
    let (man, foot) = read_manifest(&src).unwrap();
    let t = read_trailer(&src).unwrap().expect("a trailer");
    assert_eq!(t.footer, foot);
    let mut opened = 0;
    for (name, a) in man["arrays"].as_object().unwrap() {
        let mut refs: Vec<Ref> = Vec::new();
        for x in a["axes"].as_array().unwrap() {
            refs.push(Ref::from_json(&x["values"]).unwrap());
            if let Some(b) = x.get("bounds") {
                refs.push(Ref::from_json(b).unwrap());
            }
        }
        for key in ["catalog", "coverage"] {
            if !a[key].is_null() {
                refs.push(Ref::from_json(&a[key]).unwrap());
            }
        }
        let k = a["axes"].as_array().unwrap().len();
        let mut names: Vec<String> = ["chunks_offset", "chunks_length", "slices_offset", "slices_length"].map(String::from).to_vec();
        names.extend((1..=k).map(|i| format!("n_{i}")));
        for d in a["index"].as_array().unwrap() {
            let d = Ref::from_json(d).unwrap();
            refs.push(d);
            let rows = decode_i64(&read_record(&src, d).unwrap(), &names).unwrap();
            for r in rows.chunks_exact(4 + k) {
                for (o, l) in [(r[0], r[1]), (r[2], r[3])] {
                    assert!(l == 0 || (o as u64) + (l as u64) <= t.open, "{name}: index page after the open block");
                }
            }
        }
        for r in refs {
            assert!(r.offset >= t.open && r.offset + r.length <= foot.offset, "{name}: {r:?} outside the open block");
            opened += r.length;
        }
    }
    // nothing else is in the open block
    assert_eq!(opened, foot.offset - t.open, "{}", p.display());
}

#[test]
fn open_block() {
    let dir = scratch("open-block");
    let p = dir.join("a.gulfo");
    write_regular(&p, false);
    check_open_block(&p);
    append_regular(&p);
    check_open_block(&p);
    let c = dir.join("c.gulfo");
    compact(&p, Some(&c), 0.01, Merge::All, &Grids::none()).unwrap();
    check_open_block(&c);
    compact(&p, None, 0.0, Merge::All, &Grids::none()).unwrap();
    check_open_block(&p);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn axis_bounds_and_names() {
    use gulfo::data::{DType, Scalar};
    use gulfo::{ArraySpec, AxisSpec, NewGrid, RegularGrid};
    use serde_json::Map;

    let dir = scratch("axis-bounds");
    let keep = std::env::var("KEEP").is_ok();
    let p = dir.join("b.gulfo");
    let g = || NewGrid::Regular(RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, 30.0, 0.0, -10.0], (3, 2), None, None).unwrap());
    let mut f = File::create(&p, g(), json!({}), false).unwrap();
    let mut attrs = Map::new();
    attrs.insert("long_name".into(), json!("water year"));
    let wy = AxisSpec::new("wy", ints("wy", &[2020, 2021]), None)
        .bounds(ints("s", &[20191001, 20201001]), ints("e", &[20200930, 20210930]))
        .attrs(attrs.clone());
    f.create_array("v", ArraySpec::new(DType::Int16, &[1, 2, 3, 2]).fill(Scalar::Int(-1)).axis_spec(wy)).unwrap();
    let v = f.array_mut("v").unwrap();
    v.append(&table(vec![ints("run", &[1])]), None).unwrap();
    // an axis with bounds is extended with bounds
    assert!(v.extend_axis("wy", &ints("wy", &[2022])).is_err());
    v.extend_axis_with_bounds("wy", &ints("wy", &[2022]), Some((&ints("s", &[20211001]), &ints("e", &[20220930])))).unwrap();
    // reserved and invalid names, and catalog rules (SPEC §1.2)
    for bad in ["x", "entry", "cell", "a\u{7}", "e\u{301}"] {
        assert!(f.create_array("w", ArraySpec::new(DType::Int16, &[1, 1, 3, 2]).axis(bad, ints(bad, &[1]), None)).is_err(), "{bad:?}");
    }
    assert!(f.create_array("", ArraySpec::new(DType::Int16, &[1, 3, 2])).is_err());
    let v = f.array_mut("v").unwrap();
    assert!(v.append(&table(vec![ints("run", &[2]), ints("wy", &[1])]), None).is_err());
    assert!(v.append(&table(vec![ints("__run", &[2])]), None).is_err());
    f.close().unwrap();

    let check = |p: &std::path::Path| {
        let f = File::open(p, &Grids::none()).unwrap();
        let a = f.array("v").unwrap().axis("wy").unwrap();
        let (s, e) = a.bounds.as_ref().expect("bounds");
        assert_eq!(s.values.as_i64().unwrap(), vec![20191001, 20201001, 20211001]);
        assert_eq!(e.values.as_i64().unwrap(), vec![20200930, 20210930, 20220930]);
        assert_eq!(a.attrs, attrs);
    };
    check(&p);
    let c = dir.join("c.gulfo");
    compact(&p, Some(&c), 0.0, Merge::All, &Grids::none()).unwrap();
    check(&c);
    check_open_block(&p);
    check_open_block(&c);
    if !keep {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn identity_requires_and_unknown_keys() {
    use gulfo::container::{FileSource, read_manifest};

    let dir = scratch("identity");
    let p = dir.join("a.gulfo");
    write_regular(&p, false);
    let man = |p: &std::path::Path| read_manifest(&FileSource::open(p).unwrap()).unwrap().0;
    let m1 = man(&p);
    let uuid = m1["uuid"].as_str().unwrap().to_string();
    assert!(gulfo::file::valid_uuid(&uuid));
    assert_eq!(m1["generation"], json!(1));
    assert_eq!(m1["created_by"], json!(gulfo::SOFTWARE));
    assert_eq!(m1["written_by"], json!(gulfo::SOFTWARE));
    append_regular(&p);
    let m2 = man(&p);
    assert_eq!((m2["uuid"].as_str().unwrap(), &m2["generation"]), (uuid.as_str(), &json!(2)));
    // compaction keeps the uuid and counts a commit, in place and into a copy
    let c = dir.join("c.gulfo");
    compact(&p, Some(&c), 0.0, Merge::All, &Grids::none()).unwrap();
    assert_eq!((man(&c)["uuid"].as_str().unwrap(), &man(&c)["generation"]), (uuid.as_str(), &json!(3)));
    compact(&p, None, 0.0, Merge::All, &Grids::none()).unwrap();
    assert_eq!(man(&p)["generation"], json!(3));

    // seeded UUIDs repeat
    let (s1, s2) = (dir.join("s1.gulfo"), dir.join("s2.gulfo"));
    gulfo::set_uuid_seed(Some(7));
    write_regular(&s1, false);
    gulfo::set_uuid_seed(Some(7));
    write_regular(&s2, false);
    gulfo::set_uuid_seed(None);
    assert_eq!(man(&s1)["uuid"], man(&s2)["uuid"]);
    assert_ne!(man(&s1)["uuid"], json!(uuid));

    // unknown keys survive a commit; unknown features block reading or writing (SPEC §2.6)
    let edit = |p: &std::path::Path, f: &dyn Fn(&mut serde_json::Value)| {
        let f2 = File::open_append(p, &Grids::none()).unwrap();
        let mut m = f2.manifest.clone();
        f(&mut m);
        f2.close().unwrap();
        rewrite_manifest(p, &m);
    };
    edit(&c, &|m| {
        m["org.example.note"] = json!({"a": 1});
        m["arrays"]["v"]["org.example.k"] = json!(true);
        m["arrays"]["v"]["axes"][0]["org.example.a"] = json!(2);
    });
    append_regular(&c);
    let m = man(&c);
    assert_eq!(m["org.example.note"], json!({"a": 1}));
    assert_eq!(m["arrays"]["v"]["org.example.k"], json!(true));
    assert_eq!(m["arrays"]["v"]["axes"][0]["org.example.a"], json!(2));
    edit(&c, &|m| m["requires"] = json!({"write": ["org.example.x"]}));
    assert!(File::open(&c, &Grids::none()).is_ok());
    let e = File::open_append(&c, &Grids::none()).err().unwrap().to_string();
    assert!(e.contains("org.example.x"), "{e}");
    assert!(compact(&c, None, 0.0, Merge::All, &Grids::none()).is_err());
    edit_raw(&c, &|m| m["arrays"]["n"]["requires"] = json!({"read": ["org.example.y"]}));
    let e = File::open(&c, &Grids::none()).err().unwrap().to_string();
    assert!(e.contains("org.example.y"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Commit `m` as the file's manifest, without any checks (a test's raw edit).
fn rewrite_manifest(p: &std::path::Path, m: &serde_json::Value) {
    let w = gulfo::container::Writer::append(p).unwrap();
    w.commit(m).unwrap();
}

fn edit_raw(p: &std::path::Path, f: &dyn Fn(&mut serde_json::Value)) {
    use gulfo::container::{FileSource, read_manifest};
    let mut m = read_manifest(&FileSource::open(p).unwrap()).unwrap().0;
    f(&mut m);
    rewrite_manifest(p, &m);
}

#[test]
fn array_stats() {
    use gulfo::container::{FileSource, read_manifest};
    use gulfo::data::{DType, NdArray, Scalar};
    use gulfo::{ArraySpec, NewGrid, RegularGrid};

    let dir = scratch("stats");
    let p = dir.join("s.gulfo");
    let mask = vec![true, true, true, true, true, false];
    let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, 30.0, 0.0, -10.0], (3, 2), Some(mask), None).unwrap();
    let mut f = File::create(&p, NewGrid::Regular(g), json!({}), true).unwrap();
    f.create_array("n", ArraySpec::new(DType::Int16, &[1, 3, 2]).fill(Scalar::Int(-1))).unwrap();
    f.create_array("e", ArraySpec::new(DType::Float32, &[1, 3, 2])).unwrap();
    // fill (-1) and the masked-out cell (900) are not valid values
    let d = NdArray::new(vec![1, 3, 2], Data::Int16(vec![5, -1, 7, 3, 9, 900])).unwrap();
    f.array_mut("n").unwrap().append(&table(vec![ints("id", &[1])]), Some(&d)).unwrap();
    f.array_mut("e").unwrap().append(&table(vec![ints("id", &[1])]), None).unwrap();
    f.close().unwrap();
    let man = |p: &std::path::Path| read_manifest(&FileSource::open(p).unwrap()).unwrap().0;
    assert_eq!(man(&p)["arrays"]["n"]["stats"], json!({"min": 3, "max": 9}));
    assert_eq!(man(&p)["arrays"]["e"]["stats"], json!({"min": null, "max": null}));

    let mut f = File::open_append(&p, &Grids::none()).unwrap();
    let d = NdArray::new(vec![1, 3, 2], Data::Int16(vec![-7, 2, 2, 2, 2, 2])).unwrap();
    f.array_mut("n").unwrap().append(&table(vec![ints("id", &[2])]), Some(&d)).unwrap();
    f.close().unwrap();
    assert_eq!(man(&p)["arrays"]["n"]["stats"], json!({"min": -7, "max": 9}));
    let c = dir.join("c.gulfo");
    compact(&p, Some(&c), 0.0, Merge::All, &Grids::none()).unwrap();
    assert_eq!(man(&c)["arrays"]["n"]["stats"], json!({"min": -7, "max": 9}));

    // a file whose array has no statistics gains none from a commit (they would not be true)
    edit_raw(&c, &|m| {
        m["arrays"]["n"].as_object_mut().unwrap().remove("stats");
    });
    let mut f = File::open_append(&c, &Grids::none()).unwrap();
    let d = NdArray::new(vec![1, 3, 2], Data::Int16(vec![1; 6])).unwrap();
    f.array_mut("n").unwrap().append(&table(vec![ints("id", &[3])]), Some(&d)).unwrap();
    f.close().unwrap();
    assert!(man(&c)["arrays"]["n"].get("stats").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn crs_forms_and_regular_levels() {
    use gulfo::container::{FileSource, read_manifest};
    use gulfo::{NewGrid, RegularGrid};

    let t = [0.0, 10.0, 0.0, 30.0, 0.0, -10.0];
    for bad in ["epsg:4326", "EPSG 4326", "+proj=longlat", "PROJCS[\"x\"]", "EPSG:", ""] {
        assert!(RegularGrid::new(bad, t, (3, 2), None, None).is_err(), "{bad}");
    }
    let dir = scratch("crs");
    let p = dir.join("c.gulfo");
    // a PROJJSON CRS is stored as an object and read back as its canonical JSON
    let pj = r#"{"type": "GeographicCRS", "name": "local", "id": {"code": 1, "authority": "X"}}"#;
    let mut g = RegularGrid::new(pj, t, (300, 1000), None, None).unwrap();
    g.crs_epoch = Some(2024.5);
    File::create(&p, NewGrid::Regular(g), json!({}), false).unwrap().close().unwrap();
    let m = read_manifest(&FileSource::open(&p).unwrap()).unwrap().0;
    let gd = &m["grid"];
    assert_eq!(gd["crs"]["type"], json!("GeographicCRS"));
    assert_eq!(gd["crs_epoch"], json!(2024.5));
    // a regular grid doesn't record its levels: they run to the first 1×1 level
    assert!(gd.get("levels").is_none());
    let f = File::open(&p, &Grids::none()).unwrap();
    assert_eq!(f.grid.crs(), r#"{"id":{"authority":"X","code":1},"name":"local","type":"GeographicCRS"}"#);
    assert_eq!(f.grid.crs_epoch(), Some(2024.5));
    assert_eq!(f.grid.levels(), 10);
    assert_eq!(f.grid.spatial_shape(10), vec![1, 1]);
    let _ = std::fs::remove_dir_all(&dir);
}

fn same(a: &gulfo::data::NdArray, b: &gulfo::data::NdArray) -> bool {
    a.shape == b.shape && format!("{:?}", a.data) == format!("{:?}", b.data)
}

/// The table headers and pipelines of every record of a file, as JSON text.
fn codec_texts(p: &std::path::Path) -> Vec<String> {
    use gulfo::container::{RECORD_HEADER_SIZE, unpack_record_header, zstd_decompress};
    let b = std::fs::read(p).unwrap();
    let mut out = Vec::new();
    let mut pos = 64;
    while pos + RECORD_HEADER_SIZE as usize <= b.len() {
        let (t, n, _) = unpack_record_header(&b[pos..]);
        let start = pos + RECORD_HEADER_SIZE as usize;
        let Some(payload) = b.get(start..start + n as usize) else { break };
        let table = match &t {
            b"BLOB" => Some(payload),
            b"CATL" => payload.get(10..),
            _ => None,
        };
        if let Some(t) = table
            && t.len() >= 4
        {
            let hl = u32::from_le_bytes(t[..4].try_into().unwrap()) as usize;
            if let Some(h) = t.get(4..4 + hl).and_then(|h| zstd_decompress(h).ok()) {
                out.push(String::from_utf8_lossy(&h).into_owned());
            }
        }
        if &t == b"SCHM" {
            out.push(String::from_utf8_lossy(payload).into_owned());
        }
        pos = start + n as usize;
    }
    out
}

#[test]
fn core_only_files() {
    use gulfo::container::{FileSource, read_manifest};
    use gulfo::data::{DType, NdArray};
    use gulfo::{ArraySpec, CreateOptions, NewGrid, RegularGrid};

    let dir = scratch("core");
    let p = dir.join("c.gulfo");
    let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, 30.0, 0.0, -10.0], (3, 2), None, None).unwrap();
    let mut f = File::create_with(&p, NewGrid::Regular(g), json!({}), CreateOptions { core_only: true, ..Default::default() }).unwrap();
    assert!(f.core_only());
    let t = ints("t", &[1, 2, 3, 4]);
    f.create_array("n", ArraySpec::new(DType::Int32, &[1, 4, 3, 2]).axis("t", t.clone(), Some(true))).unwrap();
    f.create_array("x", ArraySpec::new(DType::Float64, &[1, 4, 3, 2]).axis("t", t, Some(true))).unwrap();
    let n = NdArray::new(vec![2, 4, 3, 2], Data::Int32((0..48).map(|i| i * 7 % 13).collect())).unwrap();
    let x = NdArray::new(vec![2, 4, 3, 2], Data::Float64((0..48).map(|i| f64::from(i) * 0.25).collect())).unwrap();
    let rows = table(vec![ints("id", &[1, 2])]);
    f.array_mut("n").unwrap().append(&rows, Some(&n)).unwrap();
    f.array_mut("x").unwrap().append(&rows, Some(&x)).unwrap();
    f.close().unwrap();
    let c = dir.join("cc.gulfo");
    compact(&p, Some(&c), 0.0, Merge::All, &Grids::none()).unwrap();
    for q in [&p, &c] {
        let texts = codec_texts(q);
        assert!(texts.len() > 5);
        assert!(texts.iter().all(|t| !t.contains("pcodec")), "{q:?}");
        let m = read_manifest(&FileSource::open(q).unwrap()).unwrap().0;
        assert!(!m["arrays"].to_string().contains("pcodec"));
        // the decimal pipeline survives without pcodec
        assert!(m["arrays"]["x"]["pipelines"].to_string().contains("decimal"));
        let f = File::open(q, &Grids::none()).unwrap();
        assert!(same(&f.array("n").unwrap().read(0).unwrap(), &n));
        assert!(same(&f.array("x").unwrap().read(0).unwrap(), &x));
    }
    // an ordinary file uses pcodec, for comparison
    let o = dir.join("o.gulfo");
    let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, 30.0, 0.0, -10.0], (3, 2), None, None).unwrap();
    let mut f = File::create(&o, NewGrid::Regular(g), json!({}), false).unwrap();
    f.create_array("n", ArraySpec::new(DType::Int32, &[1, 4, 3, 2]).axis("t", ints("t", &[1, 2, 3, 4]), Some(true))).unwrap();
    f.array_mut("n").unwrap().append(&rows, Some(&n)).unwrap();
    f.close().unwrap();
    assert!(codec_texts(&o).iter().any(|t| t.contains("pcodec")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn appended_and_unsupported_pipelines() {
    use gulfo::codecs::Pipeline;
    use gulfo::container::{FileSource, read_manifest};
    use gulfo::data::{DType, NdArray};
    use gulfo::{ArraySpec, NewGrid, RegularGrid};

    let dir = scratch("pipes");
    let p = dir.join("p.gulfo");
    let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, 30.0, 0.0, -10.0], (3, 2), None, None).unwrap();
    let mut f = File::create(&p, NewGrid::Regular(g), json!({}), false).unwrap();
    let zstd = Pipeline::from_json(&json!([{"name": "bytes"}, {"name": "zstd"}])).unwrap();
    let mut spec = ArraySpec::new(DType::Int16, &[1, 3, 2]);
    spec.pipelines = Some(vec![zstd]);
    f.create_array("n", spec).unwrap();
    let d = |e: i16| NdArray::new(vec![1, 3, 2], Data::Int16((0..6).map(|i| i + e * 10).collect())).unwrap();
    f.array_mut("n").unwrap().append(&table(vec![ints("id", &[1])]), Some(&d(1))).unwrap();
    f.close().unwrap();

    // append a pipeline, keeping the first as the fallback: ranking then prefers the new one
    let mut f = File::open_append(&p, &Grids::none()).unwrap();
    let raw = Pipeline::from_json(&json!([{"name": "bytes"}])).unwrap();
    let a = f.array_mut("n").unwrap();
    let conditional = Pipeline::from_json(&json!([{"name": "decimal", "exponent": 1}, {"name": "bytes"}])).unwrap();
    assert!(a.append_pipeline(conditional, true).is_err(), "a conditional fallback");
    assert_eq!(a.append_pipeline(raw, false).unwrap(), 1);
    a.append(&table(vec![ints("id", &[2])]), Some(&d(2))).unwrap();
    f.close().unwrap();
    let m = read_manifest(&FileSource::open(&p).unwrap()).unwrap().0;
    assert_eq!(m["arrays"]["n"]["fallback"], json!(0));
    assert_eq!(m["arrays"]["n"]["pipelines"].as_array().unwrap().len(), 2);
    let f = File::open(&p, &Grids::none()).unwrap();
    assert!(same(&f.array("n").unwrap().read_chunk(&[1, 0, 0], 0).unwrap(), &d(2)));

    // a pipeline this reader doesn't know blocks only the chunks that use it
    edit_raw(&p, &|m| {
        m["arrays"]["n"]["pipelines"][1] = json!([{"name": "org.example.lz"}]);
    });
    let f = File::open(&p, &Grids::none()).unwrap();
    let a = f.array("n").unwrap();
    assert!(same(&a.read_chunk(&[0, 0, 0], 0).unwrap(), &d(1)));
    let e = a.read_chunk(&[1, 0, 0], 0).unwrap_err().to_string();
    assert!(e.contains("org.example.lz"), "{e}");
    assert!(File::open_append(&p, &Grids::none()).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A 4 × 5 coverage of unit squares (ids 100 + 7·i), with one overview level of 2 × 1
/// rectangles, as topology or as WKB polygons.
fn small_grid(topology: bool, origin: [f64; 2], area_scale: f64, attributes: bool) -> gulfo::NewIrregular {
    use gulfo::table::{ColType, Column, Values};
    use gulfo::{NewCells, NewLevel};
    let level = |w: f64, nx: usize, ny: usize, parent: Option<Vec<i32>>, ids: Vec<i64>| {
        let n = nx * ny;
        let mut rings = Vec::new();
        let (mut x0, mut y0, mut x1, mut y1, mut x, mut y) = (vec![], vec![], vec![], vec![], vec![], vec![]);
        for i in 0..n {
            let (cx, cy) = ((i % nx) as f64 * w, (i / nx) as f64);
            rings.push(vec![[cx, cy], [cx + w, cy], [cx + w, cy + 1.0], [cx, cy + 1.0], [cx, cy]]);
            x0.push(cx);
            y0.push(cy);
            x1.push(cx + w);
            y1.push(cy + 1.0);
            x.push(cx + w / 2.0);
            y.push(cy + 0.5);
        }
        let cells = if topology {
            NewCells::Topology {
                coords: rings.concat(),
                coord_ring: (0..n * 5).map(|i| i / 5).collect(),
                ring_part: (0..n).collect(),
                ring_face: (0..n).collect(),
                present: vec![true; n],
            }
        } else {
            NewCells::Wkb(rings.iter().map(|r| Some(gulfo::topology::to_wkb(&vec![vec![r.clone()]]))).collect())
        };
        NewLevel { ids, area: vec![w * area_scale; n], x, y, bounds: [x0, y0, x1, y1], parent, cells, attributes: vec![] }
    };
    let mut l0 = level(1.0, 4, 5, None, (0..20).map(|i| 100 + 7 * (19 - i)).collect());
    if attributes {
        let names: Vec<String> = (0..20).map(|i| format!("zone {}", i % 3)).collect();
        let lens = names.iter().map(|s| s.len() as i32).collect();
        l0.attributes.push(Column::new("zone", ColType::String, Values::Bytes { lens, data: names.concat().into_bytes() }));
    }
    let l1 = level(2.0, 2, 5, Some((0..20).map(|i| i / 2).collect()), (0..10).collect());
    gulfo::NewIrregular {
        crs: "EPSG:32615".into(),
        crs_epoch: None,
        topology: topology.then(|| json!({"quantum": 0.5, "origin": origin})),
        order: json!({"curve": "hilbert", "bits": 8, "bounds": [0.0, 0.0, 5.0, 5.0]}),
        group_rows: 4,
        levels: vec![l0, l1],
    }
}

#[test]
fn irregular_grid_identity() {
    use gulfo::NewGrid;
    let dir = scratch("grid-identity");
    let write = |name: &str, g: gulfo::NewIrregular| {
        let p = dir.join(name);
        File::create(&p, NewGrid::Irregular(g), json!({}), false).unwrap().close().unwrap();
        let f = File::open(&p, &Grids::none()).unwrap();
        let fp = f.grid.fingerprint().unwrap().to_string();
        assert_eq!(f.grid.compute_fingerprint(&*gulfo_source(&p)).unwrap(), fp, "{name}");
        (f, fp)
    };
    let (f, fp) = write("topo.gulfo", small_grid(true, [0.0, 0.0], 1.0, false));
    assert!(fp.starts_with("gulfo1-sha256:"), "{fp}");
    // the encoding, the quantization origin and attribute columns aren't part of the identity
    assert_eq!(write("poly.gulfo", small_grid(false, [0.0, 0.0], 1.0, false)).1, fp);
    assert_eq!(write("origin.gulfo", small_grid(true, [-3.0, 1.5], 1.0, false)).1, fp);
    let (fa, fpa) = write("attrs.gulfo", small_grid(true, [0.0, 0.0], 1.0, true));
    assert_eq!(fpa, fp);
    // areas are
    assert_ne!(write("area.gulfo", small_grid(true, [0.0, 0.0], 2.0, false)).1, fp);

    let gulfo::Grid::Irregular(g) = &*f.grid else { panic!() };
    assert_eq!(g.bbox().unwrap(), Some([0.0, 0.0, 4.0, 5.0]));
    assert!(g.def.get("id_index").is_some() && g.def.get("index").is_none());
    let gb = g.group_bounds(0).unwrap().unwrap();
    assert_eq!(gb.len(), 5);
    assert_eq!(gb[1], [0.0, 1.0, 4.0, 2.0]);
    // cells 5, 6 (row 1) and 9, 10 (row 2) meet the box; rows 3 and 4 aren't decoded
    assert_eq!(g.cells_in_bbox(0, [1.2, 1.2, 2.5, 2.5]).unwrap(), vec![5, 6, 9, 10]);
    assert_eq!(g.find_ids(&[100 + 7 * 19, 100 + 7 * 4, 101]).unwrap(), vec![Some(0), Some(15), None]);
    let gulfo::Grid::Irregular(ga) = &*fa.grid else { panic!() };
    assert_eq!(ga.cells(0).unwrap().column("zone").unwrap().values.as_strings().unwrap()[4], "zone 1");

    // writers reject duplicate ids, bad order bits and attributes named like format columns
    let mut bad = small_grid(true, [0.0, 0.0], 1.0, false);
    bad.levels[0].ids[3] = bad.levels[0].ids[4];
    assert!(File::create(dir.join("dup.gulfo"), NewGrid::Irregular(bad), json!({}), false).is_err());
    let mut bad = small_grid(true, [0.0, 0.0], 1.0, false);
    bad.order["bits"] = json!(32);
    assert!(File::create(dir.join("bits.gulfo"), NewGrid::Irregular(bad), json!({}), false).is_err());
    let mut bad = small_grid(true, [0.0, 0.0], 1.0, true);
    bad.levels[0].attributes[0].name = "area".into();
    assert!(File::create(dir.join("clash.gulfo"), NewGrid::Irregular(bad), json!({}), false).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

fn gulfo_source(p: &std::path::Path) -> std::sync::Arc<dyn gulfo::container::Source> {
    std::sync::Arc::new(gulfo::container::FileSource::open(p).unwrap())
}

/// Overwrite the payload of a record, keeping its header: reading it fails its CRC.
fn spoil(p: &std::path::Path, r: gulfo::container::Ref) {
    use std::io::{Seek, SeekFrom, Write};
    let mut f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
    f.seek(SeekFrom::Start(r.offset + 16)).unwrap();
    f.write_all(&vec![0xAB; (r.length - 16) as usize]).unwrap();
}

#[test]
fn chunk_statistics() {
    use gulfo::data::{DType, NdArray, Scalar};
    use gulfo::{ArraySpec, NewGrid, RegularGrid};

    let dir = scratch("chunk-stats");
    let p = dir.join("s.gulfo");
    let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, 40.0, 0.0, -10.0], (4, 2), None, None).unwrap();
    let mut f = File::create(&p, NewGrid::Regular(g), json!({}), false).unwrap();
    f.create_array("n", ArraySpec::new(DType::Int16, &[1, 2, 2])).unwrap();
    f.create_array("z", ArraySpec::new(DType::Float32, &[1, 2, 2])).unwrap();
    // the top chunk is constant; the bottom one isn't
    let n = NdArray::new(vec![1, 4, 2], Data::Int16(vec![7, 7, 7, 7, 1, 2, 3, 7])).unwrap();
    let z = NdArray::new(vec![1, 4, 2], Data::Float32(vec![-0.0, -0.0, -0.0, -0.0, -0.0, 0.0, -0.0, -0.0])).unwrap();
    let rows = table(vec![ints("id", &[1])]);
    f.array_mut("n").unwrap().append(&rows, Some(&n)).unwrap();
    f.array_mut("z").unwrap().append(&rows, Some(&z)).unwrap();
    f.close().unwrap();
    let c = dir.join("c.gulfo");
    compact(&p, Some(&c), 0.0, Merge::All, &Grids::none()).unwrap();
    for q in [&p, &c] {
        let f = File::open(q, &Grids::none()).unwrap();
        let a = f.array("n").unwrap();
        assert_eq!(a.index_range(0, None).unwrap(), Some(Some((Scalar::Int(1), Scalar::Int(7)))));
        assert_eq!(a.index_range(0, Some(0)).unwrap(), Some(Some((Scalar::Int(1), Scalar::Int(7)))));
        assert_eq!(a.chunks_meeting_range(0, None, 0.0, 3.0).unwrap(), Some(vec![vec![0, 1, 0]]));
        assert_eq!(a.chunks_meeting_range(0, None, 7.0, 7.0).unwrap().unwrap().len(), 2);
        assert_eq!(a.chunks_meeting_range(0, None, 8.0, 9.0).unwrap(), Some(vec![]));
        let top =
            [a.chunk_records(&[0, 0, 0], 0).unwrap().0.unwrap(), f.array("z").unwrap().chunk_records(&[0, 0, 0], 0).unwrap().0.unwrap()];
        let bottom = a.chunk_records(&[0, 1, 0], 0).unwrap().0.unwrap();
        drop(f);
        // constant chunks are never fetched: spoiling their records changes nothing
        for r in top {
            spoil(q, r);
        }
        let f = File::open(q, &Grids::none()).unwrap();
        assert!(same(&f.array("n").unwrap().read(0).unwrap(), &n), "{q:?}");
        let zr = f.array("z").unwrap().read(0).unwrap();
        assert!(zr.data.bit_eq(&z.data), "{q:?}: -0 stays -0");
        drop(f);
        // the others are
        spoil(q, bottom);
        let f = File::open(q, &Grids::none()).unwrap();
        assert!(f.array("n").unwrap().read(0).is_err());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn copy_layouts() {
    use gulfo::data::{DType, NdArray};
    use gulfo::{ArraySpec, CompactOptions, NewGrid, RegularGrid, compact_opts};

    let dir = scratch("layouts");
    let p = dir.join("l.gulfo");
    let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, 40.0, 0.0, -10.0], (4, 2), None, None).unwrap();
    let mut f = File::create(&p, NewGrid::Regular(g), json!({}), false).unwrap();
    f.create_array("n", ArraySpec::new(DType::Int16, &[1, 2, 2])).unwrap();
    // entries 0 and 2 are the same (a repeated baseline); entry 1 differs
    let base = NdArray::new(vec![1, 4, 2], Data::Int16(vec![1, 2, 3, 4, 5, 6, 7, 8])).unwrap();
    let other = NdArray::new(vec![1, 4, 2], Data::Int16(vec![9, 8, 7, 6, 5, 4, 3, 2])).unwrap();
    for (id, d) in [(1, &base), (2, &other), (3, &base)] {
        f.array_mut("n").unwrap().append(&table(vec![ints("id", &[id])]), Some(d)).unwrap();
    }
    f.close().unwrap();
    let offsets = |q: &std::path::Path| -> Vec<Vec<u64>> {
        let f = File::open(q, &Grids::none()).unwrap();
        let a = f.array("n").unwrap();
        (0..3).map(|e| (0..2).map(|y| a.chunk_records(&[e, y, 0], 0).unwrap().0.unwrap().offset).collect()).collect()
    };
    // entry-major by default
    let em = dir.join("em.gulfo");
    compact(&p, Some(&em), 0.0, Merge::All, &Grids::none()).unwrap();
    let o = offsets(&em);
    assert!(o[0][0] < o[0][1] && o[0][1] < o[1][0] && o[1][0] < o[1][1], "{o:?}");
    // spatial-major: one place across every entry, then the next
    let sm = dir.join("sm.gulfo");
    let opts = CompactOptions { spatial_major: true, ..Default::default() };
    compact_opts(&p, Some(&sm), 0.0, Merge::All, &Grids::none(), &opts).unwrap();
    let o = offsets(&sm);
    assert!(o[0][0] < o[1][0] && o[1][0] < o[2][0] && o[2][0] < o[0][1] && o[0][1] < o[1][1], "{o:?}");
    // shared: entries 0 and 2 point at the same records
    let sh = dir.join("sh.gulfo");
    let opts = CompactOptions { share_chunks: true, ..Default::default() };
    compact_opts(&p, Some(&sh), 0.0, Merge::All, &Grids::none(), &opts).unwrap();
    let o = offsets(&sh);
    assert_eq!(o[0], o[2]);
    assert_ne!(o[0], o[1]);
    assert!(std::fs::metadata(&sh).unwrap().len() < std::fs::metadata(&em).unwrap().len());
    {
        let f = File::open(&sh, &Grids::none()).unwrap();
        let a = f.array("n").unwrap();
        assert!(a.shared_chunks);
        let all = a.read(0).unwrap();
        let Data::Int16(v) = &all.data else { panic!() };
        assert_eq!(v[..8], v[16..]);
        assert_eq!(v[8..16], [9, 8, 7, 6, 5, 4, 3, 2]);
    }
    // a stream reader reports shared chunks rather than misplace them
    let r = std::io::BufReader::new(std::fs::File::open(&sh).unwrap());
    let events: Vec<_> = gulfo::stream::StreamReader::new(r, std::sync::Arc::new(Grids::none()), true).collect();
    assert!(events.iter().any(|e| e.as_ref().is_err_and(|e| e.to_string().contains("shared chunks"))));
    // compacting again moves each shared record once
    let again = dir.join("again.gulfo");
    compact(&sh, Some(&again), 0.0, Merge::All, &Grids::none()).unwrap();
    let o = offsets(&again);
    assert_eq!(o[0], o[2]);
    // a write into one of them gives it a record of its own
    let mut f = File::open_append(&sh, &Grids::none()).unwrap();
    f.array_mut("n").unwrap().write(&other, 2, &[], (0, 0)).unwrap();
    f.close().unwrap();
    let f = File::open(&sh, &Grids::none()).unwrap();
    let all = f.array("n").unwrap().read(0).unwrap();
    let Data::Int16(v) = &all.data else { panic!() };
    assert_eq!(v[..8], [1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(v[16..], [9, 8, 7, 6, 5, 4, 3, 2]);
    assert!(compact_opts(&p, None, 0.0, Merge::All, &Grids::none(), &opts).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn write_lock_and_journal_overlay() {
    use gulfo::container::journal_path;
    use gulfo::data::{DType, NdArray};
    use gulfo::{ArraySpec, NewGrid, RegularGrid, compact_journal_only};

    let dir = scratch("lock");
    let p = dir.join("j.gulfo");
    let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, 40.0, 0.0, -10.0], (4, 2), None, None).unwrap();
    let mut f = File::create(&p, NewGrid::Regular(g), json!({}), false).unwrap();
    f.create_array("n", ArraySpec::new(DType::Int16, &[1, 4, 2])).unwrap();
    let d = |x: i16| NdArray::new(vec![1, 4, 2], Data::Int16((0..8).map(|i| i + x).collect())).unwrap();
    f.array_mut("n").unwrap().append(&table(vec![ints("id", &[1])]), Some(&d(0))).unwrap();
    // one writer at a time: a second one fails at once
    assert!(File::open_append(&p, &Grids::none()).err().unwrap().to_string().contains("locked"));
    assert!(gulfo::compact(&p, None, 0.0, Merge::All, &Grids::none()).is_err());
    f.close().unwrap();
    // a session that overwrites the entry, leaving a slice and a dead chunk to compact
    let mut f = File::open_append(&p, &Grids::none()).unwrap();
    f.array_mut("n").unwrap().write(&NdArray::new(vec![1, 1, 2], Data::Int16(vec![50, 51])).unwrap(), 0, &[], (0, 0)).unwrap();
    f.close().unwrap();
    let mut want = d(0);
    if let Data::Int16(v) = &mut want.data {
        v[0] = 50;
        v[1] = 51;
    }
    compact_journal_only(&p, 0.0, Merge::All, &Grids::none()).unwrap();
    let jp = journal_path(&p);
    assert!(jp.exists());
    let (file, journal) = (std::fs::read(&p).unwrap(), std::fs::read(&jp).unwrap());
    // readers see the compacted state through the journal and change nothing
    let r = File::open(&p, &Grids::none()).unwrap();
    assert!(same(&r.array("n").unwrap().read(0).unwrap(), &want));
    assert!(r.array("n").unwrap().chunk_records(&[0, 0, 0], 0).unwrap().1.is_empty(), "merged");
    assert_eq!(std::fs::read(&p).unwrap(), file);
    assert_eq!(std::fs::read(&jp).unwrap(), journal);
    // an incomplete journal is ignored by readers, and left alone
    let mut bad = journal.clone();
    let k = bad.len() - 1;
    bad[k] ^= 0xFF;
    std::fs::write(&jp, &bad).unwrap();
    let r2 = File::open(&p, &Grids::none()).unwrap();
    assert!(same(&r2.array("n").unwrap().read(0).unwrap(), &want));
    assert!(!r2.array("n").unwrap().chunk_records(&[0, 0, 0], 0).unwrap().1.is_empty(), "not merged");
    assert!(jp.exists());
    // a writer replays a complete journal; the reader opened before goes on reading
    std::fs::write(&jp, &journal).unwrap();
    let f = File::open_append(&p, &Grids::none()).unwrap();
    assert!(!jp.exists());
    drop(f);
    assert!(same(&r.array("n").unwrap().read(0).unwrap(), &want));
    assert!(same(&File::open(&p, &Grids::none()).unwrap().array("n").unwrap().read(0).unwrap(), &want));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hostile_shapes_and_limits() {
    use gulfo::data::DType;
    use gulfo::{ArraySpec, NewGrid, RegularGrid};

    let dir = scratch("hostile-shapes");
    let p = dir.join("h.gulfo");
    write_regular(&p, false);
    // a shape that doesn't follow from the catalog, axes and grid is rejected (SPEC §6.3)
    for (k, v) in [(0, json!(1u64 << 53)), (1, json!(5)), (2, json!(301))] {
        let q = dir.join(format!("shape{k}.gulfo"));
        std::fs::copy(&p, &q).unwrap();
        edit_raw(&q, &|m| m["arrays"]["v"]["shape"][k] = v.clone());
        let e = File::open(&q, &Grids::none()).err().expect("shape accepted").to_string();
        assert!(e.contains("shape") || e.contains("catalog rows"), "{e}");
    }
    let q = dir.join("dims.gulfo");
    std::fs::copy(&p, &q).unwrap();
    edit_raw(&q, &|m| m["arrays"]["v"]["dims"][2] = json!("z"));
    assert!(File::open(&q, &Grids::none()).err().unwrap().to_string().contains("dims"));
    // chunks over the reader limit, in a file and from a writer
    let q = dir.join("chunks.gulfo");
    std::fs::copy(&p, &q).unwrap();
    edit_raw(&q, &|m| m["arrays"]["n"]["chunks"] = json!([1u64 << 20, 1 << 10, 1 << 10]));
    assert!(File::open(&q, &Grids::none()).err().unwrap().to_string().contains("limit"));
    let g = RegularGrid::new("EPSG:32615", [0.0, 1.0, 0.0, 8.0, 0.0, -1.0], (8, 8), None, None).unwrap();
    let mut f = File::create(dir.join("w.gulfo"), NewGrid::Regular(g), json!({}), false).unwrap();
    let e = f.create_array("big", ArraySpec::new(DType::Float64, &[1 << 20, 1 << 6, 1 << 6])).err().unwrap();
    assert!(e.to_string().contains("limit"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}
