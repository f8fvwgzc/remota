//! The parts of the window outside the sharing card: tabs, permissions and device rows.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::*;
use objc2_core_foundation::CGFloat;
use objc2_foundation::NSSize;
use remota_core::clock;
use remota_core::peers::DesktopPeer;

use crate::controls::{
    ActionControl, IconBadge, Indicator, IndicatorView, ModernButton, Role, Style, ThemedView,
    Tone, Variant,
};
use crate::host::{Permission, ShareTab};
use crate::model::HubViewModel;
use crate::state::{HubState, PeerLine, StatusTone};
use crate::theme::{self, LOWEST, Weight, black, font, white};

/// Explains the relayed connections that the question mark next to a device is about.
const RELAY_HELP_URL: &str = "https://tailscale.com/kb/1257/connection-types";

// --- Tabs ---

pub(crate) struct TabButton {
    pub control: Retained<ActionControl>,
    dot: Retained<ThemedView>,
    label: Retained<NSTextField>,
}

impl TabButton {
    pub fn new(
        mtm: MainThreadMarker,
        title: &str,
        tab: ShareTab,
        model: &Arc<HubViewModel>,
    ) -> Self {
        let dot = theme::dot(mtm, 6.0, NSColor::systemGreenColor());
        let label = theme::label(
            mtm,
            &font(11.5, Weight::Medium),
            &NSColor::secondaryLabelColor(),
        );
        theme::set_text(&label, title);
        theme::fix_width_to_content(&label);

        let control = ActionControl::new(mtm);
        control.set_role(Role::Radio(false));
        control.set_spoken_label(title);
        control.set_focus_radius(6.0);
        theme::round(&control, 6.0);
        let content = theme::row(mtm, &[&dot, &label], 5.0);
        control.addSubview(&content);
        theme::pin_edges(&content, &control, theme::insets(9.0, 4.0));
        control.on_appearance(paint_tab);
        let model = model.clone();
        control.on_click(move || model.select_tab(tab));
        Self {
            control,
            dot,
            label,
        }
    }

    pub fn update(&self, selected: bool, active: bool) {
        self.control.set_role(Role::Radio(selected));
        let (weight, color) = if selected {
            (Weight::Semibold, NSColor::labelColor())
        } else {
            (Weight::Medium, NSColor::secondaryLabelColor())
        };
        self.label.setFont(Some(&font(11.5, weight)));
        self.label.setTextColor(Some(&color));
        self.dot.set_style(if active {
            Style::fill(NSColor::systemGreenColor())
        } else {
            Style::tint(NSColor::secondaryLabelColor(), 0.35)
        });
        self.control.refresh_appearance();
    }
}

fn paint_tab(control: &ActionControl, dark: bool, _hovering: bool) {
    let Some(layer) = control.layer() else { return };
    if !control.is_selected() {
        layer.setBackgroundColor(Some(&NSColor::clearColor().CGColor()));
        layer.setBorderWidth(0.0);
        layer.setShadowOpacity(0.0);
        return;
    }
    let background = if dark {
        white(0.14)
    } else {
        NSColor::controlBackgroundColor()
    };
    layer.setBackgroundColor(Some(&background.CGColor()));
    layer.setBorderWidth(if dark { 0.75 } else { 0.0 });
    let border = if dark {
        white(0.10)
    } else {
        NSColor::clearColor()
    };
    layer.setBorderColor(Some(&border.CGColor()));
    layer.setShadowColor(Some(&black(if dark { 0.25 } else { 0.08 }).CGColor()));
    layer.setShadowRadius(1.5);
    layer.setShadowOffset(NSSize::new(0.0, -0.5));
    layer.setShadowOpacity(1.0);
}

// --- Permissions ---

struct PermissionRow {
    view: Retained<NSView>,
    symbol: &'static str,
    badge: IconBadge,
    title: Retained<NSTextField>,
    subtitle: Retained<NSTextField>,
    granted: Retained<NSStackView>,
    granted_label: Retained<NSTextField>,
    grant: Retained<ModernButton>,
}

