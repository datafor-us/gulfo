//! Lossless codec pipelines (SPEC §5): array->array filters, one array->bytes serializer,
//! then bytes->bytes compressors. Decoding undoes them in reverse.

use serde_json::{Map, Value, json};

use crate::container::zstd_decompress;
use crate::data::{DType, Data};
use crate::error::{Result, bail, format_err};

/// One pipeline step.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Floats as `round(v · 10^exponent)` in int64; with `mask`, NaN and -0.0 are stored
    /// as 0 and 1 under a bit mask carried as side data.
    Decimal {
        exponent: i32,
        mask: bool,
    },
    /// Integer differences along `axis`, first element kept.
    Delta {
        axis: usize,
    },
    /// Float bits XOR the previous element along `axis`, as unsigned integers.
    Xor {
        axis: usize,
    },
    /// Little-endian values in C order.
    Bytes,
    /// pcodec standalone format.
    Pcodec {
        level: usize,
    },
    /// Byte shuffle: byte k of every element, for k = 0..element_size.
    Shuffle {
        element_size: usize,
    },
    Zstd {
        level: i32,
    },
}

impl Step {
    pub fn from_json(v: &Value) -> Result<Step> {
        let name = v.get("name").and_then(Value::as_str).ok_or_else(|| format_err(format!("bad step {v}")))?;
        let int = |k: &str| v.get(k).and_then(Value::as_i64);
        let need = |k: &str| int(k).ok_or_else(|| format_err(format!("{name} needs an integer {k}")));
        Ok(match name {
            "decimal" => Step::Decimal {
                exponent: need("exponent")? as i32,
                mask: match v.get("mask") {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    Some(_) => bail!("decimal mask must be true or false"),
                },
            },
            "delta" => Step::Delta { axis: need("axis")? as usize },
            "xor" => Step::Xor { axis: need("axis")? as usize },
            "bytes" => Step::Bytes,
            "pcodec" => Step::Pcodec { level: int("level").unwrap_or(8) as usize },
            "shuffle" => match int("element_size") {
                Some(s @ (2 | 4 | 8)) => Step::Shuffle { element_size: s as usize },
                _ => bail!("shuffle needs element_size 2, 4 or 8"),
            },
            "zstd" => Step::Zstd { level: int("level").unwrap_or(5) as i32 },
            _ => bail!("unknown codec {name:?}"),
        })
    }

    pub fn to_json(&self) -> Value {
        match self {
            Step::Decimal { exponent, mask } => json!({"name": "decimal", "exponent": exponent, "mask": mask}),
            Step::Delta { axis } => json!({"name": "delta", "axis": axis}),
            Step::Xor { axis } => json!({"name": "xor", "axis": axis}),
            Step::Bytes => json!({"name": "bytes"}),
            Step::Pcodec { level } => json!({"name": "pcodec", "level": level}),
            Step::Shuffle { element_size } => json!({"name": "shuffle", "element_size": element_size}),
            Step::Zstd { level } => json!({"name": "zstd", "level": level}),
        }
    }

    fn is_filter(&self) -> bool {
        matches!(self, Step::Decimal { .. } | Step::Delta { .. } | Step::Xor { .. })
    }

    fn is_serializer(&self) -> bool {
        matches!(self, Step::Bytes | Step::Pcodec { .. })
    }

    fn has_side_data(&self) -> bool {
        matches!(self, Step::Decimal { mask: true, .. })
    }
}

/// A codec pipeline: filters, one serializer, compressors.
#[derive(Clone, Debug, PartialEq)]
pub struct Pipeline {
    pub filters: Vec<Step>,
    pub serializer: Step,
    pub compressors: Vec<Step>,
}

