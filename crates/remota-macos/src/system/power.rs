//! Wakes a sleeping display for an incoming viewer and keeps it awake while one is connected.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use dispatch2::{DispatchQoS, DispatchQueue, DispatchTime, GlobalQueueIdentifier};
use objc2_core_foundation::CFString;
use objc2_io_kit::{
    IOPMAssertionCreateWithName, IOPMAssertionDeclareUserActivity, IOPMAssertionID,
    IOPMAssertionRelease, IOPMUserActiveType, kIOPMAssertionLevelOn, kIOPMNullAssertionID,
    kIOReturnSuccess,
};
use parking_lot::Mutex;
use remota_core::{brand, clock};

const WAKE_ASSERTION_TIMEOUT: Duration = Duration::from_secs(30);
/// Rest this close to the deadline is not worth another timer.
const TIMER_SLACK: Duration = Duration::from_millis(10);

/// Declares local user activity, which wakes a dark or sleeping display at once. Does nothing
/// when that already happened less than `min_interval` ago.
pub fn wake_display(min_interval: Duration) {
    shared().wake_display(min_interval);
}

/// Prevents idle display sleep for as long as at least one viewer is connected.
pub fn set_session_active(active: bool) {
    shared().set_session_active(active);
}

fn shared() -> &'static Arc<Power<IoKit>> {
    static SHARED: OnceLock<Arc<Power<IoKit>>> = OnceLock::new();
    SHARED.get_or_init(|| Power::new(IoKit))
}

/// The power-management calls, replaced in tests.
trait PowerOps: Send + Sync + 'static {
    /// Renews `existing`, or takes a new assertion.
    fn declare_user_activity(&self, existing: Option<IOPMAssertionID>) -> Option<IOPMAssertionID>;
    fn prevent_display_sleep(&self) -> Option<IOPMAssertionID>;
    fn release(&self, assertion: IOPMAssertionID);
    /// Monotonic time that stands still while the machine sleeps.
    fn now(&self) -> Duration;
    /// Must not run `action` before returning.
    fn schedule(&self, delay: Duration, action: Box<dyn FnOnce() + Send>);
}

#[derive(Default)]
struct State {
    display_sleep: Option<IOPMAssertionID>,
    user_activity: Option<IOPMAssertionID>,
    session_active: bool,
    last_declared: Duration,
    release_at: Duration,
    /// A timer whose token is no longer current has been cancelled.
    timer_token: u64,
    timer_armed: bool,
}

struct Power<O> {
    ops: O,
    state: Mutex<State>,
}

impl<O: PowerOps> Power<O> {
    fn new(ops: O) -> Arc<Self> {
        Arc::new(Self {
            ops,
            state: Mutex::default(),
        })
    }

    fn wake_display(self: &Arc<Self>, min_interval: Duration) {
        let now = self.ops.now();
        let mut state = self.state.lock();
        self.declare_user_activity(&mut state, min_interval, now);
        if !state.session_active && state.user_activity.is_some() {
            state.release_at = now + WAKE_ASSERTION_TIMEOUT;
            if !state.timer_armed {
                self.arm_release_timer(&mut state, WAKE_ASSERTION_TIMEOUT);
            }
        }
    }

    fn set_session_active(&self, active: bool) {
        let now = self.ops.now();
        let mut state = self.state.lock();
        state.session_active = active;
        state.timer_token += 1;
        state.timer_armed = false;
        if active {
            if state.display_sleep.is_none() {
                state.display_sleep = self.ops.prevent_display_sleep();
            }
            self.declare_user_activity(&mut state, Duration::ZERO, now);
        } else {
            for assertion in [state.display_sleep.take(), state.user_activity.take()] {
                assertion.into_iter().for_each(|id| self.ops.release(id));
            }
        }
    }

    fn declare_user_activity(&self, state: &mut State, min_interval: Duration, now: Duration) {
        let recent = now.saturating_sub(state.last_declared) < min_interval;
        if recent && state.user_activity.is_some() {
            return;
        }
        if let Some(assertion) = self.ops.declare_user_activity(state.user_activity) {
            state.user_activity = Some(assertion);
            state.last_declared = now;
        }
    }

    fn arm_release_timer(self: &Arc<Self>, state: &mut State, delay: Duration) {
        state.timer_token += 1;
        state.timer_armed = true;
        let token = state.timer_token;
        let power = Arc::downgrade(self);
        let action = move || {
            if let Some(power) = power.upgrade() {
                power.release_timer_fired(token);
            }
        };
        self.ops.schedule(delay, Box::new(action));
    }

    fn release_timer_fired(self: &Arc<Self>, token: u64) {
        let now = self.ops.now();
        let mut state = self.state.lock();
        if token != state.timer_token {
            return;
        }
        state.timer_armed = false;
        if state.session_active || state.user_activity.is_none() {
            return;
        }
        let remaining = state.release_at.saturating_sub(now);
        if remaining > TIMER_SLACK {
            self.arm_release_timer(&mut state, remaining);
        } else if let Some(assertion) = state.user_activity.take() {
            self.ops.release(assertion);
        }
    }
}

struct IoKit;

impl PowerOps for IoKit {
    fn declare_user_activity(&self, existing: Option<IOPMAssertionID>) -> Option<IOPMAssertionID> {
        let name = CFString::from_str(&format!("{} remote desktop session", brand::APP_NAME));
        let mut id = existing.unwrap_or(kIOPMNullAssertionID);
        // SAFETY: `id` is a valid out pointer holding either null or our own assertion.
        let result = unsafe {
            IOPMAssertionDeclareUserActivity(Some(&name), IOPMUserActiveType::Local, &mut id)
        };
        (result == kIOReturnSuccess && id != kIOPMNullAssertionID).then_some(id)
    }

