//! Compaction (SPEC §4.2, §4.3): reclaim dead space and merge slices into chunks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use sha2::{Digest, Sha256};

use serde_json::{Map, Value};

use crate::array::{Array, Page, StatWords, covers, write_page};
use crate::codecs::{self, Selection, encode_best};
use crate::container::{
    HEADER_SIZE, RECORD_HEADER_SIZE, Ref, Source, TRAILER_SIZE, Writer, chunk_payload, dumps, parse_chunk_payload, read_typed,
    replay_journal, unpack_record_header,
};
use crate::error::{Result, format_err, value_err};
use crate::file::{File, Grids, iter_refs, map_refs};

/// One entry chunk's index page as the rewrite builds it: the settled page, its new chunk
/// table and its remaining slice rows.
type PageState = (Page, Vec<u64>, Vec<i64>);
/// An entry chunk's chunk-table and slice-table records that stay where they are.
type Keep = (Option<Ref>, Option<Ref>);

/// Which chunks with slices compaction merges into single chunk records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Merge {
    /// Every chunk that has slices: for when a run is complete.
    All,
    /// None.
    None,
    /// Chunks whose slices cover the whole chunk: for compacting in the middle of a run
    /// (chunks still filling keep their slices, so each chunk is merged once).
    Full,
}

/// Sizes before and after a compaction, and the bytes it wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactStats {
    pub size_before: u64,
    pub size_after: u64,
    pub rewritten: u64,
}

/// Options of a compaction (`compact_opts`).
#[derive(Clone, Copy, Debug)]
pub struct CompactOptions {
    /// Threads that rebuild merged chunks.
    pub workers: usize,
    /// Fewer chunks in flight if needed to stay within this many bytes (see
    /// `File::set_max_memory`).
    pub max_memory: Option<u64>,
    /// Copies only: write the chunks of each level spatial-major, so a time series at one
    /// place across every entry reads adjacent records (SPEC §4.3).
    pub spatial_major: bool,
    /// Copies only: give chunks of an array level with the same shape, pipeline and bytes one
    /// shared record, and set `shared_chunks` on every array (SPEC §4.6). Stream readers
    /// can't read such arrays.
    pub share_chunks: bool,
}

impl Default for CompactOptions {
    fn default() -> Self {
        CompactOptions { workers: crate::pool::default_workers(), max_memory: None, spatial_major: false, share_chunks: false }
    }
}

/// A hinted pipeline is kept unless its bytes per value exceed the hint's by this factor.
const HINT_SLACK: f64 = 1.25;

