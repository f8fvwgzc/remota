//! The custom views the window is made of.

use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;

use objc2::rc::{Allocated, Retained, Weak};
use objc2::runtime::AnyObject;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
};
use objc2_app_kit::*;
use objc2_core_foundation::{CGFloat, CGPoint};
use objc2_foundation::{
    NSArray, NSCopying, NSDictionary, NSNumber, NSObject, NSObjectProtocol, NSPoint, NSRect,
    NSSize, NSString,
};
use objc2_quartz_core::{CAGradientLayer, CATransaction};

use crate::theme::{self, REQUIRED, Weight, ink, white, with_appearance_of};

// --- ThemedView ---

/// What a [`ThemedView`] paints, in colours that follow light and dark mode.
#[derive(Clone, Default)]
pub(crate) enum Style {
    #[default]
    None,
    WindowBackground,
    /// `light` and `dark` are the opacity in each mode.
    Fill {
        color: Retained<NSColor>,
        light: CGFloat,
        dark: CGFloat,
    },
    Card {
        has_shadow: bool,
    },
    WarningBanner,
}

impl Style {
    pub fn fill(color: Retained<NSColor>) -> Self {
        Self::tint(color, 1.0)
    }

    pub fn tint(color: Retained<NSColor>, alpha: CGFloat) -> Self {
        Self::Fill {
            color,
            light: alpha,
            dark: alpha,
        }
    }
}

type ThemedHook = Rc<dyn Fn(&ThemedView, bool)>;

#[derive(Default)]
pub(crate) struct ThemedIvars {
    is_flipped: bool,
    is_pill: bool,
    style: RefCell<Style>,
    on_appearance: RefCell<Option<ThemedHook>>,
    on_refresh_shortcut: RefCell<Option<Rc<dyn Fn()>>>,
}

define_class!(
    /// A layer-backed view that repaints itself when the appearance changes.
    // SAFETY: NSView has no subclassing requirements, and ThemedView does not implement Drop.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ThemedIvars]
    pub(crate) struct ThemedView;

    unsafe impl NSObjectProtocol for ThemedView {}

    impl ThemedView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            self.ivars().is_flipped
        }

        #[unsafe(method(layout))]
        fn layout_pass(&self) {
            // SAFETY: calls the overridden method.
            let () = unsafe { msg_send![super(self), layout] };
            if self.ivars().is_pill && let Some(layer) = self.layer() {
                layer.setCornerRadius(self.bounds().size.height / 2.0);
            }
        }

        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            let refresh = self.ivars().on_refresh_shortcut.borrow().clone();
            if let Some(refresh) = refresh.filter(|_| is_command_r(event)) {
                refresh();
                true
            } else {
                // SAFETY: calls the overridden method with its own argument.
                unsafe { msg_send![super(self), performKeyEquivalent: event] }
            }
        }

        #[unsafe(method(viewDidChangeEffectiveAppearance))]
        fn view_did_change_effective_appearance(&self) {
            // SAFETY: calls the overridden method.
            let () = unsafe { msg_send![super(self), viewDidChangeEffectiveAppearance] };
            self.refresh_appearance();
        }
    }
);

fn is_command_r(event: &NSEvent) -> bool {
    let modifiers = event.modifierFlags() & NSEventModifierFlags::DeviceIndependentFlagsMask;
    modifiers == NSEventModifierFlags::Command
        && event
            .charactersIgnoringModifiers()
            .is_some_and(|key| key.to_string().to_lowercase() == "r")
}

impl ThemedView {
    pub fn new(mtm: MainThreadMarker, style: Style) -> Retained<Self> {
        Self::with(
            mtm,
            NSRect::ZERO,
            ThemedIvars {
                style: style.into(),
                ..ThemedIvars::default()
            },
        )
    }

    /// Rounded at both ends, whatever its height.
    pub fn pill(mtm: MainThreadMarker) -> Retained<Self> {
        Self::with(
            mtm,
            NSRect::ZERO,
            ThemedIvars {
                is_pill: true,
                ..ThemedIvars::default()
            },
        )
    }

    /// Lays out from the top down.
    pub fn flipped(mtm: MainThreadMarker) -> Retained<Self> {
        Self::with(
            mtm,
            NSRect::ZERO,
            ThemedIvars {
                is_flipped: true,
                ..ThemedIvars::default()
            },
        )
    }

