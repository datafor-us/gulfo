//! Building an analysis (ANALYSIS §2–§5, §7): datasets and their schemas, the step graph,
//! alignment, and output schemas. Building reads no chunks.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::array::Axis;
use crate::collection::{Collection, ReadOptions};
use crate::crosswalk::Crosswalk;
use crate::data::{DType, NdArray, Scalar};
use crate::error::{Result, value_err};
use crate::file::{File, Grids};
use crate::grid::Grid;
use crate::library::Library;
use crate::overview::Method;
use crate::remote::{HttpOptions, is_url, read_all_with};
use crate::table::{Column, Table};

use super::doc::{self, Align, Calc, CastSpec, Document, InputSpec, Op, ProjectSpec, SelVal, SelectSpec};
use super::err;
use super::eval::{self, Leaf, Program, Scope};
use super::expr::{self, Expr, Lit, Name, SelCond, Selector};
use super::reduce::{Agg, Reduction};
use super::value::{Arr, Col, Ty};

// ---------------------------------------------------------------------------------------
// datasets
// ---------------------------------------------------------------------------------------

/// What an analysis knows about an array before reading it (ANALYSIS §4).
#[derive(Clone)]
pub struct Schema {
    pub grid: Arc<Grid>,
    pub dtype: DType,
    pub fill: Option<Scalar>,
    pub catalog: Table,
    pub axes: Vec<Axis>,
    /// Overview levels (readable levels are 0..=levels).
    pub levels: usize,
    /// One chunk size per dim: entry, axes, spatial.
    pub chunks: Vec<usize>,
    pub attrs: Value,
    pub overview: Option<String>,
}

impl Schema {
    pub fn ndim(&self) -> usize {
        1 + self.axes.len() + self.grid.spatial_dims().len()
    }

    pub fn shape(&self, level: usize) -> Vec<usize> {
        let mut s = vec![self.catalog.rows];
        s.extend(self.axes.iter().map(Axis::len));
        s.extend(self.grid.spatial_shape(level));
        s
    }

    pub fn axis(&self, name: &str) -> Option<usize> {
        self.axes.iter().position(|a| a.name == name)
    }
}

/// A source of arrays an analysis can read: a file, a collection or another analysis.
pub trait Dataset: Send + Sync {
    fn grid(&self) -> Arc<Grid>;
    fn array_names(&self) -> Vec<String>;
    fn schema(&self, array: &str) -> Result<Schema>;
    /// The cross product of per-dimension positions, as stored (fill where missing).
    fn read(&self, array: &str, idx: &[Vec<usize>], level: usize) -> Result<NdArray>;
    fn attrs(&self) -> Value;
    /// What a materialized result records to tell whether its inputs changed (ANALYSIS
    /// §11.2): a file's or collection index's `uuid` and `generation`, an analysis's pipeline,
    /// parameters and inputs.
    fn identity(&self) -> Value;
}

fn no_array(name: &str) -> crate::Error {
    err(format!("no array {name:?}"))
}

impl Dataset for File {
    fn grid(&self) -> Arc<Grid> {
        self.grid.clone()
    }

    fn array_names(&self) -> Vec<String> {
        self.arrays.iter().map(|a| a.name.clone()).collect()
    }

    fn schema(&self, array: &str) -> Result<Schema> {
        let a = self.array(array).ok_or_else(|| no_array(array))?;
        Ok(Schema {
            grid: a.grid.clone(),
            dtype: a.dtype,
            fill: a.fill(),
            catalog: a.catalog()?,
            axes: a.axes.clone(),
            levels: a.levels,
            chunks: a.chunks.clone(),
            attrs: a.attrs.clone(),
            overview: a.overview_method.clone(),
        })
    }

    fn read(&self, array: &str, idx: &[Vec<usize>], level: usize) -> Result<NdArray> {
        self.array(array).ok_or_else(|| no_array(array))?.read_positions(idx, level)
    }

    fn attrs(&self) -> Value {
        File::attrs(self).clone()
    }

    fn identity(&self) -> Value {
        serde_json::json!({"uuid": self.identity().uuid, "generation": self.identity().generation})
    }
}

impl Dataset for Collection {
    fn grid(&self) -> Arc<Grid> {
        self.grid.clone()
    }

    fn array_names(&self) -> Vec<String> {
        self.arrays.iter().map(|a| a.name.clone()).collect()
    }

    fn schema(&self, array: &str) -> Result<Schema> {
        let a = self.array(array).ok_or_else(|| no_array(array))?;
        let mut chunks = vec![1];
        chunks.extend(a.axes.iter().map(|x| x.len().max(1)));
        chunks.extend(self.grid.spatial_shape(0).iter().map(|&n| n.clamp(1, 512)));
        Ok(Schema {
            grid: self.grid.clone(),
            dtype: a.dtype,
            fill: a.fill(),
            catalog: a.catalog.clone(),
            axes: a.axes.clone(),
            levels: a.levels,
            chunks,
            attrs: a.attrs.clone(),
            overview: a.overview.clone(),
        })
    }

    fn read(&self, array: &str, idx: &[Vec<usize>], level: usize) -> Result<NdArray> {
        self.read_positions(array, idx, level)
    }

    fn attrs(&self) -> Value {
        Value::Object(Map::new())
    }

    fn identity(&self) -> Value {
        Collection::identity(self).clone()
    }
}

impl Dataset for Analysis {
    fn grid(&self) -> Arc<Grid> {
        self.nodes[self.outputs[0].node].schema.grid.clone()
    }

    fn array_names(&self) -> Vec<String> {
        self.outputs.iter().map(|o| o.name.clone()).collect()
    }

    fn schema(&self, array: &str) -> Result<Schema> {
        Analysis::schema(self, array).cloned()
    }

    fn read(&self, array: &str, idx: &[Vec<usize>], level: usize) -> Result<NdArray> {
        self.read_positions(array, idx, level)
    }

    fn attrs(&self) -> Value {
        Value::Object(self.attrs.clone())
    }

    fn identity(&self) -> Value {
        Analysis::identity(self)
    }
}

/// Finds the datasets an analysis names.
pub trait Resolver {
    /// A dataset by library id.
    fn dataset(&self, id: &str) -> Result<Arc<dyn Dataset>>;
    /// A dataset by path or URL, relative to the analysis file.
    fn href(&self, href: &str) -> Result<Arc<dyn Dataset>>;
    /// A grid by fingerprint.
    fn grid(&self, fingerprint: &str) -> Result<Arc<Grid>>;
    /// The library record of the dataset with `id`, for dataset parameters (ANALYSIS §8).
    fn record(&self, id: &str) -> Result<Value>;
    /// The crosswalk named (a library record's href, or a path relative to the analysis
    /// file), else the one listed between grids `a` and `b` in either direction; None when
    /// none is.
    fn crosswalk(&self, a: &Arc<Grid>, b: &Arc<Grid>, name: Option<&str>) -> Result<Option<Crosswalk>>;
}

/// Opens files (`.gulfo`), collections (`.gulfoc`) and analyses (`.gulfo-analysis.yaml` or
/// `.json`) on the filesystem, relative to `base`, and library ids in `library`.
pub struct Paths {
    pub base: PathBuf,
    pub grids: Arc<Grids>,
    pub library: Option<Arc<Library>>,
    /// How inputs and analysis files at URLs are read.
    pub http: HttpOptions,
    /// Analysis files being built, outermost first, to reject cycles.
    pub opening: Vec<PathBuf>,
    /// The directory or URL prefix every path must stay inside, for analysis documents from
    /// untrusted sources (a server's clients); None allows any path.
    pub root: Option<PathBuf>,
}

/// Whether `p` names an analysis file.
pub fn is_analysis(p: &str) -> bool {
    p.ends_with(".gulfo-analysis.yaml") || p.ends_with(".gulfo-analysis.json")
}

impl Paths {
    pub fn new(base: PathBuf, grids: Arc<Grids>, library: Option<Arc<Library>>) -> Paths {
        Paths { base, grids, library, http: HttpOptions::default(), opening: vec![], root: None }
    }

    /// These paths, reading URLs with `http`.
    pub fn with_http(mut self, http: HttpOptions) -> Paths {
        self.http = http;
        self
    }

    /// These paths, keeping every path inside `root` (a directory or URL prefix).
    pub fn with_root(mut self, root: PathBuf) -> Paths {
        self.root = Some(if is_url(&root) { root } else { root.canonicalize().unwrap_or(root) });
        self
    }

    /// `p`, if it is inside `root` (when set). Errors name `shown`, so they don't reveal
    /// where the root is.
    fn confine(&self, p: PathBuf, shown: &str) -> Result<PathBuf> {
        let Some(root) = &self.root else { return Ok(p) };
        let outside = || err(format!("{shown}: outside the root directory"));
        if is_url(root) || is_url(&p) {
            let (r, s) = (root.to_string_lossy(), p.to_string_lossy());
            let r = r.trim_end_matches('/');
            let path = &s[..s.find(['?', '#']).unwrap_or(s.len())];
            let inside = path.strip_prefix(r).is_some_and(|rest| rest.starts_with('/'))
                && !path.split('/').any(|x| x == ".." || x.eq_ignore_ascii_case("%2e%2e"))
                && !path.to_ascii_lowercase().contains("%2f");
            return if inside { Ok(p) } else { Err(outside()) };
        }
        let mut norm = PathBuf::new();
        for c in std::path::absolute(&p)?.components() {
            match c {
                std::path::Component::ParentDir => _ = norm.pop(),
                std::path::Component::CurDir => {}
                c => norm.push(c),
            }
        }
        if !norm.starts_with(root) || norm.canonicalize().is_ok_and(|c| !c.starts_with(root)) {
            return Err(outside());
        }
        Ok(norm)
    }

    /// `href` relative to `base`, inside `root`.
    fn join(&self, href: &str) -> Result<PathBuf> {
        if is_url(&self.base) {
            // not Path::join, which puts a backslash in a URL on Windows
            let dir = self.base.to_string_lossy();
            return self.confine(crate::remote::join(format!("{}/_", dir.trim_end_matches('/')), href), href);
        }
        self.confine(self.base.join(href), href)
    }

