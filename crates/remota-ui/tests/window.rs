//! The real window and alerts, built but never put on screen. AppKit only works on the main
//! thread, so this has its own `main` instead of the usual test runner.

use std::cell::RefCell;
use std::panic::catch_unwind;
use std::process::ExitCode;
use std::sync::Arc;

use objc2::rc::{Retained, Weak, autoreleasepool};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send};
use objc2_app_kit::*;
use objc2_core_foundation::CGFloat;
use objc2_core_graphics::CGColor;
use objc2_foundation::{NSDate, NSObject, NSPoint, NSRunLoop, NSString};
use remota_core::direct::DirectNetworkConfig;
use remota_core::peers::WakeResult;
use remota_ui::screen::Shown;
use remota_ui::*;

mod support;
use support::{FakeData, FakeHost, peer, ready_mac, sample_peers, settle};

type Test = (&'static str, fn());

const TESTS: &[Test] = &[
    (
        "status_badge_adapts_to_appearance_changes",
        status_badge_adapts_to_appearance_changes,
    ),
    (
        "dots_adapt_to_appearance_changes",
        dots_adapt_to_appearance_changes,
    ),
    (
        "hover_tint_adapts_to_appearance_changes",
        hover_tint_adapts_to_appearance_changes,
    ),
    (
        "tun_error_is_short_and_direct_mode_stays_ready",
        tun_error_is_short_and_direct_mode_stays_ready,
    ),
    (
        "a_failed_start_is_readable_to_the_end_on_both_tabs",
        a_failed_start_is_readable_to_the_end_on_both_tabs,
    ),
    (
        "command_r_refreshes_and_command_q_falls_through",
        command_r_refreshes_and_command_q_falls_through,
    ),
    ("tabs_switch_cards", tabs_switch_cards),
    (
        "permissions_replace_the_share_card",
        permissions_replace_the_share_card,
    ),
    (
        "checkboxes_wait_for_the_change",
        checkboxes_wait_for_the_change,
    ),
    (
        "failed_change_explains_itself",
        failed_change_explains_itself,
    ),
    ("direct_mode_controls", direct_mode_controls),
    (
        "port_editor_validates_and_applies",
        port_editor_validates_and_applies,
    ),
    (
        "interface_menu_selects_an_address",
        interface_menu_selects_an_address,
    ),
    (
        "address_picker_lines_up_with_the_buttons_below",
        address_picker_lines_up_with_the_buttons_below,
    ),
    (
        "device_rows_act_on_their_device",
        device_rows_act_on_their_device,
    ),
    ("rows_follow_the_list", rows_follow_the_list),
    ("footer_follows_the_updater", footer_follows_the_updater),
    (
        "update_alert_installs_what_is_still_on_offer",
        update_alert_installs_what_is_still_on_offer,
    ),
    ("window_shape", window_shape),
    ("window_fits_its_content", window_fits_its_content),
    (
        "nothing_is_read_before_the_window_opens",
        nothing_is_read_before_the_window_opens,
    ),
    ("showing_and_closing", showing_and_closing),
    (
        "an_open_window_follows_the_host",
        an_open_window_follows_the_host,
    ),
    (
        "buttons_click_when_released_inside",
        buttons_click_when_released_inside,
    ),
    ("nothing_outlives_the_hub", nothing_outlives_the_hub),
    ("controls_speak_and_take_keys", controls_speak_and_take_keys),
    (
        "language_changes_show_at_once",
        language_changes_show_at_once,
    ),
];

fn main() -> ExitCode {
    let filter = std::env::args().skip(1).find(|arg| !arg.starts_with('-'));
    screen::hold_back();
    NSApplication::sharedApplication(mtm());
    let mut failed = 0;
    for (name, test) in TESTS {
        if filter
            .as_ref()
            .is_some_and(|filter| !name.contains(filter.as_str()))
        {
            continue;
        }
        lang::set_override(Some("en"));
        screen::take_shown();
        let passed = catch_unwind(|| autoreleasepool(|_| test())).is_ok();
        println!("test {name} ... {}", if passed { "ok" } else { "FAILED" });
        failed += i32::from(!passed);
    }
    println!("\n{failed} failed");
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

// --- Helpers ---

fn mtm() -> MainThreadMarker {
    MainThreadMarker::new().expect("main thread")
}

struct App {
    host: Arc<FakeHost>,
    hub: Hub,
}

impl App {
    fn new(data: FakeData) -> Self {
        let host = Arc::new(FakeHost::new(data));
        let hub = Hub::new(mtm(), host.clone());
        hub.window();
        hub.refresh_peers(true);
        settle();
        host.take_calls();
        Self { host, hub }
    }

    fn root(&self) -> Retained<NSView> {
        self.hub.window().contentView().expect("content view")
    }

    /// Changes what the host reports and lets the window know.
    fn change(&self, change: impl FnOnce(&mut FakeData)) {
        change(&mut self.host.data());
        self.hub.refresh_local();
        self.hub.rerender();
    }

    fn press(&self, label: &str) {
        press(&self.root(), label);
    }

    fn shows(&self, text: &str) -> bool {
        labels(&self.root()).iter().any(|label| label == text)
    }

    fn calls(&self) -> Vec<String> {
        self.host.take_calls()
    }
}

/// `root` and everything in it that is not hidden.
fn visible(root: &NSView) -> Vec<Retained<NSView>> {
    if root.isHidden() {
        return Vec::new();
    }
    let mut views = vec![root.retain()];
    for view in root.subviews().iter() {
        views.extend(visible(&view));
    }
    views
}

fn text_fields(root: &NSView) -> Vec<Retained<NSTextField>> {
    visible(root)
        .into_iter()
        .filter_map(|view| view.downcast().ok())
        .collect()
}

fn labels(root: &NSView) -> Vec<String> {
    let texts = text_fields(root)
        .into_iter()
        .map(|field| field.stringValue().to_string());
    texts.filter(|text| !text.is_empty()).collect()
}

fn field(root: &NSView, text: &str) -> Retained<NSTextField> {
    let found = text_fields(root)
        .into_iter()
        .find(|field| field.stringValue().to_string() == text);
    found.unwrap_or_else(|| panic!("no label {text:?} in {:?}", labels(root)))
}

fn spoken(view: &NSView) -> Option<String> {
    view.accessibilityLabel().map(|label| label.to_string())
}

/// The custom controls, each with what VoiceOver calls it.
fn controls(root: &NSView) -> Vec<(String, Retained<NSControl>)> {
    let controls = visible(root)
        .into_iter()
        .filter_map(|view| view.downcast::<NSControl>().ok());
    controls
        .filter(|control| {
            control
                .class()
                .name()
                .to_string_lossy()
                .contains("remota_ui")
        })
        .map(|control| (spoken(&control).unwrap_or_default(), control))
        .collect()
}

fn control(root: &NSView, label: &str) -> Retained<NSControl> {
    let mut found = controls(root);
    let index = found.iter().position(|(spoken, _)| spoken == label);
    let index = index.unwrap_or_else(|| {
        panic!(
            "no control {label:?} in {:?}",
            found.iter().map(|(name, _)| name).collect::<Vec<_>>()
        )
    });
    found.swap_remove(index).1
}

fn press(root: &NSView, label: &str) {
    assert!(
        control(root, label).accessibilityPerformPress(),
        "{label} is disabled"
    );
}

/// A standard AppKit button by its title.
fn button(root: &NSView, title: &str) -> Retained<NSButton> {
    let buttons = visible(root)
        .into_iter()
        .filter_map(|view| view.downcast::<NSButton>().ok());
    let mut buttons = buttons.filter(|button| button.title().to_string() == title);
    buttons
        .next()
        .unwrap_or_else(|| panic!("no button {title:?}"))
}

fn is_on(button: &NSButton) -> bool {
    button.state() == NSControlStateValueOn
}

fn click(button: &NSButton) {
    // SAFETY: the sender may be nil.
    unsafe { button.performClick(None) };
}

fn key(text: &str, modifiers: NSEventModifierFlags, code: u16) -> Retained<NSEvent> {
    let text = NSString::from_str(text);
    NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        NSEventType::KeyDown, NSPoint::ZERO, modifiers, 0.0, 0, None, &text, &text, false, code,
    )
    .expect("event")
}

/// The only window that was brought up since the last look.
fn shown_window() -> Retained<NSWindow> {
    match &screen::take_shown()[..] {
        [Shown::Window(window)] => window.clone(),
        other => panic!("expected one window, got {other:?}"),
    }
}

fn content(window: &NSWindow) -> Retained<NSView> {
    window.contentView().expect("content view")
}

fn set_dark(window: &NSWindow, dark: bool) {
    // SAFETY: these statics are constants in AppKit.
    let name = unsafe {
        if dark {
            NSAppearanceNameDarkAqua
        } else {
            NSAppearanceNameAqua
        }
    };
    window.setAppearance(NSAppearance::appearanceNamed(name).as_deref());
}

/// Red, green, blue and alpha in sRGB.
type Rgba = [CGFloat; 4];

fn rgba(color: &NSColor) -> Rgba {
    let color = color
        .colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())
        .expect("sRGB");
    [
        color.redComponent(),
        color.greenComponent(),
        color.blueComponent(),
        color.alphaComponent(),
    ]
}

