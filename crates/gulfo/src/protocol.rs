//! The binary messages of the Gulfo server protocol (SERVER.md §4): bundles of a JSON header
//! and BLOBs, array frames, and position lists as text.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::codecs::{Pipeline, decode, encode};
use crate::data::{DType, Data, NdArray};
use crate::error::{Error, Result, format_err, value_err};
use crate::remote::{HttpOptions, Request, Transport, transport_for};

/// The first bytes of every bundle.
pub const MAGIC: &[u8; 4] = b"GFRM";
/// The bundle version this implementation writes and reads.
pub const VERSION: u8 = 1;
/// The media type of bundles.
pub const CONTENT_TYPE: &str = "application/vnd.gulfo-frame";
/// The protocol version a server descriptor names (`gulfo_server`).
pub const PROTOCOL: u64 = 1;

/// A bundle: `MAGIC`, `VERSION`, the header's length (u32, little-endian), the header (JSON)
/// and the payload, which the header refers to by `{offset, length}`.
pub fn write_bundle(header: &Value, payload: &[u8]) -> Vec<u8> {
    let h = serde_json::to_vec(header).expect("JSON");
    let mut out = Vec::with_capacity(9 + h.len() + payload.len());
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&(h.len() as u32).to_le_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(payload);
    out
}

/// A bundle's header and payload.
pub fn read_bundle(b: &[u8]) -> Result<(Value, &[u8])> {
    if b.len() < 9 || &b[..4] != MAGIC {
        return Err(format_err("not a Gulfo server bundle"));
    }
    if b[4] != VERSION {
        return Err(format_err(format!("bundle version {} (this reader knows {VERSION})", b[4])));
    }
    let n = u32::from_le_bytes(b[5..9].try_into().unwrap()) as usize;
    let h = b.get(9..9 + n).ok_or_else(|| format_err("bundle header runs past its end"))?;
    Ok((serde_json::from_slice(h)?, &b[9 + n..]))
}

/// How array values are encoded in a bundle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Encoding {
    /// Little-endian values.
    Raw,
    /// Little-endian values, zstd-compressed.
    Zstd,
    /// pcodec where it applies (numbers of 16 bits or more), else as `Zstd`.
    #[default]
    Pco,
}

impl Encoding {
    pub fn parse(s: &str) -> Result<Encoding> {
        match s {
            "raw" => Ok(Encoding::Raw),
            "zstd" => Ok(Encoding::Zstd),
            "pco" => Ok(Encoding::Pco),
            _ => Err(value_err(format!("encoding is raw, zstd or pco, not {s:?}"))),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Encoding::Raw => "raw",
            Encoding::Zstd => "zstd",
            Encoding::Pco => "pco",
        }
    }
}

fn pipeline(steps: Value) -> Pipeline {
    Pipeline::from_json(&steps).expect("a valid pipeline")
}

/// `a`'s values encoded with `enc`: the pipeline used and the bytes. Every pipeline is
/// lossless, so decoding gives the same bits.
pub fn encode_array(a: &NdArray, enc: Encoding) -> Result<(Pipeline, Vec<u8>)> {
    let tries = match (enc, a.len()) {
        (_, 0) | (Encoding::Raw, _) => vec![json!([{"name": "bytes"}])],
        (Encoding::Zstd, _) => vec![json!([{"name": "bytes"}, {"name": "zstd", "level": 1}])],
        (Encoding::Pco, _) => vec![json!([{"name": "pcodec", "level": 4}]), json!([{"name": "bytes"}, {"name": "zstd", "level": 1}])],
    };
    for t in tries {
        let p = pipeline(t);
        if let Some(b) = encode(&a.data, &a.shape, &p)? {
            return Ok((p, b));
        }
    }
    let p = Pipeline::default();
    let b = encode(&a.data, &a.shape, &p)?.ok_or_else(|| format_err("bytes always encode"))?;
    Ok((p, b))
}

/// BLOBs of a bundle's payload, added in turn.
#[derive(Default)]
pub struct Blobs {
    pub bytes: Vec<u8>,
}

impl Blobs {
    /// Add `b`: its reference, `{offset, length}`.
    pub fn push(&mut self, b: &[u8]) -> Value {
        let r = json!({"offset": self.bytes.len(), "length": b.len()});
        self.bytes.extend_from_slice(b);
        r
    }

    /// Add an array's encoded values: `{offset, length, dtype, shape, pipeline}`.
    pub fn push_array(&mut self, a: &NdArray, enc: Encoding) -> Result<Value> {
        let (p, b) = encode_array(a, enc)?;
        let mut r = self.push(&b);
        r["dtype"] = a.dtype().name().into();
        r["shape"] = json!(a.shape);
        r["pipeline"] = p.to_json();
        Ok(r)
    }
}

