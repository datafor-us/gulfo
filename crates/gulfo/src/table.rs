//! Table BLOBs (SPEC §2.5): small columnar tables encoded with Gulfo's chunk codecs.
//!
//! Layout: `[u32 n][zstd(JSON header), n bytes][part bytes ...]`. Columns are stored one
//! after another; each column's parts repeat per row group, in group order.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::codecs::{self, Pipeline, pack_bits, unpack_bits};
use crate::container::{parse_json, zstd_decompress};
use crate::data::{DType, Data, Scalar, with_data};
use crate::error::{Result, bail, format_err};
use crate::jcs;

/// A column type.
#[derive(Clone, Debug, PartialEq)]
pub enum ColType {
    /// bool, integers and floats.
    Prim(DType),
    Date32,
    /// Unit s, ms, us or ns.
    Timestamp(String),
    Duration(String),
    String,
    Binary,
    Null,
    List(Box<ColType>),
}

impl ColType {
    /// The type two columns share when one of them is null, or a list of nulls, where the
    /// other has values: the other's type.
    pub fn unify_null(a: &ColType, b: &ColType) -> Option<ColType> {
        match (a, b) {
            _ if a == b => Some(a.clone()),
            (ColType::Null, t) | (t, ColType::Null) => Some(t.clone()),
            (ColType::List(x), ColType::List(y)) => Some(ColType::List(Box::new(ColType::unify_null(x, y)?))),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Result<ColType> {
        if let Some(inner) = s.strip_prefix("list<").and_then(|r| r.strip_suffix('>')) {
            return Ok(ColType::List(Box::new(ColType::parse(inner)?)));
        }
        for (prefix, ts) in [("timestamp[", true), ("duration[", false)] {
            if let Some(unit) = s.strip_prefix(prefix).and_then(|r| r.strip_suffix(']')) {
                if !matches!(unit, "s" | "ms" | "us" | "ns") {
                    bail!("unknown time unit in {s:?}");
                }
                return Ok(if ts { ColType::Timestamp(unit.into()) } else { ColType::Duration(unit.into()) });
            }
        }
        Ok(match s {
            "date32" => ColType::Date32,
            "string" => ColType::String,
            "binary" => ColType::Binary,
            "null" => ColType::Null,
            _ => ColType::Prim(DType::parse(s).map_err(|_| format_err(format!("unknown table column type {s:?}")))?),
        })
    }

    pub fn name(&self) -> String {
        match self {
            ColType::Prim(d) => d.name().into(),
            ColType::Date32 => "date32".into(),
            ColType::Timestamp(u) => format!("timestamp[{u}]"),
            ColType::Duration(u) => format!("duration[{u}]"),
            ColType::String => "string".into(),
            ColType::Binary => "binary".into(),
            ColType::Null => "null".into(),
            ColType::List(c) => format!("list<{}>", c.name()),
        }
    }

    /// The stored element type of a primitive-like column.
    fn physical(&self) -> Option<DType> {
        match self {
            ColType::Prim(DType::Bool) => Some(DType::UInt8),
            ColType::Prim(d) => Some(*d),
            ColType::Date32 => Some(DType::Int32),
            ColType::Timestamp(_) | ColType::Duration(_) => Some(DType::Int64),
            _ => None,
        }
    }
}

/// A column's values. Lengths are per row; null rows hold an empty value or zero.
#[derive(Clone, Debug, PartialEq)]
pub enum Values {
    /// Primitive values; bool as `Data::Bool`, date32 as int32, timestamps and durations as int64.
    Prim(Data),
    /// Strings (UTF-8) and binary.
    Bytes {
        lens: Vec<i32>,
        data: Vec<u8>,
    },
    List {
        lens: Vec<i32>,
        child: Box<Values>,
    },
    Null(usize),
}

impl Values {
    pub fn len(&self) -> usize {
        match self {
            Values::Prim(d) => d.len(),
            Values::Bytes { lens, .. } | Values::List { lens, .. } => lens.len(),
            Values::Null(n) => *n,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn empty(ty: &ColType) -> Values {
        match ty {
            ColType::Null => Values::Null(0),
            ColType::String | ColType::Binary => Values::Bytes { lens: vec![], data: vec![] },
            ColType::List(c) => Values::List { lens: vec![], child: Box::new(Values::empty(c)) },
            ColType::Prim(DType::Bool) => Values::Prim(Data::Bool(vec![])),
            t => Values::Prim(Data::filled(t.physical().unwrap(), 0, crate::data::Scalar::Int(0))),
        }
    }

    /// Null values (or lists of them) as `to`, for `n` rows of type `from`.
    fn cast_null(self, from: &ColType, to: &ColType, n: usize) -> Result<Values> {
        Ok(match (self, from, to) {
            (v, f, t) if f == t => v,
            (Values::Null(_), _, ColType::Prim(DType::Bool)) => Values::Prim(Data::Bool(vec![0; n])),
            (Values::Null(_), _, ColType::String | ColType::Binary) => Values::Bytes { lens: vec![0; n], data: vec![] },
            (Values::Null(_), _, ColType::List(c)) => Values::List { lens: vec![0; n], child: Box::new(Values::empty(c)) },
            (Values::Null(_), _, t) => Values::Prim(Data::filled(t.physical().unwrap(), n, crate::data::Scalar::Int(0))),
            (Values::List { lens, child }, ColType::List(f), ColType::List(t)) => {
                let k = child.len();
                if matches!(*child, Values::Null(_)) && k > 0 {
                    bail!("lists may not hold nulls");
                }
                Values::List { lens, child: Box::new(child.cast_null(f, t, k)?) }
            }
            _ => bail!("cannot cast {} to {}", from.name(), to.name()),
        })
    }

    pub(crate) fn append(&mut self, other: Values) -> Result<()> {
        match (self, other) {
            (Values::Prim(a), Values::Prim(b)) => append_data(a, b)?,
            (Values::Bytes { lens, data }, Values::Bytes { lens: l2, data: d2 }) => {
                lens.extend(l2);
                data.extend(d2);
            }
            (Values::List { lens, child }, Values::List { lens: l2, child: c2 }) => {
                lens.extend(l2);
                child.append(*c2)?;
            }
            (Values::Null(n), Values::Null(m)) => *n += m,
            _ => bail!("cannot concatenate columns of different types"),
        }
        Ok(())
    }

    /// Offsets (length n+1) from lengths.
    pub fn offsets(lens: &[i32]) -> Vec<usize> {
        let mut out = Vec::with_capacity(lens.len() + 1);
        let mut s = 0usize;
        out.push(0);
        for &l in lens {
            s += l.max(0) as usize;
            out.push(s);
        }
        out
    }

    /// Values as int64 for integer-like columns.
    #[allow(clippy::unnecessary_cast)] // the macro covers int64 too
    pub fn as_i64(&self) -> Option<Vec<i64>> {
        match self {
            Values::Prim(d) if !d.dtype().is_float() => Some(with_data!(d, v => v.iter().map(|&x| x as i64).collect())),
            _ => None,
        }
    }

    /// Values as f64 for numeric columns.
    pub fn as_f64(&self) -> Option<Vec<f64>> {
        match self {
            Values::Prim(d) => Some((0..d.len()).map(|i| d.get_f64(i)).collect()),
            _ => None,
        }
    }

    /// String values (nulls read as empty).
    pub fn as_strings(&self) -> Option<Vec<String>> {
        match self {
            Values::Bytes { lens, data } => {
                let o = Values::offsets(lens);
                Some((0..lens.len()).map(|i| String::from_utf8_lossy(&data[o[i]..o[i + 1]]).into_owned()).collect())
            }
            _ => None,
        }
    }

    /// Rows `idx` of these values.
    pub fn take(&self, idx: &[usize]) -> Values {
        match self {
            Values::Prim(d) => Values::Prim(with_data!(d, v => {
                let out: Vec<_> = idx.iter().map(|&i| v[i]).collect();
                rewrap(d, out)
            })),
            Values::Bytes { lens, data } => {
                let o = Values::offsets(lens);
                let mut nl = Vec::with_capacity(idx.len());
                let mut nd = Vec::new();
                for &i in idx {
                    nl.push(lens[i]);
                    nd.extend_from_slice(&data[o[i]..o[i + 1]]);
                }
                Values::Bytes { lens: nl, data: nd }
            }
            Values::List { lens, child } => {
                let o = Values::offsets(lens);
                let mut nl = Vec::with_capacity(idx.len());
                let mut ci = Vec::new();
                for &i in idx {
                    nl.push(lens[i]);
                    ci.extend(o[i]..o[i + 1]);
                }
                Values::List { lens: nl, child: Box::new(child.take(&ci)) }
            }
            Values::Null(_) => Values::Null(idx.len()),
        }
    }
}

/// Wrap a vector in the same `Data` variant as `like`.
fn rewrap<T: 'static>(like: &Data, v: Vec<T>) -> Data {
    use std::any::Any;
    let b: Box<dyn Any> = Box::new(v);
    match like {
        Data::Bool(_) => Data::Bool(*b.downcast().unwrap()),
        Data::Int8(_) => Data::Int8(*b.downcast().unwrap()),
        Data::Int16(_) => Data::Int16(*b.downcast().unwrap()),
        Data::Int32(_) => Data::Int32(*b.downcast().unwrap()),
        Data::Int64(_) => Data::Int64(*b.downcast().unwrap()),
        Data::UInt8(_) => Data::UInt8(*b.downcast().unwrap()),
        Data::UInt16(_) => Data::UInt16(*b.downcast().unwrap()),
        Data::UInt32(_) => Data::UInt32(*b.downcast().unwrap()),
        Data::UInt64(_) => Data::UInt64(*b.downcast().unwrap()),
        Data::Float32(_) => Data::Float32(*b.downcast().unwrap()),
        Data::Float64(_) => Data::Float64(*b.downcast().unwrap()),
    }
}

fn append_data(a: &mut Data, b: Data) -> Result<()> {
    use Data as D;
    match (a, b) {
        (D::Bool(x), D::Bool(y)) | (D::UInt8(x), D::UInt8(y)) => x.extend(y),
        (D::Int8(x), D::Int8(y)) => x.extend(y),
        (D::Int16(x), D::Int16(y)) => x.extend(y),
        (D::Int32(x), D::Int32(y)) => x.extend(y),
        (D::Int64(x), D::Int64(y)) => x.extend(y),
        (D::UInt16(x), D::UInt16(y)) => x.extend(y),
        (D::UInt32(x), D::UInt32(y)) => x.extend(y),
        (D::UInt64(x), D::UInt64(y)) => x.extend(y),
        (D::Float32(x), D::Float32(y)) => x.extend(y),
        (D::Float64(x), D::Float64(y)) => x.extend(y),
        _ => bail!("cannot concatenate columns of different types"),
    }
    Ok(())
}

/// A named column.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: ColType,
    /// Time zone of a timestamp column.
    pub tz: Option<String>,
    /// Per-row validity; `None` when every row is valid.
    pub validity: Option<Vec<bool>>,
    pub values: Values,
    /// Column metadata (SPEC §2.7): `description`, `units`.
    pub attrs: Map<String, Value>,
}

impl Column {
    /// A null column (or list of nulls) as type `ty`; null rows become null slots of `ty`.
    fn cast_null(&mut self, ty: &ColType, rows: usize) -> Result<()> {
        let values = std::mem::replace(&mut self.values, Values::Null(0));
        if self.ty == ColType::Null {
            self.validity = Some(vec![false; rows]);
        }
        self.values = values.cast_null(&self.ty, ty, rows)?;
        self.ty = ty.clone();
        Ok(())
    }

    pub fn new(name: impl Into<String>, ty: ColType, values: Values) -> Column {
        Column { name: name.into(), ty, tz: None, validity: None, values, attrs: Map::new() }
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_valid(&self, i: usize) -> bool {
        self.ty != ColType::Null && self.validity.as_ref().is_none_or(|v| v[i])
    }

    pub fn null_count(&self) -> usize {
        match (&self.ty, &self.validity) {
            (ColType::Null, _) => self.len(),
            (_, Some(v)) => v.iter().filter(|b| !**b).count(),
            _ => 0,
        }
    }

    /// The smallest and largest non-null values (SPEC §2.5) in their JSON form: numbers and
    /// `fill_value` strings for numeric and `bool` columns, integers for date and time
    /// columns, strings (compared by UTF-8 bytes) for `string` columns. `Ok(None)` for types
    /// without statistics, `[null, null]` when there are no values.
    pub fn stats(&self) -> Option<(Value, Value)> {
        let valid = self.validity.as_deref();
        match (&self.ty, &self.values) {
            (ColType::Prim(_) | ColType::Date32 | ColType::Timestamp(_) | ColType::Duration(_), Values::Prim(d)) => {
                Some(d.min_max(valid).map_or((Value::Null, Value::Null), |(a, b)| (a.to_json(), b.to_json())))
            }
            (ColType::String, Values::Bytes { lens, data }) => {
                let o = Values::offsets(lens);
                let mut it = (0..lens.len()).filter(|&i| valid.is_none_or(|m| m[i])).map(|i| &data[o[i]..o[i + 1]]);
                let Some(first) = it.next() else { return Some((Value::Null, Value::Null)) };
                let (lo, hi) = it.fold((first, first), |(lo, hi), x| (lo.min(x), hi.max(x)));
                let s = |b: &[u8]| Value::String(String::from_utf8_lossy(b).into_owned());
                Some((s(lo), s(hi)))
            }
            _ => None,
        }
    }

    pub fn take(&self, idx: &[usize]) -> Column {
        let validity = self.validity.as_ref().map(|v| idx.iter().map(|&i| v[i]).collect::<Vec<bool>>()).filter(|v| v.iter().any(|b| !b));
        Column {
            name: self.name.clone(),
            ty: self.ty.clone(),
            tz: self.tz.clone(),
            validity,
            values: self.values.take(idx),
            attrs: self.attrs.clone(),
        }
    }
}

/// A decoded table.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Table {
    pub rows: usize,
    pub columns: Vec<Column>,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }

    pub fn names(&self) -> Vec<&str> {
        self.columns.iter().map(|c| c.name.as_str()).collect()
    }

    pub fn take(&self, idx: &[usize]) -> Table {
        Table { rows: idx.len(), columns: self.columns.iter().map(|c| c.take(idx)).collect() }
    }

    /// Rows of several tables with the same columns, one after another.
    pub fn concat(tables: &[Table]) -> Result<Table> {
        let Some(first) = tables.first() else { return Ok(Table::default()) };
        let mut out = first.clone();
        for t in &tables[1..] {
            if t.names() != out.names() {
                bail!("cannot concatenate tables with different columns");
            }
            for (a, b) in out.columns.iter_mut().zip(&t.columns) {
                let mut b = std::borrow::Cow::Borrowed(b);
                if a.ty != b.ty {
                    // a null column (or list of nulls) takes the other side's type
                    let Some(ty) = ColType::unify_null(&a.ty, &b.ty) else {
                        bail!("column {:?}: {} and {}", a.name, a.ty.name(), b.ty.name());
                    };
                    if a.ty != ty {
                        a.cast_null(&ty, out.rows)?;
                    }
                    if b.ty != ty {
                        b.to_mut().cast_null(&ty, t.rows)?;
                    }
                    if a.tz.is_none() {
                        a.tz = b.tz.clone();
                    }
                }
                let va = a.validity.take().unwrap_or_else(|| vec![true; out.rows]);
                let vb = b.validity.clone().unwrap_or_else(|| vec![true; t.rows]);
                let v: Vec<bool> = va.into_iter().chain(vb).collect();
                a.validity = if v.iter().all(|b| *b) { None } else { Some(v) };
                a.values.append(b.values.clone())?;
            }
            out.rows += t.rows;
        }
        Ok(out)
    }

    /// Hex SHA-256 of the table's content, independent of pipelines and row groups (SPEC §2.5).
    pub fn digest(&self) -> Result<String> {
        let mut cols = Vec::new();
        let mut parts: Vec<Data> = Vec::new();
        for c in &self.columns {
            let nulls = c.ty != ColType::Null && c.null_count() > 0;
            column_parts(c, nulls, &mut parts);
            let mut o = json!({"name": c.name, "type": c.ty.name()});
            if nulls {
                o["nulls"] = Value::Bool(true);
            }
            cols.push(o);
        }
        let mut h = Sha256::new();
        h.update(jcs::canonical(&json!({"rows": self.rows, "columns": cols}))?.as_bytes());
        for p in parts {
            let b = p.to_le_bytes();
            h.update((b.len() as u64).to_le_bytes());
            h.update(&b);
        }
        Ok(hex(&h.finalize()))
    }
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A column's parts as the encoder writes them (SPEC §2.5): validity bits when it has
/// nulls, then lengths and values, with null rows as empty or zero.
fn column_parts(c: &Column, nulls: bool, out: &mut Vec<Data>) {
    let all;
    let valid = match (&c.validity, nulls) {
        (_, false) => None,
        (Some(v), true) => Some(v.as_slice()),
        (None, true) => {
            all = vec![true; c.len()];
            Some(all.as_slice())
        }
    };
    if let Some(v) = valid {
        out.push(Data::UInt8(pack_bits(v)));
    }
    value_parts(&c.values, &c.ty, valid, out);
}

fn value_parts(v: &Values, ty: &ColType, valid: Option<&[bool]>, out: &mut Vec<Data>) {
    let ok = |i: usize| valid.is_none_or(|m| m[i]);
    match (v, ty) {
        (Values::Null(_), _) => {}
        (Values::List { lens, child }, ColType::List(ct)) => {
            let nl: Vec<i32> = lens.iter().enumerate().map(|(i, &l)| if ok(i) { l } else { 0 }).collect();
            out.push(Data::Int32(nl));
            if valid.is_some() {
                let o = Values::offsets(lens);
                let idx: Vec<usize> = (0..lens.len()).filter(|&i| ok(i)).flat_map(|i| o[i]..o[i + 1]).collect();
                value_parts(&child.take(&idx), ct, None, out);
            } else {
                value_parts(child, ct, None, out);
            }
        }
        (Values::Bytes { lens, data }, _) => {
            let o = Values::offsets(lens);
            let nl: Vec<i32> = lens.iter().enumerate().map(|(i, &l)| if ok(i) { l } else { 0 }).collect();
            let mut nd = Vec::new();
            for i in 0..lens.len() {
                if ok(i) {
                    nd.extend_from_slice(&data[o[i]..o[i + 1]]);
                }
            }
            out.push(Data::Int32(nl));
            out.push(Data::UInt8(nd));
        }
        (Values::Prim(d), _) => {
            let mut d = match d {
                Data::Bool(b) => Data::UInt8(b.clone()),
                d => d.clone(),
            };
            if let Some(m) = valid {
                with_data!(&mut d, v => {
                    for (i, &k) in m.iter().enumerate() {
                        if !k {
                            v[i] = Default::default();
                        }
                    }
                });
            }
            out.push(d);
        }
        _ => {}
    }
}

const ZLEVEL: i32 = 9;

fn part_candidates(a: &Data, core: bool) -> Vec<Pipeline> {
    use codecs::Step::*;
    let p = |f: Vec<codecs::Step>, s: codecs::Step, c: Vec<codecs::Step>| Pipeline { filters: f, serializer: s, compressors: c };
    let size = a.dtype().size();
    if size == 1 {
        return vec![p(vec![], Bytes, vec![Zstd { level: ZLEVEL }])];
    }
    let mut out = Vec::new();
    if core {
        // core steps only (SPEC §5)
        if a.dtype().is_int() {
            out.push(p(vec![Delta { axis: 0 }], Bytes, vec![Shuffle { element_size: size }, Zstd { level: ZLEVEL }]));
        }
    } else if a.dtype().is_int() {
        out.push(p(vec![Delta { axis: 0 }], Pcodec { level: 8 }, vec![]));
        out.push(p(vec![], Pcodec { level: 8 }, vec![]));
    } else {
        if let Some(e) = codecs::detect_decimal_exponent(a) {
            out.push(p(vec![Decimal { exponent: e, mask: true }], Pcodec { level: 8 }, vec![]));
        }
        out.push(p(vec![], Pcodec { level: 8 }, vec![]));
    }
    out.push(p(vec![], Bytes, vec![Shuffle { element_size: size }, Zstd { level: ZLEVEL }]));
    out.push(p(vec![], Bytes, vec![Zstd { level: ZLEVEL }]));
    out
}

/// Encode a table BLOB payload (SPEC §2.5). With `group_rows` (and more rows than that),
/// each column's parts repeat per group of that many rows, and columns that have
/// statistics get them per group.
pub fn encode(t: &Table, group_rows: Option<usize>) -> Result<Vec<u8>> {
    encode_with(t, group_rows, false, false)
}

/// `encode` for a writer: with core steps only when it is core-only (SPEC §5).
pub(crate) fn encode_for(w: &crate::container::Writer, t: &Table, group_rows: Option<usize>) -> Result<Vec<u8>> {
    encode_with(t, group_rows, false, w.core_only())
}

/// `encode`, with column statistics also for a table of one group when `stats` is set,
/// and with core steps only (no `pcodec`) when `core` is set.
pub fn encode_with(t: &Table, group_rows: Option<usize>, stats: bool, core: bool) -> Result<Vec<u8>> {
    if group_rows == Some(0) {
        bail!("group_rows must be positive");
    }
    let n = t.rows;
    let grouped = group_rows.filter(|&g| n > g);
    let mut cols = Vec::new();
    let mut data: Vec<u8> = Vec::new();
    for c in &t.columns {
        if c.len() != n {
            bail!("column {:?} has {} rows, table has {n}", c.name, c.len());
        }
        let pieces: Vec<Column> = match grouped {
            Some(g) => (0..n).step_by(g).map(|s| c.take(&(s..(s + g).min(n)).collect::<Vec<_>>())).collect(),
            None => vec![c.clone()],
        };
        let nulls = c.ty != ColType::Null && c.null_count() > 0;
        let mut parts = Vec::new();
        // statistics per row group, for readers that fetch only some groups
        let stats: Option<Vec<(Value, Value)>> = if grouped.is_some() || stats { pieces.iter().map(Column::stats).collect() } else { None };
        for piece in &pieces {
            // every group has a validity part when the column has nulls anywhere
            let mut raw = Vec::new();
            column_parts(piece, nulls, &mut raw);
            for a in raw {
                if a.is_empty() {
                    parts.push(json!([0, [{"name": "bytes"}]]));
                    continue;
                }
                let cands = part_candidates(&a, core);
                let (i, b) = codecs::encode_best(&a, &[a.len()], &cands, codecs::Selection::Smallest, cands.len() - 1, false)?;
                parts.push(json!([b.len(), cands[i].to_json()]));
                data.extend_from_slice(&b);
            }
        }
        let mut o = json!({"name": c.name, "type": c.ty.name(), "parts": parts});
        if nulls {
            o["nulls"] = Value::Bool(true);
        }
        if let (ColType::Timestamp(_), Some(tz)) = (&c.ty, &c.tz) {
            o["tz"] = Value::String(tz.clone());
        }
        if let Some(st) = stats {
            let (lo, hi): (Vec<Value>, Vec<Value>) = st.into_iter().unzip();
            o["stats"] = json!({"min": lo, "max": hi});
        }
        if !c.attrs.is_empty() {
            o["attrs"] = Value::Object(c.attrs.clone());
        }
        cols.push(o);
    }
    let mut h = json!({"rows": n, "columns": cols});
    if let Some(g) = grouped {
        h["group_rows"] = json!(g);
    }
    let header = codecs::zstd_compress(&crate::container::dumps_ordered(&h), ZLEVEL);
    let mut out = Vec::with_capacity(4 + header.len() + data.len());
    out.extend_from_slice(&(header.len() as u32).to_le_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(&data);
    Ok(out)
}

struct Parts<'a> {
    parts: &'a [(usize, Pipeline)],
    buf: &'a [u8],
    i: usize,
    pos: usize,
}

impl Parts<'_> {
    fn take(&mut self, dtype: DType, count: usize) -> Result<Data> {
        let Some((len, p)) = self.parts.get(self.i) else { bail!("table column has too few parts") };
        if self.pos + len > self.buf.len() {
            bail!("truncated table part");
        }
        let b = &self.buf[self.pos..self.pos + len];
        self.i += 1;
        self.pos += len;
        if count == 0 {
            return Ok(Data::filled(dtype, 0, crate::data::Scalar::Int(0)));
        }
        codecs::decode(b, p, dtype, &[count])
    }

    fn lens(&mut self, n: usize) -> Result<Vec<i32>> {
        match self.take(DType::Int32, n)? {
            Data::Int32(v) => {
                if v.iter().any(|&x| x < 0) {
                    bail!("negative length in table column");
                }
                Ok(v)
            }
            _ => unreachable!(),
        }
    }
}

fn decode_values(p: &mut Parts, ty: &ColType, n: usize) -> Result<Values> {
    Ok(match ty {
        ColType::Null => Values::Null(n),
        ColType::List(ct) => {
            let lens = p.lens(n)?;
            let total = *Values::offsets(&lens).last().unwrap();
            Values::List { lens, child: Box::new(decode_values(p, ct, total)?) }
        }
        ColType::String | ColType::Binary => {
            let lens = p.lens(n)?;
            let total = *Values::offsets(&lens).last().unwrap();
            let Data::UInt8(data) = p.take(DType::UInt8, total)? else { unreachable!() };
            if *ty == ColType::String && std::str::from_utf8(&data).is_err() {
                bail!("string column is not UTF-8");
            }
            Values::Bytes { lens, data }
        }
        ColType::Prim(DType::Bool) => {
            let Data::UInt8(v) = p.take(DType::UInt8, n)? else { unreachable!() };
            Values::Prim(Data::Bool(v.into_iter().map(|x| (x != 0) as u8).collect()))
        }
        t => Values::Prim(p.take(t.physical().unwrap(), n)?),
    })
}

/// Decode a table BLOB payload.
pub fn decode(b: &[u8]) -> Result<Table> {
    decode_columns(b, None)
}

/// A table header (SPEC §2.5): what a reader needs to fetch some columns of some groups.
#[derive(Clone, Debug)]
pub struct Header {
    pub rows: usize,
    /// Row count of each group.
    pub groups: Vec<usize>,
    pub columns: Vec<ColumnHeader>,
    /// Where the column parts start in the payload.
    pub data_start: usize,
}

#[derive(Clone, Debug)]
pub struct ColumnHeader {
    pub name: String,
    /// None for a type this reader doesn't know; such a column is skipped.
    pub ty: Option<ColType>,
    pub nulls: bool,
    pub tz: Option<String>,
    pub attrs: Map<String, Value>,
    /// (byte length, pipeline) of every part, group by group.
    pub parts: Vec<(usize, Pipeline)>,
    /// Per-group (min, max) statistics, when the header has them.
    pub stats: Option<Vec<(Value, Value)>>,
    /// Offset of the column's first part in the payload.
    pub start: usize,
}

impl ColumnHeader {
    /// Byte range in the payload of group `g`'s parts.
    pub fn group_range(&self, g: usize, n_groups: usize) -> (usize, usize) {
        let k = self.parts.len() / n_groups.max(1);
        let lo: usize = self.parts[..g * k].iter().map(|p| p.0).sum();
        let len: usize = self.parts[g * k..(g + 1) * k].iter().map(|p| p.0).sum();
        (self.start + lo, self.start + lo + len)
    }
}

impl Header {
    pub fn column(&self, name: &str) -> Option<&ColumnHeader> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// The groups whose `[min, max]` statistics of column `name` can meet `[lo, hi]` (every
    /// group when the column has none).
    pub fn groups_meeting(&self, name: &str, lo: f64, hi: f64) -> Vec<usize> {
        let all = (0..self.groups.len()).collect();
        let Some(st) = self.column(name).and_then(|c| c.stats.as_ref()) else { return all };
        let num = |v: &Value| match v {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => Scalar::from_json(&Value::String(s.clone())).ok().map(|x| x.as_f64()),
            _ => None,
        };
        (0..self.groups.len())
            .filter(|&g| match (num(&st[g].0), num(&st[g].1)) {
                (Some(a), Some(b)) => a <= hi && b >= lo,
                _ => !st[g].0.is_null(),
            })
            .collect()
    }
}

/// Parse a table header from the start of a payload (`b` may hold just the header).
pub fn read_header(b: &[u8]) -> Result<Header> {
    if b.len() < 4 {
        bail!("truncated table header");
    }
    let hn = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
    if 4 + hn > b.len() {
        bail!("truncated table header");
    }
    let text = zstd_decompress(&b[4..4 + hn])?;
    let h = parse_json(&text)?;
    if let Some(f) = crate::compat::unsupported(&h, false).into_iter().next() {
        bail!("table needs unsupported feature {f:?}");
    }
    let rows = h.get("rows").and_then(Value::as_u64).ok_or_else(|| format_err("table header has no rows"))? as usize;
    let groups: Vec<usize> = match h.get("group_rows") {
        None | Some(Value::Null) => vec![rows],
        Some(g) => match g.as_u64() {
            Some(g) if g > 0 && (g as usize) < rows => {
                // every group lists its parts in the header: no more groups than header bytes
                if rows.div_ceil(g as usize) > text.len() {
                    bail!("table header has more row groups than it can describe");
                }
                (0..rows).step_by(g as usize).map(|s| (g as usize).min(rows - s)).collect()
            }
            _ => bail!("group_rows must be between 0 and rows (exclusive)"),
        },
    };
    let ng = groups.len();
    let mut pos = 4 + hn;
    let mut columns = Vec::new();
    for c in h.get("columns").and_then(Value::as_array).ok_or_else(|| format_err("table header has no columns"))? {
        let name = c.get("name").and_then(Value::as_str).ok_or_else(|| format_err("table column has no name"))?.to_string();
        let ty = ColType::parse(c.get("type").and_then(Value::as_str).ok_or_else(|| format_err("table column has no type"))?).ok();
        let nulls = c.get("nulls").and_then(Value::as_bool).unwrap_or(false);
        let mut parts = Vec::new();
        for p in c.get("parts").and_then(Value::as_array).ok_or_else(|| format_err("table column has no parts"))? {
            let len = p.get(0).and_then(Value::as_u64).ok_or_else(|| format_err("bad table part"))? as usize;
            // a column of unknown type is skipped, so its pipelines needn't be readable
            let pipe = match &ty {
                Some(_) => Pipeline::from_json(p.get(1).ok_or_else(|| format_err("bad table part"))?)?,
                None => Pipeline::default(),
            };
            parts.push((len, pipe));
        }
        if parts.len() % ng != 0 {
            bail!("column {name:?}: {} parts in {ng} groups", parts.len());
        }
        let size = parts.iter().try_fold(0usize, |a, p| a.checked_add(p.0)).ok_or_else(|| format_err("bad table part"))?;
        let stats = match c.get("stats") {
            Some(st) => {
                let get = |k: &str| st.get(k).and_then(Value::as_array).filter(|v| v.len() == ng);
                match (get("min"), get("max")) {
                    (Some(lo), Some(hi)) => Some(lo.iter().cloned().zip(hi.iter().cloned()).collect()),
                    _ => bail!("column {name:?}: stats need one min and max per group"),
                }
            }
            None => None,
        };
        let attrs = c.get("attrs").and_then(Value::as_object).cloned().unwrap_or_default();
        let tz = c.get("tz").and_then(Value::as_str).map(String::from);
        columns.push(ColumnHeader { name, ty, nulls, tz, attrs, parts, stats, start: pos });
        pos = pos.checked_add(size).ok_or_else(|| format_err("bad table part"))?;
    }
    let max = crate::container::limits().table_bytes;
    if rows.checked_mul(8 * columns.len()).is_none_or(|n| n > max) {
        bail!("table of {rows} rows and {} columns exceeds the limit of {max} bytes", columns.len());
    }
    Ok(Header { rows, groups, columns, data_start: 4 + hn })
}

/// Decode only the columns named in `names` (all of them with None), in table order; the
/// others are skipped without decompressing them. Names the table lacks are ignored, and so
/// are columns of unknown types.
pub fn decode_columns(b: &[u8], names: Option<&[&str]>) -> Result<Table> {
    let h = read_header(b)?;
    let end = h.columns.last().map_or(h.data_start, |c| c.start + c.parts.iter().map(|p| p.0).sum::<usize>());
    if end != b.len() {
        bail!("table payload has {} bytes, its header describes {end}", b.len());
    }
    let all: Vec<usize> = (0..h.groups.len()).collect();
    decode_groups(b, &h, names, &all)
}

/// Decode groups `groups` (ascending) of the columns named in `names` (all with None). `b` is
/// the payload, or anything that holds the bytes of those groups at their payload offsets.
pub fn decode_groups(b: &[u8], h: &Header, names: Option<&[&str]>, groups: &[usize]) -> Result<Table> {
    let ng = h.groups.len();
    let rows: usize = groups.iter().map(|&g| h.groups[g]).sum();
    let mut columns = Vec::new();
    for c in &h.columns {
        let Some(ty) = &c.ty else { continue };
        if names.is_some_and(|n| !n.contains(&c.name.as_str())) {
            continue;
        }
        let k = c.parts.len() / ng.max(1);
        let mut validity: Vec<bool> = Vec::new();
        let mut values = Values::empty(ty);
        for &g in groups {
            let n = h.groups[g];
            let (lo, hi) = c.group_range(g, ng);
            if hi > b.len() {
                bail!("truncated table column {:?}", c.name);
            }
            let gp = &c.parts[g * k..(g + 1) * k];
            let mut p = Parts { parts: gp, buf: &b[lo..hi], i: 0, pos: 0 };
            if c.nulls {
                let Data::UInt8(bits) = p.take(DType::UInt8, n.div_ceil(8))? else { unreachable!() };
                validity.extend(unpack_bits(&bits, n)?);
            }
            values.append(decode_values(&mut p, ty, n)?)?;
            if p.i != gp.len() {
                bail!("column {:?}: {} parts, {} used", c.name, gp.len(), p.i);
            }
        }
        let validity = if c.nulls && validity.iter().any(|v| !v) { Some(validity) } else { None };
        columns.push(Column { name: c.name.clone(), ty: ty.clone(), tz: c.tz.clone(), validity, values, attrs: c.attrs.clone() });
    }
    Ok(Table { rows, columns })
}

/// The column `name` of `t`, which must have type `ty` (SPEC §2.5: auxiliary tables).
pub fn require<'a>(t: &'a Table, name: &str, ty: &ColType) -> Result<&'a Column> {
    let c = t.column(name).ok_or_else(|| format_err(format!("table has no column {name:?}")))?;
    if &c.ty != ty {
        bail!("table column {name:?} has type {}, expected {}", c.ty.name(), ty.name());
    }
    if c.null_count() > 0 {
        bail!("table column {name:?} has nulls");
    }
    Ok(c)
}

