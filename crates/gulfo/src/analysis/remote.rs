//! Datasets a Gulfo server holds, read through its API (SERVER.md §4): the schemas come once,
//! then each read brings just the values it selects. The server side's dataset descriptions
//! (`encode_info`) are here too, so both ends share one definition.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::array::Axis;
use crate::data::{Data, NdArray, Scalar};
use crate::error::{Result, format_err, value_err};
use crate::file::{GridSource, GridTarget, Grids};
use crate::grid::Grid;
use crate::protocol::{self, ApiError, Blobs, Client, Encoding, MAX_URL, query};
use crate::remote::Request;
use crate::table::{self, Column, Table};

use super::levels::Prefer;
use super::plan::{Dataset, Schema};

/// Which dataset of a server: a library id, a path under the server's root, or an analysis
/// as `POST analyses` takes it (`{"id", "params"}` or `{"doc", "format", "params"}`).
#[derive(Clone, Debug)]
pub enum Source {
    Id(String),
    Path(String),
    Analysis(Value),
}

/// A dataset's id on a server: its source, with the handle of an analysis.
struct Conn {
    client: Arc<Client>,
    source: Source,
    handle: Mutex<Option<String>>,
}

fn param_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}

impl Conn {
    /// The analysis's handle, posting it again if `fresh` (the server dropped it).
    fn target(&self, fresh: bool) -> Result<Map<String, Value>> {
        let mut m = Map::new();
        match &self.source {
            Source::Id(id) => _ = m.insert("id".into(), id.clone().into()),
            Source::Path(p) => _ = m.insert("path".into(), p.clone().into()),
            Source::Analysis(req) => {
                let mut h = self.handle.lock().unwrap_or_else(|e| e.into_inner());
                if fresh || h.is_none() {
                    let r = self.client.post_json("analyses", req)?;
                    let handle = r.get("handle").and_then(Value::as_str).ok_or_else(|| format_err("server: no analysis handle"))?;
                    *h = Some(handle.to_string());
                }
                m.insert("analysis".into(), h.clone().unwrap_or_default().into());
            }
        }
        Ok(m)
    }

    /// A request to `endpoint` with the target and `params`: GET, or POST when the URL would
    /// be too long.
    fn request(&self, endpoint: &str, target: &Map<String, Value>, params: &Map<String, Value>) -> Request {
        let all: Vec<(String, String)> = target.iter().chain(params).map(|(k, v)| (k.clone(), param_str(v))).collect();
        let pairs: Vec<(&str, &str)> = all.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let url = self.client.url(&format!("{endpoint}?{}", query(&pairs)));
        if url.len() <= MAX_URL {
            return Request::get(url, None);
        }
        let mut body = target.clone();
        body.extend(params.iter().map(|(k, v)| (k.clone(), v.clone())));
        Request::post(self.client.url(endpoint), serde_json::to_vec(&Value::Object(body)).expect("JSON"))
    }

    /// Send one request per `params` to `endpoint`, in one batch; an analysis the server has
    /// dropped is posted again and the batch retried.
    fn call(&self, endpoint: &str, params: &[Map<String, Value>]) -> Result<Vec<Vec<u8>>> {
        let mut fresh = false;
        loop {
            let target = self.target(fresh)?;
            let reqs = params.iter().map(|p| self.request(endpoint, &target, p)).collect();
            let out = self.client.send(reqs)?;
            let gone = |r: &Result<Vec<u8>, ApiError>| matches!(r, Err(e) if e.kind == "handle");
            if !fresh && matches!(self.source, Source::Analysis(_)) && out.iter().any(gone) {
                fresh = true;
                continue;
            }
            let url = self.client.url(endpoint);
            return out.into_iter().map(|r| r.map_err(|e| e.into_error(&url))).collect();
        }
    }
}

/// Exactness of an array's reads per level, as the server reports it.
struct RemoteArray {
    schema: Schema,
    name: String,
    exact: Vec<bool>,
    speed: Vec<bool>,
}