/// The bytes a reference `{offset, length}` names in `payload`.
pub fn blob<'a>(payload: &'a [u8], r: &Value) -> Result<&'a [u8]> {
    let n = |k: &str| r.get(k).and_then(Value::as_u64).ok_or_else(|| format_err(format!("bad BLOB reference {r}")));
    let (o, l) = (n("offset")? as usize, n("length")? as usize);
    o.checked_add(l).and_then(|e| payload.get(o..e)).ok_or_else(|| format_err("BLOB reference runs past the bundle's end"))
}

/// The array an array reference (`Blobs::push_array`) names in `payload`.
pub fn read_array(payload: &[u8], r: &Value) -> Result<NdArray> {
    let dtype = DType::parse(r.get("dtype").and_then(Value::as_str).unwrap_or_default())?;
    let shape: Vec<usize> = r
        .get("shape")
        .and_then(Value::as_array)
        .ok_or_else(|| format_err("array reference has no shape"))?
        .iter()
        .map(|x| x.as_u64().map(|n| n as usize).ok_or_else(|| format_err("bad shape")))
        .collect::<Result<_>>()?;
    let p = Pipeline::from_json(r.get("pipeline").unwrap_or(&Value::Null))?;
    let data = decode(blob(payload, r)?, &p, dtype, &shape)?;
    NdArray::new(shape, data)
}

/// `x` as a difference from `base` (the same dtype and length), losslessly: integers by
/// wrapping subtraction, floats as the XOR of their bits; None for booleans and mismatches.
/// Neighbouring steps along an axis often differ little, so the difference compresses
/// better (SERVER.md §4.5).
pub fn delta(base: &Data, x: &Data) -> Option<Data> {
    macro_rules! sub {
        ($a:expr, $b:expr, $v:ident) => {
            Data::$v($a.iter().zip($b.iter()).map(|(p, q)| q.wrapping_sub(*p)).collect())
        };
    }
    if base.len() != x.len() {
        return None;
    }
    Some(match (base, x) {
        (Data::Int8(a), Data::Int8(b)) => sub!(a, b, Int8),
        (Data::Int16(a), Data::Int16(b)) => sub!(a, b, Int16),
        (Data::Int32(a), Data::Int32(b)) => sub!(a, b, Int32),
        (Data::Int64(a), Data::Int64(b)) => sub!(a, b, Int64),
        (Data::UInt8(a), Data::UInt8(b)) => sub!(a, b, UInt8),
        (Data::UInt16(a), Data::UInt16(b)) => sub!(a, b, UInt16),
        (Data::UInt32(a), Data::UInt32(b)) => sub!(a, b, UInt32),
        (Data::UInt64(a), Data::UInt64(b)) => sub!(a, b, UInt64),
        (Data::Float32(a), Data::Float32(b)) => Data::UInt32(a.iter().zip(b).map(|(p, q)| p.to_bits() ^ q.to_bits()).collect()),
        (Data::Float64(a), Data::Float64(b)) => Data::UInt64(a.iter().zip(b).map(|(p, q)| p.to_bits() ^ q.to_bits()).collect()),
        _ => return None,
    })
}

/// The values `delta(base, x)` gave `d` for: `x`, bit for bit.
pub fn undelta(base: &Data, d: &Data) -> Result<Data> {
    macro_rules! add {
        ($a:expr, $b:expr, $v:ident) => {
            Data::$v($a.iter().zip($b.iter()).map(|(p, q)| p.wrapping_add(*q)).collect())
        };
    }
    if base.len() != d.len() {
        return Err(format_err("a difference of another length than its base"));
    }
    Ok(match (base, d) {
        (Data::Int8(a), Data::Int8(b)) => add!(a, b, Int8),
        (Data::Int16(a), Data::Int16(b)) => add!(a, b, Int16),
        (Data::Int32(a), Data::Int32(b)) => add!(a, b, Int32),
        (Data::Int64(a), Data::Int64(b)) => add!(a, b, Int64),
        (Data::UInt8(a), Data::UInt8(b)) => add!(a, b, UInt8),
        (Data::UInt16(a), Data::UInt16(b)) => add!(a, b, UInt16),
        (Data::UInt32(a), Data::UInt32(b)) => add!(a, b, UInt32),
        (Data::UInt64(a), Data::UInt64(b)) => add!(a, b, UInt64),
        (Data::Float32(a), Data::UInt32(b)) => Data::Float32(a.iter().zip(b).map(|(p, q)| f32::from_bits(p.to_bits() ^ q)).collect()),
        (Data::Float64(a), Data::UInt64(b)) => Data::Float64(a.iter().zip(b).map(|(p, q)| f64::from_bits(p.to_bits() ^ q)).collect()),
        _ => return Err(format_err("a difference of another type than its base")),
    })
}

