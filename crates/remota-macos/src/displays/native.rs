//! The CoreGraphics and AppKit calls behind [`super::MacDisplays`], replaced by a fake in tests.

use std::collections::HashMap;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::time::Duration;

use objc2_app_kit::NSScreen;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFRetained, CFUUID, CGPoint, CGRect,
};
use objc2_core_graphics::{
    CGBeginDisplayConfiguration, CGCancelDisplayConfiguration, CGCompleteDisplayConfiguration,
    CGConfigureDisplayMirrorOfDisplay, CGConfigureDisplayOrigin, CGConfigureDisplayWithDisplayMode,
    CGConfigureOption, CGDisplayBounds, CGDisplayConfigRef, CGDisplayCopyAllDisplayModes,
    CGDisplayCopyDisplayMode, CGDisplayIsInMirrorSet, CGDisplayMirrorsDisplay, CGDisplayMode,
    CGDisplaySetDisplayMode, CGError, CGGetActiveDisplayList, CGGetOnlineDisplayList,
    CGMainDisplayID, kCGDisplayShowDuplicateLowResolutionModes, kCGNullDirectDisplay,
};
use objc2_foundation::{NSNumber, ns_string};
use remota_core::traits::DisplayId;
use remota_core::{PlatformError, Result};

use super::mode::OfferedMode;
use super::virtual_monitor::{MacVirtualMonitor, VirtualMonitor};
use crate::main_thread;

pub(super) trait DisplaySystem: Send + Sync {
    fn main_display(&self) -> DisplayId;
    fn active(&self) -> Vec<DisplayId>;
    fn online(&self) -> Vec<DisplayId>;
    /// AppKit's screens and their names.
    fn screens(&self) -> Vec<(DisplayId, String)>;
    /// The display `id` mirrors, or 0.
    fn mirror_source(&self, id: DisplayId) -> DisplayId;
    fn is_in_mirror_set(&self, id: DisplayId) -> bool;
    fn uuid(&self, id: DisplayId) -> Option<String>;
    fn bounds(&self, id: DisplayId) -> CGRect;
    fn current_mode(&self, id: DisplayId) -> Option<OfferedMode>;
    fn modes(&self, id: DisplayId) -> Vec<OfferedMode>;
    /// Lasts for the login session.
    fn set_mode(&self, id: DisplayId, mode: &OfferedMode) -> Result<()>;
    /// Lasts until this process ends. Returns whether it worked.
    fn set_mode_for_app(&self, id: DisplayId, mode: &OfferedMode) -> bool;
    /// Stops `id` from mirroring or being mirrored and places it at `origin`, putting its former
    /// mirrors back at `positions`.
    fn extend(
        &self,
        id: DisplayId,
        origin: CGPoint,
        positions: &HashMap<DisplayId, CGPoint>,
    ) -> Result<()>;
    fn connect_virtual(&self) -> Result<Arc<dyn VirtualMonitor>>;
    fn sleep(&self, duration: Duration);
}

#[link(name = "ColorSync", kind = "framework")]
unsafe extern "C-unwind" {
    /// Follows the create rule.
    safe fn CGDisplayCreateUUIDFromDisplayID(display: DisplayId) -> Option<NonNull<CFUUID>>;
}

type ListFn = unsafe extern "C-unwind" fn(u32, *mut DisplayId, *mut u32) -> CGError;

fn display_list(read: ListFn) -> Vec<DisplayId> {
    let mut count = 0;
    // SAFETY: a null list only asks for the count.
    if unsafe { read(0, ptr::null_mut(), &mut count) } != CGError::Success || count == 0 {
        return Vec::new();
    }
    let mut ids = vec![0; count as usize];
    // SAFETY: `ids` has room for `count` ids.
    if unsafe { read(count, ids.as_mut_ptr(), &mut count) } != CGError::Success {
        return Vec::new();
    }
    ids.truncate(count as usize);
    ids
}

/// An open display configuration, cancelled unless it is completed.
struct Transaction(CGDisplayConfigRef);

impl Transaction {
    fn begin() -> Result<Self> {
        let mut config: CGDisplayConfigRef = ptr::null_mut();
        // SAFETY: a valid out pointer.
        match unsafe { CGBeginDisplayConfiguration(&mut config) } {
            CGError::Success => Ok(Self(config)),
            _ => Err(PlatformError::internal("Cannot configure displays.")),
        }
    }

    /// Failures here surface when the transaction completes.
    fn stop_mirroring(&self, id: DisplayId) {
        // SAFETY: the transaction is open.
        unsafe { CGConfigureDisplayMirrorOfDisplay(self.0, id, kCGNullDirectDisplay) };
    }

    fn place(&self, id: DisplayId, origin: CGPoint) {
        // SAFETY: the transaction is open.
        unsafe { CGConfigureDisplayOrigin(self.0, id, origin.x as i32, origin.y as i32) };
    }