fn background(view: &NSView) -> Rgba {
    let color = view
        .layer()
        .and_then(|layer| layer.backgroundColor())
        .expect("background");
    let color: &CGColor = &color;
    rgba(&NSColor::colorWithCGColor(color).expect("color"))
}

fn text_color(field: &NSTextField) -> Rgba {
    let color = field.textColor().expect("text color");
    let result = std::cell::Cell::new([0.0; 4]);
    let resolve = block2::StackBlock::new(|| result.set(rgba(&color)));
    field
        .effectiveAppearance()
        .performAsCurrentDrawingAppearance(&resolve);
    result.get()
}

fn over(front: Rgba, back: Rgba) -> Rgba {
    let mix = |i: usize| front[i] * front[3] + back[i] * (1.0 - front[3]);
    [mix(0), mix(1), mix(2), 1.0]
}

fn luminance(color: Rgba) -> CGFloat {
    let linear = |v: CGFloat| {
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color[0]) + 0.7152 * linear(color[1]) + 0.0722 * linear(color[2])
}

fn contrast(front: Rgba, back: Rgba) -> CGFloat {
    let (a, b) = (luminance(over(front, back)), luminance(back));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn parent(view: &NSView) -> Retained<NSView> {
    // SAFETY: the window under test owns the whole tree.
    unsafe { view.superview() }.expect("superview")
}

/// The dot in front of a label.
fn dot_before(label: &NSView) -> Retained<NSView> {
    let row = parent(label).downcast::<NSStackView>().expect("row");
    row.arrangedSubviews().firstObject().expect("dot")
}

/// Reachable by direct mode only, without devices.
fn direct_only() -> FakeData {
    FakeData {
        tailnet: TailnetStatus::default(),
        found: Some(Ok(Vec::new())),
        ..ready_mac()
    }
}

fn now() -> f64 {
    remota_core::clock::unix_seconds()
}

fn with_peers() -> FakeData {
    FakeData {
        found: Some(Ok(sample_peers(now()))),
        ..ready_mac()
    }
}

// --- Appearance ---

fn status_badge_adapts_to_appearance_changes() {
    for connections in [0, 1] {
        let mut data = FakeData {
            tab: ShareTab::Direct,
            ..direct_only()
        };
        data.local.connections = connections;
        let app = App::new(data);
        let window = app.hub.window();
        let label = field(
            &app.root(),
            if connections == 0 {
                "Ready"
            } else {
                "1 connected"
            },
        );
        let pill = parent(&parent(&label));
        for dark in [true, false, true] {
            set_dark(window, dark);
            app.hub.rerender();
            window.layoutIfNeeded();
            let text = text_color(&label);
            if dark {
                assert!(luminance(text) > 0.7, "light text in dark mode");
            } else {
                assert!(luminance(text) < 0.2, "dark text in light mode");
            }
            let behind = over(background(&pill), background(&app.root()));
            let contrast = contrast(text, behind);
            assert!(
                contrast >= 7.0,
                "contrast {contrast}, dark {dark}, {connections} connected"
            );
        }
    }
}

fn dots_adapt_to_appearance_changes() {
    let asleep = remota_core::peers::DesktopPeer {
        available: false,
        ..peer("a", "Sleeping Mac")
    };
    let mut data = FakeData {
        found: Some(Ok(vec![asleep])),
        ..ready_mac()
    };
    data.local.direct.enabled = false;
    let app = App::new(data);
    let window = app.hub.window();
    let dots = ["LAN / VPN", "Offline"].map(|text| dot_before(&field(&app.root(), text)));
    for dark in [true, false, true] {
        // Without another render: the views follow the appearance by themselves.
        set_dark(window, dark);
        window.layoutIfNeeded();
        for dot in &dots {
            let luminance = luminance(background(dot));
            assert!(
                if dark {
                    luminance > 0.7
                } else {
                    luminance < 0.2
                },
                "{luminance}, dark {dark}"
            );
        }
    }
}

fn hover_tint_adapts_to_appearance_changes() {
    let app = App::new(FakeData {
        tab: ShareTab::Direct,
        ..ready_mac_without_peers()
    });
    let none = NSEventModifierFlags::empty();
    // SAFETY: there is no user data to get wrong.
    let entered = unsafe {
        NSEvent::enterExitEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_trackingNumber_userData(
            NSEventType::MouseEntered, NSPoint::ZERO, none, 0.0, 0, None, 0, 0, std::ptr::null_mut(),
        )
    }
    .expect("event");
    for label in ["v0.1.0, Check for Updates…", "Direct Network Port :7444"] {
        let control = control(&app.root(), label);
        control.mouseEntered(&entered);
        for dark in [true, false, true] {
            set_dark(app.hub.window(), dark);
            app.hub.window().layoutIfNeeded();
            let [red, .., alpha] = background(&control);
            assert!(alpha > 0.0, "{label} is highlighted");
            assert_eq!(red > 0.5, dark, "{label}, dark {dark}");
        }
    }
}

// --- Cards ---

fn tun_error_is_short_and_direct_mode_stays_ready() {
    let error = TUN_REQUIRED_ERROR.to_owned();
    let mut data = FakeData {
        tailnet: TailnetStatus {
            url: None,
            error: Some(error.clone()),
        },
        found: Some(Err(error)),
        ..ready_mac()
    };
    data.local.direct = DirectNetworkConfig {
        enabled: false,
        ..data.local.direct
    };
    let app = App::new(data);
    let texts = labels(&app.root());
    let count = |text: &str| texts.iter().filter(|label| *label == text).count();
    assert!(app.shows(&t("status.offline", &[])));
    // Once on the sharing card and once in the device list.
    assert_eq!(count(&t("tailscale.tunRequired", &[])), 2);
    assert_eq!(count(&t("ai.copy", &[])), 2);
    assert_eq!(count(&t("share.copyLink", &[])), 0);

    app.change(|data| data.local.direct.enabled = true);
    assert!(app.shows(&t("status.ready", &[])));
}

fn a_failed_start_is_readable_to_the_end_on_both_tabs() {
    let error =
        format!("{STARTUP_ERROR}another program uses port 17581. Quit it, then open Remota again.");
    for tab in [ShareTab::Direct, ShareTab::Tailscale] {
        let mut data = FakeData {
            tab,
            ..ready_mac_without_peers()
        };
        data.local.direct_error = Some(error.clone());
        data.tailnet = TailnetStatus {
            url: None,
            error: Some(error.clone()),
        };
        let app = App::new(data);
        app.hub.window().layoutIfNeeded();
        // The device list may show it too, in grey.
        let orange = NSColor::systemOrangeColor();
        let label = text_fields(&app.root())
            .into_iter()
            .find(|field| {
                field.stringValue().to_string() == error
                    && field.textColor() == Some(orange.clone())
            })
            .expect("on the card");
        let size = label.frame().size;
        // As wide as the text would be on a single line.
        let text = label.cell().expect("cell").cellSize();
        let lines = (size.height / text.height).floor();
        assert!(
            text.width <= size.width * lines,
            "{tab:?}: {size:?}, {text:?}"
        );
        // SAFETY: the label is in a window that outlives this.
        let card = unsafe { label.superview() }.expect("column").frame().size;
        assert!(card.height >= size.height, "{tab:?}: {card:?}, {size:?}");

        // Short texts take one line again.
        app.change(|data| {
            data.local.direct_error = None;
            data.tailnet.error = Some("Connect to Tailscale.".into());
        });
        app.hub.window().layoutIfNeeded();
        assert_ne!(label.stringValue().to_string(), error, "{tab:?}");
        assert!(label.frame().size.height < 20.0, "{tab:?}");
    }
}

fn command_r_refreshes_and_command_q_falls_through() {
    let app = App::new(ready_mac_without_peers());
    let command = NSEventModifierFlags::Command;
    assert!(app.root().performKeyEquivalent(&key("r", command, 15)));
    settle();
    assert!(app.calls().contains(&"sync".to_owned()));
    assert!(!app.root().performKeyEquivalent(&key("q", command, 12)));
    let shifted = command | NSEventModifierFlags::Shift;
    assert!(!app.root().performKeyEquivalent(&key("r", shifted, 15)));
    settle();
    assert!(app.calls().is_empty());
}

fn ready_mac_without_peers() -> FakeData {
    FakeData {
        found: Some(Ok(Vec::new())),
        ..ready_mac()
    }
}

fn tabs_switch_cards() {
    let app = App::new(ready_mac_without_peers());
    let selected = |label| {
        let value = control(&app.root(), label)
            .accessibilityValue()
            .expect("value");
        value
            .downcast::<objc2_foundation::NSNumber>()
            .expect("number")
            .as_isize()
            == 1
    };
    assert!(app.shows("Amy’s MacBook Pro") && !app.shows("Direct Network"));
    assert!(selected("Tailscale") && !selected("LAN / VPN"));

    app.press("LAN / VPN");
    assert_eq!(app.calls(), ["tab Direct"]);
    assert!(!app.shows("Amy’s MacBook Pro") && app.shows("Direct Network"));
    assert!(!selected("Tailscale") && selected("LAN / VPN"));

    app.press("Tailscale");
    assert!(app.shows("Amy’s MacBook Pro") && !app.shows("Direct Network"));
}

fn permissions_replace_the_share_card() {
    let mut data = ready_mac_without_peers();
    data.local.screen_recording = false;
    data.local.accessibility = false;
    let app = App::new(data);
    assert!(app.shows("macOS permissions needed") && app.shows("Setup needed"));
    assert!(!app.shows("Amy’s MacBook Pro") && !app.shows("LAN / VPN"));
    app.press("Grant");
    assert_eq!(app.calls(), ["permission ScreenRecording"]);

    app.change(|data| data.local.screen_recording = true);
    assert!(app.shows("Granted"));
    app.press("Grant");
    assert_eq!(app.calls(), ["permission Accessibility"]);

    app.change(|data| data.local.accessibility = true);
    assert!(!app.shows("macOS permissions needed") && app.shows("Ready"));
    assert!(app.shows("Amy’s MacBook Pro") && app.shows("LAN / VPN"));
}

fn direct_mode_controls() {
    let app = App::new(FakeData {
        tab: ShareTab::Direct,
        ..ready_mac_without_peers()
    });
    app.press("Copy Link");
    assert_eq!(app.calls(), ["copy http://192.168.1.10:7444/t/A10B2C"]);
    assert!(app.shows("Copied"));
    app.press(&t("direct.rotateHelp", &[]));
    assert_eq!(app.calls(), ["direct RotateToken"]);

    let switches = visible(&app.root()).into_iter();
    let switch = switches
        .filter_map(|view| view.downcast::<NSSwitch>().ok())
        .next()
        .expect("switch");
    assert_eq!(switch.state(), NSControlStateValueOn);
    // SAFETY: the sender may be nil.
    unsafe { switch.performClick(None) };
    assert_eq!(app.calls(), ["direct Enabled(false)"]);
    assert_eq!(switch.state(), NSControlStateValueOff);
    assert!(!app.shows("Copied"), "the details are hidden");

    app.change(|data| data.local.direct_error = Some("Port in use".into()));
    app.press("Copy for AI");
    let calls = app.calls();
    assert!(calls.len() == 1 && calls[0].starts_with("copy ") && calls[0].contains("Port in use"));
}

fn port_editor_validates_and_applies() {
    let app = App::new(FakeData {
        tab: ShareTab::Direct,
        ..ready_mac_without_peers()
    });
    app.press("Direct Network Port :7444");
    let [Shown::Popover(popover)] = &screen::take_shown()[..] else {
        panic!("no popover")
    };
    let editor = popover.contentViewController().expect("editor").view();
    // The popover would have given it a window.
    let window = NSPanel::new(mtm());
    window.setContentView(Some(&editor));

    let port = field(&editor, "7444");
    let set_port = |text: &str| port.setStringValue(&NSString::from_str(text));
    for invalid in ["80", "7443", "65536", "", "port"] {
        set_port(invalid);
        press(&editor, "Apply");
        assert!(
            labels(&editor).contains(&t("direct.portInvalid", &[])),
            "{invalid}"
        );
        assert!(app.calls().is_empty());
    }
    set_port(" 8080 ");
    press(&editor, "Apply");
    assert_eq!(app.calls(), ["direct Port(8080)"]);
    assert!(!control(&editor, "Apply").isEnabled());

    let (_, answer) = app.host.data().direct.remove(0);
    answer(Err("Port 8080 is taken".into()));
    settle();
    assert!(labels(&editor).contains(&"Port 8080 is taken".to_owned()));
    assert!(control(&editor, "Apply").isEnabled());

    // Return in the field applies as well.
    // SAFETY: the field's own action and target.
    assert!(unsafe { port.sendAction_to(port.action(), port.target().as_deref()) });
    assert_eq!(app.calls(), ["direct Port(8080)"]);
    let (_, answer) = app.host.data().direct.remove(0);
    answer(Ok(()));
    settle();
    assert!(labels(&editor).contains(&t("direct.portHint", &[])));
}

define_class!(
    /// Hands out prepared mouse events instead of waiting for the user's.
    // SAFETY: NSPanel has no subclassing requirements, and ScriptedPanel does not implement Drop.
    #[unsafe(super(NSPanel, NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = RefCell<Vec<Retained<NSEvent>>>]
    struct ScriptedPanel;

    impl ScriptedPanel {
        #[unsafe(method_id(nextEventMatchingMask:))]
        fn next_event(&self, _mask: NSEventMask) -> Option<Retained<NSEvent>> {
            let mut events = self.ivars().borrow_mut();
            (!events.is_empty()).then(|| events.remove(0))
        }
    }
);

fn mouse(kind: NSEventType, at: NSPoint) -> Retained<NSEvent> {
    let none = NSEventModifierFlags::empty();
    NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        kind, at, none, 0.0, 0, None, 0, 1, 1.0,
    )
    .expect("event")
}

