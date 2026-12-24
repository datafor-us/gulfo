//! Downloads made on disk and kept there a while: files whose parts can only be written once
//! the rest is known are made whole, without holding them in memory, and clients that read a
//! file in pieces come back for more of the same one.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};

use super::cache::Making;
use crate::scratch::Scratch;
use crate::{ApiResult, Snapshot};

/// Bytes read of a file at a time.
const PIECE: u64 = 1 << 18;

/// A finished file, removed once it's neither kept nor being sent.
pub struct Kept {
    path: PathBuf,
    pub len: u64,
    /// Names this file, among all this and other servers make.
    pub name: String,
    /// Whether it's there for the next request.
    pub stays: bool,
}

impl Drop for Kept {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Kept {
    /// Bytes `from..to` of it, read as they're sent.
    pub fn body(self: &Arc<Kept>, from: u64, to: u64) -> std::io::Result<Body> {
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(from))?;
        let kept = self.clone();
        let pieces = futures_util::stream::try_unfold((f, from), move |(mut f, at)| {
            let kept = kept.clone();
            async move {
                let _kept = kept;
                if at >= to {
                    return Ok::<_, std::io::Error>(None);
                }
                let mut b = vec![0; PIECE.min(to - at) as usize];
                let (f, b) = tokio::task::spawn_blocking(move || f.read_exact(&mut b).map(|()| (f, b))).await??;
                let at = at + b.len() as u64;
                Ok(Some((Bytes::from(b), (f, at))))
            }
        });
        Ok(Body::from_stream(pieces))
    }
}

#[derive(Default)]
struct Files {
    bytes: u64,
    /// The files by what they're of, and when each was last asked for.
    map: HashMap<String, (Arc<Kept>, Instant)>,
}

impl Files {
    fn remove(&mut self, key: &str) {
        if let Some((f, _)) = self.map.remove(key) {
            self.bytes -= f.len;
        }
    }
}

pub struct Store {
    /// The most bytes kept, and for how long after they were last asked for.
    cap: u64,
    keep: Duration,
    files: Mutex<Files>,
    making: Making,
}

impl Store {
    pub fn new(cap: u64, keep: Duration) -> Store {
        Store { cap, keep, files: Mutex::default(), making: Making::default() }
    }

    fn lock(&self) -> MutexGuard<'_, Files> {
        self.files.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, key: &str) -> Option<Arc<Kept>> {
        let mut l = self.lock();
        let (f, used) = l.map.get_mut(key)?;
        // someone may have cleaned up the directory
        if f.path.exists() {
            *used = Instant::now();
            return Some(f.clone());
        }
        l.remove(key);
        None
    }

    /// The file kept under `key`, or the one `make` writes at the path it's given.
    pub fn or_make(&self, s: &Snapshot, key: &str, make: impl FnOnce(&Path) -> ApiResult<()>) -> ApiResult<Arc<Kept>> {
        self.sweep();
        if let Some(f) = self.get(key) {
            return Ok(f);
        }
        self.making.alone(key, || {
            if let Some(f) = self.get(key) {
                return Ok(f);
            }
            s.timed()?;
            self.make(&s.base.scratch, key, make)
        })
    }

    fn make(&self, dir: &Scratch, key: &str, make: impl FnOnce(&Path) -> ApiResult<()>) -> ApiResult<Arc<Kept>> {
        static STARTED: OnceLock<u128> = OnceLock::new();
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let started = STARTED.get_or_init(|| SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos());
        let name = format!("{started:x}-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let path = dir.path().map_err(gulfo::Error::from)?.join(format!("download-{name}"));
        // dropped, and so removed, if it can't be finished
        let mut f = Kept { path, len: 0, name, stays: false };
        make(&f.path)?;
        f.len = std::fs::metadata(&f.path).map_err(gulfo::Error::from)?.len();
        f.stays = f.len <= self.cap && !self.keep.is_zero();
        let f = Arc::new(f);
        if f.stays {
            let mut l = self.lock();
            l.remove(key);
            l.bytes += f.len;
            l.map.insert(key.to_string(), (f.clone(), Instant::now()));
            while l.bytes > self.cap {
                let Some(old) = l.map.iter().min_by_key(|(_, (_, used))| *used).map(|(k, _)| k.clone()) else { break };
                l.remove(&old);
            }
        }
        Ok(f)
    }

    /// Remove the files nobody has asked for in a while.
    pub fn sweep(&self) {
        let mut l = self.lock();
        let old: Vec<String> = l.map.iter().filter(|(_, (_, used))| used.elapsed() >= self.keep).map(|(k, _)| k.clone()).collect();
        old.iter().for_each(|k| l.remove(k));
    }

    pub fn clear(&self) {
        *self.lock() = Files::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(n: usize) -> impl FnOnce(&Path) -> ApiResult<()> {
        move |p| Ok(std::fs::write(p, vec![7; n]).map_err(gulfo::Error::from)?)
    }

    #[test]
    fn keeps_files_within_a_budget() {
        let dir = Scratch::new(None);
        let c = Store::new(1000, Duration::from_secs(3600));
        for k in ["a", "b"] {
            c.make(&dir, k, write(400)).unwrap();
        }
        let (a, b) = (c.get("a").unwrap(), Arc::downgrade(&c.get("b").unwrap()));
        assert!(a.stays && a.len == 400);
        assert!(c.get("a").is_some());
        c.make(&dir, "c", write(400)).unwrap();
        assert!(c.get("b").is_none() && b.upgrade().is_none());
        // one over the budget is only for who asked
        let big = c.make(&dir, "big", write(1001)).unwrap();
        assert!(!big.stays && c.get("big").is_none() && c.get("a").is_some());
        let path = big.path.clone();
        assert!(path.exists());
        drop(big);
        assert!(!path.exists());
        // one that's gone is made again
        std::fs::remove_file(&a.path).unwrap();
        assert!(c.get("a").is_none());
        assert_eq!(c.lock().bytes, 400);
        // nothing's left of one that fails
        let bad = c.make(&dir, "d", |p| {
            std::fs::write(p, "half").unwrap();
            Err(crate::ApiError::bad("no"))
        });
        assert!(bad.is_err() && std::fs::read_dir(dir.path().unwrap()).unwrap().count() == 2);
        c.clear();
        assert_eq!(std::fs::read_dir(dir.path().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn keeps_files_for_a_while() {
        let dir = Scratch::new(None);
        let c = Store::new(1000, Duration::from_millis(200));
        c.make(&dir, "a", write(1)).unwrap();
        c.sweep();
        assert!(c.get("a").is_some());
        std::thread::sleep(Duration::from_millis(250));
        c.sweep();
        assert!(c.lock().map.is_empty() && c.lock().bytes == 0);
        let c = Store::new(1000, Duration::ZERO);
        assert!(!c.make(&dir, "a", write(1)).unwrap().stays);
    }
}
