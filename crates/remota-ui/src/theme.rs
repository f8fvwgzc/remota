//! Metrics, colours, fonts and the Auto Layout shorthand shared by the whole window.

use std::cell::RefCell;

use block2::StackBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::*;
use objc2_core_foundation::CGFloat;
use objc2_foundation::{NSArray, NSEdgeInsets, NSObject, NSObjectProtocol, NSSize, NSString};
use objc2_quartz_core::{CALayer, kCACornerCurveContinuous};

use crate::controls::{Style, ThemedView};

pub(crate) const WINDOW_WIDTH: CGFloat = 500.0;
pub(crate) const INITIAL_HEIGHT: CGFloat = 420.0;
pub(crate) const MIN_HEIGHT: CGFloat = 400.0;
/// The tallest the window grows by itself; the user may drag it up to `MAX_MANUAL_HEIGHT`.
pub(crate) const MAX_AUTO_HEIGHT: CGFloat = 620.0;
pub(crate) const MAX_MANUAL_HEIGHT: CGFloat = 680.0;
pub(crate) const TITLEBAR_HEIGHT: CGFloat = 44.0;

const HORIZONTAL: NSLayoutConstraintOrientation = NSLayoutConstraintOrientation::Horizontal;
pub(crate) const REQUIRED: NSLayoutPriority = 1000.0;
pub(crate) const HIGH: NSLayoutPriority = 750.0;
pub(crate) const LOW: NSLayoutPriority = 250.0;
/// Gives way to everything else.
pub(crate) const LOWEST: NSLayoutPriority = 1.0;

// --- Colours ---

pub(crate) fn success_green() -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.66, 0.33, 1.0)
}

pub(crate) fn light_window_background() -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(250.0 / 255.0, 250.0 / 255.0, 252.0 / 255.0, 1.0)
}

pub(crate) fn white(alpha: CGFloat) -> Retained<NSColor> {
    NSColor::whiteColor().colorWithAlphaComponent(alpha)
}

pub(crate) fn black(alpha: CGFloat) -> Retained<NSColor> {
    NSColor::blackColor().colorWithAlphaComponent(alpha)
}

/// The text colour, which is what borders and hover tints are made of.
pub(crate) fn ink(alpha: CGFloat) -> Retained<NSColor> {
    NSColor::labelColor().colorWithAlphaComponent(alpha)
}

/// `base` darkened (or lightened, in dark mode) towards the text colour.
pub(crate) fn shaded(base: &NSColor, fraction: CGFloat) -> Retained<NSColor> {
    base.blendedColorWithFraction_ofColor(fraction, &NSColor::labelColor())
        .unwrap_or_else(|| base.colorWithAlphaComponent(1.0))
}

/// Runs `draw` with dynamic colours resolving for `view`, telling it whether that is dark mode.
pub(crate) fn with_appearance_of(view: &NSView, draw: impl Fn(bool)) {
    let appearance = view.effectiveAppearance();
    // SAFETY: these statics are constants in AppKit.
    let (dark, light) = unsafe { (NSAppearanceNameDarkAqua, NSAppearanceNameAqua) };
    let best = appearance.bestMatchFromAppearancesWithNames(&NSArray::from_slice(&[dark, light]));
    let is_dark = best.is_some_and(|name| name.isEqualToString(dark));
    appearance.performAsCurrentDrawingAppearance(&StackBlock::new(|| draw(is_dark)));
}

// --- Text and symbols ---

#[derive(Clone, Copy)]
pub(crate) enum Weight {
    Regular,
    Medium,
    Semibold,
}

impl Weight {
    fn value(self) -> NSFontWeight {
        // SAFETY: these statics are constants in AppKit.
        unsafe {
            match self {
                Self::Regular => NSFontWeightRegular,
                Self::Medium => NSFontWeightMedium,
                Self::Semibold => NSFontWeightSemibold,
            }
        }
    }
}