impl Pipeline {
    pub fn from_json(v: &Value) -> Result<Pipeline> {
        let steps = v.as_array().ok_or_else(|| format_err(format!("bad pipeline {v}")))?;
        let steps: Vec<Step> = steps.iter().map(Step::from_json).collect::<Result<_>>()?;
        let Some(i) = steps.iter().position(Step::is_serializer) else {
            bail!("pipeline has no serializer: {v}");
        };
        let p = Pipeline { filters: steps[..i].to_vec(), serializer: steps[i].clone(), compressors: steps[i + 1..].to_vec() };
        if !p.filters.iter().all(Step::is_filter) {
            bail!("misplaced step in pipeline {v}");
        }
        if p.compressors.iter().any(|s| s.is_filter() || s.is_serializer()) {
            bail!("misplaced step in pipeline {v}");
        }
        Ok(p)
    }

    pub fn to_json(&self) -> Value {
        Value::Array(self.steps().map(Step::to_json).collect())
    }

    pub fn steps(&self) -> impl Iterator<Item = &Step> {
        self.filters.iter().chain(std::iter::once(&self.serializer)).chain(self.compressors.iter())
    }

    /// The element type after each filter, starting with `dtype`.
    fn dtypes(&self, dtype: DType) -> Result<Vec<DType>> {
        let mut out = vec![dtype];
        for s in &self.filters {
            let cur = *out.last().unwrap();
            out.push(match s {
                Step::Decimal { .. } if cur.is_float() => DType::Int64,
                Step::Xor { .. } if cur.is_float() => DType::uint_of_size(cur.size())?,
                Step::Delta { .. } if cur.is_int() => cur,
                _ => bail!("{s:?} does not apply to {}", cur.name()),
            });
        }
        Ok(out)
    }
}

/// Parse an array's `pipelines` list.
pub fn pipelines_from_json(v: Option<&Value>) -> Result<Vec<Pipeline>> {
    match v {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(a)) => a.iter().map(Pipeline::from_json).collect(),
        Some(v) => bail!("bad pipelines {v}"),
    }
}

/// Decode an array of `shape` and `dtype` encoded with `p`.
pub fn decode(b: &[u8], p: &Pipeline, dtype: DType, shape: &[usize]) -> Result<Data> {
    let n: usize = shape.iter().product();
    // side data comes first, in filter order (SPEC §5)
    let mut sides: Vec<Option<&[u8]>> = vec![None; p.filters.len()];
    let mut pos = 0usize;
    for (i, s) in p.filters.iter().enumerate() {
        if s.has_side_data() {
            if b.len() < pos + 4 {
                bail!("truncated side data");
            }
            let len = u32::from_le_bytes(b[pos..pos + 4].try_into().unwrap()) as usize;
            if b.len() < pos + 4 + len {
                bail!("truncated side data");
            }
            sides[i] = Some(&b[pos + 4..pos + 4 + len]);
            pos += 4 + len;
        }
    }
    let mut bytes: std::borrow::Cow<[u8]> = std::borrow::Cow::Borrowed(&b[pos..]);
    for s in p.compressors.iter().rev() {
        bytes = std::borrow::Cow::Owned(match s {
            Step::Zstd { .. } => zstd_decompress(&bytes)?,
            Step::Shuffle { element_size } => unshuffle(&bytes, *element_size),
            _ => unreachable!(),
        });
    }
    let dtypes = p.dtypes(dtype)?;
    let ser = *dtypes.last().unwrap();
    let mut a = match p.serializer {
        Step::Bytes => {
            if bytes.len() != n * ser.size() {
                bail!("chunk holds {} bytes, expected {} {} values", bytes.len(), n, ser.name());
            }
            Data::from_le_bytes(ser, &bytes)?
        }
        Step::Pcodec { .. } => pcodec_decode(&bytes, ser)?,
        _ => unreachable!(),
    };
    if a.len() != n {
        bail!("decoded {} values, expected {n}", a.len());
    }
    for (i, s) in p.filters.iter().enumerate().rev() {
        a = match s {
            Step::Delta { axis } => {
                check_axis(*axis, shape)?;
                undo_running(a, shape, *axis, Running::Add)?
            }
            Step::Xor { axis } => {
                check_axis(*axis, shape)?;
                let u = undo_running(a, shape, *axis, Running::Xor)?;
                match (u, dtypes[i]) {
                    (Data::UInt32(v), DType::Float32) => Data::Float32(v.into_iter().map(f32::from_bits).collect()),
                    (Data::UInt64(v), DType::Float64) => Data::Float64(v.into_iter().map(f64::from_bits).collect()),
                    _ => bail!("xor applies to float32 and float64 only"),
                }
            }
            Step::Decimal { exponent, .. } => {
                let Data::Int64(v) = a else { bail!("decimal expects int64") };
                decimal_decode(&v, *exponent, dtypes[i], sides[i])?
            }
            _ => unreachable!(),
        };
    }
    Ok(a)
}

