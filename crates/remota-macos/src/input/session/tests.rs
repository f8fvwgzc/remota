use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use objc2_core_foundation::CGSize;

use super::super::frame::build;
use super::super::keys::KeyStroke;
use super::*;

/// The parts of a posted event the tests look at.
#[derive(Debug, Clone, PartialEq)]
struct Posted {
    kind: CGEventType,
    location: CGPoint,
    flags: CGEventFlags,
    key: i64,
    button: i64,
    clicks: i64,
    delta: (i64, i64),
    autorepeat: i64,
    text: String,
}

impl Posted {
    fn read(event: &CGEvent) -> Self {
        let field = |field| CGEvent::integer_value_field(Some(event), field);
        let mut text = [0_u16; 16];
        let mut length = 0;
        // SAFETY: the pointers are valid for the length passed.
        unsafe {
            CGEvent::keyboard_get_unicode_string(
                Some(event),
                text.len() as _,
                &mut length,
                text.as_mut_ptr(),
            );
        }
        Self {
            kind: CGEvent::r#type(Some(event)),
            location: CGEvent::location(Some(event)),
            flags: CGEvent::flags(Some(event)),
            key: field(CGEventField::KeyboardEventKeycode),
            button: field(CGEventField::MouseEventButtonNumber),
            clicks: field(CGEventField::MouseEventClickState),
            delta: (
                field(CGEventField::MouseEventDeltaX),
                field(CGEventField::MouseEventDeltaY),
            ),
            autorepeat: field(CGEventField::KeyboardEventAutorepeat),
            text: String::from_utf16_lossy(&text[..length as usize]),
        }
    }
}

#[derive(Default)]
struct FakeBackend {
    posted: Mutex<Vec<Posted>>,
    bounds: Mutex<CGRect>,
    layout: LayoutMap,
    now_ns: AtomicU64,
    daemon_takes_input: AtomicBool,
    forwarded: Mutex<Vec<(String, DisplayId, Vec<u8>)>>,
    released: Mutex<Vec<String>>,
}

impl InputBackend for FakeBackend {
    fn post(&self, event: &CGEvent) {
        self.posted.lock().push(Posted::read(event));
    }

    fn display_bounds(&self, _: DisplayId) -> CGRect {
        *self.bounds.lock()
    }

    fn cursor_location(&self) -> Option<CGPoint> {
        Some(CGPoint::new(7.0, 9.0))
    }

    fn keyboard_layout(&self) -> Arc<LayoutMap> {
        Arc::new(self.layout.clone())
    }

    fn forward(&self, session: &str, display: DisplayId, data: &[u8]) -> bool {
        let takes = self.daemon_takes_input.load(Ordering::Relaxed);
        if takes {
            let frame = (session.into(), display, data.into());
            self.forwarded.lock().push(frame);
        }
        takes
    }

    fn release_forwarded(&self, session: &str) {
        self.released.lock().push(session.into());
    }

    fn now_ns(&self) -> u64 {
        self.now_ns.load(Ordering::Relaxed)
    }
}

struct Fixture {
    session: InputSession,
    backend: Arc<FakeBackend>,
}

impl Fixture {
    fn new(bounds: CGRect) -> Self {
        Self::with_layout(bounds, LayoutMap::new())
    }

    fn with_layout(bounds: CGRect, layout: LayoutMap) -> Self {
        let backend = Arc::new(FakeBackend {
            bounds: Mutex::new(bounds),
            layout,
            ..FakeBackend::default()
        });
        let session = InputSession::with_backend(1, backend.clone());
        Self { session, backend }
    }

    /// Sends frames and returns what they posted.
    fn send(&self, frames: &[Vec<u8>]) -> Vec<Posted> {
        for frame in frames {
            self.session.handle(frame);
        }
        self.take()
    }

    fn take(&self) -> Vec<Posted> {
        std::mem::take(&mut self.backend.posted.lock())
    }

