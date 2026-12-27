//! One function applied to many items on several short-lived threads, with the
//! outcome of a loop on one thread (ADR-0072). Opening a database uses it for
//! segments and for WAL records.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::OnceLock;

use crate::{Error, Result};

/// Name of the helper threads.
const THREAD_NAME: &str = "sx-maint-open";

/// `f` applied to every item, on up to `threads` threads including this one.
/// The results are in the order of `items`, and so is the choice among several
/// failures: always that of the first item that fails.
pub fn try_map<I: Sync, T: Send + Sync>(
    items: &[I],
    threads: usize,
    f: impl Fn(&I) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    let threads = threads.min(items.len());
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    let slots: Vec<OnceLock<Result<T>>> = items.iter().map(|_| OnceLock::new()).collect();
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    // Items are taken in order and a taken one is always finished, so every
    // item before a failed one has its result.
    let work = || {
        while !failed.load(Ordering::Relaxed) {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let (Some(item), Some(slot)) = (items.get(i), slots.get(i)) else {
                return;
            };
            let r = f(item);
            if r.is_err() {
                failed.store(true, Ordering::Relaxed);
            }
            let _ = slot.set(r);
        }
    };
    std::thread::scope(|s| {
        for _ in 1..threads {
            let helper = std::thread::Builder::new()
                .name(THREAD_NAME.to_owned())
                .stack_size(crate::threads::STACK_BYTES);
            // Without this thread the others do its share.
            if let Err(e) = helper.spawn_scoped(s, work) {
                tracing::warn!(error = %e, "could not start a helper thread");
                break;
            }
        }
        work();
    });
    let mut out = Vec::with_capacity(items.len());
    for slot in slots {
        match slot.into_inner() {
            Some(r) => out.push(r?),
            None => return Err(Error::internal("an item was not processed")),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::{Barrier, Mutex};

    #[test]
    fn results_are_in_order_for_any_number_of_threads() {
        for n in [0usize, 1, 2, 7, 1000] {
            let items: Vec<usize> = (0..n).collect();
            for threads in [0, 1, 2, 8, 100] {
                let out = try_map(&items, threads, |i| Ok(i * 3)).unwrap();
                assert_eq!(out, items.iter().map(|i| i * 3).collect::<Vec<_>>());
            }
        }
    }

    /// The bound holds and is used: that many threads are in `f` at once.
    #[test]
    fn as_many_threads_as_asked_for() {
        let at_once = Barrier::new(4);
        let seen = Mutex::new(BTreeSet::new());
        try_map(&[(); 4], 4, |()| {
            at_once.wait();
            let t = std::thread::current();
            seen.lock().unwrap().insert(format!("{:?}", t.id()));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 4);
        seen.lock().unwrap().clear();
        try_map(&[0; 500], 3, |_| {
            let t = std::thread::current();
            seen.lock().unwrap().insert(format!("{:?}", t.id()));
            Ok(())
        })
        .unwrap();
        assert!(seen.lock().unwrap().len() <= 3);
    }

    /// A later item that fails first does not hide an earlier one, and what
    /// comes long after a failure is not started.
    #[test]
    fn the_first_failure_in_order_is_reported() {
        let items: Vec<usize> = (0..10_000).collect();
        for _ in 0..50 {
            let started = AtomicUsize::new(0);
            let e = try_map(&items, 8, |i| {
                started.fetch_add(1, Ordering::Relaxed);
                match i {
                    20 => {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        Err(Error::internal("twenty"))
                    }
                    21..=27 => Err(Error::internal("later")),
                    _ => Ok(()),
                }
            })
            .unwrap_err();
            assert!(e.to_string().contains("twenty"), "{e}");
            assert!(started.load(Ordering::Relaxed) < 40);
        }
    }
}