fn check_axis(axis: usize, shape: &[usize]) -> Result<()> {
    if axis >= shape.len() {
        bail!("codec axis {axis} out of range for {} dimensions", shape.len());
    }
    Ok(())
}

fn pcodec_decode(b: &[u8], dtype: DType) -> Result<Data> {
    fn go<T: pco::data_types::Number>(b: &[u8]) -> Result<Vec<T>> {
        pco::standalone::simple_decompress::<T>(b).map_err(|e| format_err(format!("pcodec: {e}")))
    }
    Ok(match dtype {
        DType::Int16 => Data::Int16(go(b)?),
        DType::Int32 => Data::Int32(go(b)?),
        DType::Int64 => Data::Int64(go(b)?),
        DType::UInt16 => Data::UInt16(go(b)?),
        DType::UInt32 => Data::UInt32(go(b)?),
        DType::UInt64 => Data::UInt64(go(b)?),
        DType::Float32 => Data::Float32(go(b)?),
        DType::Float64 => Data::Float64(go(b)?),
        _ => bail!("pcodec supports 16-, 32- and 64-bit numbers only"),
    })
}

/// Inverse of the byte shuffle: output byte k of element i is input byte k·n+i; trailing
/// bytes that don't make a whole element are copied.
pub fn unshuffle(src: &[u8], s: usize) -> Vec<u8> {
    let n = src.len() / s;
    let mut out = vec![0u8; src.len()];
    out[n * s..].copy_from_slice(&src[n * s..]);
    for k in 0..s {
        let plane = &src[k * n..(k + 1) * n];
        for (i, &b) in plane.iter().enumerate() {
            out[i * s + k] = b;
        }
    }
    out
}

/// The byte shuffle.
pub fn shuffle(src: &[u8], s: usize) -> Vec<u8> {
    let n = src.len() / s;
    let mut out = vec![0u8; src.len()];
    out[n * s..].copy_from_slice(&src[n * s..]);
    for k in 0..s {
        let plane = &mut out[k * n..(k + 1) * n];
        for (i, b) in plane.iter_mut().enumerate() {
            *b = src[i * s + k];
        }
    }
    out
}

#[derive(Clone, Copy)]
enum Running {
    Add,
    Xor,
}

trait RunningOp: Copy {
    fn add(self, o: Self) -> Self;
    fn xor(self, o: Self) -> Self;
}

macro_rules! running_op {
    ($($t:ty),*) => {$(
        impl RunningOp for $t {
            fn add(self, o: Self) -> Self { self.wrapping_add(o) }
            fn xor(self, o: Self) -> Self { self ^ o }
        }
    )*};
}
running_op!(i8, i16, i32, i64, u8, u16, u32, u64);

/// Running total (add or xor) along `axis`, in place.
fn accumulate<T: RunningOp>(v: &mut [T], shape: &[usize], axis: usize, op: Running) {
    let inner: usize = shape[axis + 1..].iter().product();
    let len = shape[axis];
    if len < 2 || inner == 0 {
        return;
    }
    let block = inner * len;
    for blk in v.chunks_mut(block) {
        for j in 1..len {
            let (prev, cur) = blk[(j - 1) * inner..(j + 1) * inner].split_at_mut(inner);
            for (c, p) in cur.iter_mut().zip(prev.iter()) {
                *c = match op {
                    Running::Add => p.add(*c),
                    Running::Xor => p.xor(*c),
                };
            }
        }
    }
}

