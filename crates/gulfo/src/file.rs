//! Opening Gulfo files (SPEC §2) and finding the grids they reference (SPEC §1.5, §3.7).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::array::{Array, ArraySpec};
use crate::compact::{Merge, compact_with};
use crate::container::{
    HEADER_SIZE, Header, Ref, Source, TRAILER_SIZE, VERSION, WriteLock, Writer, dumps, read_manifest, read_record, unpack_header,
};
use crate::data::{DType, Data};
use crate::error::{Error, Result, bail, format_err, value_err};
use crate::grid::{Grid, NewIrregular, RegularGrid, i32_blob};
use crate::library::Library;
use crate::remote::{HttpOptions, is_url, open_source_with};
use crate::table::{self, ColType, Column, Table, Values};

/// Where a map or lookup source says a grid is.
#[derive(Clone)]
pub enum GridTarget {
    /// A file that embeds the grid.
    Path(PathBuf),
    /// A grid already read.
    Grid(Arc<Grid>),
}

/// A function from fingerprint to where that grid is, or None.
pub type GridLookup = Arc<dyn Fn(&str) -> Result<Option<GridTarget>> + Send + Sync>;

/// Where to look for a grid referenced by fingerprint.
#[derive(Clone)]
pub enum GridSource {
    /// A grid already read; skipped if its fingerprint differs.
    Grid(Arc<Grid>),
    /// A file that embeds a grid; skipped if its fingerprint differs.
    Path(PathBuf),
    /// A directory whose `*.gulfo` files are scanned for embedded grids.
    Dir(PathBuf),
    /// Fingerprint → grid; a target with another fingerprint is an error.
    Map(HashMap<String, GridTarget>),
    /// Called with the fingerprint; a target with another fingerprint is an error.
    Lookup(GridLookup),
    /// A Gulfo library (`gulfo-library.json`) whose grid records, and children's, are searched.
    Library(PathBuf),
}

impl GridSource {
    /// A path or URL: a library if it ends in `.json` (or is a URL ending in `/`), a
    /// directory, or a grid file.
    pub fn path(p: impl Into<PathBuf>) -> GridSource {
        let p = p.into();
        let url_dir = crate::remote::is_url(&p) && p.to_str().is_some_and(|s| s.ends_with('/'));
        if url_dir || p.extension().is_some_and(|e| e == "json") {
            GridSource::Library(p)
        } else if p.is_dir() {
            GridSource::Dir(p)
        } else {
            GridSource::Path(p)
        }
    }
}

/// An ordered list of grid sources, tried in turn, that can be shared by many opens (wrap
/// it in an `Arc`): directories are scanned and libraries read once, and each grid is read
/// once and kept by fingerprint.
#[derive(Default)]
pub struct Grids {
    pub sources: Vec<GridSource>,
    found: Mutex<HashMap<String, Arc<Grid>>>,
    dirs: Mutex<HashMap<PathBuf, HashMap<String, PathBuf>>>,
    libs: Mutex<HashMap<PathBuf, Arc<Library>>>,
    /// How grid files and libraries at URLs are read.
    pub http: HttpOptions,
}

impl Grids {
    pub fn new(sources: Vec<GridSource>) -> Grids {
        Grids { sources, ..Default::default() }
    }

    /// These sources, reading grid files and libraries at URLs with `http`.
    pub fn with_http(mut self, http: HttpOptions) -> Grids {
        self.http = http;
        self
    }

    pub fn none() -> Grids {
        Grids::default()
    }

    /// The grid with `fingerprint`: one resolved (or added) before, else the first source
    /// that has it.
    pub fn resolve(&self, fp: &str) -> Result<Arc<Grid>> {
        if let Some(g) = self.found.lock().unwrap().get(fp) {
            return Ok(g.clone());
        }
        for s in &self.sources {
            if let Some(g) = self.try_source(s, fp)? {
                return Ok(self.found.lock().unwrap().entry(fp.to_string()).or_insert(g).clone());
            }
        }
        Err(Error::GridNotFound(format!(
            "no grid with fingerprint {fp}: pass grids (a grid file, a directory of them, or a map from fingerprint to path)"
        )))
    }

    /// Keep `grid` (for a subset, its full grid) for later resolves of its fingerprint.
    pub fn add(&self, grid: &Arc<Grid>) {
        let g = full_grid(grid);
        if let Some(fp) = g.fingerprint() {
            self.found.lock().unwrap().entry(fp.to_string()).or_insert_with(|| g.clone());
        }
    }

    /// Fingerprints of the grids resolved or added so far.
    pub fn cached(&self) -> Vec<String> {
        let mut v: Vec<String> = self.found.lock().unwrap().keys().cloned().collect();
        v.sort();
        v
    }

