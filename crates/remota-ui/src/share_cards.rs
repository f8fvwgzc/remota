//! The two faces of the sharing card: Tailscale, and direct (LAN / VPN) mode.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::*;
use objc2_core_foundation::CGFloat;
use objc2_foundation::{NSPoint, NSSize, NSString};

use crate::controls::{
    ActionControl, HoverFill, IconBadge, ModernButton, Role, Style, ThemedView, Tone, Variant,
};
use crate::host::DirectInterface;
use crate::model::HubViewModel;
use crate::port_editor::PortEditor;
use crate::state::{AiCopyTarget, HubState};
use crate::theme::{self, ActionTarget, HIGH, LOW, LOWEST, REQUIRED, Weight, font, ink, white};
use crate::troubleshoot::{HTTPS_CONSOLE, STARTUP_ERROR};
use crate::{qr, screen};

// --- Shared parts ---

/// A QR code, on a white plate in dark mode.
struct QrBadge {
    view: Retained<ThemedView>,
    code: Retained<NSView>,
    shown: RefCell<Option<String>>,
}

impl QrBadge {
    fn new(mtm: MainThreadMarker) -> Self {
        const SIZE: CGFloat = 88.0;
        let view = ThemedView::new(mtm, Style::None);
        theme::pin_size(&view, SIZE, SIZE);
        theme::round(&view, 8.0);
        let code = qr::image_view(mtm);
        view.addSubview(&code);
        theme::pin_center(&code, &view);
        let width = code.widthAnchor().constraintEqualToConstant(SIZE);
        let height = code.heightAnchor().constraintEqualToConstant(SIZE);
        theme::activate([width.clone(), height.clone()]);
        view.on_appearance(move |view, dark| {
            if let Some(layer) = view.layer() {
                let plate = dark.then(|| NSColor::whiteColor().CGColor());
                layer.setBackgroundColor(plate.as_deref());
            }
            let size = if dark { SIZE - 8.0 } else { SIZE };
            width.setConstant(size);
            height.setConstant(size);
        });
        Self {
            view,
            code,
            shown: RefCell::default(),
        }
    }

    /// Hidden without a link.
    fn update(&self, link: Option<String>) {
        if link.is_some() && *self.shown.borrow() == link {
            return;
        }
        let image = link.as_deref().and_then(qr::image);
        qr::set_image(&self.code, image.as_deref());
        self.view.setHidden(image.is_none());
        self.shown.replace(link);
    }
}

fn show_copy_link(button: &ModernButton, copied: bool, state: &HubState) {
    let titles = ["share.copyLink", "share.copied"].map(|key| state.t(key));
    button.set_variant(if copied {
        Variant::Success
    } else {
        Variant::Primary
    });
    button.reserve_width(&titles, &["link", "checkmark"], 0.0);
    let symbol = if copied { "checkmark" } else { "link" };
    button.set(&titles[usize::from(copied)], Some(symbol));
}

pub(crate) fn show_copy_for_ai(button: &ModernButton, copied: bool, state: &HubState) {
    let (variant, title, symbol) = if copied {
        (Variant::Success, "ai.copied", "checkmark")
    } else {
        (Variant::Secondary, "ai.copy", "doc.on.doc")
    };
    button.set_variant(variant);
    button.set(&state.t(title), Some(symbol));
}

fn card_title(mtm: MainThreadMarker) -> Retained<NSTextField> {
    theme::label(mtm, &font(15.0, Weight::Semibold), &NSColor::labelColor())
}

fn card_subtitle(mtm: MainThreadMarker) -> Retained<NSTextField> {
    theme::label(
        mtm,
        &font(12.5, Weight::Regular),
        &NSColor::secondaryLabelColor(),
    )
}

fn show_subtitle(label: &NSTextField, text: &str, is_warning: bool) {
    let color = if is_warning {
        NSColor::systemOrangeColor()
    } else {
        NSColor::secondaryLabelColor()
    };
    // The end of this one says what to do, and nothing else on the card matters then.
    let wraps = text.starts_with(STARTUP_ERROR);
    theme::set_wraps(label, wraps.then_some(300.0));
    theme::set_text(label, text);
    label.setTextColor(Some(&color));
}