fn undo_running(a: Data, shape: &[usize], axis: usize, op: Running) -> Result<Data> {
    Ok(match a {
        Data::Int8(mut v) => {
            accumulate(&mut v, shape, axis, op);
            Data::Int8(v)
        }
        Data::Int16(mut v) => {
            accumulate(&mut v, shape, axis, op);
            Data::Int16(v)
        }
        Data::Int32(mut v) => {
            accumulate(&mut v, shape, axis, op);
            Data::Int32(v)
        }
        Data::Int64(mut v) => {
            accumulate(&mut v, shape, axis, op);
            Data::Int64(v)
        }
        Data::UInt8(mut v) => {
            accumulate(&mut v, shape, axis, op);
            Data::UInt8(v)
        }
        Data::UInt16(mut v) => {
            accumulate(&mut v, shape, axis, op);
            Data::UInt16(v)
        }
        Data::UInt32(mut v) => {
            accumulate(&mut v, shape, axis, op);
            Data::UInt32(v)
        }
        Data::UInt64(mut v) => {
            accumulate(&mut v, shape, axis, op);
            Data::UInt64(v)
        }
        a => bail!("running filter on {} values", a.dtype().name()),
    })
}

/// `10^e` as Python's `10.0 ** e` computes it (C `pow`).
fn pow10(e: i32) -> f64 {
    10f64.powf(e as f64)
}

/// Unpack `n` bits, most significant bit first.
pub(crate) fn unpack_bits(b: &[u8], n: usize) -> Result<Vec<bool>> {
    if b.len() * 8 < n {
        bail!("bit array holds {} bits, need {n}", b.len() * 8);
    }
    Ok((0..n).map(|i| b[i / 8] >> (7 - i % 8) & 1 == 1).collect())
}

/// Pack bits, most significant bit first.
pub(crate) fn pack_bits(bits: &[bool]) -> Vec<u8> {
    let mut out = vec![0u8; bits.len().div_ceil(8)];
    for (i, &b) in bits.iter().enumerate() {
        if b {
            out[i / 8] |= 0x80 >> (i % 8);
        }
    }
    out
}

fn decimal_decode(v: &[i64], e: i32, dtype: DType, side: Option<&[u8]>) -> Result<Data> {
    let scale = pow10(e);
    let mask = match side {
        Some(s) if !s.is_empty() => Some(unpack_bits(&zstd_decompress(s)?, v.len())?),
        _ => None,
    };
    let special = |i: usize| -> Result<Option<f64>> {
        match &mask {
            Some(m) if m[i] => match v[i] {
                0 => Ok(Some(f64::NAN)),
                1 => Ok(Some(-0.0)),
                _ => bail!("decimal: a masked value must be stored as 0 (NaN) or 1 (-0.0)"),
            },
            _ => Ok(None),
        }
    };
    Ok(match dtype {
        DType::Float64 => {
            let mut out = Vec::with_capacity(v.len());
            for (i, &x) in v.iter().enumerate() {
                out.push(match special(i)? {
                    Some(s) if s.is_nan() => f64::from_bits(0x7FF8000000000000),
                    Some(s) => s,
                    None => x as f64 / scale,
                });
            }
            Data::Float64(out)
        }
        DType::Float32 => {
            let mut out = Vec::with_capacity(v.len());
            for (i, &x) in v.iter().enumerate() {
                out.push(match special(i)? {
                    Some(s) if s.is_nan() => f32::from_bits(0x7FC00000),
                    Some(_) => -0.0f32,
                    None => (x as f64 / scale) as f32,
                });
            }
            Data::Float32(out)
        }
        _ => bail!("decimal applies to floats only"),
    })
}

// --- encoding ---------------------------------------------------------------------------------

