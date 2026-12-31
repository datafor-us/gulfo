//! Ordered parallel map for chunk work: decoding, encoding, overview tiles and merges run on
//! worker threads, while the calling thread produces the items and consumes the results in
//! order, so records are written in the same order (and the file has the same bytes) as
//! with one thread.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use crate::error::{Error, Result};

/// Threads that encode and decode chunks by default: encoding scales about 2.5-3x on
/// threads and is flat past 8.
pub fn default_workers() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()).min(8))
}

thread_local! {
    static IN_POOL: Cell<bool> = const { Cell::new(false) };
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Run `f` with work items stopping at `deadline`: each item that pool work (chunk decodes,
/// analysis blocks) starts after it fails with `Error::Timeout`, so a server can bound the
/// time a request takes. Worker threads inherit the deadline.
pub fn with_deadline<R>(deadline: Option<Instant>, f: impl FnOnce() -> R) -> R {
    let before = DEADLINE.replace(deadline);
    struct Restore(Option<Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DEADLINE.set(self.0);
        }
    }
    let _restore = Restore(before);
    f()
}

/// The deadline of `with_deadline`, for threads of a caller's own to take on.
pub fn deadline() -> Option<Instant> {
    DEADLINE.get()
}

/// `Error::Timeout` once the deadline of `with_deadline` has passed.
pub fn check_deadline() -> Result<()> {
    match DEADLINE.get() {
        Some(d) if Instant::now() >= d => Err(Error::Timeout("the request took longer than the time limit".into())),
        _ => Ok(()),
    }
}

/// Threads and items in flight for work that holds about `item_bytes` per item: `workers`
/// threads with 4 items each in flight, or, with `max_memory`, as many items as fit in that
/// many bytes, at least one (an item larger than the budget runs alone).
pub(crate) fn lanes(workers: usize, max_memory: Option<u64>, item_bytes: u64) -> (usize, usize) {
    match max_memory {
        None => (workers, 4 * workers),
        Some(m) => {
            let n = (m / item_bytes.max(1)).clamp(1, workers.max(1) as u64) as usize;
            (n, n)
        }
    }
}

/// `f` of each item. What is pending (`remote::Transport`) doesn't keep the rest from being
/// asked for.
pub(crate) fn each<T, R>(items: impl IntoIterator<Item = T>, mut f: impl FnMut(T) -> Result<R>) -> Result<Vec<R>> {
    let (mut out, mut pending) = (Vec::new(), None);
    for x in items {
        match f(x) {
            Err(e) if e.pending() => pending = pending.or(Some(e)),
            r => out.push(r?),
        }
    }
    pending.map_or(Ok(out), Err)
}

/// Run `f` on each item that `produce` pushes, on `workers` threads, and pass the results to
/// `sink` in push order. At most `ahead` items are in flight (pushed and not yet consumed),
/// which bounds memory; `lanes` gives both. With one worker, or called from a worker thread
/// (a read inside an overview tile), everything runs on the calling thread.
pub(crate) fn ordered<T: Send, R: Send>(
    (workers, ahead): (usize, usize),
    f: impl Fn(T) -> Result<R> + Sync,
    mut sink: impl FnMut(R) -> Result<()>,
    produce: impl FnOnce(&mut dyn FnMut(T) -> Result<()>) -> Result<()>,
) -> Result<()> {
    if workers <= 1 || IN_POOL.get() {
        let mut pending = None;
        produce(&mut |item| {
            check_deadline()?;
            match f(item) {
                Err(e) if e.pending() => pending = pending.take().or(Some(e)),
                // the results are no use without those that are pending
                r if pending.is_some() => drop(r?),
                r => sink(r?)?,
            }
            Ok(())
        })?;
        return pending.map_or(Ok(()), Err);
    }
    let (deadline, keeps) = (DEADLINE.get(), crate::cache::keeps());
    let ahead = ahead.max(1);
    let (tx_job, rx_job) = mpsc::channel::<(usize, T)>();
    let rx_job = Mutex::new(rx_job);
    let (tx_res, rx_res) = mpsc::channel::<(usize, Result<R>)>();
    std::thread::scope(|s| {
        for _ in 0..workers {
            let (rx_job, tx_res, f) = (&rx_job, tx_res.clone(), &f);
            s.spawn(move || {
                IN_POOL.set(true);
                DEADLINE.set(deadline);
                crate::cache::set_keeps(keeps);
                loop {
                    let job = rx_job.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((i, item)) = job else { return };
                    let r = catch_unwind(AssertUnwindSafe(|| check_deadline().and_then(|_| f(item))))
                        .unwrap_or_else(|_| Err(Error::Format("a worker thread panicked".into())));
                    if tx_res.send((i, r)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(tx_res);
        // results that arrived ahead of their turn
        let mut done: BTreeMap<usize, Result<R>> = BTreeMap::new();
        let (mut sent, mut next) = (0usize, 0usize);
        let mut take = |until: usize, next: &mut usize, done: &mut BTreeMap<usize, Result<R>>| -> Result<()> {
            while *next < until {
                let r = match done.remove(next) {
                    Some(r) => r,
                    None => {
                        let (i, r) = rx_res.recv().map_err(|_| Error::Format("worker threads stopped".into()))?;
                        done.insert(i, r);
                        continue;
                    }
                };
                sink(r?)?;
                *next += 1;
            }
            Ok(())
        };
        let mut push = |item: T| -> Result<()> {
            tx_job.send((sent, item)).map_err(|_| Error::Format("worker threads stopped".into()))?;
            sent += 1;
            if sent - next >= ahead {
                take(sent + 1 - ahead, &mut next, &mut done)?;
            }
            Ok(())
        };
        let r = produce(&mut push);
        let r = r.and_then(|_| take(sent, &mut next, &mut done));
        drop(tx_job); // workers stop once the queue is empty (on an error, after their current item)
        r
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_items_do_not_stop_the_rest() {
        let pending = || Error::from(std::io::Error::from(std::io::ErrorKind::WouldBlock));
        let mut asked = 0;
        let mut f = |i: u64| {
            asked += 1;
            if i % 3 == 1 { Err(pending()) } else { Ok(i) }
        };
        assert!(each(0..10, &mut f).unwrap_err().pending());
        assert_eq!(asked, 10);
        let (asked, mut out) = (std::sync::atomic::AtomicUsize::new(0), Vec::new());
        let r = ordered(
            (1, 1),
            |i: u64| {
                asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i == 2 { Err(pending()) } else { Ok(i) }
            },
            |i| {
                out.push(i);
                Ok(())
            },
            |push| (0..10).try_for_each(push),
        );
        assert!(r.unwrap_err().pending());
        assert_eq!((asked.into_inner(), out), (10, vec![0, 1]));
        // another error is final
        let r = each(0..10, |i| if i == 5 { Err(Error::Format("boom".into())) } else { Err::<(), _>(pending()) });
        assert!(r.unwrap_err().to_string().contains("boom"));
    }

    #[test]
    fn ordered_keeps_order_and_stops_on_error() {
        for lanes in [(1, 4), (3, 1), (3, 12), (8, 32)] {
            let mut out = Vec::new();
            ordered(
                lanes,
                |i: u64| {
                    std::thread::sleep(std::time::Duration::from_micros((i * 7919) % 300));
                    Ok(i * i)
                },
                |r| {
                    out.push(r);
                    Ok(())
                },
                |push| (0..200).try_for_each(push),
            )
            .unwrap();
            assert_eq!(out, (0..200u64).map(|i| i * i).collect::<Vec<_>>());
            let r = ordered(
                lanes,
                |i: u64| if i == 50 { Err(Error::Format("boom".into())) } else { Ok(i) },
                |_| Ok(()),
                |push| (0..200).try_for_each(push),
            );
            assert!(r.is_err());
            // nested calls run on the worker thread
            let mut sums = Vec::new();
            ordered(
                lanes,
                |i: u64| {
                    let mut s = 0;
                    ordered(
                        lanes,
                        |j: u64| Ok(j),
                        |j| {
                            s += j;
                            Ok(())
                        },
                        |push| (0..=i).try_for_each(push),
                    )?;
                    Ok(s)
                },
                |s| {
                    sums.push(s);
                    Ok(())
                },
                |push| (0..20).try_for_each(push),
            )
            .unwrap();
            assert_eq!(sums, (0..20u64).map(|i| i * (i + 1) / 2).collect::<Vec<_>>());
        }
    }

    #[test]
    fn lanes_fit_the_budget() {
        assert_eq!(lanes(8, None, 100), (8, 32));
        assert_eq!(lanes(8, Some(350), 100), (3, 3));
        assert_eq!(lanes(8, Some(10_000), 100), (8, 8));
        assert_eq!(lanes(8, Some(50), 100), (1, 1)); // one item is the floor
    }
}