/// A bundle holding one array (the result of a read): the header is `extra` with the
/// array's reference under `array`.
pub fn array_frame(a: &NdArray, enc: Encoding, extra: Map<String, Value>) -> Result<Vec<u8>> {
    let mut blobs = Blobs::default();
    let mut h = extra;
    h.insert("array".into(), blobs.push_array(a, enc)?);
    Ok(write_bundle(&Value::Object(h), &blobs.bytes))
}

/// The array of an `array_frame`, and its header.
pub fn read_array_frame(b: &[u8]) -> Result<(NdArray, Value)> {
    let (h, payload) = read_bundle(b)?;
    let a = read_array(payload, h.get("array").ok_or_else(|| format_err("frame has no array"))?)?;
    Ok((a, h))
}

/// Per-dimension positions as text: dimensions separated by `;`, positions by `,`, with
/// runs of consecutive increasing positions as `first-last`: `[[0], [3, 4, 5, 9]]` is
/// `0;3-5,9`.
pub fn format_positions(idx: &[Vec<usize>]) -> String {
    let dims: Vec<String> = idx
        .iter()
        .map(|p| {
            let mut items: Vec<String> = Vec::new();
            let mut i = 0;
            while i < p.len() {
                let mut j = i;
                while j + 1 < p.len() && p[j + 1] == p[j] + 1 {
                    j += 1;
                }
                items.push(if j > i { format!("{}-{}", p[i], p[j]) } else { p[i].to_string() });
                i = j + 1;
            }
            items.join(",")
        })
        .collect();
    dims.join(";")
}

/// Positions from `format_positions` text for an array of `shape`, where `*` stands for
/// every position of a dimension. Each position must be in range, and a dimension's list at
/// most `limit` long.
pub fn parse_positions(s: &str, shape: &[usize], limit: usize) -> Result<Vec<Vec<usize>>> {
    let dims: Vec<&str> = s.split(';').collect();
    if dims.len() != shape.len() {
        return Err(value_err(format!("{} position lists for {} dimensions", dims.len(), shape.len())));
    }
    let num = |x: &str| x.trim().parse::<usize>().map_err(|_| value_err(format!("bad position {x:?}")));
    dims.iter()
        .zip(shape)
        .enumerate()
        .map(|(d, (text, &n))| {
            let mut out = Vec::new();
            let too_long = || value_err(format!("dimension {d}: more than {limit} positions"));
            let text = text.trim();
            if text == "*" {
                if n > limit {
                    return Err(too_long());
                }
                return Ok((0..n).collect());
            }
            for item in text.split(',').filter(|x| !x.trim().is_empty()) {
                let (a, b) = match item.split_once('-') {
                    Some((a, b)) => (num(a)?, num(b)?),
                    None => (num(item)?, num(item)?),
                };
                if a > b {
                    return Err(value_err(format!("dimension {d}: decreasing run {item:?}")));
                }
                if b >= n {
                    return Err(value_err(format!("position {b} is out of range for dimension {d} (length {n})")));
                }
                if out.len() + (b - a + 1) > limit {
                    return Err(too_long());
                }
                out.extend(a..=b);
            }
            Ok(out)
        })
        .collect()
}

/// `s` percent-encoded for a URL query value.
pub fn pct(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A query string from `(key, value)` pairs.
pub fn query(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{k}={}", pct(v))).collect::<Vec<_>>().join("&")
}

/// The longest URL a client sends with GET; longer requests are POSTed (SERVER.md §4.1).
pub const MAX_URL: usize = 2000;

/// The `kind` of an error a server answers with, as SERVER.md §4.6 lists.
pub fn error_kind(e: &Error) -> &'static str {
    match e {
        Error::Format(_) => "format",
        Error::GridNotFound(_) => "grid",
        Error::Collection(_) => "collection",
        Error::Value(_) => "value",
        Error::Analysis(_) => "analysis",
        Error::Timeout(_) => "timeout",
        Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound => "not_found",
        Error::Json(_) => "value",
        Error::External(_) | Error::Io(_) => "io",
    }
}

/// An error answer from a server: its status, `kind` and message.
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub kind: String,
    pub message: String,
}

