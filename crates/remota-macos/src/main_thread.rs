//! Hops to the main thread, which AppKit and a few other frameworks insist on.
//!
//! Never call [`run_sync`] while holding a lock the main thread may want: that deadlocks.

use objc2::MainThreadMarker;

/// Runs `f` on the main thread and returns its result, inline when already there.
///
/// The main thread must be running its event loop, or this blocks forever. A panic in `f`
/// continues on the calling thread.
pub fn run_sync<R: Send>(f: impl FnOnce(MainThreadMarker) -> R + Send) -> R {
    if let Some(mtm) = MainThreadMarker::new() {
        return f(mtm);
    }
    off_main(f)
}

/// Queues `f` for the main thread and returns at once, even when called on the main thread.
pub fn run_async(f: impl FnOnce(MainThreadMarker) + Send + 'static) {
    #[cfg(not(test))]
    dispatch2::DispatchQueue::main().exec_async(move || run_sync(f));
    // Nothing drains the main queue of a test binary; see `off_main`.
    #[cfg(test)]
    drop(std::thread::spawn(move || run_sync(f)));
}

#[cfg(not(test))]
fn off_main<R: Send>(f: impl FnOnce(MainThreadMarker) -> R + Send) -> R {
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

    let mut result = None;
    dispatch2::DispatchQueue::main().exec_sync(|| {
        // SAFETY: the main queue only runs work on the main thread.
        let mtm = unsafe { MainThreadMarker::new_unchecked() };
        // Unwinding through libdispatch would abort the process.
        result = Some(catch_unwind(AssertUnwindSafe(|| f(mtm))));
    });
    // INFALLIBLE: `exec_sync` returns only after the closure ran, and the closure cannot unwind.
    match result.expect("main queue ran the closure") {
        Ok(value) => value,
        Err(panic) => resume_unwind(panic),
    }
}

#[cfg(test)]
static TURN: parking_lot::ReentrantMutex<()> = parking_lot::ReentrantMutex::new(());

/// Whether the caller runs inside [`run_sync`] or [`run_async`], in unit tests.
#[cfg(test)]
pub(crate) fn is_current() -> bool {
    TURN.is_owned_by_current_thread()
}

/// The test harness blocks the main thread for the whole run, so a real hop would hang. Unit tests
/// run the work in place instead, one piece at a time as on the main thread.
#[cfg(test)]
fn off_main<R: Send>(f: impl FnOnce(MainThreadMarker) -> R + Send) -> R {
    let _turn = TURN.lock();
    // SAFETY: not the main thread, but `TURN` gives the exclusion the marker stands for, and unit
    // tests only reach read-only AppKit calls, which work from any single thread.
    f(unsafe { MainThreadMarker::new_unchecked() })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn run_sync_borrows_nests_and_returns() {
        let text = String::from("abc");
        let length = run_sync(|_| run_sync(|_| text.len()));
        assert_eq!(length, 3);
    }

    #[test]
    fn run_sync_work_never_overlaps() {
        let running = Arc::new(AtomicUsize::new(0));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let running = running.clone();
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        run_sync(|_| {
                            assert_eq!(running.fetch_add(1, Ordering::SeqCst), 0);
                            std::thread::yield_now();
                            running.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    }

    #[test]
    fn run_async_runs_later() {
        let (tx, rx) = mpsc::channel();
        run_async(move |_| tx.send(7).unwrap());
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(7));
    }
}