// --- Tailscale ---

pub(crate) struct TailscaleCard {
    pub view: Retained<NSView>,
    device_name: Retained<NSTextField>,
    subtitle: Retained<NSTextField>,
    console: Retained<ModernButton>,
    copy_for_ai: Retained<ModernButton>,
    copy: Retained<ModernButton>,
    qr: QrBadge,
}

impl TailscaleCard {
    pub fn new(mtm: MainThreadMarker, model: &Arc<HubViewModel>) -> Self {
        let badge = IconBadge::new(mtm, 40.0, 11.0, 18.0, Weight::Medium);
        let is_desktop = model.host.device_type() == "desktop";
        badge.set(
            if is_desktop {
                "desktopcomputer"
            } else {
                "laptopcomputer"
            },
            Tone::Accent,
        );
        let device_name = card_title(mtm);
        let subtitle = card_subtitle(mtm);
        let titles = theme::column(mtm, &[&device_name, &subtitle], 2.0);
        let header = theme::row(mtm, &[&badge.view, &titles], 12.0);

        let console = ModernButton::compact(mtm, Variant::Secondary);
        let copy_for_ai = ModernButton::compact(mtm, Variant::Secondary);
        let copy = ModernButton::large(mtm, Variant::Primary);
        console.on_click({
            let model = model.clone();
            move || model.host.open_url(&format!("https://{HTTPS_CONSOLE}"))
        });
        copy_for_ai.on_click({
            let model = model.clone();
            move || model.copy_for_ai(AiCopyTarget::Tailscale)
        });
        copy.on_click({
            let model = model.clone();
            move || model.copy_url()
        });

        let left = theme::column(mtm, &[&header, &console, &copy_for_ai, &copy], 12.0);
        let spacer = theme::spacer(mtm, 8.0, LOWEST);
        let qr = QrBadge::new(mtm);
        let content = theme::row(mtm, &[&left, &spacer, &qr.view], 14.0);
        let view = theme::plain_view(mtm);
        view.addSubview(&content);
        theme::pin_edges(&content, &view, theme::insets(0.0, 0.0));
        Self {
            view,
            device_name,
            subtitle,
            console,
            copy_for_ai,
            copy,
            qr,
        }
    }

    pub fn update(&self, state: &HubState) {
        let text = state.tailscale_card();
        theme::set_text(&self.device_name, &state.device_name);
        show_subtitle(&self.subtitle, &text.subtitle, text.is_warning);
        self.console
            .set(&state.t("tailscale.openConsole"), Some("arrow.up.right"));
        self.console.setHidden(!text.offers_console);
        show_copy_for_ai(
            &self.copy_for_ai,
            state.ai_copied == Some(AiCopyTarget::Tailscale),
            state,
        );
        self.copy_for_ai.setHidden(!text.offers_ai);
        show_copy_link(&self.copy, state.copied, state);
        self.copy.setHidden(state.remote_url.is_none());
        self.qr.update(state.remote_url.clone());
    }
}

// --- Direct mode ---

pub(crate) struct DirectCard {
    pub view: Retained<NSView>,
    model: Arc<HubViewModel>,
    badge: IconBadge,
    title: Retained<NSTextField>,
    subtitle: Retained<NSTextField>,
    port_pill: Retained<ActionControl>,
    port_label: Retained<NSTextField>,
    switch: Retained<NSSwitch>,
    ai_row: Retained<NSStackView>,
    copy_for_ai: Retained<ModernButton>,
    /// Everything below the header, shown while direct mode is on.
    details: Retained<theme::WideColumn>,
    no_interface: Retained<NSTextField>,
    picker: InterfacePicker,
    copy: Retained<ModernButton>,
    rotate: Retained<ModernButton>,
    qr: QrBadge,
    port: Cell<u16>,
    popover: RefCell<Option<Retained<NSPopover>>>,
    /// The switch's target, which it does not keep alive.
    _on_switch: Retained<ActionTarget>,
}

