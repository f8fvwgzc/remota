//! Turns viewer input frames into macOS events.

use std::ptr::NonNull;
use std::sync::{Arc, Weak};

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_app_kit::NSApplicationDidChangeScreenParametersNotification;
use objc2_core_foundation::{CFRetained, CGPoint, CGRect};
use objc2_core_graphics::{
    CGDisplayBounds, CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventType,
    CGMouseButton, CGScrollEventUnit,
};
use objc2_foundation::{NSNotification, NSNotificationCenter};
use parking_lot::Mutex;
use remota_core::clock;
use remota_core::traits::DisplayId;
use unicode_segmentation::UnicodeSegmentation;

use super::client::PrivilegedInputClient;
use super::frame::{InputFrame, RawPoint};
use super::keys::{self, KeyCode, LayoutMap};
use super::layout;
use crate::main_thread;

/// What a session needs from the OS. Tests replace it, so they never touch the real desktop.
pub trait InputBackend: Send + Sync {
    /// Called with the session locked, to keep events in order: must not call back into it.
    fn post(&self, event: &CGEvent);
    fn display_bounds(&self, display: DisplayId) -> CGRect;
    fn cursor_location(&self) -> Option<CGPoint>;
    /// Keys that type each ASCII character on the current keyboard layout.
    fn keyboard_layout(&self) -> Arc<LayoutMap>;
    /// Hands a frame to the root daemon, if only the daemon can deliver it now. Called with the
    /// session locked.
    fn forward(&self, session: &str, display: DisplayId, data: &[u8]) -> bool;
    /// Has the daemon let go of what this session holds.
    fn release_forwarded(&self, session: &str);
    fn now_ns(&self) -> u64 {
        clock::now_ns()
    }
}

struct SystemBackend;

impl InputBackend for SystemBackend {
    fn post(&self, event: &CGEvent) {
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(event));
    }

    fn display_bounds(&self, display: DisplayId) -> CGRect {
        CGDisplayBounds(display)
    }

    fn cursor_location(&self) -> Option<CGPoint> {
        CGEvent::new(None).map(|event| CGEvent::location(Some(&event)))
    }

    fn keyboard_layout(&self) -> Arc<LayoutMap> {
        main_thread::run_sync(layout::current)
    }

    fn forward(&self, session: &str, display: DisplayId, data: &[u8]) -> bool {
        #[link(name = "Carbon", kind = "framework")]
        unsafe extern "C-unwind" {
            safe fn IsSecureEventInputEnabled() -> u8;
        }
        IsSecureEventInputEnabled() != 0
            && PrivilegedInputClient::shared().forward(session, display, data)
    }

    fn release_forwarded(&self, session: &str) {
        PrivilegedInputClient::shared().release(session);
    }
}

/// Injects one viewer's mouse, keyboard and text input into one display. Usable from any thread;
/// frames are applied in the order `handle` is called.
pub struct InputSession {
    shared: Arc<Shared>,
    _screen_observer: Option<ScreenObserver>,
}

struct Shared {
    id: String,
    backend: Arc<dyn InputBackend>,
    state: Mutex<State>,
}

impl InputSession {
    pub fn new(display: DisplayId) -> Self {
        let mut session = Self::with_backend(display, Arc::new(SystemBackend));
        session.follow_displays(NSNotificationCenter::defaultCenter());
        session
    }

    fn follow_displays(&mut self, center: Retained<NSNotificationCenter>) {
        let observer = ScreenObserver::new(center, Arc::downgrade(&self.shared));
        self._screen_observer = Some(observer);
        // The display may have changed after its bounds were read and before anyone listened.
        self.shared.refresh_bounds();
    }

    /// A session that does not follow display changes by itself.
    pub fn with_backend(display: DisplayId, backend: Arc<dyn InputBackend>) -> Self {
        let state = State::new(display, backend.display_bounds(display));
        Self {
            shared: Arc::new(Shared {
                id: session_id(),
                backend,
                state: Mutex::new(state),
            }),
            _screen_observer: None,
        }
    }

    /// Applies one binary frame. Frames that do not decode are ignored.
    ///
    /// While another app has secure input on (a password field or the lock screen), the frame goes
    /// to the root daemon instead, if it is running.
    pub fn handle(&self, data: &[u8]) {
        if !self.forward(data) {
            self.handle_direct(data);
        }
    }

    fn forward(&self, data: &[u8]) -> bool {
        let Shared { id, backend, state } = &*self.shared;
        let mut state = state.lock();
        let forwarded = backend.forward(id, state.display, data);
        state.forwarded |= forwarded;
        forwarded
    }

