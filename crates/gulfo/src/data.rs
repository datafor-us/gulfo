//! In-memory arrays: element types, typed buffers and n-dimensional arrays.

use serde_json::Value;

use crate::error::{Result, bail, format_err, value_err};

/// Element type of an array (SPEC §2.4 `dtype`), named as in numpy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DType {
    Bool,
    Int8,
    Int16,
    Int32,
    Int64,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    Float32,
    Float64,
}

impl DType {
    pub fn parse(s: &str) -> Result<DType> {
        Ok(match s {
            "bool" => DType::Bool,
            "int8" => DType::Int8,
            "int16" => DType::Int16,
            "int32" => DType::Int32,
            "int64" => DType::Int64,
            "uint8" => DType::UInt8,
            "uint16" => DType::UInt16,
            "uint32" => DType::UInt32,
            "uint64" => DType::UInt64,
            "float32" => DType::Float32,
            "float64" => DType::Float64,
            _ => bail!("unsupported dtype {s:?}"),
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            DType::Bool => "bool",
            DType::Int8 => "int8",
            DType::Int16 => "int16",
            DType::Int32 => "int32",
            DType::Int64 => "int64",
            DType::UInt8 => "uint8",
            DType::UInt16 => "uint16",
            DType::UInt32 => "uint32",
            DType::UInt64 => "uint64",
            DType::Float32 => "float32",
            DType::Float64 => "float64",
        }
    }

    pub fn size(self) -> usize {
        match self {
            DType::Bool | DType::Int8 | DType::UInt8 => 1,
            DType::Int16 | DType::UInt16 => 2,
            DType::Int32 | DType::UInt32 | DType::Float32 => 4,
            DType::Int64 | DType::UInt64 | DType::Float64 => 8,
        }
    }

    pub fn is_float(self) -> bool {
        matches!(self, DType::Float32 | DType::Float64)
    }

    pub fn is_int(self) -> bool {
        !self.is_float() && self != DType::Bool
    }

    /// The unsigned integer type of the same size.
    pub fn uint_of_size(size: usize) -> Result<DType> {
        Ok(match size {
            1 => DType::UInt8,
            2 => DType::UInt16,
            4 => DType::UInt32,
            8 => DType::UInt64,
            _ => bail!("no unsigned type of {size} bytes"),
        })
    }
}

/// A scalar of any element type: fill values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scalar {
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
}

impl Scalar {
    /// A fill value from the manifest (SPEC §2.4): a number, `"NaN"`, `"Infinity"`,
    /// `"-Infinity"`, a boolean, or null (unwritten positions read as 0 or false).
    pub fn from_json(v: &Value) -> Result<Scalar> {
        Ok(match v {
            Value::Null => Scalar::Int(0),
            Value::Bool(b) => Scalar::Bool(*b),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Scalar::Int(i)
                } else if let Some(u) = n.as_u64() {
                    Scalar::UInt(u)
                } else {
                    Scalar::Float(n.as_f64().unwrap_or(f64::NAN))
                }
            }
            Value::String(s) => match s.as_str() {
                "NaN" => Scalar::Float(f64::NAN),
                "Infinity" => Scalar::Float(f64::INFINITY),
                "-Infinity" => Scalar::Float(f64::NEG_INFINITY),
                _ if is_int_string(s) => match s.parse::<i64>() {
                    Ok(i) => Scalar::Int(i),
                    Err(_) => Scalar::UInt(s.parse::<u64>().map_err(|_| format_err(format!("fill value {s:?} is out of range")))?),
                },
                _ => bail!("bad fill value {s:?}"),
            },
            _ => bail!("bad fill value {v}"),
        })
    }

    pub fn as_f64(self) -> f64 {
        match self {
            Scalar::Bool(b) => b as u8 as f64,
            Scalar::Int(i) => i as f64,
            Scalar::UInt(u) => u as f64,
            Scalar::Float(f) => f,
        }
    }

    pub fn as_i64(self) -> i64 {
        match self {
            Scalar::Bool(b) => b as i64,
            Scalar::Int(i) => i,
            Scalar::UInt(u) => u as i64,
            Scalar::Float(f) => f as i64,
        }
    }

    pub fn as_u64(self) -> u64 {
        match self {
            Scalar::Bool(b) => b as u64,
            Scalar::Int(i) => i as u64,
            Scalar::UInt(u) => u,
            Scalar::Float(f) => f as u64,
        }
    }
}

/// Whether `s` is a decimal integer string: digits with an optional leading `-` (SPEC §2.4).
fn is_int_string(s: &str) -> bool {
    let d = s.strip_prefix('-').unwrap_or(s);
    !d.is_empty() && d.bytes().all(|c| c.is_ascii_digit())
}

/// Largest integer magnitude written as a JSON number; larger ones are strings (SPEC §2.4).
const JSON_INT_MAX: u64 = 1 << 53;

/// A typed buffer. `Bool` holds 0 or 1 per element.
#[derive(Clone, Debug)]
pub enum Data {
    Bool(Vec<u8>),
    Int8(Vec<i8>),
    Int16(Vec<i16>),
    Int32(Vec<i32>),
    Int64(Vec<i64>),
    UInt8(Vec<u8>),
    UInt16(Vec<u16>),
    UInt32(Vec<u32>),
    UInt64(Vec<u64>),
    Float32(Vec<f32>),
    Float64(Vec<f64>),
}

/// Run `$body` with `$v` bound to the vector inside a `Data`, whatever its type.
macro_rules! with_data {
    ($data:expr, $v:ident => $body:expr) => {
        match $data {
            $crate::data::Data::Bool($v) => $body,
            $crate::data::Data::Int8($v) => $body,
            $crate::data::Data::Int16($v) => $body,
            $crate::data::Data::Int32($v) => $body,
            $crate::data::Data::Int64($v) => $body,
            $crate::data::Data::UInt8($v) => $body,
            $crate::data::Data::UInt16($v) => $body,
            $crate::data::Data::UInt32($v) => $body,
            $crate::data::Data::UInt64($v) => $body,
            $crate::data::Data::Float32($v) => $body,
            $crate::data::Data::Float64($v) => $body,
        }
    };
}
pub(crate) use with_data;

/// Run `$body` with `$a` and `$b` bound to the vectors of two `Data` of the same type;
/// `$else` when the types differ.
macro_rules! with_data2 {
    ($x:expr, $y:expr, $a:ident, $b:ident => $body:expr, $else:expr) => {{
        use $crate::data::Data as D;
        match ($x, $y) {
            (D::Bool($a), D::Bool($b)) => $body,
            (D::Int8($a), D::Int8($b)) => $body,
            (D::Int16($a), D::Int16($b)) => $body,
            (D::Int32($a), D::Int32($b)) => $body,
            (D::Int64($a), D::Int64($b)) => $body,
            (D::UInt8($a), D::UInt8($b)) => $body,
            (D::UInt16($a), D::UInt16($b)) => $body,
            (D::UInt32($a), D::UInt32($b)) => $body,
            (D::UInt64($a), D::UInt64($b)) => $body,
            (D::Float32($a), D::Float32($b)) => $body,
            (D::Float64($a), D::Float64($b)) => $body,
            _ => $else,
        }
    }};
}