    /// The window's content view, which calls `on_refresh` for Command-R.
    pub fn root(mtm: MainThreadMarker, on_refresh: impl Fn() + 'static) -> Retained<Self> {
        let size = NSSize::new(theme::WINDOW_WIDTH, theme::INITIAL_HEIGHT);
        let ivars = ThemedIvars {
            style: Style::WindowBackground.into(),
            on_refresh_shortcut: RefCell::new(Some(Rc::new(on_refresh))),
            ..ThemedIvars::default()
        };
        let view = Self::with(mtm, NSRect::new(NSPoint::ZERO, size), ivars);
        view.setTranslatesAutoresizingMaskIntoConstraints(true);
        view
    }

    fn with(mtm: MainThreadMarker, frame: NSRect, ivars: ThemedIvars) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: `initWithFrame:` is NSView's designated initialiser.
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        view.setWantsLayer(true);
        view.setTranslatesAutoresizingMaskIntoConstraints(false);
        view.refresh_appearance();
        view
    }

    pub fn set_style(&self, style: Style) {
        self.ivars().style.replace(style);
        self.refresh_appearance();
    }

    /// Calls `hook` now and after every appearance change, with whether it is dark.
    pub fn on_appearance(&self, hook: impl Fn(&Self, bool) + 'static) {
        self.ivars().on_appearance.replace(Some(Rc::new(hook)));
        self.refresh_appearance();
    }

    fn refresh_appearance(&self) {
        let style = self.ivars().style.borrow().clone();
        let hook = self.ivars().on_appearance.borrow().clone();
        if matches!(style, Style::None) && hook.is_none() {
            return;
        }
        with_appearance_of(self, |dark| {
            self.paint(&style, dark);
            if let Some(hook) = &hook {
                hook(self, dark);
            }
        });
    }

    fn paint(&self, style: &Style, dark: bool) {
        let Some(layer) = self.layer() else { return };
        match style {
            Style::None => {}
            Style::WindowBackground => {
                let color = if dark {
                    NSColor::windowBackgroundColor()
                } else {
                    theme::light_window_background()
                };
                layer.setBackgroundColor(Some(&color.CGColor()));
            }
            Style::Fill {
                color,
                light,
                dark: dark_alpha,
            } => {
                let alpha = if dark { *dark_alpha } else { *light };
                let color = if alpha < 1.0 {
                    color.colorWithAlphaComponent(alpha)
                } else {
                    color.clone()
                };
                layer.setBackgroundColor(Some(&color.CGColor()));
            }
            Style::Card { has_shadow } => {
                let (background, border) = if dark {
                    (white(0.055), white(0.11))
                } else {
                    (NSColor::controlBackgroundColor(), ink(0.07))
                };
                layer.setBackgroundColor(Some(&background.CGColor()));
                layer.setBorderColor(Some(&border.CGColor()));
                if *has_shadow {
                    let shadow = theme::black(if dark { 0.28 } else { 0.04 });
                    layer.setShadowColor(Some(&shadow.CGColor()));
                }
            }
            Style::WarningBanner => {
                let orange = NSColor::systemOrangeColor();
                let background = orange.colorWithAlphaComponent(if dark { 0.10 } else { 0.065 });
                layer.setBackgroundColor(Some(&background.CGColor()));
                layer.setBorderColor(Some(&orange.colorWithAlphaComponent(0.22).CGColor()));
                layer.setShadowOpacity(0.0);
            }
        }
    }
}

// --- Indicator ---

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Indicator {
    SignalBars {
        lit: usize,
        relayed: bool,
    },
    /// 0 to 1.
    ProgressRing(f64),
}

define_class!(
    /// Draws signal bars or a progress ring.
    // SAFETY: NSView has no subclassing requirements, and IndicatorView does not implement Drop.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Cell<Indicator>]
    pub(crate) struct IndicatorView;

    unsafe impl NSObjectProtocol for IndicatorView {}

    impl IndicatorView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            match self.ivars().get() {
                Indicator::SignalBars { lit, relayed } => draw_signal_bars(lit, relayed),
                Indicator::ProgressRing(progress) => draw_progress_ring(self.bounds(), progress),
            }
        }

        #[unsafe(method(viewDidChangeEffectiveAppearance))]
        fn view_did_change_effective_appearance(&self) {
            // SAFETY: calls the overridden method.
            let () = unsafe { msg_send![super(self), viewDidChangeEffectiveAppearance] };
            self.setNeedsDisplay(true);
        }
    }
);

