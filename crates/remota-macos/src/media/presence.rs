//! What this Mac does while somebody watches it: stays awake, avoids App Nap, and notices when
//! its displays come and go.

use std::ffi::c_void;
use std::sync::Arc;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_app_kit::{NSWorkspace, NSWorkspaceScreensDidWakeNotification};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayChangeSummaryFlags as Change,
    CGDisplayRegisterReconfigurationCallback, CGDisplayRemoveReconfigurationCallback, CGError,
};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, ns_string};
use parking_lot::Mutex;

use super::shared::ThreadSafe;
use crate::main_thread;
use crate::system::power;

pub(super) type ChangeHandler = Arc<dyn Fn() + Send + Sync>;

/// Told whether any session exists.
pub(super) type Presence = Box<dyn Fn(bool) + Send + Sync>;

/// The real thing. `on_display_change` runs on the main thread, only while a session exists.
pub(super) fn system_presence(on_display_change: ChangeHandler) -> Presence {
    let watch: Arc<Mutex<Option<ThreadSafe<Watch>>>> = Arc::default();
    Box::new(move |active| {
        power::set_session_active(active);
        let (watch, handler) = (watch.clone(), on_display_change.clone());
        main_thread::run_async(move |mtm| {
            let mut watch = watch.lock();
            if !active {
                *watch = None;
            } else if watch.is_none() {
                // SAFETY: made, used and dropped only here, on the main thread.
                *watch = Some(unsafe { ThreadSafe::new(Watch::start(handler, mtm)) });
            }
        });
    })
}

struct Watch {
    screens_woke: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    activity: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    /// Registered with CoreGraphics by address.
    reconfiguration: Option<Box<ChangeHandler>>,
}

impl Watch {
    fn start(handler: ChangeHandler, _mtm: MainThreadMarker) -> Self {
        let on_wake = handler.clone();
        let block = RcBlock::new(move |_| on_wake());
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        // SAFETY: the block only captures a `Send + Sync` handler. Without a queue it runs on the
        // thread that posts, which for this notification is the main one.
        let screens_woke = unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceScreensDidWakeNotification),
                None,
                None,
                &block,
            )
        };
        let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
            NSActivityOptions::UserInitiated | NSActivityOptions::LatencyCritical,
            ns_string!("Active Remota remote desktop session"),
        );
        let handler = Box::new(handler);
        // SAFETY: `handler` stays at this address until `drop` has removed the callback.
        let status = unsafe {
            CGDisplayRegisterReconfigurationCallback(
                Some(display_changed),
                (&raw const *handler).cast_mut().cast(),
            )
        };
        let reconfiguration = (status == CGError::Success).then_some(handler);
        Self {
            screens_woke,
            activity,
            reconfiguration,
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        // SAFETY: both tokens came from the calls they are handed back to, and the callback is
        // removed on the thread it runs on, so it cannot be running now.
        unsafe {
            center.removeObserver(self.screens_woke.as_ref());
            NSProcessInfo::processInfo().endActivity(&self.activity);
            if let Some(handler) = &self.reconfiguration {
                CGDisplayRemoveReconfigurationCallback(
                    Some(display_changed),
                    (&raw const **handler).cast_mut().cast(),
                );
            }
        }
    }
}

unsafe extern "C-unwind" fn display_changed(
    _display: CGDirectDisplayID,
    change: Change,
    handler: *mut c_void,
) {
    if !is_relevant(change) {
        return;
    }
    // SAFETY: `Watch` registers a pointer to its handler and keeps it valid while registered.
    if let Some(handler) = unsafe { handler.cast::<ChangeHandler>().as_ref() } {
        handler();
    }
}

/// Displays that come, go or start mirroring need a new stream. Mode changes do not.
fn is_relevant(change: Change) -> bool {
    !change.contains(Change::BeginConfigurationFlag)
        && change.intersects(
            Change::AddFlag
                | Change::RemoveFlag
                | Change::EnabledFlag
                | Change::DisabledFlag
                | Change::MirrorFlag
                | Change::UnMirrorFlag,
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_finished_topology_changes_matter() {
        assert!(is_relevant(Change::AddFlag));
        assert!(is_relevant(Change::UnMirrorFlag | Change::SetModeFlag));
        assert!(!is_relevant(Change::SetModeFlag));
        assert!(!is_relevant(
            Change::BeginConfigurationFlag | Change::AddFlag
        ));
        assert!(!is_relevant(Change::empty()));
    }
}