    fn release_held(&self) -> Vec<Posted> {
        self.session.release_held();
        self.take()
    }

    fn move_to(&self, x: u16, y: u16, seq: u32) -> Vec<Posted> {
        self.send(&[build::mouse_move(0, x, y, seq)])
    }

    fn button(&self, down: bool, button: u8, x: u16, seq: u32) -> Vec<Posted> {
        self.send(&[build::button(down, 0, button, x, x, seq)])
    }
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
    CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
}

fn square() -> Fixture {
    Fixture::new(rect(0.0, 0.0, 1001.0, 1001.0))
}

fn kinds(posted: &[Posted]) -> Vec<CGEventType> {
    posted.iter().map(|event| event.kind).collect()
}

#[track_caller]
fn assert_near(actual: CGPoint, x: f64, y: f64) {
    let near = (actual.x - x).abs() < 0.5 && (actual.y - y).abs() < 0.5;
    assert!(near, "{actual:?} is not near ({x}, {y})");
}

#[test]
fn stale_move_is_rejected_while_a_button_is_held() {
    let f = square();
    assert_eq!(
        kinds(&f.button(true, 0, 0x8000, 11)),
        [CGEventType::LeftMouseDown]
    );
    assert_eq!(f.move_to(0x1000, 0x1000, 10), [], "older");
    assert_eq!(f.move_to(0x2000, 0x2000, 11), [], "same");
    let drag = f.move_to(0xC000, 0xC000, 12);
    assert_eq!(kinds(&drag), [CGEventType::LeftMouseDragged]);
    let expected = f64::from(0xC000) / 65535.0 * 1000.0;
    assert_near(drag[0].location, expected, expected);
}

#[test]
fn pointer_sequence_wraps_around() {
    let f = square();
    assert_eq!(f.move_to(0x1000, 0x1000, u32::MAX).len(), 1, "first");
    assert_eq!(f.move_to(0x2000, 0x2000, 1).len(), 1, "wrapped");
    assert_eq!(f.move_to(0x3000, 0x3000, u32::MAX).len(), 0, "delayed");
    // An old button still counts, but does not move the sequence back.
    assert_eq!(
        kinds(&f.button(true, 0, 0x2000, u32::MAX - 1)),
        [CGEventType::LeftMouseDown]
    );
    assert_eq!(f.move_to(0x4000, 0x4000, 1).len(), 0, "repeated");
    assert_eq!(
        kinds(&f.move_to(0x5000, 0x5000, 2)),
        [CGEventType::LeftMouseDragged]
    );

    let f = square();
    f.button(true, 0, 0x1000, u32::MAX);
    assert_eq!(
        kinds(&f.move_to(0x2000, 0x2000, 1)),
        [CGEventType::LeftMouseDragged]
    );
}

#[test]
fn wheel_uses_its_position_or_the_last_pointer() {
    let f = Fixture::new(rect(100.0, 200.0, 1001.0, 501.0));
    let x = 100.0 + f64::from(0x8000) / 65535.0 * 1000.0;
    let y = 200.0 + f64::from(0x4000) / 65535.0 * 500.0;

    let nowhere = f.send(&[build::wheel(0, 0, 0, 0, 0.0, 5.0)]);
    assert_near(nowhere[0].location, 7.0, 9.0);

    let placed = f.send(&[build::wheel(0x01, 3, 0x8000, 0x4000, -12.5, 3.25)]);
    assert_eq!(kinds(&placed), [CGEventType::ScrollWheel]);
    assert_eq!(placed[0].flags, CGEventFlags::MaskShift);
    assert_near(placed[0].location, x, y);

    let unplaced = f.send(&[build::wheel(0, 0, 0, 0, 0.0, 5.0)]);
    assert_eq!(kinds(&unplaced), [CGEventType::ScrollWheel]);
    assert_near(unplaced[0].location, x, y);
}

