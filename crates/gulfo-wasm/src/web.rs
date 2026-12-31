//! The JavaScript side of `session`. Structured values cross as JSON text, which costs less
//! than building objects one property at a time, and numbers as typed arrays.

use std::sync::Arc;

use gulfo::data::{Data, NdArray};
use gulfo::remote::{HttpOptions, Request, Response, Transport};
use js_sys::{Array, Function, Object, Reflect, Uint8Array};
use serde_json::Value;
use wasm_bindgen::prelude::*;

use crate::session::{self, Session};

/// Bytes of decoded chunks kept for later reads.
const CHUNK_CACHE: u64 = 128 << 20;
/// Bytes of responses kept for later reads.
const RESPONSE_CACHE: u64 = 64 << 20;
/// Bytes read from the end of a file to open it: what most files need is much less, and a page
/// waits for it.
const TAIL: u64 = 128 << 10;

fn js(e: impl std::fmt::Display) -> JsValue {
    JsError::new(&e.to_string()).into()
}

fn json(s: &str) -> Result<Value, JsValue> {
    serde_json::from_str(s).map_err(js)
}

fn set(o: &Object, k: &str, v: &JsValue) {
    // setting a property of a plain object can't fail
    let _ = Reflect::set(o, &k.into(), v);
}

fn get(o: &JsValue, k: &str) -> JsValue {
    Reflect::get(o, &k.into()).unwrap_or(JsValue::NULL)
}

/// Requests go to a function of the page: `[{url, range?, body?}]` to a list of `{status,
/// range?, body}`, a string for a request that failed, or null for one it has yet to send.
struct Host(Function);

// SAFETY: wasm32-unknown-unknown without atomics has one thread.
unsafe impl Send for Host {}
unsafe impl Sync for Host {}

impl Transport for Host {
    fn fetch(&self, requests: &[Request]) -> Vec<gulfo::Result<Response>> {
        let list = Array::new();
        for r in requests {
            let o = Object::new();
            set(&o, "url", &r.url.as_str().into());
            if let Some(x) = &r.range {
                set(&o, "range", &x.as_str().into());
            }
            if let Some(b) = &r.body {
                set(&o, "body", &Uint8Array::from(&b[..]));
            }
            list.push(&o);
        }
        let out = self.0.call1(&JsValue::NULL, &list).map(|v| Array::from(&v)).unwrap_or_default();
        let one = |r: JsValue| match r.as_string() {
            Some(e) => Err(std::io::Error::other(e).into()),
            None if !r.is_object() => Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into()),
            None => Ok(Response {
                status: get(&r, "status").as_f64().unwrap_or(0.0) as u16,
                content_range: get(&r, "range").as_string(),
                body: Uint8Array::new(&get(&r, "body")).to_vec(),
            }),
        };
        (0..requests.len() as u32).map(|i| one(out.get(i))).collect()
    }
}

/// Values as the typed array of their type; booleans as bytes.
fn typed(d: &Data) -> JsValue {
    match d {
        Data::Bool(v) | Data::UInt8(v) => Uint8Array::from(&v[..]).into(),
        Data::Int8(v) => js_sys::Int8Array::from(&v[..]).into(),
        Data::Int16(v) => js_sys::Int16Array::from(&v[..]).into(),
        Data::Int32(v) => js_sys::Int32Array::from(&v[..]).into(),
        Data::Int64(v) => js_sys::BigInt64Array::from(&v[..]).into(),
        Data::UInt16(v) => js_sys::Uint16Array::from(&v[..]).into(),
        Data::UInt32(v) => js_sys::Uint32Array::from(&v[..]).into(),
        Data::UInt64(v) => js_sys::BigUint64Array::from(&v[..]).into(),
        Data::Float32(v) => js_sys::Float32Array::from(&v[..]).into(),
        Data::Float64(v) => js_sys::Float64Array::from(&v[..]).into(),
    }
}

/// An open source (`session::Session`).
#[wasm_bindgen]
pub struct Gulfo(Session);

#[wasm_bindgen]
impl Gulfo {
    #[wasm_bindgen(constructor)]
    pub fn new(location: &str, grids: Vec<String>, direct: bool, fetch: Function) -> Result<Gulfo, JsValue> {
        gulfo::cache::set_chunk_cache(CHUNK_CACHE);
        let transport = Some(Arc::new(Host(fetch)) as Arc<dyn Transport>);
        let http = HttpOptions { direct, cache: RESPONSE_CACHE, tail: TAIL, transport, ..HttpOptions::default() };
        Session::open(location, &grids, http).map(Gulfo).map_err(js)
    }

