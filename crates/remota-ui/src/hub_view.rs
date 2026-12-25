//! The window's content: tabs and status on top, the scrolling cards, and the footer.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use dispatch2::MainThreadBound;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_core_foundation::CGFloat;
use objc2_foundation::NSEdgeInsets;

use crate::components::{PeerRow, PermissionsBanner, TabButton};
use crate::controls::{ModernButton, Style, ThemedView, Variant};
use crate::footer::Footer;
use crate::host::ShareTab;
use crate::model::HubViewModel;
use crate::share_cards::{DirectCard, TailscaleCard, show_copy_for_ai};
use crate::state::{AiCopyTarget, EmptyCardText, HubState};
use crate::theme::{self, LOW, LOWEST, REQUIRED, Weight, WideColumn, font};

pub(crate) struct HubView {
    pub root: Retained<ThemedView>,
    model: Arc<HubViewModel>,
    /// Told how tall the content would like to be.
    on_height: Box<dyn Fn(CGFloat)>,
    header: Header,
    document: Retained<ThemedView>,
    share: ShareSection,
    devices: DevicesSection,
    footer: Footer,
    rendered: RefCell<Option<HubState>>,
}

impl HubView {
    /// Builds the content and keeps it up to date with `model`.
    pub fn new(
        mtm: MainThreadMarker,
        model: &Arc<HubViewModel>,
        on_height: impl Fn(CGFloat) + 'static,
    ) -> Rc<Self> {
        let view = Rc::new_cyclic(|this: &std::rc::Weak<Self>| {
            let this = this.clone();
            let revert = move || {
                if let Some(view) = this.upgrade() {
                    view.render(view.model.state(), true);
                }
            };
            Self::build(mtm, model, Box::new(on_height), revert)
        });
        let observer = MainThreadBound::new(Rc::downgrade(&view), mtm);
        model.observe(move |state| {
            // INFALLIBLE: the view model is only used on the main thread.
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            if let Some(view) = observer.get(mtm).upgrade() {
                view.render(state, false);
            }
        });
        view.render(model.state(), true);
        view
    }

    fn build(
        mtm: MainThreadMarker,
        model: &Arc<HubViewModel>,
        on_height: Box<dyn Fn(CGFloat)>,
        revert: impl Fn() + Clone + 'static,
    ) -> Self {
        let root = ThemedView::root(mtm, {
            let model = model.clone();
            move || model.refresh_peers(false, false)
        });
        let header = Header::new(mtm, model);
        let share = ShareSection::new(mtm, model);
        let devices = DevicesSection::new(mtm, model);
        let footer = Footer::new(mtm, model, revert);

        let body = theme::wide_column(mtm, &[&share.view, &devices.view], 18.0);
        let document = ThemedView::flipped(mtm);
        document.addSubview(&body);
        let margins = NSEdgeInsets {
            top: 10.0,
            left: 18.0,
            bottom: 18.0,
            right: 18.0,
        };
        theme::pin_edges(&body, &document, margins);
        let scroll = scroll_view(mtm, &document);
        let divider = theme::divider(mtm, 0.5, 0.0);

        for view in [&*header.view, &**scroll, &*divider, &**footer.view] {
            root.addSubview(view);
            theme::activate([
                view.leadingAnchor()
                    .constraintEqualToAnchor(&root.leadingAnchor()),
                view.trailingAnchor()
                    .constraintEqualToAnchor(&root.trailingAnchor()),
            ]);
        }
        theme::activate([
            header
                .view
                .topAnchor()
                .constraintEqualToAnchor(&root.topAnchor()),
            scroll
                .topAnchor()
                .constraintEqualToAnchor(&header.view.bottomAnchor()),
            scroll
                .bottomAnchor()
                .constraintEqualToAnchor(&divider.topAnchor()),
            divider
                .bottomAnchor()
                .constraintEqualToAnchor(&footer.view.topAnchor()),
            footer
                .view
                .bottomAnchor()
                .constraintEqualToAnchor(&root.bottomAnchor()),
        ]);
        Self {
            root,
            model: model.clone(),
            on_height,
            header,
            document,
            share,
            devices,
            footer,
            rendered: RefCell::default(),
        }
    }

