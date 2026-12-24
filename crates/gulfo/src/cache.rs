//! A process-wide cache of decoded chunks, so that reads touching the same chunks again (a
//! cell's series after its neighbour's, a map panned back) skip fetching and decoding.
//!
//! Off by default (`set_chunk_cache(0)`): a read that touches each chunk once gains nothing,
//! and with the cache on a read decodes whole chunks rather than just the box it needs.
//! Servers and interactive clients turn it on with a byte budget. Entries are keyed by the
//! file's version (UUID, generation and footer), the array, the level, the chunk and the
//! records that make it, so a chunk rewritten since never matches. Files open for writing
//! don't use it.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex};

use crate::container::Ref;
use crate::data::NdArray;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub file: u64,
    pub array: u16,
    pub level: usize,
    pub coords: Vec<usize>,
    /// The chunk's CHNK record and its SLCE records, in order.
    pub records: Vec<Ref>,
}

struct Lru {
    cap: u64,
    bytes: u64,
    tick: u64,
    map: HashMap<Key, (Arc<NdArray>, u64)>,
    order: BTreeMap<u64, Key>,
    hits: u64,
    misses: u64,
}

static CACHE: LazyLock<Mutex<Lru>> = LazyLock::new(|| Mutex::new(Lru::new(0)));

fn lock() -> std::sync::MutexGuard<'static, Lru> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

fn nbytes(a: &NdArray) -> u64 {
    (a.len() * a.dtype().size()) as u64
}

impl Lru {
    fn new(cap: u64) -> Lru {
        Lru { cap, bytes: 0, tick: 0, map: HashMap::new(), order: BTreeMap::new(), hits: 0, misses: 0 }
    }

    fn get(&mut self, k: &Key) -> Option<Arc<NdArray>> {
        if self.cap == 0 {
            return None;
        }
        self.tick += 1;
        let t = self.tick;
        let Some((a, old)) = self.map.get_mut(k).map(|(a, at)| (a.clone(), std::mem::replace(at, t))) else {
            self.misses += 1;
            return None;
        };
        self.order.remove(&old);
        self.order.insert(t, k.clone());
        self.hits += 1;
        Some(a)
    }

    /// Keep `a` under `k`, unless it would take over a quarter of the budget.
    fn put(&mut self, k: Key, a: Arc<NdArray>) {
        let n = nbytes(&a);
        if self.cap == 0 || n > self.cap / 4 || self.map.contains_key(&k) {
            return;
        }
        self.tick += 1;
        self.order.insert(self.tick, k.clone());
        self.map.insert(k, (a, self.tick));
        self.bytes += n;
        self.evict();
    }

    fn evict(&mut self) {
        while self.bytes > self.cap {
            let Some((_, k)) = self.order.pop_first() else { break };
            if let Some((a, _)) = self.map.remove(&k) {
                self.bytes -= nbytes(&a);
            }
        }
    }
}

/// Set the cache's budget in bytes of decoded data; 0 turns it off and empties it.
pub fn set_chunk_cache(bytes: u64) {
    let mut c = lock();
    c.cap = bytes;
    c.evict();
}

/// The cache's budget in bytes (0: off).
pub fn chunk_cache() -> u64 {
    lock().cap
}

/// What the cache holds and has done.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChunkCacheStats {
    /// The budget, in bytes.
    pub capacity: u64,
    /// Bytes of decoded chunks held.
    pub bytes: u64,
    /// Chunks held.
    pub chunks: usize,
    /// Lookups that found their chunk, and those that didn't, since the process started.
    pub hits: u64,
    pub misses: u64,
}

/// The cache's state.
pub fn chunk_cache_stats() -> ChunkCacheStats {
    let c = lock();
    ChunkCacheStats { capacity: c.cap, bytes: c.bytes, chunks: c.map.len(), hits: c.hits, misses: c.misses }
}

/// Whether the cache is on.
pub(crate) fn enabled() -> bool {
    lock().cap > 0
}

pub(crate) fn get(k: &Key) -> Option<Arc<NdArray>> {
    lock().get(k)
}

pub(crate) fn put(k: Key, a: Arc<NdArray>) {
    lock().put(k, a)
}

/// The chunk under `k`, or `make`'s, kept. The lock isn't held while `make` runs, so two
/// threads missing the same chunk both make it.
pub(crate) fn cached(k: Key, make: impl FnOnce() -> crate::Result<NdArray>) -> crate::Result<Arc<NdArray>> {
    if let Some(a) = get(&k) {
        return Ok(a);
    }
    let a = Arc::new(make()?);
    lock().put(k, a.clone());
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{Data, NdArray};

    #[test]
    fn evicts_least_recent() {
        let k = |i: usize| Key { file: 1, array: 0, level: 0, coords: vec![i], records: vec![] };
        let a = || Arc::new(NdArray::new(vec![100], Data::Float64(vec![0.0; 100])).unwrap());
        let mut c = Lru::new(3200);
        for i in 0..4 {
            c.put(k(i), a());
        }
        assert!(c.get(&k(0)).is_some());
        c.put(k(4), a()); // evicts k(1), the least recent
        assert!(c.get(&k(1)).is_none());
        assert!(c.get(&k(0)).is_some() && c.get(&k(4)).is_some());
        assert_eq!((c.bytes, c.map.len(), c.order.len()), (3200, 4, 4));
        // too large for the budget
        c.put(k(9), Arc::new(NdArray::new(vec![200], Data::Float64(vec![0.0; 200])).unwrap()));
        assert!(c.get(&k(9)).is_none());
        // a smaller budget evicts down to it; none turns the cache off
        c.cap = 1600;
        c.evict();
        assert_eq!(c.map.len(), 2);
        c.cap = 0;
        c.evict();
        assert!(c.map.is_empty() && c.get(&k(0)).is_none());
    }
}
