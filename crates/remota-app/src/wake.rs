//! Tells when the Mac wakes from sleep.

use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_app_kit::{NSWorkspace, NSWorkspaceDidWakeNotification};
use objc2_foundation::{NSNotification, NSNotificationCenter};

pub struct WakeObserver {
    center: Retained<NSNotificationCenter>,
    token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

/// Calls `woke` until the result is dropped.
pub fn observe(woke: impl Fn() + Send + Sync + 'static) -> WakeObserver {
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    let block = RcBlock::new(move |_: NonNull<NSNotification>| woke());
    // SAFETY: the name is a system constant, no object or queue is given, and the block may run on
    // any thread because its captures are `Send + Sync`.
    let token = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceDidWakeNotification),
            None,
            None,
            &block,
        )
    };
    WakeObserver { center, token }
}

impl Drop for WakeObserver {
    fn drop(&mut self) {
        // SAFETY: `token` came from this center.
        unsafe { self.center.removeObserver(self.token.as_ref()) };
    }
}