    /// Shows `state`, which costs nothing if that is already on display, unless `force` is set.
    pub fn render(&self, state: HubState, force: bool) {
        if !force && self.rendered.borrow().as_ref() == Some(&state) {
            return;
        }
        self.header.update(&state);
        self.share.update(&state);
        self.devices.update(&state);
        self.footer.update(&state);
        self.rendered.replace(Some(state));
        let height = self.natural_height();
        if height > 0.0 {
            (self.on_height)(height);
        }
    }

    /// How tall the window has to be to show everything without scrolling.
    pub fn natural_height(&self) -> CGFloat {
        self.root.layoutSubtreeIfNeeded();
        self.document.layoutSubtreeIfNeeded();
        let footer = (self.footer.view.fittingSize().height + 1.0).max(44.0);
        self.document.fittingSize().height + theme::TITLEBAR_HEIGHT + footer
    }
}

fn scroll_view(mtm: MainThreadMarker, document: &NSView) -> Retained<NSScrollView> {
    let scroll = NSScrollView::new(mtm);
    scroll.setTranslatesAutoresizingMaskIntoConstraints(false);
    scroll.setDrawsBackground(false);
    scroll.setHasVerticalScroller(true);
    scroll.setHasHorizontalScroller(false);
    scroll.setAutohidesScrollers(true);
    scroll.setBorderType(NSBorderType::NoBorder);
    scroll.setScrollerStyle(NSScrollerStyle::Overlay);
    scroll.setDocumentView(Some(document));
    document
        .widthAnchor()
        .constraintEqualToAnchor(&scroll.contentView().widthAnchor())
        .setActive(true);
    scroll
}

fn section_title(mtm: MainThreadMarker) -> Retained<NSTextField> {
    theme::label(
        mtm,
        &font(12.0, Weight::Semibold),
        &NSColor::secondaryLabelColor(),
    )
}

// --- Header ---

/// Sits beside the traffic lights: the tabs in the middle, the status on the right.
struct Header {
    view: Retained<NSView>,
    tabs: Retained<ThemedView>,
    tailscale: TabButton,
    direct: TabButton,
    status: Retained<ThemedView>,
    status_dot: Retained<ThemedView>,
    status_label: Retained<NSTextField>,
}

impl Header {
    fn new(mtm: MainThreadMarker, model: &Arc<HubViewModel>) -> Self {
        let tailscale = TabButton::new(mtm, "Tailscale", ShareTab::Tailscale, model);
        let direct = TabButton::new(mtm, "LAN / VPN", ShareTab::Direct, model);
        let tabs = ThemedView::new(mtm, Style::tint(NSColor::labelColor(), 0.06));
        theme::round(&tabs, 8.0);
        let buttons = theme::row(mtm, &[&tailscale.control, &direct.control], 2.0);
        tabs.addSubview(&buttons);
        theme::pin_edges(&buttons, &tabs, theme::insets(2.0, 2.0));

        let status_dot = theme::dot(mtm, 7.0, NSColor::systemGreenColor());
        let status_label = theme::label(mtm, &font(12.0, Weight::Semibold), &NSColor::labelColor());
        let status_content = theme::row(mtm, &[&status_dot, &status_label], 6.0);
        let status = ThemedView::pill(mtm);
        status.addSubview(&status_content);
        theme::pin_edges(&status_content, &status, theme::insets(10.0, 5.0));

        let bar = theme::plain_view(mtm);
        bar.addSubview(&tabs);
        bar.addSubview(&status);
        let view = theme::plain_view(mtm);
        view.addSubview(&bar);
        theme::pin_height(&view, theme::TITLEBAR_HEIGHT);
        theme::pin_height(&bar, 36.0);
        theme::activate([
            bar.topAnchor()
                .constraintEqualToAnchor_constant(&view.topAnchor(), 6.0),
            bar.leadingAnchor()
                .constraintEqualToAnchor(&view.leadingAnchor()),
            bar.trailingAnchor()
                .constraintEqualToAnchor(&view.trailingAnchor()),
            status
                .leadingAnchor()
                .constraintGreaterThanOrEqualToAnchor_constant(&tabs.trailingAnchor(), 8.0),
            status
                .trailingAnchor()
                .constraintEqualToAnchor_constant(&bar.trailingAnchor(), -13.0),
            status
                .centerYAnchor()
                .constraintEqualToAnchor(&bar.centerYAnchor()),
        ]);
        theme::pin_center(&tabs, &bar);
        Self {
            view,
            tabs,
            tailscale,
            direct,
            status,
            status_dot,
            status_label,
        }
    }