impl DirectCard {
    pub fn new(mtm: MainThreadMarker, model: &Arc<HubViewModel>) -> Rc<Self> {
        let card = Rc::new(Self::build(mtm, model));
        let this = Rc::downgrade(&card);
        card.port_pill.on_click(move || {
            if let Some(card) = this.upgrade() {
                card.toggle_port_popover();
            }
        });
        card
    }

    fn build(mtm: MainThreadMarker, model: &Arc<HubViewModel>) -> Self {
        let badge = IconBadge::new(mtm, 40.0, 11.0, 18.0, Weight::Medium);
        let title = card_title(mtm);
        let subtitle = card_subtitle(mtm);
        let (port_pill, port_label) = port_pill(mtm);
        let title_row = theme::row(mtm, &[&title, &port_pill], 6.0);
        let titles = theme::column(mtm, &[&title_row, &subtitle], 2.0);

        let switch = NSSwitch::new(mtm);
        switch.setControlSize(NSControlSize::Small);
        switch.setTranslatesAutoresizingMaskIntoConstraints(false);
        let on_switch = ActionTarget::new(mtm, {
            let model = model.clone();
            move |sender| {
                if let Some(switch) = sender.downcast_ref::<NSSwitch>() {
                    model.set_direct_enabled(switch.state() == NSControlStateValueOn);
                }
            }
        });
        on_switch.attach_to(&switch);
        let header_gap = theme::spacer(mtm, 8.0, LOW);
        let header = theme::row(mtm, &[&badge.view, &titles, &header_gap, &switch], 12.0);

        let copy_for_ai = ModernButton::compact(mtm, Variant::Secondary);
        copy_for_ai.on_click({
            let model = model.clone();
            move || model.copy_for_ai(AiCopyTarget::Direct)
        });
        let ai_gap = theme::spacer(mtm, 0.0, LOWEST);
        let ai_row = theme::row(mtm, &[&copy_for_ai, &ai_gap], 8.0);

        let small = font(12.0, Weight::Regular);
        let no_interface = theme::label(mtm, &small, &NSColor::secondaryLabelColor());
        let picker = InterfacePicker::new(mtm, model);
        let copy = ModernButton::large(mtm, Variant::Primary);
        theme::hug(&copy, LOW);
        copy.on_click({
            let model = model.clone();
            move || model.copy_direct_url()
        });
        let rotate = ModernButton::large(mtm, Variant::Icon);
        rotate.set("", Some("arrow.clockwise"));
        rotate.on_click({
            let model = model.clone();
            move || model.rotate_direct_token()
        });
        let buttons = theme::row(mtm, &[&copy, &rotate], 8.0);
        let controls = theme::wide_column(mtm, &[&no_interface, &picker.control, &buttons], 12.0);
        theme::hug(&controls, HIGH);
        let qr = QrBadge::new(mtm);
        let gap = theme::spacer(mtm, 8.0, LOWEST);
        let body = theme::row(mtm, &[&controls, &gap, &qr.view], 14.0);
        let divider = theme::divider(mtm, 0.45, 0.0);
        let details = theme::wide_column(mtm, &[&divider, &body], 16.0);

        let content = theme::wide_column(mtm, &[&header, &ai_row, &details], 12.0);
        let view = theme::plain_view(mtm);
        view.addSubview(&content);
        theme::pin_edges(&content, &view, theme::insets(0.0, 0.0));
        Self {
            view,
            model: model.clone(),
            badge,
            title,
            subtitle,
            port_pill,
            port_label,
            switch,
            ai_row,
            copy_for_ai,
            details,
            no_interface,
            picker,
            copy,
            rotate,
            qr,
            port: Cell::default(),
            popover: RefCell::default(),
            _on_switch: on_switch,
        }
    }