/// An auxiliary table of one column (SPEC §2.5).
pub fn single(name: &str, d: Data) -> Table {
    let rows = d.len();
    Table { rows, columns: vec![Column::new(name, ColType::Prim(d.dtype()), Values::Prim(d))] }
}

/// Encode an auxiliary table of int64 columns, `names` over the row-major `values`.
pub fn encode_i64(names: &[String], values: &[i64], core: bool) -> Result<Vec<u8>> {
    let k = names.len();
    let rows = values.len().checked_div(k).unwrap_or(0);
    let columns = names
        .iter()
        .enumerate()
        .map(|(j, n)| {
            Column::new(n.clone(), ColType::Prim(DType::Int64), Values::Prim(Data::Int64((0..rows).map(|i| values[i * k + j]).collect())))
        })
        .collect();
    encode_with(&Table { rows, columns }, None, false, core)
}

/// Decode an auxiliary table of int64 columns `names` into row-major values.
pub fn decode_i64(b: &[u8], names: &[String]) -> Result<Vec<i64>> {
    let t = decode_columns(b, Some(&names.iter().map(String::as_str).collect::<Vec<_>>()))?;
    let cols = names.iter().map(|n| require(&t, n, &ColType::Prim(DType::Int64))).collect::<Result<Vec<_>>>()?;
    let mut out = vec![0i64; t.rows * names.len()];
    for (j, c) in cols.iter().enumerate() {
        let Values::Prim(Data::Int64(v)) = &c.values else { unreachable!() };
        for (i, &x) in v.iter().enumerate() {
            out[i * names.len() + j] = x;
        }
    }
    Ok(out)
}