/// An array's coverage rows, if it has them.
type Coverage = Option<Arc<Vec<Vec<i64>>>>;

/// A dataset on a Gulfo server.
pub struct RemoteDataset {
    conn: Conn,
    /// What it is on the server: `file`, `collection` or `analysis`.
    pub kind: String,
    pub title: Option<String>,
    attrs: Value,
    identity: Value,
    grid: Arc<Grid>,
    arrays: Vec<RemoteArray>,
    coverage: Mutex<HashMap<String, Coverage>>,
    reads: Mutex<Reads>,
}

/// A read kept for repeating it, or as the base of a difference.
struct Kept {
    name: String,
    level: usize,
    prefer: Option<Prefer>,
    idx: Vec<Vec<usize>>,
    value: Arc<NdArray>,
    /// When it was read (None where there is no clock: wasm32).
    at: Option<Instant>,
}

/// How long a kept read is given again without asking the server; after that, the read is
/// sent with the kept one as its base, and the answer is a near-empty difference while the
/// files are unchanged.
const FRESH: Duration = Duration::from_secs(30);

fn now() -> Option<Instant> {
    (!cfg!(target_family = "wasm")).then(Instant::now)
}

/// The base of a read: the dimension it differs in, its positions there, its values, and the
/// revision of the files they came from.
type Base<V = Arc<NdArray>> = (usize, Vec<usize>, V, Option<String>);

/// A read sent whose answer hasn't been used yet, with the base it was sent with. In a
/// browser a read runs again once its responses are there, and has to ask for the same.
struct Asked {
    name: String,
    level: usize,
    prefer: Option<Prefer>,
    idx: Vec<Vec<usize>>,
    base: Option<Base<Weak<NdArray>>>,
}

/// The most reads remembered as sent: those given up are never answered.
const MAX_ASKED: usize = 256;

/// Recent reads, least recently used first, within a byte budget, all of one revision of
/// the server's files.
struct Reads {
    kept: VecDeque<Kept>,
    bytes: usize,
    cap: usize,
    revision: Option<String>,
    asked: VecDeque<Asked>,
}

impl Reads {
    fn size(a: &NdArray) -> usize {
        a.len() * a.dtype().size()
    }

    /// A kept read of `idx`, if it is fresh.
    fn get(&mut self, name: &str, level: usize, prefer: Option<Prefer>, idx: &[Vec<usize>]) -> Option<Arc<NdArray>> {
        let fresh = |k: &Kept| k.at.is_none_or(|t| t.elapsed() < FRESH);
        let i = self.kept.iter().position(|k| k.name == name && k.level == level && k.prefer == prefer && k.idx == idx && fresh(k))?;
        let k = self.kept.remove(i)?;
        let v = k.value.clone();
        self.kept.push_back(k);
        Some(v)
    }

    /// The base to send a read of `idx` with: the one it was sent with before, if it is
    /// still waiting for its answer, or else the most recent read of the same array, cells
    /// included, that differs in one other dimension at most, with as many positions there.
    fn base(&mut self, name: &str, level: usize, prefer: Option<Prefer>, idx: &[Vec<usize>], spatial: usize) -> Option<Base> {
        if let Some(i) = self.asked(name, level, prefer, idx) {
            match &self.asked[i].base {
                None => return None,
                Some((d, positions, value, revision)) => {
                    if let Some(v) = value.upgrade() {
                        return Some((*d, positions.clone(), v, revision.clone()));
                    }
                }
            }
            self.asked.remove(i);
        }
        let cells = idx.len().saturating_sub(spatial);
        let same = |k: &&Kept| k.name == name && k.level == level && k.prefer == prefer && k.idx.len() == idx.len();
        let base = self.kept.iter().rev().filter(same).find_map(|k| {
            let differ: Vec<usize> = (0..idx.len()).filter(|&d| k.idx[d] != idx[d]).collect();
            let d = match differ[..] {
                [] => 0,
                // other cells have little in common with these
                [d] if d < cells && k.idx[d].len() == idx[d].len() => d,
                _ => return None,
            };
            Some((d, k.idx[d].clone(), k.value.clone(), self.revision.clone()))
        });
        if self.asked.len() == MAX_ASKED {
            self.asked.pop_front();
        }
        let sent = base.as_ref().map(|(d, p, v, r)| (*d, p.clone(), Arc::downgrade(v), r.clone()));
        self.asked.push_back(Asked { name: name.to_string(), level, prefer, idx: idx.to_vec(), base: sent });
        base
    }

