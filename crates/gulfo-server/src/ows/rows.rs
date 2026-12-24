//! Part of an array as a table: a row per value, beside what it's the value of.

use std::collections::VecDeque;
use std::io::Write;
use std::ops::Range;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use gulfo::Grid;
use gulfo::data::{DType, Data};
use gulfo::library::cell_json;
use gulfo::table::{ColType, Column, Values};
use gulfo_browse::Display;
use gulfo_browse::selection::text;
use serde_json::Value;

use super::blocks::{self, Block};
use super::download::Part;
use super::parallel::{THREADS, each};
use super::params::Params;
use crate::{ApiError, ApiResult, Snapshot, job};

/// The most text a piece of the answer holds.
const PIECE: usize = 1 << 16;
/// Values and labels a thread writes at a time.
const CELLS: usize = 1 << 14;

/// A column that says what values are of: row `i` has its value `i / stride % len`.
pub struct Label {
    pub name: String,
    pub values: Labels,
    stride: usize,
}

/// A column that's given.
#[derive(Clone, Copy, PartialEq)]
pub enum Shown {
    /// One of the labels.
    Label(usize),
    /// One of the value columns.
    Value(usize),
    /// The cells' outlines, which only Parquet has.
    Outline,
}

pub enum Labels {
    Column(Column),
    /// `a * col + b * row + c` at each cell of a grid that isn't upright, whose centres have
    /// too many different coordinates to hold.
    Plane {
        terms: [f64; 3],
        rows: Vec<usize>,
        cols: Vec<usize>,
    },
}

impl Label {
    /// Where the value of a row is.
    pub fn at(&self, row: usize) -> usize {
        let n = match &self.values {
            Labels::Column(c) => c.len(),
            Labels::Plane { rows, cols, .. } => rows.len() * cols.len(),
        };
        row / self.stride % n
    }

    /// Its values in `rows`.
    #[cfg(feature = "parquet")]
    pub fn take(&self, rows: &[usize]) -> Column {
        let at = rows.iter().map(|&i| self.at(i));
        match &self.values {
            Labels::Column(c) => c.take(&at.collect::<Vec<_>>()),
            Labels::Plane { terms, rows, cols } => floats(&self.name, at.map(|i| plane(terms, rows, cols, i)).collect()),
        }
    }
}

fn plane([a, b, c]: &[f64; 3], rows: &[usize], cols: &[usize], i: usize) -> f64 {
    let mid = |i: usize| i as f64 + 0.5;
    a * mid(cols[i % cols.len()]) + b * mid(rows[i / cols.len()]) + c
}

/// A part as rows, in stored order, whose values are read a block at a time.
pub struct Table {
    pub labels: Vec<Label>,
    /// The names of the columns that hold values: `value`, or one per value of the `wide`
    /// axis.
    pub names: Vec<String>,
    /// The columns to give, in order.
    pub shown: Vec<Shown>,
    /// The rows there are, with and without data.
    #[cfg_attr(not(feature = "parquet"), expect(dead_code))]
    pub count: usize,
    /// Rows from one position along each dimension to the next; 0 along the wide one.
    strides: Vec<usize>,
    /// The wide axis, as a dimension.
    wide: Option<usize>,
    /// Whether rows without data are given, too.
    missing: bool,
    /// Whether any column of values is given: without one, nothing is read, and a block is a
    /// range of rows.
    reads: bool,
    /// The units to give values in, if not those they're stored in.
    pub display: Option<Display>,
    pub blocks: Vec<Block>,
}

/// The values of some rows of a table.
pub struct Rows {
    pub first: usize,
    pub count: usize,
    pub data: Data,
    ok: Vec<bool>,
    /// Rows from one value of the wide axis to the next, and how many values it has.
    inner: usize,
    columns: usize,
    /// The value columns that are given.
    shown: Vec<usize>,
    missing: bool,
}

impl Rows {
    /// Where the value of a row of the table and a value column is in the data; None when it's
    /// missing.
    pub fn value(&self, row: usize, column: usize) -> Option<usize> {
        let row = row - self.first;
        let i = (row / self.inner * self.columns + column) * self.inner + row % self.inner;
        self.ok[i].then_some(i)
    }

    /// Whether a row is given: it has data, or those without are asked for.
    pub fn given(&self, row: usize) -> bool {
        self.missing || self.shown.iter().any(|&c| self.value(row, c).is_some())
    }
}

impl Table {
    /// The type values are given in.
    #[cfg(feature = "parquet")]
    pub fn dtype(&self, stored: DType) -> DType {
        match &self.display {
            Some(d) if d.scale != 1.0 && stored != DType::Float32 => DType::Float64,
            _ => stored,
        }
    }