#[cfg(feature = "analysis")]
pub(crate) use with_data2;

/// Numbers that can be read from and written as little-endian bytes.
pub trait Element: Copy + Default + Send + Sync + 'static {
    const SIZE: usize;
    fn read_le(b: &[u8]) -> Self;
    fn write_le(self, out: &mut Vec<u8>);
    fn from_scalar(s: Scalar) -> Self;
    /// The bits of the value, widened to 64 bits (exact comparison, NaN included).
    fn bits(self) -> u64;
    fn to_f64(self) -> f64;
}

macro_rules! element {
    ($t:ty, int) => {
        element!(@impl $t, |s: Scalar| match s {
            Scalar::Float(f) => f as $t,
            Scalar::UInt(u) => u as $t,
            s => s.as_i64() as $t,
        }, |v: $t| v as u64);
    };
    ($t:ty, float) => {
        element!(@impl $t, |s: Scalar| s.as_f64() as $t, |v: $t| v.to_bits() as u64);
    };
    (@impl $t:ty, $from:expr, $bits:expr) => {
        impl Element for $t {
            const SIZE: usize = std::mem::size_of::<$t>();
            fn read_le(b: &[u8]) -> Self {
                <$t>::from_le_bytes(b[..Self::SIZE].try_into().unwrap())
            }
            fn write_le(self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }
            fn from_scalar(s: Scalar) -> Self {
                ($from)(s)
            }
            fn bits(self) -> u64 {
                ($bits)(self)
            }
            fn to_f64(self) -> f64 {
                self as f64
            }
        }
    };
}
element!(i8, int);
element!(i16, int);
element!(i32, int);
element!(i64, int);
element!(u8, int);
element!(u16, int);
element!(u32, int);
element!(u64, int);
element!(f32, float);
element!(f64, float);

pub(crate) fn vec_from_le<T: Element>(b: &[u8]) -> Vec<T> {
    b.chunks_exact(T::SIZE).map(T::read_le).collect()
}

impl Data {
    pub fn dtype(&self) -> DType {
        match self {
            Data::Bool(_) => DType::Bool,
            Data::Int8(_) => DType::Int8,
            Data::Int16(_) => DType::Int16,
            Data::Int32(_) => DType::Int32,
            Data::Int64(_) => DType::Int64,
            Data::UInt8(_) => DType::UInt8,
            Data::UInt16(_) => DType::UInt16,
            Data::UInt32(_) => DType::UInt32,
            Data::UInt64(_) => DType::UInt64,
            Data::Float32(_) => DType::Float32,
            Data::Float64(_) => DType::Float64,
        }
    }