    fn try_source(&self, s: &GridSource, fp: &str) -> Result<Option<Arc<Grid>>> {
        match s {
            GridSource::Grid(g) => Ok((full_grid(g).fingerprint() == Some(fp)).then(|| full_grid(g).clone())),
            GridSource::Path(p) => open_grid(p, fp, false, &self.http),
            GridSource::Map(m) => m.get(fp).map(|t| open_target(t, fp, &self.http)).transpose(),
            GridSource::Lookup(f) => f(fp)?.map(|t| open_target(&t, fp, &self.http)).transpose(),
            GridSource::Dir(d) => {
                let target = {
                    let mut dirs = self.dirs.lock().unwrap();
                    if !dirs.contains_key(d) {
                        dirs.insert(d.clone(), scan_dir(d)?);
                    }
                    dirs[d].get(fp).cloned()
                };
                match target {
                    Some(p) => open_grid(&p, fp, true, &self.http),
                    None => Ok(None),
                }
            }
            GridSource::Library(p) => {
                let lib = {
                    let mut libs = self.libs.lock().unwrap();
                    match libs.get(p) {
                        Some(l) => l.clone(),
                        None => {
                            let l = Arc::new(Library::open_with(p, &self.http)?);
                            libs.insert(p.clone(), l.clone());
                            l
                        }
                    }
                };
                match lib.grid_href(fp)? {
                    Some(t) => open_grid(&t, fp, true, &self.http),
                    None => Ok(None),
                }
            }
        }
    }
}

/// The grid at a map or lookup target, which must have fingerprint `fp`.
fn open_target(t: &GridTarget, fp: &str, http: &HttpOptions) -> Result<Arc<Grid>> {
    match t {
        GridTarget::Path(p) => Ok(open_grid(p, fp, true, http)?.expect("strict")),
        GridTarget::Grid(g) => match full_grid(g) {
            g if g.fingerprint() == Some(fp) => Ok(g.clone()),
            g => bail!("grid for {fp} has fingerprint {}", g.fingerprint().unwrap_or("(none)")),
        },
    }
}

/// The grid itself, or the full grid of a cell subset.
fn full_grid(g: &Arc<Grid>) -> &Arc<Grid> {
    match &**g {
        Grid::Subset(s) => &s.grid,
        _ => g,
    }
}

/// `{fingerprint: path}` of the embedded grids of a directory's `*.gulfo` files; grid-only
/// files win over files that also hold arrays.
fn scan_dir(d: &Path) -> Result<HashMap<String, PathBuf>> {
    let mut names: Vec<PathBuf> = std::fs::read_dir(d)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "gulfo") && p.is_file())
        .collect();
    names.sort();
    let (mut data, mut found) = (HashMap::new(), HashMap::new());
    for p in names {
        let Ok(src) = crate::container::open_local(&p) else { continue };
        let Ok((man, _)) = read_manifest(&*src) else { continue };
        let g = &man["grid"];
        if let (Some(_), Some(fp)) = (g.get("type"), g.get("fingerprint").and_then(Value::as_str)) {
            let has_arrays = man.get("arrays").and_then(Value::as_object).is_some_and(|a| !a.is_empty());
            (if has_arrays { &mut data } else { &mut found }).entry(fp.to_string()).or_insert(p);
        }
    }
    data.extend(found);
    Ok(data)
}

/// The grid embedded in file `p` (a path or URL, read with `http`), if its fingerprint is
/// `fp`; otherwise an error (`strict`) or None.
pub fn open_grid(p: &Path, fp: &str, strict: bool, http: &HttpOptions) -> Result<Option<Arc<Grid>>> {
    let src = open_source_with(p, http)?;
    let (man, _) = read_manifest(&*src)?;
    let g = &man["grid"];
    if g.get("type").is_none() || g.get("fingerprint").and_then(Value::as_str) != Some(fp) {
        if strict {
            bail!("grid file {} does not have fingerprint {fp}", p.display());
        }
        return Ok(None);
    }
    Ok(Some(Arc::new(Grid::read(g, src)?)))
}

/// The grid of a manifest's grid entry: embedded, or a reference resolved through `grids`.
pub(crate) fn resolve_grid(gdef: &Value, src: &Arc<dyn Source>, grids: &Grids) -> Result<Arc<Grid>> {
    if gdef.get("type").is_some() {
        return Ok(Arc::new(Grid::read(gdef, src.clone())?));
    }
    let fp = gdef.get("fingerprint").and_then(Value::as_str).ok_or_else(|| format_err("grid reference has no fingerprint"))?;
    let full = grids.resolve(fp)?;
    let Some(r) = Ref::opt(gdef, "cells")? else { return Ok(full) };
    let idx = i32_blob(&**src, r, "cell")?;
    let count = gdef.get("count").and_then(Value::as_u64);
    if count != Some(idx.len() as u64) {
        bail!("bad grid reference: {} subset cells, count says {count:?}", idx.len());
    }
    if idx.iter().any(|&i| i < 0) {
        bail!("bad grid reference: negative subset cell");
    }
    Grid::subset(full, idx.into_iter().map(|i| i as usize).collect())
        .map(Arc::new)
        .map_err(|e| format_err(format!("bad grid reference: {e}")))
}