static PIPELINE_HINTS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Turn pipeline reuse from the neighbouring chunk on or off for this process (on by default),
/// so benchmarks can measure what it saves.
#[doc(hidden)]
pub fn set_pipeline_hints(on: bool) {
    PIPELINE_HINTS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// (offset, length, type) of every record up to `end`; a FOOT's trailer is folded in.
/// A merged chunk: (key in its page, coords, (pipeline, bytes) or None if all fill).
type Rebuilt = (usize, Vec<usize>, Option<(usize, Vec<u8>)>, StatWords);

fn records(src: &dyn Source, end: u64) -> Result<Vec<(u64, u64, [u8; 4])>> {
    let (mut pos, mut out) = (HEADER_SIZE, Vec::new());
    while pos < end {
        let (t, n, _) = unpack_record_header(&src.read_at(pos, RECORD_HEADER_SIZE)?);
        let ln = RECORD_HEADER_SIZE + n + if &t == b"FOOT" { TRAILER_SIZE } else { 0 };
        out.push((pos, ln, t));
        pos += ln;
    }
    Ok(out)
}

/// Page-local keys (sorted) of the chunks in settled page `p` whose slices are merged.
fn merge_keys(a: &Array, level: usize, e: usize, p: &Page, shape: &[usize], merge: Merge) -> Vec<usize> {
    if merge == Merge::None || p.rows.is_empty() {
        return Vec::new();
    }
    let keys = p.keys(shape);
    let mut uniq = keys.clone();
    uniq.dedup(); // rows are sorted by key
    if merge == Merge::All {
        return uniq;
    }
    let (nd, w) = (a.chunks.len(), p.width());
    uniq.into_iter()
        .filter(|&k| {
            let boxes: Vec<(Vec<usize>, Vec<usize>)> = keys
                .iter()
                .enumerate()
                .filter(|(_, x)| **x == k)
                .map(|(i, _)| {
                    let r = &p.rows[i * w..(i + 1) * w];
                    (r[nd..2 * nd].iter().map(|&x| x as usize).collect(), r[2 * nd..3 * nd].iter().map(|&x| x as usize).collect())
                })
                .collect();
            let mut coords = vec![e];
            coords.extend(unravel(k, shape));
            covers(&boxes, &a.chunk_shape(&coords, level), 1 << 20)
        })
        .collect()
}

fn unravel(mut k: usize, shape: &[usize]) -> Vec<usize> {
    let mut out = vec![0; shape.len()];
    for i in (0..shape.len()).rev() {
        out[i] = k % shape[i].max(1);
        k /= shape[i].max(1);
    }
    out
}

fn ravel(at: &[usize], shape: &[usize]) -> usize {
    at.iter().zip(shape).fold(0, |acc, (a, s)| acc * s + a)
}

/// Pages of one array level, settled.
fn pages(a: &Array, level: usize) -> Result<Vec<Page>> {
    (0..a.n_chunks(level)[0]).map(|e| a.with_page(level, e, true, |p| p.clone())).collect()
}

struct Plan {
    manifest: Value,
    recs: Vec<(u64, u64, [u8; 4])>,
    live: Vec<bool>,
    end: u64,
    pages: HashSet<u64>,
    /// (array, level, entry chunk) -> merged keys
    merge_keys: HashMap<(usize, usize, usize), Vec<usize>>,
    pending: bool,
}

/// Classify records as live or dead. Live: BLOBs the manifest references (except the page
/// directories, which are always rewritten), index pages, chunks the pages reference,
/// pending slices, and the stream-order GRID/SCHM/CATL records. A chunk that `merge` selects
/// is rebuilt, so its old CHNK and its SLCEs count as dead.
fn plan(s: &File, merge: Merge) -> Result<Plan> {
    let man = s.manifest.clone();
    let end = s.footer.offset + s.footer.length + TRAILER_SIZE;
    let mut refs = Vec::new();
    iter_refs(&man["grid"], &mut refs);
    iter_refs(&man["crosswalk"], &mut refs);
    let (mut chunks, mut slices, mut pgs, mut mks) = (HashSet::new(), HashSet::new(), HashSet::new(), HashMap::new());
    for (ai, a) in s.arrays.iter().enumerate() {
        let mut m = man["arrays"][&a.name].clone();
        if let Some(o) = m.as_object_mut() {
            o.remove("index");
        }
        iter_refs(&m, &mut refs);
        for lv in 0..=a.levels {
            let d = a.directory(lv)?;
            for r in d.chunks_exact(4 + a.k()) {
                if r[1] > 0 {
                    pgs.insert(r[0] as u64);
                }
                if r[3] > 0 {
                    pgs.insert(r[2] as u64);
                }
            }
            let shape: Vec<usize> = a.n_chunks(lv)[1..].to_vec();
            for (e, p) in pages(a, lv)?.iter().enumerate() {
                let mk = merge_keys(a, lv, e, p, &shape, merge);
                let mset: HashSet<usize> = mk.iter().copied().collect();
                for (i, x) in p.c.as_chunks::<2>().0.iter().enumerate() {
                    if x[1] > 0 && !mset.contains(&i) {
                        chunks.insert(x[0]);
                    }
                }
                let w = p.width();
                for (r, k) in p.rows.chunks_exact(w).zip(p.keys(&shape)) {
                    if !mset.contains(&k) {
                        slices.insert(r[w - 2] as u64);
                    }
                }
                mks.insert((ai, lv, e), mk);
            }
        }
    }
    let blobs: HashSet<u64> = refs.iter().map(|r| r.offset).collect();
    let recs = records(&**s.source(), end)?;
    let live = recs
        .iter()
        .map(|(o, _, t)| match t {
            b"GRID" | b"SCHM" | b"CATL" => true,
            b"BLOB" => blobs.contains(o) || pgs.contains(o),
            b"CHNK" => chunks.contains(o),
            b"SLCE" => slices.contains(o),
            _ => false,
        })
        .collect();
    let pending = mks.values().any(|k: &Vec<usize>| !k.is_empty());
    Ok(Plan { manifest: man, recs, live, end, pages: pgs, merge_keys: mks, pending })
}

/// For a chunk merged with ranked selection: (pipeline index, bytes per value) of the chunk
/// before it along the array's time-like axis, if that one is stored and not being merged
/// too. Neighbours along time are encoded best by the same pipeline almost always.
fn hint(
    src: &dyn Source,
    a: &Array,
    level: usize,
    p: &Page,
    coords: &[usize],
    merged: &HashSet<usize>,
    shape: &[usize],
) -> Result<Option<(usize, f64)>> {
    let Some(j) = a.delta_axis() else { return Ok(None) };
    if coords[j] == 0 {
        return Ok(None);
    }
    let mut prev = coords[1..].to_vec();
    prev[j - 1] -= 1;
    let k = ravel(&prev, shape);
    if merged.contains(&k) {
        return Ok(None);
    }
    let (off, ln) = (p.c[2 * k], p.c[2 * k + 1]);
    if ln == 0 {
        return Ok(None);
    }
    let b = src.read_at(off + RECORD_HEADER_SIZE + 4 + 4 * coords.len() as u64, 1)?;
    let i = *b.first().ok_or_else(|| format_err("truncated chunk record"))? as usize;
    if i >= a.pipelines.as_ref().map_or(0, Vec::len) {
        return Ok(None);
    }
    let mut pc = vec![coords[0]];
    pc.extend(&prev);
    let n: usize = a.chunk_shape(&pc, level).iter().product();
    Ok(Some((i, ln as f64 / n as f64)))
}

/// Write every live record at or after `cut` to `w` and commit a new manifest. Records
/// before `cut` stay where they are. Stream order is kept: GRID after its BLOBs, a current
/// SCHM (after its axis BLOBs) before the array's chunks; chunks follow in index order, then
/// the remaining slices, then the metadata an open needs, then the footer (SPEC §2.4).
fn rewrite(s: &File, plan: &Plan, cut: u64, w: &Writer, opts: &CompactOptions) -> Result<()> {
    let src = &**s.source();
    let mut moved: HashMap<u64, Ref> = HashMap::new();
    let copy = |moved: &mut HashMap<u64, Ref>, off: u64, ln: u64| -> Result<Ref> {
        if let Some(r) = moved.get(&off) {
            return Ok(*r);
        }
        let r = w.write_raw(&src.read_at(off, ln)?)?;
        moved.insert(off, r);
        Ok(r)
    };
    let remap = |moved: &HashMap<u64, Ref>, v: &Value| -> Result<Value> {
        map_refs(v, &mut |r| {
            if r.offset < cut {
                return Ok(r.to_json());
            }
            moved.get(&r.offset).map(|m| m.to_json()).ok_or_else(|| format_err(format!("record at {} was not copied", r.offset)))
        })
    };
    let by_off: HashMap<u64, u64> = plan.recs.iter().map(|(o, l, _)| (*o, *l)).collect();
    let mut schm_done = HashSet::new();
    for (&(off, ln, t), &live) in plan.recs.iter().zip(&plan.live) {
        if off < cut || !live || &t == b"CHNK" || (&t == b"BLOB" && plan.pages.contains(&off)) {
            continue; // chunks and index pages are written below
        }
        match &t {
            b"BLOB" => {
                copy(&mut moved, off, ln)?;
            }
            b"CATL" => {
                w.write_raw(&src.read_at(off, ln)?)?;
            }
            b"GRID" => {
                let g: Value = serde_json::from_slice(&read_typed(src, Ref::new(off, ln), b"GRID")?)?;
                w.write_record(b"GRID", &dumps(&remap(&moved, &g)?))?;
            }
            b"SCHM" => {
                let sc: Value = serde_json::from_slice(&read_typed(src, Ref::new(off, ln), b"SCHM")?)?;
                let name = sc.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                let Some(a) = s.array(&name) else { continue };
                if !schm_done.insert(name.clone()) {
                    continue; // superseded by the current schema, already written
                }
                for ax in &a.axes {
                    for r in [ax.values_ref, ax.bounds_ref].into_iter().flatten().filter(|r| r.offset >= cut) {
                        copy(&mut moved, r.offset, r.length)?;
                    }
                }
                let mut m = remap(&moved, &a.meta_json(true))?;
                m["name"] = Value::String(name);
                if opts.share_chunks {
                    // the stream order puts the SCHM before the chunks it would share (SPEC §4.6)
                    m["shared_chunks"] = Value::Bool(true);
                }
                w.write_record(b"SCHM", &dumps(&m))?;
            }
            _ => {}
        }
    }
    // chunks of every level; chunks selected for merging are rebuilt (base + slices, every
    // pipeline) after the copied chunks of their entry chunk (§4.2). One pool rebuilds the
    // chunks of every page, level and array, so small levels don't leave workers idle; its
    // ordered sink copies a page's other chunks and then writes its rebuilt ones, in page order
    struct PageJob<'p> {
        ai: usize,
        lv: usize,
        e: usize,
        p: Page,
        merged: &'p [usize],
        mset: HashSet<usize>,
        shape: Vec<usize>,
    }
    // Copy(page, chunk): copy the page's chunk, or all its chunks that aren't merged
    enum Job {
        Copy(usize, Option<usize>),
        Chunk(usize, usize, Vec<usize>, Option<Ref>),
    }
    enum Done {
        Copy(usize, Option<usize>),
        Chunk(usize, Rebuilt),
    }
    let mut todo: Vec<PageJob> = Vec::new();
    for (ai, a) in s.arrays.iter().enumerate() {
        for lv in 0..=a.levels {
            let shape: Vec<usize> = a.n_chunks(lv)[1..].to_vec();
            for (e, p) in pages(a, lv)?.into_iter().enumerate() {
                let merged = plan.merge_keys[&(ai, lv, e)].as_slice();
                if !merged.is_empty() && a.pipelines.is_none() {
                    return Err(format_err(format!("array {:?} has no pipelines", a.name)));
                }
                todo.push(PageJob { ai, lv, e, p, merged, mset: merged.iter().copied().collect(), shape: shape.clone() });
            }
        }
    }
    let mut cs: Vec<Vec<u64>> = todo.iter().map(|j| j.p.c.clone()).collect();
    let mut sts: Vec<Vec<i64>> = todo.iter().map(|j| j.p.cs.clone()).collect();
    let rebuild = |job: Job| -> Result<Done> {
        let (pi, k, coords, base) = match job {
            Job::Copy(pi, k) => return Ok(Done::Copy(pi, k)),
            Job::Chunk(pi, k, coords, base) => (pi, k, coords, base),
        };
        let j = &todo[pi];
        let (a, lv, p) = (&s.arrays[j.ai], j.lv, &j.p);
        let pipelines = a.pipelines.as_deref().unwrap_or_default(); // checked above
        let block = a.assemble(&coords, lv, base, &p.slices(&coords), None)?;
        if a.is_all_fill(&block) {
            return Ok(Done::Chunk(pi, (k, coords, None, [0, 0, 0])));
        }
        let st = a.chunk_stats(&block, &coords, lv)?;
        if a.codec_selection == Selection::Ranked
            && PIPELINE_HINTS.load(std::sync::atomic::Ordering::Relaxed)
            && let Some((i, per_value)) = hint(src, a, lv, p, &coords, &j.mset, &j.shape)?
            && !(w.core_only() && codecs::uses_extension(&pipelines[i]))
            && let Some(b) = codecs::encode(&block.data, &block.shape, &pipelines[i])?
            && b.len() as f64 <= HINT_SLACK * per_value * block.len() as f64
        {
            return Ok(Done::Chunk(pi, (k, coords, Some((i, b)), st)));
        }
        Ok(Done::Chunk(
            pi,
            (k, coords, Some(encode_best(&block.data, &block.shape, pipelines, a.codec_selection, a.fallback(), w.core_only())?), st),
        ))
    };
    // with `share`: (array, level, chunk shape, digest of pipeline and bytes) -> record written
    let mut seen: HashMap<(usize, usize, Vec<usize>, [u8; 32]), Ref> = HashMap::new();
    let digest = |i: u8, b: &[u8]| -> [u8; 32] { Sha256::new().chain_update([i]).chain_update(b).finalize().into() };
    let coords_of = |j: &PageJob, k: usize| -> Vec<usize> {
        let mut coords = vec![j.e];
        coords.extend(unravel(k, &j.shape));
        coords
    };
    let sink = |done: Done| -> Result<()> {
        match done {
            Done::Copy(pi, which) => {
                let j = &todo[pi];
                let (c, mset) = (&mut cs[pi], &j.mset);
                let range = match which {
                    Some(i) => i..i + 1,
                    None => 0..c.len() / 2,
                };
                for i in range {
                    if c[2 * i + 1] > 0 && c[2 * i] >= cut && !mset.contains(&i) {
                        let off = c[2 * i];
                        let ln = by_off.get(&off).copied().unwrap_or(c[2 * i + 1]);
                        let r = if opts.share_chunks && !moved.contains_key(&off) {
                            let bytes = src.read_at(off, ln)?;
                            let (_, pidx, data) = parse_chunk_payload(&bytes[RECORD_HEADER_SIZE as usize..])?;
                            let key = (j.ai, j.lv, s.arrays[j.ai].chunk_shape(&coords_of(j, i), j.lv), digest(pidx as u8, data));
                            match seen.get(&key) {
                                Some(&r) => {
                                    moved.insert(off, r);
                                    r
                                }
                                None => {
                                    let r = w.write_raw(&bytes)?;
                                    moved.insert(off, r);
                                    seen.insert(key, r);
                                    r
                                }
                            }
                        } else {
                            copy(&mut moved, off, ln)?
                        };
                        c[2 * i] = r.offset;
                        c[2 * i + 1] = r.length;
                    }
                }
            }
            Done::Chunk(pi, (k, coords, enc, st)) => {
                let (ai, lv) = (todo[pi].ai, todo[pi].lv);
                let a = &s.arrays[ai];
                let r = match enc {
                    None => Ref::new(0, 0),
                    Some((i, b)) => {
                        let key = opts.share_chunks.then(|| (ai, lv, a.chunk_shape(&coords, lv), digest(i as u8, &b)));
                        match key.as_ref().and_then(|key| seen.get(key)) {
                            Some(&r) => r,
                            None => {
                                let c32: Vec<u32> = coords.iter().map(|&x| x as u32).collect();
                                let r = w.write_record(b"CHNK", &chunk_payload(a.id, lv as u8, &c32, i as u8, &b))?;
                                if let Some(key) = key {
                                    seen.insert(key, r);
                                }
                                r
                            }
                        }
                    }
                };
                cs[pi][2 * k] = r.offset;
                cs[pi][2 * k + 1] = r.length;
                sts[pi][3 * k..3 * k + 3].copy_from_slice(&st);
            }
        }
        Ok(())
    };
    // a merge holds about 8 chunks' worth (base, slices, every candidate pipeline)
    let workers = s.arrays.iter().map(|a| a.workers).max().unwrap_or(1);
    let item = todo.iter().map(|j| 8 * s.arrays[j.ai].chunk_bytes()).max().unwrap_or(1);
    // merged chunks are not copied, so their refs are unchanged
    let merge_job = |pi: usize, k: usize| {
        let (j, c) = (&todo[pi], &todo[pi].p.c);
        Job::Chunk(pi, k, coords_of(j, k), (c[2 * k + 1] != 0).then(|| Ref::new(c[2 * k], c[2 * k + 1])))
    };
    crate::pool::ordered(crate::pool::lanes(workers, s.max_memory(), item), rebuild, sink, |push| {
        if !opts.spatial_major {
            for (pi, j) in todo.iter().enumerate() {
                push(Job::Copy(pi, None))?;
                for &k in j.merged {
                    push(merge_job(pi, k))?;
                }
            }
            return Ok(());
        }
        // spatial-major (SPEC §4.3): per level, for each spatial chunk, every entry chunk and
        // named-axis chunk, with merged chunks in their places
        let mut at = 0;
        while at < todo.len() {
            let (ai, lv) = (todo[at].ai, todo[at].lv);
            let end = at + todo[at..].iter().take_while(|j| j.ai == ai && j.lv == lv).count();
            let k = s.arrays[ai].k();
            let pshape = &todo[at].p.pshape;
            let (named, spatial): (usize, usize) = (pshape[..k].iter().product(), pshape[k..].iter().product());
            for sp in 0..spatial {
                for (pi, job) in todo.iter().enumerate().take(end).skip(at) {
                    for n in 0..named {
                        let i = n * spatial + sp;
                        push(if job.mset.contains(&i) { merge_job(pi, i) } else { Job::Copy(pi, Some(i)) })?;
                    }
                }
            }
            at = end;
        }
        Ok(())
    })?;
    let mut out: Vec<Vec<Vec<PageState>>> = s.arrays.iter().map(|a| (0..=a.levels).map(|_| Vec::new()).collect()).collect();
    for ((mut j, c), st) in todo.into_iter().zip(cs).zip(sts) {
        j.p.cs = st;
        let rows = if j.merged.is_empty() {
            j.p.rows.clone()
        } else {
            let wd = j.p.width();
            j.p.rows.chunks_exact(wd).zip(j.p.keys(&j.shape)).filter(|(_, k)| !j.mset.contains(k)).flat_map(|(r, _)| r.to_vec()).collect()
        };
        out[j.ai][j.lv].push((j.p, c, rows));
    }
    // then the remaining slices of every level: what is still filling goes last, so the next
    // compaction's tail can start after the chunks written now
    let mut keeps: Vec<Vec<Vec<Keep>>> = Vec::new();
    for (ai, levels) in out.iter_mut().enumerate() {
        let a = &s.arrays[ai];
        let mut kl = Vec::new();
        for (lv, per) in levels.iter_mut().enumerate() {
            let d = a.directory(lv)?;
            let wd = 4 + a.k();
            let mut kp = Vec::new();
            for (e, (p, c, rows)) in per.iter_mut().enumerate() {
                let w2 = p.width();
                for r in rows.chunks_exact_mut(w2) {
                    if r[w2 - 2] as u64 >= cut {
                        let nr = copy(&mut moved, r[w2 - 2] as u64, r[w2 - 1] as u64)?;
                        r[w2 - 2] = nr.offset as i64;
                        r[w2 - 1] = nr.length as i64;
                    }
                }
                // a page that is unchanged and before the cut stays where it is
                let row: Vec<i64> = d.get(e * wd..(e + 1) * wd).map_or(vec![0; wd], <[i64]>::to_vec);
                let kc = (row[1] != 0 && (row[0] as u64) < cut && *c == p.c).then(|| Ref::new(row[0] as u64, row[1] as u64));
                let ks = (row[3] != 0 && (row[2] as u64) < cut && *rows == p.rows).then(|| Ref::new(row[2] as u64, row[3] as u64));
                kp.push((kc, ks));
            }
            kl.push(kp);
        }
        keeps.push(kl);
    }
    // every changed index page, then the open block (SPEC §2.4)
    let mut pages = Vec::new();
    for (ai, a) in s.arrays.iter().enumerate() {
        let mut per = Vec::new();
        for lv in 0..=a.levels {
            let d = a.directory(lv)?;
            let wd = 4 + a.k();
            let mut rows = BTreeMap::new();
            for (e, (p, c, r)) in out[ai][lv].iter().enumerate() {
                let (kc, ks) = keeps[ai][lv][e];
                let counts: &[i64] = if kc.is_some() { &d[e * wd + 4..(e + 1) * wd] } else { &[] };
                rows.insert(e, write_page(w, a.dtype, c, &p.cs, &p.pshape, r, a.k(), (kc, ks), counts)?);
            }
            per.push(rows);
        }
        pages.push(per);
    }
    w.begin_open_block();
    let man = &plan.manifest;
    let mut arrays = Map::new();
    for ((a, per), src_meta) in s.arrays.iter().zip(pages).zip(s.arrays.iter().map(|a| &man["arrays"][&a.name])) {
        let fresh = |v: &Value| -> Result<Value> {
            let r = Ref::from_json(v)?;
            Ok(w.write_raw(&src.read_at(r.offset, r.length)?)?.to_json())
        };
        let mut m = src_meta.clone();
        if let Some(axes) = m.get_mut("axes").and_then(Value::as_array_mut) {
            for ax in axes {
                for key in ["values", "bounds"] {
                    if ax.get(key).is_some_and(|v| !v.is_null()) {
                        ax[key] = fresh(&ax[key])?;
                    }
                }
            }
        }
        for key in ["catalog", "coverage"] {
            if src_meta.get(key).is_some_and(|v| !v.is_null()) {
                m[key] = fresh(&src_meta[key])?;
            }
        }
        if opts.share_chunks {
            m["shared_chunks"] = Value::Bool(true);
        }
        let index = per.into_iter().enumerate().map(|(lv, rows)| Ok(a.commit_level(w, lv, rows)?.to_json())).collect::<Result<Vec<_>>>()?;
        m["index"] = Value::Array(index);
        arrays.insert(a.name.clone(), m);
    }
    let mut man = man.clone();
    if man.get("crosswalk").is_some() {
        man["crosswalk"] = remap(&moved, &man["crosswalk"])?;
    }
    man["grid"] = remap(&moved, &man["grid"])?;
    man["arrays"] = Value::Object(arrays);
    // a compaction is a commit: same file, next generation (SPEC §2.4)
    crate::file::Identity::from_manifest(&man).stamp(&mut man, crate::file::SOFTWARE);
    w.commit(&man)?;
    Ok(())
}