fn draw_signal_bars(lit: usize, relayed: bool) {
    let on = if relayed {
        NSColor::systemOrangeColor()
    } else {
        NSColor::systemGreenColor()
    };
    let off = ink(0.18);
    for index in 0..3 {
        let origin = NSPoint::new(index as CGFloat * 4.0, 0.0);
        let bar = NSRect::new(origin, NSSize::new(2.5, 4.0 + index as CGFloat * 3.0));
        if index < lit { &on } else { &off }.setFill();
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bar, 1.0, 1.0).fill();
    }
}

fn draw_progress_ring(bounds: NSRect, progress: f64) {
    let center = bounds.mid();
    let ring = |from: CGFloat, to: CGFloat, clockwise: bool, color: &NSColor| {
        let path = NSBezierPath::new();
        path.appendBezierPathWithArcWithCenter_radius_startAngle_endAngle_clockwise(
            center, 6.5, from, to, clockwise,
        );
        path.setLineWidth(2.0);
        path.setLineCapStyle(NSLineCapStyle::Round);
        color.setStroke();
        path.stroke();
    };
    ring(0.0, 360.0, false, &ink(0.14));
    // A sliver shows even at 0, so the ring reads as progress.
    let sweep = progress.clamp(0.04, 1.0) * 360.0;
    ring(90.0, 90.0 - sweep, true, &NSColor::controlAccentColor());
}

impl IndicatorView {
    pub fn new(mtm: MainThreadMarker, size: NSSize, indicator: Indicator) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Cell::new(indicator));
        // SAFETY: `initWithFrame:` is NSView's designated initialiser.
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        view.setTranslatesAutoresizingMaskIntoConstraints(false);
        theme::pin_size(&view, size.width, size.height);
        view
    }

    pub fn set(&self, indicator: Indicator) {
        self.ivars().set(indicator);
        self.setNeedsDisplay(true);
    }
}

// --- IconBadge ---

#[derive(Clone, Copy)]
pub(crate) enum Tone {
    Accent,
    Muted,
    Warning,
    WarningStrong,
    Success,
}

/// A symbol centred in a tinted rounded square.
pub(crate) struct IconBadge {
    pub view: Retained<ThemedView>,
    image: Retained<NSImageView>,
    symbol_size: CGFloat,
    symbol_weight: Weight,
}

impl IconBadge {
    pub fn new(
        mtm: MainThreadMarker,
        size: CGFloat,
        radius: CGFloat,
        symbol_size: CGFloat,
        symbol_weight: Weight,
    ) -> Self {
        let view = ThemedView::new(mtm, Style::None);
        theme::round(&view, radius);
        theme::pin_size(&view, size, size);
        let image = theme::image_view(mtm);
        image.setImageScaling(NSImageScaling::ScaleProportionallyDown);
        view.addSubview(&image);
        theme::pin_center(&image, &view);
        Self {
            view,
            image,
            symbol_size,
            symbol_weight,
        }
    }

    pub fn set(&self, symbol: &str, tone: Tone) {
        let (color, light, dark) = match tone {
            Tone::Accent => (NSColor::controlAccentColor(), 0.12, 0.12),
            Tone::Muted => (NSColor::secondaryLabelColor(), 0.10, 0.10),
            Tone::Warning => (NSColor::systemOrangeColor(), 0.11, 0.18),
            Tone::WarningStrong => (NSColor::systemOrangeColor(), 0.14, 0.22),
            Tone::Success => (NSColor::systemGreenColor(), 0.11, 0.18),
        };
        self.image
            .setImage(theme::symbol(symbol, self.symbol_size, self.symbol_weight).as_deref());
        self.image.setContentTintColor(Some(&color));
        self.view.set_style(Style::Fill { color, light, dark });
    }
}

// --- ActionControl ---

/// How a control introduces itself to VoiceOver.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum Role {
    #[default]
    Button,
    /// Holds whether it is the selected one.
    Radio(bool),
    PopUp,
}

pub(crate) struct HoverFill {
    pub color: Retained<NSColor>,
    pub rest: CGFloat,
    pub hover: CGFloat,
}

/// Receives the control, whether it is dark, and whether the pointer is over it.
type ControlHook = Rc<dyn Fn(&ActionControl, bool, bool)>;

pub(crate) struct ActionIvars {
    on_click: RefCell<Option<Rc<dyn Fn()>>>,
    role: Cell<Role>,
    spoken_label: RefCell<Option<String>>,
    focus_radius: Cell<CGFloat>,
    is_pill: Cell<bool>,
    pointing_hand: Cell<bool>,
    tracks_hover: Cell<bool>,
    hovering: Cell<bool>,
    hover_area: RefCell<Option<Retained<NSTrackingArea>>>,
    hover_fill: RefCell<Option<Rc<HoverFill>>>,
    hover_label: RefCell<Weak<NSTextField>>,
    on_appearance: RefCell<Option<ControlHook>>,
}