fn buttons_click_when_released_inside() {
    let app = App::new(FakeData {
        tab: ShareTab::Direct,
        ..ready_mac_without_peers()
    });
    app.press("Direct Network Port :7444");
    let [Shown::Popover(popover)] = &screen::take_shown()[..] else {
        panic!("no popover")
    };
    let editor = popover.contentViewController().expect("editor").view();
    let this = ScriptedPanel::alloc(mtm()).set_ivars(RefCell::default());
    // SAFETY: `init` is NSWindow's plain initialiser.
    let panel: Retained<ScriptedPanel> = unsafe { msg_send![super(this), init] };
    panel.setContentView(Some(&editor));
    panel.layoutIfNeeded();

    let apply = control(&editor, "Apply");
    let inside = apply.convertPoint_toView(apply.bounds().mid(), None);
    let outside = NSPoint::new(inside.x, inside.y + 100.0);
    let (drag, up) = (NSEventType::LeftMouseDragged, NSEventType::LeftMouseUp);
    let click = |moves: &[(NSEventType, NSPoint)]| {
        panel
            .ivars()
            .replace(moves.iter().map(|(kind, at)| mouse(*kind, *at)).collect());
        apply.mouseDown(&mouse(NSEventType::LeftMouseDown, inside));
        assert!(
            panel.ivars().borrow().is_empty(),
            "follows the mouse until it is released"
        );
        app.calls()
    };
    assert!(click(&[(drag, outside), (up, outside)]).is_empty());
    assert_eq!(
        click(&[(drag, outside), (drag, inside), (up, inside)]),
        ["direct Port(7444)"]
    );
    // Busy applying, so it neither clicks nor waits for the mouse.
    assert!(click(&[]).is_empty());

    // The simpler controls click as soon as the mouse goes down.
    control(&app.root(), "Tailscale").mouseDown(&mouse(NSEventType::LeftMouseDown, NSPoint::ZERO));
    assert_eq!(app.calls(), ["tab Tailscale"]);
}