    pub fn new(s: &Snapshot, part: &Part, p: &Params) -> ApiResult<Table> {
        let v = &part.view;
        let sc = &v.schema;
        let display = match p.get("units") {
            None | Some("stored") => None,
            Some("display") => Some(v.display.clone()),
            Some(u) => return Err(ApiError::bad(format!("units must be stored or display, not {u:?}"))),
        };
        let wide = match p.get("wide") {
            None => None,
            Some(w) => {
                let at = sc.axes.iter().position(|a| a.name == w).or_else(|| sc.axes.iter().position(|a| a.name.eq_ignore_ascii_case(w)));
                Some(at.ok_or_else(|| {
                    let axes: Vec<&str> = sc.axes.iter().map(|a| a.name.as_str()).collect();
                    ApiError::bad(format!("wide must be an axis of the array, not {w:?}: there are {}", axes.join(", ")))
                })?)
            }
        };
        let dims = part.dims();
        let mut own: Vec<&str> = if v.cells().is_some() { vec!["cell", "x", "y", "value"] } else { vec!["row", "col", "x", "y", "value"] };
        if part.points.is_some() {
            own.push("point");
        }
        let named = |n: &str| if own.contains(&n) { format!("dim_{n}") } else { n.to_string() };
        // with the dimension each is of, and whether it's of the next one, too
        let mut labels: Vec<(Label, usize, bool)> = vec![];
        let mut add = |name: String, values: Labels, dim: usize| {
            let two = matches!(values, Labels::Plane { .. });
            labels.push((Label { name, values, stride: 1 }, dim, two));
        };
        let mut label = |name: String, values: Column, dim: usize| add(name, Labels::Column(values), dim);
        for c in sc.catalog.columns.iter().filter(|c| !matches!(c.ty, ColType::List(_))) {
            label(named(&c.name), c.take(&part.chosen.entries), 0);
        }
        if sc.catalog.columns.is_empty() && sc.catalog.rows > 1 {
            label("entry".into(), integers("entry", &part.chosen.entries), 0);
        }
        for (i, (a, at)) in sc.axes.iter().zip(&part.chosen.positions).enumerate() {
            if Some(i) != wide {
                label(named(&a.name), a.values.take(at), i + 1);
            }
        }
        let dim = sc.axes.len() + 1;
        // the points' cells are along one dimension
        let along = dim + usize::from(part.points.is_none());
        if let Some(n) = &part.points {
            label("point".into(), integers("point", n), dim);
        }
        if let Grid::Regular(g) = &*sc.grid {
            let (rows, cols) = (&part.spatial[0], &part.spatial[1]);
            let [a, b, c, d, e, f] = g.level_transform(part.level);
            let mid = |i: &usize| *i as f64 + 0.5;
            label("row".into(), integers("row", rows), dim);
            label("col".into(), integers("col", cols), along);
            if part.points.is_some() {
                let centre = |[a, b, c]: [f64; 3]| cols.iter().zip(rows).map(|(k, r)| a * mid(k) + b * mid(r) + c).collect();
                label("x".into(), floats("x", centre([a, b, c])), dim);
                label("y".into(), floats("y", centre([d, e, f])), dim);
            } else if b == 0.0 && d == 0.0 {
                label("x".into(), floats("x", cols.iter().map(|i| a * mid(i) + c).collect()), along);
                label("y".into(), floats("y", rows.iter().map(|i| e * mid(i) + f).collect()), dim);
            } else {
                let plane = |terms| Labels::Plane { terms, rows: rows.clone(), cols: cols.clone() };
                add("x".into(), plane([a, b, c]), dim);
                add("y".into(), plane([d, e, f]), dim);
            }
        } else if let Some((g, only)) = v.cells() {
            let at: Vec<usize> = match only {
                Some(o) => part.spatial[0].iter().map(|&i| o[i]).collect(),
                None => part.spatial[0].clone(),
            };
            let t = g.cell_columns(part.level, Some(&["id", "x", "y"]))?;
            for (n, name) in [("id", "cell"), ("x", "x"), ("y", "y")] {
                if let Some(c) = t.column(n) {
                    let mut c = Column { name: name.into(), ..c.take(&at) };
                    // a cell without geometry has no centre
                    if let Values::Prim(Data::Float64(x)) = &c.values {
                        c.validity = Some(x.iter().map(|x| !x.is_nan()).collect());
                    }
                    label(name.into(), c, dim);
                }
            }
            if p.flag("attributes") || p.get("columns").is_some() {
                let taken: Vec<String> =
                    sc.catalog.names().iter().map(|n| n.to_string()).chain(sc.axes.iter().map(|a| a.name.clone())).collect();
                for c in g.attributes(part.level)?.columns.iter().filter(|c| !matches!(c.ty, ColType::List(_))) {
                    let clash = own.contains(&c.name.as_str()) || taken.contains(&c.name);
                    label(if clash { format!("cell_{}", c.name) } else { c.name.clone() }, c.take(&at), dim);
                }
            }
        }
        let names = match wide {
            None => vec!["value".to_string()],
            Some(w) => {
                let a = &sc.axes[w].values;
                let texts = part.chosen.positions[w].iter().map(|&i| text(&cell_json(a, i)));
                texts.map(|t| if labels.iter().any(|(l, ..)| l.name == t) { format!("value_{t}") } else { t }).collect()
            }
        };
        let shown = match p.get("columns") {
            None => (0..labels.len()).map(Shown::Label).chain((0..names.len()).map(Shown::Value)).collect(),
            Some(t) => {
                let one = |n: &str| {
                    let label = labels.iter().position(|(l, ..)| l.name == n).map(Shown::Label);
                    let outline = || (n == "geometry").then_some(Shown::Outline);
                    label.or_else(|| names.iter().position(|v| v == n).map(Shown::Value)).or_else(outline).ok_or_else(|| {
                        let all: Vec<&str> = labels.iter().map(|(l, ..)| &l.name).chain(&names).map(String::as_str).collect();
                        ApiError::bad(format!("columns: there's no {n:?}; there are {}", all.join(", ")))
                    })
                };
                t.split(',').map(|n| one(n.trim())).collect::<ApiResult<Vec<_>>>()?
            }
        };
        let wide = wide.map(|w| w + 1);
        let reads = shown.iter().any(|c| matches!(c, Shown::Value(_)));
        // without values, there's a row for each combination of what the columns are of
        let of = |d: usize| {
            shown.iter().any(|c| match c {
                Shown::Label(i) => labels[*i].1 == d || labels[*i].2 && labels[*i].1 + 1 == d,
                Shown::Value(_) => true,
                Shown::Outline => d == dim,
            })
        };
        let mut strides = vec![0; dims.len()];
        let mut count = 1;
        for d in (0..dims.len()).rev().filter(|d| Some(*d) != wide && (reads || of(*d))) {
            strides[d] = count;
            count *= dims[d].len();
        }
        let labels = labels.into_iter().map(|(l, d, two)| Label { stride: strides[d + usize::from(two)].max(1), ..l }).collect();
        let most = s.base.cfg.download_block;
        let blocks = match part.points {
            _ if !reads => (0..count).step_by(most).map(|i| std::iter::once(i..(i + most).min(count)).collect()).collect(),
            Some(_) => blocks::in_order(&dims, &[&sc.chunks[..dim], &[1]].concat(), wide, most),
            None => blocks::in_order(&dims, &sc.chunks, wide, most),
        };
        Ok(Table { labels, names, shown, count, strides, wide, missing: p.flag("missing") || !reads, reads, display, blocks })
    }