define_class!(
    /// A clickable view that works like a button for the keyboard and VoiceOver too.
    // SAFETY: NSControl has no subclassing requirements, and ActionControl does not implement Drop.
    #[unsafe(super(NSControl, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ActionIvars]
    pub(crate) struct ActionControl;

    unsafe impl NSObjectProtocol for ActionControl {}

    impl ActionControl {
        #[unsafe(method_id(initWithFrame:))]
        fn init_with_frame(this: Allocated<Self>, frame: NSRect) -> Option<Retained<Self>> {
            let this = this.set_ivars(ActionIvars {
                on_click: RefCell::default(),
                role: Cell::default(),
                spoken_label: RefCell::default(),
                focus_radius: Cell::new(8.0),
                is_pill: Cell::default(),
                pointing_hand: Cell::default(),
                tracks_hover: Cell::default(),
                hovering: Cell::default(),
                hover_area: RefCell::default(),
                hover_fill: RefCell::default(),
                hover_label: RefCell::default(),
                on_appearance: RefCell::default(),
            });
            // SAFETY: calls the overridden initialiser.
            unsafe { msg_send![super(this), initWithFrame: frame] }
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            self.isEnabled()
        }

        #[unsafe(method(canBecomeKeyView))]
        fn can_become_key_view(&self) -> bool {
            self.isEnabled() && !self.isHiddenOrHasHiddenAncestor()
        }

        #[unsafe(method(focusRingMaskBounds))]
        fn focus_ring_mask_bounds(&self) -> NSRect {
            self.bounds()
        }

        #[unsafe(method(drawFocusRingMask))]
        fn draw_focus_ring_mask(&self) {
            let (bounds, radius) = (self.bounds(), self.ivars().focus_radius.get());
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bounds, radius, radius).fill();
        }

        #[unsafe(method(layout))]
        fn layout_pass(&self) {
            // SAFETY: calls the overridden method.
            let () = unsafe { msg_send![super(self), layout] };
            if self.ivars().is_pill.get() {
                let radius = self.bounds().size.height / 2.0;
                if let Some(layer) = self.layer() {
                    layer.setCornerRadius(radius);
                }
                self.ivars().focus_radius.set(radius);
            }
        }

        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            if self.ivars().pointing_hand.get() {
                self.addCursorRect_cursor(self.bounds(), &NSCursor::pointingHandCursor());
            }
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            // SAFETY: calls the overridden method.
            let () = unsafe { msg_send![super(self), updateTrackingAreas] };
            if !self.ivars().tracks_hover.get() {
                return;
            }
            if let Some(old) = self.ivars().hover_area.take() {
                self.removeTrackingArea(&old);
            }
            let options = NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveInKeyWindow
                | NSTrackingAreaOptions::InVisibleRect;
            // SAFETY: the owner implements `mouseEntered:` and `mouseExited:`, and it owns the area.
            let area = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    self.bounds(),
                    options,
                    Some(self),
                    None,
                )
            };
            self.addTrackingArea(&area);
            self.ivars().hover_area.replace(Some(area));
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            self.set_hovering(true);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.set_hovering(false);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            self.click();
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let key = event.charactersIgnoringModifiers().map(|key| key.to_string());
            // Space, Return and Enter.
            if self.isEnabled() && matches!(key.as_deref(), Some(" " | "\r" | "\u{3}")) {
                return self.click();
            }
            // SAFETY: calls the overridden method with its own argument.
            unsafe { msg_send![super(self), keyDown: event] }
        }

        #[unsafe(method(viewDidChangeEffectiveAppearance))]
        fn view_did_change_effective_appearance(&self) {
            // SAFETY: calls the overridden method.
            let () = unsafe { msg_send![super(self), viewDidChangeEffectiveAppearance] };
            self.refresh_appearance();
        }

        /// A message rather than a plain function, so that `ModernButton` can override it.
        #[unsafe(method(remotaRefreshAppearance))]
        fn repaint(&self) {
            let ivars = self.ivars();
            let hovering = ivars.hovering.get();
            if let Some(label) = ivars.hover_label.borrow().load() {
                let color =
                    if hovering { NSColor::labelColor() } else { NSColor::secondaryLabelColor() };
                label.setTextColor(Some(&color));
            }
            let fill = ivars.hover_fill.borrow().clone();
            let hook = ivars.on_appearance.borrow().clone();
            if fill.is_none() && hook.is_none() {
                return;
            }
            with_appearance_of(self, |dark| {
                if let (Some(fill), Some(layer)) = (&fill, self.layer()) {
                    let alpha = if hovering { fill.hover } else { fill.rest };
                    let color = fill.color.colorWithAlphaComponent(alpha);
                    layer.setBackgroundColor(Some(&color.CGColor()));
                }
                if let Some(hook) = &hook {
                    hook(self, dark, hovering);
                }
            });
        }

        #[unsafe(method(isAccessibilityElement))]
        fn is_accessibility_element(&self) -> bool {
            true
        }

        #[unsafe(method_id(accessibilityRole))]
        fn accessibility_role(&self) -> Option<Retained<NSString>> {
            // SAFETY: these statics are constants in AppKit.
            let role = unsafe {
                match self.ivars().role.get() {
                    Role::Button => NSAccessibilityButtonRole,
                    Role::Radio(_) => NSAccessibilityRadioButtonRole,
                    Role::PopUp => NSAccessibilityPopUpButtonRole,
                }
            };
            Some(role.copy())
        }

        #[unsafe(method_id(accessibilityLabel))]
        fn accessibility_label(&self) -> Option<Retained<NSString>> {
            self.spoken_label().or_else(|| self.toolTip().filter(|tip| !tip.is_empty()))
        }

        #[unsafe(method_id(accessibilityValue))]
        fn accessibility_value(&self) -> Option<Retained<AnyObject>> {
            match self.ivars().role.get() {
                Role::Radio(selected) => Some(NSNumber::new_isize(selected.into()).into()),
                Role::Button | Role::PopUp => None,
            }
        }

        #[unsafe(method(accessibilityPerformPress))]
        fn accessibility_perform_press(&self) -> bool {
            let enabled = self.isEnabled();
            self.click();
            enabled
        }
    }
);