    fn open(&self, p: &Path, params: &Map<String, Value>) -> Result<Arc<dyn Dataset>> {
        if is_analysis(&p.to_string_lossy()) {
            Ok(Arc::new(self.analysis(p, params)?))
        } else if p.extension().is_some_and(|e| e == "gulfoc") {
            let opts = ReadOptions { http: self.http.clone(), ..ReadOptions::default() };
            Ok(Arc::new(Collection::open_with(p, self.grids.clone(), opts)?))
        } else {
            Ok(Arc::new(File::open_with(p, &self.grids, &self.http)?))
        }
    }

    /// Build the analysis in file `path`, with its hrefs relative to the file.
    pub fn analysis(&self, path: &Path, params: &Map<String, Value>) -> Result<Analysis> {
        let path = &self.confine(path.to_path_buf(), &path.to_string_lossy())?;
        let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if self.opening.contains(&key) {
            return Err(err(format!("{}: the analysis is its own input (a cycle)", path.display())));
        }
        let text = read_all_with(path, &self.http)
            .and_then(|b| String::from_utf8(b).map_err(|_| value_err("not UTF-8")))
            .map_err(|e| err(format!("{}: {e}", path.display())))?;
        let doc = doc::parse(&text, path.to_string_lossy().ends_with(".json")).map_err(|e| err(format!("{}: {e}", path.display())))?;
        let mut opening = self.opening.clone();
        opening.push(key);
        let inner = Paths {
            base: path.parent().map_or_else(|| self.base.clone(), Path::to_path_buf),
            grids: self.grids.clone(),
            library: self.library.clone(),
            http: self.http.clone(),
            opening,
            root: self.root.clone(),
        };
        build(doc, &inner, params).map_err(|e| err(format!("{}: {e}", path.display())))
    }

    /// Build the library analysis with `id`: an instance's `for_each` matches, then `params`.
    pub fn analysis_by_id(&self, id: &str, params: &Map<String, Value>) -> Result<Analysis> {
        let lib = self.library.as_ref().ok_or_else(|| err(format!("analysis {id:?}: no library to look it up in")))?;
        let (p, rec) = lib.dataset_by_id(id)?.ok_or_else(|| err(format!("no dataset {id:?} in the library")))?;
        if rec.get("kind").and_then(Value::as_str) != Some("analysis") {
            return Err(err(format!("dataset {id:?} is not an analysis")));
        }
        let mut all = instance_params(&rec);
        all.extend(params.iter().map(|(k, v)| (k.clone(), v.clone())));
        let mut a = self.analysis(&p, &all)?;
        // a fresh result in the library's cache serves exact reads (ANALYSIS §11.2)
        let cache = lib.href(&format!("{}/{}", crate::library::CACHE_DIR, a.cache_name()?))?;
        a.use_materialized(&cache);
        a.cache = Some(cache);
        Ok(a)
    }
}

/// The parameter values a library record of an analysis instance fixes (its `for_each`).
pub fn instance_params(rec: &Value) -> Map<String, Value> {
    rec.get("for_each").and_then(Value::as_object).cloned().unwrap_or_default()
}

impl Resolver for Paths {
    fn dataset(&self, id: &str) -> Result<Arc<dyn Dataset>> {
        let lib = self.library.as_ref().ok_or_else(|| err(format!("dataset {id:?}: no library to look it up in")))?;
        if let Some(c) = lib.server()? {
            let source = super::remote::Source::Id(id.to_string());
            return Ok(Arc::new(super::remote::RemoteDataset::open(c, source, &self.grids)?));
        }
        let (p, rec) = lib.dataset_by_id(id)?.ok_or_else(|| err(format!("no dataset {id:?} in the library")))?;
        if rec.get("kind").and_then(Value::as_str) == Some("analysis") {
            return Ok(Arc::new(self.analysis_by_id(id, &Map::new())?));
        }
        self.open(&p, &instance_params(&rec))
    }

    fn record(&self, id: &str) -> Result<Value> {
        let lib = self.library.as_ref().ok_or_else(|| err(format!("dataset {id:?}: no library to look it up in")))?;
        let (_, rec) = lib.dataset_by_id(id)?.ok_or_else(|| err(format!("no dataset {id:?} in the library")))?;
        Ok(rec)
    }

    fn href(&self, href: &str) -> Result<Arc<dyn Dataset>> {
        if href.contains("://") {
            return Err(err(format!("href {href:?}: URLs are not supported here")));
        }
        self.open(&self.join(href)?, &Map::new())
    }

    fn grid(&self, fingerprint: &str) -> Result<Arc<Grid>> {
        self.grids.resolve(fingerprint)
    }

    fn crosswalk(&self, a: &Arc<Grid>, b: &Arc<Grid>, name: Option<&str>) -> Result<Option<Crosswalk>> {
        let open = |p: &Path| {
            self.grids.add(a);
            self.grids.add(b);
            Crosswalk::open(p, &self.grids)
        };
        let href = |r: &Value| r.get("href").and_then(Value::as_str).unwrap_or_default().to_string();
        if let Some(n) = name {
            if let Some(lib) = &self.library {
                let stem = |h: &str| h.rsplit_once('.').map_or(h.to_string(), |(s, _)| s.to_string());
                if let Some(r) = lib.crosswalks().iter().find(|r| href(r) == n || stem(&href(r)) == n) {
                    return open(&lib.href(&href(r))?).map(Some);
                }
            }
            return open(&self.join(n)?).map(Some);
        }
        let (Some(fa), Some(fb), Some(lib)) = (a.fingerprint(), b.fingerprint(), &self.library) else { return Ok(None) };
        let other = |r: &Value| {
            let side = |k: &str| r.get(k).and_then(Value::as_str);
            (side("source") == Some(fa) && side("target") == Some(fb)) || (side("source") == Some(fb) && side("target") == Some(fa))
        };
        let recs: Vec<&Value> = lib.crosswalks_for(fa).into_iter().filter(|r| other(r)).collect();
        match recs.as_slice() {
            [] => Ok(None),
            [r] => open(&lib.href(&href(r))?).map(Some),
            rs => Err(err(format!(
                "several crosswalks between the grids ({}): name one with \"crosswalk\"",
                rs.iter().map(|r| href(r)).collect::<Vec<_>>().join(", ")
            ))),
        }
    }
}

// ---------------------------------------------------------------------------------------
// nodes
// ---------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum AxisSel {
    /// Keep these positions, in order.
    Keep(Vec<usize>),
    /// Keep one position and drop the axis.
    Drop(usize),
}

#[derive(Clone, Debug)]
pub enum CellSel {
    Cells(Vec<usize>),
    Windows(Vec<[[u64; 2]; 2]>),
    Bbox([f64; 4]),
}

/// How a calculation reads one operand: its entry for each output entry, and for each of
/// its axes, the output axis and its position for each output position.
#[derive(Clone, Debug)]
pub struct OperandMap {
    pub node: usize,
    pub entries: Vec<usize>,
    pub axes: Vec<(usize, Vec<usize>)>,
}

#[derive(Clone, Debug)]
pub enum LeafSrc {
    Operand(usize),
    Axis(usize),
    Catalog(usize),
    Cell,
}

pub enum NodeOp {
    Input { ds: Arc<dyn Dataset>, array: String },
    Select { src: usize, entries: Vec<usize>, axes: Vec<AxisSel>, cells: Option<CellSel> },
    Calc { operands: Vec<OperandMap>, leaves: Vec<LeafSrc>, prog: Program },
    Cast { src: usize, saturate: bool },
    Reduce { src: usize, how: Reduction, agg: Agg, weights: Option<Vec<f64>>, min_count: u64 },
    Project { src: usize, proj: super::project::Projection },
}

pub struct Node {
    pub op: NodeOp,
    pub schema: Schema,
    /// Overview methods for which evaluating at an overview level is exact (ANALYSIS §10).
    pub exact: Vec<Method>,
    /// The overview levels it can be evaluated at (its inputs').
    pub fast: usize,
    /// Where it comes from, for messages: an input name or a step.
    pub label: String,
}

pub struct Output {
    pub name: String,
    pub node: usize,
    pub decimals: Option<i64>,
    /// The overview method: declared, else inferred (ANALYSIS §10).
    pub method: Method,
    /// Whether evaluating at levels up to `fast` gives the method's overviews.
    pub exact: bool,
    pub fast: usize,
}

/// An input as resolved: its name, and the dataset id or href (relative to the analysis
/// file) it was read from, with templates expanded.
#[derive(Clone, Debug)]
pub struct InputRef {
    pub name: String,
    pub dataset: Option<String>,
    pub href: Option<String>,
}

/// A built analysis: nodes in dependency order, and outputs.
pub struct Analysis {
    pub doc: Document,
    pub nodes: Vec<Node>,
    pub outputs: Vec<Output>,
    pub hash: String,
    /// Parameter values, with defaults (dataset parameters as ids).
    pub params: Map<String, Value>,
    pub inputs: Vec<InputRef>,
    /// Each input's node before its `select`.
    pub(super) raw: HashMap<String, usize>,
    /// `id`, `title`, `description` and `attrs`, with templates expanded (ANALYSIS §8.2).
    pub id: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub attrs: Map<String, Value>,
    /// Where the library keeps the analysis's materialized result (ANALYSIS §11.2), for an
    /// analysis opened from a library.
    pub cache: Option<PathBuf>,
    /// A fresh materialized result that exact reads use (ANALYSIS §11.2).
    pub(super) materialized: std::sync::Mutex<Option<Arc<File>>>,
}

impl Analysis {
    /// What identifies the result: the pipeline hash, the parameter values, and each input's
    /// identity (ANALYSIS §11.2).
    pub fn identity(&self) -> Value {
        let inputs: Vec<Value> = self
            .doc
            .inputs
            .iter()
            .filter_map(|(name, _)| {
                let mut n = *self.raw.get(name)?;
                while let NodeOp::Select { src, .. } = &self.nodes[n].op {
                    n = *src;
                }
                match &self.nodes[n].op {
                    NodeOp::Input { ds, .. } => Some(serde_json::json!({"name": name, "identity": ds.identity()})),
                    _ => None,
                }
            })
            .collect();
        serde_json::json!({"pipeline": self.hash, "params": self.params, "inputs": inputs})
    }

