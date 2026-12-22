//! Checks the reader against the conformance corpus (`conformance/` at the repository root),
//! the same way `conformance/generate.py --check` checks the Python reader.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use gulfo::container::{FileSource, Ref, read_manifest, read_record};
use gulfo::data::{DType, Data, NdArray};
use gulfo::grid::compute_fingerprint;
use gulfo::table::{self, Column, Table, Values};
use gulfo::{Collection, Error, File, Grid, GridSource, GridTarget, Grids};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance")
}

// --- npy --------------------------------------------------------------------------------------

struct Npy {
    dtype: DType,
    shape: Vec<usize>,
    data: Data,
}

fn read_npy(path: &Path) -> Npy {
    let b = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(&b[..6], b"\x93NUMPY", "{}: not an npy file", path.display());
    let (hlen, start) = if b[6] == 1 {
        (u16::from_le_bytes([b[8], b[9]]) as usize, 10)
    } else {
        (u32::from_le_bytes(b[8..12].try_into().unwrap()) as usize, 12)
    };
    let header = std::str::from_utf8(&b[start..start + hlen]).unwrap();
    let field = |key: &str| -> &str {
        let i = header.find(&format!("'{key}':")).unwrap() + key.len() + 3;
        header[i..].trim_start()
    };
    let descr = field("descr");
    let descr = &descr[1..descr[1..].find('\'').unwrap() + 1];
    assert!(field("fortran_order").starts_with("False"));
    let shape_s = field("shape");
    let shape: Vec<usize> =
        shape_s[1..shape_s.find(')').unwrap()].split(',').map(str::trim).filter(|s| !s.is_empty()).map(|s| s.parse().unwrap()).collect();
    let dtype = match descr {
        "|b1" => DType::Bool,
        "|i1" => DType::Int8,
        "|u1" => DType::UInt8,
        "<i2" => DType::Int16,
        "<u2" => DType::UInt16,
        "<i4" => DType::Int32,
        "<u4" => DType::UInt32,
        "<i8" => DType::Int64,
        "<u8" => DType::UInt64,
        "<f4" => DType::Float32,
        "<f8" => DType::Float64,
        d => panic!("{}: unsupported descr {d}", path.display()),
    };
    let data = Data::from_le_bytes(dtype, &b[start + hlen..]).unwrap();
    Npy { dtype, shape, data }
}

/// Bitwise equality of an array and an npy file, dtype and shape included.
fn same(a: &NdArray, path: &Path) -> Result<(), String> {
    let n = read_npy(path);
    if a.dtype() != n.dtype || a.shape != n.shape {
        return Err(format!("{:?} {:?} != expected {:?} {:?}", a.dtype(), a.shape, n.dtype, n.shape));
    }
    if a.data.to_le_bytes() != n.data.to_le_bytes() {
        return Err("values differ".into());
    }
    Ok(())
}

// --- values as JSON (generate.py's jv) ---------------------------------------------------------

fn fj(x: f64) -> Value {
    if x.is_nan() {
        json!("NaN")
    } else if x.is_infinite() {
        json!(if x > 0.0 { "Infinity" } else { "-Infinity" })
    } else {
        json!(x)
    }
}

fn data_json(d: &Data) -> Vec<Value> {
    match d {
        Data::Bool(v) => v.iter().map(|&x| json!(x != 0)).collect(),
        Data::Int8(v) => v.iter().map(|&x| json!(x)).collect(),
        Data::Int16(v) => v.iter().map(|&x| json!(x)).collect(),
        Data::Int32(v) => v.iter().map(|&x| json!(x)).collect(),
        Data::Int64(v) => v.iter().map(|&x| json!(x)).collect(),
        Data::UInt8(v) => v.iter().map(|&x| json!(x)).collect(),
        Data::UInt16(v) => v.iter().map(|&x| json!(x)).collect(),
        Data::UInt32(v) => v.iter().map(|&x| json!(x)).collect(),
        Data::UInt64(v) => v.iter().map(|&x| json!(x)).collect(),
        Data::Float32(v) => v.iter().map(|&x| fj(x as f64)).collect(),
        Data::Float64(v) => v.iter().map(|&x| fj(x)).collect(),
    }
}

