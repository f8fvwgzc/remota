//! Runs display changes one at a time, and puts display modes back a while after the last viewer
//! has left.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, FairMutex, Mutex};
use remota_core::Result;

pub struct DisplayChanges {
    delay: Duration,
    /// Whether no viewer is connected.
    is_idle: Box<dyn Fn() -> bool + Send + Sync>,
    restore: Box<dyn Fn() + Send + Sync>,
    /// Held for a whole change, in order of arrival. Nothing else is locked while waiting for it.
    turn: FairMutex<()>,
    state: Mutex<State>,
    changed: Condvar,
}

/// Restores are numbered from 1 and finish in that order.
#[derive(Default)]
struct State {
    scheduled: u64,
    /// Every restore up to this one is cancelled.
    cancelled: u64,
    finished: u64,
    changing: bool,
}

impl State {
    fn is_restore_pending(&self) -> bool {
        self.scheduled > self.finished
    }
}

/// Marks a change as running until dropped.
struct Changing<'a>(&'a DisplayChanges);

impl Drop for Changing<'_> {
    fn drop(&mut self) {
        self.0.state.lock().changing = false;
        self.0.changed.notify_all();
    }
}

/// Marks a restore as over when dropped, even by a panic, so that later changes never wait for it.
struct Restoring<'a>(&'a DisplayChanges, u64);

impl Drop for Restoring<'_> {
    fn drop(&mut self) {
        self.0.finish(self.1);
    }
}