    /// The rows of a block.
    pub fn read(&self, s: &Snapshot, part: &Part, block: &Block) -> ApiResult<Rows> {
        if !self.reads {
            let data = Data::zeroed(part.view.schema.dtype, 0);
            let (first, count) = (block[0].start, block[0].len());
            return Ok(Rows { first, count, data, ok: vec![], inner: 1, columns: 0, shown: vec![], missing: true });
        }
        let (data, ok) = match part.points {
            Some(_) => part.read_points(s, block)?,
            None => part.read_block(s, part.level, &part.spatial, block).map(|(a, ok)| (a.data, ok))?,
        };
        let data = match self.display.as_ref().filter(|d| d.scale != 1.0) {
            Some(d) => convert(data, d),
            None => data,
        };
        let lens = || block.iter().map(|r| r.len()).enumerate().filter(|(d, _)| Some(*d) != self.wide);
        Ok(Rows {
            first: block.iter().zip(&self.strides).map(|(r, n)| r.start * n).sum(),
            count: lens().map(|(_, n)| n).product(),
            data,
            ok,
            inner: lens().filter(|(d, _)| self.wide.is_none_or(|w| *d > w)).map(|(_, n)| n).product::<usize>().max(1),
            columns: self.names.len(),
            shown: self.shown.iter().filter_map(|c| if let Shown::Value(i) = c { Some(*i) } else { None }).collect(),
            missing: self.missing,
        })
    }
}

