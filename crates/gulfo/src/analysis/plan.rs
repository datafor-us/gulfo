//! Building an analysis (ANALYSIS §2–§5, §7): datasets and their schemas, the step graph,
//! alignment, and output schemas. Building reads no chunks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::array::Axis;
use crate::collection::Collection;
use crate::crosswalk::Crosswalk;
use crate::data::{DType, NdArray, Scalar};
use crate::error::Result;
use crate::file::{File, Grids};
use crate::grid::Grid;
use crate::library::Library;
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
            attrs: Value::Object(Map::new()),
            overview: None,
        })
    }

    fn read(&self, array: &str, idx: &[Vec<usize>], level: usize) -> Result<NdArray> {
        self.read_positions(array, idx, level)
    }

    fn attrs(&self) -> Value {
        Value::Object(Map::new())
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
    /// The crosswalk named (a library record's href, or a path relative to the analysis
    /// file), else the one listed between grids `a` and `b` in either direction; None when
    /// none is.
    fn crosswalk(&self, a: &Arc<Grid>, b: &Arc<Grid>, name: Option<&str>) -> Result<Option<Crosswalk>>;
}

/// Opens files (`.gulfo`) and collections (`.gulfoc`) on the filesystem, relative to `base`,
/// and library ids in `library`.
pub struct Paths {
    pub base: PathBuf,
    pub grids: Arc<Grids>,
    pub library: Option<Arc<Library>>,
}

impl Paths {
    fn open(&self, p: &Path) -> Result<Arc<dyn Dataset>> {
        if p.extension().is_some_and(|e| e == "gulfoc") {
            Ok(Arc::new(Collection::open(p, self.grids.clone())?))
        } else {
            Ok(Arc::new(File::open(p, &self.grids)?))
        }
    }
}

impl Resolver for Paths {
    fn dataset(&self, id: &str) -> Result<Arc<dyn Dataset>> {
        let lib = self.library.as_ref().ok_or_else(|| err(format!("dataset {id:?}: no library to look it up in")))?;
        let (p, _) = lib.dataset_by_id(id)?.ok_or_else(|| err(format!("no dataset {id:?} in the library")))?;
        self.open(&p)
    }