    pub fn info(&self) -> String {
        self.0.info().to_string()
    }

    pub fn datasets(&self) -> String {
        self.0.datasets().to_string()
    }

    pub fn state(&self, request: &str) -> Result<String, JsValue> {
        Ok(self.0.state(&json(request)?).map_err(js)?.to_string())
    }

    /// Values over `ranges`: the start and end along each spatial dimension.
    pub fn read(&self, read: &str, level: usize, ranges: &[u32], exact: bool) -> Result<JsValue, JsValue> {
        let ranges: Vec<(usize, usize)> = ranges.as_chunks().0.iter().map(|&[a, b]| (a as usize, b as usize)).collect();
        let NdArray { data, .. } = self.0.read(&json(read)?, level, &ranges, exact).map_err(js)?;
        Ok(typed(&data))
    }

    #[wasm_bindgen(js_name = isExact)]
    pub fn is_exact(&self, read: &str, level: usize) -> Result<bool, JsValue> {
        self.0.is_exact(&json(read)?, level).map_err(js)
    }

    pub fn grid(&self, dataset: &str, array: &str) -> Result<String, JsValue> {
        Ok(self.0.grid(dataset, array).map_err(js)?.to_string())
    }

    /// `{xy, ends, cell, hole, origin, bounds, cells}` (`session::Mesh`).
    pub fn cells(&self, dataset: &str, array: &str, level: usize, crs: Option<String>) -> Result<Object, JsValue> {
        let m = self.0.cells(dataset, array, level, crs.as_deref()).map_err(js)?;
        let o = Object::new();
        set(&o, "xy", &js_sys::Float32Array::from(&m.xy[..]));
        set(&o, "ends", &js_sys::Uint32Array::from(&m.ends[..]));
        set(&o, "cell", &js_sys::Uint32Array::from(&m.cell[..]));
        set(&o, "hole", &Uint8Array::from(&m.hole[..]));
        set(&o, "origin", &js_sys::Float64Array::from(&m.origin[..]));
        set(&o, "bounds", &m.bounds.map_or(JsValue::NULL, |b| js_sys::Float64Array::from(&b[..]).into()));
        set(&o, "cells", &(m.cells as f64).into());
        Ok(o)
    }

    pub fn ids(&self, dataset: &str, array: &str, level: usize) -> Result<JsValue, JsValue> {
        Ok(js_sys::BigInt64Array::from(&self.0.ids(dataset, array, level).map_err(js)?[..]).into())
    }

    /// An object of lists as JSON (`Session::attributes`).
    pub fn attributes(
        &self,
        dataset: &str,
        array: &str,
        level: usize,
        cells: Option<Vec<u32>>,
        columns: Option<Vec<String>>,
    ) -> Result<String, JsValue> {
        let cells: Option<Vec<usize>> = cells.map(|c| c.into_iter().map(|i| i as usize).collect());
        Ok(self.0.attributes(dataset, array, level, cells.as_deref(), columns.as_deref()).map_err(js)?.to_string())
    }

    /// `[low, high]`, or undefined without values.
    pub fn percentiles(&self, read: &str, low: f64, high: f64) -> Result<Option<Vec<f64>>, JsValue> {
        Ok(self.0.percentiles(&json(read)?, [low, high]).map_err(js)?.map(|p| p.to_vec()))
    }

    /// `[info as JSON, values]` (`session::Series`).
    pub fn series(&self, read: &str, dimension: &str, at: &[u32]) -> Result<Array, JsValue> {
        let at: Vec<usize> = at.iter().map(|&i| i as usize).collect();
        let s = self.0.series(&json(read)?, dimension, &at).map_err(js)?;
        Ok(Array::of2(&s.info.to_string().into(), &typed(&s.data)))
    }

    pub fn about(&self, dataset: &str, array: &str) -> Result<String, JsValue> {
        Ok(self.0.about(dataset, array).map_err(js)?.to_string())
    }

    pub fn storage(&self, read: &str) -> Result<String, JsValue> {
        Ok(self.0.storage(&json(read)?).map_err(js)?.to_string())
    }

    pub fn chunks(&self, read: &str, level: usize) -> Result<String, JsValue> {
        Ok(self.0.chunks(&json(read)?, level).map_err(js)?.to_string())
    }
}

/// `session::crs`.
#[wasm_bindgen]
pub fn crs(text: &str) -> String {
    session::crs(text).to_string()
}

/// `session::styles`.
#[wasm_bindgen]
pub fn styles(attrs: &str) -> Result<String, JsValue> {
    Ok(session::styles(&json(attrs)?).to_string())
}
