//! What drawing maps needs again and again, kept up to a byte budget: grid geometry, which
//! cell each pixel of an image shows, stretch ranges and finished images. What depends only
//! on a grid is keyed by its fingerprint, so it outlives changes to the data on it.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::body::Bytes;
use gulfo::table::{Table, Values};
use gulfo_render::Cells;

use crate::ApiResult;

#[derive(Clone)]
pub enum Item {
    Cells(Arc<Cells>),
    /// Each pixel's cell; empty when no pixel shows one.
    Pixels(Arc<Vec<u32>>),
    Numbers(Arc<Vec<f64>>),
    /// A stretch's range; None when there's nothing to take it from.
    Range(Option<[f64; 2]>),
    /// Columns of a cells table, a row per cell.
    Table(Arc<Table>),
    /// An image or document.
    Bytes(Bytes),
}

impl Item {
    fn bytes(&self) -> u64 {
        let n = match self {
            Item::Cells(c) => c.bytes(),
            Item::Pixels(p) => p.len() * 4,
            Item::Numbers(v) => v.len() * 8,
            Item::Range(_) => 16,
            Item::Table(t) => t.columns.iter().map(|c| size(&c.values)).sum(),
            Item::Bytes(b) => b.len(),
        };
        n as u64 + 200
    }
}

fn size(v: &Values) -> usize {
    match v {
        Values::Prim(d) => d.len() * d.dtype().size(),
        Values::Bytes { lens, data } => lens.len() * 4 + data.len(),
        Values::List { lens, child } => lens.len() * 4 + size(child),
        Values::Null(_) => 0,
    }
}

#[derive(Default)]
struct Lru {
    bytes: u64,
    tick: u64,
    map: HashMap<String, (Item, u64)>,
    order: BTreeMap<u64, String>,
}

pub struct Cache {
    cap: u64,
    lru: Mutex<Lru>,
    making: Making,
}

/// A lock per thing being made, so that requests that need the same one wait for it rather
/// than each making it.
#[derive(Default)]
pub struct Making(Mutex<HashMap<String, Arc<Mutex<()>>>>);

impl Making {
    /// Run `f` while no one else runs one for `key`.
    pub fn alone<R>(&self, key: &str, f: impl FnOnce() -> R) -> R {
        let mine = lock(&self.0).entry(key.to_string()).or_default().clone();
        let r = {
            let _making = lock(&mine);
            f()
        };
        let mut making = lock(&self.0);
        // the map's and this one: nobody else waits
        if Arc::strong_count(&mine) <= 2 {
            making.remove(key);
        }
        r
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Cache {
    pub fn new(cap: u64) -> Cache {
        Cache { cap, lru: Mutex::default(), making: Making::default() }
    }

    fn get(&self, key: &str) -> Option<Item> {
        let mut l = lock(&self.lru);
        l.tick += 1;
        let t = l.tick;
        let (item, at) = l.map.get_mut(key)?;
        let (item, old) = (item.clone(), std::mem::replace(at, t));
        let k = l.order.remove(&old).expect("every item is in the order");
        l.order.insert(t, k);
        Some(item)
    }

    /// Keep `item`, unless it would take over half the budget.
    fn put(&self, key: &str, item: Item) {
        let n = item.bytes();
        let mut l = lock(&self.lru);
        if n > self.cap / 2 || l.map.contains_key(key) {
            return;
        }
        l.tick += 1;
        let t = l.tick;
        l.order.insert(t, key.to_string());
        l.map.insert(key.to_string(), (item, t));
        l.bytes += n;
        while l.bytes > self.cap {
            let Some((_, k)) = l.order.pop_first() else { break };
            if let Some((old, _)) = l.map.remove(&k) {
                l.bytes -= old.bytes();
            }
        }
    }

    /// What's kept under `key`, or what `make` makes, kept for next time.
    pub fn or_make(&self, key: &str, make: impl FnOnce() -> ApiResult<Item>) -> ApiResult<Item> {
        if let Some(i) = self.get(key) {
            return Ok(i);
        }
        self.making.alone(key, || match self.get(key) {
            Some(i) => Ok(i),
            None => make().inspect(|i| self.put(key, i.clone())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    fn bytes(n: usize) -> Item {
        Item::Bytes(Bytes::from(vec![0; n]))
    }

    #[test]
    fn keeps_the_latest_used() {
        let c = Cache::new(3000);
        for k in ["a", "b"] {
            c.or_make(k, || Ok(bytes(1000))).unwrap();
        }
        assert!(c.get("a").is_some());
        c.or_make("c", || Ok(bytes(1000))).unwrap();
        assert!(c.get("a").is_some() && c.get("b").is_none() && c.get("c").is_some());
        c.or_make("big", || Ok(bytes(2000))).unwrap();
        assert!(c.get("big").is_none());
        assert_eq!(lock(&c.lru).bytes, 2400);
        assert!(lock(&c.making.0).is_empty());
    }

    #[test]
    fn makes_a_thing_once() {
        let (c, n) = (Cache::new(1 << 20), AtomicUsize::new(0));
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    c.or_make("k", || {
                        n.fetch_add(1, SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(30));
                        Ok(bytes(1))
                    })
                });
            }
        });
        assert_eq!(n.load(SeqCst), 1);
        assert!(lock(&c.making.0).is_empty());
    }
}
