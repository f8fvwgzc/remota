//! The only calls that put something in front of the user, which tests replace with a list.

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::{MainThreadMarker, Message};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSMenu, NSPopover, NSView, NSWindow,
};
use objc2_foundation::{NSPoint, NSRectEdge};

/// Something that would have appeared on screen.
#[derive(Debug, Clone, PartialEq)]
pub enum Shown {
    Window(Retained<NSWindow>),
    Popover(Retained<NSPopover>),
    Menu(Retained<NSMenu>),
    /// Whether the app has a Dock icon.
    InDock(bool),
}

thread_local! {
    /// Only ever used on the main thread. `None` outside of tests and previews.
    static HELD_BACK: RefCell<Option<Vec<Shown>>> = const { RefCell::new(None) };
}

/// Keeps everything off screen from now on. [`take_shown`] tells what would have been there.
pub fn hold_back() {
    HELD_BACK.set(Some(Vec::new()));
}

/// What was held back since the last call.
pub fn take_shown() -> Vec<Shown> {
    HELD_BACK.with_borrow_mut(|held| held.as_mut().map(std::mem::take).unwrap_or_default())
}

fn is_held_back(shown: impl FnOnce() -> Shown) -> bool {
    HELD_BACK.with_borrow_mut(|held| held.as_mut().map(|held| held.push(shown())).is_some())
}

/// Makes this the active app and `window` the key window.
pub(crate) fn show(mtm: MainThreadMarker, window: &NSWindow) {
    if is_held_back(|| Shown::Window(window.retain())) {
        return;
    }
    #[expect(
        deprecated,
        reason = "the replacement does not take focus from another app"
    )]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    window.makeKeyAndOrderFront(None);
}

/// Shows or hides the Dock icon and the menu bar.
pub(crate) fn set_in_dock(mtm: MainThreadMarker, in_dock: bool) {
    if is_held_back(|| Shown::InDock(in_dock)) {
        return;
    }
    let policy = if in_dock {
        NSApplicationActivationPolicy::Regular
    } else {
        NSApplicationActivationPolicy::Accessory
    };
    NSApplication::sharedApplication(mtm).setActivationPolicy(policy);
}

/// Attaches `popover` to the lower edge of `view`.
pub(crate) fn show_popover(popover: &NSPopover, view: &NSView) {
    if !is_held_back(|| Shown::Popover(popover.retain())) {
        popover.showRelativeToRect_ofView_preferredEdge(view.bounds(), view, NSRectEdge::MaxY);
    }
}

/// Runs `menu` until it closes. `at` is in the coordinates of `view`.
pub(crate) fn show_menu(menu: &NSMenu, at: NSPoint, view: &NSView) {
    if !is_held_back(|| Shown::Menu(menu.retain())) {
        menu.popUpMenuPositioningItem_atLocation_inView(None, at, Some(view));
    }
}