/// The grid of a new file (`File::create`).
pub enum NewGrid {
    /// A new regular grid, embedded.
    Regular(RegularGrid),
    /// A new irregular grid, embedded.
    Irregular(NewIrregular),
    /// A grid read from another file, embedded (its BLOBs are copied).
    Embed(Arc<Grid>),
    /// A reference to a grid read from another file, by fingerprint (SPEC §1.5).
    Reference(Arc<Grid>),
    /// A reference to some level-0 cells of an irregular grid read from another file,
    /// given by cell id in storage order. The arrays have no overview levels.
    Subset(Arc<Grid>, Vec<i64>),
}

/// Deep-copy a JSON definition, re-writing every referenced BLOB into `w`.
pub(crate) fn copy_refs(v: &Value, src: &dyn Source, w: &Writer) -> Result<Value> {
    map_refs(v, &mut |r| Ok(w.write_record(b"BLOB", &read_record(src, r)?)?.to_json()))
}

/// Whether `v` is a record reference `{offset, length}`.
pub(crate) fn as_ref(v: &Value) -> Option<Ref> {
    let o = v.as_object()?;
    (o.len() == 2 && o.contains_key("offset") && o.contains_key("length")).then(|| Ref::from_json(v).ok()).flatten()
}

/// `v` with each reference replaced by `f(ref)`.
pub(crate) fn map_refs(v: &Value, f: &mut dyn FnMut(Ref) -> Result<Value>) -> Result<Value> {
    if let Some(r) = as_ref(v) {
        return f(r);
    }
    Ok(match v {
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| Ok((k.clone(), map_refs(x, f)?))).collect::<Result<_>>()?),
        Value::Array(a) => Value::Array(a.iter().map(|x| map_refs(x, f)).collect::<Result<_>>()?),
        x => x.clone(),
    })
}

/// Every reference in `v`.
pub(crate) fn iter_refs(v: &Value, out: &mut Vec<Ref>) {
    if let Some(r) = as_ref(v) {
        out.push(r);
        return;
    }
    match v {
        Value::Object(o) => o.values().for_each(|x| iter_refs(x, out)),
        Value::Array(a) => a.iter().for_each(|x| iter_refs(x, out)),
        _ => {}
    }
}

pub(crate) fn sum_refs(v: &Value) -> u64 {
    let mut r = Vec::new();
    iter_refs(v, &mut r);
    r.iter().fold(0u64, |a, r| a.saturating_add(r.length))
}

/// Bytes in a file and bytes its committed manifest references (`File::space`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Space {
    pub size: u64,
    pub live: u64,
    pub dead: u64,
}

/// Options for `File::create_with`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CreateOptions {
    /// Only ever append bytes, never rewriting the header (SPEC §7).
    pub stream: bool,
    /// Use core codec steps only, never `pcodec`, so that core readers can read the whole
    /// file (SPEC §5); irregular grids use the `polygons` encoding.
    pub core_only: bool,
}

/// A Gulfo file open for reading, or for writing (`create`, `open_append`).
pub struct File {
    pub path: PathBuf,
    /// The committed manifest (null for a new file before its first `flush`).
    pub manifest: Value,
    /// Location of the committed footer.
    pub footer: Ref,
    pub grid: Arc<Grid>,
    pub arrays: Vec<Array>,
    /// Compact in place on `close` when the file exceeds this multiple of its live bytes.
    pub compact_threshold: Option<f64>,
    /// Compact in place on `close` (merging full chunks only) when a chunk this session
    /// wrote slices into is now full.
    pub merge_full: bool,
    workers: usize,
    max_memory: Option<u64>,
    grid_def: Value,
    attrs: Value,
    crosswalk: Option<Value>,
    src: Arc<dyn Source>,
    writer: Option<Arc<Writer>>,
    identity: Identity,
    /// The software named in `written_by` of the manifests this session writes (SPEC §2.4);
    /// bindings add a comment, such as `gulfo-rs/0.2.1 (python 3.12)`.
    pub written_by: String,
}

/// This library's product token (SPEC §2.4).
pub const SOFTWARE: &str = concat!("gulfo-rs/", env!("CARGO_PKG_VERSION"));