    pub fn len(&self) -> usize {
        with_data!(self, v => v.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `n` elements equal to `fill`, cast to `dtype`.
    pub fn filled(dtype: DType, n: usize, fill: Scalar) -> Data {
        match dtype {
            DType::Bool => Data::Bool(vec![(fill.as_f64() != 0.0) as u8; n]),
            DType::Int8 => Data::Int8(vec![i8::from_scalar(fill); n]),
            DType::Int16 => Data::Int16(vec![i16::from_scalar(fill); n]),
            DType::Int32 => Data::Int32(vec![i32::from_scalar(fill); n]),
            DType::Int64 => Data::Int64(vec![i64::from_scalar(fill); n]),
            DType::UInt8 => Data::UInt8(vec![u8::from_scalar(fill); n]),
            DType::UInt16 => Data::UInt16(vec![u16::from_scalar(fill); n]),
            DType::UInt32 => Data::UInt32(vec![u32::from_scalar(fill); n]),
            DType::UInt64 => Data::UInt64(vec![u64::from_scalar(fill); n]),
            DType::Float32 => Data::Float32(vec![f32::from_scalar(fill); n]),
            DType::Float64 => Data::Float64(vec![f64::from_scalar(fill); n]),
        }
    }

    /// `values` cast to `dtype`.
    pub fn from_scalars(dtype: DType, values: &[Scalar]) -> Data {
        fn go<T: Element>(v: &[Scalar]) -> Vec<T> {
            v.iter().map(|&s| T::from_scalar(s)).collect()
        }
        match dtype {
            DType::Bool => Data::Bool(values.iter().map(|s| (s.as_f64() != 0.0) as u8).collect()),
            DType::Int8 => Data::Int8(go(values)),
            DType::Int16 => Data::Int16(go(values)),
            DType::Int32 => Data::Int32(go(values)),
            DType::Int64 => Data::Int64(go(values)),
            DType::UInt8 => Data::UInt8(go(values)),
            DType::UInt16 => Data::UInt16(go(values)),
            DType::UInt32 => Data::UInt32(go(values)),
            DType::UInt64 => Data::UInt64(go(values)),
            DType::Float32 => Data::Float32(go(values)),
            DType::Float64 => Data::Float64(go(values)),
        }
    }

    /// Element `i`.
    pub fn scalar(&self, i: usize) -> Scalar {
        match self {
            Data::Bool(v) => Scalar::Bool(v[i] != 0),
            Data::Int8(v) => Scalar::Int(v[i] as i64),
            Data::Int16(v) => Scalar::Int(v[i] as i64),
            Data::Int32(v) => Scalar::Int(v[i] as i64),
            Data::Int64(v) => Scalar::Int(v[i]),
            Data::UInt8(v) => Scalar::UInt(v[i] as u64),
            Data::UInt16(v) => Scalar::UInt(v[i] as u64),
            Data::UInt32(v) => Scalar::UInt(v[i] as u64),
            Data::UInt64(v) => Scalar::UInt(v[i]),
            Data::Float32(v) => Scalar::Float(v[i] as f64),
            Data::Float64(v) => Scalar::Float(v[i]),
        }
    }

    /// `n` elements with all bits zero, allocated without writing them (the pages are mapped
    /// on first use).
    pub fn zeroed(dtype: DType, n: usize) -> Data {
        match dtype {
            DType::Bool => Data::Bool(vec![0; n]),
            DType::Int8 => Data::Int8(vec![0; n]),
            DType::Int16 => Data::Int16(vec![0; n]),
            DType::Int32 => Data::Int32(vec![0; n]),
            DType::Int64 => Data::Int64(vec![0; n]),
            DType::UInt8 => Data::UInt8(vec![0; n]),
            DType::UInt16 => Data::UInt16(vec![0; n]),
            DType::UInt32 => Data::UInt32(vec![0; n]),
            DType::UInt64 => Data::UInt64(vec![0; n]),
            DType::Float32 => Data::Float32(vec![0.0; n]),
            DType::Float64 => Data::Float64(vec![0.0; n]),
        }
    }

    /// Elements from little-endian bytes. Bool bytes other than 0 read as true.
    pub fn from_le_bytes(dtype: DType, b: &[u8]) -> Result<Data> {
        if !b.len().is_multiple_of(dtype.size()) {
            bail!("{} bytes is not a whole number of {} values", b.len(), dtype.name());
        }
        Ok(match dtype {
            DType::Bool => Data::Bool(b.iter().map(|&x| (x != 0) as u8).collect()),
            DType::Int8 => Data::Int8(b.iter().map(|&x| x as i8).collect()),
            DType::UInt8 => Data::UInt8(b.to_vec()),
            DType::Int16 => Data::Int16(vec_from_le(b)),
            DType::Int32 => Data::Int32(vec_from_le(b)),
            DType::Int64 => Data::Int64(vec_from_le(b)),
            DType::UInt16 => Data::UInt16(vec_from_le(b)),
            DType::UInt32 => Data::UInt32(vec_from_le(b)),
            DType::UInt64 => Data::UInt64(vec_from_le(b)),
            DType::Float32 => Data::Float32(vec_from_le(b)),
            DType::Float64 => Data::Float64(vec_from_le(b)),
        })
    }

    /// The values as little-endian bytes: a view of the buffer on little-endian targets.
    pub fn le_bytes(&self) -> std::borrow::Cow<'_, [u8]> {
        #[cfg(target_endian = "little")]
        {
            // SAFETY: every variant holds plain numbers (bool as u8) with no padding, so
            // their memory is a valid byte slice of the same total size.
            with_data!(self, v => std::borrow::Cow::Borrowed(unsafe {
                std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), std::mem::size_of_val(v.as_slice()))
            }))
        }
        #[cfg(not(target_endian = "little"))]
        {
            std::borrow::Cow::Owned(self.to_le_bytes())
        }
    }

    #[cfg(target_endian = "little")]
    pub fn to_le_bytes(&self) -> Vec<u8> {
        self.le_bytes().into_owned()
    }

    #[cfg(not(target_endian = "little"))]
    pub fn to_le_bytes(&self) -> Vec<u8> {
        match self {
            Data::Bool(v) | Data::UInt8(v) => v.clone(),
            Data::Int8(v) => v.iter().map(|&x| x as u8).collect(),
            Data::Int16(v) => vec_to_le(v),
            Data::Int32(v) => vec_to_le(v),
            Data::Int64(v) => vec_to_le(v),
            Data::UInt16(v) => vec_to_le(v),
            Data::UInt32(v) => vec_to_le(v),
            Data::UInt64(v) => vec_to_le(v),
            Data::Float32(v) => vec_to_le(v),
            Data::Float64(v) => vec_to_le(v),
        }
    }

    /// Whether two buffers hold the same type and bit patterns (NaN equals NaN).
    pub fn bit_eq(&self, other: &Data) -> bool {
        with_data2!(self, other, a, b => a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| Element::bits(*x) == Element::bits(*y)), false)
    }

    /// Element `i` as f64 (for inspection and tests).
    pub fn get_f64(&self, i: usize) -> f64 {
        match self {
            Data::Bool(v) | Data::UInt8(v) => v[i] as f64,
            Data::Int8(v) => v[i] as f64,
            Data::Int16(v) => v[i] as f64,
            Data::Int32(v) => v[i] as f64,
            Data::Int64(v) => v[i] as f64,
            Data::UInt16(v) => v[i] as f64,
            Data::UInt32(v) => v[i] as f64,
            Data::UInt64(v) => v[i] as f64,
            Data::Float32(v) => v[i] as f64,
            Data::Float64(v) => v[i],
        }
    }
}

impl PartialEq for Data {
    fn eq(&self, other: &Data) -> bool {
        self.bit_eq(other)
    }
}

/// An n-dimensional array in C order.
#[derive(Clone, Debug)]
pub struct NdArray {
    pub shape: Vec<usize>,
    pub data: Data,
}

impl NdArray {
    pub fn full(dtype: DType, shape: &[usize], fill: Scalar) -> NdArray {
        NdArray { shape: shape.to_vec(), data: Data::filled(dtype, shape.iter().product(), fill) }
    }

    /// An array of zero bits (see `Data::zeroed`).
    pub(crate) fn zeroed(dtype: DType, shape: &[usize]) -> NdArray {
        NdArray { shape: shape.to_vec(), data: Data::zeroed(dtype, shape.iter().product()) }
    }

    pub fn new(shape: Vec<usize>, data: Data) -> Result<NdArray> {
        let n: usize = shape.iter().product();
        if data.len() != n {
            return Err(value_err(format!("{} values for shape {:?}", data.len(), shape)));
        }
        Ok(NdArray { shape, data })
    }