    fn asked(&self, name: &str, level: usize, prefer: Option<Prefer>, idx: &[Vec<usize>]) -> Option<usize> {
        self.asked.iter().position(|a| a.name == name && a.level == level && a.prefer == prefer && a.idx == idx)
    }

    /// Note the revision of the files an answer came from: kept reads of another are
    /// dropped. True if it changed.
    fn revision(&mut self, r: Option<&str>) -> bool {
        let Some(r) = r else { return false };
        if self.revision.as_deref() == Some(r) {
            return false;
        }
        let changed = self.revision.is_some();
        self.revision = Some(r.to_string());
        self.kept.clear();
        self.bytes = 0;
        changed
    }

    fn put(&mut self, k: Kept) {
        if let Some(i) = self.asked(&k.name, k.level, k.prefer, &k.idx) {
            self.asked.remove(i);
        }
        // an exact repeat replaces the read it repeats
        if let Some(i) = self.kept.iter().position(|o| o.name == k.name && o.level == k.level && o.prefer == k.prefer && o.idx == k.idx) {
            let old = self.kept.remove(i).expect("present");
            self.bytes -= Reads::size(&old.value);
        }
        let n = Reads::size(&k.value);
        if n > self.cap / 4 {
            return;
        }
        self.bytes += n;
        self.kept.push_back(k);
        while self.bytes > self.cap {
            match self.kept.pop_front() {
                Some(old) => self.bytes -= Reads::size(&old.value),
                None => break,
            }
        }
    }
}

