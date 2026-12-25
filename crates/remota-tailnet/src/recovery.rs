//! Reconnects to Tailscale after disconnects, wake and network changes, with bounded retries.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

#[derive(Debug, Clone, Copy)]
pub struct RecoveryTiming {
    /// Between waking up and the first check; the network needs a moment.
    pub wake_delay: Duration,
    pub network_debounce: Duration,
    pub fast_interval: Duration,
    pub fast_retries: usize,
    /// Used once the fast retries are spent, for as long as it takes.
    pub slow_interval: Duration,
}

impl Default for RecoveryTiming {
    fn default() -> Self {
        Self {
            wake_delay: Duration::from_secs(2),
            network_debounce: Duration::from_secs(1),
            fast_interval: Duration::from_secs(5),
            fast_retries: 6,
            slow_interval: Duration::from_secs(30),
        }
    }
}

/// Checks the connection, configuring it if needed, and returns whether it is up.
pub(crate) type SyncFn = Box<dyn Fn(&Cancellation) -> bool + Send + Sync>;
/// Waits, returning false when cancelled. Tests replace it.
type SleepFn = Box<dyn Fn(Duration, &Cancellation) -> bool + Send + Sync>;

/// One check in progress, which later callers wait for instead of starting their own.
struct SyncRun {
    generation: u64,
    result: Mutex<Option<bool>>,
}

#[derive(Default)]
struct State {
    /// Changes whenever a retry loop starts or ends, which outdates everything begun before.
    generation: u64,
    recovering: bool,
    active_sync: Option<Arc<SyncRun>>,
    stopped: bool,
}

struct Shared {
    timing: RecoveryTiming,
    sync: SyncFn,
    sleep: SleepFn,
    state: Mutex<State>,
    changed: Condvar,
}

/// Tells long-running work that it is no longer wanted.
pub(crate) struct Cancellation {
    shared: Arc<Shared>,
    /// The retry loop this belongs to; `None` is cancelled only by `stop`.
    generation: Option<u64>,
}

impl Cancellation {
    fn applies_to(&self, state: &State) -> bool {
        state.stopped
            || self
                .generation
                .is_some_and(|generation| generation != state.generation)
    }

    pub fn is_cancelled(&self) -> bool {
        self.applies_to(&self.shared.state.lock())
    }

    /// Returns false as soon as it is cancelled.
    pub fn sleep(&self, duration: Duration) -> bool {
        let deadline = Instant::now() + duration;
        let mut state = self.shared.state.lock();
        while !self.applies_to(&state) {
            if self
                .shared
                .changed
                .wait_until(&mut state, deadline)
                .timed_out()
            {
                return !self.applies_to(&state);
            }
        }
        false
    }
}

/// Keeps the tailnet connection up. Dropping it stops everything.
pub struct RecoveryController {
    shared: Arc<Shared>,
}

impl Drop for RecoveryController {
    fn drop(&mut self) {
        self.stop();
    }
}

impl RecoveryController {
    pub(crate) fn new(timing: RecoveryTiming, sync: SyncFn) -> Self {
        Self::with_sleep(
            timing,
            sync,
            Box::new(|duration, cancellation| cancellation.sleep(duration)),
        )
    }

    fn with_sleep(timing: RecoveryTiming, sync: SyncFn, sleep: SleepFn) -> Self {
        let (state, changed) = Default::default();
        Self {
            shared: Arc::new(Shared {
                timing,
                sync,
                sleep,
                state,
                changed,
            }),
        }
    }

    pub fn is_recovering(&self) -> bool {
        self.shared.state.lock().recovering
    }

    /// Checks the connection now, or waits for the check already running, and returns whether it is
    /// up. A failure starts the retry loop. Blocks for seconds, so keep it off the main thread.
    pub fn sync_now(&self) -> bool {
        let caller = Cancellation {
            shared: self.shared.clone(),
            generation: None,
        };
        self.shared.perform_sync(&caller, false)
    }