/// `uuid`, `generation` and `created_by` of a file (SPEC §2.4).
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    pub uuid: String,
    /// Commits so far: 0 for a new file before its first.
    pub generation: u64,
    pub created_by: String,
}

thread_local! {
    /// Seed and counter of reproducible UUIDs (see `set_uuid_seed`).
    static UUID_SEED: std::cell::Cell<Option<(u64, u64)>> = const { std::cell::Cell::new(None) };
}

/// Make the UUIDs of new files reproducible: with `Some(seed)`, the n-th file the calling
/// thread creates after this call gets a version 4 UUID made from a hash of `seed` and `n`,
/// so that tests and the conformance corpus write identical files. `None` returns to random
/// UUIDs. Applies to the calling thread only.
pub fn set_uuid_seed(seed: Option<u64>) {
    UUID_SEED.set(seed.map(|s| (s, 0)));
}

fn new_uuid() -> String {
    let Some((seed, n)) = UUID_SEED.get() else { return uuid::Uuid::new_v4().hyphenated().to_string() };
    UUID_SEED.set(Some((seed, n + 1)));
    use sha2::{Digest, Sha256};
    let h = Sha256::new().chain_update(seed.to_le_bytes()).chain_update(n.to_le_bytes()).finalize();
    let b: [u8; 16] = h[..16].try_into().unwrap();
    uuid::Builder::from_random_bytes(b).into_uuid().hyphenated().to_string()
}

impl Identity {
    /// A new file's identity: a random (version 4) UUID, or the next of `set_uuid_seed`.
    pub fn new() -> Identity {
        Identity { uuid: new_uuid(), generation: 0, created_by: SOFTWARE.to_string() }
    }

    /// The identity recorded in a manifest. Missing values (files of other writers) read as
    /// a new UUID, generation 0 and an unknown creator.
    pub fn from_manifest(m: &Value) -> Identity {
        let uuid = m.get("uuid").and_then(Value::as_str).filter(|u| valid_uuid(u)).map(String::from);
        Identity {
            uuid: uuid.unwrap_or_else(|| Identity::new().uuid),
            generation: m.get("generation").and_then(Value::as_u64).unwrap_or(0),
            created_by: m.get("created_by").and_then(Value::as_str).unwrap_or("unknown").to_string(),
        }
    }

    /// Set `uuid`, `generation` (one more than before) and `created_by`, `written_by`.
    pub(crate) fn stamp(&mut self, m: &mut Value, written_by: &str) {
        self.generation += 1;
        m["uuid"] = json!(self.uuid);
        m["generation"] = json!(self.generation);
        m["created_by"] = json!(self.created_by);
        m["written_by"] = json!(written_by);
    }
}

impl Default for Identity {
    fn default() -> Identity {
        Identity::new()
    }
}

/// A UUID in lowercase hyphenated form (SPEC §2.4).
pub fn valid_uuid(u: &str) -> bool {
    uuid::Uuid::try_parse(u).is_ok_and(|x| x.hyphenated().to_string() == u)
}

/// Manifest keys this implementation writes; others are carried over (SPEC §2.6).
const MANIFEST_KEYS: &[&str] = &[
    "format",
    "version",
    "uuid",
    "generation",
    "created_by",
    "written_by",
    "created",
    "committed",
    "grid",
    "arrays",
    "attrs",
    "crosswalk",
    "requires",
];

/// `new` with the keys of `old` that aren't in `known` added (SPEC §2.6).
pub(crate) fn carry_over(new: &mut Value, old: &Value, known: &[&str]) {
    let (Some(n), Some(o)) = (new.as_object_mut(), old.as_object()) else { return };
    for (k, v) in o {
        if !known.contains(&k.as_str()) && !n.contains_key(k) {
            n.insert(k.clone(), v.clone());
        }
    }
}

impl File {
    /// Open a file at a path or an http(s) URL. A local file that an in-place compaction is
    /// rewriting (or was, when interrupted) is read as its journal describes it, without
    /// changing either (SPEC §4.3).
    pub fn open(path: impl AsRef<Path>, grids: &Grids) -> Result<File> {
        File::open_with(path, grids, &HttpOptions::default())
    }

    /// `open`, reading a URL with `http` options.
    pub fn open_with(path: impl AsRef<Path>, grids: &Grids, http: &HttpOptions) -> Result<File> {
        let path = path.as_ref();
        File::from_source(path, open_source_with(path, http)?, grids)
    }