impl ApiError {
    fn parse(status: u16, body: &[u8]) -> ApiError {
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        let message = s("error").unwrap_or_else(|| format!("HTTP {status}: {}", String::from_utf8_lossy(&body[..body.len().min(200)])));
        ApiError { status, kind: s("kind").unwrap_or_default(), message }
    }

    /// The error as a Gulfo error of the same kind.
    pub fn into_error(self, url: &str) -> Error {
        let m = format!("server: {}", self.message);
        match self.kind.as_str() {
            "format" => Error::Format(m),
            "grid" => Error::GridNotFound(m),
            "collection" => Error::Collection(m),
            "value" | "limit" | "forbidden" => Error::Value(m),
            "analysis" => Error::Analysis(m),
            "timeout" => Error::Timeout(m),
            "not_found" | "handle" => std::io::Error::new(std::io::ErrorKind::NotFound, m).into(),
            _ => std::io::Error::other(format!("{url}: {m}")).into(),
        }
    }
}

/// A client of a Gulfo server's API (SERVER.md §4).
pub struct Client {
    /// The API's URL, ending in `/`.
    pub api: String,
    /// The `server` object of the library the server serves.
    pub info: Value,
    transport: Arc<dyn Transport>,
    http: HttpOptions,
}

impl Client {
    /// A client of the API at `api`, which `info` describes, sending requests with `http`.
    pub fn new(api: String, info: Value, http: &HttpOptions) -> Result<Client> {
        let transport = transport_for(http)?;
        let http = HttpOptions { transport: Some(transport.clone()), direct: true, ..http.clone() };
        Ok(Client { api, info, transport, http })
    }

    /// How files the server gives out (grids) are read: through the client's transport.
    pub fn http(&self) -> &HttpOptions {
        &self.http
    }

    /// The client for the server that served the library record `data` at URL `location`,
    /// if it names one and `http` doesn't ask for direct reads.
    pub fn for_library(location: &Path, data: &Value, http: &HttpOptions) -> Result<Option<Client>> {
        let Some(info) = data.get("server").filter(|s| s.get("gulfo_server").and_then(Value::as_u64) == Some(PROTOCOL)) else {
            return Ok(None);
        };
        let loc = location.to_string_lossy();
        if http.direct || !crate::remote::is_url(location) {
            return Ok(None);
        }
        let dir = &loc[..loc.rfind('/').map_or(0, |i| i + 1)];
        let api = info.get("api").and_then(Value::as_str).unwrap_or("api/v1/");
        let api = if api.ends_with('/') { api.to_string() } else { format!("{api}/") };
        Ok(Some(Client::new(format!("{dir}{api}"), info.clone(), http)?))
    }

    /// The most elements a read may select (`limits.max_elements`).
    pub fn max_elements(&self) -> usize {
        self.info.pointer("/limits/max_elements").and_then(Value::as_u64).map_or(1 << 24, |n| n.max(1) as usize)
    }