fn interface_menu_selects_an_address() {
    let app = App::new(FakeData {
        tab: ShareTab::Direct,
        ..ready_mac_without_peers()
    });
    app.press("Wi-Fi · 192.168.1.10");
    let [Shown::Menu(menu)] = &screen::take_shown()[..] else {
        panic!("no menu")
    };
    let items: Vec<_> = menu
        .itemArray()
        .iter()
        .map(|i| (i.title().to_string(), i.state()))
        .collect();
    let expected = [
        ("Wi-Fi · 192.168.1.10".to_owned(), NSControlStateValueOn),
        ("Ethernet · 10.0.0.5".to_owned(), NSControlStateValueOff),
    ];
    assert_eq!(items, expected);
    menu.performActionForItemAtIndex(1);
    assert!(app.shows("Ethernet · 10.0.0.5"));
    app.press("Copy Link");
    assert_eq!(app.calls(), ["copy http://10.0.0.5:7444/t/A10B2C"]);

    app.change(|data| data.local.direct_interfaces.clear());
    assert!(app.shows(&t("direct.noInterface", &[])) && !app.shows("Ethernet · 10.0.0.5"));
    assert!(!control(&app.root(), "Copied").isEnabled());
}

fn address_picker_lines_up_with_the_buttons_below() {
    for code in ["en", "zh-Hans", "ko", "de", "fr"] {
        lang::set_override(Some(code));
        let app = App::new(FakeData {
            tab: ShareTab::Direct,
            ..ready_mac_without_peers()
        });
        app.hub.window().layoutIfNeeded();
        let edges = |label: &str| {
            let control = control(&app.root(), label);
            let frame = control.convertRect_toView(control.bounds(), None);
            (frame.min().x, frame.max().x)
        };
        let (left, right) = edges("Wi-Fi · 192.168.1.10");
        assert_eq!(left, edges(&t("share.copyLink", &[])).0, "{code}");
        assert_eq!(right, edges(&t("direct.rotateHelp", &[])).1, "{code}");
    }
}