impl RemoteDataset {
    /// Open the dataset `source` of the server `client` talks to, reading its description
    /// and finding its grids in `grids` (else asking the server, and keeping them there).
    pub fn open(client: Arc<Client>, source: Source, grids: &Arc<Grids>) -> Result<RemoteDataset> {
        let conn_cache = client.http().cache as usize;
        let conn = Conn { client, source, handle: Mutex::new(None) };
        let b = conn.call("dataset", &[Map::new()])?.pop().unwrap();
        let (h, payload) = protocol::read_bundle(&b)?;
        let mut cache: HashMap<String, Arc<Grid>> = HashMap::new();
        let mut grid = |g: &Value| -> Result<Arc<Grid>> {
            let fp = g.get("fingerprint").and_then(Value::as_str).ok_or_else(|| format_err("server: grid without fingerprint"))?;
            let full = match cache.get(fp) {
                Some(x) => x.clone(),
                None => {
                    let x = if grids.cached().iter().any(|c| c == fp) {
                        grids.resolve(fp)?
                    } else {
                        // a grid file, read with range requests as it is used, like any remote grid
                        let url = conn.client.url(&format!("grid?{}", query(&[("fingerprint", fp)])));
                        let map = HashMap::from([(fp.to_string(), GridTarget::Path(url.into()))]);
                        let x = Grids::new(vec![GridSource::Map(map)]).with_http(conn.client.http().clone()).resolve(fp)?;
                        grids.add(&x);
                        x
                    };
                    cache.insert(fp.to_string(), x.clone());
                    x
                }
            };
            match g.get("subset") {
                Some(r) => {
                    let idx = protocol::read_array(payload, r)?;
                    let Data::UInt64(v) = idx.data else { return Err(format_err("server: subset indexes must be uint64")) };
                    Ok(Arc::new(Grid::subset(full, v.into_iter().map(|i| i as usize).collect())?))
                }
                None => Ok(full),
            }
        };
        let ds_grid = grid(&h["grid"])?;
        let mut arrays = Vec::new();
        for a in h.get("arrays").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
            arrays.push(decode_array(a, payload, &mut grid)?);
        }
        let s = |k: &str| h.get(k).and_then(Value::as_str).map(String::from);
        Ok(RemoteDataset {
            kind: s("kind").unwrap_or_else(|| "file".into()),
            title: s("title"),
            attrs: h.get("attrs").cloned().unwrap_or_else(|| json!({})),
            identity: h.get("identity").cloned().unwrap_or(Value::Null),
            grid: ds_grid,
            arrays,
            conn,
            coverage: Mutex::new(HashMap::new()),
            reads: Mutex::new(Reads { kept: VecDeque::new(), bytes: 0, cap: conn_cache, revision: None, asked: VecDeque::new() }),
        })
    }

    pub fn client(&self) -> &Arc<Client> {
        &self.conn.client
    }

    pub fn source(&self) -> &Source {
        &self.conn.source
    }

    fn array(&self, name: &str) -> Result<&RemoteArray> {
        self.arrays.iter().find(|a| a.name == name).ok_or_else(|| value_err(format!("no array {name:?}")))
    }

    /// Whether reads of `name` at `level` with `prefer` give exact values (analyses can
    /// give others; ANALYSIS §10).
    pub fn is_exact(&self, name: &str, level: usize, prefer: Prefer) -> Result<bool> {
        let a = self.array(name)?;
        let t = if prefer == Prefer::Speed { &a.speed } else { &a.exact };
        Ok(level == 0 || t.get(level).copied().unwrap_or(true))
    }

    /// The coverage rows of a file's array (None for other datasets), read once.
    pub fn coverage(&self, name: &str) -> Result<Coverage> {
        self.array(name)?;
        if let Some(c) = self.coverage.lock().unwrap_or_else(|e| e.into_inner()).get(name) {
            return Ok(c.clone());
        }
        let mut p = Map::new();
        p.insert("array".into(), name.into());
        let b = self.conn.call("coverage", &[p])?.pop().unwrap();
        let (h, payload) = protocol::read_bundle(&b)?;
        let c = match h.get("coverage").filter(|c| !c.is_null()) {
            None => None,
            Some(r) => {
                let a = protocol::read_array(payload, r)?;
                let Data::Int64(v) = a.data else { return Err(format_err("server: coverage must be int64")) };
                let k = a.shape.get(1).copied().unwrap_or(0);
                Some(Arc::new(if k == 0 { vec![vec![]; a.shape[0]] } else { v.chunks(k).map(<[i64]>::to_vec).collect() }))
            }
        };
        self.coverage.lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_string(), c.clone());
        Ok(c)
    }

    /// Read the cross product of per-dimension positions at `level`; `prefer` applies to
    /// analyses (None: `Dataset::read`'s exact values). Reads selecting more elements than
    /// the server allows are split, and the parts sent together.
    pub fn read_with(&self, name: &str, idx: &[Vec<usize>], level: usize, prefer: Option<Prefer>) -> Result<NdArray> {
        let a = self.array(name)?;
        let dtype = a.schema.dtype;
        let shape: Vec<usize> = idx.iter().map(Vec::len).collect();
        if shape.iter().product::<usize>() == 0 {
            return NdArray::new(shape, Data::from_le_bytes(dtype, &[])?);
        }
        // a repeated read, or one a step away from a kept read: the server sends the
        // difference from it when that is smaller
        let (hit, base) = {
            let mut r = self.reads.lock().unwrap_or_else(|e| e.into_inner());
            match r.get(name, level, prefer, idx) {
                Some(v) => (Some(v), None),
                None => (None, r.base(name, level, prefer, idx, a.schema.grid.spatial_dims().len())),
            }
        };
        if let Some(v) = hit {
            return Ok((*v).clone());
        }
        let plan = split(idx.to_vec(), vec![0; idx.len()], self.conn.client.max_elements());
        let mut leaves = Vec::new();
        plan.leaves(&mut leaves);
        let params: Vec<Map<String, Value>> = leaves
            .iter()
            .map(|(l, offs)| {
                let mut p = Map::new();
                p.insert("array".into(), name.into());
                p.insert("level".into(), level.into());
                p.insert("enc".into(), Encoding::Pco.name().into());
                if let Some(pr) = prefer {
                    p.insert("prefer".into(), if pr == Prefer::Speed { "speed" } else { "exact" }.into());
                }
                p.insert("idx".into(), protocol::format_positions(l).into());
                if let Some((d, positions, _, rev)) = &base {
                    let mut b = (*l).clone();
                    b[*d] = positions[offs[*d]..offs[*d] + l[*d].len()].to_vec();
                    p.insert("base".into(), protocol::format_positions(&b).into());
                    // the files the base came from: the server ignores the base if they changed
                    if let Some(r) = rev {
                        p.insert("rev".into(), r.clone().into());
                    }
                }
                p
            })
            .collect();
        let mut parts = Vec::with_capacity(leaves.len());
        let mut revision = None;
        for (b, (l, offs)) in self.conn.call("read", &params)?.into_iter().zip(&leaves) {
            let (mut arr, h) = protocol::read_array_frame(&b)?;
            if let Some(r) = h.get("revision").and_then(Value::as_str) {
                revision = Some(r.to_string());
            }
            let want: Vec<usize> = l.iter().map(Vec::len).collect();
            if h.get("delta").and_then(Value::as_bool) == Some(true) {
                let Some((_, _, bv, _)) = &base else { return Err(format_err("server: a difference for a read without a base")) };
                let b = slice_box(bv, offs, &want)?;
                arr = NdArray::new(arr.shape.clone(), protocol::undelta(&b.data, &arr.data)?)?;
            }
            if arr.shape != want || arr.dtype() != dtype {
                return Err(format_err(format!("server: read gave {:?} {}, not {want:?} {}", arr.shape, arr.dtype().name(), dtype.name())));
            }
            parts.push(arr);
        }
        let mut it = parts.into_iter();
        let out = plan.assemble(&mut it)?;
        let kept = Kept { name: name.to_string(), level, prefer, idx: idx.to_vec(), value: Arc::new(out.clone()), at: now() };
        let mut r = self.reads.lock().unwrap_or_else(|e| e.into_inner());
        // the files changed: what was kept of them, coverage included, is out of date
        if r.revision(revision.as_deref()) {
            self.coverage.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        r.put(kept);
        Ok(out)
    }
}

