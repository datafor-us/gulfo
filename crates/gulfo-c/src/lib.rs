//! C ABI for Gulfo (`include/gulfo.h`), and through it the Fortran module (`fortran/gulfo.f90`).
//!
//! Conventions, for every function:
//! - A status return is 0 on success and -1 on error; `gulfo_last_error` then gives the
//!   message (per thread). Functions that return a length return -1 on error.
//! - Strings are NUL-terminated UTF-8. Definitions (array specs, catalogs, axis values,
//!   attributes, file information) are JSON.
//! - Data buffers are C order (row-major) with the element type given by a `GULFO_*` dtype
//!   code, which must be the array's.
//! - A `gulfo_file` handle is not thread-safe: use it from one thread at a time. A
//!   `gulfo_analysis` may be read from several threads at once.
//!
//! The pointer contracts are documented in the header, so the functions here skip `# Safety`.
#![allow(clippy::missing_safety_doc)]

use std::cell::RefCell;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gulfo::analysis::levels::Prefer;
use gulfo::analysis::plan::{Analysis, Paths};
use gulfo::codecs::{Selection, pipelines_from_json};
use gulfo::data::{DType, Data, NdArray, Scalar};
use gulfo::overview::Method;
use gulfo::table::{ColType, Column, Table, Values};
use gulfo::{ArraySpec, CreateOptions, Decimals, File, Grid, GridSource, Grids, Merge, NewGrid, RegularGrid};
use serde_json::{Map, Value, json};

type R<T> = Result<T, Box<dyn std::error::Error>>;

/// An open file (`gulfo_file` in C).
pub struct GulfoFile {
    file: File,
}

thread_local! {
    static LAST_ERROR: RefCell<String> = const { RefCell::new(String::new()) };
}

fn set_error(msg: String) {
    LAST_ERROR.with(|e| *e.borrow_mut() = msg);
}

fn panic_message(p: Box<dyn std::any::Any + Send>) -> String {
    let m = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned());
    format!("internal error: {}", m.unwrap_or_else(|| "panic".into()))
}

/// Run `f`, turning errors and panics into -1 and the thread's last error.
fn status(f: impl FnOnce() -> R<()>) -> c_int {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            set_error(e.to_string());
            -1
        }
        Err(p) => {
            set_error(panic_message(p));
            -1
        }
    }
}

/// Run `f`, which gives a string, and copy it into `buf` (see `copy_out`); -1 on error.
fn string_out(buf: *mut c_char, len: usize, f: impl FnOnce() -> R<String>) -> i64 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(s)) => unsafe { copy_out(&s, buf, len) },
        Ok(Err(e)) => {
            set_error(e.to_string());
            -1
        }
        Err(p) => {
            set_error(panic_message(p));
            -1
        }
    }
}

/// Copy `s` into `buf` (capacity `len` bytes, NUL included), truncating; returns the full
/// length of `s` without the NUL, so a caller can size the buffer with a first call.
unsafe fn copy_out(s: &str, buf: *mut c_char, len: usize) -> i64 {
    if !buf.is_null() && len > 0 {
        let n = s.len().min(len - 1);
        unsafe {
            std::ptr::copy_nonoverlapping(s.as_ptr(), buf as *mut u8, n);
            *buf.add(n) = 0;
        }
    }
    s.len() as i64
}

unsafe fn text<'a>(p: *const c_char, what: &str) -> R<&'a str> {
    if p.is_null() {
        return Err(format!("{what} is NULL").into());
    }
    Ok(unsafe { CStr::from_ptr(p) }.to_str().map_err(|_| format!("{what} is not UTF-8"))?)
}

unsafe fn opt_text<'a>(p: *const c_char, what: &str) -> R<Option<&'a str>> {
    if p.is_null() { Ok(None) } else { unsafe { text(p, what) }.map(Some) }
}

unsafe fn handle<'a>(f: *mut GulfoFile) -> R<&'a mut File> {
    if f.is_null() {
        return Err("file handle is NULL".into());
    }
    Ok(unsafe { &mut (*f).file })
}

unsafe fn array_name<'a>(f: *mut GulfoFile, name: *const c_char) -> R<(&'a mut File, &'a str)> {
    let file = unsafe { handle(f)? };
    let name = unsafe { text(name, "array name")? };
    if file.array(name).is_none() {
        return Err(format!("no array {name:?}").into());
    }
    Ok((file, name))
}

fn put(out: *mut *mut GulfoFile, file: File) -> R<()> {
    if out.is_null() {
        return Err("output handle pointer is NULL".into());
    }
    unsafe { *out = Box::into_raw(Box::new(GulfoFile { file })) };
    Ok(())
}

/// Grid sources: NULL, a path (grid file, directory or library `.json`), or a JSON array of
/// paths.
fn grids(s: Option<&str>) -> R<Grids> {
    let Some(s) = s else { return Ok(Grids::none()) };
    let paths: Vec<String> = if s.trim_start().starts_with('[') { serde_json::from_str(s)? } else { vec![s.to_string()] };
    Ok(Grids::new(paths.into_iter().map(GridSource::path).collect()))
}

fn parse_json(s: Option<&str>, what: &str) -> R<Option<Value>> {
    s.map(|s| serde_json::from_str(s).map_err(|e| format!("{what}: {e}").into())).transpose()
}

// --- dtypes and buffers -------------------------------------------------------------------