    pub fn update(&self, state: &HubState) {
        let enabled = state.direct.enabled;
        let port = state.direct.port;
        self.port.set(port);
        theme::set_text(&self.title, &state.t("direct.title"));
        theme::set_text(&self.port_label, &format!(":{port}"));
        self.port_pill
            .set_spoken_label(&format!("{} :{port}", state.t("direct.portTitle")));
        theme::set_tooltip(&self.port_pill, Some(&state.t("direct.portTooltip")));
        self.badge
            .set("network", if enabled { Tone::Accent } else { Tone::Muted });

        let failed = state.direct_error.is_some();
        show_subtitle(&self.subtitle, &state.direct_subtitle(), failed);
        show_copy_for_ai(
            &self.copy_for_ai,
            state.ai_copied == Some(AiCopyTarget::Direct),
            state,
        );
        self.ai_row.setHidden(!state.direct_offers_ai());

        self.switch.setState(if enabled {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        self.details.setHidden(!enabled);
        if !enabled {
            return;
        }
        let interface = state.selected_interface();
        // Even while hidden its text sets the column's width, so it has none until it is needed.
        if interface.is_none() {
            theme::set_text(&self.no_interface, &state.t("direct.noInterface"));
        }
        self.no_interface.setHidden(interface.is_some());
        self.picker.update(&state.direct_interfaces, interface);

        show_copy_link(&self.copy, state.direct_copied, state);
        self.copy.setEnabled(state.direct_share_url().is_some());
        let rotate_help = state.t("direct.rotateHelp");
        theme::set_tooltip(&self.rotate, Some(&rotate_help));
        self.rotate.set_spoken_label(&rotate_help);
        self.qr.update(state.direct_qr_url());
    }

    fn toggle_port_popover(&self) {
        let open = self
            .popover
            .borrow()
            .clone()
            .filter(|popover| popover.isShown());
        if let Some(open) = open {
            return open.close();
        }
        let popover = PortEditor::popover(self.view.mtm(), self.port.get(), &self.model);
        screen::show_popover(&popover, &self.port_pill);
        self.popover.replace(Some(popover));
    }

    pub fn close_port_popover(&self) {
        let open = self.popover.take();
        if let Some(open) = open {
            open.close();
        }
    }
}

fn port_pill(mtm: MainThreadMarker) -> (Retained<ActionControl>, Retained<NSTextField>) {
    let label = theme::label(
        mtm,
        &theme::mono_font(11.0, Weight::Medium),
        &NSColor::secondaryLabelColor(),
    );
    theme::resist_compression(&label, REQUIRED);
    let pill = ActionControl::new(mtm);
    pill.make_pill();
    pill.track_hover();
    pill.addSubview(&label);
    theme::pin_edges(&label, &pill, theme::insets(7.0, 2.0));
    pill.set_hover_label(&label);
    pill.set_hover_fill(HoverFill {
        color: NSColor::labelColor(),
        rest: 0.06,
        hover: 0.11,
    });
    (pill, label)
}

// --- Interface picker ---

/// Looks like a pop-up button and opens a menu of this Mac's addresses.
struct InterfacePicker {
    control: Retained<ActionControl>,
    label: Retained<NSTextField>,
    chevron: Retained<NSImageView>,
    choices: Rc<Choices>,
}

#[derive(Default)]
struct Choices {
    interfaces: RefCell<Vec<DirectInterface>>,
    selected: RefCell<Option<String>>,
}

impl InterfacePicker {
    fn new(mtm: MainThreadMarker, model: &Arc<HubViewModel>) -> Self {
        let label = theme::label(
            mtm,
            &theme::digits_font(12.5, Weight::Medium),
            &NSColor::labelColor(),
        );
        let gray = NSColor::secondaryLabelColor();
        let chevron = theme::symbol_view(mtm, "chevron.up.down", 10.0, Weight::Semibold, &gray);
        theme::hug(&chevron, REQUIRED);
        let gap = theme::spacer(mtm, 8.0, LOWEST);
        let content = theme::row(mtm, &[&label, &gap, &chevron], 6.0);

        let control = ActionControl::new(mtm);
        control.track_hover();
        control.set_role(Role::PopUp);
        theme::round(&control, 8.0);
        if let Some(layer) = control.layer() {
            layer.setBorderWidth(1.0);
        }
        control.addSubview(&content);
        theme::pin_edges(&content, &control, theme::insets(10.0, 0.0));
        theme::pin_height(&control, 34.0);
        control
            .widthAnchor()
            .constraintLessThanOrEqualToConstant(230.0)
            .setActive(true);
        control.on_appearance(paint_picker);

        let choices = Rc::new(Choices::default());
        let on_choose = ActionTarget::new(mtm, {
            let model = model.clone();
            move |sender| {
                let item = sender.downcast_ref::<NSMenuItem>();
                let address = item.and_then(|item| item.representedObject());
                if let Some(address) = address.and_then(|a| a.downcast::<NSString>().ok()) {
                    model.select_direct_address(address.to_string());
                }
            }
        });
        let (menu_owner, shown) = (
            objc2::rc::Weak::from_retained(&control),
            Rc::downgrade(&choices),
        );
        control.on_click(move || {
            if let (Some(control), Some(choices)) = (menu_owner.load(), Weak::upgrade(&shown)) {
                choices.pop_up(&control, &on_choose);
            }
        });
        Self {
            control,
            label,
            chevron,
            choices,
        }
    }

    fn update(&self, interfaces: &[DirectInterface], selected: Option<&DirectInterface>) {
        self.choices.interfaces.replace(interfaces.to_vec());
        self.choices
            .selected
            .replace(selected.map(|interface| interface.address.clone()));
        self.control.setHidden(selected.is_none());
        if let Some(selected) = selected {
            theme::set_text(&self.label, &selected.label);
            self.control.set_spoken_label(&selected.label);
        }
        self.chevron.setHidden(interfaces.len() <= 1);
    }
}

impl Choices {
    /// Runs until the menu closes.
    fn pop_up(&self, control: &ActionControl, on_choose: &ActionTarget) {
        let mtm = control.mtm();
        let menu = NSMenu::new(mtm);
        let selected = self.selected.borrow().clone();
        for interface in &*self.interfaces.borrow() {
            // SAFETY: `fire:` takes the item, as menu actions do, and the picker keeps the target
            // alive for longer than the menu.
            let item = unsafe {
                let item = NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(&interface.label),
                    Some(sel!(fire:)),
                    &NSString::new(),
                );
                item.setTarget(Some(on_choose));
                item.setRepresentedObject(Some(&NSString::from_str(&interface.address)));
                item
            };
            let is_selected = selected.as_ref() == Some(&interface.address);
            item.setState(if is_selected {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
            menu.addItem(&item);
        }
        if menu.numberOfItems() > 0 {
            let below = NSPoint::new(0.0, control.bounds().max().y + 4.0);
            screen::show_menu(&menu, below, control);
        }
    }
}

fn paint_picker(control: &ActionControl, dark: bool, hovering: bool) {
    let Some(layer) = control.layer() else { return };
    let (background, border) = if dark {
        (
            white(if hovering { 0.11 } else { 0.07 }),
            white(if hovering { 0.22 } else { 0.14 }),
        )
    } else {
        let base = NSColor::controlBackgroundColor();
        let background = if hovering {
            theme::shaded(&base, 0.05)
        } else {
            base
        };
        (background, ink(if hovering { 0.18 } else { 0.11 }))
    };
    layer.setBackgroundColor(Some(&background.CGColor()));
    layer.setBorderColor(Some(&border.CGColor()));
    layer.setShadowColor(Some(&theme::black(0.04).CGColor()));
    layer.setShadowRadius(2.0);
    layer.setShadowOffset(NSSize::new(0.0, -1.0));
    layer.setShadowOpacity(1.0);
}
