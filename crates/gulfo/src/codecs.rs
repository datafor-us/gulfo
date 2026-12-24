//! Lossless codec pipelines (SPEC §5): array->array filters, one array->bytes serializer,
//! then bytes->bytes compressors. Decoding undoes them in reverse.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::container::{zstd_decompress_exact, zstd_decompress_max};
use crate::data::{DType, Data, Element, NdArray, strides};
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
                exponent: match need("exponent")? {
                    e @ 0..=22 => e as i32,
                    e => bail!("decimal exponent {e} is outside 0..=22"),
                },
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

impl Default for Pipeline {
    /// `[bytes]`, the pipeline of empty parts.
    fn default() -> Pipeline {
        Pipeline { filters: Vec::new(), serializer: Step::Bytes, compressors: Vec::new() }
    }
}

impl Pipeline {
    /// Whether a part of what it stores is decoded in much less time and memory than all of it
    /// (`decode_running_pcodec`).
    pub(crate) fn streams(&self) -> bool {
        let one = matches!(self.filters.as_slice(), [Step::Delta { .. } | Step::Xor { .. }]);
        one && matches!(self.serializer, Step::Pcodec { .. }) && self.compressors.is_empty()
    }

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

/// Parse an array's `pipelines` for reading (SPEC §2.6): a pipeline with an unknown step, or
/// one that fails validation, doesn't stop the array opening; it becomes a `[bytes]`
/// placeholder, listed with the reason, and only the chunks that use it can't be read.
pub fn read_pipelines(v: Option<&Value>, dtype: DType) -> Result<(Vec<Pipeline>, BTreeMap<usize, String>)> {
    let a = match v {
        None | Some(Value::Null) => return Ok((Vec::new(), BTreeMap::new())),
        Some(Value::Array(a)) => a,
        Some(v) => bail!("bad pipelines {v}"),
    };
    if a.len() > 256 {
        bail!("an array has at most 256 pipelines, not {}", a.len());
    }
    let mut out = Vec::with_capacity(a.len());
    let mut bad = BTreeMap::new();
    for (i, j) in a.iter().enumerate() {
        match Pipeline::from_json(j).and_then(|p| validate(&p, dtype).map(|_| p)) {
            Ok(p) => out.push(p),
            Err(e) => {
                bad.insert(i, e.to_string());
                out.push(Pipeline::default());
            }
        }
    }
    Ok((out, bad))
}

/// Decode an array of `shape` and `dtype` encoded with `p`.
pub fn decode(b: &[u8], p: &Pipeline, dtype: DType, shape: &[usize]) -> Result<Data> {
    let all: Vec<(usize, usize)> = shape.iter().map(|&n| (0, n)).collect();
    if let Some(a) = decode_running_pcodec(b, p, dtype, shape, &all)? {
        return Ok(a);
    }
    let (mut a, sides, dtypes) = decode_serialized(b, p, dtype, shape, None)?;
    for (i, s) in p.filters.iter().enumerate().rev() {
        a = match s {
            Step::Delta { axis } => {
                check_axis(*axis, shape)?;
                undo_running(a, shape, *axis, Running::Add)?
            }
            Step::Xor { axis } => {
                check_axis(*axis, shape)?;
                xor_to_float(undo_running(a, shape, *axis, Running::Xor)?, dtypes[i])?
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

/// Decode the region `region` ((start, stop) per axis) of an array of `shape`. The serializer
/// still decodes everything, but running filters (delta, xor) are undone only where the
/// region needs them: along their axis, the positions up to the region's end; for a single
/// position that is a reduction instead of a running total. Other filters are undone on the
/// whole array.
pub fn decode_box(b: &[u8], p: &Pipeline, dtype: DType, shape: &[usize], region: &[(usize, usize)]) -> Result<NdArray> {
    if region.len() != shape.len() || region.iter().zip(shape).any(|(r, &n)| r.0 >= r.1 || r.1 > n) {
        bail!("region {region:?} outside shape {shape:?}");
    }
    let bshape: Vec<usize> = region.iter().map(|r| r.1 - r.0).collect();
    if let Some(a) = decode_running_pcodec(b, p, dtype, shape, region)? {
        return NdArray::new(bshape, a);
    }
    let whole = bshape == shape;
    if whole || !p.filters.iter().all(|s| matches!(s, Step::Delta { .. } | Step::Xor { .. })) {
        let a = NdArray::new(shape.to_vec(), decode(b, p, dtype, shape)?)?;
        return if whole { Ok(a) } else { a.extract(&region.iter().map(|r| r.0).collect::<Vec<_>>(), &bshape) };
    }
    // want[i]: the region undoing filter i produces; undoing filter i needs want[i + 1]
    let mut want = vec![region.to_vec()];
    for s in &p.filters {
        let mut w = want.last().unwrap().clone();
        let (Step::Delta { axis } | Step::Xor { axis }) = s else { unreachable!() };
        check_axis(*axis, shape)?;
        w[*axis].0 = 0;
        want.push(w);
    }
    // the serialized values up to the last one that want[n] holds
    let st = strides(shape);
    let prefix = 1 + want.last().unwrap().iter().zip(&st).map(|(r, s)| (r.1 - 1) * s).sum::<usize>();
    let (mut a, _, dtypes) = decode_serialized(b, p, dtype, shape, Some(prefix))?;
    if p.filters.is_empty() {
        return NdArray::new(bshape, crop(&a, shape, region));
    }
    // `a` covers want[i + 1] of the chunk (all of it, at first)
    let mut cur: Vec<(usize, usize)> = shape.iter().map(|&n| (0, n)).collect();
    for (i, s) in p.filters.iter().enumerate().rev() {
        let cshape: Vec<usize> = cur.iter().map(|r| r.1 - r.0).collect();
        let rel: Vec<(usize, usize)> = want[i].iter().zip(&cur).map(|(w, c)| (w.0 - c.0, w.1 - c.0)).collect();
        a = match s {
            Step::Delta { axis } => running_region(&a, &cshape, *axis, &rel, Running::Add)?,
            Step::Xor { axis } => xor_to_float(running_region(&a, &cshape, *axis, &rel, Running::Xor)?, dtypes[i])?,
            _ => unreachable!(),
        };
        cur = want[i].clone();
    }
    NdArray::new(bshape, a)
}

/// Values pcodec decodes at a time when streaming: a multiple of its batch of 256, small
/// enough to stay in cache.
const STAGE: usize = 16 * 1024;

/// `region` of an array whose pipeline is one running filter (delta, xor) and pcodec alone,
/// in one pass: pcodec decodes into a small buffer, the running value of each position across
/// the filter's axis is kept, and only the region's values are written out. Decoding stops
/// after the last value the region needs. None for other pipelines.
fn decode_running_pcodec(b: &[u8], p: &Pipeline, dtype: DType, shape: &[usize], region: &[(usize, usize)]) -> Result<Option<Data>> {
    let ([Step::Delta { axis } | Step::Xor { axis }], true) = (p.filters.as_slice(), p.streams()) else {
        return Ok(None);
    };
    check_axis(*axis, shape)?;
    let op = if matches!(p.filters[0], Step::Delta { .. }) { Running::Add } else { Running::Xor };
    let ser = p.dtypes(dtype)?[1];
    let a = match ser {
        DType::Int8 => Data::Int8(stream_running(b, shape, *axis, region, op)?),
        DType::Int16 => Data::Int16(stream_running(b, shape, *axis, region, op)?),
        DType::Int32 => Data::Int32(stream_running(b, shape, *axis, region, op)?),
        DType::Int64 => Data::Int64(stream_running(b, shape, *axis, region, op)?),
        DType::UInt8 => Data::UInt8(stream_running(b, shape, *axis, region, op)?),
        DType::UInt16 => Data::UInt16(stream_running(b, shape, *axis, region, op)?),
        DType::UInt32 => Data::UInt32(stream_running(b, shape, *axis, region, op)?),
        DType::UInt64 => Data::UInt64(stream_running(b, shape, *axis, region, op)?),
        t => bail!("running filter on {} values", t.name()),
    };
    Ok(Some(if ser == dtype { a } else { xor_to_float(a, dtype)? }))
}

/// See `decode_running_pcodec`. Serialized values are in C order: blocks of `shape[..axis]`,
/// each `shape[axis]` rows of `inner` values.
fn stream_running<T: pco::data_types::Number + RunningOp + Default>(
    b: &[u8],
    shape: &[usize],
    axis: usize,
    region: &[(usize, usize)],
    op: Running,
) -> Result<Vec<T>> {
    use pco::standalone::{DecompressorItem, FileDecompressor};
    let err = |e: pco::errors::PcoError| format_err(format!("pcodec: {e}"));
    let nd = shape.len();
    let n: usize = shape.iter().product();
    let (len, inner) = (shape[axis], shape[axis + 1..].iter().product::<usize>());
    let (lo, hi) = region[axis];
    // the region's runs (along the last axis) within a row, and its blocks, in order
    let st = strides(shape);
    let (runs, run) = if axis + 1 < nd {
        (region_offsets(&region[axis + 1..nd - 1], &st[axis + 1..nd - 1], region[nd - 1].0), region[nd - 1].1 - region[nd - 1].0)
    } else {
        (vec![0], 1)
    };
    let blocks = region_offsets(&region[..axis], &strides(&shape[..axis]), 0);
    let Some(&last) = blocks.last() else { return Ok(Vec::new()) };
    if runs.is_empty() || run == 0 || hi <= lo {
        return Ok(Vec::new());
    }
    let stop = (last * len + hi) * inner;
    let mut out = Vec::with_capacity(blocks.len() * (hi - lo) * runs.len() * run);
    let mut acc = vec![T::default(); inner];
    let mut stage = vec![T::default(); STAGE.min(stop.next_multiple_of(256))];
    let (fd, mut src) = FileDecompressor::new(b).map_err(err)?;
    // values decoded and consumed, and the next block of the region
    let (mut decoded, mut pos, mut bi) = (0usize, 0usize, 0usize);
    while pos < stop {
        let DecompressorItem::Chunk(mut cd) = fd.chunk_decompressor::<T, _>(src).map_err(err)? else {
            bail!("pcodec: {pos} values, expected {n}");
        };
        let mut left = cd.n();
        while left > 0 && pos < stop {
            let k = stage.len().min(left);
            let got = cd.read(&mut stage[..k]).map_err(err)?.n_processed;
            if got == 0 {
                bail!("pcodec: no progress");
            }
            left -= got;
            decoded += got;
            let mut vals = &stage[..got.min(stop - pos)];
            while !vals.is_empty() {
                let (row, i) = (pos / inner, pos % inner);
                let (o, j) = (row / len, row % len);
                let take = (inner - i).min(vals.len());
                let wanted = blocks.get(bi) == Some(&o) && j < hi;
                if wanted {
                    let (dst, seg) = (&mut acc[i..i + take], &vals[..take]);
                    match (j, op) {
                        (0, _) => dst.copy_from_slice(seg),
                        (_, Running::Add) => dst.iter_mut().zip(seg).for_each(|(d, &v)| *d = d.add(v)),
                        (_, Running::Xor) => dst.iter_mut().zip(seg).for_each(|(d, &v)| *d = d.xor(v)),
                    }
                }
                pos += take;
                vals = &vals[take..];
                if wanted && pos.is_multiple_of(inner) {
                    if j >= lo {
                        for &r in &runs {
                            out.extend_from_slice(&acc[r..r + run]);
                        }
                    }
                    if j + 1 == hi {
                        bi += 1;
                    }
                }
            }
        }
        src = cd.into_src();
        if pos == n
            && (decoded > n || left > 0 || !matches!(fd.chunk_decompressor::<T, _>(src).map_err(err)?, DecompressorItem::EndOfData(_)))
        {
            bail!("pcodec: more than {n} values");
        }
    }
    Ok(out)
}

fn xor_to_float(u: Data, dtype: DType) -> Result<Data> {
    Ok(match (u, dtype) {
        (Data::UInt32(v), DType::Float32) => Data::Float32(v.into_iter().map(f32::from_bits).collect()),
        (Data::UInt64(v), DType::Float64) => Data::Float64(v.into_iter().map(f64::from_bits).collect()),
        _ => bail!("xor applies to float32 and float64 only"),
    })
}

/// Side data, compressors and serializer undone: the serialized values (only the first
/// `prefix` of them, if given: pcodec stops decoding there), each filter's side data, and the
/// dtype after each filter.
#[allow(clippy::type_complexity)]
fn decode_serialized<'a>(
    b: &'a [u8],
    p: &Pipeline,
    dtype: DType,
    shape: &[usize],
    prefix: Option<usize>,
) -> Result<(Data, Vec<Option<&'a [u8]>>, Vec<DType>)> {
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
    let dtypes = p.dtypes(dtype)?;
    let ser = *dtypes.last().unwrap();
    // with the bytes serializer, every compressor stage holds n values' bytes (a last
    // shuffle can stop at the prefix)
    let size = matches!(p.serializer, Step::Bytes).then_some(n * ser.size());
    let want = prefix.unwrap_or(n);
    let mut bytes: std::borrow::Cow<[u8]> = std::borrow::Cow::Borrowed(&b[pos..]);
    for (k, s) in p.compressors.iter().enumerate().rev() {
        bytes = std::borrow::Cow::Owned(match s {
            Step::Zstd { .. } => match size {
                Some(m) => zstd_decompress_exact(&bytes, m)?,
                None => zstd_decompress_max(&bytes, pcodec_max_size(n, ser))?,
            },
            Step::Shuffle { element_size } => {
                // a last shuffle by the value size: read the values straight from the planes
                if k == 0
                    && size == Some(bytes.len())
                    && *element_size == ser.size()
                    && let Some(a) = unshuffle_values(&bytes, ser, want)
                {
                    return Ok((a, sides, dtypes));
                }
                unshuffle(&bytes, *element_size)
            }
            _ => unreachable!(),
        });
    }
    let a = match p.serializer {
        Step::Bytes => {
            if bytes.len() != n * ser.size() {
                bail!("chunk holds {} bytes, expected {} {} values", bytes.len(), n, ser.name());
            }
            let raw = &bytes[..want * ser.size()];
            if ser == DType::Bool && raw.iter().any(|&b| b > 1) {
                bail!("bool values must be bytes 0 or 1");
            }
            Data::from_le_bytes(ser, raw)?
        }
        Step::Pcodec { .. } => pcodec_decode(&bytes, ser, n, prefix)?,
        _ => unreachable!(),
    };
    if a.len() != want {
        bail!("decoded {} values, expected {want}", a.len());
    }
    Ok((a, sides, dtypes))
}

fn check_axis(axis: usize, shape: &[usize]) -> Result<()> {
    if axis >= shape.len() {
        bail!("codec axis {axis} out of range for {} dimensions", shape.len());
    }
    Ok(())
}

/// A bound on the size of a pcodec stream of `n` values of `dtype`: pcodec never needs much
/// more than the raw values (SPEC §6.3).
fn pcodec_max_size(n: usize, dtype: DType) -> usize {
    n.saturating_mul(dtype.size()).saturating_mul(2).saturating_add(1 << 16)
}

/// Decode `n` pcodec values, or only the first `prefix` of them: pcodec decodes in batches,
/// and stops once it has them. A stream of more than `n` values is an error, found before
/// they are decoded. pcodec itself rejects format versions it doesn't support and number
/// types other than the one asked for (SPEC §5).
fn pcodec_decode(b: &[u8], dtype: DType, n: usize, prefix: Option<usize>) -> Result<Data> {
    fn go<T: pco::data_types::Number + Default>(b: &[u8], n: usize, prefix: Option<usize>) -> Result<Vec<T>> {
        let err = |e: pco::errors::PcoError| format_err(format!("pcodec: {e}"));
        let want = prefix.map_or(n, |w| w.min(n));
        use pco::standalone::{DecompressorItem, FileDecompressor};
        let (fd, mut src) = FileDecompressor::new(b).map_err(err)?;
        // reads are whole batches of 256 (or the rest of a pcodec chunk), so leave room for one
        let mut out = vec![T::default(); n.min(want + 256)];
        let mut got = 0;
        while got < want {
            let DecompressorItem::Chunk(mut cd) = fd.chunk_decompressor::<T, _>(src).map_err(err)? else {
                bail!("pcodec: {got} values, expected {n}");
            };
            let mut left = cd.n();
            while got < want && left > 0 {
                let k = left.min((want - got).next_multiple_of(256));
                if got + k > out.len() {
                    bail!("pcodec: more than {n} values");
                }
                let r = cd.read(&mut out[got..got + k]).map_err(err)?;
                if r.n_processed == 0 {
                    bail!("pcodec: no progress");
                }
                got += r.n_processed;
                left -= r.n_processed;
            }
            src = cd.into_src();
            if got >= want {
                // all of them: nothing may follow
                if want == n && (left > 0 || matches!(fd.chunk_decompressor::<T, _>(src).map_err(err)?, DecompressorItem::Chunk(_))) {
                    bail!("pcodec: more than {n} values");
                }
                break;
            }
        }
        if got < want {
            bail!("pcodec: {got} values, expected {n}");
        }
        out.truncate(want);
        Ok(out)
    }
    Ok(match dtype {
        DType::Int16 => Data::Int16(go(b, n, prefix)?),
        DType::Int32 => Data::Int32(go(b, n, prefix)?),
        DType::Int64 => Data::Int64(go(b, n, prefix)?),
        DType::UInt16 => Data::UInt16(go(b, n, prefix)?),
        DType::UInt32 => Data::UInt32(go(b, n, prefix)?),
        DType::UInt64 => Data::UInt64(go(b, n, prefix)?),
        DType::Float32 => Data::Float32(go(b, n, prefix)?),
        DType::Float64 => Data::Float64(go(b, n, prefix)?),
        _ => bail!("pcodec supports 16-, 32- and 64-bit numbers only"),
    })
}

/// Inverse of the byte shuffle: output byte k of element i is input byte k·n+i; trailing
/// bytes that don't make a whole element are copied.
pub fn unshuffle(src: &[u8], s: usize) -> Vec<u8> {
    let n = src.len() / s;
    let mut out = vec![0u8; src.len()];
    out[n * s..].copy_from_slice(&src[n * s..]);
    // elements in blocks, so the planes' reads and the output stay in cache
    const BLOCK: usize = 4096;
    for (blk, o) in out[..n * s].chunks_mut(BLOCK * s).enumerate() {
        let i0 = blk * BLOCK;
        for k in 0..s {
            let plane = &src[k * n + i0..k * n + i0 + o.len() / s];
            for (e, &b) in o.chunks_exact_mut(s).zip(plane) {
                e[k] = b;
            }
        }
    }
    out
}

/// The first `m` values of `ser` (of 2, 4 or 8 bytes) from shuffled bytes `src`, which hold
/// whole values only; None for other sizes.
fn unshuffle_values(src: &[u8], ser: DType, m: usize) -> Option<Data> {
    fn go<T: Element, const S: usize>(src: &[u8], m: usize) -> Vec<T> {
        let n = src.len() / S;
        let planes: [&[u8]; S] = std::array::from_fn(|k| &src[k * n..k * n + m]);
        (0..m).map(|i| T::read_le(&std::array::from_fn::<u8, S, _>(|k| planes[k][i]))).collect()
    }
    if !src.len().is_multiple_of(ser.size()) || m > src.len() / ser.size() {
        return None;
    }
    Some(match ser {
        DType::Int16 => Data::Int16(go::<_, 2>(src, m)),
        DType::UInt16 => Data::UInt16(go::<_, 2>(src, m)),
        DType::Int32 => Data::Int32(go::<_, 4>(src, m)),
        DType::UInt32 => Data::UInt32(go::<_, 4>(src, m)),
        DType::Float32 => Data::Float32(go::<_, 4>(src, m)),
        DType::Int64 => Data::Int64(go::<_, 8>(src, m)),
        DType::UInt64 => Data::UInt64(go::<_, 8>(src, m)),
        DType::Float64 => Data::Float64(go::<_, 8>(src, m)),
        _ => return None,
    })
}

/// The byte shuffle.
pub fn shuffle(src: &[u8], s: usize) -> Vec<u8> {
    fn planes<const S: usize>(src: &[u8], out: &mut [u8]) {
        let n = src.len() / S;
        if n == 0 {
            return;
        }
        let mut planes = out[..n * S].chunks_exact_mut(n);
        let mut dst: [&mut [u8]; S] = std::array::from_fn(|_| planes.next().unwrap());
        // elements in blocks, so the S output streams stay in cache
        const BLOCK: usize = 4096;
        for (blk, e) in src[..n * S].chunks(BLOCK * S).enumerate() {
            let i0 = blk * BLOCK;
            let d: [&mut [u8]; S] = dst.each_mut().map(|p| &mut p[i0..i0 + e.len() / S]);
            for (i, el) in e.as_chunks::<S>().0.iter().enumerate() {
                for k in 0..S {
                    d[k][i] = el[k];
                }
            }
        }
    }
    let n = src.len() / s;
    let mut out = vec![0u8; src.len()];
    out[n * s..].copy_from_slice(&src[n * s..]);
    match s {
        1 => out.copy_from_slice(src),
        2 => planes::<2>(src, &mut out),
        4 => planes::<4>(src, &mut out),
        8 => planes::<8>(src, &mut out),
        _ => {
            for k in 0..s {
                let plane = &mut out[k * n..(k + 1) * n];
                for (i, b) in plane.iter_mut().enumerate() {
                    *b = src[i * s + k];
                }
            }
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

/// Undo a running filter along `axis` of `a` (of `shape`) for `region` of it, whose start
/// along `axis` is reached from position 0: one pass over the positions up to the region's
/// end, keeping the running value of each element of the region's cross-section.
fn running_region(a: &Data, shape: &[usize], axis: usize, region: &[(usize, usize)], op: Running) -> Result<Data> {
    fn go<T: RunningOp>(src: &[T], shape: &[usize], axis: usize, region: &[(usize, usize)], op: Running) -> Vec<T> {
        let nd = shape.len();
        let st = strides(shape);
        // start offsets of the runs (along the last axis) that make up the cross-section
        let (inner, run) = if axis + 1 < nd {
            (region_offsets(&region[axis + 1..nd - 1], &st[axis + 1..nd - 1], region[nd - 1].0), region[nd - 1].1 - region[nd - 1].0)
        } else {
            (vec![0], 1)
        };
        let outer = region_offsets(&region[..axis], &st[..axis], 0);
        let (lo, hi) = region[axis];
        let mut out = Vec::with_capacity(outer.len() * (hi - lo) * inner.len() * run);
        let mut acc: Vec<T> = Vec::with_capacity(inner.len() * run);
        for &o in &outer {
            acc.clear();
            for j in 0..hi {
                let base = o + j * st[axis];
                if j == 0 {
                    for &r in &inner {
                        acc.extend_from_slice(&src[base + r..base + r + run]);
                    }
                } else {
                    for (k, &r) in inner.iter().enumerate() {
                        let (dst, row) = (&mut acc[k * run..(k + 1) * run], &src[base + r..base + r + run]);
                        match op {
                            Running::Add => dst.iter_mut().zip(row).for_each(|(d, &v)| *d = d.add(v)),
                            Running::Xor => dst.iter_mut().zip(row).for_each(|(d, &v)| *d = d.xor(v)),
                        }
                    }
                }
                if j >= lo {
                    out.extend_from_slice(&acc);
                }
            }
        }
        out
    }
    Ok(match a {
        Data::Int8(v) => Data::Int8(go(v, shape, axis, region, op)),
        Data::Int16(v) => Data::Int16(go(v, shape, axis, region, op)),
        Data::Int32(v) => Data::Int32(go(v, shape, axis, region, op)),
        Data::Int64(v) => Data::Int64(go(v, shape, axis, region, op)),
        Data::UInt8(v) => Data::UInt8(go(v, shape, axis, region, op)),
        Data::UInt16(v) => Data::UInt16(go(v, shape, axis, region, op)),
        Data::UInt32(v) => Data::UInt32(go(v, shape, axis, region, op)),
        Data::UInt64(v) => Data::UInt64(go(v, shape, axis, region, op)),
        a => bail!("running filter on {} values", a.dtype().name()),
    })
}

/// `region` of `a`, which holds (at least) the values of `shape` up to the region's last.
fn crop(a: &Data, shape: &[usize], region: &[(usize, usize)]) -> Data {
    fn go<T: Copy>(src: &[T], shape: &[usize], region: &[(usize, usize)]) -> Vec<T> {
        let nd = shape.len();
        let st = strides(shape);
        let (lo, hi) = region[nd - 1];
        let rows = region_offsets(&region[..nd - 1], &st[..nd - 1], lo);
        let mut out = Vec::with_capacity(rows.len() * (hi - lo));
        for r in rows {
            out.extend_from_slice(&src[r..r + hi - lo]);
        }
        out
    }
    if shape.is_empty() {
        return a.clone();
    }
    match a {
        Data::Bool(v) => Data::Bool(go(v, shape, region)),
        Data::Int8(v) => Data::Int8(go(v, shape, region)),
        Data::Int16(v) => Data::Int16(go(v, shape, region)),
        Data::Int32(v) => Data::Int32(go(v, shape, region)),
        Data::Int64(v) => Data::Int64(go(v, shape, region)),
        Data::UInt8(v) => Data::UInt8(go(v, shape, region)),
        Data::UInt16(v) => Data::UInt16(go(v, shape, region)),
        Data::UInt32(v) => Data::UInt32(go(v, shape, region)),
        Data::UInt64(v) => Data::UInt64(go(v, shape, region)),
        Data::Float32(v) => Data::Float32(go(v, shape, region)),
        Data::Float64(v) => Data::Float64(go(v, shape, region)),
    }
}

/// The offsets (from `base`) of every point of `region` with `strides`, in row-major order.
fn region_offsets(region: &[(usize, usize)], strides: &[usize], base: usize) -> Vec<usize> {
    let mut offs = vec![base];
    for (r, &s) in region.iter().zip(strides) {
        offs = offs.iter().flat_map(|&o| (r.0..r.1).map(move |i| o + i * s)).collect();
    }
    offs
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
        Some(s) if !s.is_empty() => Some(unpack_bits(&zstd_decompress_exact(s, v.len().div_ceil(8))?, v.len())?),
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
    let mut compressors = &p.compressors[..];
    let mut b = match p.serializer {
        // shuffle straight from the values' bytes, without an owned copy first
        Step::Bytes => match compressors.first() {
            Some(&Step::Shuffle { element_size }) => {
                compressors = &compressors[1..];
                shuffle(&x.le_bytes(), element_size)
            }
            _ => x.to_le_bytes(),
        },
        Step::Pcodec { level } => match pcodec_encode(x, level)? {
            Some(b) => b,
            None => return Ok(None),
        },
        _ => unreachable!(),
    };
    for s in compressors {
        b = match *s {
            Step::Shuffle { element_size } => shuffle(&b, element_size),
            Step::Zstd { level } => zstd_compress(&b, level),
            _ => unreachable!(),
        };
    }
    if sides.is_empty() {
        return Ok(Some(b));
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

/// Whether a pipeline uses an extension step (SPEC §5), which core readers lack.
pub fn uses_extension(p: &Pipeline) -> bool {
    p.steps().any(|s| matches!(s, Step::Pcodec { .. }))
}

/// Encode with one of `pipelines`: (pipeline index, bytes). `fallback` is the pipeline that
/// always applies; ranking uses it only when no other does (SPEC §5). With `core`, pipelines
/// with extension steps are skipped.
pub fn encode_best(
    a: &Data,
    shape: &[usize],
    pipelines: &[Pipeline],
    mode: Selection,
    fallback: usize,
    core: bool,
) -> Result<(usize, Vec<u8>)> {
    if fallback >= pipelines.len() {
        bail!("no pipelines");
    }
    if core && uses_extension(&pipelines[fallback]) {
        bail!("the fallback pipeline {} uses pcodec, which a core-only writer doesn't use", pipelines[fallback].to_json());
    }
    let usable = |p: &Pipeline| !(core && uses_extension(p));
    if mode == Selection::Ranked {
        let mut est = Vec::new();
        for (i, p) in pipelines.iter().enumerate().filter(|(i, p)| *i != fallback && usable(p)) {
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
            let i = fallback;
            return match encode(a, shape, &pipelines[i])? {
                Some(b) => Ok((i, b)),
                None => bail!("no pipeline could encode the chunk (the fallback must be unconditional)"),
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
    for (i, p) in pipelines.iter().enumerate().filter(|(_, p)| usable(p)) {
        let Some(b) = encode(a, shape, p)? else { continue };
        if best.as_ref().is_none_or(|x| b.len() < x.1.len()) {
            best = Some((i, b));
        }
        if mode == Selection::First {
            break;
        }
    }
    best.ok_or_else(|| format_err("no pipeline could encode the chunk (the fallback must be unconditional)"))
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
/// along (a sorted axis such as time). The last is the unconditional fallback. With `core`,
/// only core steps (SPEC §5): byte shuffle and zstd where `pcodec` would be.
pub fn default_pipelines(dtype: DType, axis: Option<usize>, sample: Option<&Data>, core: bool) -> Vec<Pipeline> {
    if core {
        return default_pipelines(dtype, axis, sample, false)
            .into_iter()
            .filter_map(|mut p| {
                if !matches!(p.serializer, Step::Pcodec { .. }) {
                    return Some(p);
                }
                // only the decimal step makes a pcodec pipeline worth keeping without pcodec
                let ser = *p.dtypes(dtype).ok()?.last()?;
                (ser != dtype).then(|| {
                    p.serializer = Step::Bytes;
                    p.compressors = vec![Step::Shuffle { element_size: ser.size() }, Step::Zstd { level: 5 }];
                    p
                })
            })
            .collect();
    }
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

/// Check a pipeline built by hand: steps in their phases, each accepting its input (SPEC §5).
pub fn validate(p: &Pipeline, dtype: DType) -> Result<()> {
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
    for s in &p.filters {
        if let Step::Decimal { exponent, .. } = s
            && !(0..=22).contains(exponent)
        {
            bail!("decimal exponent {exponent} is outside 0..=22");
        }
    }
    let ser = *p.dtypes(dtype)?.last().unwrap();
    if matches!(p.serializer, Step::Pcodec { .. }) && (ser.size() < 2 || ser == DType::Bool) {
        bail!("pcodec does not apply to {}", ser.name());
    }
    Ok(())
}

/// Whether a pipeline can refuse a chunk (has a conditional step).
pub fn is_conditional(p: &Pipeline) -> bool {
    p.filters.iter().any(|s| matches!(s, Step::Decimal { .. }))
}

/// Check an array's pipelines and fallback (SPEC §5): at most 256 valid pipelines, and a
/// fallback without conditional steps. Returns the fallback's index.
pub fn validate_all(pipelines: &[Pipeline], dtype: DType, fallback: Option<usize>) -> Result<usize> {
    if pipelines.is_empty() || pipelines.len() > 256 {
        bail!("an array has 1 to 256 pipelines, not {}", pipelines.len());
    }
    for p in pipelines {
        validate(p, dtype)?;
    }
    let f = fallback.unwrap_or(pipelines.len() - 1);
    let Some(fp) = pipelines.get(f) else { bail!("fallback {f} is not a pipeline") };
    if is_conditional(fp) {
        bail!("the fallback pipeline {} has a conditional step", fp.to_json());
    }
    Ok(f)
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

    fn pj(v: Value) -> Pipeline {
        Pipeline::from_json(&v).unwrap()
    }

    #[test]
    fn unsupported_pipelines_are_placeholders() {
        let v = json!([
            [{"name": "bytes"}, {"name": "zstd", "level": 3}],
            [{"name": "lz77"}],
            [{"name": "decimal", "exponent": 30}, {"name": "bytes"}],
            [{"name": "bytes"}, {"name": "shuffle", "element_size": 3}],
            [{"name": "bytes"}]
        ]);
        let (p, bad) = read_pipelines(Some(&v), DType::Float32).unwrap();
        assert_eq!(p.len(), 5);
        assert_eq!(bad.keys().copied().collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(p[1], Pipeline::default());
        assert!(bad[&1].contains("lz77"), "{}", bad[&1]);
        // pcodec on an 8-bit type is invalid for that dtype only
        let v = json!([[{"name": "pcodec"}]]);
        assert_eq!(read_pipelines(Some(&v), DType::Int8).unwrap().1.len(), 1);
        assert!(read_pipelines(Some(&v), DType::Int16).unwrap().1.is_empty());
        let many = Value::Array(vec![json!([{"name": "bytes"}]); 257]);
        assert!(read_pipelines(Some(&many), DType::Int16).is_err());
    }

    #[test]
    fn fallback_rules() {
        let dec = pj(json!([{"name": "decimal", "exponent": 2}, {"name": "bytes"}]));
        let raw = pj(json!([{"name": "bytes"}, {"name": "zstd"}]));
        assert_eq!(validate_all(&[dec.clone(), raw.clone()], DType::Float64, None).unwrap(), 1);
        assert!(validate_all(&[raw.clone(), dec.clone()], DType::Float64, None).is_err());
        assert_eq!(validate_all(&[raw.clone(), dec.clone()], DType::Float64, Some(0)).unwrap(), 0);
        assert!(validate_all(std::slice::from_ref(&raw), DType::Float64, Some(1)).is_err());
        assert!(validate_all(&[], DType::Float64, None).is_err());
        assert!(validate_all(&vec![raw.clone(); 257], DType::Float64, None).is_err());
        // ranked selection skips the fallback while another pipeline applies
        let a = Data::from_vec(vec![1.25f64, 2.5, 3.75, 4.0]);
        let ps = [raw.clone(), dec.clone()];
        assert_eq!(encode_best(&a, &[4], &ps, Selection::Ranked, 0, false).unwrap().0, 1);
        let b = Data::from_vec(vec![1.2345f64, 2.5, 3.75, 4.0]);
        assert_eq!(encode_best(&b, &[4], &ps, Selection::Ranked, 0, false).unwrap().0, 0);
    }

    #[test]
    fn decode_rejects_bad_payloads() {
        // bool bytes must be 0 or 1
        assert!(decode(&[0, 1, 1], &Pipeline::default(), DType::Bool, &[3]).is_ok());
        assert!(decode(&[0, 1, 2], &Pipeline::default(), DType::Bool, &[3]).is_err());
        // pcodec holding more values than the chunk
        let pc = pj(json!([{"name": "pcodec"}]));
        let b = encode(&Data::from_vec((0..10i32).collect::<Vec<_>>()), &[10], &pc).unwrap().unwrap();
        assert!(decode(&b, &pc, DType::Int32, &[10]).is_ok());
        assert!(decode(&b, &pc, DType::Int32, &[5]).is_err());
        assert!(decode(&b, &pc, DType::Int32, &[20]).is_err());
        // zstd that decompresses past the chunk's size
        let z = pj(json!([{"name": "bytes"}, {"name": "zstd"}]));
        let b = encode(&Data::from_vec(vec![7i32; 10]), &[10], &z).unwrap().unwrap();
        assert!(decode(&b, &z, DType::Int32, &[5]).is_err());
    }

    #[test]
    fn shuffle_round_trip() {
        let b: Vec<u8> = (0..23).collect();
        assert_eq!(unshuffle(&shuffle(&b, 4), 4), b);
        assert_eq!(shuffle(&[1, 2, 3, 4, 5, 6, 7, 8], 4), vec![1, 5, 2, 6, 3, 7, 4, 8]);
        // every element size, past one block, with trailing bytes, and empty
        let naive = |src: &[u8], s: usize| {
            let n = src.len() / s;
            let mut out: Vec<u8> = (0..s).flat_map(|k| (0..n).map(move |i| src[i * s + k])).collect();
            out.extend_from_slice(&src[n * s..]);
            out
        };
        let b: Vec<u8> = (0..40_003u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        for s in [1, 2, 3, 4, 8] {
            for len in [0, 5, 40_003] {
                assert_eq!(shuffle(&b[..len], s), naive(&b[..len], s), "s={s} len={len}");
                assert_eq!(unshuffle(&shuffle(&b[..len], s), s), &b[..len]);
            }
        }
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
    fn decode_box_matches_decode() {
        let mut seed = 12345u64;
        let mut rnd = move |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let pipes = [
            (DType::Int32, json!([{"name": "delta", "axis": 1}, {"name": "pcodec"}])),
            (
                DType::Int32,
                json!([{"name": "delta", "axis": 1}, {"name": "delta", "axis": 3}, {"name": "bytes"}, {"name": "shuffle", "element_size": 4}, {"name": "zstd"}]),
            ),
            (DType::Int32, json!([{"name": "bytes"}, {"name": "shuffle", "element_size": 4}, {"name": "zstd"}])),
            (DType::Int16, json!([{"name": "delta", "axis": 0}, {"name": "bytes"}, {"name": "shuffle", "element_size": 2}])),
            (DType::Float32, json!([{"name": "xor", "axis": 2}, {"name": "bytes"}, {"name": "zstd"}])),
            (DType::Float64, json!([{"name": "pcodec"}])),
            (DType::UInt8, json!([{"name": "delta", "axis": 3}, {"name": "bytes"}, {"name": "zstd"}])),
        ];
        for shape in [vec![2usize, 6, 30, 40], vec![1, 3, 300, 300]] {
            let n: usize = shape.iter().product();
            for (dtype, pj) in &pipes {
                let p = Pipeline::from_json(pj).unwrap();
                let a = match dtype {
                    DType::Int32 => Data::Int32((0..n).map(|i| (i / 7) as i32 + rnd(50) as i32 - 25).collect()),
                    DType::Int16 => Data::Int16((0..n).map(|_| rnd(1000) as i16 - 500).collect()),
                    DType::Float32 => Data::Float32((0..n).map(|i| i as f32 * 0.25 + rnd(9) as f32).collect()),
                    DType::Float64 => Data::Float64((0..n).map(|_| rnd(1 << 20) as f64 / 7.0).collect()),
                    _ => Data::UInt8((0..n).map(|_| rnd(256) as u8).collect()),
                };
                let enc = encode(&a, &shape, &p).unwrap().unwrap();
                let full = NdArray::new(shape.clone(), decode(&enc, &p, *dtype, &shape).unwrap()).unwrap();
                assert!(full.data.bit_eq(&a));
                for _ in 0..12 {
                    let region: Vec<(usize, usize)> = shape
                        .iter()
                        .map(|&m| {
                            let lo = rnd(m as u64) as usize;
                            (lo, lo + 1 + rnd((m - lo) as u64) as usize)
                        })
                        .collect();
                    let start: Vec<usize> = region.iter().map(|r| r.0).collect();
                    let bshape: Vec<usize> = region.iter().map(|r| r.1 - r.0).collect();
                    let got = decode_box(&enc, &p, *dtype, &shape, &region).unwrap();
                    assert_eq!(got.shape, bshape);
                    assert!(got.data.bit_eq(&full.extract(&start, &bshape).unwrap().data), "{pj} {region:?}");
                }
            }
        }
    }

    #[test]
    fn streamed_running_pcodec() {
        let mut seed = 777u64;
        let mut rnd = move |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        // more than 2^18 values: several pcodec chunks
        for shape in [vec![2usize, 5, 7, 9], vec![2, 5, 160, 170], vec![270_000]] {
            let n: usize = shape.iter().product();
            for axis in 0..shape.len() {
                for (dtype, filter) in [
                    (DType::Int32, "delta"),
                    (DType::UInt64, "delta"),
                    (DType::Int16, "delta"),
                    (DType::Float32, "xor"),
                    (DType::Float64, "xor"),
                ] {
                    let p = Pipeline::from_json(&json!([{"name": filter, "axis": axis}, {"name": "pcodec"}])).unwrap();
                    let a = match dtype {
                        DType::Int32 => Data::Int32((0..n).map(|i| (i / 3) as i32 - rnd(40) as i32).collect()),
                        DType::UInt64 => Data::UInt64((0..n).map(|_| rnd(u64::MAX >> 1) * 2).collect()),
                        DType::Int16 => Data::Int16((0..n).map(|_| rnd(1000) as i16 - 500).collect()),
                        DType::Float32 => Data::Float32((0..n).map(|i| i as f32 * 0.5 - rnd(9) as f32).collect()),
                        _ => Data::Float64((0..n).map(|_| rnd(1 << 30) as f64 / 3.0).collect()),
                    };
                    let enc = encode(&a, &shape, &p).unwrap().unwrap();
                    let all = NdArray::new(shape.clone(), a.clone()).unwrap();
                    assert!(decode(&enc, &p, dtype, &shape).unwrap().bit_eq(&a), "{p:?} {shape:?}");
                    for _ in 0..6 {
                        let region: Vec<(usize, usize)> = shape
                            .iter()
                            .map(|&m| {
                                let lo = rnd(m as u64) as usize;
                                (lo, lo + 1 + rnd((m - lo) as u64) as usize)
                            })
                            .collect();
                        let start: Vec<usize> = region.iter().map(|r| r.0).collect();
                        let bshape: Vec<usize> = region.iter().map(|r| r.1 - r.0).collect();
                        let got = decode_box(&enc, &p, dtype, &shape, &region).unwrap();
                        assert!(got.data.bit_eq(&all.extract(&start, &bshape).unwrap().data), "{p:?} {region:?}");
                    }
                    // the encoded values must fill the shape exactly
                    let mut short = shape.clone();
                    short[0] -= 1;
                    let mut long = shape.clone();
                    long[0] += 1;
                    if short[0] > 0 {
                        assert!(decode(&enc, &p, dtype, &short).is_err());
                    }
                    assert!(decode(&enc, &p, dtype, &long).is_err());
                }
            }
        }
    }

    #[test]
    fn bits() {
        let b = vec![true, false, true, true, false, false, false, false, true];
        assert_eq!(unpack_bits(&pack_bits(&b), 9).unwrap(), b);
        assert_eq!(pack_bits(&b)[0], 0b1011_0000);
    }
}