impl ActionControl {
    /// A control with a layer, ready for Auto Layout.
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: `initWithFrame:` is overridden above and sets the ivars.
        let control: Retained<Self> =
            unsafe { msg_send![Self::alloc(mtm), initWithFrame: NSRect::ZERO] };
        control.setWantsLayer(true);
        control.setTranslatesAutoresizingMaskIntoConstraints(false);
        control
    }

    pub fn on_click(&self, action: impl Fn() + 'static) {
        self.ivars().on_click.replace(Some(Rc::new(action)));
    }

    /// Does what a click does, unless the control is disabled.
    fn click(&self) {
        if !self.isEnabled() {
            return;
        }
        let action = self.ivars().on_click.borrow().clone();
        if let Some(action) = action {
            action();
        }
    }

    pub fn set_role(&self, role: Role) {
        self.ivars().role.set(role);
    }

    pub fn is_selected(&self) -> bool {
        self.ivars().role.get() == Role::Radio(true)
    }

    pub fn set_spoken_label(&self, label: &str) {
        self.ivars().spoken_label.replace(Some(label.to_owned()));
    }

    fn spoken_label(&self) -> Option<Retained<NSString>> {
        let label = self.ivars().spoken_label.borrow();
        label
            .as_deref()
            .filter(|label| !label.is_empty())
            .map(NSString::from_str)
    }

    pub fn set_focus_radius(&self, radius: CGFloat) {
        self.ivars().focus_radius.set(radius);
    }

    /// Rounded at both ends, whatever its height.
    pub fn make_pill(&self) {
        self.ivars().is_pill.set(true);
    }

    pub fn set_pointing_hand(&self, on: bool) {
        self.ivars().pointing_hand.set(on);
    }

    pub fn track_hover(&self) {
        self.ivars().tracks_hover.set(true);
    }

    pub fn set_hover_fill(&self, fill: HoverFill) {
        self.ivars().hover_fill.replace(Some(Rc::new(fill)));
        self.refresh_appearance();
    }

    /// Darkens this label while the pointer is over the control.
    pub fn set_hover_label(&self, label: &Retained<NSTextField>) {
        self.ivars().hover_label.replace(Weak::from_retained(label));
    }

    pub fn on_appearance(&self, hook: impl Fn(&Self, bool, bool) + 'static) {
        self.ivars().on_appearance.replace(Some(Rc::new(hook)));
        self.refresh_appearance();
    }

    fn set_hovering(&self, hovering: bool) {
        if self.ivars().tracks_hover.get() && self.ivars().hovering.replace(hovering) != hovering {
            self.refresh_appearance();
        }
    }

    pub fn refresh_appearance(&self) {
        // SAFETY: defined above without arguments or a result.
        unsafe { msg_send![self, remotaRefreshAppearance] }
    }
}