    pub fn handle_wake(&self) {
        self.shared.start_loop(
            &mut self.shared.state.lock(),
            Some(self.shared.timing.wake_delay),
        );
    }

    /// The machine got a working network path.
    pub fn handle_network_satisfied(&self, is_connected: bool) {
        if !is_connected {
            self.shared.start_loop(
                &mut self.shared.state.lock(),
                Some(self.shared.timing.network_debounce),
            );
        }
    }

    pub fn stop(&self) {
        let mut state = self.shared.state.lock();
        state.stopped = true;
        state.active_sync = None;
        self.shared.cancel_loop(&mut state);
    }
}

impl Shared {
    /// `fresh` insists on a check that began after the latest wake or network change.
    fn perform_sync(self: &Arc<Self>, caller: &Cancellation, fresh: bool) -> bool {
        let mut state = self.state.lock();
        while let Some(running) = state.active_sync.clone() {
            let result = loop {
                if let Some(result) = *running.result.lock() {
                    break result;
                }
                self.changed.wait(&mut state);
            };
            if !fresh || running.generation == state.generation {
                return result;
            }
            if caller.applies_to(&state) {
                return false;
            }
        }
        if caller.applies_to(&state) {
            return false;
        }
        let run = Arc::new(SyncRun {
            generation: state.generation,
            result: Mutex::new(None),
        });
        state.active_sync = Some(run.clone());
        drop(state);

        let cancellation = Cancellation {
            shared: self.clone(),
            generation: None,
        };
        // A panic must not leave everyone else waiting for this result.
        let connected =
            catch_unwind(AssertUnwindSafe(|| (self.sync)(&cancellation))).unwrap_or(false);

        let mut state = self.state.lock();
        self.update_connection_state(&mut state, connected, run.generation);
        state
            .active_sync
            .take_if(|active| Arc::ptr_eq(active, &run));
        *run.result.lock() = Some(connected);
        self.changed.notify_all();
        connected
    }

    /// `generation` is when the check began: an old success must not cancel a newer pending check.
    fn update_connection_state(
        self: &Arc<Self>,
        state: &mut State,
        connected: bool,
        generation: u64,
    ) {
        if state.stopped {
            return;
        }
        if !connected && !state.recovering {
            self.start_loop(state, None);
        } else if connected && generation == state.generation {
            self.cancel_loop(state);
        }
    }

    fn cancel_loop(&self, state: &mut State) {
        state.generation = state.generation.wrapping_add(1);
        state.recovering = false;
        self.changed.notify_all();
    }

    /// Replaces any running loop. With `first_check`, checks after that delay instead of assuming
    /// the connection was just found down.
    fn start_loop(self: &Arc<Self>, state: &mut State, first_check: Option<Duration>) {
        if state.stopped {
            return;
        }
        self.cancel_loop(state);
        let cancellation = Cancellation {
            shared: self.clone(),
            generation: Some(state.generation),
        };
        let started = thread::Builder::new()
            .name("remota-tailnet".into())
            .spawn(move || {
                let shared = &cancellation.shared;
                shared.retry_until_connected(&cancellation, first_check);
                let mut state = shared.state.lock();
                if !cancellation.applies_to(&state) {
                    state.recovering = false;
                }
            });
        match started {
            Ok(_) => state.recovering = true,
            Err(error) => log::error!("Could not start Tailscale recovery: {error}"),
        }
    }