    /// Applies one binary frame in this process, whatever the secure input state.
    pub fn handle_direct(&self, data: &[u8]) {
        let Some(frame) = InputFrame::decode(data) else {
            return;
        };
        let backend = &*self.shared.backend;
        autoreleasepool(|_| {
            // Reading the layout waits for the main thread, so it must come before the lock.
            let layout = matches!(frame, InputFrame::Text(_))
                .then(|| backend.keyboard_layout())
                .unwrap_or_default();
            self.shared.state.lock().apply(backend, frame, &layout);
        });
    }

    /// Moves the session to another display, releasing whatever is held on the old one.
    pub fn set_display(&self, display: DisplayId) {
        let mut state = self.shared.state.lock();
        if display == state.display {
            return;
        }
        self.shared.release_held(&mut state);
        state.display = display;
        state.bounds = self.shared.backend.display_bounds(display);
    }

    /// Releases every key and button that is still down, and ends a pinch.
    pub fn release_held(&self) {
        self.shared.release_held(&mut self.shared.state.lock());
    }
}

impl Shared {
    fn release_held(&self, state: &mut State) {
        state.release_held(&*self.backend);
        if std::mem::take(&mut state.forwarded) {
            self.backend.release_forwarded(&self.id);
        }
    }

    fn refresh_bounds(&self) {
        let mut state = self.state.lock();
        state.bounds = self.backend.display_bounds(state.display);
    }
}

/// Unique among the sessions the daemon serves.
fn session_id() -> String {
    objc2_foundation::NSUUID::UUID().UUIDString().to_string()
}

struct Click {
    button: u8,
    at_ns: u64,
    point: CGPoint,
    count: i64,
}

const MULTI_CLICK_NS: u64 = 480_000_000;
const MULTI_CLICK_DISTANCE: f64 = 5.0;

struct State {
    display: DisplayId,
    bounds: CGRect,
    keys_down: Vec<KeyCode>,
    /// CoreGraphics button numbers, oldest first.
    buttons_down: Vec<i64>,
    pinch: Option<CGPoint>,
    /// The daemon may hold keys or buttons for this session.
    forwarded: bool,
    last_seq: Option<u32>,
    pointer: Option<CGPoint>,
    last_click: Option<Click>,
}

impl State {
    fn new(display: DisplayId, bounds: CGRect) -> Self {
        Self {
            display,
            bounds,
            keys_down: Vec::new(),
            buttons_down: Vec::new(),
            pinch: None,
            forwarded: false,
            last_seq: None,
            pointer: None,
            last_click: None,
        }
    }

    fn release_held(&mut self, backend: &dyn InputBackend) {
        if let Some(point) = self.pinch.take() {
            post_magnify(backend, point, GesturePhase::Ended, 0.0);
        }
        for key in self.keys_down.drain(..) {
            if let Some(event) = keyboard_event(key, false) {
                CGEvent::set_flags(Some(&event), CGEventFlags::empty());
                backend.post(&event);
            }
        }
        let buttons = std::mem::take(&mut self.buttons_down);
        if buttons.is_empty() {
            return;
        }
        if let Some(point) = backend.cursor_location().or(self.pointer) {
            for button in buttons {
                if let Some(event) = mouse_event(button_event(button, false), point, button) {
                    backend.post(&event);
                }
            }
        }
    }

    /// `layout` is only read for text.
    fn apply(&mut self, backend: &dyn InputBackend, frame: InputFrame, layout: &LayoutMap) {
        match frame {
            InputFrame::MouseMove { modifiers, at, seq } => {
                self.mouse_move(backend, modifiers, at, seq);
            }
            InputFrame::MouseButton {
                down,
                modifiers,
                button,
                at,
                seq,
            } => {
                self.mouse_button(backend, down, modifiers, button, at, seq);
            }
            InputFrame::Wheel {
                modifiers,
                pixels,
                at,
                dx,
                dy,
            } => {
                self.wheel(backend, modifiers, pixels, at, (dx, dy));
            }
            InputFrame::Key {
                down,
                modifiers,
                repeat,
                code,
            } => {
                self.key(backend, down, modifiers, repeat, &code);
            }
            InputFrame::Magnify { phase, at, amount } => self.magnify(backend, phase, at, amount),
            InputFrame::Text(text) => post_text(backend, &text, layout),
        }
    }