    /// The materialized result exact reads use, if one is attached.
    pub fn materialized(&self) -> Option<Arc<File>> {
        self.materialized.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn output(&self, name: &str) -> Result<&Output> {
        self.outputs.iter().find(|o| o.name == name).ok_or_else(|| err(format!("no output {name:?}")))
    }

    pub fn schema(&self, name: &str) -> Result<&Schema> {
        Ok(&self.nodes[self.output(name)?.node].schema)
    }

    /// The step that removed catalog column or axis `name` on the way to output `output`
    /// (ANALYSIS §9.2), or None when no input had it.
    pub fn removed_by(&self, output: &str, name: &str) -> Result<Option<String>> {
        let has = |n: usize| {
            let s = &self.nodes[n].schema;
            s.catalog.column(name).is_some() || s.axis(name).is_some()
        };
        fn sources(op: &NodeOp) -> Vec<usize> {
            match op {
                NodeOp::Input { .. } => vec![],
                NodeOp::Select { src, .. } | NodeOp::Cast { src, .. } | NodeOp::Reduce { src, .. } | NodeOp::Project { src, .. } => {
                    vec![*src]
                }
                NodeOp::Calc { operands, .. } => operands.iter().map(|o| o.node).collect(),
            }
        }
        let mut stack = vec![self.output(output)?.node];
        while let Some(n) = stack.pop() {
            if has(n) {
                continue;
            }
            let srcs = sources(&self.nodes[n].op);
            if srcs.iter().any(|&s| has(s)) {
                return Ok(Some(self.nodes[n].label.clone()));
            }
            stack.extend(srcs.into_iter().rev());
        }
        Ok(None)
    }
}

// ---------------------------------------------------------------------------------------
// building
// ---------------------------------------------------------------------------------------

struct Builder<'a> {
    resolver: &'a dyn Resolver,
    /// Parameter values; a dataset parameter is its library record.
    params: Map<String, Value>,
    nodes: Vec<Node>,
    names: HashMap<String, usize>,
    current: Option<usize>,
    /// Each input's node before its `select`, and how it was found.
    raw: HashMap<String, usize>,
    inputs: Vec<InputRef>,
}

/// Build an analysis from a document. `params` gives parameter values; declared defaults
/// fill in the rest.
pub fn build(doc: Document, resolver: &dyn Resolver, params: &Map<String, Value>) -> Result<Analysis> {
    let (mut given, mut values) = (Map::new(), Map::new());
    for (k, _) in params {
        if !doc.params.iter().any(|(n, _)| n == k) {
            return Err(err(format!("unknown parameter {k:?}")));
        }
    }
    for (k, decl) in &doc.params {
        match params.get(k).or(decl.default.as_ref()) {
            Some(v) => {
                doc::check_literal(decl, v).map_err(|m| err(format!("parameter {k:?}: {m}")))?;
                given.insert(k.clone(), v.clone());
                let v = if decl.ty == doc::ParamType::Dataset {
                    let rec = resolver.record(v.as_str().unwrap_or_default()).map_err(|e| err(format!("parameter {k:?}: {e}")))?;
                    if let Some(m) = &decl.match_
                        && !matches(m, &rec)
                    {
                        return Err(err(format!("parameter {k:?}: dataset {v} doesn't match {m}")));
                    }
                    rec
                } else {
                    v.clone()
                };
                values.insert(k.clone(), v);
            }
            None => return Err(err(format!("parameter {k:?} has no value and no default"))),
        }
    }
    let expand = |s: &str| doc::expand(s, &|p| lookup(&values, p));
    let id = doc.id.as_deref().map(expand).transpose().map_err(|e| context(&doc, "/id", e))?;
    let title = doc.title.as_deref().map(expand).transpose().map_err(|e| context(&doc, "/title", e))?;
    let description = doc.description.as_deref().map(expand).transpose().map_err(|e| context(&doc, "/description", e))?;
    let attrs = match expand_value(&Value::Object(doc.attrs.clone()), &expand).map_err(|e| context(&doc, "/attrs", e))? {
        Value::Object(m) => m,
        _ => unreachable!(),
    };
    let mut b = Builder {
        resolver,
        params: values.clone(),
        nodes: vec![],
        names: HashMap::new(),
        current: None,
        raw: HashMap::new(),
        inputs: vec![],
    };
    for (name, spec) in &doc.inputs {
        let at = format!("/inputs/{name}");
        let n = b.input(name, spec).map_err(|e| context(&doc, &at, e))?;
        b.names.insert(name.clone(), n);
    }
    for (k, decl) in &doc.params {
        b.check_param(k, decl, &doc.inputs).map_err(|e| context(&doc, &format!("/params/{k}"), e))?;
    }
    if doc.inputs.len() == 1 {
        b.current = Some(b.names[&doc.inputs[0].0]);
    }
    for (i, step) in doc.steps.iter().enumerate() {
        let at = format!("/steps/{i}");
        let label = format!("step {} ({})", i + 1, step.op.name());
        let n = b.step(&step.op, &label).map_err(|e| context(&doc, &at, e))?;
        if let Some(a) = &step.as_ {
            b.names.insert(a.clone(), n);
        }
        b.current = Some(n);
    }
    // the fallback overview method: the first input's stored method (ANALYSIS §10), read
    // before outputs set the methods of the nodes they read
    let input_method = b.nodes.iter().find_map(|x| match x.op {
        NodeOp::Input { .. } => x.schema.overview.as_deref().and_then(|m| Method::parse(m).ok()),
        _ => None,
    });
    let built: Vec<Schema> = b.nodes.iter().map(|x| x.schema.clone()).collect();
    let mut outputs: Vec<Output> = Vec::new();
    for (name, o) in &doc.outputs {
        let at = format!("/outputs/{name}");
        let r: Result<Output> = (|| {
            let mut n = match &o.from {
                Some(f) => *b.names.get(f).ok_or_else(|| err(format!("no input or step named {f:?}")))?,
                None => b.current.ok_or_else(|| err("there is no current value: give \"from\""))?,
            };
            // an output sets its method, levels, attrs and chunks on the node it reads, so
            // outputs reading one node read it through a selection of everything
            let mut passthrough = matches!(b.nodes[n].op, NodeOp::Input { .. } | NodeOp::Select { .. });
            if outputs.iter().any(|x| x.node == n) {
                n = b.identity_select(n, built[n].clone(), &format!("output {name:?}"));
            }
            if let Some(dt) = &o.dtype {
                n = b.cast(
                    n,
                    &CastSpec { of: None, dtype: dt.clone(), fill: o.fill.clone(), saturate: o.saturate },
                    &format!("output {name:?}"),
                )?;
                passthrough = false;
            }
            let (exact, fast) = (b.nodes[n].exact.clone(), b.nodes[n].fast);
            let method = match &o.overview {
                Some(m) => Method::parse(m)?,
                None => [Method::Nearest, Method::Mode, Method::Min, Method::Max]
                    .into_iter()
                    .find(|m| exact.contains(m))
                    .or(input_method)
                    .unwrap_or(Method::Nearest),
            };
            let display = (!passthrough || o.attrs.is_some()).then(|| display_attrs(&b.nodes, &built, n));
            let credit = if attrs.contains_key("attribution") { None } else { attribution(&b.nodes, &built, n) };
            let s = &mut b.nodes[n].schema;
            s.overview = Some(method.name().to_string());
            s.levels = if fast > 0 { fast } else { s.grid.default_levels() };
            if let Some(display) = display {
                let mut a = o.attrs.clone().unwrap_or_default();
                for (k, v) in display {
                    a.entry(k).or_insert(v);
                }
                s.attrs = Value::Object(a);
            }
            if let (Some(credit), Some(a)) = (credit, s.attrs.as_object_mut()) {
                a.entry("attribution").or_insert(credit);
            }
            if let Some(c) = &o.chunks {
                if c.len() != s.ndim() || c.contains(&0) {
                    return Err(err(format!("chunks needs {} positive sizes", s.ndim())));
                }
                s.chunks = c.iter().map(|&x| x as usize).collect();
            }
            Ok(Output { name: name.clone(), node: n, decimals: o.decimals, method, exact: exact.contains(&method), fast })
        })();
        outputs.push(r.map_err(|e| context(&doc, &at, e))?);
    }
    let canon = doc.canonical(&|k| {
        // an input chosen by a parameter has no array that is known without parameters
        let spec = &doc.inputs.iter().find(|(n, _)| n == k)?.1;
        if spec.dataset.as_deref().or(spec.href.as_deref()).is_some_and(|s| s.contains('$')) {
            return None;
        }
        let n = b.names.get(k)?;
        match &b.nodes[*n].op {
            NodeOp::Input { array, .. } => Some(array.clone()),
            NodeOp::Select { src, .. } => match &b.nodes[*src].op {
                NodeOp::Input { array, .. } => Some(array.clone()),
                _ => None,
            },
            _ => None,
        }
    });
    let hash = doc::hash(&canon)?;
    let (nodes, inputs, raw) = (b.nodes, b.inputs, b.raw);
    Ok(Analysis {
        doc,
        nodes,
        outputs,
        hash,
        params: given,
        inputs,
        raw,
        id,
        title,
        description,
        attrs,
        cache: None,
        materialized: std::sync::Mutex::new(None),
    })
}

/// The input nodes that node `out` is computed from, in operand order.
fn inputs_of(nodes: &[Node], out: usize) -> Vec<usize> {
    let (mut inputs, mut seen, mut stack) = (vec![], HashSet::new(), vec![out]);
    while let Some(n) = stack.pop() {
        if !seen.insert(n) {
            continue;
        }
        match &nodes[n].op {
            NodeOp::Input { .. } => inputs.push(n),
            NodeOp::Select { src, .. } | NodeOp::Cast { src, .. } | NodeOp::Reduce { src, .. } | NodeOp::Project { src, .. } => {
                stack.push(*src)
            }
            NodeOp::Calc { operands, .. } => stack.extend(operands.iter().rev().map(|o| o.node)),
        }
    }
    inputs
}

/// Whom an output credits (ANALYSIS §7): the distinct `attribution`s of its inputs' arrays,
/// or else of their files. `built` has the schemas from before outputs changed any.
fn attribution(nodes: &[Node], built: &[Schema], out: usize) -> Option<Value> {
    let mut all: Vec<Value> = vec![];
    for n in inputs_of(nodes, out) {
        let NodeOp::Input { ds, .. } = &nodes[n].op else { continue };
        let of = |attrs: &Value| attrs.get("attribution").filter(|v| !v.is_null()).cloned();
        let items = match of(&built[n].attrs).or_else(|| of(&ds.attrs())) {
            Some(Value::Array(items)) => items,
            Some(v) => vec![v],
            None => continue,
        };
        for v in items {
            if !all.contains(&v) {
                all.push(v);
            }
        }
    }
    if all.len() > 1 { Some(Value::Array(all)) } else { all.pop() }
}