    /// Open a file read through `src` (an `HttpSource` with its own options, say); `path`
    /// names it.
    pub fn from_source(path: impl AsRef<Path>, src: Arc<dyn Source>, grids: &Grids) -> Result<File> {
        let path = path.as_ref();
        let (manifest, footer) = read_manifest(&*src)?;
        crate::compat::check_requires(&manifest, false, "the file")?;
        let gdef = manifest.get("grid").ok_or_else(|| format_err("manifest has no grid"))?.clone();
        crate::compat::check_requires(&gdef, false, "the file's grid")?;
        let grid = resolve_grid(&gdef, &src, grids)?;
        let identity = Identity::from_manifest(&manifest);
        // this version of the file in the decoded-chunk cache: commits move the footer
        let tag = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (&identity.uuid, identity.generation, footer.offset, footer.length).hash(&mut h);
            h.finish()
        };
        let mut arrays = Vec::new();
        if let Some(m) = manifest.get("arrays").and_then(Value::as_object) {
            for (name, meta) in m {
                let mut a = Array::new(name, meta, grid.clone(), src.clone())?;
                a.cache_tag = Some(tag);
                if a.levels > grid.levels() {
                    bail!("array {name:?} has {} overview levels; its grid has {}", a.levels, grid.levels());
                }
                arrays.push(a);
            }
        }
        Ok(File {
            path: path.to_path_buf(),
            attrs: manifest.get("attrs").cloned().unwrap_or_else(|| json!({})),
            crosswalk: manifest.get("crosswalk").cloned(),
            identity,
            written_by: SOFTWARE.to_string(),
            manifest,
            footer,
            grid,
            arrays,
            compact_threshold: None,
            merge_full: false,
            workers: crate::pool::default_workers(),
            max_memory: None,
            grid_def: gdef,
            src,
            writer: None,
        })
    }

    /// Open a file for appending: new entries, regions, arrays and axis values. A session
    /// can compact the file in place on `close` (see `compact_threshold`, `merge_full`).
    pub fn open_append(path: impl AsRef<Path>, grids: &Grids) -> Result<File> {
        if is_url(&path) {
            return Err(value_err("remote files are read-only"));
        }
        // locking first finishes an interrupted compaction, so the file is read as it is
        let lock = Arc::new(WriteLock::acquire(&path, false)?);
        let mut f = File::open(path, grids)?;
        f.check_writable()?;
        let w = Arc::new(Writer::append_locked(&f.path, lock)?);
        for a in &mut f.arrays {
            a.attach(w.clone())?;
        }
        f.src = w.clone();
        f.writer = Some(w);
        Ok(f)
    }

    /// Create a file (replacing any at `path`). With `stream`, bytes are only ever appended
    /// and the header is never rewritten (SPEC §7): each `flush` is a commit point a reader
    /// of a cut-off copy can recover.
    pub fn create(path: impl AsRef<Path>, grid: NewGrid, attrs: Value, stream: bool) -> Result<File> {
        File::create_with(path, grid, attrs, CreateOptions { stream, ..Default::default() })
    }

    /// `create` with options.
    pub fn create_with(path: impl AsRef<Path>, grid: NewGrid, attrs: Value, opts: CreateOptions) -> Result<File> {
        let CreateOptions { stream, core_only } = opts;
        let path = path.as_ref();
        if core_only {
            match &grid {
                NewGrid::Irregular(g) if g.topology.is_some() => {
                    return Err(value_err("a core-only file can't use the topology encoding, which needs pcodec; use polygons"));
                }
                NewGrid::Embed(g) if matches!(**g, Grid::Irregular(_)) => {
                    return Err(value_err(
                        "a core-only file can't embed an irregular grid's records as they are; reference it or build it anew",
                    ));
                }
                _ => {}
            }
        }
        let check = |g: &Arc<Grid>| -> Result<()> {
            if matches!(**g, Grid::Subset(_)) || g.fingerprint().is_none() {
                return Err(value_err("the grid must be a grid as written to a file"));
            }
            Ok(())
        };
        let mut sub = None;
        match &grid {
            NewGrid::Regular(_) | NewGrid::Irregular(_) => {}
            NewGrid::Embed(g) | NewGrid::Reference(g) => check(g)?,
            NewGrid::Subset(g, ids) => {
                check(g)?;
                let Grid::Irregular(ig) = &**g else { return Err(value_err("a cell subset needs an irregular grid")) };
                let pos: HashMap<i64, usize> = ig.ids(0)?.into_iter().enumerate().map(|(i, x)| (x, i)).collect();
                let idx = ids
                    .iter()
                    .map(|c| pos.get(c).copied().ok_or_else(|| value_err(format!("unknown cell id {c}"))))
                    .collect::<Result<Vec<_>>>()?;
                if idx.windows(2).any(|w| w[1] <= w[0]) {
                    return Err(value_err("cells must be unique and in the grid's storage order"));
                }
                sub = Some(Grid::subset(g.clone(), idx)?);
            }
        }
        let w = Arc::new(Writer::create(path, stream)?);
        w.set_core_only(core_only);
        let (grid, grid_def) = match grid {
            NewGrid::Regular(mut g) => {
                let d = g.write(&w)?;
                (Arc::new(Grid::Regular(g)), d)
            }
            NewGrid::Irregular(g) => {
                let d = g.write(&w)?;
                (Arc::new(Grid::read(&d, w.clone())?), d)
            }
            NewGrid::Embed(g) => match &*g {
                Grid::Regular(r) => {
                    let mut n = RegularGrid::new(&r.crs, r.transform, r.shape, r.mask(0)?.map(|m| m.to_vec()), Some(r.default_levels))?;
                    n.crs_epoch = r.crs_epoch;
                    let d = n.write(&w)?;
                    (Arc::new(Grid::Regular(n)), d)
                }
                Grid::Irregular(ig) => {
                    let d = copy_refs(&ig.def, &**ig.source(), &w)?;
                    (g.clone(), d)
                }
                Grid::Subset(_) => unreachable!(),
            },
            NewGrid::Reference(g) => {
                let d = json!({"fingerprint": g.fingerprint()});
                (g, d)
            }
            NewGrid::Subset(g, _) => {
                let s = sub.take().unwrap();
                let Grid::Subset(sg) = &s else { unreachable!() };
                let idx: Vec<i32> = sg.indexes.iter().map(|&i| i as i32).collect();
                let r = w.write_record(b"BLOB", &table::encode_for(&w, &table::single("cell", Data::Int32(idx.clone())), None)?)?;
                let d = json!({"fingerprint": g.fingerprint(), "count": idx.len(), "cells": r.to_json()});
                (Arc::new(s), d)
            }
        };
        w.write_record(b"GRID", &dumps(&grid_def))?;
        Ok(File {
            path: path.to_path_buf(),
            manifest: Value::Null,
            footer: Ref::new(0, 0),
            grid,
            arrays: Vec::new(),
            compact_threshold: None,
            merge_full: false,
            workers: crate::pool::default_workers(),
            max_memory: None,
            grid_def,
            attrs: if attrs.is_null() { json!({}) } else { attrs },
            crosswalk: None,
            src: w.clone(),
            writer: Some(w),
            identity: Identity::new(),
            written_by: SOFTWARE.to_string(),
        })
    }

    /// Whether this writer uses core codec steps only (SPEC §5).
    pub fn core_only(&self) -> bool {
        self.writer.as_ref().is_some_and(|w| w.core_only())
    }

    /// Use core codec steps only (never `pcodec`) for what this writer writes from now on,
    /// so that core readers can read it (SPEC §5). Records already in the file keep their
    /// encoding.
    pub fn set_core_only(&mut self, core: bool) -> Result<()> {
        self.writer()?.set_core_only(core);
        Ok(())
    }

    /// Fail unless this implementation supports every feature a writer needs to modify the
    /// file (SPEC §2.6).
    pub fn check_writable(&self) -> Result<()> {
        crate::compat::check_requires(&self.manifest, true, "the file")?;
        crate::compat::check_requires(&self.grid_def, true, "the file's grid")?;
        for a in &self.arrays {
            crate::compat::check_requires(&a.meta, true, &format!("array {:?}", a.name))?;
        }
        Ok(())
    }

    /// `uuid`, `generation` (of the last commit) and `created_by` (SPEC §2.4).
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// Choose a new file's UUID (lowercase hyphenated), so that tests can write identical
    /// files; only before the first commit.
    pub fn set_uuid(&mut self, uuid: &str) -> Result<()> {
        if self.identity.generation > 0 {
            return Err(value_err("the UUID of a committed file can't change"));
        }
        if !valid_uuid(uuid) {
            return Err(value_err(format!("{uuid:?} is not a UUID in lowercase hyphenated form")));
        }
        self.identity.uuid = uuid.to_string();
        Ok(())
    }

    /// Write a grid-only file, for use as an external grid (SPEC §1.5).
    pub fn write_grid(path: impl AsRef<Path>, grid: NewGrid) -> Result<File> {
        let path = path.as_ref();
        File::create(path, grid, json!({}), false)?.close()?;
        File::open(path, &Grids::none())
    }

    pub fn array(&self, name: &str) -> Option<&Array> {
        self.arrays.iter().find(|a| a.name == name)
    }

    pub fn array_mut(&mut self, name: &str) -> Option<&mut Array> {
        self.arrays.iter_mut().find(|a| a.name == name)
    }

    pub fn attrs(&self) -> &Value {
        &self.attrs
    }

    /// File attributes, saved at the next `flush`.
    pub fn attrs_mut(&mut self) -> &mut Value {
        &mut self.attrs
    }

    /// The manifest's crosswalk definition (SPEC §3.8), for a crosswalk file.
    pub fn crosswalk(&self) -> Option<&Value> {
        self.crosswalk.as_ref()
    }

    /// The grid entry of the manifest (embedded definition or reference).
    pub fn grid_def(&self) -> &Value {
        &self.grid_def
    }

    /// The file's byte source.
    pub fn source(&self) -> &Arc<dyn Source> {
        &self.src
    }

    /// Make a new file a crosswalk file of kind `overlay` (SPEC §3.8): pairs of overlapping
    /// cells of this file's irregular grid (`source`) and the grid with fingerprint `target`,
    /// and their intersection areas, ordered by source then target cell.
    pub fn set_overlay_crosswalk(&mut self, target: &str, source_cells: &[i32], target_cells: &[i32], area: &[f64]) -> Result<()> {
        let w = self.writer()?;
        let n = source_cells.len();
        if target_cells.len() != n || area.len() != n {
            return Err(value_err("source, target and area differ in length"));
        }
        let Grid::Irregular(g) = self.grid.as_ref() else { return Err(value_err("an overlay crosswalk's source grid is irregular")) };
        if source_cells.iter().chain(target_cells).any(|&c| c < 0) || source_cells.iter().any(|&c| c as usize >= g.counts[0]) {
            return Err(value_err("crosswalk cell index out of range"));
        }
        let cols = vec![
            Column::new("source", ColType::Prim(DType::Int32), Values::Prim(Data::Int32(source_cells.to_vec()))),
            Column::new("target", ColType::Prim(DType::Int32), Values::Prim(Data::Int32(target_cells.to_vec()))),
            Column::new("area", ColType::Prim(DType::Float64), Values::Prim(Data::Float64(area.to_vec()))),
        ];
        let pairs = w.write_record(b"BLOB", &table::encode_for(&w, &Table { rows: n, columns: cols }, None)?)?;
        self.crosswalk = Some(json!({"kind": "overlay", "target": target, "count": n, "pairs": pairs.to_json()}));
        Ok(())
    }

    /// Make a new file a crosswalk file of kind `zones` (SPEC §3.8): `array` is this file's
    /// int32 array of the target cell holding each pixel of its regular grid (-1: none), and
    /// `pixels` the number of pixels in each cell of the grid with fingerprint `target`.
    pub fn set_zones_crosswalk(&mut self, target: &str, array: &str, pixels: &[i64]) -> Result<()> {
        let w = self.writer()?;
        if !matches!(self.grid.as_ref(), Grid::Regular(_)) {
            return Err(value_err("a zones crosswalk's source grid is regular"));
        }
        match self.array(array) {
            None => return Err(value_err(format!("no array {array:?}"))),
            Some(a) if a.dtype != DType::Int32 => return Err(value_err(format!("array {array:?} is not int32"))),
            _ => {}
        }
        let r = w.write_record(b"BLOB", &table::encode_for(&w, &table::single("pixels", Data::Int64(pixels.to_vec())), None)?)?;
        self.crosswalk = Some(json!({"kind": "zones", "target": target, "array": array, "pixels": r.to_json()}));
        Ok(())
    }

    /// The fixed header as it is now.
    pub fn header(&self) -> Result<Header> {
        unpack_header(&self.src.read_at(0, HEADER_SIZE)?)
    }

    fn writer(&self) -> Result<Arc<Writer>> {
        self.writer.clone().ok_or_else(|| crate::Error::Io(std::io::Error::other("file is not open for writing")))
    }

    /// Threads that decode and encode chunks (default `default_workers()`).
    pub fn workers(&self) -> usize {
        self.workers
    }

    /// Set the threads that decode and encode chunks, for every array (1: none). Files
    /// are the same whatever the number.
    pub fn set_workers(&mut self, n: usize) {
        self.workers = n.max(1);
        for a in &mut self.arrays {
            a.workers = self.workers;
        }
    }

    /// Bytes of working memory for chunk work to aim for (None: no limit).
    pub fn max_memory(&self) -> Option<u64> {
        self.max_memory
    }

    /// Trade speed for a lower peak: fewer threads and items in flight and smaller read
    /// batches, so that chunk work (estimated from the chunk size) stays within `max_memory`
    /// bytes, for every array. Arrays passed to writes and returned by reads come on top. One
    /// chunk's work is the floor. Files are the same whatever the budget.
    pub fn set_max_memory(&mut self, max_memory: Option<u64>) {
        self.max_memory = max_memory;
        for a in &mut self.arrays {
            a.max_memory = max_memory;
        }
    }

    /// Define a new array with dims (entry, *axes, *spatial).
    pub fn create_array(&mut self, name: &str, spec: ArraySpec) -> Result<&mut Array> {
        let w = self.writer()?;
        if self.array(name).is_some() {
            return Err(value_err(format!("array {name:?} exists")));
        }
        let id = u16::try_from(self.arrays.len()).map_err(|_| value_err("too many arrays"))?;
        let mut a = Array::create(name, id, spec, self.grid.clone(), w)?;
        a.workers = self.workers;
        a.max_memory = self.max_memory;
        self.arrays.push(a);
        Ok(self.arrays.last_mut().unwrap())
    }

    /// Build overviews and commit a footer (the file stays open for writing).
    pub fn flush(&mut self) -> Result<()> {
        let w = self.writer()?;
        let mut arrays = Map::new();
        // every array's overviews, then every array's changed index pages, then the open block
        // (SPEC §2.4): axis values, catalogs, coverage and page directories, just before FOOT
        for a in &mut self.arrays {
            a.build_overviews()?;
        }
        let pages = self.arrays.iter().map(|a| a.commit_pages(&w)).collect::<Result<Vec<_>>>()?;
        w.begin_open_block();
        for (a, p) in self.arrays.iter_mut().zip(pages) {
            arrays.insert(a.name.clone(), a.commit_meta(&w, p)?);
        }
        let mut manifest = json!({
            "format": "gulfo",
            "version": [VERSION.0, VERSION.1],
            "grid": self.grid_def,
            "arrays": arrays,
            "attrs": self.attrs,
        });
        if let Some(c) = &self.crosswalk {
            manifest["crosswalk"] = c.clone();
        }
        let mut id = self.identity.clone();
        id.stamp(&mut manifest, &self.written_by);
        carry_over(&mut manifest, &self.manifest, MANIFEST_KEYS);
        self.footer = w.commit(&manifest)?;
        self.identity = id;
        self.manifest = manifest;
        Ok(())
    }

    /// Bytes in the file vs bytes referenced by the committed manifest. The difference is
    /// dead space left by rewritten chunks and superseded metadata (SPEC §4.2), plus the
    /// small stream-order GRID/SCHM/CATL records, which the manifest doesn't reference.
    pub fn space(&self) -> Result<Space> {
        let size = match &self.writer {
            Some(w) => w.pos(),
            None => self.src.size(),
        };
        let man = &self.manifest;
        // saturating: a hostile manifest can claim lengths that overflow (SPEC §6.3)
        let mut live = [HEADER_SIZE, self.footer.length, TRAILER_SIZE, sum_refs(&man["grid"]), sum_refs(&man["crosswalk"])]
            .into_iter()
            .fold(0u64, u64::saturating_add);
        for a in &self.arrays {
            live = live.saturating_add(sum_refs(&man["arrays"][&a.name])).saturating_add(a.live_index_bytes()?);
        }
        Ok(Space { size, live, dead: size.saturating_sub(live) })
    }

    /// Flush and close. An append session with `compact_threshold` or `merge_full` may then
    /// compact the file in place, merging full chunks only.
    pub fn close(mut self) -> Result<()> {
        if self.writer.is_none() {
            return Ok(());
        }
        self.flush()?;
        let mut go = match self.compact_threshold {
            Some(t) => {
                let sp = self.space()?;
                sp.size as f64 > t * sp.live as f64
            }
            None => false,
        };
        if !go && self.merge_full {
            for a in &self.arrays {
                if a.filled()? {
                    go = true;
                    break;
                }
            }
        }
        let full = match &*self.grid {
            Grid::Subset(s) => s.grid.clone(),
            _ => self.grid.clone(),
        };
        let (path, workers, max_memory) = (self.path.clone(), self.workers, self.max_memory);
        drop(self);
        if go {
            compact_with(&path, None, 0.01, Merge::Full, &Grids::new(vec![GridSource::Grid(full)]), workers, max_memory)?;
        }
        Ok(())
    }
}

impl std::ops::Index<&str> for File {
    type Output = Array;
    fn index(&self, name: &str) -> &Array {
        self.array(name).unwrap_or_else(|| panic!("no array {name:?}"))
    }
}

impl std::ops::IndexMut<&str> for File {
    fn index_mut(&mut self, name: &str) -> &mut Array {
        self.array_mut(name).unwrap_or_else(|| panic!("no array {name:?}"))
    }
}

/// Write a Gulfo file at `path` holding only `grid` (for a subset, its full grid), embedded:
/// how a server sends a grid that isn't in a file of its own (SERVER.md §4.4).
pub fn write_grid_file(grid: &Arc<Grid>, path: &Path) -> Result<()> {
    File::write_grid(path, NewGrid::Embed(full_grid(grid).clone()))?;
    Ok(())
}