pub const GULFO_INT8: c_int = 1;
pub const GULFO_INT16: c_int = 2;
pub const GULFO_INT32: c_int = 3;
pub const GULFO_INT64: c_int = 4;
pub const GULFO_UINT8: c_int = 5;
pub const GULFO_UINT16: c_int = 6;
pub const GULFO_UINT32: c_int = 7;
pub const GULFO_UINT64: c_int = 8;
pub const GULFO_FLOAT32: c_int = 9;
pub const GULFO_FLOAT64: c_int = 10;
pub const GULFO_BOOL: c_int = 11;

fn dtype_code(d: DType) -> c_int {
    match d {
        DType::Int8 => GULFO_INT8,
        DType::Int16 => GULFO_INT16,
        DType::Int32 => GULFO_INT32,
        DType::Int64 => GULFO_INT64,
        DType::UInt8 => GULFO_UINT8,
        DType::UInt16 => GULFO_UINT16,
        DType::UInt32 => GULFO_UINT32,
        DType::UInt64 => GULFO_UINT64,
        DType::Float32 => GULFO_FLOAT32,
        DType::Float64 => GULFO_FLOAT64,
        DType::Bool => GULFO_BOOL,
    }
}

/// Check that a caller's dtype code is the array's.
fn check_dtype(code: c_int, d: DType, name: &str) -> R<()> {
    if code != dtype_code(d) {
        return Err(format!("array {name:?} is {} (dtype code {}), not dtype code {code}", d.name(), dtype_code(d)).into());
    }
    Ok(())
}

/// Copy `n` elements of `dtype` from `p` (native byte order).
unsafe fn data_from(dtype: DType, p: *const c_void, n: usize) -> R<Data> {
    if n > 0 && p.is_null() {
        return Err("data is NULL".into());
    }
    macro_rules! copy {
        ($t:ty, $v:ident) => {
            Data::$v(if n == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(p as *const $t, n) }.to_vec() })
        };
    }
    Ok(match dtype {
        DType::Int8 => copy!(i8, Int8),
        DType::Int16 => copy!(i16, Int16),
        DType::Int32 => copy!(i32, Int32),
        DType::Int64 => copy!(i64, Int64),
        DType::UInt8 => copy!(u8, UInt8),
        DType::UInt16 => copy!(u16, UInt16),
        DType::UInt32 => copy!(u32, UInt32),
        DType::UInt64 => copy!(u64, UInt64),
        DType::Float32 => copy!(f32, Float32),
        DType::Float64 => copy!(f64, Float64),
        DType::Bool => copy!(u8, Bool),
    })
}

/// The bytes of `d` in native byte order.
fn native_bytes(d: &Data) -> &[u8] {
    macro_rules! bytes {
        ($v:expr) => {
            unsafe { std::slice::from_raw_parts($v.as_ptr() as *const u8, std::mem::size_of_val(&$v[..])) }
        };
    }
    match d {
        Data::Bool(v) | Data::UInt8(v) => v,
        Data::Int8(v) => bytes!(v),
        Data::Int16(v) => bytes!(v),
        Data::Int32(v) => bytes!(v),
        Data::Int64(v) => bytes!(v),
        Data::UInt16(v) => bytes!(v),
        Data::UInt32(v) => bytes!(v),
        Data::UInt64(v) => bytes!(v),
        Data::Float32(v) => bytes!(v),
        Data::Float64(v) => bytes!(v),
    }
}

// --- JSON ↔ columns -----------------------------------------------------------------------

/// A column from a JSON array: all strings, all booleans, all integers (int64) or all
/// numbers (float64); nulls allowed.
fn column(name: &str, v: &Value) -> R<Column> {
    let a = v.as_array().ok_or_else(|| format!("column {name:?}: values must be a JSON array"))?;
    let vals: Vec<&Value> = a.iter().filter(|x| !x.is_null()).collect();
    let mut col = if vals.is_empty() {
        Column::new(name, ColType::Null, Values::Null(a.len()))
    } else if vals.iter().all(|x| x.is_string()) {
        let s: Vec<&str> = a.iter().map(|x| x.as_str().unwrap_or("")).collect();
        Column::new(
            name,
            ColType::String,
            Values::Bytes { lens: s.iter().map(|x| x.len() as i32).collect(), data: s.iter().flat_map(|x| x.bytes()).collect() },
        )
    } else if vals.iter().all(|x| x.is_boolean()) {
        let b = a.iter().map(|x| x.as_bool().unwrap_or(false) as u8).collect();
        Column::new(name, ColType::Prim(DType::Bool), Values::Prim(Data::Bool(b)))
    } else if vals.iter().all(|x| x.is_i64()) {
        let b = a.iter().map(|x| x.as_i64().unwrap_or(0)).collect();
        Column::new(name, ColType::Prim(DType::Int64), Values::Prim(Data::Int64(b)))
    } else if vals.iter().all(|x| x.is_number()) {
        let b = a.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect();
        Column::new(name, ColType::Prim(DType::Float64), Values::Prim(Data::Float64(b)))
    } else {
        return Err(format!("column {name:?}: values must all be strings, booleans or numbers").into());
    };
    if vals.len() < a.len() && col.ty != ColType::Null {
        col.validity = Some(a.iter().map(|x| !x.is_null()).collect());
    }
    Ok(col)
}

/// A catalog from `{"col": [...], ...}` or `[["col", [...]], ...]` (column order kept).
fn catalog(v: &Value) -> R<Table> {
    let pairs: Vec<(String, &Value)> = match v {
        Value::Object(o) => o.iter().map(|(k, x)| (k.clone(), x)).collect(),
        Value::Array(a) => a
            .iter()
            .map(|p| match p.as_array().map(Vec::as_slice) {
                Some([Value::String(n), x]) => Ok((n.clone(), x)),
                _ => Err("catalog pairs must be [name, values]".into()),
            })
            .collect::<R<_>>()?,
        _ => return Err("catalog must be a JSON object or an array of [name, values] pairs".into()),
    };
    let columns: Vec<Column> = pairs.iter().map(|(n, x)| column(n, x)).collect::<R<_>>()?;
    let rows = columns.first().map_or(0, Column::len);
    if columns.iter().any(|c| c.len() != rows) {
        return Err("catalog columns differ in length".into());
    }
    Ok(Table { rows, columns })
}

