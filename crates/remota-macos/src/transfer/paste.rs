//! Pastes into the app under a point: click it, wait until it is in front, then press Command-V.

use std::thread;
use std::time::{Duration, Instant};

use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};
use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{CGEvent, CGEventFlags, CGEventType, CGKeyCode};

use super::events::{self, EventSource, KEY_COMMAND, KEY_V};
use crate::main_thread::run_sync;

const KEY_HOLD: Duration = Duration::from_millis(8);

/// What pasting does to the desktop, so that the order of events can be tested without one.
pub trait PasteActions {
    fn click(&mut self) -> bool;
    fn activate(&mut self, pid: libc::pid_t);
    fn frontmost(&mut self) -> Option<libc::pid_t>;
    fn press_paste(&mut self) -> bool;
}

#[derive(Debug, Clone, Copy)]
pub struct PasteTiming {
    pub timeout: Duration,
    pub settle: Duration,
    pub poll: Duration,
}

impl Default for PasteTiming {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(200),
            settle: Duration::from_millis(50),
            poll: Duration::from_millis(15),
        }
    }
}

/// Never presses Command-V unless `target` is the app in front.
pub fn paste_into(
    target: Option<libc::pid_t>,
    actions: &mut impl PasteActions,
    timing: PasteTiming,
) -> bool {
    let Some(target) = target else { return false };
    // The click comes first, because it raises the window under the pointer.
    if !actions.click() {
        return false;
    }
    if actions.frontmost() != Some(target) {
        actions.activate(target);
    }
    let deadline = Instant::now() + timing.timeout;
    thread::sleep(timing.settle);
    while actions.frontmost() != Some(target) && Instant::now() < deadline {
        thread::sleep(timing.poll);
    }
    actions.frontmost() == Some(target) && actions.press_paste()
}

/// Creates all four events before posting any, so that Command is never left held down.
pub fn press_command_v(
    mut make: impl FnMut(CGKeyCode, bool) -> Option<CFRetained<CGEvent>>,
    mut post: impl FnMut(&CGEvent),
    hold: Duration,
) -> bool {
    let mut event = |key, down, kind: Option<CGEventType>, flags| {
        let event = make(key, down)?;
        if let Some(kind) = kind {
            CGEvent::set_type(Some(&event), kind);
        }
        CGEvent::set_flags(Some(&event), flags);
        Some(event)
    };
    let (command, none) = (CGEventFlags::MaskCommand, CGEventFlags::empty());
    let mut events = || {
        Some([
            event(KEY_COMMAND, true, Some(CGEventType::FlagsChanged), command)?,
            event(KEY_V, true, None, command)?,
            event(KEY_V, false, None, command)?,
            event(KEY_COMMAND, false, Some(CGEventType::FlagsChanged), none)?,
        ])
    };
    let Some([command_down, v_down, v_up, command_up]) = events() else {
        return false;
    };
    post(&command_down);
    post(&v_down);
    thread::sleep(hold);
    post(&v_up);
    post(&command_up);
    true
}

/// The real desktop.
pub struct Desktop {
    source: EventSource,
    point: CGPoint,
}

impl Desktop {
    pub fn at(point: CGPoint) -> Self {
        Self {
            source: EventSource::new(),
            point,
        }
    }
}

impl PasteActions for Desktop {
    fn click(&mut self) -> bool {
        let event = |kind| self.source.mouse(kind, self.point);
        let events = [
            event(CGEventType::MouseMoved),
            event(CGEventType::LeftMouseDown),
            event(CGEventType::LeftMouseUp),
        ];
        let [Some(moved), Some(down), Some(up)] = events else {
            return false;
        };
        for event in [moved, down, up] {
            events::post(&event);
        }
        true
    }