/// The box of `a` starting at `offs` with shape `lens`.
fn slice_box(a: &NdArray, offs: &[usize], lens: &[usize]) -> Result<NdArray> {
    if offs.iter().all(|&o| o == 0) && lens == a.shape.as_slice() {
        return Ok(a.clone());
    }
    let size = a.dtype().size();
    let bytes = a.data.le_bytes();
    let nd = a.shape.len();
    // strides in bytes
    let mut stride = vec![size; nd];
    for d in (0..nd.saturating_sub(1)).rev() {
        stride[d] = stride[d + 1] * a.shape[d + 1];
    }
    let run = lens.last().copied().unwrap_or(1) * size;
    let mut out = Vec::with_capacity(lens.iter().product::<usize>() * size);
    let outer: usize = lens[..nd.saturating_sub(1)].iter().product();
    let mut pos = vec![0usize; nd.saturating_sub(1)];
    for _ in 0..outer {
        let mut at = offs.last().copied().unwrap_or(0) * size;
        for d in 0..pos.len() {
            at += (offs[d] + pos[d]) * stride[d];
        }
        out.extend_from_slice(&bytes[at..at + run]);
        for d in (0..pos.len()).rev() {
            pos[d] += 1;
            if pos[d] < lens[d] {
                break;
            }
            pos[d] = 0;
        }
    }
    NdArray::new(lens.to_vec(), Data::from_le_bytes(a.dtype(), &out)?)
}