    pub fn dtype(&self) -> DType {
        self.data.dtype()
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

pub(crate) fn strides(shape: &[usize]) -> Vec<usize> {
    let mut s = vec![1; shape.len()];
    for i in (0..shape.len().saturating_sub(1)).rev() {
        s[i] = s[i + 1] * shape[i + 1];
    }
    s
}

/// Copy the cross product of per-axis positions: `dst[dpos[0][i], dpos[1][j], ...] =
/// src[spos[0][i], spos[1][j], ...]`.
pub(crate) fn scatter<T: Copy>(
    src: &[T],
    src_shape: &[usize],
    spos: &[Vec<usize>],
    dst: &mut [T],
    dst_shape: &[usize],
    dpos: &[Vec<usize>],
) {
    check_scatter(src.len(), src_shape, spos, dst.len(), dst_shape, dpos);
    // SAFETY: every position is checked against its shape, and the shapes against the lengths
    unsafe { scatter_raw(src, src_shape, spos, dst.as_mut_ptr(), dst_shape, dpos) }
}

/// Panic unless every position of a scatter is inside its array.
fn check_scatter(src_len: usize, src_shape: &[usize], spos: &[Vec<usize>], dst_len: usize, dst_shape: &[usize], dpos: &[Vec<usize>]) {
    let nd = src_shape.len();
    assert!(spos.len() == nd && dpos.len() == nd && dst_shape.len() == nd, "scatter: dimensions differ");
    assert!(
        src_len == src_shape.iter().product::<usize>() && dst_len == dst_shape.iter().product::<usize>(),
        "scatter: shape and length differ"
    );
    for a in 0..nd {
        assert!(spos[a].len() == dpos[a].len(), "scatter: position counts differ");
        assert!(spos[a].iter().all(|&p| p < src_shape[a]) && dpos[a].iter().all(|&p| p < dst_shape[a]), "scatter: position out of range");
    }
}

/// `scatter` into memory that other threads may be writing elsewhere.
///
/// # Safety
/// The positions must have passed `check_scatter`, with `dst` pointing at `dst_len` elements,
/// and no other thread may access the elements written here at the same time.
unsafe fn scatter_raw<T: Copy>(src: &[T], src_shape: &[usize], spos: &[Vec<usize>], dst: *mut T, dst_shape: &[usize], dpos: &[Vec<usize>]) {
    let nd = src_shape.len();
    if spos.iter().any(|p| p.is_empty()) {
        return;
    }
    if nd == 0 {
        unsafe { *dst = src[0] };
        return;
    }
    let ss = strides(src_shape);
    let ds = strides(dst_shape);
    let last = nd - 1;
    let consecutive = |p: &[usize]| p.windows(2).all(|w| w[1] == w[0] + 1);
    // along the last axis: one copy per row when both sides are runs
    let run = (consecutive(&spos[last]) && consecutive(&dpos[last])).then(|| (spos[last][0], dpos[last][0], spos[last].len()));
    let mut idx = vec![0usize; nd];
    loop {
        let mut so = 0;
        let mut d_o = 0;
        for a in 0..last {
            so += spos[a][idx[a]] * ss[a];
            d_o += dpos[a][idx[a]] * ds[a];
        }
        match run {
            Some((s, d, n)) => {
                let from = &src[so + s..so + s + n];
                unsafe { std::ptr::copy_nonoverlapping(from.as_ptr(), dst.add(d_o + d), n) }
            }
            None => {
                for (s, d) in spos[last].iter().zip(dpos[last].iter()) {
                    unsafe { *dst.add(d_o + d) = src[so + s] };
                }
            }
        }
        // advance the odometer over the leading axes
        let mut a = last;
        loop {
            if a == 0 {
                return;
            }
            a -= 1;
            idx[a] += 1;
            if idx[a] < spos[a].len() {
                break;
            }
            idx[a] = 0;
        }
    }
}

/// An array that worker threads fill in parts: each part goes to positions no other part
/// writes (see `Array::gather`).
pub(crate) struct SharedOut<'a> {
    ptr: *mut u8,
    dtype: DType,
    shape: Vec<usize>,
    len: usize,
    _out: std::marker::PhantomData<DataMut<'a>>,
}

// SAFETY: threads write through the pointer only at disjoint positions (`scatter`'s contract)
unsafe impl Send for SharedOut<'_> {}
unsafe impl Sync for SharedOut<'_> {}

impl<'a> SharedOut<'a> {
    pub(crate) fn new(shape: &[usize], out: DataMut<'a>) -> SharedOut<'a> {
        let (dtype, len) = (out.dtype(), out.len());
        let ptr = match out {
            DataMut::Bool(v) | DataMut::UInt8(v) => v.as_mut_ptr().cast::<u8>(),
            DataMut::Int8(v) => v.as_mut_ptr().cast(),
            DataMut::Int16(v) => v.as_mut_ptr().cast(),
            DataMut::Int32(v) => v.as_mut_ptr().cast(),
            DataMut::Int64(v) => v.as_mut_ptr().cast(),
            DataMut::UInt16(v) => v.as_mut_ptr().cast(),
            DataMut::UInt32(v) => v.as_mut_ptr().cast(),
            DataMut::UInt64(v) => v.as_mut_ptr().cast(),
            DataMut::Float32(v) => v.as_mut_ptr().cast(),
            DataMut::Float64(v) => v.as_mut_ptr().cast(),
        };
        SharedOut { ptr, dtype, shape: shape.to_vec(), len, _out: std::marker::PhantomData }
    }

    /// Copy positions `spos` of `src` to positions `dpos` of the output.
    ///
    /// # Safety
    /// No other thread may write any of the positions `dpos` while the output is shared.
    pub(crate) unsafe fn scatter(&self, src: &NdArray, spos: &[Vec<usize>], dpos: &[Vec<usize>]) -> Result<()> {
        if src.dtype() != self.dtype {
            return Err(value_err("dtype mismatch"));
        }
        check_scatter(src.len(), &src.shape, spos, self.len, &self.shape, dpos);
        // SAFETY: the dtypes match, so the pointer has the element type of `v`
        with_data!(&src.data, v => unsafe { scatter_raw(v, &src.shape, spos, self.ptr.cast(), &self.shape, dpos) });
        Ok(())
    }

    /// Copy `src`, elements `start..` (in row-major order) of a box of shape `box_shape`, to
    /// the output positions of that box: the cross product of `dpos`, one list per dim.
    ///
    /// # Safety
    /// No other thread may write any of the positions `dpos` while the output is shared.
    #[cfg(feature = "analysis")]
    pub(crate) unsafe fn write_run(&self, src: &Data, box_shape: &[usize], start: usize, dpos: &[Vec<usize>]) -> Result<()> {
        if src.dtype() != self.dtype {
            return Err(value_err("dtype mismatch"));
        }
        let nd = box_shape.len();
        assert!(dpos.len() == nd && self.shape.len() == nd, "write_run: dimensions differ");
        assert!(dpos.iter().zip(box_shape).all(|(p, &n)| p.len() == n), "write_run: position counts differ");
        assert!(dpos.iter().zip(&self.shape).all(|(p, &n)| p.iter().all(|&i| i < n)), "write_run: position out of range");
        assert!(start + src.len() <= box_shape.iter().product::<usize>(), "write_run: past the box");
        // SAFETY: the dtypes match, so the pointer has the element type of `v`
        with_data!(src, v => unsafe { write_run_raw(v, box_shape, start, self.ptr.cast(), &self.shape, dpos) });
        Ok(())
    }
}

/// `SharedOut::write_run` on raw memory: row by row, one copy per row where the output's
/// positions along the last dim are a run.
///
/// # Safety
/// `dst` holds `dst_shape` elements and no other thread writes the positions `dpos`.
#[cfg(feature = "analysis")]
unsafe fn write_run_raw<T: Copy>(src: &[T], box_shape: &[usize], start: usize, dst: *mut T, dst_shape: &[usize], dpos: &[Vec<usize>]) {
    let nd = box_shape.len();
    if src.is_empty() {
        return;
    }
    if nd == 0 {
        unsafe { *dst = src[0] };
        return;
    }
    let ds = strides(dst_shape);
    let last = nd - 1;
    let w = box_shape[last];
    let cols = &dpos[last];
    let run = cols.windows(2).all(|p| p[1] == p[0] + 1);
    let (mut row, mut col) = (start / w, start % w);
    let mut done = 0;
    while done < src.len() {
        // the output offset of this row of the box
        let (mut rest, mut base) = (row, 0);
        for a in (0..last).rev() {
            base += dpos[a][rest % box_shape[a]] * ds[a];
            rest /= box_shape[a];
        }
        let n = (w - col).min(src.len() - done);
        let from = &src[done..done + n];
        if run {
            unsafe { std::ptr::copy_nonoverlapping(from.as_ptr(), dst.add(base + cols[col]), n) }
        } else {
            for (x, &c) in from.iter().zip(&cols[col..col + n]) {
                unsafe { *dst.add(base + c) = *x };
            }
        }
        done += n;
        row += 1;
        col = 0;
    }
}

/// Write `src` (shape `box_shape`) into `dst` at `start`.
pub(crate) fn paste<T: Copy>(src: &[T], box_shape: &[usize], dst: &mut [T], dst_shape: &[usize], start: &[usize]) {
    let spos: Vec<Vec<usize>> = box_shape.iter().map(|&n| (0..n).collect()).collect();
    let dpos: Vec<Vec<usize>> = box_shape.iter().zip(start).map(|(&n, &s)| (s..s + n).collect()).collect();
    scatter(src, box_shape, &spos, dst, dst_shape, &dpos);
}

impl NdArray {
    /// Write `src` into `self` at `start`.
    pub(crate) fn paste(&mut self, src: &NdArray, start: &[usize]) -> Result<()> {
        if src.shape.len() != self.shape.len() || src.shape.iter().zip(start).zip(&self.shape).any(|((n, s), m)| s + n > *m) {
            bail!("box {:?} at {:?} outside shape {:?}", src.shape, start, self.shape);
        }
        let shape = self.shape.clone();
        with_data2!(&src.data, &mut self.data, a, b => {
            paste(a, &src.shape, b, &shape, start);
            Ok(())
        }, Err(value_err("dtype mismatch")))
    }
}

impl Scalar {
    /// The manifest form of a fill value: a number, or `"NaN"`, `"Infinity"`, `"-Infinity"`.
    pub fn to_json(self) -> Value {
        match self {
            Scalar::Bool(b) => Value::Bool(b),
            Scalar::Int(i) if i.unsigned_abs() > JSON_INT_MAX => Value::String(i.to_string()),
            Scalar::UInt(u) if u > JSON_INT_MAX => Value::String(u.to_string()),
            Scalar::Int(i) => Value::from(i),
            Scalar::UInt(u) => Value::from(u),
            Scalar::Float(f) if f.is_nan() => Value::String("NaN".into()),
            Scalar::Float(f) if f.is_infinite() => Value::String(if f > 0.0 { "Infinity" } else { "-Infinity" }.into()),
            Scalar::Float(f) => Value::from(f),
        }
    }