/// Values in the units they're shown in, not rounded.
fn convert(data: Data, to: &Display) -> Data {
    match data {
        Data::Float32(mut v) => {
            v.iter_mut().for_each(|x| *x = to.shown(f64::from(*x)) as f32);
            Data::Float32(v)
        }
        Data::Float64(mut v) => {
            v.iter_mut().for_each(|x| *x = to.shown(*x));
            Data::Float64(v)
        }
        d => Data::Float64(d.to_f64().into_iter().map(|x| to.shown(x)).collect()),
    }
}

/// A part's rows as text, CSV or a JSON object per line, read and written a few pieces
/// ahead of what's sent.
pub struct Lines {
    snap: Arc<Snapshot>,
    part: Part,
    table: Table,
    json: bool,
    /// What's before each value in a line.
    before: Vec<Vec<u8>>,
    /// The labels' values as they're written, for those that aren't numbers.
    texts: Vec<Option<Vec<Vec<u8>>>>,
    /// The rows being written, the one that's next, and the block after theirs.
    rows: Option<Rows>,
    row: usize,
    block: usize,
    /// Text that's ready.
    ready: VecDeque<Bytes>,
}

impl Lines {
    pub fn new(s: &Arc<Snapshot>, part: Part, p: &Params, json: bool) -> ApiResult<Lines> {
        let table = Table::new(s, &part, p)?;
        if table.shown.contains(&Shown::Outline) {
            return Err(ApiError::bad("columns: only Parquet has geometry"));
        }
        let name = |c: &Shown| match c {
            Shown::Label(i) => table.labels[*i].name.as_str(),
            Shown::Value(i) => table.names[*i].as_str(),
            Shown::Outline => "geometry",
        };
        let names = || table.shown.iter().map(name);
        let before: Vec<Vec<u8>> = names()
            .enumerate()
            .map(|(i, n)| match json {
                true => format!("{}{}:", if i == 0 { "{" } else { "," }, Value::from(n)).into_bytes(),
                false => if i == 0 { "" } else { "," }.into(),
            })
            .collect();
        let mut out = vec![];
        if !json {
            for (n, b) in names().zip(&before) {
                out.extend(b);
                quoted(&mut out, n);
            }
            out.push(b'\n');
        }
        let written = |l: &Label| match &l.values {
            Labels::Column(c) => written(c, json),
            Labels::Plane { .. } => None,
        };
        let texts = table.labels.iter().map(written).collect();
        let mut l =
            Lines { snap: s.clone(), part, table, json, before, texts, rows: None, row: 0, block: 0, ready: VecDeque::from([out.into()]) };
        // errors are answers until the first bytes are sent
        l.fill()?;
        Ok(l)
    }

    /// Read the next block.
    fn read(&mut self) -> ApiResult<()> {
        self.rows = None;
        let r = self.table.read(&self.snap, &self.part, &self.table.blocks[self.block])?;
        self.row = r.first;
        self.rows = Some(r);
        self.block += 1;
        Ok(())
    }

    /// Write the next rows that are given, if any are left, reading a block when that's due.
    fn fill(&mut self) -> ApiResult<()> {
        if self.rows.is_none() {
            if self.block == self.table.blocks.len() {
                return Ok(());
            }
            self.read()?;
        }
        let Some(r) = &self.rows else { return Ok(()) };
        let end = r.first + r.count;
        let step = (CELLS / self.before.len()).max(1);
        let mut written = 0;
        // sparse rows take a while to add up to a piece
        while self.row < end && written < PIECE {
            self.snap.timed()?;
            let from = |k: usize| (self.row + k * step).min(end);
            let parts = each((end - self.row).div_ceil(step).min(THREADS), |k| Ok(self.text(r, from(k)..from(k + 1))))?;
            self.row = from(parts.len());
            written += parts.iter().map(Vec::len).sum::<usize>();
            self.ready.extend(parts.into_iter().filter(|p| !p.is_empty()).map(Bytes::from));
        }
        if self.row == end {
            self.rows = None;
        }
        Ok(())
    }

    /// Some of the rows that are read, as text.
    fn text(&self, r: &Rows, rows: Range<usize>) -> Vec<u8> {
        let json = self.json;
        let mut text = vec![];
        let out = &mut text;
        for row in rows.filter(|&row| r.given(row)) {
            for (c, b) in self.table.shown.iter().zip(&self.before) {
                out.extend(b);
                let (l, t) = match c {
                    Shown::Label(i) => (&self.table.labels[*i], &self.texts[*i]),
                    Shown::Value(c) => {
                        match r.value(row, *c) {
                            Some(i) => number(out, &r.data, i, json),
                            None => none(out, json),
                        }
                        continue;
                    }
                    Shown::Outline => continue,
                };
                let at = l.at(row);
                match (t, &l.values) {
                    (Some(t), _) => out.extend(&t[at]),
                    (None, Labels::Plane { terms, rows, cols }) => float(out, plane(terms, rows, cols, at), json),
                    (None, Labels::Column(Column { values: Values::Prim(d), validity, .. })) if validity.as_ref().is_none_or(|v| v[at]) => {
                        number(out, d, at, json);
                    }
                    _ => none(out, json),
                }
            }
            out.extend(if json { &b"}\n"[..] } else { b"\n" });
        }
        text
    }