/// Canonical quiet NaN bits, the only NaN `decimal` restores (SPEC §5).
const CANONICAL_NAN32: u32 = 0x7FC00000;
const CANONICAL_NAN64: u64 = 0x7FF8000000000000;

/// Floats as the decimal filter sees them.
trait Flt: crate::data::Element + PartialEq {
    fn to64(self) -> f64;
    fn from64(v: f64) -> Self;
    fn is_nan_(self) -> bool;
    fn is_inf_(self) -> bool;
    fn neg_zero(self) -> bool;
    fn canonical_nan(self) -> bool;
}

macro_rules! flt {
    ($t:ty, $canon:expr) => {
        impl Flt for $t {
            fn to64(self) -> f64 {
                self as f64
            }
            fn from64(v: f64) -> Self {
                v as $t
            }
            fn is_nan_(self) -> bool {
                self.is_nan()
            }
            fn is_inf_(self) -> bool {
                self.is_infinite()
            }
            fn neg_zero(self) -> bool {
                self == 0.0 && self.is_sign_negative()
            }
            fn canonical_nan(self) -> bool {
                self.to_bits() as u64 == $canon as u64
            }
        }
    };
}
flt!(f32, CANONICAL_NAN32);
flt!(f64, CANONICAL_NAN64);

/// `decimal`: None when the values can't be stored exactly (the pipeline doesn't apply).
/// Returns the integers and, with `mask`, the side data (empty when nothing is masked).
fn decimal_values<T: Flt>(a: &[T], e: i32, mask: bool) -> Option<(Vec<i64>, Option<Vec<u8>>)> {
    if a.iter().any(|v| v.is_inf_()) {
        return None;
    }
    let special: Vec<bool> = a.iter().map(|v| v.is_nan_() || v.neg_zero()).collect();
    let any = special.iter().any(|&b| b);
    if any {
        if !mask {
            return None;
        }
        if a.iter().any(|v| v.is_nan_() && !v.canonical_nan()) {
            return None;
        }
    }
    let scale = pow10(e);
    let mut ints = Vec::with_capacity(a.len());
    for (&v, &m) in a.iter().zip(&special) {
        let v = if m { T::from64(0.0) } else { v };
        let r = (v.to64() * scale).round_ties_even();
        if r.abs() >= 9007199254740992.0 {
            return None;
        }
        let i = r as i64;
        if T::from64(i as f64 / scale).bits() != v.bits() {
            return None;
        }
        ints.push(i);
    }
    if !mask {
        return Some((ints, None));
    }
    if !any {
        return Some((ints, Some(Vec::new())));
    }
    for (i, v) in a.iter().enumerate() {
        if v.neg_zero() {
            ints[i] = 1; // under the mask: 0 stands for NaN, 1 for -0.0 (SPEC §5)
        }
    }
    Some((ints, Some(zstd_compress(&pack_bits(&special), 5))))
}

fn decimal_encode(a: &Data, e: i32, mask: bool) -> Option<(Data, Option<Vec<u8>>)> {
    let (ints, side) = match a {
        Data::Float32(v) => decimal_values(v, e, mask)?,
        Data::Float64(v) => decimal_values(v, e, mask)?,
        _ => return None,
    };
    Some((Data::Int64(ints), side))
}

/// `v[j] = op(v[j], v[j-1])` along `axis`, using the original values (back to front).
fn backward<T: Copy>(v: &mut [T], shape: &[usize], axis: usize, op: impl Fn(T, T) -> T) {
    let inner: usize = shape[axis + 1..].iter().product();
    let len = shape[axis];
    if len < 2 || inner == 0 {
        return;
    }
    for blk in v.chunks_mut(inner * len) {
        for j in (1..len).rev() {
            let (prev, cur) = blk[(j - 1) * inner..(j + 1) * inner].split_at_mut(inner);
            for (c, p) in cur.iter_mut().zip(prev.iter()) {
                *c = op(*c, *p);
            }
        }
    }
}

