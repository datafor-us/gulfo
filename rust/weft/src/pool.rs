//! Ordered parallel map for chunk work: decoding, encoding, overview tiles and merges run on
//! worker threads, while the calling thread produces the items and consumes the results in
//! order, so records are written in the same order (and the file has the same bytes) as
//! with one thread.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};

use crate::error::{Error, Result};

/// Threads that encode and decode chunks by default: encoding scales about 2.5-3x on
/// threads and is flat past 8, as in the reference implementation.
pub fn default_workers() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()).min(8))
}

thread_local! {
    static IN_POOL: Cell<bool> = const { Cell::new(false) };
}

/// Run `f` on each item that `produce` pushes, on `workers` threads, and pass the results to
/// `sink` in push order. At most 4 items per worker are in flight (pushed and not yet
/// consumed), which bounds memory. With one worker, or called from a worker thread (a read
/// inside an overview tile), everything runs on the calling thread.
pub(crate) fn ordered<T: Send, R: Send>(
    workers: usize,
    f: impl Fn(T) -> Result<R> + Sync,
    mut sink: impl FnMut(R) -> Result<()>,
    produce: impl FnOnce(&mut dyn FnMut(T) -> Result<()>) -> Result<()>,
) -> Result<()> {
    if workers <= 1 || IN_POOL.get() {
        return produce(&mut |item| sink(f(item)?));
    }
    let ahead = 4 * workers;
    let (tx_job, rx_job) = mpsc::channel::<(usize, T)>();
    let rx_job = Mutex::new(rx_job);
    let (tx_res, rx_res) = mpsc::channel::<(usize, Result<R>)>();
    std::thread::scope(|s| {
        for _ in 0..workers {
            let (rx_job, tx_res, f) = (&rx_job, tx_res.clone(), &f);
            s.spawn(move || {
                IN_POOL.set(true);
                loop {
                    let job = rx_job.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((i, item)) = job else { return };
                    let r = catch_unwind(AssertUnwindSafe(|| f(item)))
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
    fn ordered_keeps_order_and_stops_on_error() {
        for workers in [1, 3, 8] {
            let mut out = Vec::new();
            ordered(
                workers,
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
                workers,
                |i: u64| if i == 50 { Err(Error::Format("boom".into())) } else { Ok(i) },
                |_| Ok(()),
                |push| (0..200).try_for_each(push),
            );
            assert!(r.is_err());
            // nested calls run on the worker thread
            let mut sums = Vec::new();
            ordered(
                workers,
                |i: u64| {
                    let mut s = 0;
                    ordered(
                        workers,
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
}
