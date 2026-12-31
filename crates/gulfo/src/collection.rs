//! Collections (SPEC §8): several Gulfo files on one grid read as one dataset, from a list
//! of members or a collection index file (a Gulfo file whose manifest has `collection`).

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::array::{Axis, Decimals};
use crate::container::{IoStats, VERSION, Writer, dumps, read_manifest, read_record};
use crate::data::{DType, Data, NdArray, Scalar};
use crate::error::{Error, Result, format_err, value_err};
use crate::file::{File, Grids, open_grid};
use crate::grid::Grid;
use crate::remote::{HttpOptions, open_source_with, resolve};
use crate::table::{self, ColType, Column, Table, Values};

pub const INDEX_KEY: &str = "collection";

fn coll_err(msg: impl std::fmt::Display) -> Error {
    Error::Collection(msg.to_string())
}

struct Member {
    path: PathBuf,
    /// (offset, length, crc) of the footer when the index was written.
    footer: Option<(u64, u64, u32)>,
    /// `uuid` and `generation` of the member's manifest when the index was written.
    identity: (Option<String>, Option<u64>),
    /// Entry count per array when the index was written.
    entries: BTreeMap<String, usize>,
    file: Mutex<Option<Arc<File>>>,
}

/// One array across the members.
pub struct CollectionArray {
    pub name: String,
    pub axes: Vec<Axis>,
    pub catalog: Table,
    pub dtype: DType,
    pub fill_value: Scalar,
    /// Overview levels every member has.
    pub levels: usize,
    /// The members' overview method, when they all have the same one.
    pub overview: Option<String>,
    /// The array's `attrs` in the last member that has the array (SPEC §8.2).
    pub attrs: Value,
    /// Member index of each entry, and the entry index within that member.
    pub member: Vec<usize>,
    pub local: Vec<usize>,
    signature: Value,
}

/// How a collection reads its index and members: `http` options for URLs, and each member's
/// threads and memory budget for chunk work (`File::set_workers`, `File::set_max_memory`).
#[derive(Clone, Debug, Default)]
pub struct ReadOptions {
    pub http: HttpOptions,
    pub workers: Option<usize>,
    pub max_memory: Option<u64>,
}

impl ReadOptions {
    fn open(&self, path: &Path, grids: &Grids) -> Result<File> {
        let mut f = File::open_with(path, grids, &self.http)?;
        if let Some(n) = self.workers {
            f.set_workers(n);
        }
        f.set_max_memory(self.max_memory);
        Ok(f)
    }
}

pub struct Collection {
    pub grid: Arc<Grid>,
    pub arrays: Vec<CollectionArray>,
    members: Vec<Member>,
    from_index: bool,
    grids: Arc<Grids>,
    opts: ReadOptions,
    identity: Value,
}

/// Whether `short`'s values equal the first values of `long`.
fn is_prefix(short: &Column, long: &Column) -> bool {
    short.len() <= long.len() && short.ty == long.ty && long.values.take(&(0..short.len()).collect::<Vec<_>>()) == short.values
}

fn signature(a: &crate::array::Array, cat: &Table) -> Value {
    json!({
        "dtype": a.dtype.name(),
        "fill_value": a.fill_json.clone(),
        "catalog": cat.columns.iter().map(|c| json!([c.name, c.ty.name()])).collect::<Vec<_>>(),
        "axes": a.axes.iter().map(|x| json!([x.name, x.values.ty.name(), x.sorted])).collect::<Vec<_>>(),
    })
}

/// Whether two signatures match (SPEC §8.2): equal but for the fill values, which match when
/// they are the same value (NaN matches NaN, and a decimal-string int64 the number it spells).
fn same_signature(a: &Value, b: &Value) -> bool {
    let float = a.get("dtype").and_then(Value::as_str).is_some_and(|d| d.starts_with("float"));
    let fill = |v: &Value| -> Result<Option<i128>> {
        let Some(f) = v.get("fill_value").filter(|f| !f.is_null()) else { return Ok(None) };
        Ok(Some(match Scalar::from_json(f)? {
            Scalar::Bool(b) => b as i128,
            Scalar::Int(i) if !float => i as i128,
            Scalar::UInt(u) if !float => u as i128,
            Scalar::Int(i) => (i as f64).to_bits() as i128,
            Scalar::UInt(u) => (u as f64).to_bits() as i128,
            Scalar::Float(x) if x.is_nan() => f64::NAN.to_bits() as i128,
            Scalar::Float(x) => x.to_bits() as i128,
        }))
    };
    let strip = |v: &Value| {
        let mut v = v.clone();
        if let Some(o) = v.as_object_mut() {
            o.remove("fill_value");
        }
        v
    };
    strip(a) == strip(b) && matches!((fill(a), fill(b)), (Ok(x), Ok(y)) if x == y)
}