    /// Whether the server evaluates analysis documents a client sends.
    pub fn custom_analyses(&self) -> bool {
        self.info.get("custom_analyses").and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn url(&self, rel: &str) -> String {
        format!("{}{rel}", self.api)
    }

    /// Send requests (URLs relative to the API) in one batch: each body, or the server's
    /// error.
    pub fn send(&self, reqs: Vec<Request>) -> Result<Vec<Result<Vec<u8>, ApiError>>> {
        let out = self.transport.fetch(&reqs);
        if out.len() != reqs.len() {
            return Err(value_err(format!("the transport returned {} responses to {} requests", out.len(), reqs.len())));
        }
        out.into_iter()
            .map(|r| {
                let r = r?;
                Ok(if (200..300).contains(&r.status) { Ok(r.body) } else { Err(ApiError::parse(r.status, &r.body)) })
            })
            .collect()
    }

    /// GET `rel` (relative to the API, with its query): the body, or the server's error.
    pub fn get_raw(&self, rel: &str) -> Result<Result<Vec<u8>, ApiError>> {
        Ok(self.send(vec![Request::get(self.url(rel), None)])?.pop().unwrap())
    }

    /// POST `body` (JSON) to `rel`: the body, or the server's error.
    pub fn post_raw(&self, rel: &str, body: &Value) -> Result<Result<Vec<u8>, ApiError>> {
        Ok(self.send(vec![Request::post(self.url(rel), serde_json::to_vec(body)?)])?.pop().unwrap())
    }

    pub fn get(&self, rel: &str) -> Result<Vec<u8>> {
        self.get_raw(rel)?.map_err(|e| e.into_error(&self.url(rel)))
    }

    pub fn post(&self, rel: &str, body: &Value) -> Result<Vec<u8>> {
        self.post_raw(rel, body)?.map_err(|e| e.into_error(&self.url(rel)))
    }

    pub fn get_json(&self, rel: &str) -> Result<Value> {
        Ok(serde_json::from_slice(&self.get(rel)?)?)
    }

    pub fn post_json(&self, rel: &str, body: &Value) -> Result<Value> {
        Ok(serde_json::from_slice(&self.post(rel, body)?)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::Data;

    #[test]
    fn deltas_round_trip() {
        let nan = f32::from_bits(0x7fc0_1234);
        let pairs = [
            (Data::Int8(vec![-128, 0, 127]), Data::Int8(vec![127, -1, -128])),
            (Data::Int32(vec![i32::MIN, 5, 7]), Data::Int32(vec![i32::MAX, 6, 7])),
            (Data::UInt16(vec![0, 65535, 3]), Data::UInt16(vec![65535, 0, 3])),
            (Data::Int64(vec![1, -1, 0]), Data::Int64(vec![i64::MIN, i64::MAX, 0])),
            (Data::UInt64(vec![0, u64::MAX, 9]), Data::UInt64(vec![u64::MAX, 0, 9])),
            (Data::Float32(vec![1.5, nan, -0.0]), Data::Float32(vec![nan, 2.25, 0.0])),
            (Data::Float64(vec![f64::NAN, 1e300, 0.0]), Data::Float64(vec![-0.0, f64::INFINITY, f64::from_bits(1)])),
        ];
        for (base, x) in &pairs {
            let d = delta(base, x).unwrap();
            assert!(undelta(base, &d).unwrap().bit_eq(x), "{x:?}");
        }
        // equal values give zeros, which compress to almost nothing
        assert!(delta(&Data::Float32(vec![nan, 1.0]), &Data::Float32(vec![nan, 1.0])).unwrap().bit_eq(&Data::UInt32(vec![0, 0])));
        assert!(delta(&Data::Bool(vec![1]), &Data::Bool(vec![0])).is_none());
        assert!(delta(&Data::Int32(vec![1]), &Data::Int32(vec![1, 2])).is_none());
        assert!(delta(&Data::Int32(vec![1]), &Data::Int64(vec![1])).is_none());
        assert!(undelta(&Data::Float32(vec![1.0]), &Data::Float32(vec![1.0])).is_err());
    }

    #[test]
    fn positions_round_trip() {
        let idx = vec![vec![0], vec![3, 4, 5, 9], vec![], vec![7, 6, 5], vec![1, 2]];
        let s = format_positions(&idx);
        assert_eq!(s, "0;3-5,9;;7,6,5;1-2");
        assert_eq!(parse_positions(&s, &[1, 10, 4, 8, 3], 100).unwrap(), idx);
        assert_eq!(parse_positions("*;0", &[3, 1], 100).unwrap(), vec![vec![0, 1, 2], vec![0]]);
        assert!(parse_positions("0;10", &[1, 10], 100).is_err());
        assert!(parse_positions("0", &[1, 10], 100).is_err());
        assert!(parse_positions("0-5", &[10], 3).is_err());
        assert!(parse_positions("5-2", &[10], 100).is_err());
        assert!(parse_positions("x", &[10], 100).is_err());
    }

    #[test]
    fn frames_round_trip() {
        let arrays = [
            NdArray::new(vec![2, 3], Data::Float32(vec![1.5, f32::NAN, -0.0, 3.0, f32::from_bits(0x7fc0_0001), 6.0])).unwrap(),
            NdArray::new(vec![4], Data::Int64(vec![i64::MIN, 0, 7, i64::MAX])).unwrap(),
            NdArray::new(vec![3], Data::UInt8(vec![1, 2, 255])).unwrap(),
            NdArray::new(vec![2], Data::Bool(vec![0, 1])).unwrap(),
            NdArray::new(vec![0, 5], Data::Float64(vec![])).unwrap(),
        ];
        for a in &arrays {
            for enc in [Encoding::Raw, Encoding::Zstd, Encoding::Pco] {
                let mut extra = Map::new();
                extra.insert("exact".into(), true.into());
                let b = array_frame(a, enc, extra).unwrap();
                let (back, h) = read_array_frame(&b).unwrap();
                assert_eq!(back.shape, a.shape);
                assert!(back.data.bit_eq(&a.data), "{enc:?} {:?}", a.dtype());
                assert_eq!(h["exact"], true);
            }
        }
        assert!(read_bundle(b"GFRM\x01\xff\0\0\0").is_err());
        assert!(read_bundle(b"nope").is_err());
    }
}
