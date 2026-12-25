//! The bar at the bottom: version and updates, the last display error, and the two services.

use std::cell::RefCell;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_core_foundation::CGFloat;
use objc2_foundation::{NSAttributedString, NSDictionary, NSSize, NSString};

use crate::alert;
use crate::controls::{ActionControl, HoverFill, Indicator, IndicatorView, Style, ThemedView};
use crate::host::UpdaterState;
use crate::model::HubViewModel;
use crate::state::HubState;
use crate::theme::{self, ActionTarget, LOW, REQUIRED, Weight, font};

pub(crate) struct Footer {
    pub view: Retained<ThemedView>,
    updates: UpdateControl,
    display_error: Retained<NSTextField>,
    remote_unlock: Checkbox,
    launch_at_login: Checkbox,
}

impl Footer {
    /// `revert` shows the real state again: a checkbox keeps its tick only once the change is made.
    pub fn new(
        mtm: MainThreadMarker,
        model: &Arc<HubViewModel>,
        revert: impl Fn() + Clone + 'static,
    ) -> Self {
        let updates = UpdateControl::new(mtm, model);
        let small = font(12.0, Weight::Regular);
        let display_error = theme::label(mtm, &small, &NSColor::systemRedColor());
        let remote_unlock =
            Checkbox::new(mtm, model, revert.clone(), HubViewModel::set_remote_unlock);
        let launch_at_login = Checkbox::new(mtm, model, revert, HubViewModel::set_launch_at_login);
        let gap = theme::spacer(mtm, 0.0, LOW);
        let content = theme::row(
            mtm,
            &[
                &updates.slot,
                &display_error,
                &gap,
                &remote_unlock.button,
                &launch_at_login.button,
            ],
            12.0,
        );
        let view = ThemedView::new(mtm, Style::WindowBackground);
        view.addSubview(&content);
        theme::pin_edges(&content, &view, theme::insets(18.0, 12.0));
        Self {
            view,
            updates,
            display_error,
            remote_unlock,
            launch_at_login,
        }
    }

    pub fn update(&self, state: &HubState) {
        self.updates.update(state);
        theme::set_text(
            &self.display_error,
            state.display_error.as_deref().unwrap_or_default(),
        );
        self.display_error.setHidden(state.display_error.is_none());
        self.remote_unlock
            .update(&state.t("footer.remoteUnlock"), state.remote_unlock);
        theme::set_tooltip(
            &self.remote_unlock.button,
            Some(&state.t("footer.remoteUnlockHelp")),
        );
        self.launch_at_login
            .update(&state.t("footer.launchAtLogin"), state.launch_at_login);
    }
}

// --- Checkboxes ---

struct Checkbox {
    button: Retained<NSButton>,
    /// The button's target, which it does not keep alive.
    _on_toggle: Retained<ActionTarget>,
}

impl Checkbox {
    fn new(
        mtm: MainThreadMarker,
        model: &Arc<HubViewModel>,
        revert: impl Fn() + 'static,
        apply: fn(&HubViewModel, bool),
    ) -> Self {
        // SAFETY: without a target and action there is nothing to get wrong.
        let button =
            unsafe { NSButton::checkboxWithTitle_target_action(&NSString::new(), None, None, mtm) };
        button.setTranslatesAutoresizingMaskIntoConstraints(false);
        button.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        theme::hug(&button, REQUIRED);
        theme::resist_compression(&button, 480.0);
        let model = model.clone();
        let on_toggle = ActionTarget::new(mtm, move |sender| {
            let Some(button) = sender.downcast_ref::<NSButton>() else {
                return;
            };
            let wanted = button.state() == NSControlStateValueOn;
            revert();
            apply(&model, wanted);
        });
        on_toggle.attach_to(&button);
        Self {
            button,
            _on_toggle: on_toggle,
        }
    }