/// The display metadata an output inherits (ANALYSIS §7): its inputs' `dimensions` items
/// and `default` values for the catalog columns and axes it keeps, the first input (in
/// operand order) giving each name. `built` has the schemas from before outputs changed any.
fn display_attrs(nodes: &[Node], built: &[Schema], out: usize) -> Map<String, Value> {
    let schema = &nodes[out].schema;
    let kept = |name: &str| schema.catalog.column(name).is_some() || schema.axis(name).is_some();
    let (mut dims, mut named, mut default) = (vec![], HashSet::new(), Map::new());
    for n in inputs_of(nodes, out) {
        let attrs = &built[n].attrs;
        for item in attrs.get("dimensions").and_then(Value::as_array).into_iter().flatten() {
            let name = item.as_str().or_else(|| item.get("name").and_then(Value::as_str));
            if let Some(name) = name.filter(|x| kept(x))
                && named.insert(name.to_string())
            {
                dims.push(item.clone());
            }
        }
        for (k, v) in attrs.get("default").and_then(Value::as_object).into_iter().flatten() {
            if kept(k) && !default.contains_key(k) {
                default.insert(k.clone(), v.clone());
            }
        }
    }
    let mut m = Map::new();
    if !dims.is_empty() {
        m.insert("dimensions".into(), Value::Array(dims));
    }
    if !default.is_empty() {
        m.insert("default".into(), Value::Object(default));
    }
    m
}

/// The value at a template path (ANALYSIS §8.2): a parameter, or a key of a dataset
/// parameter's record (`data.id`, `data.attrs.a.b`). A dataset parameter alone is its id.
pub(super) fn lookup(params: &Map<String, Value>, path: &[String]) -> Result<Value> {
    let root = params.get(&path[0]).ok_or_else(|| err(format!("undefined parameter ${}", path[0])))?;
    match (path.len(), root.is_object()) {
        (1, true) => return Ok(root.get("id").cloned().unwrap_or(Value::Null)),
        (1, false) => return Ok(root.clone()),
        (_, false) => return Err(err(format!("${{{}}}: ${} is not a dataset parameter", path.join("."), path[0]))),
        _ => {}
    }
    let mut v = root;
    for k in &path[1..] {
        v = v.get(k).ok_or_else(|| err(format!("${{{}}}: there is no {k:?} there", path.join("."))))?;
    }
    Ok(v.clone())
}

/// Expand templates in every string of a JSON value.
fn expand_value(v: &Value, f: &dyn Fn(&str) -> Result<String>) -> Result<Value> {
    Ok(match v {
        Value::String(s) => Value::String(f(s)?),
        Value::Array(a) => Value::Array(a.iter().map(|x| expand_value(x, f)).collect::<Result<_>>()?),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| Ok((k.clone(), expand_value(x, f)?))).collect::<Result<_>>()?),
        x => x.clone(),
    })
}

/// Whether `m` is a subset of library record `rec`, comparing its `id`, `kind` and `attrs`
/// (ANALYSIS §8.3).
pub fn matches(m: &Value, rec: &Value) -> bool {
    fn subset(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Object(a), Value::Object(b)) => a.iter().all(|(k, x)| b.get(k).is_some_and(|y| subset(x, y))),
            _ => a == b,
        }
    }
    let Value::Object(m) = m else { return false };
    m.iter().all(|(k, x)| matches!(k.as_str(), "id" | "kind" | "attrs") && rec.get(k).is_some_and(|y| subset(x, y)))
}

/// The catalog columns that column `k` determines and that vary with it: those with one value
/// for each value of `k`, and more than one value in all (ANALYSIS §4.1). A scalar selection
/// on `k` drops them with it, since they describe the value it removes.
fn dependents(catalog: &crate::table::Table, k: &str) -> Vec<String> {
    use crate::library::cell_json;
    let Some(key) = catalog.column(k) else { return vec![] };
    let keys: Vec<String> = (0..catalog.rows).map(|i| cell_json(key, i).to_string()).collect();
    let mut out = Vec::new();
    for c in catalog.columns.iter().filter(|c| c.name != k) {
        let (mut seen, mut first): (HashMap<&str, String>, Option<String>) = (HashMap::new(), None);
        let (mut functional, mut varies) = (true, false);
        for (i, kv) in keys.iter().enumerate() {
            let v = cell_json(c, i).to_string();
            varies |= first.get_or_insert_with(|| v.clone()) != &v;
            if seen.entry(kv).or_insert_with(|| v.clone()) != &v {
                functional = false;
                break;
            }
        }
        if functional && varies {
            out.push(c.name.clone());
        }
    }
    out
}

/// Prefix an error with where in the document it comes from.
fn context(doc: &Document, at: &str, e: crate::Error) -> crate::Error {
    let place = match doc.positions.get(at) {
        Some((l, c)) => format!("line {l}, column {c} ({at})"),
        None => at.to_string(),
    };
    err(format!("{place}: {e}"))
}

/// A literal as a JSON value.
fn lit_json(l: &Lit) -> Value {
    match l {
        Lit::Null => Value::Null,
        Lit::Bool(b) => Value::Bool(*b),
        Lit::Int(i) => Value::from(*i),
        Lit::Float(f) => serde_json::Number::from_f64(*f).map_or(Value::Null, Value::Number),
        Lit::Str(s) => Value::String(s.clone()),
    }
}

/// A JSON scalar written as an expression literal.
fn json_lit(v: &Value) -> Result<String> {
    Ok(match v {
        Value::String(s) => format!("'{}'", s.replace('\'', "''")),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => return Err(err(format!("{v} is not a literal"))),
    })
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The expression for a select key: `col = v`, `col in (...)`, or a range. None for an
/// empty list, which matches nothing.
fn key_expr(col: &str, v: &SelVal) -> Result<Option<String>> {
    let q = quote(col);
    Ok(Some(match v {
        SelVal::Scalar(x) => format!("{q} = {}", json_lit(x)?),
        SelVal::List(xs) if xs.is_empty() => return Ok(None),
        SelVal::List(xs) => format!("{q} in ({})", xs.iter().map(json_lit).collect::<Result<Vec<_>>>()?.join(", ")),
        SelVal::Range(lo, hi) => {
            let mut parts = Vec::new();
            if let Some(lo) = lo {
                parts.push(format!("{q} >= {}", json_lit(lo)?));
            }
            if let Some(hi) = hi {
                parts.push(format!("{q} <= {}", json_lit(hi)?));
            }
            parts.join(" and ")
        }
    }))
}

/// A scope of named columns, for predicates over a catalog or an axis.
pub(super) struct Columns<'a> {
    pub cols: Vec<(String, Col)>,
    pub params: &'a Map<String, Value>,
    /// Extra columns that functions of this scope (`duration(axis)`) give.
    pub functions: Vec<(String, String, Col)>,
}

impl Scope for Columns<'_> {
    fn name(&mut self, name: &str) -> Result<Option<Leaf>> {
        Ok(self.cols.iter().position(|(n, _)| n == name).map(|i| Leaf { index: i, ty: self.cols[i].1.arr.ty() }))
    }

    fn dotted(&mut self, _: &str, _: &str) -> Result<Option<Leaf>> {
        Ok(None)
    }

    fn param(&self, path: &[String]) -> Result<Lit> {
        param(self.params, path)
    }

    fn param_items(&self, path: &[String]) -> Result<Vec<Lit>> {
        param_items(self.params, path)
    }

    fn function(&mut self, name: &str, args: &[Expr]) -> Result<Option<Leaf>> {
        let Some(k) = self.functions.iter().position(|(f, a, _)| f == name && matches!(args, [Expr::Name(n, _)] if n == a)) else {
            return Ok(None);
        };
        let (_, _, c) = &self.functions[k];
        let ty = c.arr.ty();
        let key = format!("{name}({})", self.functions[k].1);
        let index = match self.cols.iter().position(|(n, _)| *n == key) {
            Some(i) => i,
            None => {
                self.cols.push((key, c.clone()));
                self.cols.len() - 1
            }
        };
        Ok(Some(Leaf { index, ty }))
    }
}

pub(super) fn param(params: &Map<String, Value>, path: &[String]) -> Result<Lit> {
    let v = lookup(params, path)?;
    if v.is_array() {
        return Err(err(format!("${} is a list of values: use it after \"in\"", path.join("."))));
    }
    json_to_lit(v).ok_or_else(|| err(format!("${{{}}} is not a literal", path.join("."))))
}

/// A parameter's values for an `in` list: each value of a list (`values`), else its one value.
pub(super) fn param_items(params: &Map<String, Value>, path: &[String]) -> Result<Vec<Lit>> {
    match lookup(params, path)? {
        Value::Array(xs) => xs
            .into_iter()
            .map(|x| json_to_lit(x).ok_or_else(|| err(format!("${} holds a value that is not a literal", path.join(".")))))
            .collect(),
        _ => Ok(vec![param(params, path)?]),
    }
}

/// Whether value `a` comes after `b` (ANALYSIS §8.1): numbers by value; strings, including
/// ISO 8601 dates and timestamps, in character order. Values of other types never do.
pub fn value_after(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64()) {
            (Some(x), Some(y)) => x > y,
            _ => x.as_f64() > y.as_f64(),
        },
        (Value::String(x), Value::String(y)) => x > y,
        _ => false,
    }
}

fn json_to_lit(v: Value) -> Option<Lit> {
    Some(match v {
        Value::Bool(b) => Lit::Bool(b),
        Value::Number(n) => n.as_i64().map_or_else(|| Lit::Float(n.as_f64().unwrap_or(f64::NAN)), Lit::Int),
        Value::String(s) => Lit::Str(s),
        Value::Null => Lit::Null,
        _ => return None,
    })
}

/// An expression over named columns of `n` rows, evaluated row by row.
pub(super) fn eval_cols(src: &str, mut scope: Columns<'_>, n: usize) -> Result<Col> {
    let p = eval::bind(&[], src, &mut scope)?;
    let leaves: Vec<_> = scope.cols.into_iter().map(|(_, c)| super::value::V { shape: vec![c.len()], col: c }).collect();
    Ok(eval::materialize(eval::eval(&p, &leaves, 1)?, &[n]))
}