    /// Whether `seq` is newer than every pointer frame so far. Moves and buttons travel on
    /// different channels, so an old move can arrive late.
    fn is_newer(&self, seq: u32) -> bool {
        self.last_seq
            .is_none_or(|last| seq.wrapping_sub(last).cast_signed() > 0)
    }

    fn mouse_move(&mut self, backend: &dyn InputBackend, modifiers: u8, at: RawPoint, seq: u32) {
        // 0 means the viewer does not number its frames.
        if seq != 0 {
            if !self.is_newer(seq) {
                return;
            }
            self.last_seq = Some(seq);
        }
        let Some(point) = self.point(at) else {
            return;
        };
        let (button, kind) = self.dragging();
        let (point, delta) = if kind == CGEventType::MouseMoved {
            resolve_pointer_move(point, normalized(at), self.pointer, self.bounds)
        } else {
            (point, (0, 0))
        };
        self.pointer = Some(point);
        let Some(event) = mouse_event(kind, point, button) else {
            return;
        };
        set_delta(&event, CGEventField::MouseEventDeltaX, delta.0);
        set_delta(&event, CGEventField::MouseEventDeltaY, delta.1);
        CGEvent::set_flags(Some(&event), keys::modifier_flags(modifiers));
        backend.post(&event);
    }

    /// The button a move drags, left before right before the others, and the event type for it.
    fn dragging(&self) -> (i64, CGEventType) {
        if self.buttons_down.contains(&0) {
            (0, CGEventType::LeftMouseDragged)
        } else if self.buttons_down.contains(&1) {
            (1, CGEventType::RightMouseDragged)
        } else if let Some(&other) = self.buttons_down.first() {
            (other, CGEventType::OtherMouseDragged)
        } else {
            (0, CGEventType::MouseMoved)
        }
    }

    fn mouse_button(
        &mut self,
        backend: &dyn InputBackend,
        down: bool,
        modifiers: u8,
        dom_button: u8,
        at: RawPoint,
        seq: u32,
    ) {
        // Buttons travel on the ordered channel, so a late one still counts.
        if seq != 0 && self.is_newer(seq) {
            self.last_seq = Some(seq);
        }
        let Some(point) = self.point(at) else {
            return;
        };
        self.pointer = Some(point);
        let Some(button) = cg_button(dom_button) else {
            return;
        };
        if down {
            self.count_click(dom_button, point, backend.now_ns());
            if !self.buttons_down.contains(&button) {
                self.buttons_down.push(button);
            }
        } else {
            self.buttons_down.retain(|&held| held != button);
        }
        let Some(event) = mouse_event(button_event(button, down), point, button) else {
            return;
        };
        let clicks = self.last_click.as_ref().map_or(1, |click| click.count);
        CGEvent::set_integer_value_field(Some(&event), CGEventField::MouseEventClickState, clicks);
        CGEvent::set_flags(Some(&event), keys::modifier_flags(modifiers));
        backend.post(&event);
    }

    fn count_click(&mut self, button: u8, point: CGPoint, now_ns: u64) {
        let previous = self.last_click.take().filter(|last| {
            last.button == button
                && now_ns.saturating_sub(last.at_ns) < MULTI_CLICK_NS
                && (point.x - last.point.x).hypot(point.y - last.point.y) < MULTI_CLICK_DISTANCE
        });
        self.last_click = Some(Click {
            button,
            at_ns: now_ns,
            point,
            count: previous.map_or(1, |last| (last.count + 1).min(3)),
        });
    }

    fn wheel(
        &mut self,
        backend: &dyn InputBackend,
        modifiers: u8,
        pixels: bool,
        at: Option<RawPoint>,
        (dx, dy): (f32, f32),
    ) {
        let location = if let Some(at) = at {
            let Some(point) = self.point(at) else {
                return;
            };
            self.pointer = Some(point);
            Some(point)
        } else {
            self.pointer.or_else(|| backend.cursor_location())
        };
        let units = if pixels {
            CGScrollEventUnit::Pixel
        } else {
            CGScrollEventUnit::Line
        };
        let (vertical, horizontal) = (wheel_delta(dy), wheel_delta(dx));
        let Some(event) = CGEvent::new_scroll_wheel_event2(None, units, 2, vertical, horizontal, 0)
        else {
            return;
        };
        if let Some(location) = location {
            CGEvent::set_location(Some(&event), location);
        }
        CGEvent::set_flags(Some(&event), keys::modifier_flags(modifiers));
        backend.post(&event);
    }

