//! Expression values (ANALYSIS §6.2, §6.3): typed columns with validity, broadcasting, and
//! conversion from and to stored arrays and table columns.

use std::sync::Arc;

use crate::data::{DType, Data, Scalar};
use crate::error::Result;
use crate::table::{ColType, Column, Values};

use super::err;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    S,
    Ms,
    Us,
    Ns,
}

impl Unit {
    pub fn parse(s: &str) -> Option<Unit> {
        Some(match s {
            "s" => Unit::S,
            "ms" => Unit::Ms,
            "us" => Unit::Us,
            "ns" => Unit::Ns,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Unit::S => "s",
            Unit::Ms => "ms",
            Unit::Us => "us",
            Unit::Ns => "ns",
        }
    }

    /// Ticks per second.
    pub fn per_second(self) -> i64 {
        match self {
            Unit::S => 1,
            Unit::Ms => 1_000,
            Unit::Us => 1_000_000,
            Unit::Ns => 1_000_000_000,
        }
    }
}

/// The type of an expression value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    /// The type of `null`, which unifies with any other.
    Null,
    Bool,
    Int,
    Float,
    Str,
    Date,
    Ts(Unit),
}

impl Ty {
    pub fn name(self) -> String {
        match self {
            Ty::Null => "null".into(),
            Ty::Bool => "bool".into(),
            Ty::Int => "int64".into(),
            Ty::Float => "float64".into(),
            Ty::Str => "string".into(),
            Ty::Date => "date32".into(),
            Ty::Ts(u) => format!("timestamp[{}]", u.name()),
        }
    }

    pub fn is_numeric(self) -> bool {
        matches!(self, Ty::Bool | Ty::Int | Ty::Float | Ty::Null)
    }

    /// The type of a stored array of `dtype`, as read into an expression.
    pub fn of_dtype(dtype: DType) -> Ty {
        match dtype {
            DType::Bool => Ty::Bool,
            d if d.is_float() => Ty::Float,
            _ => Ty::Int,
        }
    }

    /// The dtype of a result of this type.
    pub fn dtype(self) -> Option<DType> {
        match self {
            Ty::Bool => Some(DType::Bool),
            Ty::Int => Some(DType::Int64),
            Ty::Float | Ty::Null => Some(DType::Float64),
            _ => None,
        }
    }

    /// The type of a table column.
    pub fn of_column(ty: &ColType) -> Option<Ty> {
        Some(match ty {
            ColType::Prim(d) => Ty::of_dtype(*d),
            ColType::Date32 => Ty::Date,
            ColType::Timestamp(u) => Ty::Ts(Unit::parse(u)?),
            ColType::String => Ty::Str,
            ColType::Null => Ty::Null,
            _ => return None,
        })
    }

    /// The type `case`, `coalesce` and `where` give values of types `a` and `b`.
    pub fn unify(a: Ty, b: Ty) -> Option<Ty> {
        Some(match (a, b) {
            _ if a == b => a,
            (Ty::Null, t) | (t, Ty::Null) => t,
            (Ty::Bool | Ty::Int, Ty::Bool | Ty::Int) => Ty::Int,
            (Ty::Bool | Ty::Int | Ty::Float, Ty::Bool | Ty::Int | Ty::Float) => Ty::Float,
            (Ty::Ts(x), Ty::Ts(y)) => Ty::Ts(if x.per_second() >= y.per_second() { x } else { y }),
            (Ty::Date, Ty::Ts(u)) | (Ty::Ts(u), Ty::Date) => Ty::Ts(u),
            _ => return None,
        })
    }
}

/// Values of one type.
#[derive(Clone, Debug, PartialEq)]
pub enum Arr {
    Null(usize),
    Bool(Vec<bool>),
    Int(Vec<i64>),
    Float(Vec<f64>),
    Str(Vec<Arc<str>>),
    Date(Vec<i32>),
    Ts(Vec<i64>, Unit),
}