/// Rows where a predicate over named columns is true.
fn matching(src: &str, cols: Vec<(String, Col)>, n: usize, params: &Map<String, Value>) -> Result<Vec<usize>> {
    let r = eval_cols(src, Columns { cols, params, functions: vec![] }, n)?;
    if !matches!(r.arr, Arr::Bool(_) | Arr::Null(_)) {
        return Err(err(format!("{src:?} is a {} expression, not a condition", r.arr.ty().name())));
    }
    Ok((0..n).filter(|&i| r.is_valid(i) && matches!(&r.arr, Arr::Bool(v) if v[i])).collect())
}

pub(super) fn catalog_cols(t: &Table) -> Result<Vec<(String, Col)>> {
    t.columns.iter().filter_map(|c| Ty::of_column(&c.ty).map(|_| Col::from_column(c).map(|x| (c.name.clone(), x)))).collect()
}

/// A hashable element of a column, for joins and axis intersections.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Null,
    Bool(bool),
    Int(i64),
    Float(u64),
    Str(Arc<str>),
    Date(i32),
    Ts(i64),
}

pub fn keys(c: &Col) -> Vec<Key> {
    (0..c.len())
        .map(|i| {
            if !c.is_valid(i) {
                return Key::Null;
            }
            match &c.arr {
                Arr::Null(_) => Key::Null,
                Arr::Bool(v) => Key::Bool(v[i]),
                Arr::Int(v) => Key::Int(v[i]),
                Arr::Float(v) => {
                    let f = v[i];
                    if f.fract() == 0.0 && (-9.223372036854776e18..9.223372036854776e18).contains(&f) {
                        Key::Int(f as i64)
                    } else {
                        Key::Float(f.to_bits())
                    }
                }
                Arr::Str(v) => Key::Str(v[i].clone()),
                Arr::Date(v) => Key::Date(v[i]),
                Arr::Ts(v, _) => Key::Ts(v[i]),
            }
        })
        .collect()
}

fn column_keys(c: &Column) -> Result<Vec<Key>> {
    Ok(keys(&Col::from_column(c)?))
}

/// Operand references in an expression, in order of first appearance.
enum Ref {
    Name(String),
    Select(String, Vec<Selector>),
}