/// A column's values as JSON (nulls for invalid rows and NaN).
fn column_json(c: &Column) -> Vec<Value> {
    let n = c.len();
    let mut out: Vec<Value> = match (&c.ty, &c.values) {
        (ColType::Prim(DType::Bool), v) => v.as_i64().unwrap_or_default().into_iter().map(|x| Value::Bool(x != 0)).collect(),
        (ColType::Prim(d), v) if d.is_float() => v.as_f64().unwrap_or_default().into_iter().map(|x| json!(x)).collect(),
        (_, Values::Prim(_)) => c.values.as_i64().unwrap_or_default().into_iter().map(Value::from).collect(),
        (_, Values::Bytes { .. }) if matches!(c.ty, ColType::String) => {
            c.values.as_strings().unwrap_or_default().into_iter().map(Value::from).collect()
        }
        _ => vec![Value::Null; n],
    };
    out.resize(n, Value::Null);
    for (i, x) in out.iter_mut().enumerate() {
        if !c.is_valid(i) {
            *x = Value::Null;
        }
    }
    out
}

fn table_json(t: &Table) -> Value {
    let cols: Vec<Value> = t.columns.iter().map(|c| json!({"name": c.name, "type": c.ty.name(), "values": column_json(c)})).collect();
    json!({"rows": t.rows, "columns": cols})
}

/// An array definition from JSON (see the header).
fn spec(v: &Value) -> R<ArraySpec> {
    let o = v.as_object().ok_or("array spec must be a JSON object")?;
    for k in o.keys() {
        let known = [
            "dtype",
            "chunks",
            "axes",
            "fill_value",
            "overview",
            "overview_levels",
            "overview_decimals",
            "pipelines",
            "codec_selection",
            "attrs",
        ];
        if !known.contains(&k.as_str()) {
            return Err(format!("array spec: unknown key {k:?}").into());
        }
    }
    let dtype = DType::parse(o.get("dtype").and_then(Value::as_str).ok_or("array spec needs \"dtype\"")?)?;
    let chunks: Vec<usize> = serde_json::from_value(o.get("chunks").cloned().ok_or("array spec needs \"chunks\"")?)?;
    let mut s = ArraySpec::new(dtype, &chunks);
    for a in o.get("axes").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
        let name = a.get("name").and_then(Value::as_str).ok_or("axis needs \"name\"")?;
        let values = column(name, a.get("values").ok_or("axis needs \"values\"")?)?;
        let mut x = gulfo::AxisSpec::new(name, values, a.get("sorted").and_then(Value::as_bool));
        if let Some(b) = a.get("bounds").filter(|b| !b.is_null()) {
            let part = |k: &str| column(k, b.get(k).ok_or("axis bounds need \"start\" and \"end\"")?);
            x = x.bounds(part("start")?, part("end")?);
        }
        match a.get("attrs") {
            None | Some(Value::Null) => {}
            Some(Value::Object(m)) => x = x.attrs(m.clone()),
            Some(_) => return Err("axis attrs must be an object".into()),
        }
        s = s.axis_spec(x);
    }
    if let Some(f) = o.get("fill_value").filter(|x| !x.is_null()) {
        s.fill_value = Some(Scalar::from_json(f)?);
    }
    if let Some(m) = o.get("overview").and_then(Value::as_str) {
        s.overview = Some(Method::parse(m)?);
    }
    s.overview_levels = o.get("overview_levels").and_then(Value::as_u64).map(|x| x as usize);
    s.overview_decimals = match o.get("overview_decimals") {
        None => Decimals::Auto,
        Some(Value::Null) => Decimals::None,
        Some(Value::String(x)) if x == "auto" => Decimals::Auto,
        Some(x) => Decimals::Places(x.as_i64().ok_or("overview_decimals must be \"auto\", null or an integer")? as i32),
    };
    if let Some(p) = o.get("pipelines").filter(|x| !x.is_null()) {
        s.pipelines = Some(pipelines_from_json(Some(p))?);
    }
    if let Some(c) = o.get("codec_selection").and_then(Value::as_str) {
        s.codec_selection = Selection::parse(c)?;
    }
    if let Some(a) = o.get("attrs") {
        s.attrs = a.clone();
    }
    Ok(s)
}

fn info(f: &File) -> Value {
    let g = &f.grid;
    let mut arrays = Map::new();
    for a in &f.arrays {
        let axes: Vec<Value> = a
            .axes
            .iter()
            .map(|x| {
                let mut j = json!({"name": x.name, "sorted": x.sorted, "values": column_json(&x.values)});
                if let Some((s, e)) = &x.bounds {
                    j["bounds"] = json!({"start": column_json(s), "end": column_json(e)});
                }
                if !x.attrs.is_empty() {
                    j["attrs"] = Value::Object(x.attrs.clone());
                }
                j
            })
            .collect();
        arrays.insert(
            a.name.clone(),
            json!({
                "dtype": a.dtype.name(),
                "dtype_code": dtype_code(a.dtype),
                "dims": a.dims(),
                "levels": a.levels,
                "shapes": (0..=a.levels).map(|l| a.shape(l)).collect::<Vec<_>>(),
                "chunks": a.chunks,
                "n_entries": a.n_entries,
                "fill_value": a.fill_json,
                "overview": a.overview_method,
                "axes": axes,
                "attrs": a.attrs,
            }),
        );
    }
    json!({
        "grid": {"type": g.kind(), "crs": gulfo::grid::crs_json(g.crs()).unwrap_or(Value::Null), "crs_epoch": g.crs_epoch(), "fingerprint": g.fingerprint(), "levels": g.levels(),
                 "shapes": (0..=g.levels()).map(|l| g.spatial_shape(l)).collect::<Vec<_>>()},
        "attrs": f.attrs(),
        "arrays": arrays,
    })
}