    /// This value as an element of `dtype` (SPEC §2.4: a fill value must be representable in
    /// the dtype): integers in range, `bool` only for `bool`, whole floats for integer types,
    /// and finite values within range for `float32` (rounded to the nearest `float32`).
    pub fn for_dtype(self, dtype: DType) -> Result<Scalar> {
        let bad = || value_err(format!("fill value {} is not representable in {}", self.to_json(), dtype.name()));
        if dtype == DType::Bool || matches!(self, Scalar::Bool(_)) {
            return match self {
                Scalar::Bool(_) if dtype == DType::Bool => Ok(self),
                _ => Err(bad()),
            };
        }
        if dtype.is_float() {
            let f = self.as_f64();
            if matches!(self, Scalar::Int(_) | Scalar::UInt(_)) && f as i128 != self.as_i128() {
                return Err(bad());
            }
            return match dtype {
                DType::Float32 if f.is_finite() && (f as f32).is_infinite() => Err(bad()),
                DType::Float32 if !matches!(self, Scalar::Float(_)) && f as f32 as f64 != f => Err(bad()),
                DType::Float32 => Ok(Scalar::Float(f as f32 as f64)),
                _ => Ok(Scalar::Float(f)),
            };
        }
        let v = match self {
            Scalar::Float(f) if f.fract() == 0.0 && f.abs() < 2f64.powi(64) => f as i128,
            Scalar::Float(_) => return Err(bad()),
            _ => self.as_i128(),
        };
        let (lo, hi): (i128, i128) = match dtype {
            DType::Int8 => (i8::MIN.into(), i8::MAX.into()),
            DType::Int16 => (i16::MIN.into(), i16::MAX.into()),
            DType::Int32 => (i32::MIN.into(), i32::MAX.into()),
            DType::Int64 => (i64::MIN.into(), i64::MAX.into()),
            DType::UInt8 => (0, u8::MAX.into()),
            DType::UInt16 => (0, u16::MAX.into()),
            DType::UInt32 => (0, u32::MAX.into()),
            _ => (0, u64::MAX.into()),
        };
        if v < lo || v > hi {
            return Err(bad());
        }
        Ok(if v <= i64::MAX as i128 { Scalar::Int(v as i64) } else { Scalar::UInt(v as u64) })
    }

    pub(crate) fn as_i128(self) -> i128 {
        match self {
            Scalar::Bool(b) => b as i128,
            Scalar::Int(i) => i as i128,
            Scalar::UInt(u) => u as i128,
            Scalar::Float(f) => f as i128,
        }
    }
}

impl Data {
    /// Every element as f64.
    pub fn to_f64(&self) -> Vec<f64> {
        match self {
            Data::Bool(v) | Data::UInt8(v) => v.iter().map(|&x| x as f64).collect(),
            Data::Int8(v) => v.iter().map(|&x| x as f64).collect(),
            Data::Int16(v) => v.iter().map(|&x| x as f64).collect(),
            Data::Int32(v) => v.iter().map(|&x| x as f64).collect(),
            Data::Int64(v) => v.iter().map(|&x| x as f64).collect(),
            Data::UInt16(v) => v.iter().map(|&x| x as f64).collect(),
            Data::UInt32(v) => v.iter().map(|&x| x as f64).collect(),
            Data::UInt64(v) => v.iter().map(|&x| x as f64).collect(),
            Data::Float32(v) => v.iter().map(|&x| x as f64).collect(),
            Data::Float64(v) => v.clone(),
        }
    }

    /// f64 values cast to `dtype` (bool: nonzero; integers: truncated, saturating).
    pub fn from_f64(dtype: DType, v: &[f64]) -> Data {
        match dtype {
            DType::Bool => Data::Bool(v.iter().map(|&x| (x != 0.0) as u8).collect()),
            DType::Int8 => Data::Int8(v.iter().map(|&x| x as i8).collect()),
            DType::Int16 => Data::Int16(v.iter().map(|&x| x as i16).collect()),
            DType::Int32 => Data::Int32(v.iter().map(|&x| x as i32).collect()),
            DType::Int64 => Data::Int64(v.iter().map(|&x| x as i64).collect()),
            DType::UInt8 => Data::UInt8(v.iter().map(|&x| x as u8).collect()),
            DType::UInt16 => Data::UInt16(v.iter().map(|&x| x as u16).collect()),
            DType::UInt32 => Data::UInt32(v.iter().map(|&x| x as u32).collect()),
            DType::UInt64 => Data::UInt64(v.iter().map(|&x| x as u64).collect()),
            DType::Float32 => Data::Float32(v.iter().map(|&x| x as f32).collect()),
            DType::Float64 => Data::Float64(v.to_vec()),
        }
    }