impl Builder<'_> {
    fn add(&mut self, op: NodeOp, schema: Schema, label: &str) -> usize {
        let exact = super::levels::infer(&self.nodes, &op, &schema);
        let fast = schema.levels;
        self.nodes.push(Node { op, schema, exact, fast, label: label.to_string() });
        self.nodes.len() - 1
    }

    /// A node that reads all of node `src`.
    fn identity_select(&mut self, src: usize, schema: Schema, label: &str) -> usize {
        let entries = (0..schema.catalog.rows).collect();
        let axes = schema.axes.iter().map(|a| AxisSel::Keep((0..a.len()).collect())).collect();
        self.add(NodeOp::Select { src, entries, axes, cells: None }, schema, label)
    }

    /// A string that may name a parameter (`$name`) or hold templates (`${path}`).
    fn text(&self, s: &str) -> Result<String> {
        if let Some(n) = s.strip_prefix('$').filter(|n| !n.starts_with(['$', '{'])) {
            return match lookup(&self.params, &[n.to_string()])? {
                Value::String(v) => Ok(v),
                v => Err(err(format!("${n} is {v}, not a name"))),
            };
        }
        doc::expand(s, &|p| lookup(&self.params, p))
    }

    fn input(&mut self, name: &str, spec: &InputSpec) -> Result<usize> {
        let dataset = spec.dataset.as_deref().map(|d| self.text(d)).transpose()?;
        let href = spec.href.as_deref().map(|h| self.text(h)).transpose()?;
        let ds = match (&dataset, &href) {
            (Some(d), _) => self.resolver.dataset(d)?,
            (_, Some(h)) => self.resolver.href(h)?,
            _ => unreachable!(),
        };
        self.inputs.push(InputRef { name: name.to_string(), dataset, href });
        let array = match &spec.array {
            Some(a) => self.text(a)?,
            None => {
                let names = ds.array_names();
                if names.len() != 1 {
                    return Err(err(format!("the dataset has {} arrays ({}): give \"array\"", names.len(), names.join(", "))));
                }
                names[0].clone()
            }
        };
        let schema = ds.schema(&array)?;
        let label = format!("input {name:?}");
        let n = self.add(NodeOp::Input { ds, array }, schema, &label);
        self.raw.insert(name.to_string(), n);
        match &spec.select {
            Some(s) => self.select(n, s, &label),
            None => Ok(n),
        }
    }

    /// A column or axis name, or `$name` for a dimension parameter.
    fn name_param(&self, s: &str) -> Result<String> {
        if s.starts_with('$') { self.text(s) } else { Ok(s.to_string()) }
    }

    /// A select with parameters in its key names and values replaced.
    fn params_in_select(&self, s: &SelectSpec) -> Result<SelectSpec> {
        let val = |v: &Value| -> Result<Value> {
            match v {
                // `$name` and a lone `${path}` keep the value's type
                Value::String(x) if x.starts_with('$') => match x.strip_prefix('$').filter(|n| !n.starts_with(['$', '{'])) {
                    Some(n) => lookup(&self.params, &[n.to_string()]),
                    None => match x.strip_prefix("${").and_then(|r| r.strip_suffix('}')).filter(|r| !r.contains(['{', '}'])) {
                        Some(path) => lookup(&self.params, &path.split('.').map(String::from).collect::<Vec<_>>()),
                        None => Ok(Value::String(self.text(x)?)),
                    },
                },
                v => Ok(v.clone()),
            }
        };
        let mut out = s.clone();
        for (k, v) in &mut out.keys {
            *k = self.name_param(k)?;
            *v = match v {
                // a `values` parameter selects its list
                SelVal::Scalar(x) => match val(x)? {
                    Value::Array(xs) => SelVal::List(xs),
                    x => SelVal::Scalar(x),
                },
                SelVal::List(xs) => {
                    let mut out = Vec::new();
                    for x in xs.iter() {
                        match val(x)? {
                            Value::Array(ys) => out.extend(ys),
                            y => out.push(y),
                        }
                    }
                    SelVal::List(out)
                }
                SelVal::Range(a, b) => SelVal::Range(a.as_ref().map(val).transpose()?, b.as_ref().map(val).transpose()?),
            };
        }
        Ok(out)
    }

    /// Check a `value`, `values`, `dimension` or `array` parameter against its input, and a
    /// value's `after` (ANALYSIS §8.1).
    fn check_param(&self, k: &str, decl: &doc::ParamDecl, inputs: &[(String, InputSpec)]) -> Result<()> {
        let Some(of) = &decl.of else { return Ok(()) };
        let (inp, dim) = match decl.ty {
            doc::ParamType::Value | doc::ParamType::Values => {
                of.split_once('.').ok_or_else(|| err(format!("\"of\" is <input>.<column or axis>, not {of:?}")))?
            }
            _ => (of.as_str(), ""),
        };
        // the input may be named by a dataset parameter, and the column by a dimension one
        let inp = match self.raw.get(inp) {
            Some(_) => inp.to_string(),
            None => inputs
                .iter()
                .find(|(_, s)| s.dataset.as_deref().is_some_and(|d| d == format!("${inp}") || d == format!("${{{inp}.id}}")))
                .map(|(n, _)| n.clone())
                .ok_or_else(|| err(format!("\"of\": no input {inp:?}")))?,
        };
        let sch = &self.nodes[self.raw[&inp]].schema;
        let dim = match self.params.get(dim) {
            Some(Value::String(d)) if matches!(decl.ty, doc::ParamType::Value | doc::ParamType::Values) => d.clone(),
            _ => dim.to_string(),
        };
        let v = &self.params[k];
        if decl.ty == doc::ParamType::Array {
            let NodeOp::Input { ds, .. } = &self.nodes[self.raw[&inp]].op else { unreachable!() };
            let (a, names) = (v.as_str().unwrap_or_default(), ds.array_names());
            if !names.iter().any(|n| n == a) {
                return Err(err(format!("{a:?} is not an array of input {inp:?} ({})", names.join(", "))));
            }
            if let Some(want) = decl.categorical {
                let has = ds.schema(a)?.attrs.get("categories").is_some_and(|c| !c.is_null());
                if has != want {
                    let what = if want { "categorical (with \"categories\")" } else { "a quantity (without \"categories\")" };
                    return Err(err(format!("parameter {k:?}: array {a:?} of input {inp:?} is not {what}")));
                }
            }
            return Ok(());
        }
        if decl.ty == doc::ParamType::Dimension {
            let d = v.as_str().unwrap_or_default();
            if sch.catalog.column(d).is_none() && sch.axis(d).is_none() {
                return Err(err(format!("{d:?} is neither a catalog column nor an axis of input {inp:?}")));
            }
            return Ok(());
        }
        let each = match v {
            Value::Array(xs) => xs.clone(),
            v => vec![v.clone()],
        };
        for v in &each {
            let test = format!("{} = {}", quote(&dim), json_lit(v)?);
            let found = if sch.catalog.column(&dim).is_some() {
                matching(&test, catalog_cols(&sch.catalog)?, sch.catalog.rows, &self.params)?
            } else if let Some(i) = sch.axis(&dim) {
                let a = &sch.axes[i];
                matching(&test, vec![(dim.clone(), Col::from_column(&a.values)?)], a.len(), &self.params)?
            } else {
                return Err(err(format!("{dim:?} is neither a catalog column nor an axis of input {inp:?}")));
            };
            if found.is_empty() {
                return Err(err(format!("{v} is not a value of {dim:?} in input {inp:?}")));
            }
        }
        if let Some(b) = &decl.after {
            let w = &self.params[b];
            if !value_after(v, w) {
                return Err(err(format!("{v} must come after {w}, the value of {b:?}")));
            }
        }
        Ok(())
    }

    fn operand(&self, of: &Option<String>) -> Result<usize> {
        match of {
            Some(n) => self.names.get(n).copied().ok_or_else(|| err(format!("no input or step named {n:?}"))),
            None => self.current.ok_or_else(|| err("there is no current value (the analysis has several inputs): give \"of\"")),
        }
    }

    fn step(&mut self, op: &Op, label: &str) -> Result<usize> {
        match op {
            Op::Select(s) => {
                let n = self.operand(&s.of)?;
                self.select(n, s, label)
            }
            Op::Calculate(c) => self.calc(c, false, label),
            Op::Mask(c) => self.calc(c, true, label),
            Op::Cast(c) => {
                let n = self.operand(&c.of)?;
                self.cast(n, c, label)
            }
            Op::Reduce(r) => {
                let src = self.operand(&r.of)?;
                let mut r = r.clone();
                let names = |v: &mut Option<Vec<String>>| -> Result<()> {
                    for x in v.iter_mut().flatten() {
                        *x = self.name_param(x)?;
                    }
                    Ok(())
                };
                names(&mut r.over)?;
                names(&mut r.by)?;
                r.axis = r.axis.as_deref().map(|a| self.name_param(a)).transpose()?;
                // `dimension`: a catalog column (reduced over) or an axis (reduced along)
                if let Some(dim) = r.dimension.take() {
                    let dim = self.name_param(&dim)?;
                    let sch = &self.nodes[src].schema;
                    if sch.catalog.column(&dim).is_some() {
                        // the columns that describe its values go with it, or each group
                        // would hold one entry
                        let mut over = dependents(&sch.catalog, &dim);
                        over.insert(0, dim);
                        r.over = Some(over);
                    } else if sch.axis(&dim).is_some() {
                        r.axis = Some(dim);
                    } else {
                        return Err(err(format!("{dim:?} is neither a catalog column nor an axis")));
                    }
                }
                let r = &r;
                let (how, agg, weights, schema) = super::reduce::build(&self.nodes[src].schema, r, &self.params)?;
                let min_count = r.min_count.unwrap_or(0);
                Ok(self.add(NodeOp::Reduce { src, how, agg, weights, min_count }, schema, label))
            }
            Op::Project(p) => {
                let src = self.operand(&p.of)?;
                self.project(src, p, label)
            }
        }
    }

    fn project(&mut self, src: usize, p: &ProjectSpec, label: &str) -> Result<usize> {
        let p =
            &ProjectSpec { to: self.text(p.to.trim())?, crosswalk: p.crosswalk.as_deref().map(|c| self.text(c)).transpose()?, ..p.clone() };
        let sch = &self.nodes[src].schema;
        let to = p.to.trim();
        let grid = if to == "domain" {
            None
        } else if let Some(name) = to.strip_prefix("grid(").and_then(|x| x.strip_suffix(')')) {
            Some(self.nodes[self.named(name.trim())?].schema.grid.clone())
        } else if to.starts_with(&format!("{}:", crate::grid::FINGERPRINT_SCHEME)) {
            Some(self.resolver.grid(to)?)
        } else {
            Some(self.resolver.dataset(to)?.grid())
        };
        let xw = match &grid {
            Some(g) if p.crosswalk.is_some() || !same_grid(&sch.grid, g) => {
                self.resolver.crosswalk(&sch.grid, g, p.crosswalk.as_deref())?
            }
            _ => None,
        };
        let (proj, schema) = super::project::build(sch, p, grid, xw)?;
        Ok(self.add(NodeOp::Project { src, proj }, schema, label))
    }

    fn select(&mut self, src: usize, s: &SelectSpec, label: &str) -> Result<usize> {
        let s = &self.params_in_select(s)?;
        let sch = self.nodes[src].schema.clone();
        let mut entries: Vec<usize> = (0..sch.catalog.rows).collect();
        let mut drop_cols = Vec::new();
        let mut axes: Vec<AxisSel> = sch.axes.iter().map(|a| AxisSel::Keep((0..a.len()).collect())).collect();
        let cat = catalog_cols(&sch.catalog)?;
        for (k, v) in &s.keys {
            let in_cat = sch.catalog.column(k).is_some();
            let ax = sch.axis(k);
            match (in_cat, ax) {
                (true, Some(_)) => return Err(err(format!("{k:?} is both a catalog column and an axis"))),
                (false, None) => return Err(err(format!("{k:?} is neither a catalog column nor an axis"))),
                (true, None) => {
                    let keep = match key_expr(k, v)? {
                        Some(e) => matching(&e, cat.clone(), sch.catalog.rows, &self.params)?,
                        None => vec![],
                    };
                    entries.retain(|e| keep.binary_search(e).is_ok());
                    if let SelVal::Scalar(x) = v {
                        if entries.is_empty() {
                            return Err(err(format!("no entry has {k} = {x}")));
                        }
                        drop_cols.push(k.clone());
                        drop_cols.extend(dependents(&sch.catalog, k));
                    }
                }
                (false, Some(i)) => {
                    let a = &sch.axes[i];
                    let col = Col::from_column(&a.values)?;
                    let keep = match key_expr(k, v)? {
                        Some(e) => matching(&e, vec![(k.clone(), col)], a.len(), &self.params)?,
                        None => vec![],
                    };
                    axes[i] = match v {
                        SelVal::Scalar(x) => match keep.as_slice() {
                            [p] => AxisSel::Drop(*p),
                            [] => return Err(err(format!("axis {k:?} has no position {x}"))),
                            _ => return Err(err(format!("axis {k:?} has several positions {x}"))),
                        },
                        _ => AxisSel::Keep(keep),
                    };
                }
            }
        }
        if let Some(w) = &s.where_ {
            let keep = matching(w, cat, sch.catalog.rows, &self.params)?;
            entries.retain(|e| keep.binary_search(e).is_ok());
        }
        let cells = match (&s.cells, &s.windows, &s.bbox) {
            (Some(c), _, _) => {
                if matches!(*sch.grid, Grid::Regular(_)) {
                    return Err(err("on a regular grid, cells are [[y0, y1], [x0, x1]] windows"));
                }
                let n = sch.grid.spatial_shape(0)[0];
                if let Some(bad) = c.iter().find(|&&i| i as usize >= n) {
                    return Err(err(format!("cell {bad} is out of range (the grid has {n})")));
                }
                Some(CellSel::Cells(c.iter().map(|&i| i as usize).collect()))
            }
            (_, Some(w), _) => {
                if !matches!(*sch.grid, Grid::Regular(_)) {
                    return Err(err("windows need a regular grid: give cell indexes"));
                }
                Some(CellSel::Windows(w.clone()))
            }
            (_, _, Some(b)) => Some(CellSel::Bbox(*b)),
            _ => None,
        };
        if s.cells.is_some() as u8 + s.windows.is_some() as u8 + s.bbox.is_some() as u8 > 1 {
            return Err(err("give one of \"cells\" and \"bbox\""));
        }
        let mut schema = sch.clone();
        let mut catalog = sch.catalog.take(&entries);
        catalog.columns.retain(|c| !drop_cols.contains(&c.name));
        schema.catalog = catalog;
        let mut new_axes = Vec::new();
        let mut chunks = vec![sch.chunks[0]];
        for (i, a) in axes.iter().enumerate() {
            if let AxisSel::Keep(p) = a {
                new_axes.push(take_axis(&sch.axes[i], p));
                chunks.push(sch.chunks[1 + i]);
            }
        }
        chunks.extend_from_slice(&sch.chunks[1 + sch.axes.len()..]);
        schema.axes = new_axes;
        schema.chunks = chunks;
        Ok(self.add(NodeOp::Select { src, entries, axes, cells }, schema, label))
    }

    fn cast(&mut self, src: usize, c: &CastSpec, label: &str) -> Result<usize> {
        let dtype = DType::parse(&c.dtype)?;
        let mut schema = self.nodes[src].schema.clone();
        let fill = match &c.fill {
            Some(f) => Some(Scalar::from_json(f)?.for_dtype(dtype)?),
            None if schema.dtype == dtype => schema.fill,
            None => default_fill(dtype),
        };
        schema.dtype = dtype;
        schema.fill = fill;
        Ok(self.add(NodeOp::Cast { src, saturate: c.saturate }, schema, label))
    }

    fn calc(&mut self, c: &Calc, mask: bool, label: &str) -> Result<usize> {
        let body = if mask { format!("where(({}), value)", c.expr) } else { c.expr.clone() };
        let srcs: Vec<&str> = c.lets.iter().map(|(_, e)| e.as_str()).chain([body.as_str()]).collect();
        for (n, _) in &c.lets {
            if self.names.contains_key(n) {
                return Err(err(format!("let name {n:?} is already an input or step name")));
            }
        }
        // operands, in order of first appearance (for mask, the current value first)
        let mut refs: Vec<Ref> = Vec::new();
        if mask {
            refs.push(Ref::Name("value".into()));
        }
        for s in &srcs {
            let e = expr::parse(s)?;
            let mut found = Vec::new();
            e.walk(&mut |x| match x {
                Expr::Name(n, _) if n == "value" || self.names.contains_key(n) => found.push(Ref::Name(n.clone())),
                Expr::Select(n, sels, _) => found.push(Ref::Select(n.clone(), sels.clone())),
                _ => {}
            });
            for r in found {
                let k = self.ref_key(&r)?;
                if !refs.iter().any(|x| self.ref_key(x).ok().as_ref() == Some(&k)) {
                    refs.push(r);
                }
            }
        }
        let mut operands = Vec::new();
        let mut keys = Vec::new();
        for r in &refs {
            let n = match r {
                Ref::Name(n) => self.named(n)?,
                Ref::Select(n, sels) => {
                    let src = self.named(n)?;
                    let spec = self.selector_spec(sels)?;
                    self.select(src, &spec, &format!("{label}: {n}[...]"))?
                }
            };
            operands.push(n);
            keys.push(self.ref_key(r)?);
        }
        if operands.is_empty() {
            return Err(err("the expression uses no input or step"));
        }
        let aligned = align(&operands.iter().map(|&n| &self.nodes[n].schema).collect::<Vec<_>>(), &c.align)?;
        let mut scope = CalcScope { b: self, keys: &keys, operands: &operands, aligned: &aligned, leaves: vec![] };
        let prog = eval::bind(&c.lets, &body, &mut scope)?;
        let leaves = scope.leaves;
        let dtype = match prog.body.ty {
            Ty::Bool => DType::Bool,
            Ty::Int | Ty::Null => DType::Int64,
            Ty::Float => DType::Float64,
            t => return Err(err(format!("the expression gives {} values: a result is bool, int64 or float64", t.name()))),
        };
        let fill = operands
            .iter()
            .map(|&n| &self.nodes[n].schema)
            .find(|s| s.dtype == dtype && s.fill.is_some())
            .map_or_else(|| default_fill(dtype), |s| s.fill);
        let first = &self.nodes[operands[0]].schema;
        let biggest = operands.iter().map(|&n| &self.nodes[n].schema).max_by_key(|s| s.shape(0).iter().product::<usize>()).unwrap();
        let mut chunks = vec![biggest.chunks[0]];
        for a in &aligned.axes {
            let c = operands
                .iter()
                .map(|&n| &self.nodes[n].schema)
                .find_map(|s| s.axis(&a.name).map(|i| s.chunks[1 + i]))
                .unwrap_or(a.len())
                .clamp(1, a.len().max(1));
            chunks.push(c);
        }
        chunks.extend_from_slice(&biggest.chunks[1 + biggest.axes.len()..]);
        let schema = Schema {
            grid: first.grid.clone(),
            dtype,
            fill,
            catalog: aligned.catalog,
            axes: aligned.axes,
            levels: operands.iter().map(|&n| self.nodes[n].schema.levels).min().unwrap(),
            chunks,
            attrs: Value::Object(Map::new()),
            overview: None,
        };
        let maps = operands.iter().zip(aligned.maps).map(|(&node, (entries, axes))| OperandMap { node, entries, axes }).collect();
        Ok(self.add(NodeOp::Calc { operands: maps, leaves, prog }, schema, label))
    }

    fn named(&self, n: &str) -> Result<usize> {
        if n == "value" {
            return self.current.ok_or_else(|| err("there is no current value (the analysis has several inputs)"));
        }
        self.names.get(n).copied().ok_or_else(|| err(format!("no input or step named {n:?}")))
    }

    /// The literal value of a selector argument.
    fn sel_value(&self, e: &Expr) -> Result<Value> {
        match e {
            Expr::Lit(l, _) => Ok(lit_json(l)),
            Expr::Param(p, _) => Ok(lit_json(&param(&self.params, p)?)),
            _ => Err(err("a selector value is a literal")),
        }
    }

    fn selector_spec(&self, sels: &[Selector]) -> Result<SelectSpec> {
        let mut spec = SelectSpec::default();
        for s in sels {
            let name = match &s.name {
                Name::Plain(n) => n.clone(),
                Name::Param(p) => match param(&self.params, p)? {
                    Lit::Str(s) => s,
                    _ => return Err(err(format!("${} is not a dimension name", p.join(".")))),
                },
            };
            let v = match &s.cond {
                SelCond::Eq(e) => SelVal::Scalar(self.sel_value(e)?),
                SelCond::In(v) => {
                    let mut xs = Vec::new();
                    for e in v {
                        match e {
                            Expr::Param(p, _) => xs.extend(param_items(&self.params, p)?.iter().map(lit_json)),
                            _ => xs.push(self.sel_value(e)?),
                        }
                    }
                    SelVal::List(xs)
                }
                SelCond::Between(a, b) => SelVal::Range(Some(self.sel_value(a)?), Some(self.sel_value(b)?)),
            };
            spec.keys.push((name, v));
        }
        Ok(spec)
    }

    /// Identifies an operand reference: the same name and selectors read the same operand.
    fn ref_key(&self, r: &Ref) -> Result<String> {
        Ok(match r {
            Ref::Name(n) => n.clone(),
            Ref::Select(n, sels) => format!("{n}{:?}", self.selector_spec(sels)?.keys),
        })
    }
}

