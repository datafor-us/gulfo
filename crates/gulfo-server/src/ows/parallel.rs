//! Work on the parts of a download at the same time.

use std::sync::atomic::{AtomicUsize, Ordering};

use gulfo::pool::{deadline, with_deadline};

use crate::ApiResult;

/// Threads that work on one download at once. Others want some, too.
pub const THREADS: usize = 4;

/// What `f` makes of each of `0..n`, in order, made by a few threads that keep to this one's
/// time limit. The first error ends it.
pub fn each<R: Send>(n: usize, f: impl Fn(usize) -> ApiResult<R> + Sync) -> ApiResult<Vec<R>> {
    let workers = gulfo::default_workers().clamp(1, THREADS).min(n);
    if workers <= 1 {
        return (0..n).map(f).collect();
    }
    let (next, limit) = (AtomicUsize::new(0), deadline());
    let work = || -> ApiResult<Vec<(usize, R)>> {
        let mut mine = vec![];
        loop {
            let k = next.fetch_add(1, Ordering::Relaxed);
            if k >= n {
                return Ok(mine);
            }
            mine.push((k, f(k).inspect_err(|_| next.store(n, Ordering::Relaxed))?));
        }
    };
    let done = std::thread::scope(|t| {
        let hands: Vec<_> = (1..workers).map(|_| t.spawn(|| with_deadline(limit, work))).collect();
        let mine = work();
        let theirs = hands.into_iter().map(|h| h.join().expect("no panic"));
        std::iter::once(mine).chain(theirs).collect::<ApiResult<Vec<_>>>()
    })?;
    let mut done: Vec<(usize, R)> = done.into_iter().flatten().collect();
    done.sort_unstable_by_key(|(k, _)| *k);
    Ok(done.into_iter().map(|(_, r)| r).collect())
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::ApiError;

    #[test]
    fn keeps_order_errors_and_the_time_limit() {
        assert_eq!(each(100, |k| Ok(k * 2)).unwrap(), (0..100).map(|k| k * 2).collect::<Vec<_>>());
        assert!(each(0, Ok).unwrap().is_empty());
        let e = each(1000, |k| if k == 3 { Err(ApiError::bad("three")) } else { Ok(k) }).unwrap_err();
        assert_eq!(e.message, "three");
        let late = || each(8, |_| gulfo::pool::check_deadline().map_err(ApiError::from));
        assert!(late().is_ok());
        assert!(with_deadline(Some(Instant::now()), late).is_err());
    }
}