pub(crate) fn font(size: CGFloat, weight: Weight) -> Retained<NSFont> {
    NSFont::systemFontOfSize_weight(size, weight.value())
}

pub(crate) fn mono_font(size: CGFloat, weight: Weight) -> Retained<NSFont> {
    NSFont::monospacedSystemFontOfSize_weight(size, weight.value())
}

/// Proportional letters with digits of equal width.
pub(crate) fn digits_font(size: CGFloat, weight: Weight) -> Retained<NSFont> {
    NSFont::monospacedDigitSystemFontOfSize_weight(size, weight.value())
}

/// A one-line label that ends in "…" when it does not fit.
pub(crate) fn label(
    mtm: MainThreadMarker,
    font: &NSFont,
    color: &NSColor,
) -> Retained<NSTextField> {
    let label = plain_label(mtm, font, color);
    label.setMaximumNumberOfLines(1);
    label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    if let Some(cell) = label.cell() {
        cell.setUsesSingleLineMode(true);
    }
    resist_compression(&label, LOW);
    label
}

pub(crate) fn wrapping_label(
    mtm: MainThreadMarker,
    font: &NSFont,
    color: &NSColor,
    max_width: CGFloat,
) -> Retained<NSTextField> {
    let label = plain_label(mtm, font, color);
    label.setMaximumNumberOfLines(0);
    label.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
    if let Some(cell) = label.cell() {
        cell.setWraps(true);
    }
    label.setPreferredMaxLayoutWidth(max_width);
    label
}

/// Lets a [`label`] take several lines of `width`, or just one again.
pub(crate) fn set_wraps(label: &NSTextField, width: Option<CGFloat>) {
    let (lines, mode) = match width {
        Some(_) => (0, NSLineBreakMode::ByWordWrapping),
        None => (1, NSLineBreakMode::ByTruncatingTail),
    };
    if let Some(cell) = label.cell() {
        cell.setUsesSingleLineMode(width.is_none());
        cell.setWraps(width.is_some());
    }
    label.setMaximumNumberOfLines(lines);
    label.setLineBreakMode(mode);
    label.setPreferredMaxLayoutWidth(width.unwrap_or(0.0));
}

fn plain_label(mtm: MainThreadMarker, font: &NSFont, color: &NSColor) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&NSString::new(), mtm);
    label.setFont(Some(font));
    label.setTextColor(Some(color));
    label.setTranslatesAutoresizingMaskIntoConstraints(false);
    label
}

pub(crate) fn set_text(label: &NSTextField, text: &str) {
    label.setStringValue(&NSString::from_str(text));
}

pub(crate) fn set_tooltip(view: &NSView, text: Option<&str>) {
    view.setToolTip(text.map(NSString::from_str).as_deref());
}

pub(crate) fn symbol(name: &str, size: CGFloat, weight: Weight) -> Option<Retained<NSImage>> {
    let configuration =
        NSImageSymbolConfiguration::configurationWithPointSize_weight(size, weight.value());
    NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), None)?
        .imageWithSymbolConfiguration(&configuration)
}

pub(crate) fn symbol_view(
    mtm: MainThreadMarker,
    name: &str,
    size: CGFloat,
    weight: Weight,
    tint: &NSColor,
) -> Retained<NSImageView> {
    let view = image_view(mtm);
    view.setImage(symbol(name, size, weight).as_deref());
    view.setContentTintColor(Some(tint));
    view
}

pub(crate) fn image_view(mtm: MainThreadMarker) -> Retained<NSImageView> {
    let view = NSImageView::new(mtm);
    view.setTranslatesAutoresizingMaskIntoConstraints(false);
    view
}

// --- Containers ---

pub(crate) fn plain_view(mtm: MainThreadMarker) -> Retained<NSView> {
    let view = NSView::new(mtm);
    view.setTranslatesAutoresizingMaskIntoConstraints(false);
    view
}