    fn retry_until_connected(
        self: &Arc<Self>,
        loop_: &Cancellation,
        first_check: Option<Duration>,
    ) {
        let timing = &self.timing;
        let fast = std::iter::repeat_n(timing.fast_interval, timing.fast_retries);
        let delays = first_check
            .into_iter()
            .chain(fast)
            .chain(std::iter::repeat(timing.slow_interval));
        for delay in delays {
            if !(self.sleep)(delay, loop_) || loop_.is_cancelled() {
                return;
            }
            if self.perform_sync(loop_, true) || loop_.is_cancelled() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    use super::*;
    use crate::testing::eventually;

    const fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn timing(fast_retries: usize) -> RecoveryTiming {
        RecoveryTiming {
            wake_delay: ms(2),
            network_debounce: ms(1),
            fast_interval: ms(5),
            fast_retries,
            slow_interval: ms(30),
        }
    }

    /// A controller whose sleeps are recorded and instant, and which connects on the nth attempt.
    struct Scripted {
        controller: RecoveryController,
        attempts: Arc<AtomicUsize>,
        sleeps: Arc<Mutex<Vec<Duration>>>,
    }

    impl Scripted {
        fn new(fast_retries: usize, connects_on: usize) -> Self {
            let attempts = Arc::new(AtomicUsize::new(0));
            let sleeps = Arc::new(Mutex::new(vec![]));
            let (counter, recorder) = (attempts.clone(), sleeps.clone());
            let controller = RecoveryController::with_sleep(
                timing(fast_retries),
                Box::new(move |_| counter.fetch_add(1, SeqCst) + 1 >= connects_on),
                Box::new(move |duration, _| {
                    recorder.lock().push(duration);
                    true
                }),
            );
            Self {
                controller,
                attempts,
                sleeps,
            }
        }

        fn wait_until_connected(&self, attempts: usize, sleeps: &[Duration]) {
            eventually("recovery", || {
                self.attempts.load(SeqCst) == attempts && !self.controller.is_recovering()
            });
            assert_eq!(*self.sleeps.lock(), sleeps);
        }
    }

    #[test]
    fn retries_fast_then_slow_and_stops_when_connected() {
        let scripted = Scripted::new(3, 5);
        // The first check fails and starts the loop, which then needs four more.
        assert!(!scripted.controller.sync_now());
        scripted.wait_until_connected(5, &[ms(5), ms(5), ms(5), ms(30)]);
    }

    #[test]
    fn a_second_disconnect_does_not_start_a_second_loop() {
        let release = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicUsize::new(0));
        let (gate, counter) = (release.clone(), entered.clone());
        let controller = RecoveryController::with_sleep(
            timing(3),
            Box::new(move |_| gate.load(SeqCst)),
            Box::new(move |_, cancellation| {
                counter.fetch_add(1, SeqCst);
                cancellation.sleep(Duration::from_secs(60))
            }),
        );
        assert!(!controller.sync_now());
        eventually("the loop", || entered.load(SeqCst) == 1);
        assert!(!controller.sync_now());
        assert!(controller.is_recovering());
        assert_eq!(entered.load(SeqCst), 1);
        // A manual check that succeeds ends the loop.
        release.store(true, SeqCst);
        assert!(controller.sync_now());
        assert!(!controller.is_recovering());
    }

    #[test]
    fn wake_waits_then_retries_until_connected() {
        let scripted = Scripted::new(2, 2);
        scripted.controller.handle_wake();
        scripted.wait_until_connected(2, &[ms(2), ms(5)]);
    }

    #[test]
    fn a_new_network_matters_only_while_disconnected() {
        let scripted = Scripted::new(2, 1);
        scripted.controller.handle_network_satisfied(true);
        assert!(!scripted.controller.is_recovering());
        assert_eq!(scripted.attempts.load(SeqCst), 0);
        scripted.controller.handle_network_satisfied(false);
        scripted.wait_until_connected(1, &[ms(1)]);
    }

    #[test]
    fn stop_interrupts_the_wait_and_prevents_a_restart() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (counter, enter, cancel) = (attempts.clone(), entered.clone(), cancelled.clone());
        let controller = RecoveryController::with_sleep(
            timing(2),
            Box::new(move |_| {
                counter.fetch_add(1, SeqCst);
                false
            }),
            Box::new(move |_, cancellation| {
                enter.store(true, SeqCst);
                let slept = cancellation.sleep(Duration::from_secs(60));
                cancel.store(!slept, SeqCst);
                slept
            }),
        );
        controller.handle_wake();
        eventually("the wait", || entered.load(SeqCst));
        assert!(controller.is_recovering());

        controller.stop();
        eventually("the interruption", || cancelled.load(SeqCst));
        controller.handle_wake();
        controller.handle_network_satisfied(false);
        assert!(!controller.sync_now());
        assert!(!controller.is_recovering());
        assert_eq!(attempts.load(SeqCst), 0);
    }