    fn href(&self, href: &str) -> Result<Arc<dyn Dataset>> {
        if href.contains("://") {
            return Err(err(format!("href {href:?}: URLs are not supported here")));
        }
        self.open(&self.base.join(href))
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
            return open(&self.base.join(n)).map(Some);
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
    /// Where it comes from, for messages: an input name or a step.
    pub label: String,
}

pub struct Output {
    pub name: String,
    pub node: usize,
    pub decimals: Option<i64>,
}

/// A built analysis: nodes in dependency order, and outputs.
pub struct Analysis {
    pub doc: Document,
    pub nodes: Vec<Node>,
    pub outputs: Vec<Output>,
    pub hash: String,
}

impl Analysis {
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
                NodeOp::Select { src, .. } | NodeOp::Cast { src, .. } | NodeOp::Reduce { src, .. } | NodeOp::Project { src, .. } => vec![*src],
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
    params: Map<String, Value>,
    nodes: Vec<Node>,
    names: HashMap<String, usize>,
    current: Option<usize>,
}

/// Build an analysis from a document. `params` gives parameter values; declared defaults
/// fill in the rest.
pub fn build(doc: Document, resolver: &dyn Resolver, params: &Map<String, Value>) -> Result<Analysis> {
    let mut values = Map::new();
    for (k, _) in params {
        if !doc.params.iter().any(|(n, _)| n == k) {
            return Err(err(format!("unknown parameter {k:?}")));
        }
    }
    for (k, decl) in &doc.params {
        match params.get(k).or(decl.default.as_ref()) {
            Some(v) => {
                doc::check_literal(decl, v).map_err(|m| err(format!("parameter {k:?}: {m}")))?;
                values.insert(k.clone(), v.clone());
            }
            None => return Err(err(format!("parameter {k:?} has no value and no default"))),
        }
    }
    let mut b = Builder { resolver, params: values, nodes: vec![], names: HashMap::new(), current: None };
    for (name, spec) in &doc.inputs {
        let at = format!("/inputs/{name}");
        let n = b.input(name, spec).map_err(|e| context(&doc, &at, e))?;
        b.names.insert(name.clone(), n);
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
    let mut outputs = Vec::new();
    for (name, o) in &doc.outputs {
        let at = format!("/outputs/{name}");
        let r: Result<Output> = (|| {
            let mut n = match &o.from {
                Some(f) => *b.names.get(f).ok_or_else(|| err(format!("no input or step named {f:?}")))?,
                None => b.current.ok_or_else(|| err("there is no current value: give \"from\""))?,
            };
            if let Some(dt) = &o.dtype {
                n = b.cast(
                    n,
                    &CastSpec { of: None, dtype: dt.clone(), fill: o.fill.clone(), saturate: o.saturate },
                    &format!("output {name:?}"),
                )?;
            }
            let passthrough = matches!(b.nodes[n].op, NodeOp::Input { .. } | NodeOp::Select { .. });
            let s = &mut b.nodes[n].schema;
            match &o.attrs {
                Some(a) => s.attrs = Value::Object(a.clone()),
                None if !passthrough => s.attrs = Value::Object(Map::new()),
                None => {}
            }
            if let Some(ov) = &o.overview {
                s.overview = Some(ov.clone());
            }
            if let Some(c) = &o.chunks {
                if c.len() != s.ndim() || c.contains(&0) {
                    return Err(err(format!("chunks needs {} positive sizes", s.ndim())));
                }
                s.chunks = c.iter().map(|&x| x as usize).collect();
            }
            Ok(Output { name: name.clone(), node: n, decimals: o.decimals })
        })();
        outputs.push(r.map_err(|e| context(&doc, &at, e))?);
    }
    let canon = doc.canonical(&|k| {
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
    let nodes = b.nodes;
    Ok(Analysis { doc, nodes, outputs, hash })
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

    fn function(&mut self, name: &str, args: &[Expr]) -> Result<Option<Leaf>> {
        let Some(k) = self.functions.iter().position(|(f, a, _)| {
            f == name && matches!(args, [Expr::Name(n, _)] if n == a)
        }) else {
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
    let v = params.get(&path[0]).ok_or_else(|| err(format!("undefined parameter ${}", path[0])))?;
    if path.len() > 1 {
        return Err(err(format!("${{{}}}: dataset parameters are not supported here", path.join("."))));
    }
    Ok(match v {
        Value::Bool(b) => Lit::Bool(*b),
        Value::Number(n) => n.as_i64().map_or_else(|| Lit::Float(n.as_f64().unwrap_or(f64::NAN)), Lit::Int),
        Value::String(s) => Lit::Str(s.clone()),
        _ => return Err(err(format!("parameter ${} is not a literal", path[0]))),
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
        self.nodes.push(Node { op, schema, label: label.to_string() });
        self.nodes.len() - 1
    }

    fn input(&mut self, name: &str, spec: &InputSpec) -> Result<usize> {
        let ds = match (&spec.dataset, &spec.href) {
            (Some(d), _) if d.starts_with('$') => return Err(err(format!("dataset parameter {d}: not supported yet"))),
            (Some(d), _) => self.resolver.dataset(d)?,
            (_, Some(h)) => self.resolver.href(h)?,
            _ => unreachable!(),
        };
        let array = match &spec.array {
            Some(a) => a.clone(),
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
        match &spec.select {
            Some(s) => self.select(n, s, &label),
            None => Ok(n),
        }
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
            Some(g) if p.crosswalk.is_some() || !same_grid(&sch.grid, g) => self.resolver.crosswalk(&sch.grid, g, p.crosswalk.as_deref())?,
            _ => None,
        };
        let (proj, schema) = super::project::build(sch, p, grid, xw)?;
        Ok(self.add(NodeOp::Project { src, proj }, schema, label))
    }

    fn select(&mut self, src: usize, s: &SelectSpec, label: &str) -> Result<usize> {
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
                SelCond::In(v) => SelVal::List(v.iter().map(|e| self.sel_value(e)).collect::<Result<_>>()?),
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
            x.crs == y.crs && x.transform == y.transform && x.shape == y.shape && x.mask(0).ok().flatten().is_none() && y.mask(0).ok().flatten().is_none()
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