impl PermissionRow {
    fn new(
        mtm: MainThreadMarker,
        symbol: &'static str,
        permission: Permission,
        model: &Arc<HubViewModel>,
    ) -> Self {
        let badge = IconBadge::new(mtm, 28.0, 8.0, 12.5, Weight::Semibold);
        let title = theme::label(mtm, &font(13.0, Weight::Semibold), &NSColor::labelColor());
        let subtitle = theme::label(
            mtm,
            &font(11.5, Weight::Regular),
            &NSColor::secondaryLabelColor(),
        );
        let text = theme::column(mtm, &[&title, &subtitle], 1.5);

        let green = NSColor::systemGreenColor();
        let check = theme::symbol_view(mtm, "checkmark.circle.fill", 12.0, Weight::Regular, &green);
        let granted_label = theme::label(mtm, &font(12.0, Weight::Medium), &green);
        theme::fix_width_to_content(&granted_label);
        let granted = theme::row(mtm, &[&check, &granted_label], 4.0);
        granted.setEdgeInsets(theme::insets(6.0, 0.0));

        let grant = ModernButton::compact(mtm, Variant::Primary);
        let model = model.clone();
        grant.on_click(move || model.request_permission(permission));

        let spacer = theme::spacer(mtm, 8.0, LOWEST);
        let content = theme::row(mtm, &[&badge.view, &text, &spacer, &granted, &grant], 11.0);
        let view = theme::plain_view(mtm);
        view.addSubview(&content);
        theme::pin_edges(&content, &view, theme::insets(11.0, 9.0));
        Self {
            view,
            symbol,
            badge,
            title,
            subtitle,
            granted,
            granted_label,
            grant,
        }
    }

    fn update(
        &self,
        state: &HubState,
        [title, subtitle]: [&str; 2],
        is_granted: bool,
        is_next: bool,
    ) {
        let (symbol, tone, color) = if is_granted {
            ("checkmark", Tone::Success, NSColor::secondaryLabelColor())
        } else {
            (self.symbol, Tone::Warning, NSColor::labelColor())
        };
        self.badge.set(symbol, tone);
        theme::set_text(&self.title, &state.t(title));
        self.title.setTextColor(Some(&color));
        theme::set_text(&self.subtitle, &state.t(subtitle));
        theme::set_text(&self.granted_label, &state.t("perm.granted"));
        self.grant.set_variant(if is_next {
            Variant::Primary
        } else {
            Variant::Secondary
        });
        self.grant.set(&state.t("perm.grant"), None);
        self.granted.setHidden(!is_granted);
        self.grant.setHidden(is_granted);
    }
}

/// Shown instead of the sharing card until both permissions are granted.
pub(crate) struct PermissionsBanner {
    pub view: Retained<ThemedView>,
    title: Retained<NSTextField>,
    screen: PermissionRow,
    accessibility: PermissionRow,
}

impl PermissionsBanner {
    pub fn new(mtm: MainThreadMarker, model: &Arc<HubViewModel>) -> Self {
        let badge = IconBadge::new(mtm, 22.0, 6.5, 11.0, Weight::Semibold);
        badge.set("hand.raised.fill", Tone::WarningStrong);
        let title = theme::label(mtm, &font(13.5, Weight::Semibold), &NSColor::labelColor());
        let header = theme::row(mtm, &[&badge.view, &title], 8.0);

        let screen = PermissionRow::new(mtm, "record.circle", Permission::ScreenRecording, model);
        let accessibility =
            PermissionRow::new(mtm, "cursorarrow.click.2", Permission::Accessibility, model);
        let divider = theme::divider(mtm, 0.45, 48.0);
        let rows = theme::wide_column(mtm, &[&screen.view, &divider, &accessibility.view], 0.0);
        let card = theme::card(mtm, 11.0, false);
        card.addSubview(&rows);
        theme::pin_edges(&rows, &card, theme::insets(0.0, 0.0));

        let content = theme::wide_column(mtm, &[&header, &card], 11.0);
        let view = theme::warning_banner(mtm, 14.0);
        view.addSubview(&content);
        theme::pin_edges(&content, &view, theme::insets(14.0, 14.0));
        Self {
            view,
            title,
            screen,
            accessibility,
        }
    }

    /// The first missing permission gets the prominent button.
    pub fn update(&self, state: &HubState) {
        let HubState {
            screen_recording: screen,
            accessibility,
            ..
        } = *state;
        theme::set_text(&self.title, &state.t("perm.title"));
        self.screen.update(
            state,
            ["perm.screenName", "perm.screenDesc"],
            screen,
            !screen,
        );
        self.accessibility.update(
            state,
            ["perm.accessibilityName", "perm.accessibilityDesc"],
            accessibility,
            screen && !accessibility,
        );
    }
}

