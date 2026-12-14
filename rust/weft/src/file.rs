//! Opening weft files (SPEC §2) and finding the grids they reference (SPEC §1.5, §3.7).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::array::Array;
use crate::container::{FileSource, HEADER_SIZE, Header, Ref, Source, read_manifest, replay_journal, unpack_header};
use crate::error::{Error, Result, bail, format_err};
use crate::grid::{Grid, i32_blob};
use crate::library::Library;

/// Where to look for a grid referenced by fingerprint.
#[derive(Clone)]
pub enum GridSource {
    /// A grid already read.
    Grid(Arc<Grid>),
    /// A file that embeds a grid; skipped if its fingerprint differs.
    Path(PathBuf),
    /// A directory whose `*.weft` files are scanned for embedded grids.
    Dir(PathBuf),
    /// Fingerprint → file; a file with another fingerprint is an error.
    Map(HashMap<String, PathBuf>),
    /// A weft library (`weft-library.json`) whose grid records, and children's, are searched.
    Library(PathBuf),
}

impl GridSource {
    /// A path: a library if it ends in `.json`, a directory, or a grid file.
    pub fn path(p: impl Into<PathBuf>) -> GridSource {
        let p = p.into();
        if p.extension().is_some_and(|e| e == "json") {
            GridSource::Library(p)
        } else if p.is_dir() {
            GridSource::Dir(p)
        } else {
            GridSource::Path(p)
        }
    }
}

/// An ordered list of grid sources, tried in turn.
#[derive(Default)]
pub struct Grids {
    pub sources: Vec<GridSource>,
    dirs: Mutex<HashMap<PathBuf, HashMap<String, PathBuf>>>,
    libs: Mutex<HashMap<PathBuf, Arc<Library>>>,
}

impl Grids {
    pub fn new(sources: Vec<GridSource>) -> Grids {
        Grids { sources, ..Default::default() }
    }

    pub fn none() -> Grids {
        Grids::default()
    }

    /// The grid with `fingerprint`.
    pub fn resolve(&self, fp: &str) -> Result<Arc<Grid>> {
        for s in &self.sources {
            if let Some(g) = self.try_source(s, fp)? {
                return Ok(g);
            }
        }
        Err(Error::GridNotFound(format!(
            "no grid with fingerprint {fp}: pass grids (a grid file, a directory of them, or a map from fingerprint to path)"
        )))
    }

    fn try_source(&self, s: &GridSource, fp: &str) -> Result<Option<Arc<Grid>>> {
        match s {
            GridSource::Grid(g) => Ok((g.fingerprint() == Some(fp)).then(|| g.clone())),
            GridSource::Path(p) => open_grid(p, fp, false),
            GridSource::Map(m) => match m.get(fp) {
                Some(p) => open_grid(p, fp, true),
                None => Ok(None),
            },
            GridSource::Dir(d) => {
                let target = {
                    let mut dirs = self.dirs.lock().unwrap();
                    if !dirs.contains_key(d) {
                        dirs.insert(d.clone(), scan_dir(d)?);
                    }
                    dirs[d].get(fp).cloned()
                };
                match target {
                    Some(p) => open_grid(&p, fp, true),
                    None => Ok(None),
                }
            }
            GridSource::Library(p) => {
                let lib = {
                    let mut libs = self.libs.lock().unwrap();
                    match libs.get(p) {
                        Some(l) => l.clone(),
                        None => {
                            let l = Arc::new(Library::open(p)?);
                            libs.insert(p.clone(), l.clone());
                            l
                        }
                    }
                };
                match lib.grid_href(fp)? {
                    Some(t) => open_grid(&t, fp, true),
                    None => Ok(None),
                }
            }
        }
    }
}

/// `{fingerprint: path}` of the embedded grids of a directory's `*.weft` files; grid-only
/// files win over files that also hold arrays.
fn scan_dir(d: &Path) -> Result<HashMap<String, PathBuf>> {
    let mut names: Vec<PathBuf> = std::fs::read_dir(d)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "weft") && p.is_file())
        .collect();
    names.sort();
    let (mut data, mut found) = (HashMap::new(), HashMap::new());
    for p in names {
        let Ok(src) = FileSource::open(&p) else { continue };
        let Ok((man, _)) = read_manifest(&src) else { continue };
        let g = &man["grid"];
        if let (Some(_), Some(fp)) = (g.get("type"), g.get("fingerprint").and_then(Value::as_str)) {
            let has_arrays = man.get("arrays").and_then(Value::as_object).is_some_and(|a| !a.is_empty());
            (if has_arrays { &mut data } else { &mut found }).entry(fp.to_string()).or_insert(p);
        }
    }
    data.extend(found);
    Ok(data)
}

/// The grid embedded in file `p`, if its fingerprint is `fp`; otherwise an error (`strict`)
/// or None.
pub fn open_grid(p: &Path, fp: &str, strict: bool) -> Result<Option<Arc<Grid>>> {
    let src: Arc<dyn Source> = Arc::new(FileSource::open(p)?);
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
    let idx = i32_blob(&**src, r)?;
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

/// A weft file open for reading.
pub struct File {
    pub path: PathBuf,
    pub manifest: Value,
    /// Location of the committed footer.
    pub footer: Ref,
    pub grid: Arc<Grid>,
    pub arrays: Vec<Array>,
    src: Arc<dyn Source>,
}

impl File {
    /// Open a file, replaying an interrupted in-place compaction first (SPEC §4.3).
    pub fn open(path: impl AsRef<Path>, grids: &Grids) -> Result<File> {
        let path = path.as_ref();
        replay_journal(path)?;
        let src: Arc<dyn Source> = Arc::new(FileSource::open(path)?);
        let (manifest, footer) = read_manifest(&*src)?;
        let gdef = manifest.get("grid").ok_or_else(|| format_err("manifest has no grid"))?;
        let grid = resolve_grid(gdef, &src, grids)?;
        let mut arrays = Vec::new();
        if let Some(m) = manifest.get("arrays").and_then(Value::as_object) {
            for (name, meta) in m {
                let a = Array::new(name, meta, grid.clone(), src.clone())?;
                if a.levels > grid.levels() {
                    bail!("array {name:?} has {} overview levels; its grid has {}", a.levels, grid.levels());
                }
                arrays.push(a);
            }
        }
        Ok(File { path: path.to_path_buf(), manifest, footer, grid, arrays, src })
    }

    pub fn array(&self, name: &str) -> Option<&Array> {
        self.arrays.iter().find(|a| a.name == name)
    }

    pub fn attrs(&self) -> &Value {
        &self.manifest["attrs"]
    }

    /// The grid entry of the manifest (embedded definition or reference).
    pub fn grid_def(&self) -> &Value {
        &self.manifest["grid"]
    }

    /// The file's byte source.
    pub fn source(&self) -> &Arc<dyn Source> {
        &self.src
    }

    /// The fixed header as it is now.
    pub fn header(&self) -> Result<Header> {
        unpack_header(&self.src.read_at(0, HEADER_SIZE)?)
    }
}

impl std::ops::Index<&str> for File {
    type Output = Array;
    fn index(&self, name: &str) -> &Array {
        self.array(name).unwrap_or_else(|| panic!("no array {name:?}"))
    }
}