    /// Per element: not NaN, and not equal to `fill` (when there is one and it isn't NaN).
    pub fn valid(&self, fill: Option<Scalar>) -> Vec<bool> {
        let fill = fill.filter(|f| !matches!(f, Scalar::Float(x) if x.is_nan()));
        fn go<T: Element + PartialEq>(v: &[T], fill: Option<Scalar>, nan: impl Fn(T) -> bool) -> Vec<bool> {
            let f = fill.map(T::from_scalar);
            v.iter().map(|&x| !nan(x) && f.is_none_or(|f| x != f)).collect()
        }
        match self {
            Data::Bool(v) => {
                let f = fill.map(|f| (f.as_f64() != 0.0) as u8);
                v.iter().map(|&x| f.is_none_or(|f| x != f)).collect()
            }
            Data::Int8(v) => go(v, fill, |_| false),
            Data::Int16(v) => go(v, fill, |_| false),
            Data::Int32(v) => go(v, fill, |_| false),
            Data::Int64(v) => go(v, fill, |_| false),
            Data::UInt8(v) => go(v, fill, |_| false),
            Data::UInt16(v) => go(v, fill, |_| false),
            Data::UInt32(v) => go(v, fill, |_| false),
            Data::UInt64(v) => go(v, fill, |_| false),
            Data::Float32(v) => go(v, fill, f32::is_nan),
            Data::Float64(v) => go(v, fill, f64::is_nan),
        }
    }

    /// The smallest and largest elements where `valid` is true (every element without it),
    /// NaN excluded and -0 ordered before +0 (SPEC §2.5); None when there are none.
    pub fn min_max(&self, valid: Option<&[bool]>) -> Option<(Scalar, Scalar)> {
        fn ord<T: Copy>(
            v: &[T],
            valid: Option<&[bool]>,
            skip: impl Fn(T) -> bool,
            cmp: impl Fn(&T, &T) -> std::cmp::Ordering,
        ) -> Option<(T, T)> {
            let mut it = v.iter().enumerate().filter(|(i, x)| valid.is_none_or(|m| m[*i]) && !skip(**x)).map(|(_, &x)| x);
            let first = it.next()?;
            Some(
                it.fold((first, first), |(lo, hi), x| {
                    (if cmp(&x, &lo).is_lt() { x } else { lo }, if cmp(&x, &hi).is_gt() { x } else { hi })
                }),
            )
        }
        macro_rules! int {
            ($v:expr, $s:expr) => {
                ord($v, valid, |_| false, |a, b| a.cmp(b)).map(|(a, b)| ($s(a), $s(b)))
            };
        }
        match self {
            Data::Bool(v) => int!(v, |x: u8| Scalar::Bool(x != 0)),
            Data::Int8(v) => int!(v, |x: i8| Scalar::Int(x as i64)),
            Data::Int16(v) => int!(v, |x: i16| Scalar::Int(x as i64)),
            Data::Int32(v) => int!(v, |x: i32| Scalar::Int(x as i64)),
            Data::Int64(v) => int!(v, Scalar::Int),
            Data::UInt8(v) => int!(v, |x: u8| Scalar::UInt(x as u64)),
            Data::UInt16(v) => int!(v, |x: u16| Scalar::UInt(x as u64)),
            Data::UInt32(v) => int!(v, |x: u32| Scalar::UInt(x as u64)),
            Data::UInt64(v) => int!(v, Scalar::UInt),
            Data::Float32(v) => ord(v, valid, f32::is_nan, f32::total_cmp).map(|(a, b)| (Scalar::Float(a as f64), Scalar::Float(b as f64))),
            Data::Float64(v) => ord(v, valid, f64::is_nan, f64::total_cmp).map(|(a, b)| (Scalar::Float(a), Scalar::Float(b))),
        }
    }

    /// Whether every element equals `fill` (NaN fill: every element is NaN).
    pub fn all_fill(&self, fill: Scalar) -> bool {
        match fill {
            Scalar::Float(f) if f.is_nan() => match self {
                Data::Float32(v) => v.iter().all(|x| x.is_nan()),
                Data::Float64(v) => v.iter().all(|x| x.is_nan()),
                _ => false,
            },
            _ => !self.valid(Some(fill)).iter().any(|&b| b) && !self.has_nan(),
        }
    }

    fn has_nan(&self) -> bool {
        match self {
            Data::Float32(v) => v.iter().any(|x| x.is_nan()),
            Data::Float64(v) => v.iter().any(|x| x.is_nan()),
            _ => false,
        }
    }

    /// Set element `i` to `fill` where `keep[i]` is false.
    pub fn mask_with(&mut self, keep: &[bool], fill: Scalar) {
        let f = Data::filled(self.dtype(), 1, fill);
        with_data2!(self, &f, a, b => {
            for (x, &k) in a.iter_mut().zip(keep) {
                if !k {
                    *x = b[0];
                }
            }
        }, unreachable!())
    }

    /// The elements at `idx`.
    pub fn take(&self, idx: &[usize]) -> Data {
        if let Data::Bool(v) = self {
            return Data::Bool(idx.iter().map(|&i| v[i]).collect());
        }
        with_data!(self, v => {
            let out: Vec<_> = idx.iter().map(|&i| v[i]).collect();
            Data::from_vec(out)
        })
    }
}

/// Wrap a typed vector (the inverse of `with_data!`).
pub(crate) trait IntoData {
    fn into_data(self) -> Data;
}
macro_rules! into_data {
    ($t:ty, $v:ident) => {
        impl IntoData for Vec<$t> {
            fn into_data(self) -> Data {
                Data::$v(self)
            }
        }
    };
}
into_data!(i8, Int8);
into_data!(i16, Int16);
into_data!(i32, Int32);
into_data!(i64, Int64);
into_data!(u8, UInt8);
into_data!(u16, UInt16);
into_data!(u32, UInt32);
into_data!(u64, UInt64);
into_data!(f32, Float32);
into_data!(f64, Float64);

impl Data {
    pub(crate) fn from_vec<V: IntoData>(v: V) -> Data {
        v.into_data()
    }
}

impl NdArray {
    /// The box of `shape` at `start`.
    pub fn extract(&self, start: &[usize], shape: &[usize]) -> Result<NdArray> {
        self.view().extract(start, shape)
    }