/// Reclaim dead space (SPEC §4.3) and merge pending slices into single chunk records (§4.2).
///
/// Without `dst`, works in place and rewrites only the tail of the file: everything from the
/// first dead record past `slack` (a fraction of the live bytes that may stay dead) onward.
/// Live records before that point keep their offsets. The new tail goes to a journal first,
/// so an interrupted compaction is finished by the next open. Readers must not have the file
/// open meanwhile. With `dst`, writes a fully compacted copy and leaves `src` alone.
pub fn compact(src: impl AsRef<Path>, dst: Option<&Path>, slack: f64, merge: Merge, grids: &Grids) -> Result<CompactStats> {
    compact_with(src, dst, slack, merge, grids, crate::pool::default_workers(), None)
}

/// `compact`, rebuilding merged chunks on `workers` threads with fewer in flight if needed to
/// stay within `max_memory` bytes (see `File::set_max_memory`). The output is the same.
pub fn compact_with(
    src: impl AsRef<Path>,
    dst: Option<&Path>,
    slack: f64,
    merge: Merge,
    grids: &Grids,
    workers: usize,
    max_memory: Option<u64>,
) -> Result<CompactStats> {
    compact_opts(src, dst, slack, merge, grids, &CompactOptions { workers, max_memory, ..Default::default() })
}