fn values_json(v: &Values, binary: bool) -> Vec<Value> {
    match v {
        Values::Prim(d) => data_json(d),
        Values::Null(n) => vec![Value::Null; *n],
        Values::Bytes { lens, data } => {
            let off = Values::offsets(lens);
            (0..lens.len())
                .map(|i| {
                    let b = &data[off[i]..off[i + 1]];
                    if binary {
                        json!(b.iter().map(|x| format!("{x:02x}")).collect::<String>())
                    } else {
                        json!(std::str::from_utf8(b).unwrap())
                    }
                })
                .collect()
        }
        Values::List { lens, child } => {
            let off = Values::offsets(lens);
            let c = values_json(child, false);
            (0..lens.len()).map(|i| Value::Array(c[off[i]..off[i + 1]].to_vec())).collect()
        }
    }
}

fn column_json(c: &Column) -> Value {
    let binary = matches!(c.ty, table::ColType::Binary);
    let mut vals = values_json(&c.values, binary);
    for (i, v) in vals.iter_mut().enumerate() {
        if !c.is_valid(i) {
            *v = Value::Null;
        }
    }
    json!({"type": c.ty.name(), "values": vals})
}

fn table_json(t: &Table) -> Value {
    Value::Object(t.columns.iter().map(|c| (c.name.clone(), column_json(c))).collect())
}

fn record_table(src: &FileSource, r: &Value) -> Table {
    table::decode(&read_record(src, Ref::from_json(r).unwrap()).unwrap()).unwrap()
}

fn record_cells(src: &FileSource, r: &Value) -> Vec<i64> {
    let t = record_table(src, r);
    t.columns.iter().find(|c| c.name == "cell").and_then(|c| c.values.as_i64()).expect("a cell column")
}

// --- what a reader decodes from a file (generate.py's file_json) --------------------------------

fn grid_json(src: &FileSource, gdef: &Value, grid: &Grid, masks: &mut Vec<Option<NdArray>>) -> Value {
    if gdef.get("type").is_none() {
        let mut e = json!({"fingerprint": gdef["fingerprint"]});
        if let Some(c) = gdef.get("cells") {
            e["cells"] = json!(record_cells(src, c));
        }
        return e;
    }
    let mut levels = Vec::new();
    match grid {
        Grid::Regular(g) => {
            for lv in 0..=g.max_levels() {
                let (h, w) = g.spatial_shape(lv);
                let m = g.mask(lv).unwrap().map(|m| NdArray::new(vec![h, w], Data::Bool(m.iter().map(|&b| b as u8).collect())).unwrap());
                levels.push(json!({"shape": [h, w], "mask": m.as_ref().map(|_| masks.len())}));
                masks.push(m);
            }
        }
        Grid::Irregular(g) => {
            for lv in 0..g.counts.len() {
                let d = if lv == 0 { gdef } else { &gdef["levels"][lv - 1] };
                let mut e = json!({"count": d["count"], "cells": table_json(&g.cells(lv).unwrap())});
                if lv > 0 {
                    e["parent"] = json!(g.parent(lv).unwrap());
                }
                if let Some(gb) = g.group_bounds(lv).unwrap() {
                    e["group_bounds"] = gb
                        .iter()
                        .map(|r| r.iter().map(|&v| if v.is_nan() { Value::Null } else { json!(v) }).collect::<Vec<Value>>())
                        .collect::<Vec<_>>()
                        .into();
                }
                if g.geometry_encoding == "topology" {
                    e["geometry"] = json!(g.topology_geometries(lv).unwrap());
                }
                levels.push(e);
            }
        }
        Grid::Subset(_) => panic!("an embedded grid is never a subset"),
    }
    json!({"type": gdef["type"], "fingerprint": gdef["fingerprint"], "levels": levels})
}

