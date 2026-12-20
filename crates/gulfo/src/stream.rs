//! Sequential (non-seeking) reading of a Gulfo file or stream (SPEC §7): records are read in
//! order from any `Read` and turned into events as they arrive.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::sync::{Arc, RwLock};

use serde_json::Value;

use crate::array::Axis;
use crate::codecs::{Pipeline, decode, read_pipelines};
use crate::container::{
    HEADER_SIZE, RECORD_HEADER_SIZE, Source, TRAILER_MAGIC, TRAILER_SIZE, parse_chunk_payload, parse_slice_payload, unpack_header,
    unpack_record_header, zstd_decompress,
};
use crate::data::{DType, NdArray};
use crate::error::{Result, format_err};
use crate::file::{Grids, resolve_grid};
use crate::grid::Grid;
use crate::table::{self, Table};

/// What a stream holds, in record order.
pub enum Event {
    /// The grid (embedded, or resolved by fingerprint).
    Grid(Arc<Grid>),
    /// An array's schema (again when an axis is extended): its manifest entry and axes.
    Schema { name: String, meta: Value, axes: Vec<Axis> },
    /// Catalog rows of entries `start..`.
    Catalog { name: String, start: usize, rows: Table },
    /// A whole chunk. `start` is the index of its first element; entry and axis chunks are
    /// never trimmed, spatial edge chunks are. `data` is None when not decoding.
    Chunk { name: String, level: usize, coords: Vec<usize>, start: Vec<usize>, data: Option<NdArray> },
    /// Part of a chunk (SPEC §2.3): `data` replaces the box starting at `start` (absolute).
    Slice { name: String, level: usize, coords: Vec<usize>, start: Vec<usize>, data: Option<NdArray> },
    /// The end of the stream, with the last footer's manifest (None if it had no footer).
    End(Option<Value>),
}

/// The BLOB records seen so far, served by absolute offset, so that grid and axis
/// definitions decode exactly as from a random-access file.
#[derive(Default)]
struct BlobStore {
    recs: RwLock<Vec<(u64, Arc<[u8]>)>>,
}

impl Source for BlobStore {
    fn size(&self) -> u64 {
        self.recs.read().unwrap().last().map_or(0, |(o, r)| o + r.len() as u64)
    }

    fn read_at(&self, offset: u64, length: u64) -> Result<Vec<u8>> {
        let recs = self.recs.read().unwrap();
        let i = recs.partition_point(|(o, _)| *o <= offset);
        let Some((start, rec)) = i.checked_sub(1).map(|i| &recs[i]) else {
            return Err(format_err(format!("stream reference to offset {offset} before any BLOB")));
        };
        let rel = (offset - start) as usize;
        if rel as u64 + length > rec.len() as u64 {
            return Err(format_err(format!("stream reference to offset {offset} is not inside an earlier BLOB")));
        }
        Ok(rec[rel..rel + length as usize].to_vec())
    }
}

/// What chunk events need of a schema.
struct Schema {
    name: String,
    dtype: DType,
    chunks: Vec<usize>,
    pipelines: Vec<Pipeline>,
    /// Pipelines this reader can't decode, with the reason (SPEC §2.6).
    unsupported: BTreeMap<usize, String>,
}

/// Reads records from `r` strictly sequentially and yields `Event`s. A chunk key can appear
/// more than once (after appends), and slices write parts of chunks: apply chunk and slice
/// events in order. Grids referenced by fingerprint are resolved through `grids`.
pub struct StreamReader<R: Read> {
    r: R,
    /// A byte read ahead to see whether a footer is the last record.
    peeked: Option<u8>,
    pos: u64,
    blobs: Arc<BlobStore>,
    grids: Arc<Grids>,
    grid: Option<Arc<Grid>>,
    arrays: HashMap<u16, Schema>,
    decode: bool,
    started: bool,
    done: bool,
}

impl<R: Read> StreamReader<R> {
    /// A reader of `r`, decoding chunk data if `decode`.
    pub fn new(r: R, grids: Arc<Grids>, decode: bool) -> StreamReader<R> {
        StreamReader {
            r,
            peeked: None,
            pos: 0,
            blobs: Arc::default(),
            grids,
            grid: None,
            arrays: HashMap::new(),
            decode,
            started: false,
            done: false,
        }
    }