    fn update(&self, state: &HubState) {
        self.tailscale.update(
            state.share_tab == ShareTab::Tailscale,
            state.tailscale_active(),
        );
        self.direct
            .update(state.share_tab == ShareTab::Direct, state.direct_active());
        self.tabs.setHidden(!state.permissions_ready());

        let (color, text_color) = if state.ready() {
            (NSColor::systemGreenColor(), NSColor::labelColor())
        } else {
            (NSColor::systemOrangeColor(), NSColor::systemOrangeColor())
        };
        theme::set_text(&self.status_label, &state.status_text());
        self.status_label.setTextColor(Some(&text_color));
        self.status_dot.set_style(Style::fill(color.clone()));
        self.status.set_style(Style::tint(color, 0.11));
    }
}

// --- Sharing ---

/// The selected sharing card, or the permissions that sharing still needs.
struct ShareSection {
    view: Retained<WideColumn>,
    title: Retained<NSTextField>,
    permissions: PermissionsBanner,
    card: Retained<ThemedView>,
    tailscale: TailscaleCard,
    direct: Rc<DirectCard>,
}

impl ShareSection {
    fn new(mtm: MainThreadMarker, model: &Arc<HubViewModel>) -> Self {
        let title = section_title(mtm);
        let permissions = PermissionsBanner::new(mtm, model);
        let tailscale = TailscaleCard::new(mtm, model);
        let direct = DirectCard::new(mtm, model);
        let content = theme::wide_column(mtm, &[&tailscale.view, &direct.view], 0.0);
        let card = theme::card(mtm, 14.0, true);
        card.addSubview(&content);
        theme::pin_edges(&content, &card, theme::insets(16.0, 16.0));
        let view = theme::wide_column(mtm, &[&title, &permissions.view, &card], 9.0);
        Self {
            view,
            title,
            permissions,
            card,
            tailscale,
            direct,
        }
    }

    fn update(&self, state: &HubState) {
        let ready = state.permissions_ready();
        let is_direct = state.share_tab == ShareTab::Direct;
        theme::set_text(&self.title, &state.t("share.title"));
        self.permissions.view.setHidden(ready);
        self.card.setHidden(!ready);
        if !(ready && is_direct) {
            self.direct.close_port_popover();
        }
        if !ready {
            return self.permissions.update(state);
        }
        self.tailscale.view.setHidden(is_direct);
        self.direct.view.setHidden(!is_direct);
        if is_direct {
            self.direct.update(state);
        } else {
            self.tailscale.update(state);
        }
    }
}

// --- Devices ---

struct DevicesSection {
    view: Retained<WideColumn>,
    model: Arc<HubViewModel>,
    title: Retained<NSTextField>,
    spinner: Retained<NSProgressIndicator>,
    empty: EmptyCard,
    card: Retained<ThemedView>,
    list: Retained<WideColumn>,
    rows: RefCell<Rows>,
}

#[derive(Default)]
struct Rows {
    by_id: HashMap<String, PeerRow>,
    /// The order they are shown in.
    ids: Vec<String>,
}

impl DevicesSection {
    fn new(mtm: MainThreadMarker, model: &Arc<HubViewModel>) -> Self {
        let title = section_title(mtm);
        theme::hug(&title, REQUIRED);
        let spinner = theme::spinner(mtm, NSControlSize::Mini);
        spinner.setHidden(true);
        let gap = theme::spacer(mtm, 0.0, LOWEST);
        let header = theme::row(mtm, &[&title, &spinner, &gap], 6.0);
        let empty = EmptyCard::new(mtm, model);
        let list = theme::wide_column(mtm, &[], 0.0);
        let card = theme::card(mtm, 14.0, true);
        card.addSubview(&list);
        theme::pin_edges(&list, &card, theme::insets(0.0, 0.0));
        let view = theme::wide_column(mtm, &[&header, &empty.view, &card], 9.0);
        Self {
            view,
            model: model.clone(),
            title,
            spinner,
            empty,
            card,
            list,
            rows: RefCell::default(),
        }
    }