    fn key(
        &mut self,
        backend: &dyn InputBackend,
        down: bool,
        modifiers: u8,
        repeat: bool,
        code: &str,
    ) {
        let Some(key) = keys::key_code(code) else {
            return;
        };
        let Some(event) = keyboard_event(key, down) else {
            return;
        };
        if !down {
            self.keys_down.retain(|&held| held != key);
        } else if !self.keys_down.contains(&key) {
            self.keys_down.push(key);
        }
        let mut flags = keys::modifier_flags(modifiers) | keys::classification_flags(key);
        if self.keys_down.contains(&keys::FN_KEY) {
            flags |= CGEventFlags::MaskSecondaryFn;
        }
        CGEvent::set_flags(Some(&event), flags);
        if repeat {
            let field = CGEventField::KeyboardEventAutorepeat;
            CGEvent::set_integer_value_field(Some(&event), field, 1);
        }
        backend.post(&event);
    }

    fn magnify(
        &mut self,
        backend: &dyn InputBackend,
        phase: u8,
        at: Option<RawPoint>,
        amount: f32,
    ) {
        let location = match at {
            Some(at) => self.point(at),
            None => self
                .pinch
                .or(self.pointer)
                .or_else(|| backend.cursor_location()),
        };
        let Some(location) = location else {
            return;
        };
        match phase {
            0 => {
                self.pinch = Some(location);
                post_magnify(backend, location, GesturePhase::Began, 0.0);
            }
            1 if self.pinch.is_some() => {
                self.pinch = Some(location);
                post_magnify(backend, location, GesturePhase::Changed, amount.into());
            }
            2 if self.pinch.is_some() => {
                post_magnify(backend, location, GesturePhase::Ended, 0.0);
                self.pinch = None;
            }
            _ => {}
        }
    }

    /// Screen position of a point on the streamed picture. `None` while the display is gone.
    fn point(&self, at: RawPoint) -> Option<CGPoint> {
        if self.bounds.is_empty() {
            return None;
        }
        let (x, y) = normalized(at);
        let CGRect { origin, size } = self.bounds;
        Some(CGPoint {
            x: origin.x + x * (size.width - 1.0),
            y: origin.y + y * (size.height - 1.0),
        })
    }
}

fn normalized(at: RawPoint) -> (f64, f64) {
    let scale = |value: u16| f64::from(value) / f64::from(u16::MAX);
    (scale(at.x), scale(at.y))
}

/// Pins a hover at the left, right or bottom edge to the last pixel and keeps pushing outwards, so
/// that a hidden Dock and hot corners react. Returns the point and the movement to report.
fn resolve_pointer_move(
    point: CGPoint,
    (nx, ny): (f64, f64),
    previous: Option<CGPoint>,
    bounds: CGRect,
) -> (CGPoint, (i64, i64)) {
    const PUSH: i64 = 4;
    let mut point = point;
    let inside = !bounds.is_empty();
    let left = inside && nx <= 0.0;
    let right = inside && !left && nx >= 1.0;
    let bottom = inside && ny >= 1.0;
    if left {
        point.x = bounds.origin.x;
    } else if right {
        point.x = bounds.origin.x + bounds.size.width - 1.0;
    }
    if bottom {
        point.y = bounds.origin.y + bounds.size.height - 1.0;
    }
    let (mut dx, mut dy) = previous.map_or((0, 0), |previous| {
        let moved = |to: f64, from: f64| (to - from).round() as i64;
        (moved(point.x, previous.x), moved(point.y, previous.y))
    });
    if left {
        dx = dx.min(-PUSH);
    } else if right {
        dx = dx.max(PUSH);
    }
    if bottom {
        dy = dy.max(PUSH);
    }
    (point, (dx, dy))
}

/// CoreGraphics button number for a DOM `MouseEvent.button`.
fn cg_button(dom_button: u8) -> Option<i64> {
    match dom_button {
        0 => Some(0),
        1 => Some(2),
        2 => Some(1),
        3 | 4 => Some(dom_button.into()),
        _ => None,
    }
}

fn button_event(button: i64, down: bool) -> CGEventType {
    match (button, down) {
        (0, true) => CGEventType::LeftMouseDown,
        (0, false) => CGEventType::LeftMouseUp,
        (1, true) => CGEventType::RightMouseDown,
        (1, false) => CGEventType::RightMouseUp,
        (_, true) => CGEventType::OtherMouseDown,
        (_, false) => CGEventType::OtherMouseUp,
    }
}