/// How a read is split into reads of at most `max` elements: whole, or along a dimension.
/// A leaf keeps where its positions start in each dimension of the whole read.
enum Piece {
    Leaf(Vec<Vec<usize>>, Vec<usize>),
    Split(usize, Vec<Piece>),
}

fn split(idx: Vec<Vec<usize>>, offs: Vec<usize>, max: usize) -> Piece {
    let n: usize = idx.iter().map(Vec::len).product();
    let Some(d) = idx.iter().position(|p| p.len() > 1).filter(|_| n > max) else { return Piece::Leaf(idx, offs) };
    let rest = n / idx[d].len();
    let step = (max / rest).max(1);
    let parts = idx[d]
        .chunks(step)
        .enumerate()
        .map(|(i, c)| {
            let mut sub = idx.clone();
            sub[d] = c.to_vec();
            let mut o = offs.clone();
            o[d] += i * step;
            split(sub, o, max)
        })
        .collect();
    Piece::Split(d, parts)
}

impl Piece {
    fn leaves<'a>(&'a self, out: &mut Vec<(&'a Vec<Vec<usize>>, &'a Vec<usize>)>) {
        match self {
            Piece::Leaf(l, o) => out.push((l, o)),
            Piece::Split(_, ps) => ps.iter().for_each(|p| p.leaves(out)),
        }
    }

    fn assemble(&self, it: &mut impl Iterator<Item = NdArray>) -> Result<NdArray> {
        match self {
            Piece::Leaf(..) => it.next().ok_or_else(|| format_err("missing read part")),
            Piece::Split(d, ps) => {
                let parts: Vec<NdArray> = ps.iter().map(|p| p.assemble(it)).collect::<Result<_>>()?;
                concat(&parts, *d)
            }
        }
    }
}

/// Arrays of one dtype joined along dimension `d`.
fn concat(parts: &[NdArray], d: usize) -> Result<NdArray> {
    let dtype = parts[0].dtype();
    let mut shape = parts[0].shape.clone();
    shape[d] = parts.iter().map(|p| p.shape[d]).sum();
    let outer: usize = shape[..d].iter().product();
    let bytes: Vec<std::borrow::Cow<'_, [u8]>> = parts.iter().map(|p| p.data.le_bytes()).collect();
    let inner: Vec<usize> = parts.iter().map(|p| p.shape[d..].iter().product::<usize>() * dtype.size()).collect();
    let mut out = Vec::with_capacity(bytes.iter().map(|b| b.len()).sum());
    for o in 0..outer {
        for (b, &n) in bytes.iter().zip(&inner) {
            out.extend_from_slice(&b[o * n..(o + 1) * n]);
        }
    }
    NdArray::new(shape, Data::from_le_bytes(dtype, &out)?)
}

impl Dataset for RemoteDataset {
    fn grid(&self) -> Arc<Grid> {
        self.grid.clone()
    }

    fn array_names(&self) -> Vec<String> {
        self.arrays.iter().map(|a| a.name.clone()).collect()
    }

    fn schema(&self, array: &str) -> Result<Schema> {
        Ok(self.array(array)?.schema.clone())
    }

    fn read(&self, array: &str, idx: &[Vec<usize>], level: usize) -> Result<NdArray> {
        self.read_with(array, idx, level, None)
    }

    fn attrs(&self) -> Value {
        self.attrs.clone()
    }

    fn identity(&self) -> Value {
        self.identity.clone()
    }
}

// ---------------------------------------------------------------------------------------
// dataset descriptions (SERVER.md §4.3)
// ---------------------------------------------------------------------------------------

fn table_of(columns: Vec<Column>) -> Table {
    Table { rows: columns.first().map_or(0, Column::len), columns }
}

