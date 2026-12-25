//! Tells when the network comes back, through the system's path monitor.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};

use block2::{DynBlock, RcBlock};
use dispatch2::{DispatchQueue, DispatchRetained};

const SATISFIED: i32 = 1;

#[link(name = "Network", kind = "framework")]
unsafe extern "C" {
    fn nw_path_monitor_create() -> Option<NonNull<c_void>>;
    fn nw_path_monitor_set_queue(monitor: NonNull<c_void>, queue: &DispatchQueue);
    fn nw_path_monitor_set_update_handler(
        monitor: NonNull<c_void>,
        handler: &DynBlock<dyn Fn(NonNull<c_void>)>,
    );
    fn nw_path_monitor_start(monitor: NonNull<c_void>);
    fn nw_path_monitor_cancel(monitor: NonNull<c_void>);
    fn nw_path_get_status(path: NonNull<c_void>) -> i32;
    fn nw_release(object: NonNull<c_void>);
}

pub struct NetworkMonitor {
    monitor: NonNull<c_void>,
    _queue: DispatchRetained<DispatchQueue>,
}

impl NetworkMonitor {
    /// Calls `available` on a background queue each time a usable network path appears or changes,
    /// except for the state found at the start.
    pub fn start(available: impl Fn() + Send + Sync + 'static) -> Option<Self> {
        // SAFETY: takes no arguments; returns an object we own, or null.
        let monitor = unsafe { nw_path_monitor_create() }?;
        let queue = DispatchQueue::new("app.remota.host.network", None);
        let started = AtomicBool::new(false);
        let handler = RcBlock::new(move |path| {
            // SAFETY: the monitor passes a valid path for the duration of the call.
            let satisfied = unsafe { nw_path_get_status(path) } == SATISFIED;
            if started.swap(true, Ordering::Relaxed) && satisfied {
                available();
            }
        });
        // SAFETY: `monitor` and `queue` are valid, and the monitor copies the block, whose
        // captures are `Send + Sync`.
        unsafe {
            nw_path_monitor_set_queue(monitor, &queue);
            nw_path_monitor_set_update_handler(monitor, &handler);
            nw_path_monitor_start(monitor);
        }
        Some(Self {
            monitor,
            _queue: queue,
        })
    }
}

impl Drop for NetworkMonitor {
    fn drop(&mut self) {
        // SAFETY: we own the monitor and do not use it again.
        unsafe {
            nw_path_monitor_cancel(self.monitor);
            nw_release(self.monitor);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_and_stops_without_reporting_the_initial_state() {
        let calls = std::sync::Arc::new(AtomicBool::new(false));
        let seen = calls.clone();
        let monitor = NetworkMonitor::start(move || seen.store(true, Ordering::Relaxed));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(monitor.is_some());
        drop(monitor);
        assert!(!calls.load(Ordering::Relaxed));
    }
}