fn mouse_event(kind: CGEventType, point: CGPoint, button: i64) -> Option<CFRetained<CGEvent>> {
    let cg_button = match button {
        0 => CGMouseButton::Left,
        1 => CGMouseButton::Right,
        _ => CGMouseButton::Center,
    };
    let event = CGEvent::new_mouse_event(None, kind, point, cg_button)?;
    if button >= 2 {
        let field = CGEventField::MouseEventButtonNumber;
        CGEvent::set_integer_value_field(Some(&event), field, button);
    }
    Some(event)
}

fn set_delta(event: &CGEvent, field: CGEventField, delta: i64) {
    if delta != 0 {
        CGEvent::set_integer_value_field(Some(event), field, delta);
    }
}

/// Browsers scroll the content, macOS the wheel, so the sign flips. Saturates at `i32`.
fn wheel_delta(web_delta: f32) -> i32 {
    -f64::from(web_delta).round() as i32
}

fn keyboard_event(key: KeyCode, down: bool) -> Option<CFRetained<CGEvent>> {
    let event = CGEvent::new_keyboard_event(None, key, down)?;
    if keys::MODIFIER_KEYS.contains(&key) {
        CGEvent::set_type(Some(&event), CGEventType::FlagsChanged);
    }
    Some(event)
}

/// Types ASCII with real key presses, which every app understands, and the rest as Unicode events.
fn post_text(backend: &dyn InputBackend, text: &str, layout: &LayoutMap) {
    for cluster in text.graphemes(true) {
        let stroke = keys::text_key_stroke(cluster, layout);
        let (key, flags) = stroke.map_or((0, CGEventFlags::empty()), |s| (s.key, s.flags));
        for down in [true, false] {
            let Some(event) = CGEvent::new_keyboard_event(None, key, down) else {
                return;
            };
            CGEvent::set_flags(Some(&event), flags);
            if stroke.is_none() {
                set_unicode(&event, cluster);
            }
            backend.post(&event);
        }
    }
}

fn set_unicode(event: &CGEvent, text: &str) {
    let units: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: the pointer is valid for the length passed, and the event copies the text.
    unsafe {
        CGEvent::keyboard_set_unicode_string(Some(event), units.len() as _, units.as_ptr());
    }
}

/// `CGGesturePhase` values.
#[derive(Clone, Copy)]
enum GesturePhase {
    Began = 1,
    Changed = 2,
    Ended = 4,
}

/// CoreGraphics has no public constructor for a pinch, so this fills in the event's raw fields.
fn post_magnify(backend: &dyn InputBackend, point: CGPoint, phase: GesturePhase, amount: f64) {
    const GESTURE: CGEventType = CGEventType(29);
    const SUBTYPE: CGEventField = CGEventField(110);
    const SUBTYPE_MAGNIFY: i64 = 8;
    const PHASE: CGEventField = CGEventField(132);
    const MAGNIFICATION: CGEventField = CGEventField(113);

    let Some(event) = CGEvent::new(None) else {
        return;
    };
    CGEvent::set_type(Some(&event), GESTURE);
    CGEvent::set_location(Some(&event), point);
    CGEvent::set_integer_value_field(Some(&event), SUBTYPE, SUBTYPE_MAGNIFY);
    CGEvent::set_integer_value_field(Some(&event), PHASE, phase as i64);
    CGEvent::set_double_value_field(Some(&event), MAGNIFICATION, amount);
    backend.post(&event);
}

/// Keeps a session's bounds current when a display changes size or place.
struct ScreenObserver {
    center: Retained<NSNotificationCenter>,
    token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

// SAFETY: NSNotificationCenter is thread-safe, and the token is only ever passed back to it.
unsafe impl Send for ScreenObserver {}
// SAFETY: as above.
unsafe impl Sync for ScreenObserver {}

impl ScreenObserver {
    fn new(center: Retained<NSNotificationCenter>, session: Weak<Shared>) -> Self {
        let block = RcBlock::new(move |_: NonNull<NSNotification>| {
            if let Some(session) = session.upgrade() {
                session.refresh_bounds();
            }
        });
        // SAFETY: the name is a framework constant, and the block takes the notification and only
        // captures a `Weak` to a type that is `Send + Sync`, so any thread may run it.
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(NSApplicationDidChangeScreenParametersNotification),
                None,
                None,
                &block,
            )
        };
        Self { center, token }
    }
}

impl Drop for ScreenObserver {
    fn drop(&mut self) {
        // SAFETY: the token came from this notification center.
        unsafe { self.center.removeObserver((*self.token).as_ref()) };
    }
}

#[cfg(test)]
mod tests;