fn grid_ref(g: &Arc<Grid>, blobs: &mut Blobs, seen: &mut Vec<Arc<Grid>>) -> Result<Value> {
    let fp = g.fingerprint().ok_or_else(|| value_err("the grid has no fingerprint"))?;
    let full = match &**g {
        Grid::Subset(s) => &s.grid,
        _ => g,
    };
    if !seen.iter().any(|x| x.fingerprint() == Some(fp)) {
        seen.push(full.clone());
    }
    let mut r = json!({"fingerprint": fp});
    if let Grid::Subset(s) = &**g {
        let idx = NdArray::new(vec![s.indexes.len()], Data::UInt64(s.indexes.iter().map(|&i| i as u64).collect()))?;
        r["subset"] = blobs.push_array(&idx, Encoding::Pco)?;
    }
    Ok(r)
}

/// A dataset's description as a server sends it: `kind` and `title`, its attrs, identity
/// and grid, and each array's schema with whether reads are exact per level and preference
/// (`exact(array, level, prefer)`). The full grids it names are added to `grids`.
pub fn encode_info(
    ds: &dyn Dataset,
    kind: &str,
    title: Option<&str>,
    exact: &dyn Fn(&str, usize, Prefer) -> Result<bool>,
    grids: &mut Vec<Arc<Grid>>,
) -> Result<Vec<u8>> {
    let mut blobs = Blobs::default();
    let mut arrays = Vec::new();
    for name in ds.array_names() {
        let s = ds.schema(&name)?;
        let axes = s
            .axes
            .iter()
            .map(|x| {
                let values = blobs.push(&table::encode(&table_of(vec![x.values.clone()]), None)?);
                let bounds = match &x.bounds {
                    Some((a, b)) => blobs.push(&table::encode(&table_of(vec![a.clone(), b.clone()]), None)?),
                    None => Value::Null,
                };
                Ok(json!({"name": x.name, "sorted": x.sorted, "dtype": x.dtype, "attrs": x.attrs, "extra": x.extra, "values": values, "bounds": bounds}))
            })
            .collect::<Result<Vec<_>>>()?;
        let per = |p: Prefer| (0..=s.levels).map(|l| exact(&name, l, p)).collect::<Result<Vec<bool>>>();
        arrays.push(json!({
            "name": name,
            "grid": grid_ref(&s.grid, &mut blobs, grids)?,
            "dtype": s.dtype.name(),
            "fill": s.fill.map(Scalar::to_json),
            "levels": s.levels,
            "chunks": s.chunks,
            "attrs": s.attrs,
            "overview": s.overview,
            "catalog": blobs.push(&table::encode(&s.catalog, None)?),
            "catalog_rows": s.catalog.rows,
            "axes": axes,
            "exact": {"exact": per(Prefer::Exact)?, "speed": per(Prefer::Speed)?},
        }));
    }
    let h = json!({
        "kind": kind,
        "title": title,
        "attrs": ds.attrs(),
        "identity": ds.identity(),
        "grid": grid_ref(&ds.grid(), &mut blobs, grids)?,
        "arrays": arrays,
    });
    Ok(protocol::write_bundle(&h, &blobs.bytes))
}