// --- Devices ---

const ACTION_MIN_WIDTH: CGFloat = 88.0;

pub(crate) struct PeerRow {
    pub view: Retained<NSView>,
    /// What the buttons act on.
    peer: Rc<RefCell<DesktopPeer>>,
    badge: IconBadge,
    name: Retained<NSTextField>,
    name_button: Retained<ActionControl>,

    status: Retained<NSStackView>,
    status_dot: Retained<ThemedView>,
    status_label: Retained<NSTextField>,

    relay: Retained<ActionControl>,
    relay_bars: Retained<IndicatorView>,
    relay_label: Retained<NSTextField>,

    direct: Retained<NSStackView>,
    direct_bars: Retained<IndicatorView>,
    direct_label: Retained<NSTextField>,

    connect: Retained<ModernButton>,
    wake: Retained<ModernButton>,
    /// The language the buttons' width was measured in.
    measured_language: RefCell<String>,
}

impl PeerRow {
    pub fn new(mtm: MainThreadMarker, peer: &DesktopPeer, model: &Arc<HubViewModel>) -> Self {
        let small = font(12.0, Weight::Regular);
        let gray = NSColor::secondaryLabelColor();
        let orange = NSColor::systemOrangeColor();
        let bars = |relayed| {
            let bars = Indicator::SignalBars { lit: 0, relayed };
            IndicatorView::new(mtm, NSSize::new(10.5, 10.0), bars)
        };

        let badge = IconBadge::new(mtm, 34.0, 9.0, 15.0, Weight::Medium);
        let name = theme::label(mtm, &font(14.0, Weight::Semibold), &NSColor::labelColor());
        let name_button = ActionControl::new(mtm);
        name_button.set_focus_radius(4.0);
        name_button.addSubview(&name);
        theme::pin_edges(&name, &name_button, theme::insets(0.0, 0.0));

        let status_dot = theme::dot(mtm, 6.0, NSColor::systemBlueColor());
        let status_label = theme::label(mtm, &small, &gray);
        let status = theme::row(mtm, &[&status_dot, &status_label], 5.0);

        let relay_bars = bars(true);
        let relay_label = theme::label(mtm, &small, &orange);
        let help = theme::symbol_view(mtm, "questionmark.circle", 11.0, Weight::Medium, &orange);
        help.setAlphaValue(0.85);
        theme::fix_width_to_content(&help);
        let relay_content = theme::row(mtm, &[&relay_bars, &relay_label, &help], 5.0);
        let relay = ActionControl::new(mtm);
        relay.set_focus_radius(4.0);
        relay.set_pointing_hand(true);
        relay.addSubview(&relay_content);
        theme::pin_edges(&relay_content, &relay, theme::insets(0.0, 0.0));

        let direct_bars = bars(false);
        let direct_label = theme::label(mtm, &small, &gray);
        let direct = theme::row(mtm, &[&direct_bars, &direct_label], 5.0);

        let connect = ModernButton::compact(mtm, Variant::Primary);
        let wake = ModernButton::compact(mtm, Variant::Secondary);
        let peer = Rc::new(RefCell::new(peer.clone()));
        let act = |action: fn(&HubViewModel, &DesktopPeer)| {
            let (model, peer) = (model.clone(), peer.clone());
            move || {
                // Cloned because the action may update this row.
                let peer = peer.borrow().clone();
                action(&model, &peer);
            }
        };
        name_button.on_click(act(HubViewModel::copy_peer_url));
        connect.on_click(act(HubViewModel::connect));
        wake.on_click(act(HubViewModel::wake));
        relay.on_click(act(|model, _| model.host.open_url(RELAY_HELP_URL)));

        let text = theme::column(mtm, &[&name_button, &status, &relay, &direct], 2.0);
        let spacer = theme::spacer(mtm, 0.0, LOWEST);
        let content = theme::row(mtm, &[&badge.view, &text, &spacer, &connect, &wake], 12.0);
        let view = theme::plain_view(mtm);
        view.addSubview(&content);
        theme::pin_edges(&content, &view, theme::insets(16.0, 10.0));
        Self {
            view,
            peer,
            badge,
            name,
            name_button,
            status,
            status_dot,
            status_label,
            relay,
            relay_bars,
            relay_label,
            direct,
            direct_bars,
            direct_label,
            connect,
            wake,
            measured_language: RefCell::default(),
        }
    }