    /// Up to `n` bytes: fewer only at the end of the stream.
    fn read(&mut self, n: usize) -> Result<Vec<u8>> {
        let mut b = Vec::with_capacity(n);
        if n > 0
            && let Some(c) = self.peeked.take()
        {
            b.push(c);
        }
        (&mut self.r).take((n - b.len()) as u64).read_to_end(&mut b)?;
        Ok(b)
    }

    /// Whether nothing follows.
    fn at_end(&mut self) -> Result<bool> {
        if self.peeked.is_none() {
            let b = self.read(1)?;
            self.peeked = b.first().copied();
        }
        Ok(self.peeked.is_none())
    }

    fn schema(&self, id: u16, what: &str) -> Result<&Schema> {
        self.arrays.get(&id).ok_or_else(|| format_err(format!("{what} before its SCHM")))
    }

    fn decode_data(&self, s: &Schema, pipeline: usize, data: &[u8], shape: Vec<usize>) -> Result<Option<NdArray>> {
        if !self.decode {
            return Ok(None);
        }
        if let Some(why) = s.unsupported.get(&pipeline) {
            return Err(format_err(format!("array {:?}: pipeline {pipeline} uses a step this reader doesn't support: {why}", s.name)));
        }
        let p = s.pipelines.get(pipeline).ok_or_else(|| format_err(format!("array {:?} has no pipeline {pipeline}", s.name)))?;
        Ok(Some(NdArray { data: decode(data, p, s.dtype, &shape)?, shape }))
    }

    fn next_event(&mut self) -> Result<Event> {
        if !self.started {
            self.started = true;
            unpack_header(&self.read(HEADER_SIZE as usize)?)?;
            self.pos = HEADER_SIZE;
        }
        loop {
            let rh = self.read(RECORD_HEADER_SIZE as usize)?;
            if rh.is_empty() {
                return Ok(Event::End(None));
            }
            if rh.len() < RECORD_HEADER_SIZE as usize {
                return Err(format_err("truncated stream"));
            }
            let (rtype, n, crc) = unpack_record_header(&rh);
            if rtype == TRAILER_MAGIC[..4] || !rtype.iter().all(u8::is_ascii_alphabetic) {
                return Err(format_err(format!("bad record type at offset {}", self.pos)));
            }
            let payload = self.read(usize::try_from(n).map_err(|_| format_err("record too large"))?)?;
            if (payload.len() as u64) < n {
                return Err(format_err("truncated stream"));
            }
            if crc32fast::hash(&payload) != crc {
                return Err(format_err(format!("CRC mismatch in {:?} record at {}", String::from_utf8_lossy(&rtype), self.pos)));
            }
            let at = self.pos;
            self.pos += RECORD_HEADER_SIZE + n;
            match &rtype {
                b"BLOB" => {
                    let mut rec = rh;
                    rec.extend_from_slice(&payload);
                    self.blobs.recs.write().unwrap().push((at, rec.into()));
                }
                b"GRID" => {
                    let src: Arc<dyn Source> = self.blobs.clone();
                    let g = resolve_grid(&serde_json::from_slice(&payload)?, &src, &self.grids)?;
                    self.grid = Some(g.clone());
                    return Ok(Event::Grid(g));
                }
                b"SCHM" => {
                    let meta: Value = serde_json::from_slice(&payload)?;
                    let name = meta.get("name").and_then(Value::as_str).ok_or_else(|| format_err("schema has no name"))?.to_string();
                    let id = meta.get("id").and_then(Value::as_u64).and_then(|i| u16::try_from(i).ok());
                    let id = id.ok_or_else(|| format_err(format!("schema of {name:?} has no id")))?;
                    if meta.get("shared_chunks").and_then(Value::as_bool) == Some(true) {
                        return Err(format_err(format!("array {name:?} has shared chunks, which a stream reader can't place (SPEC §4.6)")));
                    }
                    let dtype = DType::parse(meta.get("dtype").and_then(Value::as_str).unwrap_or_default())?;
                    let chunks = meta
                        .get("chunks")
                        .and_then(Value::as_array)
                        .ok_or_else(|| format_err(format!("schema of {name:?} has no chunks")))?
                        .iter()
                        .map(|c| c.as_u64().map(|c| c as usize).ok_or_else(|| format_err("bad chunk size")))
                        .collect::<Result<Vec<_>>>()?;
                    let (pipelines, unsupported) = read_pipelines(meta.get("pipelines"), dtype)?;
                    let axes = meta
                        .get("axes")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or_default()
                        .iter()
                        .map(|a| Axis::read(a, &*self.blobs))
                        .collect::<Result<Vec<_>>>()?;
                    self.arrays.insert(id, Schema { name: name.clone(), dtype, chunks, pipelines, unsupported });
                    return Ok(Event::Schema { name, meta, axes });
                }
                b"CATL" => {
                    if payload.len() < 10 {
                        return Err(format_err("truncated CATL record"));
                    }
                    let id = u16::from_le_bytes([payload[0], payload[1]]);
                    let start = u64::from_le_bytes(payload[2..10].try_into().unwrap()) as usize;
                    let name = self.schema(id, "CATL")?.name.clone();
                    return Ok(Event::Catalog { name, start, rows: table::decode(&payload[10..])? });
                }
                b"CHNK" => {
                    let (key, pidx, data) = parse_chunk_payload(&payload)?;
                    let s = self.schema(key.array_id, "CHNK")?;
                    let grid = self.grid.as_ref().ok_or_else(|| format_err("CHNK before the GRID"))?;
                    let level = key.level as usize;
                    let coords: Vec<usize> = key.coords.iter().map(|&c| c as usize).collect();
                    let (start, shape) = chunk_box(s, grid, level, &coords)?;
                    let data = self.decode_data(s, pidx, data, shape)?;
                    return Ok(Event::Chunk { name: s.name.clone(), level, coords, start, data });
                }
                b"SLCE" => {
                    let p = parse_slice_payload(&payload)?;
                    let s = self.schema(p.key.array_id, "SLCE")?;
                    let grid = self.grid.as_ref().ok_or_else(|| format_err("SLCE before the GRID"))?;
                    let coords: Vec<usize> = p.key.coords.iter().map(|&c| c as usize).collect();
                    let (c0, cshape) = chunk_box(s, grid, p.key.level as usize, &coords)?;
                    p.check_box(&cshape)?;
                    let start = c0.iter().zip(&p.box_start).map(|(c, b)| c + b).collect();
                    let data = self.decode_data(s, p.pipeline, p.data, p.box_shape.clone())?;
                    return Ok(Event::Slice { name: s.name.clone(), level: p.key.level as usize, coords, start, data });
                }
                b"FOOT" => {
                    let man: Value = serde_json::from_slice(&zstd_decompress(&payload)?)?;
                    // a footer is a commit point; later records may follow (appends)
                    self.pos += self.read(TRAILER_SIZE as usize)?.len() as u64;
                    if self.at_end()? {
                        return Ok(Event::End(Some(man)));
                    }
                }
                _ => {} // unknown record types are skipped (SPEC §2.2)
            }
        }
    }
}

