//! A process-wide cache of decoded chunks, so that reads touching the same chunks again (a
//! cell's series after its neighbour's, a map panned back) skip fetching and decoding.
//!
//! Off by default (`set_chunk_cache(0)`): a read that touches each chunk once gains nothing,
//! and with the cache on reads decode whole chunks rather than just the boxes they need. A
//! small box of a chunk that can be decoded in part is still read alone the first time, and
//! the chunk is decoded and kept when it's come back to. Threads that want a chunk at the same
//! time decode it once: the others wait for the first.
//! Servers and interactive clients turn it on with a byte budget. Entries are keyed by the
//! file's version (UUID, generation and footer), the array, the level, the chunk and the
//! records that make it, so a chunk rewritten since never matches. Files open for writing
//! don't use it.

use std::cell::Cell;
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::BuildHasher;
use std::sync::{Arc, Condvar, LazyLock, Mutex};

use crate::container::Ref;
use crate::data::NdArray;
use crate::error::Result;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub file: u64,
    pub array: u16,
    pub level: usize,
    pub coords: Vec<usize>,
    /// The chunk's CHNK record and its SLCE records, in order.
    pub records: Vec<Ref>,
}

/// Chunks whose first read is remembered; past that, all are forgotten.
const SEEN: usize = 1 << 16;

struct Lru {
    cap: u64,
    bytes: u64,
    tick: u64,
    map: HashMap<Key, (Arc<NdArray>, u64)>,
    order: BTreeMap<u64, Key>,
    hits: u64,
    misses: u64,
    /// The chunks that are being decoded to be kept.
    making: HashSet<Key>,
    /// Hashes of the chunks that a box was read of alone.
    seen: HashSet<u64>,
    hasher: RandomState,
}

static CACHE: LazyLock<Mutex<Lru>> = LazyLock::new(|| Mutex::new(Lru::new(0)));
/// Told when a chunk that was being decoded is there, or won't be.
static MADE: Condvar = Condvar::new();

fn lock() -> std::sync::MutexGuard<'static, Lru> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

fn nbytes(a: &NdArray) -> u64 {
    (a.len() * a.dtype().size()) as u64
}

impl Lru {
    fn new(cap: u64) -> Lru {
        Lru {
            cap,
            bytes: 0,
            tick: 0,
            map: HashMap::new(),
            order: BTreeMap::new(),
            hits: 0,
            misses: 0,
            making: HashSet::new(),
            seen: HashSet::new(),
            hasher: RandomState::new(),
        }
    }

    /// The chunk under `k`, now the most recent.
    fn get(&mut self, k: &Key) -> Option<Arc<NdArray>> {
        self.tick += 1;
        let (a, at) = self.map.get_mut(k)?;
        let old = std::mem::replace(at, self.tick);
        self.order.remove(&old);
        self.order.insert(self.tick, k.clone());
        Some(a.clone())
    }

    /// Whether this is the first time a box of `k` is read alone.
    fn first(&mut self, k: &Key) -> bool {
        if self.seen.len() >= SEEN {
            self.seen.clear();
        }
        self.seen.insert(self.hasher.hash_one(k))
    }

    /// Keep `a` under `k`, unless it would take over a quarter of the budget.
    fn put(&mut self, k: Key, a: Arc<NdArray>) {
        let n = nbytes(&a);
        if !self.fits(n) || self.map.contains_key(&k) {
            return;
        }
        self.tick += 1;
        self.order.insert(self.tick, k.clone());
        self.map.insert(k, (a, self.tick));
        self.bytes += n;
        self.evict();
    }

    fn fits(&self, bytes: u64) -> bool {
        self.cap > 0 && bytes <= self.cap / 4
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
    if bytes == 0 {
        c.seen.clear();
    }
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

/// Whether the cache is on and would keep a chunk of `bytes` decoded.
pub(crate) fn fits(bytes: u64) -> bool {
    lock().fits(bytes)
}

thread_local! {
    static KEEPS: Cell<bool> = const { Cell::new(true) };
}

/// Run `f` with its reads using the chunks the cache holds but adding none, and decoding
/// just the boxes they need: a read of a whole dataset, a part at a time, would only push
/// out what others come back for. Worker threads do the same.
pub fn keeping_nothing<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            KEEPS.set(self.0);
        }
    }
    let _restore = Restore(KEEPS.replace(false));
    f()
}

/// Whether this thread's reads add to the cache (see `keeping_nothing`).
pub(crate) fn keeps() -> bool {
    KEEPS.get()
}

pub(crate) fn set_keeps(keeps: bool) {
    KEEPS.set(keeps)
}

/// How a read is to have the part it needs of a chunk.
pub(crate) enum Way {
    /// From the chunk, which is here.
    Hit(Arc<NdArray>),
    /// From the whole chunk, which it gets from `share`.
    Whole(Key),
    /// By decoding that part alone.
    Part,
}

/// How to read a chunk, or if `small`, a part of it that takes much less work than all.
pub(crate) fn way(k: Key, small: bool) -> Way {
    let mut c = lock();
    if let Some(a) = c.get(&k) {
        c.hits += 1;
        return Way::Hit(a);
    }
    c.misses += 1;
    if !keeps() || small && c.first(&k) { Way::Part } else { Way::Whole(k) }
}

/// The chunk under `k`: the one that's kept, or `make`'s, which is then. When another thread
/// is making it, this one waits for it.
pub(crate) fn share(k: Key, make: impl FnOnce() -> Result<NdArray>) -> Result<Arc<NdArray>> {
    let mut c = lock();
    loop {
        if let Some(a) = c.get(&k) {
            return Ok(a);
        }
        if c.making.insert(k.clone()) {
            break;
        }
        c = MADE.wait(c).unwrap_or_else(|e| e.into_inner());
        crate::pool::check_deadline()?;
    }
    drop(c);
    // whatever becomes of it, the others stop waiting
    struct Claim<'a>(&'a Key);
    impl Drop for Claim<'_> {
        fn drop(&mut self) {
            lock().making.remove(self.0);
            MADE.notify_all();
        }
    }
    let _claim = Claim(&k);
    let a = Arc::new(make()?);
    lock().put(k.clone(), a.clone());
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

    #[test]
    fn remembers_first_reads() {
        let mut c = Lru::new(3200);
        let k = |i: usize| Key { file: 1, array: 0, level: 0, coords: vec![i], records: vec![] };
        assert!(c.first(&k(0)) && !c.first(&k(0)) && c.first(&k(1)));
        for i in 2..=SEEN {
            c.first(&k(i));
        }
        assert!(c.seen.len() <= SEEN);
    }
}