// --- Devices ---

fn device_rows_act_on_their_device() {
    let app = App::new(with_peers());
    app.press("Connect");
    app.press("Show");
    app.press("Wake");
    assert_eq!(
        app.calls(),
        ["open studio", "open workstation", "wake living-room"]
    );
    app.press("Office iMac");
    assert_eq!(app.calls(), ["copy https://office.tail1234.ts.net:7443"]);
    app.press("Connected · 95 ms · DERP (tok)");
    assert_eq!(
        app.calls(),
        ["url https://tailscale.com/kb/1257/connection-types"]
    );

    let answer = app.host.data().wakes.remove(0).1;
    answer(Ok(WakeResult::default()));
    settle();
    assert!(!app.shows("Offline · 2h ago"), "{:?}", labels(&app.root()));

    app.hub.set_peer_viewing("studio", true);
    assert!(app.shows("Connected · 12 ms"));
}

fn rows_follow_the_list() {
    let app = App::new(with_peers());
    let names = |app: &App| {
        let all = labels(&app.root());
        let mut names: Vec<_> = sample_peers(now())
            .into_iter()
            .map(|peer| peer.name)
            .collect();
        names.retain(|name| all.contains(name));
        names
    };
    assert_eq!(names(&app).len(), 5);
    let kept = control(&app.root(), "Laptop");

    let mut peers = sample_peers(now());
    peers.drain(1..4);
    app.host.data().found = Some(Ok(peers));
    app.hub.refresh_peers(true);
    settle();
    assert_eq!(names(&app), ["Studio Mac", "Laptop"]);
    assert_eq!(control(&app.root(), "Laptop"), kept, "rows are reused");
    app.hub.window().layoutIfNeeded();
    assert!(kept.frame().size.width > 0.0 && parent(&kept).frame().size.height > 0.0);

    app.host.data().found = Some(Ok(Vec::new()));
    app.hub.refresh_peers(true);
    settle();
    assert!(names(&app).is_empty() && app.shows("No other devices yet"));
}