// --- the ABI ------------------------------------------------------------------------------

/// The library version, a static string.
#[unsafe(no_mangle)]
pub extern "C" fn gulfo_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr() as *const c_char
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_last_error(buf: *mut c_char, len: usize) -> i64 {
    LAST_ERROR.with(|e| unsafe { copy_out(&e.borrow(), buf, len) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_open(
    path: *const c_char,
    mode: *const c_char,
    grid_sources: *const c_char,
    out: *mut *mut GulfoFile,
) -> c_int {
    status(|| {
        let path = unsafe { text(path, "path")? };
        let mode = unsafe { opt_text(mode, "mode")? }.unwrap_or("r");
        let g = grids(unsafe { opt_text(grid_sources, "grids")? })?;
        let f = match mode {
            "r" => File::open(path, &g)?,
            "a" => File::open_append(path, &g)?,
            m => return Err(format!("mode must be \"r\" or \"a\", not {m:?}").into()),
        };
        put(out, f)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_create_regular(
    path: *const c_char,
    crs: *const c_char,
    transform: *const f64,
    nrows: i64,
    ncols: i64,
    mask: *const u8,
    levels: c_int,
    attrs_json: *const c_char,
    flags: c_int,
    out: *mut *mut GulfoFile,
) -> c_int {
    status(|| {
        let path = unsafe { text(path, "path")? };
        let crs = unsafe { text(crs, "crs")? };
        if transform.is_null() {
            return Err("transform is NULL".into());
        }
        if nrows <= 0 || ncols <= 0 {
            return Err("grid shape must be positive".into());
        }
        let t: [f64; 6] = unsafe { std::slice::from_raw_parts(transform, 6) }.try_into()?;
        let (h, w) = (nrows as usize, ncols as usize);
        let mask = (!mask.is_null()).then(|| unsafe { std::slice::from_raw_parts(mask, h * w) }.iter().map(|&b| b != 0).collect());
        let levels = (levels >= 0).then_some(levels as usize);
        let g = RegularGrid::new(crs, t, (h, w), mask, levels)?;
        let attrs = parse_json(unsafe { opt_text(attrs_json, "attrs")? }, "attrs")?.unwrap_or_else(|| json!({}));
        put(out, File::create_with(path, NewGrid::Regular(g), attrs, create_options(flags)?)?)
    })
}

pub const GULFO_STREAM: c_int = 1;
pub const GULFO_CORE_ONLY: c_int = 2;

/// `flags` of the create functions: GULFO_STREAM and GULFO_CORE_ONLY.
fn create_options(flags: c_int) -> R<CreateOptions> {
    if flags & !(GULFO_STREAM | GULFO_CORE_ONLY) != 0 {
        return Err(format!("unknown create flags {flags}").into());
    }
    Ok(CreateOptions { stream: flags & GULFO_STREAM != 0, core_only: flags & GULFO_CORE_ONLY != 0 })
}

pub const GULFO_EMBED: c_int = 0;
pub const GULFO_REFERENCE: c_int = 1;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_create_on_grid(
    path: *const c_char,
    grid_path: *const c_char,
    how: c_int,
    cells: *const i64,
    n_cells: i64,
    attrs_json: *const c_char,
    flags: c_int,
    out: *mut *mut GulfoFile,
) -> c_int {
    status(|| {
        let path = unsafe { text(path, "path")? };
        let gp = unsafe { text(grid_path, "grid path")? };
        let grid = File::open(gp, &Grids::none())?.grid.clone();
        let ng = if !cells.is_null() {
            if how != GULFO_REFERENCE {
                return Err("a subset of cells needs GULFO_REFERENCE".into());
            }
            let ids = unsafe { std::slice::from_raw_parts(cells, n_cells.max(0) as usize) }.to_vec();
            NewGrid::Subset(grid, ids)
        } else {
            match how {
                GULFO_EMBED => NewGrid::Embed(grid),
                GULFO_REFERENCE => NewGrid::Reference(grid),
                _ => return Err(format!("how must be GULFO_EMBED or GULFO_REFERENCE, not {how}").into()),
            }
        };
        let attrs = parse_json(unsafe { opt_text(attrs_json, "attrs")? }, "attrs")?.unwrap_or_else(|| json!({}));
        put(out, File::create_with(path, ng, attrs, create_options(flags)?)?)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_set_core_only(f: *mut GulfoFile, core_only: c_int) -> c_int {
    status(|| {
        let f = unsafe { handle(f)? };
        f.set_core_only(core_only != 0)?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_set_compaction(f: *mut GulfoFile, threshold: f64, merge_full: c_int) -> c_int {
    status(|| {
        let f = unsafe { handle(f)? };
        f.compact_threshold = (threshold > 0.0).then_some(threshold);
        f.merge_full = merge_full != 0;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_set_attrs(f: *mut GulfoFile, attrs_json: *const c_char) -> c_int {
    status(|| {
        let f = unsafe { handle(f)? };
        let v = parse_json(Some(unsafe { text(attrs_json, "attrs")? }), "attrs")?.unwrap();
        if !v.is_object() {
            return Err("attrs must be a JSON object".into());
        }
        *f.attrs_mut() = v;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_flush(f: *mut GulfoFile) -> c_int {
    status(|| Ok(unsafe { handle(f)? }.flush()?))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_close(f: *mut GulfoFile) -> c_int {
    status(|| {
        if f.is_null() {
            return Ok(());
        }
        let b = unsafe { Box::from_raw(f) };
        Ok(b.file.close()?)
    })
}

pub const GULFO_MERGE_NONE: c_int = 0;
pub const GULFO_MERGE_ALL: c_int = 1;
pub const GULFO_MERGE_FULL: c_int = 2;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_compact(
    src: *const c_char,
    dst: *const c_char,
    slack: f64,
    merge: c_int,
    grid_sources: *const c_char,
    size_before: *mut i64,
    size_after: *mut i64,
) -> c_int {
    status(|| {
        let src = unsafe { text(src, "src")? };
        let dst = unsafe { opt_text(dst, "dst")? };
        let merge = match merge {
            GULFO_MERGE_NONE => Merge::None,
            GULFO_MERGE_ALL => Merge::All,
            GULFO_MERGE_FULL => Merge::Full,
            m => return Err(format!("merge must be GULFO_MERGE_NONE, _ALL or _FULL, not {m}").into()),
        };
        let g = grids(unsafe { opt_text(grid_sources, "grids")? })?;
        let st = gulfo::compact(Path::new(src), dst.map(Path::new), slack, merge, &g)?;
        unsafe {
            if !size_before.is_null() {
                *size_before = st.size_before as i64;
            }
            if !size_after.is_null() {
                *size_after = st.size_after as i64;
            }
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_create_array(f: *mut GulfoFile, name: *const c_char, spec_json: *const c_char) -> c_int {
    status(|| {
        let f = unsafe { handle(f)? };
        let name = unsafe { text(name, "array name")? };
        let v = parse_json(Some(unsafe { text(spec_json, "array spec")? }), "array spec")?.unwrap();
        f.create_array(name, spec(&v)?)?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_append(
    f: *mut GulfoFile,
    name: *const c_char,
    catalog_json: *const c_char,
    dtype: c_int,
    data: *const c_void,
    first_entry: *mut i64,
) -> c_int {
    status(|| {
        let (f, name) = unsafe { array_name(f, name)? };
        let mut cat = catalog(&parse_json(Some(unsafe { text(catalog_json, "catalog")? }), "catalog")?.unwrap())?;
        let a = f.array_mut(name).unwrap();
        // match the column order of the catalog so far (JSON objects sort their keys)
        let cur = a.catalog()?;
        if cur.rows > 0 && cur.columns.len() == cat.columns.len() {
            let mut cols = Vec::new();
            for n in cur.names() {
                match cat.columns.iter().position(|c| c.name == n) {
                    Some(i) => cols.push(cat.columns[i].clone()),
                    None => break,
                }
            }
            if cols.len() == cat.columns.len() {
                cat.columns = cols;
            }
        }
        let nd = if data.is_null() {
            None
        } else {
            check_dtype(dtype, a.dtype, name)?;
            let mut shape = vec![cat.rows];
            shape.extend(&a.shape(0)[1..]);
            let n = shape.iter().product();
            Some(NdArray::new(shape, unsafe { data_from(a.dtype, data, n)? })?)
        };
        let e = a.append(&cat, nd.as_ref())?;
        if !first_entry.is_null() {
            unsafe { *first_entry = e as i64 };
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_write(
    f: *mut GulfoFile,
    name: *const c_char,
    dtype: c_int,
    data: *const c_void,
    ndim: c_int,
    shape: *const i64,
    entry: i64,
    axis_starts: *const i64,
    row0: i64,
    col0: i64,
) -> c_int {
    status(|| {
        let (f, name) = unsafe { array_name(f, name)? };
        let a = f.array_mut(name).unwrap();
        check_dtype(dtype, a.dtype, name)?;
        let nd = a.dims().len();
        if ndim as usize != nd || shape.is_null() {
            return Err(format!("array {name:?} has {nd} dimensions; got ndim {ndim}").into());
        }
        let shp = unsafe { std::slice::from_raw_parts(shape, nd) };
        if shp.iter().any(|&x| x < 0) || entry < 0 || row0 < 0 || col0 < 0 {
            return Err("negative shape or position".into());
        }
        let shp: Vec<usize> = shp.iter().map(|&x| x as usize).collect();
        let k = a.axes.len();
        let starts: Vec<i64> =
            if axis_starts.is_null() { vec![0; k] } else { unsafe { std::slice::from_raw_parts(axis_starts, k) }.to_vec() };
        if starts.iter().any(|&x| x < 0) {
            return Err("negative axis start".into());
        }
        let names: Vec<String> = a.axes.iter().map(|x| x.name.clone()).collect();
        let starts: Vec<(&str, usize)> = names.iter().zip(&starts).map(|(n, &s)| (n.as_str(), s as usize)).collect();
        let n = shp.iter().product();
        let block = NdArray::new(shp, unsafe { data_from(a.dtype, data, n)? })?;
        a.write(&block, entry as usize, &starts, (row0 as usize, col0 as usize))?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_extend_axis(
    f: *mut GulfoFile,
    name: *const c_char,
    axis: *const c_char,
    values_json: *const c_char,
) -> c_int {
    status(|| {
        let (f, name) = unsafe { array_name(f, name)? };
        let axis = unsafe { text(axis, "axis name")? };
        let v = parse_json(Some(unsafe { text(values_json, "axis values")? }), "axis values")?.unwrap();
        f.array_mut(name).unwrap().extend_axis(axis, &column(axis, &v)?)?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_info_json(f: *mut GulfoFile, buf: *mut c_char, len: usize) -> i64 {
    string_out(buf, len, || Ok(info(unsafe { handle(f)? }).to_string()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_catalog_json(f: *mut GulfoFile, name: *const c_char, buf: *mut c_char, len: usize) -> i64 {
    string_out(buf, len, || {
        let (f, name) = unsafe { array_name(f, name)? };
        Ok(table_json(&f.array(name).unwrap().catalog()?).to_string())
    })
}

/// Cell ids of an irregular grid (or a subset of one) at `level`, in storage order.
fn grid_cells(g: &Grid, level: usize) -> R<Vec<i64>> {
    match g {
        Grid::Irregular(ig) => {
            if level > ig.levels() {
                return Err(format!("the grid has {} overview levels", ig.levels()).into());
            }
            Ok(ig.ids(level)?)
        }
        Grid::Subset(sg) => {
            if level > 0 {
                return Err("a subset grid has no overview levels".into());
            }
            let ids = grid_cells(&sg.grid, 0)?;
            Ok(sg.indexes.iter().map(|&i| ids[i]).collect())
        }
        Grid::Regular(_) => Err("a regular grid has no cell ids".into()),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_grid_cells(f: *mut GulfoFile, level: c_int, ids: *mut i64, len: usize) -> i64 {
    match catch_unwind(AssertUnwindSafe(|| -> R<i64> {
        let f = unsafe { handle(f)? };
        if level < 0 {
            return Err("negative level".into());
        }
        let v = grid_cells(&f.grid, level as usize)?;
        if !ids.is_null() {
            let n = v.len().min(len);
            unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), ids, n) };
        }
        Ok(v.len() as i64)
    })) {
        Ok(Ok(n)) => n,
        Ok(Err(e)) => {
            set_error(e.to_string());
            -1
        }
        Err(p) => {
            set_error(panic_message(p));
            -1
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_array_info(
    f: *mut GulfoFile,
    name: *const c_char,
    dtype: *mut c_int,
    ndim: *mut c_int,
    levels: *mut c_int,
    n_axes: *mut c_int,
) -> c_int {
    status(|| {
        let (f, name) = unsafe { array_name(f, name)? };
        let a = f.array(name).unwrap();
        unsafe {
            for (p, v) in [
                (dtype, dtype_code(a.dtype)),
                (ndim, a.dims().len() as c_int),
                (levels, a.levels as c_int),
                (n_axes, a.axes.len() as c_int),
            ] {
                if !p.is_null() {
                    *p = v;
                }
            }
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_array_shape(f: *mut GulfoFile, name: *const c_char, level: c_int, shape: *mut i64) -> c_int {
    status(|| {
        let (f, name) = unsafe { array_name(f, name)? };
        let a = f.array(name).unwrap();
        if level < 0 || level as usize > a.levels {
            return Err(format!("array {name:?} has {} overview levels", a.levels).into());
        }
        if shape.is_null() {
            return Err("shape is NULL".into());
        }
        for (i, &n) in a.shape(level as usize).iter().enumerate() {
            unsafe { *shape.add(i) = n as i64 };
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_read(
    f: *mut GulfoFile,
    name: *const c_char,
    level: c_int,
    dtype: c_int,
    start: *const i64,
    count: *const i64,
    out: *mut c_void,
) -> c_int {
    status(|| {
        let (f, name) = unsafe { array_name(f, name)? };
        let a = f.array(name).unwrap();
        check_dtype(dtype, a.dtype, name)?;
        if level < 0 || level as usize > a.levels {
            return Err(format!("array {name:?} has {} overview levels", a.levels).into());
        }
        let idx = unsafe { region(&a.shape(level as usize), start, count)? };
        let r = a.read_positions(&idx, level as usize)?;
        unsafe { copy_data(&r.data, out) }
    })
}

// --- analyses -----------------------------------------------------------------------------

/// A built analysis (`gulfo_analysis` in C).
pub struct GulfoAnalysis {
    analysis: Analysis,
}

pub const GULFO_EXACT: c_int = 0;
pub const GULFO_SPEED: c_int = 1;

unsafe fn analysis<'a>(a: *mut GulfoAnalysis) -> R<&'a Analysis> {
    if a.is_null() {
        return Err("analysis handle is NULL".into());
    }
    Ok(unsafe { &(*a).analysis })
}

fn params(s: Option<&str>) -> R<Map<String, Value>> {
    match parse_json(s, "params")? {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(m)) => Ok(m),
        Some(_) => Err("params must be a JSON object".into()),
    }
}

/// Where an analysis finds datasets: its directory, `grids` (by default the library) and the
/// library at `library`, if any.
fn analysis_paths(base: PathBuf, library: Option<&str>, grid_src: Option<&str>) -> R<Paths> {
    let lib = library.map(|l| gulfo::Library::open(Path::new(l)).map(Arc::new)).transpose()?;
    let g = grids(grid_src.or(library))?;
    Ok(Paths::new(base, Arc::new(g), lib))
}

fn put_analysis(out: *mut *mut GulfoAnalysis, analysis: Analysis) -> R<()> {
    if out.is_null() {
        return Err("output handle pointer is NULL".into());
    }
    unsafe { *out = Box::into_raw(Box::new(GulfoAnalysis { analysis })) };
    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_analysis_open(
    path: *const c_char,
    library: *const c_char,
    params_json: *const c_char,
    grids: *const c_char,
    out: *mut *mut GulfoAnalysis,
) -> c_int {
    status(|| {
        let path = Path::new(unsafe { text(path, "path")? });
        let library = unsafe { opt_text(library, "library")? };
        let params = params(unsafe { opt_text(params_json, "params")? })?;
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let base = std::path::absolute(path)?.parent().map(Path::to_path_buf).unwrap_or_default();
        let r = analysis_paths(base, library, unsafe { opt_text(grids, "grids")? })?;
        let doc = gulfo::analysis::doc::parse(&text, path.extension().is_some_and(|e| e == "json"))?;
        put_analysis(out, gulfo::analysis::plan::build(doc, &r, &params)?)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_analysis_open_id(
    library: *const c_char,
    id: *const c_char,
    params_json: *const c_char,
    grids: *const c_char,
    out: *mut *mut GulfoAnalysis,
) -> c_int {
    status(|| {
        let library = unsafe { text(library, "library")? };
        let id = unsafe { text(id, "id")? };
        let params = params(unsafe { opt_text(params_json, "params")? })?;
        let r = analysis_paths(PathBuf::new(), Some(library), unsafe { opt_text(grids, "grids")? })?;
        put_analysis(out, r.analysis_by_id(id, &params)?)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_analysis_close(a: *mut GulfoAnalysis) {
    if !a.is_null() {
        drop(unsafe { Box::from_raw(a) });
    }
}

fn analysis_info(a: &Analysis) -> R<Value> {
    let mut outputs = Map::new();
    for o in &a.outputs {
        let s = a.schema(&o.name)?;
        let mut dims = vec!["entry".to_string()];
        dims.extend(s.axes.iter().map(|x| x.name.clone()));
        dims.extend(s.grid.spatial_dims().iter().map(|d| d.to_string()));
        let axes: Vec<Value> = s
            .axes
            .iter()
            .map(|x| {
                let mut j = json!({"name": x.name, "sorted": x.sorted, "values": column_json(&x.values)});
                if !x.attrs.is_empty() {
                    j["attrs"] = Value::Object(x.attrs.clone());
                }
                j
            })
            .collect();
        outputs.insert(
            o.name.clone(),
            json!({
                "dtype": s.dtype.name(),
                "dtype_code": dtype_code(s.dtype),
                "dims": dims,
                "levels": s.levels,
                "shapes": (0..=s.levels).map(|l| s.shape(l)).collect::<Vec<_>>(),
                "chunks": s.chunks,
                "fill_value": s.fill.map(|f| f.to_json()),
                "overview": s.overview,
                "exact_from_inputs": o.exact,
                "grid": s.grid.fingerprint(),
                "axes": axes,
                "attrs": s.attrs,
            }),
        );
    }
    let inputs: Vec<Value> = a.inputs.iter().map(|i| json!({"name": i.name, "dataset": i.dataset, "href": i.href})).collect();
    Ok(json!({
        "hash": a.hash, "id": a.id, "title": a.title, "description": a.description, "attrs": a.attrs,
        "params": a.params, "inputs": inputs, "materialized": a.materialized().is_some(),
        "cache": a.cache.as_ref().map(|p| p.to_string_lossy()), "outputs": outputs,
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_analysis_info_json(a: *mut GulfoAnalysis, buf: *mut c_char, len: usize) -> i64 {
    string_out(buf, len, || Ok(analysis_info(unsafe { analysis(a)? })?.to_string()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_analysis_catalog_json(a: *mut GulfoAnalysis, name: *const c_char, buf: *mut c_char, len: usize) -> i64 {
    string_out(buf, len, || {
        let a = unsafe { analysis(a)? };
        Ok(table_json(&a.schema(unsafe { text(name, "output name")? })?.catalog).to_string())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_analysis_grid_cells(
    a: *mut GulfoAnalysis,
    name: *const c_char,
    level: c_int,
    ids: *mut i64,
    len: usize,
) -> i64 {
    match catch_unwind(AssertUnwindSafe(|| -> R<i64> {
        let a = unsafe { analysis(a)? };
        let s = a.schema(unsafe { text(name, "output name")? })?;
        if level < 0 {
            return Err("negative level".into());
        }
        let v = grid_cells(&s.grid, level as usize)?;
        if !ids.is_null() {
            let n = v.len().min(len);
            unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), ids, n) };
        }
        Ok(v.len() as i64)
    })) {
        Ok(Ok(n)) => n,
        Ok(Err(e)) => {
            set_error(e.to_string());
            -1
        }
        Err(p) => {
            set_error(panic_message(p));
            -1
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_analysis_output_info(
    a: *mut GulfoAnalysis,
    name: *const c_char,
    dtype: *mut c_int,
    ndim: *mut c_int,
    levels: *mut c_int,
    n_axes: *mut c_int,
) -> c_int {
    status(|| {
        let s = unsafe { analysis(a)? }.schema(unsafe { text(name, "output name")? })?;
        unsafe {
            for (p, v) in [
                (dtype, dtype_code(s.dtype)),
                (ndim, s.shape(0).len() as c_int),
                (levels, s.levels as c_int),
                (n_axes, s.axes.len() as c_int),
            ] {
                if !p.is_null() {
                    *p = v;
                }
            }
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_analysis_shape(a: *mut GulfoAnalysis, name: *const c_char, level: c_int, shape: *mut i64) -> c_int {
    status(|| {
        let name = unsafe { text(name, "output name")? };
        let s = unsafe { analysis(a)? }.schema(name)?;
        if level < 0 || level as usize > s.levels {
            return Err(format!("output {name:?} has {} overview levels", s.levels).into());
        }
        if shape.is_null() {
            return Err("shape is NULL".into());
        }
        for (i, &n) in s.shape(level as usize).iter().enumerate() {
            unsafe { *shape.add(i) = n as i64 };
        }
        Ok(())
    })
}

/// Positions of a region of `shape`: `start` and `count` per dim (NULL: all).
unsafe fn region(shape: &[usize], start: *const i64, count: *const i64) -> R<Vec<Vec<usize>>> {
    let nd = shape.len();
    let st: Vec<i64> = if start.is_null() { vec![0; nd] } else { unsafe { std::slice::from_raw_parts(start, nd) }.to_vec() };
    let ct: Vec<i64> = if count.is_null() {
        shape.iter().zip(&st).map(|(&n, &s)| n as i64 - s).collect()
    } else {
        unsafe { std::slice::from_raw_parts(count, nd) }.to_vec()
    };
    let mut idx = Vec::with_capacity(nd);
    for d in 0..nd {
        if st[d] < 0 || ct[d] < 0 || (st[d] + ct[d]) as usize > shape[d] {
            return Err(format!("region start {st:?} count {ct:?} exceeds shape {shape:?}").into());
        }
        idx.push((st[d] as usize..(st[d] + ct[d]) as usize).collect::<Vec<_>>());
    }
    Ok(idx)
}

unsafe fn copy_data(d: &Data, out: *mut c_void) -> R<()> {
    let b = native_bytes(d);
    if !b.is_empty() {
        if out.is_null() {
            return Err("out is NULL".into());
        }
        unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), out as *mut u8, b.len()) };
    }
    Ok(())
}

fn prefer(p: c_int) -> R<Prefer> {
    match p {
        GULFO_EXACT => Ok(Prefer::Exact),
        GULFO_SPEED => Ok(Prefer::Speed),
        _ => Err(format!("prefer is {p}, not GULFO_EXACT or GULFO_SPEED").into()),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_analysis_read(
    a: *mut GulfoAnalysis,
    name: *const c_char,
    level: c_int,
    prefer_: c_int,
    dtype: c_int,
    start: *const i64,
    count: *const i64,
    out: *mut c_void,
) -> c_int {
    status(|| {
        let a = unsafe { analysis(a)? };
        let name = unsafe { text(name, "output name")? };
        let s = a.schema(name)?;
        check_dtype(dtype, s.dtype, name)?;
        if level < 0 || level as usize > s.levels {
            return Err(format!("output {name:?} has {} overview levels", s.levels).into());
        }
        let idx = unsafe { region(&s.shape(level as usize), start, count)? };
        let r = a.read_with(name, &idx, level as usize, prefer(prefer_)?)?;
        unsafe { copy_data(&r.data, out) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_analysis_is_exact(a: *mut GulfoAnalysis, name: *const c_char, level: c_int, prefer_: c_int) -> c_int {
    match catch_unwind(AssertUnwindSafe(|| -> R<bool> {
        let a = unsafe { analysis(a)? };
        if level < 0 {
            return Err("negative level".into());
        }
        Ok(a.is_exact(unsafe { text(name, "output name")? }, level as usize, prefer(prefer_)?)?)
    })) {
        Ok(Ok(b)) => b as c_int,
        Ok(Err(e)) => {
            set_error(e.to_string());
            -1
        }
        Err(p) => {
            set_error(panic_message(p));
            -1
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_analysis_materialize(a: *mut GulfoAnalysis, path: *const c_char) -> c_int {
    status(|| {
        let a = unsafe { analysis(a)? };
        let path = match unsafe { opt_text(path, "path")? } {
            Some(p) => PathBuf::from(p),
            None => a.cache.clone().ok_or("the analysis isn't from a library: give a path")?,
        };
        a.materialize(&path)?;
        if !a.use_materialized(&path) {
            return Err(format!("{} isn't a fresh result after materializing", path.display()).into());
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gulfo_analysis_use_materialized(a: *mut GulfoAnalysis, path: *const c_char) -> c_int {
    match catch_unwind(AssertUnwindSafe(|| -> R<bool> {
        let a = unsafe { analysis(a)? };
        Ok(a.use_materialized(Path::new(unsafe { text(path, "path")? })))
    })) {
        Ok(Ok(b)) => b as c_int,
        Ok(Err(e)) => {
            set_error(e.to_string());
            -1
        }
        Err(p) => {
            set_error(panic_message(p));
            -1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns() {
        let c = column("x", &json!([1, null, 3])).unwrap();
        assert_eq!(c.ty, ColType::Prim(DType::Int64));
        assert_eq!(column_json(&c), vec![json!(1), Value::Null, json!(3)]);
        let c = column("x", &json!([1, 2.5])).unwrap();
        assert_eq!(c.ty, ColType::Prim(DType::Float64));
        let c = column("x", &json!(["a", null])).unwrap();
        assert_eq!(column_json(&c), vec![json!("a"), Value::Null]);
        assert!(column("x", &json!(["a", 1])).is_err());
        let t = catalog(&json!([["b", [1]], ["a", ["x"]]])).unwrap();
        assert_eq!(t.names(), vec!["b", "a"]);
    }

    #[test]
    fn errors() {
        let mut f = std::ptr::null_mut();
        let rc = unsafe { gulfo_open(c"/nonexistent/x.gulfo".as_ptr(), std::ptr::null(), std::ptr::null(), &mut f) };
        assert_eq!(rc, -1);
        let n = unsafe { gulfo_last_error(std::ptr::null_mut(), 0) };
        let mut buf = vec![0 as c_char; n as usize + 1];
        unsafe { gulfo_last_error(buf.as_mut_ptr(), buf.len()) };
        let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_str().unwrap();
        assert!(!msg.is_empty());
    }
}