impl Collection {
    /// Open a collection index file, or a plain Gulfo file as a collection of one. The grid
    /// and member files' grids are resolved through `grids`, which keeps the collection's grid.
    pub fn open(path: impl AsRef<Path>, grids: Arc<Grids>) -> Result<Collection> {
        Collection::open_with(path, grids, ReadOptions::default())
    }

    /// `open`, reading the index and members with `opts`.
    pub fn open_with(path: impl AsRef<Path>, grids: Arc<Grids>, opts: ReadOptions) -> Result<Collection> {
        let path = path.as_ref();
        let src = open_source_with(path, &opts.http)?;
        let (man, _) = read_manifest(&*src)?;
        let Some(ci) = man.get(INDEX_KEY) else {
            return Collection::from_members_with(&[path.to_path_buf()], grids, opts);
        };
        let mut members = Vec::new();
        for m in ci.get("members").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
            let rel = m.get("path").and_then(Value::as_str).ok_or_else(|| format_err("collection member has no path"))?;
            let f = &m["footer"];
            let footer = match (
                f.get("offset").and_then(Value::as_u64),
                f.get("length").and_then(Value::as_u64),
                f.get("crc").and_then(Value::as_u64),
            ) {
                (Some(o), Some(l), Some(c)) => Some((o, l, c as u32)),
                _ => return Err(format_err(format!("collection member {rel:?} has no footer"))),
            };
            let entries = m
                .get("entries")
                .and_then(Value::as_object)
                .map(|e| e.iter().filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n as usize))).collect())
                .unwrap_or_default();
            let identity = (m.get("uuid").and_then(Value::as_str).map(String::from), m.get("generation").and_then(Value::as_u64));
            members.push(Member { path: resolve(path, rel)?, footer, identity, entries, file: Mutex::new(None) });
        }
        let mut arrays = Vec::new();
        for (name, d) in ci.get("arrays").and_then(Value::as_object).into_iter().flatten() {
            let sig = &d["signature"];
            let dtype = DType::parse(sig.get("dtype").and_then(Value::as_str).ok_or_else(|| format_err("signature has no dtype"))?)?;
            let fill_json: Value = sig.get("fill_value").cloned().unwrap_or(Value::Null);
            let mut cat = table::decode(&read_record(&*src, crate::container::Ref::from_json(&d["catalog"])?)?)?;
            let take = |cat: &mut Table, col: &str| -> Result<Vec<usize>> {
                let i =
                    cat.columns.iter().position(|c| c.name == col).ok_or_else(|| format_err(format!("collection catalog has no {col}")))?;
                let c = cat.columns.remove(i);
                let v = c.values.as_i64().ok_or_else(|| format_err(format!("{col} is not an integer column")))?;
                v.into_iter().map(|x| usize::try_from(x).map_err(|_| format_err(format!("negative {col}")))).collect()
            };
            let member = take(&mut cat, "__member")?;
            let local = take(&mut cat, "__entry")?;
            if member.iter().any(|&m| m >= members.len()) {
                return Err(format_err("collection catalog refers to a missing member"));
            }
            let axes = d
                .get("axes")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .map(|a| Axis::read(a, &*src))
                .collect::<Result<Vec<_>>>()?;
            arrays.push(CollectionArray {
                name: name.clone(),
                axes,
                catalog: cat,
                dtype,
                fill_value: Scalar::from_json(&fill_json)?,
                levels: d.get("levels").and_then(Value::as_u64).unwrap_or(0) as usize,
                overview: d.get("overview").and_then(Value::as_str).map(String::from),
                attrs: d.get("attrs").cloned().unwrap_or_else(|| json!({})),
                member,
                local,
                signature: sig.clone(),
            });
        }
        let fp =
            man["grid"].get("fingerprint").and_then(Value::as_str).ok_or_else(|| format_err("collection index has no grid fingerprint"))?;
        let grid = match grids.resolve(fp) {
            Ok(g) => g,
            Err(Error::GridNotFound(msg)) => {
                // a member that embeds the grid serves as the grid file
                match members.first().map(|m| open_grid(&m.path, fp, false, &opts.http)).transpose()?.flatten() {
                    Some(g) => g,
                    None => return Err(Error::GridNotFound(msg)),
                }
            }
            Err(e) => return Err(e),
        };
        grids.add(&grid);
        let identity = json!({"uuid": man.get("uuid"), "generation": man.get("generation")});
        Ok(Collection { grid, arrays, members, from_index: true, grids, opts, identity })
    }

    /// Open a collection from member files, checking the SPEC §8 rules.
    pub fn from_members(paths: &[PathBuf], grids: Arc<Grids>) -> Result<Collection> {
        Collection::from_members_with(paths, grids, ReadOptions::default())
    }

    /// `from_members`, reading members with `opts`.
    pub fn from_members_with(paths: &[PathBuf], grids: Arc<Grids>, opts: ReadOptions) -> Result<Collection> {
        if paths.is_empty() {
            return Err(value_err("a collection needs at least one member"));
        }
        let mut grid: Option<Arc<Grid>> = None;
        let mut arrays: Vec<CollectionArray> = Vec::new();
        let mut parts: BTreeMap<String, Vec<(usize, Table)>> = BTreeMap::new();
        let mut files = Vec::new();
        for (mi, p) in paths.iter().enumerate() {
            let f = opts.open(p, &grids)?;
            if matches!(*f.grid, Grid::Subset(_)) {
                return Err(coll_err(format!("{}: a file on a cell subset cannot be a collection member", p.display())));
            }
            match &grid {
                None => grid = Some(f.grid.clone()),
                Some(g) if g.fingerprint() != f.grid.fingerprint() => {
                    return Err(coll_err(format!("{}: grid fingerprint differs from the first member", p.display())));
                }
                _ => {}
            }
            for a in &f.arrays {
                let mut cat = a.catalog()?;
                if cat.columns.is_empty() {
                    cat = Table {
                        rows: a.n_entries,
                        columns: vec![Column::new(
                            "entry",
                            ColType::Prim(DType::Int64),
                            Values::Prim(Data::Int64((0..a.n_entries as i64).collect())),
                        )],
                    };
                }
                let sig = signature(a, &cat);
                let ca = match arrays.iter_mut().find(|c| c.name == a.name) {
                    Some(ca) => {
                        if !same_signature(&ca.signature, &sig) {
                            return Err(coll_err(format!("{}: array {:?} differs ({sig} != {})", p.display(), a.name, ca.signature)));
                        }
                        ca
                    }
                    None => {
                        arrays.push(CollectionArray {
                            name: a.name.clone(),
                            axes: a.axes.clone(),
                            catalog: Table::default(),
                            dtype: a.dtype,
                            fill_value: a.fill_value,
                            levels: a.levels,
                            overview: a.overview_method.clone(),
                            attrs: Value::Null,
                            member: vec![],
                            local: vec![],
                            signature: sig,
                        });
                        arrays.last_mut().unwrap()
                    }
                };
                ca.levels = ca.levels.min(a.levels);
                ca.attrs = a.attrs.clone();
                if ca.overview != a.overview_method {
                    ca.overview = None;
                }
                for (j, x) in a.axes.iter().enumerate() {
                    let cur = &ca.axes[j];
                    let (short, long) = if x.len() > cur.len() { (cur, x) } else { (x, cur) };
                    if !is_prefix(&short.values, &long.values) || (!x.sorted && short.len() != long.len()) {
                        return Err(coll_err(format!(
                            "{}: axis {:?} of {:?} is neither equal to nor a prefix of the other members'",
                            p.display(),
                            x.name,
                            a.name
                        )));
                    }
                    if x.len() > cur.len() {
                        ca.axes[j] = x.clone();
                    }
                }
                ca.member.extend(std::iter::repeat_n(mi, cat.rows));
                ca.local.extend(0..cat.rows);
                parts.entry(a.name.clone()).or_default().push((mi, cat));
            }
            files.push(Arc::new(f));
        }
        for ca in &mut arrays {
            let tables: Vec<Table> = parts.remove(&ca.name).unwrap_or_default().into_iter().map(|(_, t)| t).collect();
            ca.catalog = Table::concat(&tables)?;
        }
        let identity = match files.as_slice() {
            [f] => json!({"uuid": f.identity().uuid, "generation": f.identity().generation}),
            fs => Value::Array(fs.iter().map(|f| json!({"uuid": f.identity().uuid, "generation": f.identity().generation})).collect()),
        };
        let members = paths
            .iter()
            .zip(files)
            .map(|(p, f)| Member {
                path: p.clone(),
                footer: None,
                identity: (None, None),
                entries: BTreeMap::new(),
                file: Mutex::new(Some(f)),
            })
            .collect();
        let grid = grid.unwrap();
        grids.add(&grid);
        Ok(Collection { grid, arrays, members, from_index: false, grids, opts, identity })
    }

    /// The index's `uuid` and `generation`; for a collection opened from members, each
    /// member's (one object for a single file).
    pub fn identity(&self) -> &Value {
        &self.identity
    }

    pub fn array(&self, name: &str) -> Option<&CollectionArray> {
        self.arrays.iter().find(|a| a.name == name)
    }

    pub fn member_paths(&self) -> Vec<&Path> {
        self.members.iter().map(|m| m.path.as_path()).collect()
    }

    /// Members opened so far, and their I/O counters summed (the index's not included).
    pub fn io_stats(&self) -> (usize, IoStats) {
        let mut st = IoStats::default();
        let mut n = 0;
        for m in &self.members {
            if let Some(f) = m.file.lock().unwrap().as_ref() {
                st += f.source().stats();
                n += 1;
            }
        }
        (n, st)
    }

    /// Open member `mi`; with an index, check it still agrees with what the index recorded.
    fn member_file(&self, mi: usize) -> Result<Arc<File>> {
        let m = &self.members[mi];
        let mut slot = m.file.lock().unwrap();
        if let Some(f) = slot.as_ref() {
            return Ok(f.clone());
        }
        let f = self.opts.open(&m.path, &self.grids)?;
        if matches!(*f.grid, Grid::Subset(_)) {
            return Err(coll_err(format!("{}: a file on a cell subset cannot be a collection member", m.path.display())));
        }
        if self.from_index {
            let h = f.header()?;
            let id = f.identity();
            // another uuid: the path holds another file (SPEC §8.2)
            if m.identity.0.as_deref().is_some_and(|u| u != id.uuid) {
                return Err(coll_err(format!("{}: another file than the collection index recorded; rewrite it", m.path.display())));
            }
            let moved =
                Some((h.footer_offset, h.footer_length, h.footer_crc)) != m.footer || m.identity.1.is_some_and(|g| g != id.generation);
            if moved {
                // appended to or compacted since: still usable if nothing indexed changed
                if f.grid.fingerprint() != self.grid.fingerprint() {
                    return Err(coll_err(format!("{}: grid changed since the collection index was written", m.path.display())));
                }
                for (name, &n) in &m.entries {
                    let ok = match (f.array(name), self.array(name)) {
                        (Some(a), Some(ca)) => {
                            a.n_entries == n && a.axes.iter().zip(&ca.axes).all(|(x, y)| is_prefix(&x.values, &y.values))
                        }
                        _ => false,
                    };
                    if !ok {
                        return Err(coll_err(format!(
                            "{}: entries or axes changed since the collection index was written; rewrite it",
                            m.path.display()
                        )));
                    }
                }
            }
        }
        let f = Arc::new(f);
        *slot = Some(f.clone());
        Ok(f)
    }

    /// How the overviews of array `name` are rounded, in the member of its first entry.
    pub fn overview_decimals(&self, name: &str) -> Result<Decimals> {
        let Some(&m) = self.array(name).and_then(|a| a.member.first()) else { return Ok(Decimals::Auto) };
        Ok(self.member_file(m)?.array(name).map_or(Decimals::Auto, |a| a.overview_decimals()))
    }

    /// Read the cross product of positions `idx` (entries, named axes, spatial) of array
    /// `name` at `level`. Positions past the end of a member's shorter axis read as fill.
    pub fn read_positions(&self, name: &str, idx: &[Vec<usize>], level: usize) -> Result<NdArray> {
        let ca = self.array(name).ok_or_else(|| value_err(format!("no array {name:?}")))?;
        if level > ca.levels {
            return Err(value_err(format!("array {name:?} has {} overview levels in every member", ca.levels)));
        }
        let k = ca.axes.len();
        let shape = ca.shape(&self.grid, level);
        if idx.len() != shape.len() {
            return Err(value_err(format!("{} position lists for {} dimensions", idx.len(), shape.len())));
        }
        for (ax, pos) in idx.iter().enumerate() {
            if let Some(&p) = pos.iter().find(|&&p| p >= shape[ax]) {
                return Err(value_err(format!("position {p} out of range for dimension {ax} of length {}", shape[ax])));
            }
        }
        let out_shape: Vec<usize> = idx.iter().map(Vec::len).collect();
        let mut out = NdArray::full(ca.dtype, &out_shape, ca.fill_value);
        if out.is_empty() {
            return Ok(out);
        }
        let mut by_member: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (j, &e) in idx[0].iter().enumerate() {
            by_member.entry(ca.member[e]).or_default().push(j);
        }
        crate::pool::each(by_member, |(mi, rows)| {
            let f = self.member_file(mi)?;
            let a = f.array(name).ok_or_else(|| coll_err(format!("{}: no array {name:?}", self.members[mi].path.display())))?;
            let mut sel = vec![rows.iter().map(|&j| ca.local[idx[0][j]]).collect::<Vec<_>>()];
            let mut dest = vec![Some(rows.clone())];
            for (ax, pos) in idx[1..=k].iter().enumerate() {
                let n = a.axes[ax].len();
                let keep: Vec<usize> = (0..pos.len()).filter(|&j| pos[j] < n).collect();
                sel.push(keep.iter().map(|&j| pos[j]).collect());
                dest.push(Some(keep));
            }
            for pos in &idx[1 + k..] {
                sel.push(pos.clone());
                dest.push(None);
            }
            a.gather(&sel, level, &mut out, &dest)
        })?;
        Ok(out)
    }

    /// Read a whole level of array `name`.
    pub fn read(&self, name: &str, level: usize) -> Result<NdArray> {
        let ca = self.array(name).ok_or_else(|| value_err(format!("no array {name:?}")))?;
        let idx: Vec<Vec<usize>> = ca.shape(&self.grid, level).iter().map(|&n| (0..n).collect()).collect();
        self.read_positions(name, &idx, level)
    }

    /// Read entries `entries` (all axis and spatial positions) of array `name` at `level`.
    pub fn read_entries(&self, name: &str, entries: &[usize], level: usize) -> Result<NdArray> {
        let ca = self.array(name).ok_or_else(|| value_err(format!("no array {name:?}")))?;
        let mut idx: Vec<Vec<usize>> = ca.shape(&self.grid, level).iter().map(|&n| (0..n).collect()).collect();
        idx[0] = entries.to_vec();
        self.read_positions(name, &idx, level)
    }
}