/// The default fill value of a dtype (ANALYSIS §7.2): the minimum for integers, NaN for floats.
pub fn default_fill(dtype: DType) -> Option<Scalar> {
    Some(match dtype {
        DType::Bool => return None,
        DType::Float32 | DType::Float64 => Scalar::Float(f64::NAN),
        DType::UInt8 | DType::UInt16 | DType::UInt32 | DType::UInt64 => Scalar::UInt(0),
        DType::Int8 => Scalar::Int(i8::MIN as i64),
        DType::Int16 => Scalar::Int(i16::MIN as i64),
        DType::Int32 => Scalar::Int(i32::MIN as i64),
        DType::Int64 => Scalar::Int(i64::MIN),
    })
}

pub(super) fn take_axis(a: &Axis, p: &[usize]) -> Axis {
    let mut a = a.clone();
    a.values = a.values.take(p);
    a.values_ref = None;
    a.bounds = a.bounds.map(|(s, e)| (s.take(p), e.take(p)));
    a.bounds_ref = None;
    a
}

struct CalcScope<'a, 'b> {
    b: &'a Builder<'b>,
    keys: &'a [String],
    operands: &'a [usize],
    aligned: &'a Aligned,
    leaves: Vec<LeafSrc>,
}

impl CalcScope<'_, '_> {
    fn leaf(&mut self, src: LeafSrc, ty: Ty) -> Leaf {
        let same = |a: &LeafSrc, b: &LeafSrc| match (a, b) {
            (LeafSrc::Operand(x), LeafSrc::Operand(y))
            | (LeafSrc::Axis(x), LeafSrc::Axis(y))
            | (LeafSrc::Catalog(x), LeafSrc::Catalog(y)) => x == y,
            (LeafSrc::Cell, LeafSrc::Cell) => true,
            _ => false,
        };
        let index = self.leaves.iter().position(|l| same(l, &src)).unwrap_or_else(|| {
            self.leaves.push(src);
            self.leaves.len() - 1
        });
        Leaf { index, ty }
    }

    fn operand_leaf(&mut self, key: &str) -> Result<Leaf> {
        let i = self.keys.iter().position(|k| k == key).ok_or_else(|| err(format!("unknown operand {key}")))?;
        let ty = Ty::of_dtype(self.b.nodes[self.operands[i]].schema.dtype);
        Ok(self.leaf(LeafSrc::Operand(i), ty))
    }
}

impl Scope for CalcScope<'_, '_> {
    fn name(&mut self, name: &str) -> Result<Option<Leaf>> {
        if name == "value" || self.b.names.contains_key(name) {
            return self.operand_leaf(name).map(Some);
        }
        if name == "cell" {
            if matches!(*self.operands.first().map(|&n| self.b.nodes[n].schema.grid.clone()).unwrap(), Grid::Regular(_)) {
                return Err(err("cell is the cell index of an irregular grid"));
            }
            return Ok(Some(self.leaf(LeafSrc::Cell, Ty::Int)));
        }
        Ok(None)
    }

    fn dotted(&mut self, a: &str, b: &str) -> Result<Option<Leaf>> {
        match a {
            "axis" => {
                let i = self.aligned.axes.iter().position(|x| x.name == b).ok_or_else(|| err(format!("no axis {b:?}")))?;
                let ty = Ty::of_column(&self.aligned.axes[i].values.ty)
                    .ok_or_else(|| err(format!("axis {b:?} can't be used in an expression")))?;
                Ok(Some(self.leaf(LeafSrc::Axis(i), ty)))
            }
            "catalog" => {
                let i =
                    self.aligned.catalog.columns.iter().position(|c| c.name == b).ok_or_else(|| err(format!("no catalog column {b:?}")))?;
                let ty = Ty::of_column(&self.aligned.catalog.columns[i].ty)
                    .ok_or_else(|| err(format!("catalog column {b:?} can't be used in an expression")))?;
                Ok(Some(self.leaf(LeafSrc::Catalog(i), ty)))
            }
            _ => Ok(None),
        }
    }

    fn select(&mut self, name: &str, sels: &[Selector], _pos: expr::Pos) -> Result<Leaf> {
        let k = self.b.ref_key(&Ref::Select(name.to_string(), sels.to_vec()))?;
        self.operand_leaf(&k)
    }

    fn param(&self, path: &[String]) -> Result<Lit> {
        param(&self.b.params, path)
    }

    fn param_items(&self, path: &[String]) -> Result<Vec<Lit>> {
        param_items(&self.b.params, path)
    }
}

// ---------------------------------------------------------------------------------------
// alignment (ANALYSIS §5)
// ---------------------------------------------------------------------------------------

/// Per axis of an operand: the output axis, and the operand's position for each output position.
pub type AxisMaps = Vec<(usize, Vec<usize>)>;

pub struct Aligned {
    pub catalog: Table,
    pub axes: Vec<Axis>,
    /// Per operand: its entry for each output entry, and (output axis, positions) per axis.
    pub maps: Vec<(Vec<usize>, AxisMaps)>,
}

fn same_grid(a: &Grid, b: &Grid) -> bool {
    if std::ptr::eq(a, b) {
        return true;
    }
    match (a, b) {
        (Grid::Subset(x), Grid::Subset(y)) => same_grid(&x.grid, &y.grid) && x.indexes == y.indexes,
        (Grid::Subset(_), _) | (_, Grid::Subset(_)) => false,
        (Grid::Regular(x), Grid::Regular(y)) if x.fingerprint.is_none() && y.fingerprint.is_none() => {
            x.crs == y.crs
                && x.transform == y.transform
                && x.shape == y.shape
                && x.mask(0).ok().flatten().is_none()
                && y.mask(0).ok().flatten().is_none()
        }
        _ => a.fingerprint().is_some() && a.fingerprint() == b.fingerprint() && a.spatial_shape(0) == b.spatial_shape(0),
    }
}

