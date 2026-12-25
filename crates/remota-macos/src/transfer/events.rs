//! Synthetic mouse and keyboard events for pasting and dragging.

use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventSource, CGEventSourceStateID, CGEventTapLocation, CGEventType,
    CGKeyCode, CGMouseButton, CGPreflightPostEventAccess,
};

pub const KEY_V: CGKeyCode = 0x09;
pub const KEY_ESCAPE: CGKeyCode = 0x35;
pub const KEY_COMMAND: CGKeyCode = 0x37;

/// Whether events may be posted. Never asks the user.
pub fn may_post() -> bool {
    CGPreflightPostEventAccess()
}

pub fn post(event: &CGEvent) {
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(event));
}

/// Its own state, so that keys the user holds down do not leak into the events.
pub struct EventSource(Option<CFRetained<CGEventSource>>);

impl EventSource {
    pub fn new() -> Self {
        let source = CGEventSource::new(CGEventSourceStateID::Private);
        Self(source.or_else(|| CGEventSource::new(CGEventSourceStateID::HIDSystemState)))
    }

    pub fn mouse(&self, kind: CGEventType, at: CGPoint) -> Option<CFRetained<CGEvent>> {
        CGEvent::new_mouse_event(self.0.as_deref(), kind, at, CGMouseButton::Left)
    }

    pub fn key(&self, key: CGKeyCode, down: bool) -> Option<CFRetained<CGEvent>> {
        CGEvent::new_keyboard_event(self.0.as_deref(), key, down)
    }
}

pub fn set_field(event: &CGEvent, field: CGEventField, value: i64) {
    CGEvent::set_integer_value_field(Some(event), field, value);
}