/// The values of a one-column auxiliary table (SPEC §2.5), as `Data` of type `dtype`.
pub fn decode_single(b: &[u8], name: &str, dtype: DType) -> Result<Data> {
    let t = decode_columns(b, Some(&[name]))?;
    let Values::Prim(d) = &require(&t, name, &ColType::Prim(dtype))?.values else { unreachable!() };
    Ok(d.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types() {
        for s in ["int32", "bool", "list<list<int32>>", "timestamp[ms]", "duration[s]", "string", "date32", "null"] {
            assert_eq!(ColType::parse(s).unwrap().name(), s);
        }
        assert!(ColType::parse("timestamp[h]").is_err());
    }

    #[test]
    fn decode_some_columns() {
        let n = 10;
        let t = Table {
            rows: n,
            columns: vec![
                Column::new("a", ColType::Prim(DType::Int64), Values::Prim(Data::Int64((0..n as i64).collect()))),
                Column::new("g", ColType::Binary, Values::Bytes { lens: vec![3; n], data: (0..3 * n as u8).collect() }),
                Column::new(
                    "l",
                    ColType::List(Box::new(ColType::Prim(DType::Int32))),
                    Values::List { lens: vec![1; n], child: Box::new(Values::Prim(Data::Int32((0..n as i32).collect()))) },
                ),
                Column::new("f", ColType::Prim(DType::Float64), Values::Prim(Data::Float64((0..n).map(|i| i as f64 / 2.0).collect()))),
            ],
        };
        for group_rows in [None, Some(3)] {
            let b = encode(&t, group_rows).unwrap();
            assert_eq!(decode_columns(&b, None).unwrap(), t);
            let got = decode_columns(&b, Some(&["f", "a", "missing"])).unwrap();
            assert_eq!(got.rows, n);
            assert_eq!(got.columns, vec![t.columns[0].clone(), t.columns[3].clone()]);
            assert!(decode_columns(&b[..b.len() - 1], Some(&["a"])).is_err());
        }
    }

    #[test]
    fn concat_promotes_null_columns() {
        let t = |cols: Vec<Column>, rows| Table { rows, columns: cols };
        let ints = |v: Vec<i64>| Values::Prim(Data::Int64(v));
        let list_i64 = ColType::List(Box::new(ColType::Prim(DType::Int64)));
        let list_null = ColType::List(Box::new(ColType::Null));
        let a = t(
            vec![
                Column::new("x", ColType::Null, Values::Null(2)),
                Column::new("l", list_i64.clone(), Values::List { lens: vec![1, 0], child: Box::new(ints(vec![5])) }),
            ],
            2,
        );
        let b = t(
            vec![
                Column::new("x", ColType::Prim(DType::Int64), ints(vec![7])),
                Column::new("l", list_null.clone(), Values::List { lens: vec![0], child: Box::new(Values::Null(0)) }),
            ],
            1,
        );
        let c = Table::concat(&[a, b]).unwrap();
        let x = c.column("x").unwrap();
        assert_eq!(x.ty, ColType::Prim(DType::Int64));
        assert_eq!(x.values, ints(vec![0, 0, 7]));
        assert_eq!(x.validity, Some(vec![false, false, true]));
        let l = c.column("l").unwrap();
        assert_eq!(l.ty, list_i64);
        assert_eq!(l.values, Values::List { lens: vec![1, 0, 0], child: Box::new(ints(vec![5])) });
        // lists that hold nulls cannot take a type
        let bad = t(vec![Column::new("l", list_null, Values::List { lens: vec![1], child: Box::new(Values::Null(1)) })], 1);
        let ok = t(vec![Column::new("l", list_i64, Values::List { lens: vec![0], child: Box::new(ints(vec![])) })], 1);
        assert!(Table::concat(&[ok, bad]).is_err());
    }
}