/// Views side by side, centred vertically.
pub(crate) fn row(
    mtm: MainThreadMarker,
    views: &[&NSView],
    spacing: CGFloat,
) -> Retained<NSStackView> {
    let stack = NSStackView::stackViewWithViews(&NSArray::from_slice(views), mtm);
    stack.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
    stack.setAlignment(NSLayoutAttribute::CenterY);
    stack.setSpacing(spacing);
    stack.setTranslatesAutoresizingMaskIntoConstraints(false);
    stack
}

/// Views below each other, each as wide as it wants to be.
pub(crate) fn column(
    mtm: MainThreadMarker,
    views: &[&NSView],
    spacing: CGFloat,
) -> Retained<NSStackView> {
    let stack = NSStackView::stackViewWithViews(&NSArray::from_slice(views), mtm);
    stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    stack.setAlignment(NSLayoutAttribute::Leading);
    stack.setSpacing(spacing);
    stack.setTranslatesAutoresizingMaskIntoConstraints(false);
    stack
}

/// Views below each other, all as wide as the column.
pub(crate) fn wide_column(
    mtm: MainThreadMarker,
    views: &[&NSView],
    spacing: CGFloat,
) -> Retained<WideColumn> {
    let this = WideColumn::alloc(mtm).set_ivars(RefCell::default());
    // SAFETY: `init` is NSStackView's plain initialiser.
    let stack: Retained<WideColumn> = unsafe { msg_send![super(this), init] };
    stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    stack.setAlignment(NSLayoutAttribute::Leading);
    stack.setSpacing(spacing);
    stack.setTranslatesAutoresizingMaskIntoConstraints(false);
    for view in views {
        stack.addArrangedSubview(view);
    }
    stack
}

type WidthPins = [Retained<NSLayoutConstraint>; 2];

define_class!(
    /// A stack takes hidden views out of the hierarchy, which ends their constraints. This one pins
    /// each view to both edges again whenever it comes back.
    // SAFETY: NSStackView has no subclassing requirements, and WideColumn does not implement Drop.
    #[unsafe(super(NSStackView, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = RefCell<Vec<WidthPins>>]
    pub(crate) struct WideColumn;

    unsafe impl NSObjectProtocol for WideColumn {}

    impl WideColumn {
        #[unsafe(method(addArrangedSubview:))]
        fn add_arranged_subview(&self, view: &NSView) {
            // SAFETY: calls the overridden method with its own argument.
            let () = unsafe { msg_send![super(self), addArrangedSubview: view] };
            self.pin(view);
        }

        #[unsafe(method(removeArrangedSubview:))]
        fn remove_arranged_subview(&self, view: &NSView) {
            self.unpin(view);
            // SAFETY: calls the overridden method with its own argument.
            let () = unsafe { msg_send![super(self), removeArrangedSubview: view] };
        }

        #[unsafe(method(didAddSubview:))]
        fn did_add_subview(&self, view: &NSView) {
            // SAFETY: calls the overridden method with its own argument.
            let () = unsafe { msg_send![super(self), didAddSubview: view] };
            if self.arrangedSubviews().containsObject(view) {
                self.pin(view);
            }
        }
    }
);

impl WideColumn {
    fn pin(&self, view: &NSView) {
        // SAFETY: only compared; the parent is alive because it is `self`.
        let parent = unsafe { view.superview() };
        if parent.is_none_or(|parent| !std::ptr::eq(&*parent, &***self)) {
            return;
        }
        let is_pinned = self
            .ivars()
            .borrow()
            .iter()
            .any(|pins| is_about(pins, view) && pins.iter().all(|pin| pin.isActive()));
        if is_pinned {
            return;
        }
        self.unpin(view);
        let pins = [
            view.leadingAnchor()
                .constraintEqualToAnchor(&self.leadingAnchor()),
            view.trailingAnchor()
                .constraintEqualToAnchor(&self.trailingAnchor()),
        ];
        NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&pins));
        self.ivars().borrow_mut().push(pins);
    }

    fn unpin(&self, view: &NSView) {
        let old: Vec<WidthPins> = self
            .ivars()
            .borrow_mut()
            .extract_if(.., |pins| is_about(pins, view))
            .collect();
        for pins in old {
            NSLayoutConstraint::deactivateConstraints(&NSArray::from_retained_slice(&pins));
        }
    }
}