/// Numbers compare by value (1 == 1.0); everything else structurally.
fn json_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64() && (x.is_f64() || y.is_f64() || x == y),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| json_eq(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| json_eq(v, w))),
        _ => a == b,
    }
}

/// The first path at which two JSON values differ.
fn json_diff(a: &Value, b: &Value, at: &str) -> Option<String> {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            x.iter().zip(y).enumerate().find_map(|(i, (p, q))| json_diff(p, q, &format!("{at}[{i}]")))
        }
        (Value::Object(x), Value::Object(y)) => {
            for k in x.keys().chain(y.keys()) {
                match (x.get(k), y.get(k)) {
                    (Some(p), Some(q)) => {
                        if let Some(d) = json_diff(p, q, &format!("{at}.{k}")) {
                            return Some(d);
                        }
                    }
                    _ => return Some(format!("{at}.{k}: present on one side only")),
                }
            }
            None
        }
        _ if json_eq(a, b) => None,
        _ => {
            let s = |v: &Value| v.to_string().chars().take(200).collect::<String>();
            Some(format!("{at}: got {} want {}", s(a), s(b)))
        }
    }
}

fn grids_of(case: &Value) -> Vec<GridSource> {
    let map: HashMap<String, GridTarget> = case
        .get("grids")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(fp, rel)| (fp.clone(), GridTarget::Path(root().join(rel.as_str().unwrap()))))
        .collect();
    if map.is_empty() { vec![] } else { vec![GridSource::Map(map)] }
}

fn check_file(case: &Value, fails: &mut Vec<String>) {
    let name = case["name"].as_str().unwrap();
    let path = root().join(case["path"].as_str().unwrap());
    let mut want: Value = serde_json::from_str(&std::fs::read_to_string(root().join(case["expect"].as_str().unwrap())).unwrap()).unwrap();
    let f = match File::open(&path, &Grids::new(grids_of(case))) {
        Ok(f) => f,
        Err(e) => return fails.push(format!("{name}: open: {e}")),
    };
    let src = FileSource::open(&path).unwrap();
    let (man, _) = read_manifest(&src).unwrap();
    let gdef = &man["grid"];
    if gdef.get("type").is_some() {
        let fp = compute_fingerprint(gdef, &|r| read_record(&src, r)).unwrap();
        if Some(fp.as_str()) != gdef["fingerprint"].as_str() {
            fails.push(format!("{name}: recomputed grid fingerprint differs (§3.6)"));
        }
    }
    let mut masks = Vec::new();
    let mut got = json!({"grid": grid_json(&src, gdef, &f.grid, &mut masks), "arrays": {}});
    // masks: compare against the npy files, then drop from both sides
    if let Some(levels) = want["grid"].get_mut("levels").and_then(Value::as_array_mut) {
        for (lv, e) in levels.iter_mut().enumerate() {
            if let Some(rel) = e.get("mask").and_then(Value::as_str) {
                match masks.get(lv).and_then(Option::as_ref) {
                    Some(m) => {
                        if let Err(d) = same(m, &root().join(rel)) {
                            fails.push(format!("{name}: level {lv} mask: {d}"));
                        }
                    }
                    None => fails.push(format!("{name}: level {lv} has no mask")),
                }
                e["mask"] = json!(true);
            } else if e.get("mask").is_some() {
                e["mask"] = Value::Null;
            }
        }
    }
    if let Some(levels) = got["grid"].get_mut("levels").and_then(Value::as_array_mut) {
        for e in levels {
            if let Some(m) = e.get_mut("mask") {
                *m = if m.is_null() { Value::Null } else { json!(true) };
            }
        }
    }
    let mut arrays = Map::new();
    for (aname, m) in man["arrays"].as_object().unwrap() {
        let a = f.array(aname).unwrap();
        let axes: Map<String, Value> = m["axes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|ax| {
                let n = ax["name"].as_str().unwrap();
                let t = record_table(&src, &ax["values"]);
                (n.to_string(), column_json(t.column(n).unwrap()))
            })
            .collect();
        let catalog = match m.get("catalog") {
            Some(r) if !r.is_null() => table_json(&record_table(&src, r)),
            _ => json!({}),
        };
        let coverage = match a.coverage() {
            Ok(c) => json!(c),
            Err(e) => {
                fails.push(format!("{name}: {aname} coverage: {e}"));
                Value::Null
            }
        };
        arrays.insert(
            aname.clone(),
            json!({
                "dtype": m["dtype"], "dims": m["dims"], "fill_value": m["fill_value"],
                "shape": (0..=a.levels).map(|lv| a.shape(lv)).collect::<Vec<_>>(),
                "catalog": catalog, "axes": axes, "coverage": coverage,
            }),
        );
        let wa = want["arrays"][aname].as_object_mut().unwrap();
        let data = wa.remove("data").unwrap();
        for (lv, rel) in data.as_array().unwrap().iter().enumerate() {
            match a.read(lv) {
                Ok(d) => {
                    if let Err(e) = same(&d, &root().join(rel.as_str().unwrap())) {
                        fails.push(format!("{name}: {aname} level {lv} data: {e}"));
                    }
                }
                Err(e) => fails.push(format!("{name}: {aname} level {lv} read: {e}")),
            }
        }
    }
    got["arrays"] = Value::Object(arrays);
    if let Some(d) = json_diff(&got, &want, name) {
        fails.push(format!("decoded metadata differs: {d}"));
    }
}