impl DisplayChanges {
    pub fn new(
        delay: Duration,
        is_idle: impl Fn() -> bool + Send + Sync + 'static,
        restore: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            delay,
            is_idle: Box::new(is_idle),
            restore: Box::new(restore),
            turn: FairMutex::new(()),
            state: Mutex::default(),
            changed: Condvar::new(),
        })
    }

    /// Restores the display modes after the delay, unless a viewer connects or a display changes
    /// before then. Replaces a restore that is still waiting.
    pub fn schedule_restore(self: &Arc<Self>) {
        let id = {
            let mut state = self.state.lock();
            state.cancelled = state.scheduled;
            state.scheduled += 1;
            state.scheduled
        };
        self.changed.notify_all();
        let changes = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("display-restore".into())
            .spawn(move || changes.run_restore(id));
        if let Err(error) = spawned {
            log::error!("Could not schedule the display restore: {error}");
            self.finish(id);
        }
    }

    pub fn cancel_restore(&self) {
        let mut state = self.state.lock();
        state.cancelled = state.scheduled;
        self.changed.notify_all();
    }

    /// Runs `change` once earlier changes and any restore are over. A failed change puts back the
    /// restore it cancelled.
    pub fn run<T>(self: &Arc<Self>, change: impl FnOnce() -> Result<T>) -> Result<T> {
        let _turn = self.turn.lock();
        let (changing, had_pending_restore) = self.begin_change();
        let result = change();
        drop(changing);
        if result.is_err() && had_pending_restore && (self.is_idle)() && !self.is_restore_pending()
        {
            self.schedule_restore();
        }
        result
    }

    fn begin_change(&self) -> (Changing<'_>, bool) {
        let mut state = self.state.lock();
        state.changing = true;
        let had_pending_restore = state.is_restore_pending();
        while state.is_restore_pending() {
            state.cancelled = state.scheduled;
            self.changed.notify_all();
            self.changed.wait(&mut state);
        }
        (Changing(self), had_pending_restore)
    }

    fn is_restore_pending(&self) -> bool {
        self.state.lock().is_restore_pending()
    }

    fn run_restore(&self, id: u64) {
        let _restoring = Restoring(self, id);
        if self.wait_until_due(id) && (self.is_idle)() {
            (self.restore)();
        }
    }

    /// False when the restore was cancelled first.
    fn wait_until_due(&self, id: u64) -> bool {
        let mut state = self.state.lock();
        while state.finished + 1 < id {
            self.changed.wait(&mut state);
        }
        let due_at = Instant::now() + self.delay;
        loop {
            if state.cancelled >= id {
                return false;
            }
            if Instant::now() < due_at {
                self.changed.wait_until(&mut state, due_at);
            } else if state.changing {
                self.changed.wait(&mut state);
            } else {
                return true;
            }
        }
    }

    fn finish(&self, id: u64) {
        let mut state = self.state.lock();
        while state.finished + 1 < id {
            self.changed.wait(&mut state);
        }
        state.finished = id;
        self.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    use remota_core::PlatformError;

    use super::*;
    use crate::fakes::wait_until;

    const SHORT: Duration = Duration::from_millis(40);
    const LONG: Duration = Duration::from_secs(60);

    struct Bench {
        changes: Arc<DisplayChanges>,
        idle: Arc<AtomicBool>,
        restores: Arc<AtomicUsize>,
    }

    fn bench(delay: Duration) -> Bench {
        let idle = Arc::new(AtomicBool::new(true));
        let restores = Arc::new(AtomicUsize::new(0));
        let (is_idle, count) = (Arc::clone(&idle), Arc::clone(&restores));
        let changes = DisplayChanges::new(
            delay,
            move || is_idle.load(SeqCst),
            move || {
                count.fetch_add(1, SeqCst);
            },
        );
        Bench {
            changes,
            idle,
            restores,
        }
    }

    impl Bench {
        fn settle(&self) {
            assert!(wait_until(|| !self.changes.is_restore_pending()));
        }
    }

    #[test]
    fn restores_once_after_the_delay() {
        let b = bench(SHORT);
        let started = Instant::now();
        b.changes.schedule_restore();
        b.changes.schedule_restore();
        b.settle();
        assert_eq!(b.restores.load(SeqCst), 1);
        assert!(started.elapsed() >= SHORT);
    }

    #[test]
    fn a_viewer_that_returns_keeps_its_mode() {
        let b = bench(LONG);
        b.changes.schedule_restore();
        b.changes.cancel_restore();
        b.settle();
        assert_eq!(b.restores.load(SeqCst), 0);

        let b = bench(SHORT);
        b.idle.store(false, SeqCst);
        b.changes.schedule_restore();
        b.settle();
        assert_eq!(
            b.restores.load(SeqCst),
            0,
            "a viewer is connected when the delay is over"
        );
    }

    #[test]
    fn a_change_cancels_the_restore_and_a_failed_one_puts_it_back() {
        let b = bench(LONG);
        b.changes.schedule_restore();
        b.changes.run(|| Ok(())).unwrap();
        assert!(!b.changes.is_restore_pending());

        b.changes.schedule_restore();
        let failure = PlatformError::new("no", 422);
        assert_eq!(
            b.changes.run(|| Err::<(), _>(failure.clone())),
            Err(failure.clone())
        );
        assert!(b.changes.is_restore_pending());

        b.idle.store(false, SeqCst);
        assert!(b.changes.run(|| Err::<(), _>(failure.clone())).is_err());
        assert!(!b.changes.is_restore_pending(), "a viewer is connected");

        b.idle.store(true, SeqCst);
        assert!(b.changes.run(|| Err::<(), _>(failure)).is_err());
        assert!(
            !b.changes.is_restore_pending(),
            "nothing was pending before the change"
        );
    }

    #[test]
    fn changes_never_overlap_each_other_or_a_restore() {
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let restores = Arc::new(AtomicUsize::new(0));
        let work = {
            let (running, most) = (Arc::clone(&running), Arc::clone(&most));
            move || {
                most.fetch_max(running.fetch_add(1, SeqCst) + 1, SeqCst);
                thread::sleep(Duration::from_millis(5));
                running.fetch_sub(1, SeqCst);
            }
        };
        let (restore, count) = (work.clone(), Arc::clone(&restores));
        let changes = DisplayChanges::new(
            Duration::ZERO,
            || true,
            move || {
                restore();
                count.fetch_add(1, SeqCst);
            },
        );
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..5 {
                        changes
                            .run(|| {
                                work();
                                Ok(())
                            })
                            .unwrap();
                        changes.schedule_restore();
                    }
                });
            }
        });
        assert!(wait_until(|| !changes.is_restore_pending()));
        assert_eq!(most.load(SeqCst), 1);
        assert!(restores.load(SeqCst) >= 1, "the last restore runs");
    }

    #[test]
    fn a_restore_waits_for_a_running_change() {
        let b = bench(Duration::ZERO);
        b.changes
            .run(|| {
                b.changes.schedule_restore();
                thread::sleep(SHORT);
                assert_eq!(b.restores.load(SeqCst), 0);
                Ok(())
            })
            .unwrap();
        b.settle();
        assert_eq!(b.restores.load(SeqCst), 1);
    }

    #[test]
    fn a_panicking_restore_does_not_block_the_next_change() {
        let changes = DisplayChanges::new(Duration::ZERO, || true, || panic!("boom"));
        changes.schedule_restore();
        let next = thread::spawn(move || changes.run(|| Ok(())));
        assert!(wait_until(|| next.is_finished()));
        next.join().unwrap().unwrap();
    }

    #[test]
    fn a_panicking_change_does_not_block_the_next() {
        let b = bench(LONG);
        let changes = Arc::clone(&b.changes);
        assert!(
            thread::spawn(move || changes.run(|| -> Result<()> { panic!("boom") }))
                .join()
                .is_err()
        );
        b.changes.run(|| Ok(())).unwrap();
    }
}