fn is_about(pins: &WidthPins, view: &NSView) -> bool {
    // SAFETY: only compared. The column owns both the constraint and the arranged view.
    let item = unsafe { pins[0].firstItem() };
    item.is_some_and(|item| {
        std::ptr::eq(
            Retained::as_ptr(&item),
            view as *const NSView as *const AnyObject,
        )
    })
}

/// Soaks up the free width of a row.
pub(crate) fn spacer(
    mtm: MainThreadMarker,
    min_width: CGFloat,
    priority: NSLayoutPriority,
) -> Retained<NSView> {
    let spacer = plain_view(mtm);
    hug(&spacer, priority);
    resist_compression(&spacer, priority);
    if min_width > 0.0 {
        spacer
            .widthAnchor()
            .constraintGreaterThanOrEqualToConstant(min_width)
            .setActive(true);
    }
    spacer
}

/// A hairline, indented by `leading`.
pub(crate) fn divider(mtm: MainThreadMarker, alpha: CGFloat, leading: CGFloat) -> Retained<NSView> {
    let line = ThemedView::new(
        mtm,
        Style::Fill {
            color: NSColor::labelColor(),
            light: alpha * 0.16,
            dark: alpha * 0.18,
        },
    );
    pin_height(&line, 1.0);
    if leading == 0.0 {
        return Retained::into_super(line);
    }
    let container = plain_view(mtm);
    container.addSubview(&line);
    pin_edges(
        &line,
        &container,
        NSEdgeInsets {
            top: 0.0,
            left: leading,
            bottom: 0.0,
            right: 0.0,
        },
    );
    container
}

pub(crate) fn card(
    mtm: MainThreadMarker,
    radius: CGFloat,
    has_shadow: bool,
) -> Retained<ThemedView> {
    let card = bordered(mtm, radius, Style::Card { has_shadow });
    if has_shadow && let Some(layer) = card.layer() {
        layer.setShadowRadius(6.0);
        layer.setShadowOffset(NSSize::new(0.0, -2.0));
        layer.setShadowOpacity(1.0);
    }
    card
}

pub(crate) fn warning_banner(mtm: MainThreadMarker, radius: CGFloat) -> Retained<ThemedView> {
    bordered(mtm, radius, Style::WarningBanner)
}

fn bordered(mtm: MainThreadMarker, radius: CGFloat, style: Style) -> Retained<ThemedView> {
    let view = ThemedView::new(mtm, style);
    round(&view, radius);
    if let Some(layer) = view.layer() {
        layer.setBorderWidth(1.0);
        layer.setMasksToBounds(false);
    }
    view
}

pub(crate) fn dot(
    mtm: MainThreadMarker,
    size: CGFloat,
    color: Retained<NSColor>,
) -> Retained<ThemedView> {
    let dot = ThemedView::new(mtm, Style::fill(color));
    if let Some(layer) = dot.layer() {
        layer.setCornerRadius(size / 2.0);
    }
    pin_size(&dot, size, size);
    dot
}

pub(crate) fn round(view: &NSView, radius: CGFloat) {
    if let Some(layer) = view.layer() {
        round_layer(&layer, radius);
    }
}

pub(crate) fn round_layer(layer: &CALayer, radius: CGFloat) {
    layer.setCornerRadius(radius);
    // SAFETY: the static is a constant in QuartzCore.
    layer.setCornerCurve(unsafe { kCACornerCurveContinuous });
}

