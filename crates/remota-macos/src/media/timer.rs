//! A one-shot timer that fires on a dispatch queue and can be moved or silenced.

use std::ptr;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{
    _dispatch_source_type_timer, DispatchObject, DispatchQueue, DispatchRetained, DispatchSource,
    DispatchTime,
};

pub(super) struct QueueTimer(DispatchRetained<DispatchSource>);

impl QueueTimer {
    /// `handler` must not keep the timer's owner alive.
    pub(super) fn new(queue: &DispatchQueue, handler: impl Fn() + Send + 'static) -> Self {
        // SAFETY: a timer source takes no handle or mask.
        let source = unsafe {
            DispatchSource::new(
                ptr::from_ref(&_dispatch_source_type_timer).cast_mut(),
                0,
                0,
                Some(queue),
            )
        };
        let timer = Self(source);
        timer.disarm();
        let block = RcBlock::new(handler);
        // SAFETY: the source copies the block, which only ever runs on `queue`.
        unsafe {
            timer
                .0
                .set_event_handler_with_block(RcBlock::as_ptr(&block))
        };
        timer.0.activate();
        timer
    }

    /// Fires once after `delay`, replacing any earlier plan.
    pub(super) fn arm(&self, delay: Duration, leeway: Duration) {
        let nanos = |time: Duration| i64::try_from(time.as_nanos()).unwrap_or(i64::MAX);
        let start = DispatchTime::NOW.time(nanos(delay));
        self.0
            .set_timer(start, DispatchTime::FOREVER.0, nanos(leeway) as u64);
    }

    pub(super) fn disarm(&self) {
        self.0
            .set_timer(DispatchTime::FOREVER, DispatchTime::FOREVER.0, 0);
    }
}

impl Drop for QueueTimer {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn fires_once_per_arming_and_not_after_disarming() {
        let queue = DispatchQueue::new("remota.test.timer", None);
        let (tx, rx) = mpsc::channel();
        let timer = QueueTimer::new(&queue, move || tx.send(()).unwrap());
        let ms = Duration::from_millis;
        assert!(rx.recv_timeout(ms(30)).is_err());
        timer.arm(ms(10), ms(1));
        assert!(rx.recv_timeout(ms(1000)).is_ok());
        assert!(rx.recv_timeout(ms(50)).is_err());
        timer.arm(ms(40), ms(1));
        timer.disarm();
        assert!(rx.recv_timeout(ms(100)).is_err());
    }
}
