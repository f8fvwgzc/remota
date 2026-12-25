//! The popover that changes the direct mode port.

use std::cell::{Cell, OnceCell};
use std::sync::Arc;

use dispatch2::MainThreadBound;
use objc2::rc::{Retained, Weak};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::*;
use objc2_foundation::{NSObject, NSObjectProtocol, NSString};
use remota_core::brand::DEFAULT_DIRECT_PORT;
use remota_core::direct::DirectNetworkConfig;

use crate::controls::{ModernButton, Variant};
use crate::lang::t;
use crate::model::HubViewModel;
use crate::theme::{self, ActionTarget, Weight, font};

pub(crate) struct Ivars {
    model: Arc<HubViewModel>,
    popover: Weak<NSPopover>,
    parts: OnceCell<Parts>,
    /// Set once the popover goes away, so that a late answer does not touch it.
    dismissed: Cell<bool>,
    applying: Cell<bool>,
}

struct Parts {
    field: Retained<NSTextField>,
    apply: Retained<ModernButton>,
    footnote: Retained<NSTextField>,
    /// The field's target, which it does not keep alive.
    _on_return: Retained<ActionTarget>,
}

define_class!(
    // SAFETY: NSViewController has no subclassing requirements, and PortEditor does not implement
    // Drop.
    #[unsafe(super(NSViewController, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    pub(crate) struct PortEditor;

    unsafe impl NSObjectProtocol for PortEditor {}

    impl PortEditor {
        #[unsafe(method(viewWillDisappear))]
        fn view_will_disappear(&self) {
            // SAFETY: calls the overridden method.
            let () = unsafe { msg_send![super(self), viewWillDisappear] };
            self.ivars().dismissed.set(true);
        }
    }
);

impl PortEditor {
    /// Builds the popover, ready to be shown.
    pub fn popover(
        mtm: MainThreadMarker,
        port: u16,
        model: &Arc<HubViewModel>,
    ) -> Retained<NSPopover> {
        let popover = NSPopover::new(mtm);
        popover.setBehavior(NSPopoverBehavior::Transient);
        let this = Self::alloc(mtm).set_ivars(Ivars {
            model: model.clone(),
            popover: Weak::from_retained(&popover),
            parts: OnceCell::new(),
            dismissed: Cell::new(false),
            applying: Cell::new(false),
        });
        // SAFETY: this is NSViewController's designated initialiser; without a nib the view is set
        // right below.
        let editor: Retained<Self> = unsafe {
            msg_send![super(this), initWithNibName: None::<&NSString>, bundle: None::<&NSObject>]
        };
        editor.build(mtm, port);
        popover.setContentViewController(Some(&editor));
        popover
    }

    fn build(&self, mtm: MainThreadMarker, port: u16) {
        let title = theme::label(mtm, &font(12.5, Weight::Semibold), &NSColor::labelColor());
        theme::set_text(&title, &t("direct.portTitle", &[]));

        let field = NSTextField::new(mtm);
        field.setTranslatesAutoresizingMaskIntoConstraints(false);
        field.setBezelStyle(NSTextFieldBezelStyle::RoundedBezel);
        field.setFont(Some(&theme::mono_font(12.5, Weight::Regular)));
        field.setPlaceholderString(Some(&NSString::from_str(&DEFAULT_DIRECT_PORT.to_string())));
        theme::set_text(&field, &port.to_string());
        if let Some(cell) = field.cell() {
            cell.setSendsActionOnEndEditing(false);
        }
        theme::pin_width(&field, 96.0);

        let editor = Weak::from(self);
        let submit = move || {
            if let Some(editor) = editor.load() {
                editor.submit();
            }
        };
        let on_return = ActionTarget::new(mtm, {
            let submit = submit.clone();
            move |_| submit()
        });
        on_return.attach_to(&field);
        let apply = ModernButton::compact(mtm, Variant::Primary);
        apply.set(&t("direct.portApply", &[]), None);
        apply.on_click(submit);

        let input = theme::row(mtm, &[&field, &apply], 8.0);
        let small = font(11.0, Weight::Regular);
        let footnote = theme::wrapping_label(mtm, &small, &NSColor::secondaryLabelColor(), 196.0);
        let content = theme::column(mtm, &[&title, &input, &footnote], 10.0);
        let view = theme::plain_view(mtm);
        view.addSubview(&content);
        theme::pin_width(&view, 224.0);
        theme::pin_edges(&content, &view, theme::insets(14.0, 14.0));
        self.setView(&view);
        let _ = self.ivars().parts.set(Parts {
            field,
            apply,
            footnote,
            _on_return: on_return,
        });
        self.show_error(None);
    }

    fn show_error(&self, error: Option<&str>) {
        let Some(parts) = self.ivars().parts.get() else {
            return;
        };
        let (text, color) = match error {
            Some(error) => (error.to_owned(), NSColor::systemOrangeColor()),
            None => (t("direct.portHint", &[]), NSColor::secondaryLabelColor()),
        };
        theme::set_text(&parts.footnote, &text);
        parts.footnote.setTextColor(Some(&color));
    }

    fn set_applying(&self, applying: bool) {
        self.ivars().applying.set(applying);
        if let Some(parts) = self.ivars().parts.get() {
            parts.apply.setEnabled(!applying);
        }
    }

    fn submit(&self) {
        let Some(parts) = self.ivars().parts.get() else {
            return;
        };
        if self.ivars().applying.get() {
            return;
        }
        let typed = parts.field.stringValue().to_string();
        let valid = typed
            .trim()
            .parse()
            .ok()
            .filter(|port| DirectNetworkConfig::is_valid_port(*port));
        let Some(port) = valid.and_then(|port| u16::try_from(port).ok()) else {
            return self.show_error(Some(&t("direct.portInvalid", &[])));
        };
        self.set_applying(true);
        let editor = MainThreadBound::new(Weak::from(self), self.mtm());
        self.ivars().model.set_direct_port(port, move |error| {
            // INFALLIBLE: the view model answers on the main thread.
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            if let Some(editor) = editor.get(mtm).load() {
                editor.finish(error);
            }
        });
    }

    fn finish(&self, error: Option<String>) {
        self.set_applying(false);
        if self.ivars().dismissed.get() || self.view().window().is_none() {
            return;
        }
        self.show_error(error.as_deref());
        if error.is_none()
            && let Some(popover) = self.ivars().popover.load()
        {
            popover.close();
        }
    }
}