// --- ModernButton ---

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Variant {
    Primary,
    Success,
    Secondary,
    /// Secondary colours, just wide enough for a symbol.
    Icon,
}

pub(crate) struct ButtonIvars {
    variant: Cell<Variant>,
    is_compact: bool,
    is_loading: Cell<bool>,
    pressed: Cell<bool>,
    parts: OnceCell<ButtonParts>,
}

struct ButtonParts {
    gradient: Retained<CAGradientLayer>,
    content: Retained<NSStackView>,
    icon: Retained<NSImageView>,
    title: Retained<NSTextField>,
    spinner: Retained<NSProgressIndicator>,
    min_width: Retained<NSLayoutConstraint>,
}

define_class!(
    /// The window's push button: gradient or outline, optional symbol, and a spinner while busy.
    // SAFETY: ActionControl has no subclassing requirements beyond `initWithFrame:`, and
    // ModernButton does not implement Drop.
    #[unsafe(super(ActionControl, NSControl, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ButtonIvars]
    pub(crate) struct ModernButton;

    unsafe impl NSObjectProtocol for ModernButton {}

    impl ModernButton {
        #[unsafe(method(setEnabled:))]
        fn set_enabled(&self, enabled: bool) {
            // SAFETY: calls the overridden method with its own argument.
            let () = unsafe { msg_send![super(self), setEnabled: enabled] };
            self.update_visuals();
        }

        #[unsafe(method(layout))]
        fn layout_pass(&self) {
            // SAFETY: calls the overridden method.
            let () = unsafe { msg_send![super(self), layout] };
            if let Some(parts) = self.ivars().parts.get() {
                without_animation(|| parts.gradient.setFrame(self.bounds()));
            }
        }

        #[unsafe(method_id(accessibilityLabel))]
        fn accessibility_label(&self) -> Option<Retained<NSString>> {
            let title = || self.ivars().parts.get().map(|parts| parts.title.stringValue());
            self.spoken_label()
                .or_else(|| title().filter(|title| !title.is_empty()))
                .or_else(|| self.toolTip())
        }

        /// Follows the mouse until it is released, and clicks only if that happens inside.
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            if !self.isEnabled() {
                return;
            }
            // The click may take this button off the window.
            let this = self.retain();
            this.set_pressed(true);
            let Some(window) = this.window() else { return };
            let events = NSEventMask::LeftMouseDragged | NSEventMask::LeftMouseUp;
            while let Some(event) = window.nextEventMatchingMask(events) {
                let point = this.convertPoint_fromView(event.locationInWindow(), None);
                let inside = this.mouse_inRect(point, this.bounds());
                let released = event.r#type() == NSEventType::LeftMouseUp;
                this.set_pressed(inside && !released);
                if released {
                    if inside {
                        this.click();
                    }
                    break;
                }
            }
        }

        #[unsafe(method(remotaRefreshAppearance))]
        fn repaint(&self) {
            if !ActionControl::ivars(self).hovering.get() {
                self.ivars().pressed.set(false);
            }
            self.update_visuals();
        }
    }
);

/// Layers animate changes by default, which would lag behind the views around them.
fn without_animation(change: impl FnOnce()) {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    change();
    CATransaction::commit();
}

impl ModernButton {
    pub fn compact(mtm: MainThreadMarker, variant: Variant) -> Retained<Self> {
        Self::build(mtm, variant, true)
    }

    pub fn large(mtm: MainThreadMarker, variant: Variant) -> Retained<Self> {
        Self::build(mtm, variant, false)
    }