    fn update(&self, state: &HubState) {
        theme::set_text(&self.title, &state.t("devices.title"));
        let searching = state.discovering && state.peers.is_empty();
        self.spinner.setHidden(!searching);
        theme::spin(&self.spinner, searching);

        let empty = state.empty_card();
        self.empty.view.setHidden(empty.is_none());
        self.card.setHidden(empty.is_some());
        if let Some(empty) = &empty {
            self.empty.update(state, empty);
        }
        let mut rows = self.rows.borrow_mut();
        self.arrange(&mut rows, state);
        for peer in &state.peers {
            if let Some(row) = rows.by_id.get(&peer.id) {
                row.update(state, peer);
            }
        }
    }

    /// Rebuilds the list when devices came, went or moved, keeping the rows that stay.
    fn arrange(&self, rows: &mut Rows, state: &HubState) {
        if state.peers.iter().map(|peer| &peer.id).eq(&rows.ids) {
            return;
        }
        let mtm = self.view.mtm();
        rows.ids = state.peers.iter().map(|peer| peer.id.clone()).collect();
        rows.by_id.retain(|id, _| rows.ids.contains(id));
        for view in self.list.arrangedSubviews().iter() {
            self.list.removeArrangedSubview(&view);
            view.removeFromSuperview();
        }
        for (index, peer) in state.peers.iter().enumerate() {
            if index > 0 {
                self.list
                    .addArrangedSubview(&theme::divider(mtm, 0.45, 62.0));
            }
            let row = rows
                .by_id
                .entry(peer.id.clone())
                .or_insert_with(|| PeerRow::new(mtm, peer, &self.model));
            self.list.addArrangedSubview(&row.view);
        }
    }
}

/// Shown while there are no devices: still looking, none found, or why the search failed.
struct EmptyCard {
    view: Retained<ThemedView>,
    icon: Retained<NSImageView>,
    title: Retained<NSTextField>,
    subtitle: Retained<NSTextField>,
    copy_for_ai: Retained<ModernButton>,
}

impl EmptyCard {
    fn new(mtm: MainThreadMarker, model: &Arc<HubViewModel>) -> Self {
        let gray = NSColor::secondaryLabelColor();
        let icon = theme::image_view(mtm);
        icon.setContentTintColor(Some(&gray));
        theme::fix_width_to_content(&icon);
        let title = theme::label(mtm, &font(14.0, Weight::Semibold), &NSColor::labelColor());
        let subtitle = theme::wrapping_label(mtm, &font(12.5, Weight::Regular), &gray, 380.0);
        theme::resist_compression(&subtitle, LOW);
        let copy_for_ai = ModernButton::compact(mtm, Variant::Secondary);
        copy_for_ai.on_click({
            let model = model.clone();
            move || model.copy_for_ai(AiCopyTarget::Discovery)
        });
        let text = theme::column(mtm, &[&title, &subtitle, &copy_for_ai], 6.0);
        let content = theme::row(mtm, &[&icon, &text], 14.0);
        let view = theme::card(mtm, 14.0, false);
        view.addSubview(&content);
        theme::pin_edges(&content, &view, theme::insets(16.0, 16.0));
        Self {
            view,
            icon,
            title,
            subtitle,
            copy_for_ai,
        }
    }

    fn update(&self, state: &HubState, text: &EmptyCardText) {
        self.icon
            .setImage(theme::symbol(text.symbol, 22.0, Weight::Regular).as_deref());
        theme::set_text(&self.title, &text.title);
        theme::set_text(&self.subtitle, &text.subtitle);
        show_copy_for_ai(
            &self.copy_for_ai,
            state.ai_copied == Some(AiCopyTarget::Discovery),
            state,
        );
        self.copy_for_ai.setHidden(!text.offers_ai);
    }
}