    /// A borrowed view of the array.
    pub fn view(&self) -> NdRef<'_> {
        NdRef { shape: &self.shape, data: self.data.as_ref() }
    }
}

/// A borrowed typed buffer: the slice inside a `Data`, or memory the caller owns (a NumPy
/// array, say), so that writes need not copy their input.
#[derive(Clone, Copy, Debug)]
pub enum DataRef<'a> {
    Bool(&'a [u8]),
    Int8(&'a [i8]),
    Int16(&'a [i16]),
    Int32(&'a [i32]),
    Int64(&'a [i64]),
    UInt8(&'a [u8]),
    UInt16(&'a [u16]),
    UInt32(&'a [u32]),
    UInt64(&'a [u64]),
    Float32(&'a [f32]),
    Float64(&'a [f64]),
}

/// Run `$body` with `$v` bound to the slice inside a `DataRef`, and wrap the vector it
/// returns in the `Data` variant of the same type.
macro_rules! map_ref {
    ($r:expr, $v:ident => $body:expr) => {
        match $r {
            DataRef::Bool($v) => Data::Bool($body),
            DataRef::Int8($v) => Data::Int8($body),
            DataRef::Int16($v) => Data::Int16($body),
            DataRef::Int32($v) => Data::Int32($body),
            DataRef::Int64($v) => Data::Int64($body),
            DataRef::UInt8($v) => Data::UInt8($body),
            DataRef::UInt16($v) => Data::UInt16($body),
            DataRef::UInt32($v) => Data::UInt32($body),
            DataRef::UInt64($v) => Data::UInt64($body),
            DataRef::Float32($v) => Data::Float32($body),
            DataRef::Float64($v) => Data::Float64($body),
        }
    };
}

impl Data {
    pub fn as_ref(&self) -> DataRef<'_> {
        match self {
            Data::Bool(v) => DataRef::Bool(v),
            Data::Int8(v) => DataRef::Int8(v),
            Data::Int16(v) => DataRef::Int16(v),
            Data::Int32(v) => DataRef::Int32(v),
            Data::Int64(v) => DataRef::Int64(v),
            Data::UInt8(v) => DataRef::UInt8(v),
            Data::UInt16(v) => DataRef::UInt16(v),
            Data::UInt32(v) => DataRef::UInt32(v),
            Data::UInt64(v) => DataRef::UInt64(v),
            Data::Float32(v) => DataRef::Float32(v),
            Data::Float64(v) => DataRef::Float64(v),
        }
    }
}

impl DataRef<'_> {
    pub fn dtype(&self) -> DType {
        match self {
            DataRef::Bool(_) => DType::Bool,
            DataRef::Int8(_) => DType::Int8,
            DataRef::Int16(_) => DType::Int16,
            DataRef::Int32(_) => DType::Int32,
            DataRef::Int64(_) => DType::Int64,
            DataRef::UInt8(_) => DType::UInt8,
            DataRef::UInt16(_) => DType::UInt16,
            DataRef::UInt32(_) => DType::UInt32,
            DataRef::UInt64(_) => DType::UInt64,
            DataRef::Float32(_) => DType::Float32,
            DataRef::Float64(_) => DType::Float64,
        }
    }

    pub fn len(&self) -> usize {
        match *self {
            DataRef::Bool(v) | DataRef::UInt8(v) => v.len(),
            DataRef::Int8(v) => v.len(),
            DataRef::Int16(v) => v.len(),
            DataRef::Int32(v) => v.len(),
            DataRef::Int64(v) => v.len(),
            DataRef::UInt16(v) => v.len(),
            DataRef::UInt32(v) => v.len(),
            DataRef::UInt64(v) => v.len(),
            DataRef::Float32(v) => v.len(),
            DataRef::Float64(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The elements at `idx`.
    pub fn take(&self, idx: &[usize]) -> Data {
        map_ref!(*self, v => idx.iter().map(|&i| v[i]).collect())
    }

    /// Per run of `inner` elements: whether any is valid (as in `Data::valid`) where `mask`
    /// (of `inner` values, when given) is true.
    pub(crate) fn any_valid_runs(&self, fill: Option<Scalar>, inner: usize, mask: Option<&[bool]>) -> Vec<bool> {
        let fill = fill.filter(|f| !matches!(f, Scalar::Float(x) if x.is_nan()));
        fn runs<T: Copy>(v: &[T], inner: usize, mask: Option<&[bool]>, ok: impl Fn(T) -> bool) -> Vec<bool> {
            v.chunks(inner.max(1))
                .map(|c| match mask {
                    Some(m) => c.iter().zip(m).any(|(&x, &k)| k && ok(x)),
                    None => c.iter().any(|&x| ok(x)),
                })
                .collect()
        }
        fn go<T: Element + PartialEq>(v: &[T], inner: usize, mask: Option<&[bool]>, fill: Option<Scalar>, nan: fn(T) -> bool) -> Vec<bool> {
            let f = fill.map(T::from_scalar);
            runs(v, inner, mask, |x| !nan(x) && f.is_none_or(|f| x != f))
        }
        match *self {
            DataRef::Bool(v) => {
                let f = fill.map(|f| (f.as_f64() != 0.0) as u8);
                runs(v, inner, mask, |x| f.is_none_or(|f| x != f))
            }
            DataRef::Int8(v) => go(v, inner, mask, fill, |_| false),
            DataRef::Int16(v) => go(v, inner, mask, fill, |_| false),
            DataRef::Int32(v) => go(v, inner, mask, fill, |_| false),
            DataRef::Int64(v) => go(v, inner, mask, fill, |_| false),
            DataRef::UInt8(v) => go(v, inner, mask, fill, |_| false),
            DataRef::UInt16(v) => go(v, inner, mask, fill, |_| false),
            DataRef::UInt32(v) => go(v, inner, mask, fill, |_| false),
            DataRef::UInt64(v) => go(v, inner, mask, fill, |_| false),
            DataRef::Float32(v) => go(v, inner, mask, fill, f32::is_nan),
            DataRef::Float64(v) => go(v, inner, mask, fill, f64::is_nan),
        }
    }
}

/// A mutable borrowed typed buffer, for reads into memory the caller owns.
#[derive(Debug)]
pub enum DataMut<'a> {
    Bool(&'a mut [u8]),
    Int8(&'a mut [i8]),
    Int16(&'a mut [i16]),
    Int32(&'a mut [i32]),
    Int64(&'a mut [i64]),
    UInt8(&'a mut [u8]),
    UInt16(&'a mut [u16]),
    UInt32(&'a mut [u32]),
    UInt64(&'a mut [u64]),
    Float32(&'a mut [f32]),
    Float64(&'a mut [f64]),
}

impl Data {
    pub fn as_mut(&mut self) -> DataMut<'_> {
        match self {
            Data::Bool(v) => DataMut::Bool(v),
            Data::Int8(v) => DataMut::Int8(v),
            Data::Int16(v) => DataMut::Int16(v),
            Data::Int32(v) => DataMut::Int32(v),
            Data::Int64(v) => DataMut::Int64(v),
            Data::UInt8(v) => DataMut::UInt8(v),
            Data::UInt16(v) => DataMut::UInt16(v),
            Data::UInt32(v) => DataMut::UInt32(v),
            Data::UInt64(v) => DataMut::UInt64(v),
            Data::Float32(v) => DataMut::Float32(v),
            Data::Float64(v) => DataMut::Float64(v),
        }
    }
}

impl DataMut<'_> {
    pub fn dtype(&self) -> DType {
        match self {
            DataMut::Bool(_) => DType::Bool,
            DataMut::Int8(_) => DType::Int8,
            DataMut::Int16(_) => DType::Int16,
            DataMut::Int32(_) => DType::Int32,
            DataMut::Int64(_) => DType::Int64,
            DataMut::UInt8(_) => DType::UInt8,
            DataMut::UInt16(_) => DType::UInt16,
            DataMut::UInt32(_) => DType::UInt32,
            DataMut::UInt64(_) => DType::UInt64,
            DataMut::Float32(_) => DType::Float32,
            DataMut::Float64(_) => DType::Float64,
        }
    }

    pub fn len(&self) -> usize {
        match self {
            DataMut::Bool(v) | DataMut::UInt8(v) => v.len(),
            DataMut::Int8(v) => v.len(),
            DataMut::Int16(v) => v.len(),
            DataMut::Int32(v) => v.len(),
            DataMut::Int64(v) => v.len(),
            DataMut::UInt16(v) => v.len(),
            DataMut::UInt32(v) => v.len(),
            DataMut::UInt64(v) => v.len(),
            DataMut::Float32(v) => v.len(),
            DataMut::Float64(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Copy `src` (same type and length) in.
    pub(crate) fn copy_from(&mut self, src: &Data) -> Result<()> {
        macro_rules! go {
            ($($v:ident),*) => {
                match (self, src) {
                    $((DataMut::$v(d), Data::$v(s)) if d.len() == s.len() => d.copy_from_slice(s),)*
                    _ => return Err(value_err("output has another dtype or size")),
                }
            };
        }
        go!(Bool, Int8, Int16, Int32, Int64, UInt8, UInt16, UInt32, UInt64, Float32, Float64);
        Ok(())
    }
}

/// A borrowed n-dimensional array in C order.
#[derive(Clone, Copy, Debug)]
pub struct NdRef<'a> {
    pub shape: &'a [usize],
    pub data: DataRef<'a>,
}

impl<'a> NdRef<'a> {
    pub fn new(shape: &'a [usize], data: DataRef<'a>) -> Result<NdRef<'a>> {
        let n: usize = shape.iter().product();
        if data.len() != n {
            return Err(value_err(format!("{} values for shape {:?}", data.len(), shape)));
        }
        Ok(NdRef { shape, data })
    }

    pub fn dtype(&self) -> DType {
        self.data.dtype()
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// A copy of the box of `shape` at `start`.
    pub fn extract(&self, start: &[usize], shape: &[usize]) -> Result<NdArray> {
        if start.len() != self.shape.len()
            || shape.len() != self.shape.len()
            || (0..shape.len()).any(|i| start[i] + shape[i] > self.shape[i])
        {
            bail!("box {shape:?} at {start:?} outside shape {:?}", self.shape);
        }
        let spos: Vec<Vec<usize>> = start.iter().zip(shape).map(|(&s, &n)| (s..s + n).collect()).collect();
        let dpos: Vec<Vec<usize>> = shape.iter().map(|&n| (0..n).collect()).collect();
        let n: usize = shape.iter().product();
        let data = map_ref!(self.data, v => {
            let mut out = vec![Default::default(); n];
            scatter(v, self.shape, &spos, &mut out, shape, &dpos);
            out
        });
        Ok(NdArray { shape: shape.to_vec(), data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(feature = "analysis")]
    fn runs_written_to_a_box() {
        // a 2x3 box at rows [3, 1] and columns [0, 2, 3] (not a run) of a 4x4 array, and at
        // columns [1, 2, 3] (a run); written in two parts that split a row
        for cols in [vec![0, 2, 3], vec![1, 2, 3]] {
            let mut out = vec![0i32; 16];
            let shared = SharedOut::new(&[4, 4], DataMut::Int32(&mut out));
            let at = [vec![3, 1], cols.clone()];
            unsafe {
                shared.write_run(&Data::Int32(vec![1, 2, 3, 4]), &[2, 3], 0, &at).unwrap();
                shared.write_run(&Data::Int32(vec![5, 6]), &[2, 3], 4, &at).unwrap();
            }
            drop(shared);
            let mut want = vec![0i32; 16];
            for (k, v) in (1..=6).enumerate() {
                want[at[0][k / 3] * 4 + cols[k % 3]] = v;
            }
            assert_eq!(out, want);
        }
    }

    #[test]
    fn fill_for_dtype() {
        let ok = |s: Scalar, d: DType| s.for_dtype(d).unwrap();
        assert_eq!(ok(Scalar::Int(-128), DType::Int8), Scalar::Int(-128));
        assert!(Scalar::Int(-129).for_dtype(DType::Int8).is_err());
        assert!(Scalar::Int(-1).for_dtype(DType::UInt64).is_err());
        assert_eq!(ok(Scalar::UInt(u64::MAX), DType::UInt64), Scalar::UInt(u64::MAX));
        assert!(Scalar::UInt(u64::MAX).for_dtype(DType::Int64).is_err());
        assert_eq!(ok(Scalar::Float(3.0), DType::Int16), Scalar::Int(3));
        assert!(Scalar::Float(0.5).for_dtype(DType::Int16).is_err());
        assert!(Scalar::Float(f64::NAN).for_dtype(DType::Int32).is_err());
        assert!(Scalar::Bool(true).for_dtype(DType::UInt8).is_err());
        assert!(Scalar::Int(1).for_dtype(DType::Bool).is_err());
        assert_eq!(ok(Scalar::Float(0.1), DType::Float32), Scalar::Float(0.1f32 as f64));
        assert!(Scalar::Float(1e300).for_dtype(DType::Float32).is_err());
        assert!(ok(Scalar::Float(f64::NEG_INFINITY), DType::Float32).as_f64().is_infinite());
        assert!(Scalar::Int(i64::MAX).for_dtype(DType::Float64).is_err());
        assert!(Scalar::Int(16_777_217).for_dtype(DType::Float32).is_err());
        assert_eq!(ok(Scalar::Int(-9999), DType::Float32), Scalar::Float(-9999.0));
    }
}