fn check_collection(case: &Value, fails: &mut Vec<String>) {
    let name = case["name"].as_str().unwrap();
    let want: Value = serde_json::from_str(&std::fs::read_to_string(root().join(case["expect"].as_str().unwrap())).unwrap()).unwrap();
    let c = match Collection::open(root().join(case["path"].as_str().unwrap()), Arc::new(Grids::new(grids_of(case)))) {
        Ok(c) => c,
        Err(e) => return fails.push(format!("{name}: open: {e}")),
    };
    let members: Vec<String> = c.member_paths().iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    let want_members: Vec<&str> = want["members"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    if members != want_members {
        fails.push(format!("{name}: members {members:?} != {want_members:?}"));
    }
    for (aname, wa) in want["arrays"].as_object().unwrap() {
        let Some(ca) = c.array(aname) else {
            fails.push(format!("{name}: no array {aname}"));
            continue;
        };
        let mut catalog = table_json(&ca.catalog);
        catalog["__member"] = json!({"type": "int32", "values": ca.member});
        catalog["__entry"] = json!({"type": "int64", "values": ca.local});
        let got = json!({
            "levels": ca.levels,
            "catalog": catalog,
            "axes": ca.axes.iter().map(|x| (x.name.clone(), column_json(&x.values))).collect::<Map<_, _>>(),
        });
        let mut wa = wa.clone();
        let data = wa.as_object_mut().unwrap().remove("data").unwrap();
        if let Some(d) = json_diff(&got, &wa, &format!("{name}.{aname}")) {
            fails.push(format!("collection metadata differs: {d}"));
        }
        for (lv, rel) in data.as_array().unwrap().iter().enumerate() {
            match c.read(aname, lv) {
                Ok(d) => {
                    if let Err(e) = same(&d, &root().join(rel.as_str().unwrap())) {
                        fails.push(format!("{name}: {aname} level {lv} data: {e}"));
                    }
                }
                Err(e) => fails.push(format!("{name}: {aname} level {lv} read: {e}")),
            }
        }
    }
}

fn check_collection_stale(case: &Value, fails: &mut Vec<String>) {
    let name = case["name"].as_str().unwrap();
    let c = match Collection::open(root().join(case["path"].as_str().unwrap()), Arc::new(Grids::new(grids_of(case)))) {
        Ok(c) => c,
        Err(e) => return fails.push(format!("{name}: open: {e}")),
    };
    let arr = case["array"].as_str().unwrap();
    let ents = |k: &str| -> Vec<usize> { case[k]["entries"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as usize).collect() };
    match c.read_entries(arr, &ents("readable"), 0) {
        Ok(d) => {
            if let Err(e) = same(&d, &root().join(case["readable"]["data"].as_str().unwrap())) {
                fails.push(format!("{name}: readable entries: {e}"));
            }
        }
        Err(e) => fails.push(format!("{name}: readable entries: {e}")),
    }
    match c.read_entries(arr, &ents("rejected"), 0) {
        Err(Error::Collection(_)) => {}
        Err(e) => fails.push(format!("{name}: stale member raised {e:?}, not a collection error")),
        Ok(_) => fails.push(format!("{name}: a stale member was read")),
    }
}

fn check_error(case: &Value, fails: &mut Vec<String>) {
    let name = case["name"].as_str().unwrap();
    let path = root().join(case["path"].as_str().unwrap());
    if case["collection"] == true {
        let arr = case["array"].as_str().unwrap();
        let level = case["level"].as_u64().unwrap() as usize;
        let res = Collection::open(&path, Arc::new(Grids::new(grids_of(case)))).and_then(|c| {
            let n = c.array(arr).expect("array").catalog.rows;
            c.read_entries(arr, &(0..n).collect::<Vec<_>>(), level)
        });
        if res.is_ok() {
            fails.push(format!("{name}: no error"));
        }
        return;
    }
    let grids = Grids::new(grids_of(case));
    let res = File::open(&path, &grids).and_then(|f| {
        if case["stage"] == "read" {
            let a = f.array(case["array"].as_str().unwrap()).expect("array");
            a.read(case["level"].as_u64().unwrap() as usize)?;
        }
        Ok(())
    });
    match res {
        Ok(()) => fails.push(format!("{name}: no error")),
        Err(Error::Format(_)) => {
            if case["stage"] == "read"
                && let Err(e) = File::open(&path, &grids)
            {
                fails.push(format!("{name}: failed to open, but only reading should fail: {e}"));
            }
        }
        Err(e) => fails.push(format!("{name}: {e:?} is not a format error")),
    }
}

fn sha256(p: &Path) -> String {
    Sha256::digest(std::fs::read(p).unwrap()).iter().map(|b| format!("{b:02x}")).collect()
}

fn check_journal(case: &Value, fails: &mut Vec<String>) {
    let name = case["name"].as_str().unwrap();
    let tmp = std::env::temp_dir().join(format!("gulfo-conformance-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let path = root().join(case["path"].as_str().unwrap());
    let q = tmp.join(path.file_name().unwrap());
    std::fs::copy(&path, &q).unwrap();
    let jp = gulfo::container::journal_path(&q);
    std::fs::copy(root().join(case["journal"].as_str().unwrap()), &jp).unwrap();
    let (file_before, journal_before) = (sha256(&q), sha256(&jp));
    // a reader reads through the journal and changes neither file (SPEC §4.3)
    match File::open(&q, &Grids::none()).and_then(|f| f.array("v").unwrap().read(0)) {
        Ok(d) => {
            if let Err(e) = same(&d, &root().join(case["data"].as_str().unwrap())) {
                fails.push(format!("{name}: data: {e}"));
            }
        }
        Err(e) => fails.push(format!("{name}: {e}")),
    }
    if !jp.exists() || sha256(&jp) != journal_before || sha256(&q) != file_before {
        fails.push(format!("{name}: a reader changed the file or the journal"));
    }
    // a writer replays (complete) or deletes (incomplete) it once it holds the lock
    drop(gulfo::container::WriteLock::acquire(&q, false).unwrap());
    if jp.exists() {
        fails.push(format!("{name}: journal not removed"));
    }
    if sha256(&q) != case["sha256_after"].as_str().unwrap() {
        fails.push(format!("{name}: file after replay"));
    }
    std::fs::remove_dir_all(&tmp).unwrap();
}

// --- analyses (ANALYSIS.md) -------------------------------------------------------------------

#[cfg(feature = "analysis")]
fn open_analysis(case: &Value) -> gulfo::Result<gulfo::analysis::plan::Analysis> {
    let path = root().join(case["path"].as_str().unwrap());
    let params = case.get("params").and_then(Value::as_object).cloned().unwrap_or_default();
    let paths = gulfo::analysis::plan::Paths::new(path.parent().unwrap().to_path_buf(), Arc::new(Grids::new(grids_of(case))), None);
    paths.analysis(&path, &params)
}

#[cfg(feature = "analysis")]
fn check_analysis(case: &Value, fails: &mut Vec<String>) {
    let name = case["name"].as_str().unwrap();
    let mut want: Value = serde_json::from_str(&std::fs::read_to_string(root().join(case["expect"].as_str().unwrap())).unwrap()).unwrap();
    let a = match open_analysis(case) {
        Ok(a) => a,
        Err(e) => return fails.push(format!("{name}: build: {e}")),
    };
    let mut outputs = Map::new();
    for o in &a.outputs {
        let s = a.schema(&o.name).unwrap();
        let mut dims = vec![json!("entry")];
        dims.extend(s.axes.iter().map(|x| json!(x.name)));
        dims.extend(s.grid.spatial_dims().iter().map(|d| json!(d)));
        let axes: Map<String, Value> = s.axes.iter().map(|x| (x.name.clone(), column_json(&x.values))).collect();
        outputs.insert(
            o.name.clone(),
            json!({
                "dtype": s.dtype.name(), "dims": dims, "fill_value": s.fill.map(|f| f.to_json()),
                "overview": s.overview, "levels": s.levels, "catalog": table_json(&s.catalog), "axes": axes,
            }),
        );
        let Some(wo) = want["outputs"].get_mut(&o.name).and_then(Value::as_object_mut) else { continue };
        let data = wo.remove("data").unwrap();
        for (lv, rel) in data.as_array().unwrap().iter().enumerate() {
            match a.read(&o.name, lv) {
                Ok(d) => {
                    if let Err(e) = same(&d, &root().join(rel.as_str().unwrap())) {
                        fails.push(format!("{name}: {} level {lv} data: {e}", o.name));
                    }
                }
                Err(e) => fails.push(format!("{name}: {} level {lv} read: {e}", o.name)),
            }
        }
    }
    let got = json!({"outputs": outputs});
    if let Some(d) = json_diff(&got, &want, name) {
        fails.push(format!("analysis metadata differs: {d}"));
    }
}

#[cfg(feature = "analysis")]
fn check_analysis_error(case: &Value, fails: &mut Vec<String>) {
    if open_analysis(case).is_ok() {
        fails.push(format!("{}: built without an error", case["name"]));
    }
}

#[test]
fn conformance() {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(root().join("cases.json")).unwrap()).unwrap();
    let mut fails = Vec::new();
    let mut n = 0;
    for case in doc["cases"].as_array().unwrap() {
        n += 1;
        match case["kind"].as_str().unwrap() {
            "file" => check_file(case, &mut fails),
            "collection" => check_collection(case, &mut fails),
            "collection_stale" => check_collection_stale(case, &mut fails),
            "error" => check_error(case, &mut fails),
            "journal" => check_journal(case, &mut fails),
            #[cfg(feature = "analysis")]
            "analysis" => check_analysis(case, &mut fails),
            #[cfg(feature = "analysis")]
            "analysis_error" => check_analysis_error(case, &mut fails),
            #[cfg(not(feature = "analysis"))]
            "analysis" | "analysis_error" => n -= 1,
            k => fails.push(format!("{}: unknown case kind {k:?}", case["name"])),
        }
    }
    assert!(fails.is_empty(), "{} of {n} cases failed:\n{}", fails.len(), fails.join("\n"));
}