#[test]
fn wheel_delta_flips_rounds_and_saturates() {
    assert_eq!(wheel_delta(3.25), -3);
    assert_eq!(wheel_delta(-12.5), 13);
    assert_eq!(wheel_delta(2.5), -3);
    assert_eq!(wheel_delta(1e30), i32::MIN);
    assert_eq!(wheel_delta(-1e30), i32::MAX);
}

#[test]
fn arrow_keys_keep_their_native_flags() {
    let f = square();
    let native = CGEventFlags::MaskNumericPad | CGEventFlags::MaskSecondaryFn;
    for (code, key) in [
        ("ArrowLeft", 0x7B),
        ("ArrowRight", 0x7C),
        ("ArrowDown", 0x7D),
        ("ArrowUp", 0x7E),
    ] {
        let posted = f.send(&[
            build::key(true, 0x02, false, code),
            build::key(false, 0x02, false, code),
        ]);
        assert_eq!(kinds(&posted), [CGEventType::KeyDown, CGEventType::KeyUp]);
        for event in posted {
            assert_eq!(event.key, key);
            assert_eq!(event.flags, native | CGEventFlags::MaskControl);
        }
    }
    let posted = f.send(&[
        build::key(true, 0, false, "ArrowLeft"),
        build::key(true, 0x03, false, "ArrowRight"),
    ]);
    assert_eq!(posted[0].flags, native);
    assert_eq!(
        posted[1].flags,
        native | CGEventFlags::MaskShift | CGEventFlags::MaskControl
    );
}

#[test]
fn key_flags_follow_the_key_and_known_modifier_bits() {
    let f = square();
    let flags = |modifiers, code| {
        let posted = f.send(&[build::key(true, modifiers, false, code)]);
        assert_eq!(posted.len(), 1);
        posted[0].flags
    };
    assert_eq!(flags(0, "KeyA"), CGEventFlags::empty());
    assert_eq!(flags(0x02, "KeyA"), CGEventFlags::MaskControl);
    assert_eq!(flags(0, "F11"), CGEventFlags::MaskSecondaryFn);
    assert_eq!(flags(0, "Numpad0"), CGEventFlags::MaskNumericPad);
    assert_eq!(
        flags(0, "Insert"),
        CGEventFlags::MaskHelp | CGEventFlags::MaskSecondaryFn
    );
    assert_eq!(flags(0xE0, "KeyA"), CGEventFlags::empty());
}