    fn build(mtm: MainThreadMarker, variant: Variant, is_compact: bool) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ButtonIvars {
            variant: Cell::new(variant),
            is_compact,
            is_loading: Cell::default(),
            pressed: Cell::default(),
            parts: OnceCell::new(),
        });
        // SAFETY: `ActionControl` overrides `initWithFrame:` and sets its own ivars there.
        let button: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        button.setWantsLayer(true);
        button.setTranslatesAutoresizingMaskIntoConstraints(false);
        button.track_hover();

        let radius = if is_compact { 8.0 } else { 9.0 };
        button.set_focus_radius(radius);
        theme::round(&button, radius);
        let gradient = CAGradientLayer::new();
        theme::round_layer(&gradient, radius);
        gradient.setStartPoint(CGPoint::new(0.5, 1.0));
        gradient.setEndPoint(CGPoint::new(0.5, 0.0));
        if let Some(layer) = button.layer() {
            layer.setBorderWidth(1.0);
            layer.setMasksToBounds(false);
            layer.insertSublayer_atIndex(&gradient, 0);
        }

        let icon = theme::image_view(mtm);
        icon.setImageScaling(NSImageScaling::ScaleProportionallyDown);
        theme::hug(&icon, REQUIRED);
        let title = theme::label(mtm, &button.title_font(), &NSColor::whiteColor());
        theme::fix_width_to_content(&title);
        let content = theme::row(mtm, &[&icon, &title], 6.0);
        content
            .setHuggingPriority_forOrientation(REQUIRED, NSLayoutConstraintOrientation::Horizontal);
        button.addSubview(&content);
        let spinner = theme::spinner(mtm, NSControlSize::Mini);
        spinner.setHidden(true);
        button.addSubview(&spinner);

        let min_width = button.widthAnchor().constraintGreaterThanOrEqualToConstant(
            if variant == Variant::Icon { 36.0 } else { 0.0 },
        );
        button.constrain(&content, &spinner, &min_width);
        theme::fix_width_to_content(&button);

        let parts = ButtonParts {
            gradient,
            content,
            icon,
            title,
            spinner,
            min_width,
        };
        let _ = button.ivars().parts.set(parts);
        button.set("", None);
        button
    }

    fn constrain(
        &self,
        content: &NSView,
        spinner: &NSView,
        min_width: &Retained<NSLayoutConstraint>,
    ) {
        let padding = self.padding();
        // The button is as wide as its content unless something stronger makes it wider.
        let hugging = [
            content
                .leadingAnchor()
                .constraintEqualToAnchor_constant(&self.leadingAnchor(), padding),
            content
                .trailingAnchor()
                .constraintEqualToAnchor_constant(&self.trailingAnchor(), -padding),
        ];
        for edge in &hugging {
            edge.setPriority(999.0);
        }
        theme::activate(hugging);
        theme::activate([
            content
                .leadingAnchor()
                .constraintGreaterThanOrEqualToAnchor_constant(&self.leadingAnchor(), padding),
            content
                .trailingAnchor()
                .constraintLessThanOrEqualToAnchor_constant(&self.trailingAnchor(), -padding),
            min_width.clone(),
        ]);
        theme::pin_height(self, if self.ivars().is_compact { 28.0 } else { 34.0 });
        theme::pin_center(content, self);
        theme::pin_center(spinner, self);
    }

    fn padding(&self) -> CGFloat {
        match (self.ivars().variant.get(), self.ivars().is_compact) {
            (Variant::Icon, _) => 0.0,
            (_, true) => 11.0,
            (_, false) => 14.0,
        }
    }

    fn font_size(&self) -> CGFloat {
        if self.ivars().is_compact { 12.5 } else { 13.0 }
    }

    fn title_font(&self) -> Retained<NSFont> {
        theme::font(self.font_size(), Weight::Semibold)
    }

    /// Makes the button wide enough for any of `titles` with any of `symbols`, so that it does not
    /// change size when its text does. Returns that width.
    pub fn reserve_width(&self, titles: &[String], symbols: &[&str], at_least: CGFloat) -> CGFloat {
        // SAFETY: the static is a constant, and a font is what the attribute expects.
        let attributes = unsafe {
            NSDictionary::from_slices(&[NSFontAttributeName], &[self.title_font().as_ref()])
        };
        let text_width = |title: &String| {
            // SAFETY: the attributes are valid, see above.
            unsafe { NSString::from_str(title).sizeWithAttributes(Some(&attributes)) }
                .width
                .ceil()
        };
        let symbol_width = |name: &&str| {
            let symbol = theme::symbol(name, self.font_size(), Weight::Semibold);
            symbol.map_or(0.0, |symbol| symbol.size().width.ceil() + 6.0)
        };
        let text = titles.iter().map(text_width).fold(0.0, CGFloat::max);
        let symbol = symbols.iter().map(symbol_width).fold(0.0, CGFloat::max);
        let width = at_least.max(text + symbol + self.padding() * 2.0 + 2.0);
        if let Some(parts) = self.ivars().parts.get() {
            parts.min_width.setConstant(width);
        }
        width
    }

    pub fn set(&self, title: &str, symbol: Option<&str>) {
        let Some(parts) = self.ivars().parts.get() else {
            return;
        };
        theme::set_text(&parts.title, title);
        parts.title.setHidden(title.is_empty());
        if let Some(symbol) = symbol {
            let image = theme::symbol(symbol, self.font_size(), Weight::Semibold);
            parts.icon.setImage(image.as_deref());
        }
        parts.icon.setHidden(symbol.is_none());
        self.update_visuals();
    }

    pub fn set_variant(&self, variant: Variant) {
        if self.ivars().variant.replace(variant) != variant {
            self.update_visuals();
        }
    }

    /// Shows a spinner instead of the title.
    pub fn set_loading(&self, loading: bool) {
        if self.ivars().is_loading.replace(loading) == loading {
            return;
        }
        let Some(parts) = self.ivars().parts.get() else {
            return;
        };
        parts.content.setHidden(loading);
        parts.spinner.setHidden(!loading);
        theme::spin(&parts.spinner, loading);
        self.update_visuals();
    }

    fn set_pressed(&self, pressed: bool) {
        if self.ivars().pressed.replace(pressed) != pressed {
            self.update_visuals();
        }
    }

    fn update_visuals(&self) {
        // AppKit enables the control before the parts exist.
        let Some(parts) = self.ivars().parts.get() else {
            return;
        };
        with_appearance_of(self, |dark| without_animation(|| self.paint(parts, dark)));
    }

    fn paint(&self, parts: &ButtonParts, dark: bool) {
        let Some(layer) = self.layer() else { return };
        let variant = self.ivars().variant.get();
        let filled = matches!(variant, Variant::Primary | Variant::Success);
        let hovering = ActionControl::ivars(self).hovering.get();
        let pressed = self.ivars().pressed.get();
        let pick = |down: CGFloat, over: CGFloat, rest: CGFloat| match (pressed, hovering) {
            (true, _) => down,
            (_, true) => over,
            _ => rest,
        };

        let text = if filled {
            NSColor::whiteColor()
        } else {
            NSColor::labelColor()
        };
        parts.title.setTextColor(Some(&text));
        parts.icon.setContentTintColor(Some(&text));
        parts.gradient.setHidden(!filled || !self.isEnabled());
        self.setAlphaValue(if filled || self.isEnabled() {
            1.0
        } else {
            0.45
        });

        if filled && !self.isEnabled() {
            let muted = if dark { white(0.28) } else { ink(0.22) };
            layer.setBackgroundColor(Some(&muted.CGColor()));
            layer.setBorderColor(Some(&white(0.14).CGColor()));
            layer.setShadowOpacity(0.0);
            return;
        }
        if filled {
            let success = variant == Variant::Success;
            let tint = if success {
                theme::success_green()
            } else {
                NSColor::controlAccentColor()
            };
            let shade = |alpha| tint.colorWithAlphaComponent(alpha).CGColor();
            let (top, bottom) = (shade(pick(0.85, 0.96, 1.0)), shade(pick(0.78, 0.86, 0.90)));
            let colors = NSArray::<AnyObject>::from_slice(&[(*top).as_ref(), (*bottom).as_ref()]);
            // SAFETY: the array holds `CGColor`s, as the layer requires.
            unsafe { parts.gradient.setColors(Some(&colors)) };
            layer.setBackgroundColor(Some(&NSColor::clearColor().CGColor()));
            layer.setBorderColor(Some(&white(0.18).CGColor()));
            layer.setShadowColor(Some(&shade(if hovering { 0.28 } else { 0.18 })));
            layer.setShadowRadius(if self.ivars().is_compact { 4.0 } else { 6.0 });
        } else {
            let (background, border) = if dark {
                (
                    white(pick(0.14, 0.11, 0.08)),
                    white(if hovering { 0.22 } else { 0.14 }),
                )
            } else {
                let shade = pick(0.09, 0.05, 0.0);
                let base = NSColor::controlBackgroundColor();
                let background = if shade > 0.0 {
                    theme::shaded(&base, shade)
                } else {
                    base
                };
                (background, ink(if hovering { 0.16 } else { 0.10 }))
            };
            layer.setBackgroundColor(Some(&background.CGColor()));
            layer.setBorderColor(Some(&border.CGColor()));
            layer.setShadowColor(Some(&theme::black(0.04).CGColor()));
            layer.setShadowRadius(2.0);
        }
        layer.setShadowOffset(NSSize::new(0.0, -1.0));
        layer.setShadowOpacity(1.0);
    }
}