fn delta_encode(a: &Data, shape: &[usize], axis: usize) -> Option<Data> {
    macro_rules! go {
        ($v:expr, $var:ident) => {{
            let mut v = $v.clone();
            backward(&mut v, shape, axis, |c, p| c.wrapping_sub(p));
            Data::$var(v)
        }};
    }
    Some(match a {
        Data::Int8(v) => go!(v, Int8),
        Data::Int16(v) => go!(v, Int16),
        Data::Int32(v) => go!(v, Int32),
        Data::Int64(v) => go!(v, Int64),
        Data::UInt8(v) => go!(v, UInt8),
        Data::UInt16(v) => go!(v, UInt16),
        Data::UInt32(v) => go!(v, UInt32),
        Data::UInt64(v) => go!(v, UInt64),
        _ => return None,
    })
}

fn xor_encode(a: &Data, shape: &[usize], axis: usize) -> Option<Data> {
    Some(match a {
        Data::Float32(v) => {
            let mut u: Vec<u32> = v.iter().map(|x| x.to_bits()).collect();
            backward(&mut u, shape, axis, |c, p| c ^ p);
            Data::UInt32(u)
        }
        Data::Float64(v) => {
            let mut u: Vec<u64> = v.iter().map(|x| x.to_bits()).collect();
            backward(&mut u, shape, axis, |c, p| c ^ p);
            Data::UInt64(u)
        }
        _ => return None,
    })
}

fn pcodec_encode(a: &Data, level: usize) -> Result<Option<Vec<u8>>> {
    fn go<T: pco::data_types::Number>(v: &[T], level: usize) -> Result<Option<Vec<u8>>> {
        let cfg = pco::ChunkConfig::default().with_compression_level(level);
        pco::standalone::simple_compress(v, &cfg).map(Some).map_err(|e| format_err(format!("pcodec: {e}")))
    }
    match a {
        Data::Int16(v) => go(v, level),
        Data::Int32(v) => go(v, level),
        Data::Int64(v) => go(v, level),
        Data::UInt16(v) => go(v, level),
        Data::UInt32(v) => go(v, level),
        Data::UInt64(v) => go(v, level),
        Data::Float32(v) => go(v, level),
        Data::Float64(v) => go(v, level),
        _ => Ok(None),
    }
}

pub fn zstd_compress(b: &[u8], level: i32) -> Vec<u8> {
    zstd::bulk::compress(b, level).expect("zstd compression of an in-memory buffer")
}

/// Encode `a` (shape `shape`) with `p`; None when the pipeline doesn't apply to the values
/// (decimal values that don't round-trip, pcodec on bytes, a filter on the wrong type).
pub fn encode(a: &Data, shape: &[usize], p: &Pipeline) -> Result<Option<Vec<u8>>> {
    let mut cur: Option<Data> = None;
    let mut sides = Vec::new();
    for s in &p.filters {
        let x = cur.as_ref().unwrap_or(a);
        let next = match *s {
            Step::Decimal { exponent, mask } => match decimal_encode(x, exponent, mask) {
                Some((d, side)) => {
                    if let Some(side) = side {
                        sides.extend_from_slice(&(side.len() as u32).to_le_bytes());
                        sides.extend_from_slice(&side);
                    }
                    Some(d)
                }
                None => None,
            },
            Step::Delta { axis } => {
                check_axis(axis, shape)?;
                delta_encode(x, shape, axis)
            }
            Step::Xor { axis } => {
                check_axis(axis, shape)?;
                xor_encode(x, shape, axis)
            }
            _ => unreachable!(),
        };
        match next {
            Some(d) => cur = Some(d),
            None => return Ok(None),
        }
    }
    let x = cur.as_ref().unwrap_or(a);
    let mut b = match p.serializer {
        Step::Bytes => x.to_le_bytes(),
        Step::Pcodec { level } => match pcodec_encode(x, level)? {
            Some(b) => b,
            None => return Ok(None),
        },
        _ => unreachable!(),
    };
    for s in &p.compressors {
        b = match *s {
            Step::Shuffle { element_size } => shuffle(&b, element_size),
            Step::Zstd { level } => zstd_compress(&b, level),
            _ => unreachable!(),
        };
    }
    sides.extend_from_slice(&b);
    Ok(Some(sides))
}