// --- Footer ---

fn checkboxes_wait_for_the_change() {
    let mut data = ready_mac_without_peers();
    data.local.launch_at_login = ServiceStatus::NotRegistered;
    let app = App::new(data);
    let checkbox = button(&app.root(), "Launch at login");
    click(&checkbox);
    assert_eq!(app.calls(), ["login true"]);
    assert!(!is_on(&checkbox), "not until the system agreed");

    app.host.data().local.launch_at_login = ServiceStatus::Enabled;
    let answer = app.host.data().services.remove(0);
    answer(Ok(()));
    settle();
    assert!(is_on(&checkbox));
    click(&checkbox);
    assert_eq!(app.calls(), ["login false"]);
    assert!(is_on(&checkbox));

    click(&button(&app.root(), "Remote unlock"));
    assert_eq!(app.calls(), ["unlock true"]);
}

fn failed_change_explains_itself() {
    let mut data = ready_mac_without_peers();
    data.local.launch_at_login = ServiceStatus::NotRegistered;
    let app = App::new(data);
    let fail = || {
        click(&button(&app.root(), "Launch at login"));
        let answer = app.host.data().services.remove(0);
        let message = "Operation not permitted".to_owned();
        answer(Err(ServiceError {
            domain: "SMAppServiceErrorDomain".into(),
            code: 1,
            message,
        }));
        settle();
        app.calls();
        shown_window()
    };
    let alert = fail();
    assert!(!is_on(&button(&app.root(), "Launch at login")));
    assert!(alert.level() == NSFloatingWindowLevel && !alert.isVisible());

    click(&button(&content(&alert), "Copy for AI"));
    let calls = app.calls();
    assert!(
        calls.len() == 1 && calls[0].contains("Operation not permitted"),
        "{calls:?}"
    );
    assert!(!button(&content(&alert), "Copied").isEnabled());

    // Failing again updates the open alert and lets the user copy again.
    assert_eq!(fail(), alert);
    assert!(button(&content(&alert), "Copy for AI").isEnabled());

    click(&button(&content(&alert), "OK"));
    let next = fail();
    assert_ne!(next, alert, "a closed alert is not reused");
    next.close();
    assert_ne!(fail(), next, "nor one closed with its window");
}