/// `compact` with options; the layout options need `dst`.
pub fn compact_opts(
    src: impl AsRef<Path>,
    dst: Option<&Path>,
    slack: f64,
    merge: Merge,
    grids: &Grids,
    opts: &CompactOptions,
) -> Result<CompactStats> {
    if dst.is_none() && (opts.spatial_major || opts.share_chunks) {
        return Err(value_err("spatial-major order and shared chunks are for copy compactions"));
    }
    compact_inner(src.as_ref(), dst, slack, merge, grids, opts, true)
}

/// An in-place compaction that stops once its journal is complete, before replaying it: the
/// state a crash at that point leaves (SPEC §4.3). For building test files.
#[doc(hidden)]
pub fn compact_journal_only(src: impl AsRef<Path>, slack: f64, merge: Merge, grids: &Grids) -> Result<CompactStats> {
    compact_inner(src.as_ref(), None, slack, merge, grids, &CompactOptions::default(), false)
}

fn compact_inner(
    src: &Path,
    dst: Option<&Path>,
    slack: f64,
    merge: Merge,
    grids: &Grids,
    opts: &CompactOptions,
    replay: bool,
) -> Result<CompactStats> {
    // a copy only reads `src` (through any journal); an in-place compaction locks it, which
    // finishes an interrupted one first
    let lock = if dst.is_none() { Some(std::sync::Arc::new(crate::container::WriteLock::acquire(src, false)?)) } else { None };
    let mut s = File::open(src, grids)?;
    s.check_writable()?;
    s.set_workers(opts.workers);
    s.set_max_memory(opts.max_memory);
    let plan = plan(&s, merge)?;
    let size = s.source().size();
    let (w, cut) = match dst {
        Some(d) => (Writer::create(d, false)?, HEADER_SIZE),
        None => {
            let live_bytes: u64 = plan.recs.iter().zip(&plan.live).filter(|(_, l)| **l).map(|(r, _)| r.1).sum();
            let budget = slack * live_bytes as f64;
            let (mut dead, mut cut, mut run) = (0u64, None, None);
            for (&(off, ln, _), &live) in plan.recs.iter().zip(&plan.live) {
                if live {
                    run = None;
                    continue;
                }
                let start = *run.get_or_insert(off); // start of this unbroken run of dead records
                dead += ln;
                if dead as f64 > budget {
                    cut = Some(start); // dead records right before the cut cost nothing to reclaim
                    break;
                }
            }
            if cut.is_none() && plan.pending {
                // nothing worth moving, but merged chunks go at the end, over any dead records ending the file
                cut = Some(run.unwrap_or(plan.end));
            }
            let Some(cut) = cut else {
                if plan.end < size {
                    std::fs::OpenOptions::new().write(true).open(src)?.set_len(plan.end)?;
                }
                return Ok(CompactStats { size_before: size, size_after: plan.end, rewritten: 0 });
            };
            (Writer::tail(src, cut, lock.clone().unwrap())?, cut)
        }
    };
    // a file whose pipelines avoid extension steps stays readable by core readers (SPEC §5)
    w.set_core_only(!s.arrays.iter().flat_map(|a| a.pipelines.iter().flatten()).any(codecs::uses_extension));
    rewrite(&s, &plan, cut, &w, opts)?;
    let after = w.pos();
    drop(w);
    drop(s);
    if dst.is_none() && replay {
        replay_journal(src, false)?; // we have just written it, and still hold the lock
    }
    drop(lock);
    Ok(CompactStats { size_before: size, size_after: after, rewritten: after - cut })
}