    fn activate(&mut self, pid: libc::pid_t) {
        run_sync(|_| {
            if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
                app.activateWithOptions(NSApplicationActivationOptions::empty());
            }
        });
    }

    fn frontmost(&mut self) -> Option<libc::pid_t> {
        // Only updated by the main thread's event loop, which runs between these calls.
        run_sync(|_| {
            Some(
                NSWorkspace::sharedWorkspace()
                    .frontmostApplication()?
                    .processIdentifier(),
            )
        })
    }

    fn press_paste(&mut self) -> bool {
        press_command_v(
            |key, down| self.source.key(key, down),
            events::post,
            KEY_HOLD,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: libc::pid_t = 4242;

    /// The target app comes to the front at the given look.
    struct FakeDesktop {
        log: Vec<String>,
        looks: u32,
        in_front_at: u32,
        clicks: bool,
    }

    impl FakeDesktop {
        fn new(in_front_at: u32) -> Self {
            Self {
                log: Vec::new(),
                looks: 0,
                in_front_at,
                clicks: true,
            }
        }
    }

    impl PasteActions for FakeDesktop {
        fn click(&mut self) -> bool {
            self.log.push("click".into());
            self.clicks
        }

        fn activate(&mut self, pid: libc::pid_t) {
            self.log.push(format!("activate {pid}"));
        }

        fn frontmost(&mut self) -> Option<libc::pid_t> {
            self.looks += 1;
            Some(if self.looks >= self.in_front_at {
                TARGET
            } else {
                1111
            })
        }

        fn press_paste(&mut self) -> bool {
            self.log.push("paste".into());
            true
        }
    }

    fn timing(timeout: u64, settle: u64) -> PasteTiming {
        let ms = Duration::from_millis;
        PasteTiming {
            timeout: ms(timeout),
            settle: ms(settle),
            poll: ms(5),
        }
    }

    #[test]
    fn nothing_is_pasted_when_the_target_does_not_come_to_the_front() {
        let mut desktop = FakeDesktop::new(u32::MAX);
        assert!(!paste_into(Some(TARGET), &mut desktop, timing(30, 5)));
        assert_eq!(desktop.log, ["click", "activate 4242"]);
    }

    #[test]
    fn pastes_once_the_target_is_in_front() {
        let mut desktop = FakeDesktop::new(3);
        assert!(paste_into(Some(TARGET), &mut desktop, timing(100, 5)));
        assert_eq!(desktop.log, ["click", "activate 4242", "paste"]);

        let mut desktop = FakeDesktop::new(0);
        assert!(paste_into(Some(TARGET), &mut desktop, timing(50, 0)));
        assert_eq!(desktop.log, ["click", "paste"]);
    }

    #[test]
    fn gives_up_without_a_target_or_a_click() {
        let mut desktop = FakeDesktop::new(0);
        assert!(!paste_into(None, &mut desktop, timing(50, 0)));
        assert!(desktop.log.is_empty());
        desktop.clicks = false;
        assert!(!paste_into(Some(TARGET), &mut desktop, timing(50, 0)));
        assert_eq!(desktop.log, ["click"]);
    }

    #[test]
    fn no_key_is_pressed_unless_all_four_events_exist() {
        let (mut made, mut posted) = (0, 0);
        let make = |key, down| {
            made += 1;
            if made == 4 {
                None
            } else {
                CGEvent::new_keyboard_event(None, key, down)
            }
        };
        assert!(!press_command_v(make, |_| posted += 1, Duration::ZERO));
        assert_eq!((made, posted), (4, 0));

        let mut posted = Vec::new();
        let make = |key, down| CGEvent::new_keyboard_event(None, key, down);
        let post = |event: &CGEvent| {
            let held = CGEvent::flags(Some(event)).contains(CGEventFlags::MaskCommand);
            posted.push((CGEvent::r#type(Some(event)), held));
        };
        assert!(press_command_v(make, post, Duration::ZERO));
        let expected = [
            (CGEventType::FlagsChanged, true),
            (CGEventType::KeyDown, true),
            (CGEventType::KeyUp, true),
            (CGEventType::FlagsChanged, false),
        ];
        assert_eq!(posted, expected);
    }
}