pub(crate) fn spinner(mtm: MainThreadMarker, size: NSControlSize) -> Retained<NSProgressIndicator> {
    let spinner = NSProgressIndicator::new(mtm);
    spinner.setStyle(NSProgressIndicatorStyle::Spinning);
    spinner.setControlSize(size);
    spinner.setTranslatesAutoresizingMaskIntoConstraints(false);
    spinner
}

pub(crate) fn spin(spinner: &NSProgressIndicator, on: bool) {
    // SAFETY: the sender may be nil.
    unsafe {
        if on {
            spinner.startAnimation(None)
        } else {
            spinner.stopAnimation(None)
        }
    }
}

// --- Auto Layout ---

pub(crate) fn hug(view: &NSView, priority: NSLayoutPriority) {
    view.setContentHuggingPriority_forOrientation(priority, HORIZONTAL);
}

pub(crate) fn resist_compression(view: &NSView, priority: NSLayoutPriority) {
    view.setContentCompressionResistancePriority_forOrientation(priority, HORIZONTAL);
}

/// Never wider nor narrower than its content.
pub(crate) fn fix_width_to_content(view: &NSView) {
    hug(view, REQUIRED);
    resist_compression(view, REQUIRED);
}

pub(crate) fn activate<const N: usize>(constraints: [Retained<NSLayoutConstraint>; N]) {
    NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&constraints));
}

pub(crate) fn insets(horizontal: CGFloat, vertical: CGFloat) -> NSEdgeInsets {
    NSEdgeInsets {
        top: vertical,
        left: horizontal,
        bottom: vertical,
        right: horizontal,
    }
}

pub(crate) fn pin_edges(view: &NSView, to: &NSView, insets: NSEdgeInsets) {
    activate([
        view.leadingAnchor()
            .constraintEqualToAnchor_constant(&to.leadingAnchor(), insets.left),
        view.trailingAnchor()
            .constraintEqualToAnchor_constant(&to.trailingAnchor(), -insets.right),
        view.topAnchor()
            .constraintEqualToAnchor_constant(&to.topAnchor(), insets.top),
        view.bottomAnchor()
            .constraintEqualToAnchor_constant(&to.bottomAnchor(), -insets.bottom),
    ]);
}

pub(crate) fn pin_center(view: &NSView, to: &NSView) {
    activate([
        view.centerXAnchor()
            .constraintEqualToAnchor(&to.centerXAnchor()),
        view.centerYAnchor()
            .constraintEqualToAnchor(&to.centerYAnchor()),
    ]);
}

pub(crate) fn pin_width(view: &NSView, width: CGFloat) {
    view.widthAnchor()
        .constraintEqualToConstant(width)
        .setActive(true);
}

pub(crate) fn pin_height(view: &NSView, height: CGFloat) {
    view.heightAnchor()
        .constraintEqualToConstant(height)
        .setActive(true);
}

pub(crate) fn pin_size(view: &NSView, width: CGFloat, height: CGFloat) {
    pin_width(view, width);
    pin_height(view, height);
}

// --- Target and action ---

define_class!(
    /// Turns a control's action, or a notification, into a closure call. Controls do not keep
    /// their target alive, so whoever owns the control has to.
    // SAFETY: NSObject has no subclassing requirements, and ActionTarget does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Box<dyn Fn(&AnyObject)>]
    pub(crate) struct ActionTarget;

    unsafe impl NSObjectProtocol for ActionTarget {}

    impl ActionTarget {
        #[unsafe(method(fire:))]
        fn fire(&self, sender: &AnyObject) {
            (self.ivars())(sender);
        }
    }
);

impl ActionTarget {
    pub fn new(mtm: MainThreadMarker, action: impl Fn(&AnyObject) + 'static) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Box::new(action));
        // SAFETY: `init` is NSObject's plain initialiser.
        unsafe { msg_send![super(this), init] }
    }

    pub fn attach_to(&self, control: &NSControl) {
        // SAFETY: `fire:` takes one object, as actions do.
        unsafe {
            control.setTarget(Some(self));
            control.setAction(Some(sel!(fire:)));
        }
    }
}