    fn update(&self, title: &str, on: bool) {
        let (font, color) = (font(12.5, Weight::Regular), NSColor::secondaryLabelColor());
        // SAFETY: the statics are constants, and the values are what the attributes expect.
        let title = unsafe {
            let attributes = NSDictionary::<NSString, AnyObject>::from_slices(
                &[NSFontAttributeName, NSForegroundColorAttributeName],
                &[font.as_ref(), color.as_ref()],
            );
            NSAttributedString::initWithString_attributes(
                NSAttributedString::alloc(),
                &NSString::from_str(title),
                Some(&attributes),
            )
        };
        self.button.setAttributedTitle(&title);
        self.button.setState(if on {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
    }
}

// --- Updates ---

/// The version number, which turns into an offer, progress or an error when there is one.
struct UpdateControl {
    slot: Retained<NSView>,
    model: Arc<HubViewModel>,
    shown: RefCell<Option<ShownUpdate>>,
}

struct ShownUpdate {
    updater: UpdaterState,
    language: String,
    app_version: String,
    view: Retained<NSView>,
    /// `view`, if it is a progress ring.
    ring: Option<Retained<IndicatorView>>,
}

impl UpdateControl {
    fn new(mtm: MainThreadMarker, model: &Arc<HubViewModel>) -> Self {
        let slot = theme::plain_view(mtm);
        theme::hug(&slot, REQUIRED);
        theme::resist_compression(&slot, 490.0);
        theme::pin_height(&slot, 24.0);
        Self {
            slot,
            model: model.clone(),
            shown: RefCell::default(),
        }
    }

    fn update(&self, state: &HubState) {
        let mut shown = self.shown.borrow_mut();
        if let Some(shown) = &mut *shown {
            let is_same = shown.updater == state.updater
                && shown.language == state.language
                && shown.app_version == state.app_version;
            if is_same || shown.advance_ring(state) {
                return;
            }
        }
        if let Some(old) = shown.take() {
            old.view.removeFromSuperview();
        }
        let (view, ring) = self.build(state);
        self.slot.addSubview(&view);
        theme::activate([
            view.leadingAnchor()
                .constraintEqualToAnchor(&self.slot.leadingAnchor()),
            view.trailingAnchor()
                .constraintEqualToAnchor(&self.slot.trailingAnchor()),
            view.centerYAnchor()
                .constraintEqualToAnchor(&self.slot.centerYAnchor()),
        ]);
        *shown = Some(ShownUpdate {
            updater: state.updater.clone(),
            language: state.language.clone(),
            app_version: state.app_version.clone(),
            view,
            ring,
        });
    }

    fn build(&self, state: &HubState) -> (Retained<NSView>, Option<Retained<IndicatorView>>) {
        let mtm = self.slot.mtm();
        let model = self.model.clone();
        let view = match &state.updater {
            UpdaterState::Available(release) => {
                let text = state.t_with("menu.updateAvailable", &[("version", &release.version)]);
                let icon = ("arrow.up.circle.fill", 16.0, NSColor::controlAccentColor());
                let button = icon_button(mtm, icon, &text, &text);
                let release = release.clone();
                button.on_click(move || {
                    alert::present_available_update(mtm, &model.host, &release);
                });
                into_view(button)
            }
            UpdaterState::Downloading { version, progress } => {
                let size = NSSize::new(23.0, 15.0);
                let ring = IndicatorView::new(mtm, size, Indicator::ProgressRing(*progress));
                theme::set_tooltip(&ring, Some(&download_tooltip(state, version, *progress)));
                return (Retained::into_super(ring.clone()), Some(ring));
            }
            UpdaterState::Verifying => busy(mtm, &state.t("update.verifying")),
            UpdaterState::Installing => busy(mtm, &state.t("update.installing")),
            UpdaterState::Error(message) => {
                let check = state.t("menu.checkUpdates");
                let spoken = if message.is_empty() { &check } else { message };
                let icon = (
                    "exclamationmark.circle.fill",
                    15.0,
                    NSColor::systemOrangeColor(),
                );
                let button = icon_button(mtm, icon, message, spoken);
                button.on_click(move || model.host.retry_update());
                into_view(button)
            }
            UpdaterState::Idle | UpdaterState::Checking => {
                let button = version_button(mtm, state);
                button.on_click(move || model.host.check_for_updates());
                into_view(button)
            }
        };
        (view, None)
    }
}

impl ShownUpdate {
    /// Moves a ring that is already there. False when something else has to be shown.
    fn advance_ring(&mut self, state: &HubState) -> bool {
        let (Some(ring), UpdaterState::Downloading { version, progress }) =
            (&self.ring, &state.updater)
        else {
            return false;
        };
        ring.set(Indicator::ProgressRing(*progress));
        theme::set_tooltip(ring, Some(&download_tooltip(state, version, *progress)));
        self.updater = state.updater.clone();
        self.language.clone_from(&state.language);
        self.app_version.clone_from(&state.app_version);
        true
    }
}

fn into_view(control: Retained<ActionControl>) -> Retained<NSView> {
    Retained::into_super(Retained::into_super(control))
}

fn download_tooltip(state: &HubState, version: &str, progress: f64) -> String {
    let percent = ((progress * 100.0) as i64).to_string();
    state.t_with(
        "update.downloading",
        &[("version", version), ("pct", &percent)],
    )
}

/// `tint` is kept as it is: with an alpha applied it would no longer follow the appearance.
fn hover_button(
    mtm: MainThreadMarker,
    tint: Retained<NSColor>,
    hover: CGFloat,
) -> Retained<ActionControl> {
    let button = ActionControl::new(mtm);
    button.track_hover();
    button.set_focus_radius(6.0);
    theme::round(&button, 6.0);
    button.set_hover_fill(HoverFill {
        color: tint,
        rest: 0.0,
        hover,
    });
    button
}

fn icon_button(
    mtm: MainThreadMarker,
    (symbol, size, tint): (&str, CGFloat, Retained<NSColor>),
    tooltip: &str,
    spoken: &str,
) -> Retained<ActionControl> {
    let icon = theme::symbol_view(mtm, symbol, size, Weight::Semibold, &tint);
    let button = hover_button(mtm, tint, 0.12);
    button.addSubview(&icon);
    theme::pin_size(&button, 24.0, 22.0);
    theme::pin_center(&icon, &button);
    theme::set_tooltip(&button, Some(tooltip));
    button.set_spoken_label(spoken);
    button
}

fn busy(mtm: MainThreadMarker, tooltip: &str) -> Retained<NSView> {
    let view = theme::plain_view(mtm);
    let spinner = theme::spinner(mtm, NSControlSize::Small);
    theme::spin(&spinner, true);
    view.addSubview(&spinner);
    theme::set_tooltip(&view, Some(tooltip));
    theme::pin_size(&view, 22.0, 22.0);
    theme::pin_center(&spinner, &view);
    view
}

fn version_button(mtm: MainThreadMarker, state: &HubState) -> Retained<ActionControl> {
    let button = hover_button(mtm, NSColor::labelColor(), 0.06);
    let version = format!("v{}", state.app_version);
    let label = theme::label(
        mtm,
        &theme::mono_font(12.0, Weight::Medium),
        &NSColor::secondaryLabelColor(),
    );
    theme::set_text(&label, &version);
    theme::resist_compression(&label, REQUIRED);
    let content = theme::row(mtm, &[&label], 5.0);
    if state.updater == UpdaterState::Checking {
        let spinner = theme::spinner(mtm, NSControlSize::Mini);
        theme::spin(&spinner, true);
        content.addArrangedSubview(&spinner);
    }
    button.addSubview(&content);
    theme::pin_edges(&content, &button, theme::insets(6.0, 2.0));
    button.set_hover_label(&label);
    let check = state.t("menu.checkUpdates");
    theme::set_tooltip(&button, Some(&check));
    button.set_spoken_label(&format!("{version}, {check}"));
    button
}