impl Arr {
    pub fn len(&self) -> usize {
        match self {
            Arr::Null(n) => *n,
            Arr::Bool(v) => v.len(),
            Arr::Int(v) => v.len(),
            Arr::Float(v) => v.len(),
            Arr::Str(v) => v.len(),
            Arr::Date(v) => v.len(),
            Arr::Ts(v, _) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn ty(&self) -> Ty {
        match self {
            Arr::Null(_) => Ty::Null,
            Arr::Bool(_) => Ty::Bool,
            Arr::Int(_) => Ty::Int,
            Arr::Float(_) => Ty::Float,
            Arr::Str(_) => Ty::Str,
            Arr::Date(_) => Ty::Date,
            Arr::Ts(_, u) => Ty::Ts(*u),
        }
    }

    /// Elements `idx`.
    pub fn take(&self, idx: &[usize]) -> Arr {
        fn t<T: Clone>(v: &[T], idx: &[usize]) -> Vec<T> {
            idx.iter().map(|&i| v[i].clone()).collect()
        }
        match self {
            Arr::Null(_) => Arr::Null(idx.len()),
            Arr::Bool(v) => Arr::Bool(t(v, idx)),
            Arr::Int(v) => Arr::Int(t(v, idx)),
            Arr::Float(v) => Arr::Float(t(v, idx)),
            Arr::Str(v) => Arr::Str(t(v, idx)),
            Arr::Date(v) => Arr::Date(t(v, idx)),
            Arr::Ts(v, u) => Arr::Ts(t(v, idx), *u),
        }
    }
}

/// A column built from parts in order, with room for all of them.
pub struct ColBuf {
    arr: Arr,
    valid: Vec<bool>,
}

impl ColBuf {
    /// Empty, of `like`'s type, with room for `n` elements.
    pub fn new(like: &Arr, n: usize) -> ColBuf {
        let arr = match like {
            Arr::Null(_) => Arr::Null(0),
            Arr::Bool(_) => Arr::Bool(Vec::with_capacity(n)),
            Arr::Int(_) => Arr::Int(Vec::with_capacity(n)),
            Arr::Float(_) => Arr::Float(Vec::with_capacity(n)),
            Arr::Str(_) => Arr::Str(Vec::with_capacity(n)),
            Arr::Date(_) => Arr::Date(Vec::with_capacity(n)),
            Arr::Ts(_, u) => Arr::Ts(Vec::with_capacity(n), *u),
        };
        ColBuf { arr, valid: Vec::with_capacity(n) }
    }

    /// Append `c`'s elements; false, with nothing appended, if its type differs.
    pub fn push(&mut self, c: &Col) -> bool {
        match (&mut self.arr, &c.arr) {
            (Arr::Null(n), Arr::Null(m)) => *n += m,
            (Arr::Bool(a), Arr::Bool(b)) => a.extend_from_slice(b),
            (Arr::Int(a), Arr::Int(b)) => a.extend_from_slice(b),
            (Arr::Float(a), Arr::Float(b)) => a.extend_from_slice(b),
            (Arr::Str(a), Arr::Str(b)) => a.extend_from_slice(b),
            (Arr::Date(a), Arr::Date(b)) => a.extend_from_slice(b),
            (Arr::Ts(a, u), Arr::Ts(b, w)) if u == w => a.extend_from_slice(b),
            _ => return false,
        }
        match &c.valid {
            Some(v) => self.valid.extend_from_slice(v),
            None => self.valid.resize(self.valid.len() + c.len(), !matches!(c.arr, Arr::Null(_))),
        }
        true
    }

    pub fn finish(self) -> Col {
        Col::new(self.arr, Some(self.valid))
    }
}

/// A column of values with validity.
#[derive(Clone, Debug, PartialEq)]
pub struct Col {
    pub arr: Arr,
    /// Per element: whether it is valid; None when all are.
    pub valid: Option<Vec<bool>>,
}

impl Col {
    pub fn new(arr: Arr, valid: Option<Vec<bool>>) -> Col {
        let valid = valid.filter(|v| !v.iter().all(|&b| b));
        Col { arr, valid }
    }

    pub fn len(&self) -> usize {
        self.arr.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_valid(&self, i: usize) -> bool {
        !matches!(self.arr, Arr::Null(_)) && self.valid.as_ref().is_none_or(|v| v[i])
    }

    /// Validity as a vector.
    pub fn validity(&self) -> Vec<bool> {
        match (&self.arr, &self.valid) {
            (Arr::Null(n), _) => vec![false; *n],
            (_, Some(v)) => v.clone(),
            (a, None) => vec![true; a.len()],
        }
    }

    /// A one-element column repeated `n` times.
    pub fn repeat(&self, n: usize) -> Col {
        fn r<T: Clone>(v: &[T], n: usize) -> Vec<T> {
            vec![v[0].clone(); n]
        }
        let arr = match &self.arr {
            Arr::Null(_) => Arr::Null(n),
            Arr::Bool(v) => Arr::Bool(r(v, n)),
            Arr::Int(v) => Arr::Int(r(v, n)),
            Arr::Float(v) => Arr::Float(r(v, n)),
            Arr::Str(v) => Arr::Str(r(v, n)),
            Arr::Date(v) => Arr::Date(r(v, n)),
            Arr::Ts(v, u) => Arr::Ts(r(v, n), *u),
        };
        Col { arr, valid: self.valid.as_ref().map(|v| r(v, n)) }
    }

    /// `other`'s elements after this column's; None if their types differ.
    pub fn append(self, other: Col) -> Option<Col> {
        Col::concat(vec![self, other])
    }

    /// The columns' elements in order; None if their types differ.
    pub fn concat(parts: Vec<Col>) -> Option<Col> {
        let n = parts.iter().map(Col::len).sum();
        let mut out = ColBuf::new(&parts.first()?.arr, n);
        for c in &parts {
            out.push(c).then_some(())?;
        }
        Some(out.finish())
    }

    /// Elements `r`.
    pub fn slice(&self, r: std::ops::Range<usize>) -> Col {
        let arr = match &self.arr {
            Arr::Null(_) => Arr::Null(r.len()),
            Arr::Bool(v) => Arr::Bool(v[r.clone()].to_vec()),
            Arr::Int(v) => Arr::Int(v[r.clone()].to_vec()),
            Arr::Float(v) => Arr::Float(v[r.clone()].to_vec()),
            Arr::Str(v) => Arr::Str(v[r.clone()].to_vec()),
            Arr::Date(v) => Arr::Date(v[r.clone()].to_vec()),
            Arr::Ts(v, u) => Arr::Ts(v[r.clone()].to_vec(), *u),
        };
        Col { arr, valid: self.valid.as_ref().map(|v| v[r].to_vec()) }
    }

    pub fn take(&self, idx: &[usize]) -> Col {
        Col { arr: self.arr.take(idx), valid: self.valid.as_ref().map(|v| idx.iter().map(|&i| v[i]).collect()) }
    }

    /// The values as a table column: int64, float64, bool, string, date32 or timestamp.
    pub fn to_column(&self, name: &str) -> Column {
        let (ty, values) = match &self.arr {
            Arr::Null(n) => (ColType::Null, Values::Null(*n)),
            Arr::Bool(v) => (ColType::Prim(DType::Bool), Values::Prim(Data::Bool(v.iter().map(|&b| b as u8).collect()))),
            Arr::Int(v) => (ColType::Prim(DType::Int64), Values::Prim(Data::Int64(v.clone()))),
            Arr::Float(v) => (ColType::Prim(DType::Float64), Values::Prim(Data::Float64(v.clone()))),
            Arr::Str(v) => {
                let lens = v.iter().map(|s| s.len() as i32).collect();
                let data = v.iter().flat_map(|s| s.bytes()).collect();
                (ColType::String, Values::Bytes { lens, data })
            }
            Arr::Date(v) => (ColType::Date32, Values::Prim(Data::Int32(v.clone()))),
            Arr::Ts(v, u) => (ColType::Timestamp(u.name().to_string()), Values::Prim(Data::Int64(v.clone()))),
        };
        let mut c = Column::new(name, ty, values);
        if !matches!(self.arr, Arr::Null(_)) {
            c.validity = self.valid.clone();
        }
        c
    }

    /// A stored array's values: missing where they equal `fill` or are NaN. uint64 values
    /// above the int64 range are an error.
    pub fn from_data(data: &Data, fill: Option<Scalar>) -> Result<Col> {
        Col::from_data_range(data, 0..data.len(), fill)
    }

    /// Elements `r` of a stored array, as [`Col::from_data`] gives them; flags only when
    /// one is missing.
    pub fn from_data_range(data: &Data, r: std::ops::Range<usize>, fill: Option<Scalar>) -> Result<Col> {
        use crate::data::Element;
        let fill = fill.filter(|f| !matches!(f, Scalar::Float(x) if x.is_nan()));
        fn flags<T: Copy>(v: &[T], miss: impl Fn(T) -> bool) -> Option<Vec<bool>> {
            v.iter().any(|&x| miss(x)).then(|| v.iter().map(|&x| !miss(x)).collect())
        }
        fn int<T: Element + PartialEq + Into<i64>>(v: &[T], fill: Option<Scalar>) -> Col {
            let f = fill.map(T::from_scalar);
            Col::new(Arr::Int(v.iter().map(|&x| x.into()).collect()), f.and_then(|f| flags(v, |x| x == f)))
        }
        fn float<T: Element + PartialEq>(v: &[T], fill: Option<Scalar>) -> Col {
            let f = fill.map(T::from_scalar);
            let valid = flags(v, |x: T| x.to_f64().is_nan() || f.is_some_and(|f| x == f));
            Col::new(Arr::Float(v.iter().map(|&x| x.to_f64()).collect()), valid)
        }
        Ok(match data {
            Data::Bool(v) => {
                let v = &v[r];
                let f = fill.map(|f| (f.as_f64() != 0.0) as u8);
                Col::new(Arr::Bool(v.iter().map(|&x| x != 0).collect()), f.and_then(|f| flags(v, |x| x == f)))
            }
            Data::Int8(v) => int(&v[r], fill),
            Data::Int16(v) => int(&v[r], fill),
            Data::Int32(v) => int(&v[r], fill),
            Data::Int64(v) => int(&v[r], fill),
            Data::UInt8(v) => int(&v[r], fill),
            Data::UInt16(v) => int(&v[r], fill),
            Data::UInt32(v) => int(&v[r], fill),
            Data::UInt64(v) => {
                let v = &v[r];
                let f = fill.map(u64::from_scalar);
                let valid = f.and_then(|f| flags(v, |x| x == f));
                let ok = |i: usize| valid.as_ref().is_none_or(|m| m[i]);
                if v.iter().enumerate().any(|(i, &x)| x > i64::MAX as u64 && ok(i)) {
                    return Err(err("a uint64 value is above the int64 range"));
                }
                Col::new(Arr::Int(v.iter().map(|&x| x as i64).collect()), valid)
            }
            Data::Float32(v) => float(&v[r], fill),
            Data::Float64(v) => float(&v[r], fill),
        })
    }

    /// A table column's values; nulls and NaN are missing.
    pub fn from_column(c: &Column) -> Result<Col> {
        let ty = Ty::of_column(&c.ty)
            .ok_or_else(|| err(format!("column {:?} of type {} can't be used in an expression", c.name, c.ty.name())))?;
        let n = c.len();
        let arr = match (&c.values, ty) {
            (_, Ty::Null) => Arr::Null(n),
            (Values::Prim(d), Ty::Bool | Ty::Int | Ty::Float) => {
                let col = Col::from_data(d, None)?;
                let valid = match (&c.validity, col.valid) {
                    (Some(a), Some(b)) => Some(a.iter().zip(&b).map(|(x, y)| *x && *y).collect()),
                    (a, b) => a.clone().or(b),
                };
                return Ok(Col::new(col.arr, valid));
            }
            (Values::Prim(Data::Int32(v)), Ty::Date) => Arr::Date(v.clone()),
            (Values::Prim(Data::Int64(v)), Ty::Ts(u)) => Arr::Ts(v.clone(), u),
            (Values::Bytes { .. }, Ty::Str) => Arr::Str(c.values.as_strings().unwrap().into_iter().map(Arc::from).collect()),
            _ => return Err(err(format!("column {:?} has values that don't match its type", c.name))),
        };
        Ok(Col::new(arr, c.validity.clone()))
    }

    /// The values as `dtype`, with missing elements set to `fill`. A missing element without
    /// a fill, or a valid one equal to the fill, is an error. Values must fit `dtype` (a
    /// cast has made sure of that).
    pub fn to_data(&self, dtype: DType, fill: Option<Scalar>) -> Result<Data> {
        let n = self.len();
        let fill_nan = matches!(fill, Some(Scalar::Float(f)) if f.is_nan());
        // floats to a float type with NaN as the fill: convert and mask in one pass
        if let (Arr::Float(v), true, DType::Float32 | DType::Float64) = (&self.arr, fill.is_none() || fill_nan, dtype) {
            return Ok(match (dtype, &self.valid) {
                (DType::Float32, Some(ok)) => Data::Float32(v.iter().zip(ok).map(|(&x, &k)| if k { x as f32 } else { f32::NAN }).collect()),
                (DType::Float32, None) => Data::Float32(v.iter().map(|&x| x as f32).collect()),
                (_, Some(ok)) => Data::Float64(v.iter().zip(ok).map(|(&x, &k)| if k { x } else { f64::NAN }).collect()),
                (_, None) => Data::Float64(v.clone()),
            });
        }
        // no missing values: no flags to build or apply
        let all = self.valid.is_none() && !matches!(self.arr, Arr::Null(_));
        let valid = if all { Vec::new() } else { self.validity() };
        if fill.is_none() && !dtype.is_float() && valid.iter().any(|&v| !v) {
            return Err(err(format!("a missing {} value has no fill value to be written as", dtype.name())));
        }
        let mut data = match &self.arr {
            Arr::Null(_) => Data::filled(dtype, n, fill.unwrap_or(Scalar::Float(f64::NAN))),
            Arr::Bool(v) => Data::from_f64(dtype, &v.iter().map(|&b| b as u8 as f64).collect::<Vec<_>>()),
            Arr::Float(v) => Data::from_f64(dtype, v),
            Arr::Int(v) => int_data(dtype, v),
            _ => return Err(err(format!("a {} value can't be stored", self.arr.ty().name()))),
        };
        if matches!(self.arr, Arr::Null(_)) {
            return Ok(data);
        }
        if let Some(f) = fill.filter(|_| !fill_nan) {
            let fd = Data::filled(dtype, 1, f);
            let clash =
                crate::data::with_data2!(&data, &fd, v, w => v.iter().enumerate().any(|(i, x)| (all || valid[i]) && x == &w[0]), false);
            if clash {
                return Err(err(format!("a valid value equals the fill value {}", f.to_json())));
            }
        }
        if !all {
            data.mask_with(&valid, fill.unwrap_or(Scalar::Float(f64::NAN)));
        }
        Ok(data)
    }
}

fn int_data(dtype: DType, v: &[i64]) -> Data {
    match dtype {
        DType::Bool => Data::Bool(v.iter().map(|&x| (x != 0) as u8).collect()),
        DType::Int8 => Data::Int8(v.iter().map(|&x| x as i8).collect()),
        DType::Int16 => Data::Int16(v.iter().map(|&x| x as i16).collect()),
        DType::Int32 => Data::Int32(v.iter().map(|&x| x as i32).collect()),
        DType::Int64 => Data::Int64(v.to_vec()),
        DType::UInt8 => Data::UInt8(v.iter().map(|&x| x as u8).collect()),
        DType::UInt16 => Data::UInt16(v.iter().map(|&x| x as u16).collect()),
        DType::UInt32 => Data::UInt32(v.iter().map(|&x| x as u32).collect()),
        DType::UInt64 => Data::UInt64(v.iter().map(|&x| x as u64).collect()),
        DType::Float32 => Data::Float32(v.iter().map(|&x| x as f32).collect()),
        DType::Float64 => Data::Float64(v.iter().map(|&x| x as f64).collect()),
    }
}

/// A value of an expression: a column with a shape over the result's dims (entries,
/// axes..., cells), with length 1 along dims it doesn't vary over.
#[derive(Clone, Debug)]
pub struct V {
    pub col: Col,
    pub shape: Vec<usize>,
}

impl V {
    /// One value, broadcast along every dim of `ndim`.
    pub fn scalar(col: Col, ndim: usize) -> V {
        debug_assert_eq!(col.len(), 1);
        V { col, shape: vec![1; ndim] }
    }

    pub fn ty(&self) -> Ty {
        self.col.arr.ty()
    }

    /// The values repeated along the dims of `to` (which every dim of length > 1 matches).
    pub fn broadcast(self, to: &[usize]) -> Col {
        if self.shape == to {
            return self.col;
        }
        if self.col.len() == 1 {
            return self.col.repeat(to.iter().product());
        }
        let idx = broadcast_index(&self.shape, to);
        self.col.take(&idx)
    }
}

/// The shape two values broadcast to.
pub fn union_shape(a: &[usize], b: &[usize]) -> Vec<usize> {
    a.iter().zip(b).map(|(&x, &y)| if x == 1 { y } else { x }).collect()
}

/// For each element of shape `to` (C order), the index of the element of `from` it reads.
pub fn broadcast_index(from: &[usize], to: &[usize]) -> Vec<usize> {
    let n: usize = to.iter().product();
    let nd = to.len();
    let mut strides = vec![0usize; nd];
    let mut s = 1;
    for d in (0..nd).rev() {
        strides[d] = if from[d] == 1 { 0 } else { s };
        s *= from[d];
    }
    let mut out = Vec::with_capacity(n);
    if n == 0 {
        return out;
    }
    // odometer over all but the last dim; the last dim is a strided run
    let last = nd - 1;
    let mut pos = vec![0usize; nd];
    loop {
        let base: usize = (0..last).map(|d| pos[d] * strides[d]).sum();
        let st = strides[last];
        out.extend((0..to[last]).map(|i| base + i * st));
        let mut d = last;
        loop {
            if d == 0 {
                return out;
            }
            d -= 1;
            pos[d] += 1;
            if pos[d] < to[d] {
                break;
            }
            pos[d] = 0;
        }
    }
}

// ---------------------------------------------------------------------------------------
// calendar (proleptic Gregorian; days since 1970-01-01)
// ---------------------------------------------------------------------------------------

/// Days since 1970-01-01 of a civil date.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day number.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// An ISO 8601 date `YYYY-MM-DD` as a day number.
pub fn parse_date(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let (neg, s) = if b.first() == Some(&b'-') { (true, &s[1..]) } else { (false, s) };
    let mut it = s.splitn(3, '-');
    let (y, m, d) = (it.next()?, it.next()?, it.next()?);
    if y.len() < 4 || m.len() != 2 || d.len() != 2 || ![y, m, d].iter().all(|p| p.bytes().all(|c| c.is_ascii_digit())) {
        return None;
    }
    let y: i64 = y.parse().ok()?;
    let y = if neg { -y } else { y };
    let (m, d): (u32, u32) = (m.parse().ok()?, d.parse().ok()?);
    if !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

/// An ISO 8601 date or date-time (`YYYY-MM-DD[THH:MM[:SS[.f]]][Z|±HH:MM]`) in `unit` ticks
/// since the epoch, UTC.
pub fn parse_timestamp(s: &str, unit: Unit) -> Option<i64> {
    let (date, time) = match s.find(['T', ' ']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let days = parse_date(date)?;
    let mut ticks = days as i128 * 86_400 * unit.per_second() as i128;
    if let Some(t) = time {
        let (t, offset) = if let Some(t) = t.strip_suffix('Z') {
            (t, 0i64)
        } else if let Some(i) = t.rfind(['+', '-']) {
            let (h, m) = t[i + 1..].split_once(':')?;
            let off = h.parse::<i64>().ok()? * 3600 + m.parse::<i64>().ok()? * 60;
            (&t[..i], if &t[i..i + 1] == "-" { -off } else { off })
        } else {
            (t, 0)
        };
        let mut parts = t.splitn(3, ':');
        let h: i64 = parts.next()?.parse().ok()?;
        let mi: i64 = parts.next()?.parse().ok()?;
        let (sec, frac) = match parts.next() {
            Some(sf) => match sf.split_once('.') {
                Some((s, f)) => (s.parse::<i64>().ok()?, f),
                None => (sf.parse::<i64>().ok()?, ""),
            },
            None => (0, ""),
        };
        if h > 23 || mi > 59 || sec > 60 || !frac.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let ps = unit.per_second() as i128;
        let digits = ps.ilog10() as usize;
        if frac.len() > digits && frac[digits..].bytes().any(|c| c != b'0') {
            return None; // finer than the unit
        }
        let f = &frac[..frac.len().min(digits)];
        let fv: i128 = if f.is_empty() { 0 } else { f.parse::<i128>().ok()? * 10i128.pow((digits - f.len()) as u32) };
        ticks += ((h * 3600 + mi * 60 + sec - offset) as i128) * ps + fv;
    }
    i64::try_from(ticks).ok()
}

/// The ISO 8601 text of a day number.
pub fn format_date(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The ISO 8601 text of a timestamp.
pub fn format_timestamp(t: i64, unit: Unit) -> String {
    let ps = unit.per_second();
    let secs = t.div_euclid(ps);
    let frac = t.rem_euclid(ps);
    let days = secs.div_euclid(86_400);
    let s = secs.rem_euclid(86_400);
    let mut out = format!("{}T{:02}:{:02}:{:02}", format_date(days), s / 3600, s % 3600 / 60, s % 60);
    if frac != 0 {
        let digits = ps.ilog10() as usize;
        out.push_str(&format!(".{frac:0digits$}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar() {
        for (y, m, d) in [(1970, 1, 1), (2000, 2, 29), (1900, 3, 1), (-1, 12, 31), (2024, 12, 31)] {
            assert_eq!(civil_from_days(days_from_civil(y, m, d)), (y, m, d));
        }
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(parse_date("2000-03-01"), Some(days_from_civil(2000, 3, 1)));
        assert_eq!(parse_date("2001-02-29"), None);
        assert_eq!(parse_timestamp("1970-01-02T00:00:01.5Z", Unit::Ms), Some(86_401_500));
        assert_eq!(parse_timestamp("1970-01-01T01:00+01:00", Unit::S), Some(0));
        assert_eq!(parse_timestamp("1970-01-01T00:00:00.0001", Unit::Ms), None);
        assert_eq!(format_timestamp(86_401_500, Unit::Ms), "1970-01-02T00:00:01.500");
    }

    #[test]
    fn broadcasting() {
        assert_eq!(broadcast_index(&[2, 1], &[2, 3]), vec![0, 0, 0, 1, 1, 1]);
        assert_eq!(broadcast_index(&[1, 3], &[2, 3]), vec![0, 1, 2, 0, 1, 2]);
        assert_eq!(broadcast_index(&[1, 1], &[2, 2]), vec![0; 4]);
    }

    #[test]
    fn to_data() {
        let c = Col::new(Arr::Int(vec![1, 2, 3]), Some(vec![true, false, true]));
        assert_eq!(c.to_data(DType::Int16, Some(Scalar::Int(-1))).unwrap(), Data::Int16(vec![1, -1, 3]));
        assert!(c.to_data(DType::Int16, None).unwrap_err().to_string().contains("no fill"));
        assert!(c.to_data(DType::Int16, Some(Scalar::Int(3))).unwrap_err().to_string().contains("equals the fill"));
        let f = Col::new(Arr::Float(vec![1.5, 0.0]), Some(vec![true, false]));
        let d = f.to_data(DType::Float32, Some(Scalar::Float(f64::NAN))).unwrap();
        assert!(matches!(d, Data::Float32(ref v) if v[0] == 1.5 && v[1].is_nan()));
    }
}