    /// Blocks its first check until released; later checks connect at once.
    struct Gated {
        controller: Arc<RecoveryController>,
        attempts: Arc<AtomicUsize>,
        release: Arc<AtomicBool>,
        first: thread::JoinHandle<bool>,
    }

    impl Gated {
        fn new(timing: RecoveryTiming) -> Self {
            let attempts = Arc::new(AtomicUsize::new(0));
            let release = Arc::new(AtomicBool::new(false));
            let (counter, gate) = (attempts.clone(), release.clone());
            let controller = Arc::new(RecoveryController::new(
                timing,
                Box::new(move |_| {
                    if counter.fetch_add(1, SeqCst) == 0 {
                        eventually("release", || gate.load(SeqCst));
                    }
                    true
                }),
            ));
            let syncing = controller.clone();
            let first = thread::spawn(move || syncing.sync_now());
            eventually("the first check", || attempts.load(SeqCst) == 1);
            Self {
                controller,
                attempts,
                release,
                first,
            }
        }
    }

    #[test]
    fn a_check_from_before_the_wake_does_not_cancel_the_one_after() {
        let gated = Gated::new(RecoveryTiming {
            wake_delay: ms(200),
            ..timing(2)
        });
        gated.controller.handle_wake();
        gated.release.store(true, SeqCst);
        assert!(gated.first.join().unwrap());
        assert!(gated.controller.is_recovering());
        assert_eq!(gated.attempts.load(SeqCst), 1);
        eventually("the check after waking", || {
            gated.attempts.load(SeqCst) == 2
        });
        eventually("the loop to end", || !gated.controller.is_recovering());
    }

    #[test]
    fn a_wake_check_that_overtakes_an_older_one_waits_and_then_runs_itself() {
        let gated = Gated::new(timing(2));
        gated.controller.handle_wake();
        thread::sleep(ms(30));
        assert_eq!(
            gated.attempts.load(SeqCst),
            1,
            "only one check runs at a time"
        );
        gated.release.store(true, SeqCst);
        assert!(gated.first.join().unwrap());
        eventually("the check after waking", || {
            gated.attempts.load(SeqCst) == 2
        });
        eventually("the loop to end", || !gated.controller.is_recovering());
    }

    #[test]
    fn simultaneous_callers_share_one_check() {
        let gated = Gated::new(timing(2));
        let callers: Vec<_> = (0..4)
            .map(|_| {
                let controller = gated.controller.clone();
                thread::spawn(move || controller.sync_now())
            })
            .collect();
        thread::sleep(ms(20));
        gated.release.store(true, SeqCst);
        assert!(callers.into_iter().all(|caller| caller.join().unwrap()));
        assert_eq!(gated.attempts.load(SeqCst), 1);
    }

    #[test]
    fn dropping_the_controller_ends_the_loop() {
        let scripted = Scripted::new(1, usize::MAX);
        scripted.controller.handle_wake();
        eventually("some attempts", || scripted.attempts.load(SeqCst) > 3);
        let attempts = scripted.attempts.clone();
        drop(scripted);
        eventually("silence", || {
            let before = attempts.load(SeqCst);
            thread::sleep(ms(20));
            attempts.load(SeqCst) == before
        });
    }
}