pub fn align(ops: &[&Schema], opts: &Align) -> Result<Aligned> {
    for s in &ops[1..] {
        if !same_grid(&ops[0].grid, &s.grid) {
            return Err(err("the operands are on different grids: project one of them first"));
        }
    }
    // entries
    let has_cat: Vec<bool> = ops.iter().map(|s| !s.catalog.columns.is_empty()).collect();
    let with_cat: Vec<usize> = (0..ops.len()).filter(|&i| has_cat[i]).collect();
    let key_cols: Vec<String> = match &opts.on {
        Some(on) => {
            for c in on {
                for &i in &with_cat {
                    if ops[i].catalog.column(c).is_none() {
                        return Err(err(format!("operand {} has no catalog column {c:?}", i + 1)));
                    }
                }
            }
            on.clone()
        }
        None => match with_cat.first() {
            Some(&f) => ops[f]
                .catalog
                .columns
                .iter()
                .map(|c| c.name.clone())
                .filter(|n| with_cat.iter().all(|&i| ops[i].catalog.column(n).is_some()))
                .collect(),
            None => vec![],
        },
    };
    let op_keys: Vec<Option<Vec<Vec<Key>>>> = ops
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if !has_cat[i] || key_cols.is_empty() {
                return Ok(None);
            }
            let cols: Vec<Vec<Key>> = key_cols.iter().map(|c| column_keys(s.catalog.column(c).unwrap())).collect::<Result<_>>()?;
            Ok(Some((0..s.catalog.rows).map(|r| cols.iter().map(|c| c[r].clone()).collect()).collect()))
        })
        .collect::<Result<_>>()?;
    // many-to-many: a key value with several entries in two operands
    let mut counts: HashMap<&Vec<Key>, Vec<usize>> = HashMap::new();
    for (i, k) in op_keys.iter().enumerate() {
        if let Some(k) = k {
            let mut c: HashMap<&Vec<Key>, usize> = HashMap::new();
            for row in k {
                *c.entry(row).or_default() += 1;
            }
            for (row, n) in c {
                if n > 1 {
                    counts.entry(row).or_default().push(i);
                }
            }
        }
    }
    let crossing = ops.iter().enumerate().filter(|(i, s)| op_keys[*i].is_none() && s.catalog.rows > 1).count();
    let keyed = op_keys.iter().enumerate().filter(|(i, k)| k.is_some() && ops[*i].catalog.rows > 1).count() > 0;
    if crossing + keyed as usize > 1 && !opts.cross {
        return Err(err(
            "more than one operand has several entries and there are no shared catalog columns to join them on: select entries, or allow the cross product with align: {cross: true}",
        ));
    }
    let mut tuples: Vec<Vec<usize>> = (0..ops[0].catalog.rows).map(|e| vec![e]).collect();
    let mut keyed_by: Option<usize> = op_keys[0].as_ref().map(|_| 0);
    for j in 1..ops.len() {
        let mut next = Vec::new();
        match (&op_keys[j], keyed_by) {
            (Some(kj), Some(f)) => {
                let mut index: HashMap<&Vec<Key>, Vec<usize>> = HashMap::new();
                for (e, k) in kj.iter().enumerate() {
                    if !k.contains(&Key::Null) {
                        index.entry(k).or_default().push(e);
                    }
                }
                for t in &tuples {
                    let k = &op_keys[f].as_ref().unwrap()[t[f]];
                    if let Some(es) = index.get(k) {
                        if let Some(ops2) = counts.get(k)
                            && ops2.len() > 1
                        {
                            return Err(err(format!(
                                "many-to-many join: operands {} have several entries for {}",
                                ops2.iter().map(|i| (i + 1).to_string()).collect::<Vec<_>>().join(" and "),
                                show_key(&key_cols, k)
                            )));
                        }
                        for &e in es {
                            let mut t2 = t.clone();
                            t2.push(e);
                            next.push(t2);
                        }
                    }
                }
            }
            (Some(_), None) => {
                keyed_by = Some(j);
                for t in &tuples {
                    for e in 0..ops[j].catalog.rows {
                        let mut t2 = t.clone();
                        t2.push(e);
                        next.push(t2);
                    }
                }
            }
            (None, _) => {
                for t in &tuples {
                    for e in 0..ops[j].catalog.rows {
                        let mut t2 = t.clone();
                        t2.push(e);
                        next.push(t2);
                    }
                }
            }
        }
        tuples = next;
    }
    // the output catalog: keys, then the other columns in operand order
    let mut columns: Vec<Column> = Vec::new();
    let mut done: Vec<String> = Vec::new();
    for (i, s) in ops.iter().enumerate() {
        let rows: Vec<usize> = tuples.iter().map(|t| t[i]).collect();
        for c in &s.catalog.columns {
            if done.contains(&c.name) || opts.drop.contains(&c.name) {
                continue;
            }
            done.push(c.name.clone());
            let is_key = key_cols.contains(&c.name);
            if !is_key {
                // a column several operands have must agree on matched entries
                let mine = column_keys(c)?;
                for (j, o) in ops.iter().enumerate().skip(i + 1) {
                    if let Some(oc) = o.catalog.column(&c.name) {
                        let theirs = column_keys(oc)?;
                        if tuples.iter().any(|t| mine[t[i]] != theirs[t[j]]) {
                            return Err(err(format!(
                                "catalog column {:?} differs between operands {} and {}: make it a key with align: {{on: [...]}}, or remove it with align: {{drop: [...]}}",
                                c.name,
                                i + 1,
                                j + 1
                            )));
                        }
                    }
                }
            }
            columns.push(c.take(&rows));
        }
    }
    // keys first
    columns.sort_by_key(|c| !key_cols.contains(&c.name));
    let catalog = Table { rows: tuples.len(), columns };
    // axes
    let mut axes: Vec<(Axis, usize, Vec<usize>)> = Vec::new(); // axis, first operand, kept positions there
    for (i, s) in ops.iter().enumerate() {
        for a in &s.axes {
            match axes.iter_mut().find(|(x, _, _)| x.name == a.name) {
                None => axes.push((a.clone(), i, (0..a.len()).collect())),
                Some((x, _, kept)) => {
                    if x.values.ty != a.values.ty {
                        return Err(err(format!(
                            "axis {:?} has type {} in one operand and {} in another",
                            a.name,
                            x.values.ty.name(),
                            a.values.ty.name()
                        )));
                    }
                    let theirs: std::collections::HashSet<Key> = column_keys(&a.values)?.into_iter().collect();
                    let mine = column_keys(&x.values)?;
                    kept.retain(|&p| theirs.contains(&mine[p]));
                }
            }
        }
    }
    let mut maps = Vec::new();
    for (i, s) in ops.iter().enumerate() {
        let entries: Vec<usize> = tuples.iter().map(|t| t[i]).collect();
        let mut am = Vec::new();
        for a in &s.axes {
            let o = axes.iter().position(|(x, _, _)| x.name == a.name).unwrap();
            let (x, _, kept) = &axes[o];
            let mine = column_keys(&x.values)?;
            let mut pos: HashMap<Key, usize> = HashMap::new();
            for (p, k) in column_keys(&a.values)?.into_iter().enumerate() {
                pos.entry(k).or_insert(p);
            }
            am.push((o, kept.iter().map(|&p| pos[&mine[p]]).collect()));
        }
        maps.push((entries, am));
    }
    let axes = axes.into_iter().map(|(a, _, kept)| take_axis(&a, &kept)).collect();
    Ok(Aligned { catalog, axes, maps })
}

fn show_key(cols: &[String], k: &[Key]) -> String {
    cols.iter()
        .zip(k)
        .map(|(c, k)| {
            let v = match k {
                Key::Null => "null".to_string(),
                Key::Bool(b) => b.to_string(),
                Key::Int(i) => i.to_string(),
                Key::Float(f) => f64::from_bits(*f).to_string(),
                Key::Str(s) => format!("{s:?}"),
                Key::Date(d) => super::value::format_date(*d as i64),
                Key::Ts(t) => t.to_string(),
            };
            format!("{c} = {v}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::Data;
    use crate::grid::RegularGrid;
    use crate::table::{ColType, Values};

    /// Hrefs of an analysis on the web are URL references, on Windows too.
    #[test]
    fn hrefs_in_urls() {
        for root in [None, Some(PathBuf::from("https://h.example"))] {
            for base in ["https://h.example/a/b", "https://h.example/a/b/"] {
                let paths = Paths { root: root.clone(), ..Paths::new(base.into(), Arc::new(Grids::none()), None) };
                for (href, want) in [
                    ("p.gulfo", "https://h.example/a/b/p.gulfo"),
                    ("c/p.gulfo", "https://h.example/a/b/c/p.gulfo"),
                    ("../p.gulfo", "https://h.example/a/p.gulfo"),
                    ("/p.gulfo", "https://h.example/p.gulfo"),
                ] {
                    assert_eq!(paths.join(href).unwrap().to_str(), Some(want), "{href} in {base}");
                }
            }
        }
        let paths = Paths::new("https://h.example".into(), Arc::new(Grids::none()), None);
        assert_eq!(paths.join("p.gulfo").unwrap().to_str(), Some("https://h.example/p.gulfo"));
    }

    fn ints(name: &str, v: &[i64]) -> Column {
        Column::new(name, ColType::Prim(DType::Int64), Values::Prim(Data::Int64(v.to_vec())))
    }

    fn schema(grid: &Arc<Grid>, cols: Vec<Column>, rows: usize) -> Schema {
        Schema {
            grid: grid.clone(),
            dtype: DType::Float64,
            fill: None,
            catalog: Table { rows, columns: cols },
            axes: vec![],
            levels: 0,
            chunks: vec![1, 1, 1],
            attrs: Value::Null,
            overview: None,
        }
    }

    #[test]
    fn joins() {
        let g = Arc::new(Grid::Regular(RegularGrid::new("EPSG:32615", [0.0, 1.0, 0.0, 1.0, 0.0, -1.0], (1, 1), None, None).unwrap()));
        let a = schema(&g, vec![ints("s", &[1, 2, 3]), ints("m", &[0, 0, 0])], 3);
        let b = schema(&g, vec![ints("s", &[3, 1, 1]), ints("k", &[5, 6, 7])], 3);
        // one-to-many on s, in a's order; m and k carried
        let r = align(&[&a, &b], &Align::default()).unwrap();
        assert_eq!(r.maps[0].0, vec![0, 0, 2]);
        assert_eq!(r.maps[1].0, vec![1, 2, 0]);
        assert_eq!(r.catalog.names(), vec!["s", "m", "k"]);
        // many-to-many
        let c = schema(&g, vec![ints("s", &[1, 1])], 2);
        assert!(
            align(&[&b, &c], &Align::default())
                .err()
                .unwrap()
                .to_string()
                .contains("many-to-many join: operands 1 and 2 have several entries for s = 1")
        );
        // no shared columns: a cross product needs permission
        let d = schema(&g, vec![ints("t", &[1, 2])], 2);
        assert!(align(&[&a, &d], &Align::default()).err().unwrap().to_string().contains("cross: true"));
        let r = align(&[&a, &d], &Align { cross: true, ..Default::default() }).unwrap();
        assert_eq!((r.maps[0].0.clone(), r.maps[1].0.clone()), (vec![0, 0, 1, 1, 2, 2], vec![0, 1, 0, 1, 0, 1]));
        // one entry broadcasts without permission
        let e = schema(&g, vec![], 1);
        assert_eq!(align(&[&a, &e], &Align::default()).unwrap().catalog.rows, 3);
        // a shared column that differs must be a key or dropped
        let f = schema(&g, vec![ints("s", &[1, 2, 3]), ints("m", &[0, 1, 0])], 3);
        let on = Align { on: Some(vec!["s".into()]), ..Default::default() };
        assert!(align(&[&a, &f], &on).err().unwrap().to_string().contains("\"m\" differs"));
        let r = align(&[&a, &f], &Align { drop: vec!["m".into()], ..on }).unwrap();
        assert_eq!(r.catalog.names(), vec!["s"]);
    }
}