fn footer_follows_the_updater() {
    let app = App::new(ready_mac_without_peers());
    app.press("v0.1.0, Check for Updates…");
    assert_eq!(app.calls(), ["check updates"]);
    let set = |updater| app.change(|data| data.updater = updater);

    let tooltips = |app: &App| -> Vec<(String, Retained<NSView>)> {
        let views = visible(&app.root()).into_iter();
        views
            .filter_map(|view| Some((view.toolTip()?.to_string(), view)))
            .collect()
    };
    let with_tooltip = |text: String| {
        let found = tooltips(&app)
            .into_iter()
            .find(|(tooltip, _)| *tooltip == text);
        found.unwrap_or_else(|| panic!("no {text:?}")).1
    };
    let downloading = |progress| UpdaterState::Downloading {
        version: "0.2.0".into(),
        progress,
    };
    let expected = |percent| {
        t(
            "update.downloading",
            &[("version", "0.2.0"), ("pct", percent)],
        )
    };
    set(downloading(0.25));
    assert!(!app.shows("v0.1.0"));
    let ring = with_tooltip(expected("25"));
    set(downloading(0.5));
    assert_eq!(
        with_tooltip(expected("50")),
        ring,
        "the ring advances in place"
    );

    set(UpdaterState::Verifying);
    with_tooltip(t("update.verifying", &[]));
    set(UpdaterState::Installing);
    with_tooltip(t("update.installing", &[]));
    set(UpdaterState::Error("Signature mismatch".into()));
    app.press("Signature mismatch");
    assert_eq!(app.calls(), ["retry update"]);
    set(UpdaterState::Checking);
    assert!(app.shows("v0.1.0"));

    app.change(|data| data.local.display_error = Some("No display".into()));
    assert!(app.shows("No display"));
}

fn update_alert_installs_what_is_still_on_offer() {
    let release = |version: &str| UpdateRelease {
        version: version.into(),
        notes: "Faster.".into(),
    };
    let app = App::new(FakeData {
        updater: UpdaterState::Available(release("0.2.0")),
        ..ready_mac_without_peers()
    });
    let offer = t("menu.updateAvailable", &[("version", "0.2.0")]);
    let answer = |title: &str| {
        app.press(&offer);
        let alert = shown_window();
        assert!(labels(&content(&alert)).contains(&"Faster.".to_owned()));
        app.press(&offer);
        assert_eq!(shown_window(), alert, "one alert at a time");
        click(&button(&content(&alert), title));
        app.calls()
    };
    assert!(answer("Later").is_empty());
    assert_eq!(answer("Update Now"), ["install 0.2.0"]);
    app.host.data().updater = UpdaterState::Available(release("0.3.0"));
    assert!(
        answer("Update Now").is_empty(),
        "a different release by now"
    );
}

// --- Window ---

fn window_shape() {
    let app = App::new(ready_mac_without_peers());
    let window = app.hub.window();
    window.layoutIfNeeded();
    assert_eq!(window.title().to_string(), "Remota");
    assert_eq!(
        (window.contentMinSize().width, window.contentMaxSize().width),
        (500.0, 500.0)
    );
    assert_eq!(
        (
            window.contentMinSize().height,
            window.contentMaxSize().height
        ),
        (400.0, 680.0)
    );
    assert!(
        window
            .collectionBehavior()
            .contains(NSWindowCollectionBehavior::FullScreenNone)
    );
    let buttons = [
        (NSWindowButton::CloseButton, 18.0),
        (NSWindowButton::MiniaturizeButton, 38.0),
        (NSWindowButton::ZoomButton, 58.0),
    ];
    for (kind, x) in buttons {
        let button = window.standardWindowButton(kind).expect("button");
        let frame = button.convertRect_toView(button.bounds(), None);
        assert_eq!(frame.origin.x, x);
        assert_eq!(window.frame().size.height - frame.mid().y, 24.0);
    }
}