/// Start and shape of chunk `coords` of level `level`: entry and axis chunks are full size,
/// spatial edge chunks are trimmed (SPEC §2.3).
fn chunk_box(s: &Schema, grid: &Grid, level: usize, coords: &[usize]) -> Result<(Vec<usize>, Vec<usize>)> {
    if coords.len() != s.chunks.len() {
        return Err(format_err(format!("chunk key of {:?} has {} coordinates", s.name, coords.len())));
    }
    if level > grid.levels() {
        return Err(format_err(format!("chunk key of {:?} has level {level}", s.name)));
    }
    let spatial = grid.spatial_shape(level);
    let k = s.chunks.len().checked_sub(spatial.len()).ok_or_else(|| format_err(format!("array {:?} has too few chunk sizes", s.name)))?;
    let start: Vec<usize> = coords.iter().zip(&s.chunks).map(|(c, n)| c * n).collect();
    let shape: Vec<usize> =
        (0..s.chunks.len()).map(|d| if d < k { s.chunks[d] } else { s.chunks[d].min(spatial[d - k].saturating_sub(start[d])) }).collect();
    Ok((start, shape))
}

impl<R: Read> Iterator for StreamReader<R> {
    type Item = Result<Event>;

    fn next(&mut self) -> Option<Result<Event>> {
        if self.done {
            return None;
        }
        let ev = self.next_event();
        self.done = matches!(ev, Ok(Event::End(_)) | Err(_));
        Some(ev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_store_serves_offsets_inside_blobs() {
        let s = BlobStore::default();
        s.recs.write().unwrap().push((64, vec![1, 2, 3, 4].into()));
        s.recs.write().unwrap().push((100, vec![5, 6].into()));
        assert_eq!(s.read_at(65, 2).unwrap(), vec![2, 3]);
        assert_eq!(s.read_at(100, 2).unwrap(), vec![5, 6]);
        assert!(s.read_at(10, 1).is_err());
        assert!(s.read_at(66, 4).is_err());
    }
}