    fn prevent_display_sleep(&self) -> Option<IOPMAssertionID> {
        let kind = CFString::from_static_str("PreventUserIdleDisplaySleep");
        let name = CFString::from_str(&format!(
            "Active {} remote desktop session",
            brand::APP_NAME
        ));
        let mut id = kIOPMNullAssertionID;
        // SAFETY: both strings are set and `id` is a valid out pointer.
        let result = unsafe {
            IOPMAssertionCreateWithName(Some(&kind), kIOPMAssertionLevelOn, Some(&name), &mut id)
        };
        (result == kIOReturnSuccess && id != kIOPMNullAssertionID).then_some(id)
    }

    fn release(&self, assertion: IOPMAssertionID) {
        IOPMAssertionRelease(assertion);
    }

    fn now(&self) -> Duration {
        Duration::from_nanos(clock::now_ns())
    }

    fn schedule(&self, delay: Duration, action: Box<dyn FnOnce() + Send>) {
        let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
            DispatchQoS::Utility,
        ));
        let when = DispatchTime::try_from(delay).unwrap_or(DispatchTime::NOW);
        // Never fails: dispatch2 returns a `Result` only for a check it does not make yet.
        let _ = queue.after(when, action);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeState {
        now: Duration,
        next_id: IOPMAssertionID,
        held: Vec<IOPMAssertionID>,
        declared: usize,
        timers: Vec<(Duration, Box<dyn FnOnce() + Send>)>,
    }

    impl FakeState {
        fn take_id(&mut self) -> IOPMAssertionID {
            self.next_id += 1;
            self.held.push(self.next_id);
            self.next_id
        }
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<FakeState>>);

    impl PowerOps for Fake {
        fn declare_user_activity(
            &self,
            existing: Option<IOPMAssertionID>,
        ) -> Option<IOPMAssertionID> {
            let mut fake = self.0.lock();
            fake.declared += 1;
            Some(existing.unwrap_or_else(|| fake.take_id()))
        }
        fn prevent_display_sleep(&self) -> Option<IOPMAssertionID> {
            Some(self.0.lock().take_id())
        }
        fn release(&self, assertion: IOPMAssertionID) {
            let mut fake = self.0.lock();
            let index = fake
                .held
                .iter()
                .position(|id| *id == assertion)
                .expect("held");
            fake.held.remove(index);
        }
        fn now(&self) -> Duration {
            self.0.lock().now
        }
        fn schedule(&self, delay: Duration, action: Box<dyn FnOnce() + Send>) {
            self.0.lock().timers.push((delay, action));
        }
    }

    impl Fake {
        fn advance(&self, seconds: u64) {
            self.0.lock().now += Duration::from_secs(seconds);
        }
        fn held(&self) -> usize {
            self.0.lock().held.len()
        }
        fn declared(&self) -> usize {
            self.0.lock().declared
        }
        /// Runs the oldest timer and returns the delay it was armed with.
        fn fire(&self) -> Duration {
            let (delay, action) = self.0.lock().timers.remove(0);
            action();
            delay
        }
        fn timers(&self) -> usize {
            self.0.lock().timers.len()
        }
    }

    fn power() -> (Arc<Power<Fake>>, Fake) {
        let fake = Fake::default();
        (Power::new(fake.clone()), fake)
    }

    #[test]
    fn a_wake_without_a_session_lets_go_after_thirty_seconds() {
        let (power, fake) = power();
        power.wake_display(Duration::ZERO);
        assert_eq!((fake.held(), fake.timers()), (1, 1));
        fake.advance(30);
        assert_eq!(fake.fire(), Duration::from_secs(30));
        assert_eq!((fake.held(), fake.timers()), (0, 0));
    }

    #[test]
    fn a_later_wake_extends_the_same_timer() {
        let (power, fake) = power();
        power.wake_display(Duration::ZERO);
        fake.advance(20);
        power.wake_display(Duration::ZERO);
        assert_eq!((fake.held(), fake.timers()), (1, 1));
        fake.advance(10);
        fake.fire();
        assert_eq!((fake.held(), fake.timers()), (1, 1));
        fake.advance(20);
        assert_eq!(fake.fire(), Duration::from_secs(20));
        assert_eq!(fake.held(), 0);
    }

    #[test]
    fn a_session_holds_both_assertions_and_cancels_the_timer() {
        let (power, fake) = power();
        power.wake_display(Duration::ZERO);
        power.set_session_active(true);
        power.set_session_active(true);
        assert_eq!(fake.held(), 2);
        fake.advance(60);
        fake.fire();
        assert_eq!(fake.held(), 2);
        power.set_session_active(false);
        assert_eq!(fake.held(), 0);
    }

    #[test]
    fn repeated_wakes_are_limited_by_the_interval() {
        let (power, fake) = power();
        let interval = Duration::from_secs(1);
        power.wake_display(interval);
        power.wake_display(interval);
        assert_eq!(fake.declared(), 1);
        power.wake_display(Duration::ZERO);
        assert_eq!(fake.declared(), 2);
        fake.advance(1);
        power.wake_display(interval);
        assert_eq!(fake.declared(), 3);
    }
}