/// `p` made absolute, with `.` and `..` components resolved lexically (Python's
/// `os.path.abspath`).
fn abspath(p: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for c in std::path::absolute(p)?.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

/// `path` relative to the directory `base` (both absolute and normalized), with `/` separators.
fn relpath(path: &Path, base: &Path) -> String {
    let (p, b): (Vec<_>, Vec<_>) = (path.components().collect(), base.components().collect());
    let common = p.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<String> = vec!["..".into(); b.len() - common];
    parts.extend(p[common..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    if parts.is_empty() { ".".into() } else { parts.join("/") }
}

/// Write a collection index (SPEC §8) at `path` for the member files `members`: a small Gulfo
/// file without arrays of its own. Its manifest lists the members (paths relative to the
/// index, footer pointers, entry counts) and, per array, the signature, axes and overview
/// levels; BLOBs hold the axis values and the union catalog (with `__member` and `__entry`
/// columns). The grid is referenced by fingerprint. `attrs` become the index's manifest
/// attrs; with `None`, the attrs that all members share (SPEC §8.2, [`shared_attrs`]).
/// Returns the manifest.
pub fn write_index(path: impl AsRef<Path>, members: &[PathBuf], grids: Arc<Grids>, attrs: Option<Value>) -> Result<Value> {
    let coll = Collection::from_members(members, grids)?;
    let path = path.as_ref();
    let abs = abspath(path)?;
    let base = abs.parent().unwrap_or(Path::new("/"));
    let w = Writer::create(path, false)?;
    let gdef = json!({"fingerprint": coll.grid.fingerprint()});
    w.write_record(b"GRID", &dumps(&gdef))?;
    let mut mem = Vec::new();
    let mut member_attrs = Vec::new();
    for (mi, m) in coll.members.iter().enumerate() {
        let f = coll.member_file(mi)?;
        member_attrs.push(f.attrs().clone());
        let h = f.header()?;
        let entries: Map<String, Value> = f.arrays.iter().map(|a| (a.name.clone(), json!(a.n_entries))).collect();
        let rel = relpath(&abspath(&m.path)?, base);
        if rel.split('/').next() == Some("..") {
            return Err(value_err(format!(
                "member {} is outside the index's directory, so readers wouldn't follow its path (SPEC §6.3)",
                m.path.display()
            )));
        }
        mem.push(json!({
            "path": rel,
            "footer": {"offset": h.footer_offset, "length": h.footer_length, "crc": h.footer_crc},
            "uuid": f.identity().uuid,
            "generation": f.identity().generation,
            "entries": entries,
        }));
    }
    w.begin_open_block(); // axis values and catalogs are read on open (SPEC §2.4)
    let mut arrays = Map::new();
    for ca in &coll.arrays {
        let mut cat = ca.catalog.clone();
        let member = ca.member.iter().map(|&m| m as i32).collect();
        cat.columns.push(Column::new("__member", ColType::Prim(DType::Int32), Values::Prim(Data::Int32(member))));
        let local = ca.local.iter().map(|&e| e as i64).collect();
        cat.columns.push(Column::new("__entry", ColType::Prim(DType::Int64), Values::Prim(Data::Int64(local))));
        let mut axes = Vec::new();
        for a in &ca.axes {
            let r = w.write_record(b"BLOB", &a.bytes(&w)?)?;
            let mut x = json!({"name": a.name, "sorted": a.sorted, "values": r.to_json()});
            if !a.attrs.is_empty() {
                x["attrs"] = Value::Object(a.attrs.clone());
            }
            axes.push(x);
        }
        let catalog = w.write_record(b"BLOB", &table::encode_for(&w, &cat, None)?)?;
        arrays.insert(
            ca.name.clone(),
            json!({"signature": ca.signature, "levels": ca.levels, "overview": ca.overview, "axes": axes, "catalog": catalog.to_json(),
                   "attrs": ca.attrs}),
        );
    }
    let mut manifest = json!({
        "format": "gulfo", "version": [VERSION.0, VERSION.1], "grid": gdef, "arrays": {},
        INDEX_KEY: {"members": mem, "arrays": arrays},
        "attrs": attrs.unwrap_or_else(|| shared_attrs(&member_attrs)),
    });
    crate::file::Identity::new().stamp(&mut manifest, crate::file::SOFTWARE);
    w.commit(&manifest)?;
    Ok(manifest)
}

/// The attrs that every value in `attrs` shares (SPEC §8.2): keys whose values are equal in
/// all of them, recursing into values that are objects in all of them. Keys left with an
/// empty object are dropped. Non-object inputs share nothing.
pub fn shared_attrs(attrs: &[Value]) -> Value {
    fn common(objs: &[&Map<String, Value>]) -> Map<String, Value> {
        let mut out = Map::new();
        let Some((first, rest)) = objs.split_first() else { return out };
        for (k, v) in first.iter() {
            let vals: Option<Vec<&Value>> = rest.iter().map(|o| o.get(k)).collect();
            let Some(vals) = vals else { continue };
            if vals.iter().all(|x| *x == v) && !v.is_object() {
                out.insert(k.clone(), v.clone());
            } else if let Some(o) = v.as_object() {
                let subs: Option<Vec<&Map<String, Value>>> = std::iter::once(Some(o)).chain(vals.iter().map(|x| x.as_object())).collect();
                if let Some(subs) = subs {
                    let c = common(&subs);
                    if !c.is_empty() {
                        out.insert(k.clone(), Value::Object(c));
                    }
                }
            }
        }
        out
    }
    let objs: Option<Vec<&Map<String, Value>>> = attrs.iter().map(Value::as_object).collect();
    Value::Object(objs.map(|o| common(&o)).unwrap_or_default())
}

impl CollectionArray {
    /// The fill value, or None when the members have none.
    pub fn fill(&self) -> Option<Scalar> {
        (!self.signature["fill_value"].is_null()).then_some(self.fill_value)
    }

    pub fn n_entries(&self) -> usize {
        self.member.len()
    }

    pub fn shape(&self, grid: &Grid, level: usize) -> Vec<usize> {
        let mut s = vec![self.n_entries()];
        s.extend(self.axes.iter().map(Axis::len));
        s.extend(grid.spatial_shape(level));
        s
    }
}