fn window_fits_its_content() {
    let app = App::new(ready_mac_without_peers());
    let window = app.hub.window();
    let height = || window.contentRectForFrameRect(window.frame()).size.height;
    let top = window.frame().max().y;
    assert_eq!(height(), 400.0, "the least it can be");

    app.host.data().found = Some(Ok(sample_peers(now())));
    app.hub.refresh_peers(true);
    settle();
    let with_peers = height();
    assert!(with_peers > 500.0 && with_peers < 620.0, "{with_peers}");
    app.press("LAN / VPN");
    assert_eq!(height(), 620.0, "the most it grows by itself");
    app.press("Tailscale");
    assert_eq!(height(), with_peers);
    assert_eq!(window.frame().max().y, top, "the top edge stays");
}

/// The app refreshes the window whenever Tailscale connects, which at login is before it is shown.
fn nothing_is_read_before_the_window_opens() {
    let host = Arc::new(FakeHost::new(ready_mac_without_peers()));
    let hub = Hub::new(mtm(), host.clone());
    host.data().local.connections = 1;
    hub.refresh_local();
    hub.refresh_peers(true);
    settle();
    assert_eq!(host.take_calls(), [""; 0]);

    hub.show(false);
    let first_viewer = ["check updates if stale"];
    assert_eq!(host.take_calls(), first_viewer);
    hub.refresh_peers(true);
    settle();
    assert!(
        host.take_calls()
            .contains(&"discover with progress".to_owned())
    );
    hub.window().close();
    settle();
}

fn showing_and_closing() {
    let app = App::new(ready_mac_without_peers());
    app.hub.show(false);
    let window = app.hub.window().retain();
    let shown = screen::take_shown();
    assert_eq!(shown, [Shown::InDock(true), Shown::Window(window.clone())]);
    settle();
    assert!(
        app.calls().is_empty(),
        "nothing is searched for unless asked"
    );

    app.hub.show(true);
    settle();
    assert!(app.calls().contains(&"sync".to_owned()));
    screen::take_shown();
    window.close();
    settle();
    assert_eq!(screen::take_shown(), [Shown::InDock(false)]);

    app.hub.show(false);
    assert_eq!(
        screen::take_shown().last(),
        Some(&Shown::Window(window)),
        "it can be shown again"
    );
    app.hub.window().close();
    settle();
}

fn an_open_window_follows_the_host() {
    let app = App::new(ready_mac_without_peers());
    let rename_and_wait = |name: &str| {
        app.host.data().local.device_name = name.into();
        let after_a_poll = NSDate::dateWithTimeIntervalSinceNow(2.2);
        NSRunLoop::mainRunLoop().runUntilDate(&after_a_poll);
        app.shows(name)
    };
    app.hub.show(false);
    assert!(rename_and_wait("Open"));
    app.hub.window().close();
    settle();
    assert!(!rename_and_wait("Closed"));
}

fn nothing_outlives_the_hub() {
    let host = Arc::new(FakeHost::new(FakeData {
        tab: ShareTab::Direct,
        ..with_peers()
    }));
    let window = autoreleasepool(|_| {
        let hub = Hub::new(mtm(), host.clone());
        hub.show(true);
        settle();
        press(&content(hub.window()), "Direct Network Port :7444");
        press(&content(hub.window()), "Wi-Fi · 192.168.1.10");
        screen::take_shown();
        Weak::from_retained(&hub.window().retain())
    });
    autoreleasepool(|_| settle());
    assert!(window.load().is_none(), "the window is gone");
    assert_eq!(
        Arc::strong_count(&host),
        1,
        "and so is everything that knew the host"
    );
}

// --- Accessibility and language ---

fn controls_speak_and_take_keys() {
    let app = App::new(FakeData {
        tab: ShareTab::Direct,
        ..with_peers()
    });
    for (label, control) in controls(&app.root()) {
        assert!(!label.is_empty(), "{control:?} has no label");
        assert!(control.isAccessibilityElement() && control.acceptsFirstResponder());
        assert!(control.canBecomeKeyView());
    }
    let role = |label| {
        control(&app.root(), label)
            .accessibilityRole()
            .expect("role")
            .to_string()
    };
    assert_eq!(role("Tailscale"), "AXRadioButton");
    assert_eq!(role("Wi-Fi · 192.168.1.10"), "AXPopUpButton");
    assert_eq!(role("Connect"), "AXButton");

    let none = NSEventModifierFlags::empty();
    for text in [" ", "\r", "\u{3}"] {
        control(&app.root(), "Connect").keyDown(&key(text, none, 0));
        assert_eq!(app.calls(), ["open studio"], "{text:?}");
    }
    app.hub.set_connecting_peers(vec!["studio".into()]);
    let connect = control(&app.root(), "Connect");
    assert!(!connect.isEnabled() && !connect.acceptsFirstResponder());
    assert!(!connect.accessibilityPerformPress());
    assert!(app.calls().is_empty());
}

fn language_changes_show_at_once() {
    let app = App::new(with_peers());
    for code in ["ja", "zh-Hans", "de", "en"] {
        lang::set_override(Some(code));
        app.hub.rerender();
        for key in [
            "share.title",
            "devices.title",
            "share.copyLink",
            "devices.connect",
            "devices.wake",
        ] {
            assert!(app.shows(&t(key, &[])), "{code} {key}");
        }
        assert!(
            controls(&app.root())
                .iter()
                .any(|(label, _)| *label == t("devices.wake", &[]))
        );
    }
}