    pub fn body(self) -> Body {
        Body::from_stream(futures_util::stream::try_unfold(self, |mut l| async {
            loop {
                if let Some(mut text) = l.ready.pop_front() {
                    if text.len() > PIECE {
                        l.ready.push_front(text.split_off(PIECE));
                    }
                    // it's compressed on this thread, which others want
                    tokio::task::yield_now().await;
                    return Ok::<_, std::io::Error>(Some((text, l)));
                }
                if l.rows.is_none() && l.block == l.table.blocks.len() {
                    return Ok(None);
                }
                l = job(l.snap.clone(), move |_| l.fill().map(|()| l)).await.map_err(|e| {
                    // too late to answer with it: the client sees the answer break off
                    eprintln!("gulfo-server: a download stopped: {}", e.message);
                    std::io::Error::other(e.message)
                })?;
            }
        }))
    }
}

fn integers(name: &str, v: &[usize]) -> Column {
    let v = v.iter().map(|&i| i as i64).collect();
    Column::new(name, ColType::Prim(DType::Int64), Values::Prim(Data::Int64(v)))
}

fn floats(name: &str, v: Vec<f64>) -> Column {
    Column::new(name, ColType::Prim(DType::Float64), Values::Prim(Data::Float64(v)))
}

fn none(out: &mut Vec<u8>, json: bool) {
    if json {
        out.extend(b"null");
    }
}

/// A column's values as they're written, for one that isn't of numbers.
fn written(c: &Column, json: bool) -> Option<Vec<Vec<u8>>> {
    if matches!(&c.values, Values::Prim(_)) && matches!(c.ty, ColType::Prim(_)) {
        return None;
    }
    let one = |i: usize| {
        let mut out = vec![];
        match cell_json(c, i) {
            v if json => out.extend(v.to_string().bytes()),
            Value::Null => {}
            Value::String(s) => quoted(&mut out, &s),
            v => quoted(&mut out, &v.to_string()),
        }
        out
    };
    Some((0..c.len()).map(one).collect())
}

/// A field of a CSV, in quotes where it needs them. Empty text has them, as nothing is null.
fn quoted(out: &mut Vec<u8>, s: &str) {
    if s.is_empty() || s.contains([',', '"', '\n', '\r']) || s.trim() != s {
        out.push(b'"');
        out.extend(s.replace('"', "\"\"").bytes());
        out.push(b'"');
    } else {
        out.extend(s.bytes());
    }
}

fn float(out: &mut Vec<u8>, x: f64, json: bool) {
    match x {
        _ if x.is_finite() => serde_json::to_writer(out, &x).expect("a number"),
        _ if json => out.extend(b"null"),
        _ if x.is_nan() => out.extend(b"NaN"),
        _ => out.extend(if x > 0.0 { &b"inf"[..] } else { b"-inf" }),
    }
}

/// Write number `i` of `d` with the digits its type needs to be read back the same.
pub fn number(out: &mut Vec<u8>, d: &Data, i: usize, json: bool) {
    match d {
        Data::Float32(v) if v[i].is_finite() => serde_json::to_writer(out, &v[i]).expect("a number"),
        Data::Float32(v) => float(out, v[i].into(), json),
        Data::Float64(v) => float(out, v[i], json),
        Data::Bool(v) => out.extend(if v[i] != 0 { &b"true"[..] } else { b"false" }),
        Data::Int8(v) => write!(out, "{}", v[i]).expect("memory"),
        Data::Int16(v) => write!(out, "{}", v[i]).expect("memory"),
        Data::Int32(v) => write!(out, "{}", v[i]).expect("memory"),
        Data::Int64(v) => write!(out, "{}", v[i]).expect("memory"),
        Data::UInt8(v) => write!(out, "{}", v[i]).expect("memory"),
        Data::UInt16(v) => write!(out, "{}", v[i]).expect("memory"),
        Data::UInt32(v) => write!(out, "{}", v[i]).expect("memory"),
        Data::UInt64(v) => write!(out, "{}", v[i]).expect("memory"),
    }
}