#[test]
fn modifier_keys_post_flags_changed() {
    let f = square();
    let posted = f.send(&[
        build::key(true, 0x02, false, "ControlLeft"),
        build::key(false, 0, false, "ControlLeft"),
        build::key(true, 0, false, "Fn"),
        build::key(true, 0, false, "KeyA"),
        build::key(false, 0, false, "Fn"),
    ]);
    let expected = [
        (CGEventType::FlagsChanged, CGEventFlags::MaskControl),
        (CGEventType::FlagsChanged, CGEventFlags::empty()),
        (CGEventType::FlagsChanged, CGEventFlags::MaskSecondaryFn),
        (CGEventType::KeyDown, CGEventFlags::MaskSecondaryFn),
        (CGEventType::FlagsChanged, CGEventFlags::empty()),
    ];
    let actual: Vec<_> = posted
        .iter()
        .map(|event| (event.kind, event.flags))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn repeats_are_marked_and_unknown_keys_ignored() {
    let f = square();
    let posted = f.send(&[
        build::key(true, 0, false, "KeyA"),
        build::key(true, 0, true, "KeyA"),
        build::key(true, 0, false, "Power"),
    ]);
    let repeats: Vec<_> = posted.iter().map(|event| event.autorepeat).collect();
    assert_eq!(repeats, [0, 1]);
}

#[test]
fn side_buttons_drag_and_release() {
    let f = square();
    for button in [3, 4] {
        let posted = f.send(&[
            build::button(true, 0, button, 0x8000, 0x8000, 0),
            build::mouse_move(0, 0x9000, 0x9000, 0),
            build::button(false, 0, button, 0x9000, 0x9000, 0),
        ]);
        assert_eq!(
            kinds(&posted),
            [
                CGEventType::OtherMouseDown,
                CGEventType::OtherMouseDragged,
                CGEventType::OtherMouseUp
            ]
        );
        for event in posted {
            assert_eq!(event.button, i64::from(button));
        }
    }
    assert_eq!(f.button(true, 5, 0x8000, 0), [], "unknown button");

    f.button(true, 3, 0x8000, 0);
    f.button(true, 4, 0x8000, 0);
    let released = f.release_held();
    let up = CGEventType::OtherMouseUp;
    assert_eq!(kinds(&released), [up, up]);
    assert_eq!((released[0].button, released[1].button), (3, 4));
    assert_eq!(f.release_held(), [], "nothing left");
}

#[test]
fn dom_buttons_map_to_right_and_middle() {
    let f = square();
    let right = f.button(true, 2, 0x8000, 0);
    assert_eq!(kinds(&right), [CGEventType::RightMouseDown]);
    let middle = f.button(true, 1, 0x8000, 0);
    assert_eq!(kinds(&middle), [CGEventType::OtherMouseDown]);
    assert_eq!(middle[0].button, 2);
    assert_eq!(
        kinds(&f.move_to(0x9000, 0x9000, 0)),
        [CGEventType::RightMouseDragged]
    );
}

#[test]
fn release_held_lets_go_of_keys_pinch_and_buttons() {
    let f = square();
    f.send(&[
        build::key(true, 0x01, false, "ShiftLeft"),
        build::key(true, 0x01, false, "KeyA"),
        build::key(true, 0x01, true, "KeyA"),
        build::magnify(0, Some((0, 0)), 0.0),
        build::button(true, 0, 0, 0x8000, 0x8000, 0),
    ]);
    let released = f.release_held();
    assert_eq!(
        kinds(&released),
        [
            CGEventType(29),
            CGEventType::FlagsChanged,
            CGEventType::KeyUp,
            CGEventType::LeftMouseUp
        ]
    );
    assert_eq!((released[1].key, released[2].key), (0x38, 0x00));
    assert!(released[1..3].iter().all(|event| event.flags.is_empty()));
    assert_near(released[3].location, 7.0, 9.0);
}

#[test]
fn clicks_are_counted_up_to_three() {
    let f = square();
    let click = |x, at_ms: u64| {
        f.backend.now_ns.store(at_ms * 1_000_000, Ordering::Relaxed);
        let down = f.button(true, 0, x, 0);
        let up = f.button(false, 0, x, 0);
        assert_eq!(down[0].clicks, up[0].clicks);
        down[0].clicks
    };
    assert_eq!(
        f.button(false, 0, 0x8000, 0)[0].clicks,
        1,
        "up before any down"
    );
    assert_eq!(click(0x8000, 1000), 1);
    assert_eq!(click(0x8000, 1479), 2);
    assert_eq!(click(0x8080, 1600), 3, "2 points away");
    assert_eq!(click(0x8080, 1700), 3);
    assert_eq!(click(0x8080, 2180), 1, "480 ms later");
    assert_eq!(click(0x8400, 2200), 1, "14 points away");
    f.button(true, 2, 0x8400, 0);
    assert_eq!(click(0x8400, 2210), 1, "after another button");
}

#[test]
fn pointer_moves_snap_and_push_at_the_edges() {
    let bounds = rect(100.0, 50.0, 1440.0, 900.0);
    let (max_x, max_y) = (1540.0, 950.0);
    let resolve = |to: (f64, f64), at: (f64, f64), from: (f64, f64)| {
        let previous = Some(CGPoint::new(from.0, from.1));
        let (point, delta) = resolve_pointer_move(CGPoint::new(to.0, to.1), at, previous, bounds);
        assert_eq!((point.x, point.y), to, "already on the edge");
        delta
    };
    let inside = (420.0 / 1439.0, 260.0 / 899.0);
    assert_eq!(resolve((520.0, 310.0), inside, (500.0, 300.0)), (20, 10));

    let bottom = (520.0, max_y - 1.0);
    assert_eq!(resolve(bottom, (0.5, 1.0), bottom), (0, 4));
    let left = (100.0, 400.0);
    assert_eq!(resolve(left, (0.0, 0.5), left), (-4, 0));
    let right = (max_x - 1.0, 400.0);
    assert_eq!(resolve(right, (1.0, 0.5), right), (4, 0));

    assert_eq!(resolve((101.4, 400.0), (1.4 / 1439.0, 0.5), left), (1, 0));
    let above = (520.0, max_y - 2.0);
    assert_eq!(resolve(above, (0.5, 898.0 / 899.0), bottom), (0, -1));

    let f = Fixture::new(bounds);
    f.move_to(0x8000, 0xFFFF, 1);
    let pushed = f.move_to(0x8000, 0xFFFF, 2);
    assert_eq!(kinds(&pushed), [CGEventType::MouseMoved]);
    assert!((pushed[0].location.y - (max_y - 1.0)).abs() < 0.01);
    assert_eq!(pushed[0].delta.1, 4);
}

#[test]
fn context_menu_and_intl_hash_key_codes() {
    let f = square();
    for (code, key) in [
        ("ContextMenu", 0x6E),
        ("IntlHash", 0x2A),
        ("Backslash", 0x2A),
    ] {
        let posted = f.send(&[
            build::key(true, 0, false, code),
            build::key(false, 0, false, code),
        ]);
        assert_eq!(kinds(&posted), [CGEventType::KeyDown, CGEventType::KeyUp]);
        assert_eq!((posted[0].key, posted[1].key), (key, key), "{code}");
    }
}

#[test]
fn ascii_text_uses_real_keys() {
    let f = square();
    let posted = f.send(&[build::text("bB1! \t\n")]);
    assert_eq!(posted.len(), 14);
    for pair in posted.chunks(2) {
        assert_eq!(kinds(pair), [CGEventType::KeyDown, CGEventType::KeyUp]);
        assert_eq!((pair[0].key, pair[0].flags), (pair[1].key, pair[1].flags));
        assert_ne!(pair[0].key, 0);
    }
    assert!(!posted[0].flags.contains(CGEventFlags::MaskShift));
    assert!(posted[2].flags.contains(CGEventFlags::MaskShift));
    assert_eq!(
        (posted[8].key, posted[10].key, posted[12].key),
        (0x31, 0x30, 0x24)
    );
}

#[test]
fn text_follows_the_keyboard_layout() {
    let stroke = KeyStroke {
        key: 0x0C,
        flags: CGEventFlags::MaskAlternate,
    };
    let f = Fixture::with_layout(
        rect(0.0, 0.0, 10.0, 10.0),
        LayoutMap::from([(b'a', stroke)]),
    );
    let posted = f.send(&[build::text("ab")]);
    assert_eq!((posted[0].key, posted[0].flags), (0x0C, stroke.flags));
    assert_eq!(
        (posted[2].key, posted[2].flags),
        (0x0B, CGEventFlags::empty())
    );
}

#[test]
fn other_text_uses_unicode_events_per_character() {
    let f = square();
    let characters = ["中", "😀", "e\u{301}", "👨‍👩‍👧", "🇲🇳"];
    let posted = f.send(&[build::text(&characters.concat())]);
    assert_eq!(posted.len(), characters.len() * 2);
    for (pair, character) in posted.chunks(2).zip(characters) {
        assert_eq!(kinds(pair), [CGEventType::KeyDown, CGEventType::KeyUp]);
        for event in pair {
            assert_eq!((event.key, event.flags), (0, CGEventFlags::empty()));
            assert_eq!(event.text, character);
        }
    }
    let returns = f.send(&[build::text("\r\n")]);
    assert_eq!(returns.len(), 2, "CR LF is one Return");
}

#[test]
fn pinch_needs_a_beginning() {
    let f = square();
    let gesture = CGEventType(29);
    let change = build::magnify(1, None, 0.25);
    let end = build::magnify(2, None, 0.0);
    assert_eq!(f.send(&[change.clone(), end.clone()]), []);

    let begin = build::magnify(0, Some((0x8000, 0x8000)), 0.0);
    let posted = f.send(&[begin, change, end.clone()]);
    assert_eq!(kinds(&posted), [gesture; 3]);
    for event in posted {
        assert_near(event.location, 500.0, 500.0);
    }
    assert_eq!(f.send(&[end]), [], "already over");
}

#[test]
fn nothing_is_posted_without_a_display() {
    let f = Fixture::new(CGRect::ZERO);
    let posted = f.send(&[
        build::mouse_move(0, 1, 1, 1),
        build::button(true, 0, 0, 1, 1, 2),
        build::wheel(0, 3, 1, 1, 1.0, 1.0),
        build::magnify(0, Some((1, 1)), 0.0),
    ]);
    assert_eq!(posted, []);
}

#[test]
fn switching_displays_releases_and_moves() {
    let f = square();
    f.button(true, 0, 0x8000, 0);
    f.session.set_display(1);
    assert_eq!(f.take(), [], "same display");
    *f.backend.bounds.lock() = rect(2000.0, 0.0, 1001.0, 1001.0);
    f.session.set_display(2);
    assert_eq!(kinds(&f.take()), [CGEventType::LeftMouseUp]);
    assert_near(f.move_to(0x8000, 0x8000, 0)[0].location, 2500.0, 500.0);
}

#[test]
fn bounds_follow_display_changes() {
    let f = square();
    let center = NSNotificationCenter::new();
    let observer = ScreenObserver::new(center.clone(), Arc::downgrade(&f.session.shared));
    let resize = |size| {
        *f.backend.bounds.lock() = rect(0.0, 0.0, size, size);
        // SAFETY: the name is a framework constant, and the center is private to this test.
        unsafe {
            let name = NSApplicationDidChangeScreenParametersNotification;
            center.postNotificationName_object(name, None);
        }
        f.move_to(0x8000, 0x8000, 0)[0].location
    };
    assert_near(resize(2001.0), 1000.0, 1000.0);
    drop(observer);
    assert_near(resize(4001.0), 1000.0, 1000.0);
}

#[test]
fn display_change_while_a_session_starts_is_not_missed() {
    let mut f = square();
    // Changed after the bounds were read, and announced before anyone listened.
    *f.backend.bounds.lock() = rect(0.0, 0.0, 2001.0, 2001.0);
    f.session.follow_displays(NSNotificationCenter::new());
    assert_near(f.move_to(0x8000, 0x8000, 0)[0].location, 1000.0, 1000.0);
}

#[test]
fn daemon_gets_frames_and_the_release() {
    let f = square();
    let key = build::key(true, 0, false, "KeyA");
    f.backend.daemon_takes_input.store(true, Ordering::Relaxed);
    assert_eq!(
        f.send(std::slice::from_ref(&key)),
        [],
        "not posted here too"
    );
    f.backend.daemon_takes_input.store(false, Ordering::Relaxed);

    let id = f.session.shared.id.clone();
    assert_eq!(*f.backend.forwarded.lock(), [(id.clone(), 1, key)]);
    f.session.release_held();
    f.session.release_held();
    assert_eq!(*f.backend.released.lock(), [id], "once");
}

#[test]
fn session_ids_are_unique() {
    let ids: HashSet<_> = (0..10)
        .map(|_| square().session.shared.id.clone())
        .collect();
    assert_eq!(ids.len(), 10);
}

#[test]
fn sessions_can_be_shared_between_threads() {
    fn check<T: Send + Sync>() {}
    check::<InputSession>();
}