/// How `encode_best` picks a pipeline per chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    /// Estimate every pipeline with fast zstd, then fully encode those within 10% of the best.
    Ranked,
    /// Encode with every pipeline; keep the smallest.
    Smallest,
    /// The first pipeline that applies.
    First,
}

impl Selection {
    pub fn parse(s: &str) -> Result<Selection> {
        Ok(match s {
            "ranked" => Selection::Ranked,
            "smallest" => Selection::Smallest,
            "first" => Selection::First,
            _ => bail!("unknown codec_selection {s:?}"),
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Selection::Ranked => "ranked",
            Selection::Smallest => "smallest",
            Selection::First => "first",
        }
    }
}

const RANK_MARGIN: f64 = 0.10;
const RANK_ZSTD_LEVEL: i32 = 1;

/// Encode with one of `pipelines`: (pipeline index, bytes).
pub fn encode_best(a: &Data, shape: &[usize], pipelines: &[Pipeline], mode: Selection) -> Result<(usize, Vec<u8>)> {
    if pipelines.is_empty() {
        bail!("no pipelines");
    }
    if mode == Selection::Ranked {
        let mut est = Vec::new();
        for (i, p) in pipelines[..pipelines.len() - 1].iter().enumerate() {
            let mut q = p.clone();
            for s in &mut q.compressors {
                if let Step::Zstd { level } = s {
                    *level = (*level).min(RANK_ZSTD_LEVEL);
                }
            }
            if let Some(b) = encode(a, shape, &q)? {
                est.push((i, q == *p, b));
            }
        }
        if est.is_empty() {
            let i = pipelines.len() - 1;
            return match encode(a, shape, &pipelines[i])? {
                Some(b) => Ok((i, b)),
                None => bail!("no pipeline could encode the chunk (last pipeline must be unconditional)"),
            };
        }
        let low = est.iter().map(|e| e.2.len()).min().unwrap() as f64;
        let mut best: Option<(usize, Vec<u8>)> = None;
        for (i, exact, b) in est {
            if b.len() as f64 <= low * (1.0 + RANK_MARGIN) {
                let b = if exact { b } else { encode(a, shape, &pipelines[i])?.expect("applied in the estimate") };
                if best.as_ref().is_none_or(|x| b.len() < x.1.len()) {
                    best = Some((i, b));
                }
            }
        }
        return Ok(best.unwrap());
    }
    let mut best: Option<(usize, Vec<u8>)> = None;
    for (i, p) in pipelines.iter().enumerate() {
        let Some(b) = encode(a, shape, p)? else { continue };
        if best.as_ref().is_none_or(|x| b.len() < x.1.len()) {
            best = Some((i, b));
        }
        if mode == Selection::First {
            break;
        }
    }
    best.ok_or_else(|| format_err("no pipeline could encode the chunk (last pipeline must be unconditional)"))
}

/// Smallest e in 0..=6 such that every finite value except -0.0 round-trips through
/// `round(v · 10^e)`; None for non-floats or when there is none.
pub fn detect_decimal_exponent(sample: &Data) -> Option<i32> {
    fn go<T: Flt>(s: &[T]) -> Option<i32> {
        let v: Vec<T> = s.iter().copied().filter(|x| !x.is_nan_() && !x.is_inf_() && !x.neg_zero()).collect();
        if v.is_empty() {
            return None;
        }
        (0..=6).find(|&e| decimal_values(&v, e, false).is_some())
    }
    match sample {
        Data::Float32(v) => go(v),
        Data::Float64(v) => go(v),
        _ => None,
    }
}

/// Candidate pipelines for an array (SPEC §5); `axis` is the dimension to try delta/xor
/// along (a sorted axis such as time). The last is the unconditional fallback.
pub fn default_pipelines(dtype: DType, axis: Option<usize>, sample: Option<&Data>) -> Vec<Pipeline> {
    let ts = dtype.size();
    let p = |steps: Vec<Step>| {
        let i = steps.iter().position(Step::is_serializer).unwrap();
        Pipeline { filters: steps[..i].to_vec(), serializer: steps[i].clone(), compressors: steps[i + 1..].to_vec() }
    };
    let mut out = Vec::new();
    if dtype.is_float() {
        if let Some(e) = sample.and_then(detect_decimal_exponent) {
            let mut s = vec![Step::Decimal { exponent: e, mask: true }];
            if let Some(a) = axis {
                s.push(Step::Delta { axis: a });
            }
            s.push(Step::Pcodec { level: 8 });
            out.push(p(s));
        }
        if let Some(a) = axis {
            out.push(p(vec![Step::Xor { axis: a }, Step::Bytes, Step::Shuffle { element_size: ts }, Step::Zstd { level: 5 }]));
        }
        out.push(p(vec![Step::Pcodec { level: 8 }]));
    } else if dtype.is_int() {
        let shuf: Vec<Step> = if ts >= 2 { vec![Step::Shuffle { element_size: ts }] } else { vec![] };
        if let Some(a) = axis {
            if ts >= 2 {
                out.push(p(vec![Step::Delta { axis: a }, Step::Pcodec { level: 8 }]));
            }
            out.push(p([vec![Step::Delta { axis: a }, Step::Bytes], shuf.clone(), vec![Step::Zstd { level: 5 }]].concat()));
        }
        if !shuf.is_empty() {
            out.push(p([vec![Step::Bytes], shuf, vec![Step::Zstd { level: 5 }]].concat()));
        }
    }
    out.push(p(vec![Step::Bytes, Step::Zstd { level: 5 }]));
    out
}

/// Check a pipeline built by hand.
pub fn validate(p: &Pipeline) -> Result<()> {
    if !p.filters.iter().all(Step::is_filter) || !p.serializer.is_serializer() {
        bail!("misplaced step in pipeline {}", p.to_json());
    }
    for s in &p.compressors {
        match s {
            Step::Shuffle { element_size: 2 | 4 | 8 } | Step::Zstd { .. } => {}
            Step::Shuffle { .. } => bail!("shuffle needs element_size 2, 4 or 8"),
            _ => bail!("misplaced step in pipeline {}", p.to_json()),
        }
    }
    Ok(())
}

/// A JSON object for a step name, for building pipelines by hand.
pub fn step_json(name: &str, params: &[(&str, Value)]) -> Value {
    let mut m = Map::new();
    m.insert("name".into(), Value::String(name.into()));
    for (k, v) in params {
        m.insert((*k).into(), v.clone());
    }
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shuffle_round_trip() {
        let b: Vec<u8> = (0..23).collect();
        assert_eq!(unshuffle(&shuffle(&b, 4), 4), b);
        assert_eq!(shuffle(&[1, 2, 3, 4, 5, 6, 7, 8], 4), vec![1, 5, 2, 6, 3, 7, 4, 8]);
    }

    #[test]
    fn running_along_axes() {
        let mut v: Vec<i32> = vec![1, 1, 1, 1, 1, 1];
        accumulate(&mut v, &[2, 3], 1, Running::Add);
        assert_eq!(v, vec![1, 2, 3, 1, 2, 3]);
        let mut v: Vec<i32> = vec![1, 1, 1, 1, 1, 1];
        accumulate(&mut v, &[2, 3], 0, Running::Add);
        assert_eq!(v, vec![1, 1, 1, 2, 2, 2]);
    }

    #[test]
    fn bits() {
        let b = vec![true, false, true, true, false, false, false, false, true];
        assert_eq!(unpack_bits(&pack_bits(&b), 9).unwrap(), b);
        assert_eq!(pack_bits(&b)[0], 0b1011_0000);
    }
}