    pub fn update(&self, state: &HubState, peer: &DesktopPeer) {
        self.peer.replace(peer.clone());
        let is_desktop = peer.device_type.as_deref() == Some("desktop");
        self.badge.set(
            if is_desktop {
                "desktopcomputer"
            } else {
                "laptopcomputer"
            },
            if peer.available {
                Tone::Accent
            } else {
                Tone::Muted
            },
        );
        theme::set_text(&self.name, &peer.name);
        self.name_button.setEnabled(peer.url.is_some());
        self.name_button.set_pointing_hand(peer.url.is_some());
        theme::set_tooltip(&self.name_button, peer.url.as_deref());
        self.name_button.set_spoken_label(&peer.name);
        self.show_line(&state.peer_line(peer, clock::unix_seconds()));
        self.reserve_button_width(state);
        self.update_buttons(state, peer);
    }

    fn show_line(&self, line: &PeerLine) {
        let tooltip = match line {
            PeerLine::Status {
                text,
                tone,
                tooltip,
            } => {
                let gray = NSColor::secondaryLabelColor();
                let (dot, color) = match tone {
                    StatusTone::Success => {
                        (Style::fill(theme::success_green()), theme::success_green())
                    }
                    StatusTone::Warning => (
                        Style::fill(NSColor::systemOrangeColor()),
                        NSColor::systemOrangeColor(),
                    ),
                    StatusTone::Incoming => (Style::fill(NSColor::systemBlueColor()), gray),
                    StatusTone::Offline => (Style::tint(gray.clone(), 0.45), gray),
                };
                self.status_dot.set_style(dot);
                self.status_label.setTextColor(Some(&color));
                theme::set_text(&self.status_label, text);
                tooltip.as_deref()
            }
            PeerLine::Relay { text, bars } => {
                self.relay_bars.set(Indicator::SignalBars {
                    lit: *bars,
                    relayed: true,
                });
                theme::set_text(&self.relay_label, text);
                self.relay.set_spoken_label(text);
                None
            }
            PeerLine::Direct {
                text,
                bars,
                viewing,
            } => {
                self.direct_bars.set(Indicator::SignalBars {
                    lit: *bars,
                    relayed: false,
                });
                let color = if *viewing {
                    theme::success_green()
                } else {
                    NSColor::secondaryLabelColor()
                };
                self.direct_label.setTextColor(Some(&color));
                theme::set_text(&self.direct_label, text);
                None
            }
        };
        theme::set_tooltip(&self.status_label, tooltip);
        self.status
            .setHidden(!matches!(line, PeerLine::Status { .. }));
        self.relay
            .setHidden(!matches!(line, PeerLine::Relay { .. }));
        self.direct
            .setHidden(!matches!(line, PeerLine::Direct { .. }));
    }

    /// All rows get buttons of the same width, whatever they say.
    fn reserve_button_width(&self, state: &HubState) {
        if self.measured_language.replace(state.language.clone()) == state.language {
            return;
        }
        let titles = ["devices.connect", "devices.show", "devices.wake"].map(|key| state.t(key));
        let width = self.connect.reserve_width(&titles, &[], ACTION_MIN_WIDTH);
        self.wake.reserve_width(&titles, &[], width);
    }

    fn update_buttons(&self, state: &HubState, peer: &DesktopPeer) {
        let can_wake = !peer.available && !peer.lan.is_empty();
        self.connect.setHidden(!peer.available);
        self.wake.setHidden(!can_wake);
        if peer.available {
            let viewing = state.is_viewing(peer);
            let connecting = state.connecting_peers.contains(&peer.id);
            self.connect.set_variant(if viewing {
                Variant::Secondary
            } else {
                Variant::Primary
            });
            self.connect.set(
                &state.t(if viewing {
                    "devices.show"
                } else {
                    "devices.connect"
                }),
                None,
            );
            self.connect.set_loading(connecting);
            self.connect.setEnabled(!connecting);
        } else if can_wake {
            let waking = state.waking_peers.contains(&peer.id);
            self.wake.set(&state.t("devices.wake"), None);
            self.wake.set_loading(waking);
            self.wake.setEnabled(!waking);
        }
    }
}