    fn set_mode(&self, id: DisplayId, mode: &OfferedMode) -> CGError {
        let Some(mode) = &mode.native else {
            return CGError::IllegalArgument;
        };
        // SAFETY: the transaction is open and there are no options.
        unsafe { CGConfigureDisplayWithDisplayMode(self.0, id, Some(&mode.0), None) }
    }

    fn complete(self) -> CGError {
        let config = self.0;
        std::mem::forget(self);
        // SAFETY: the transaction is open, and this call ends it whatever it returns.
        unsafe { CGCompleteDisplayConfiguration(config, CGConfigureOption::ForSession) }
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        // SAFETY: the transaction is still open.
        unsafe { CGCancelDisplayConfiguration(self.0) };
    }
}

pub(super) struct CoreGraphics;

impl DisplaySystem for CoreGraphics {
    fn main_display(&self) -> DisplayId {
        CGMainDisplayID()
    }

    fn active(&self) -> Vec<DisplayId> {
        display_list(CGGetActiveDisplayList)
    }

    fn online(&self) -> Vec<DisplayId> {
        display_list(CGGetOnlineDisplayList)
    }

    fn screens(&self) -> Vec<(DisplayId, String)> {
        main_thread::run_sync(|mtm| {
            let named = |screen: &NSScreen| {
                let id = screen
                    .deviceDescription()
                    .objectForKey(ns_string!("NSScreenNumber"))?;
                Some((
                    id.downcast::<NSNumber>().ok()?.as_u32(),
                    screen.localizedName().to_string(),
                ))
            };
            NSScreen::screens(mtm)
                .iter()
                .filter_map(|screen| named(&screen))
                .collect()
        })
    }

    fn mirror_source(&self, id: DisplayId) -> DisplayId {
        CGDisplayMirrorsDisplay(id)
    }

    fn is_in_mirror_set(&self, id: DisplayId) -> bool {
        CGDisplayIsInMirrorSet(id)
    }

    fn uuid(&self, id: DisplayId) -> Option<String> {
        let uuid = CGDisplayCreateUUIDFromDisplayID(id)?;
        // SAFETY: the call returned a reference this function owns.
        let uuid = unsafe { CFRetained::from_raw(uuid) };
        Some(
            CFUUID::new_string(None, Some(&uuid))?
                .to_string()
                .to_lowercase(),
        )
    }

    fn bounds(&self, id: DisplayId) -> CGRect {
        CGDisplayBounds(id)
    }

    fn current_mode(&self, id: DisplayId) -> Option<OfferedMode> {
        CGDisplayCopyDisplayMode(id).map(OfferedMode::from_native)
    }

    fn modes(&self, id: DisplayId) -> Vec<OfferedMode> {
        // SAFETY: a constant string exported by the framework.
        let duplicates = unsafe { kCGDisplayShowDuplicateLowResolutionModes };
        let options = CFDictionary::from_slices(&[duplicates], &[CFBoolean::new(true)]);
        // SAFETY: the option takes a boolean value.
        let modes = unsafe { CGDisplayCopyAllDisplayModes(id, Some(options.as_opaque())) };
        let Some(modes) = modes else {
            return Vec::new();
        };
        // SAFETY: documented to hold only display modes.
        let modes: CFRetained<CFArray<CGDisplayMode>> =
            unsafe { CFRetained::cast_unchecked(modes) };
        modes.iter().map(OfferedMode::from_native).collect()
    }

    fn set_mode(&self, id: DisplayId, mode: &OfferedMode) -> Result<()> {
        let transaction = Transaction::begin()?;
        let set = transaction.set_mode(id, mode);
        if set != CGError::Success {
            return Err(PlatformError::internal(format!(
                "macOS could not set this display mode ({}).",
                set.0
            )));
        }
        match transaction.complete() {
            CGError::Success => Ok(()),
            error => Err(PlatformError::internal(format!(
                "macOS could not apply this display mode ({}).",
                error.0
            ))),
        }
    }

    fn set_mode_for_app(&self, id: DisplayId, mode: &OfferedMode) -> bool {
        let Some(mode) = &mode.native else {
            return false;
        };
        // SAFETY: there are no options.
        unsafe { CGDisplaySetDisplayMode(id, Some(&mode.0), None) == CGError::Success }
    }

    fn extend(
        &self,
        id: DisplayId,
        origin: CGPoint,
        positions: &HashMap<DisplayId, CGPoint>,
    ) -> Result<()> {
        let transaction = Transaction::begin()?;
        for other in self
            .online()
            .into_iter()
            .filter(|other| self.mirror_source(*other) == id)
        {
            transaction.stop_mirroring(other);
            if let Some(position) = positions.get(&other) {
                transaction.place(other, *position);
            }
        }
        transaction.stop_mirroring(id);
        transaction.place(id, origin);
        match transaction.complete() {
            CGError::Success => Ok(()),
            _ => Err(PlatformError::internal(
                "Could not extend the desktop onto the virtual display.",
            )),
        }
    }

    fn connect_virtual(&self) -> Result<Arc<dyn VirtualMonitor>> {
        Ok(Arc::new(MacVirtualMonitor::connect()?))
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}