fn decode_array(a: &Value, payload: &[u8], grid: &mut dyn FnMut(&Value) -> Result<Arc<Grid>>) -> Result<RemoteArray> {
    let bad = |k: &str| format_err(format!("server: array description without {k}"));
    let s = |k: &str| a.get(k).and_then(Value::as_str).ok_or_else(|| bad(k));
    let u = |k: &str| a.get(k).and_then(Value::as_u64).map(|n| n as usize).ok_or_else(|| bad(k));
    let flags = |k: &str| -> Vec<bool> {
        a.pointer(&format!("/exact/{k}"))
            .and_then(Value::as_array)
            .map(|v| v.iter().map(|x| x.as_bool().unwrap_or(true)).collect())
            .unwrap_or_default()
    };
    let mut catalog = table::decode(protocol::blob(payload, a.get("catalog").ok_or_else(|| bad("catalog"))?)?)?;
    catalog.rows = u("catalog_rows")?;
    let axes = a
        .get("axes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|x| {
            let xs = |k: &str| x.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
            let obj = |k: &str| x.get(k).and_then(Value::as_object).cloned().unwrap_or_default();
            let mut values = table::decode(protocol::blob(payload, &x["values"])?)?.columns;
            let values = values.pop().ok_or_else(|| format_err("server: axis without values"))?;
            let bounds = match x.get("bounds").filter(|b| !b.is_null()) {
                Some(r) => {
                    let mut c = table::decode(protocol::blob(payload, r)?)?.columns;
                    let end = c.pop().ok_or_else(|| format_err("server: bad axis bounds"))?;
                    let start = c.pop().ok_or_else(|| format_err("server: bad axis bounds"))?;
                    Some((start, end))
                }
                None => None,
            };
            Ok(Axis {
                name: xs("name"),
                sorted: x.get("sorted").and_then(Value::as_bool).unwrap_or(false),
                values,
                dtype: xs("dtype"),
                values_ref: None,
                bounds,
                bounds_ref: None,
                attrs: obj("attrs"),
                extra: obj("extra"),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let schema = Schema {
        grid: grid(a.get("grid").ok_or_else(|| bad("grid"))?)?,
        dtype: crate::data::DType::parse(s("dtype")?)?,
        fill: a.get("fill").filter(|f| !f.is_null()).map(Scalar::from_json).transpose()?,
        catalog,
        axes,
        levels: u("levels")?,
        chunks: a
            .get("chunks")
            .and_then(Value::as_array)
            .map(|c| c.iter().filter_map(Value::as_u64).map(|n| n as usize).collect())
            .unwrap_or_default(),
        attrs: a.get("attrs").cloned().unwrap_or_else(|| json!({})),
        overview: a.get("overview").and_then(Value::as_str).map(String::from),
    };
    Ok(RemoteArray { name: s("name")?.to_string(), schema, exact: flags("exact"), speed: flags("speed") })
}

/// Coverage rows as a server sends them: an int64 array of shape `[rows, k]`, or null.
pub fn encode_coverage(rows: Option<&[Vec<i64>]>) -> Result<Vec<u8>> {
    let mut blobs = Blobs::default();
    let c = match rows {
        None => Value::Null,
        Some(rows) => {
            let k = rows.first().map_or(0, Vec::len);
            let a = NdArray::new(vec![rows.len(), k], Data::Int64(rows.concat()))?;
            blobs.push_array(&a, Encoding::Pco)?
        }
    };
    Ok(protocol::write_bundle(&json!({"coverage": c}), &blobs.bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_assemble() {
        let shape = [3usize, 4, 5];
        let full = NdArray::new(shape.to_vec(), Data::Int32((0..60).collect())).unwrap();
        let idx = vec![vec![0, 2], vec![1, 2, 3], vec![0, 1, 2, 3, 4]];
        let take = |l: &Vec<Vec<usize>>| {
            let mut v = Vec::new();
            for &a in &l[0] {
                for &b in &l[1] {
                    for &c in &l[2] {
                        v.push((a * 20 + b * 5 + c) as i32);
                    }
                }
            }
            NdArray::new(l.iter().map(Vec::len).collect(), Data::Int32(v)).unwrap()
        };
        let want = take(&idx);
        for max in [1, 2, 3, 4, 7, 15, 29, 30, 100] {
            let plan = split(idx.clone(), vec![0; 3], max);
            let mut leaves = Vec::new();
            plan.leaves(&mut leaves);
            assert!(leaves.iter().all(|(l, _)| l.iter().map(Vec::len).product::<usize>() <= max), "max {max}");
            // each leaf's offsets cut its own box out of the whole read
            for (l, offs) in &leaves {
                let lens: Vec<usize> = l.iter().map(Vec::len).collect();
                assert!(slice_box(&want, offs, &lens).unwrap().data.bit_eq(&take(l).data), "max {max}");
            }
            let mut it = leaves.iter().map(|(l, _)| take(l)).collect::<Vec<_>>().into_iter();
            let got = plan.assemble(&mut it).unwrap();
            assert_eq!(got.shape, want.shape);
            assert!(got.data.bit_eq(&want.data), "max {max}");
        }
        drop(full);
    }
}
