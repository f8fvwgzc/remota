//! Alerts that float above other windows without blocking the app.

use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::*;
use objc2_foundation::{NSNotificationCenter, NSString};

use crate::host::{ErrorReport, HubHost, UpdateRelease, UpdaterState};
use crate::lang::t;
use crate::theme::ActionTarget;
use crate::{screen, troubleshoot};

/// Which button closed an alert, counting from 0. `None` if its window was closed some other way.
pub type Choice = Option<usize>;

/// Handles a click itself and keeps the alert open when it returns true.
type ButtonHook = Rc<dyn Fn(usize, &NSButton) -> bool>;

type CloseHook = Box<dyn FnOnce(Choice)>;

struct OpenAlert {
    tag: String,
    alert: Retained<NSAlert>,
    on_button: RefCell<Option<ButtonHook>>,
    /// Taken when the alert closes.
    on_close: RefCell<Option<CloseHook>>,
    /// The buttons' target and the window's observer, which neither of them keeps alive.
    targets: OnceCell<[Retained<ActionTarget>; 2]>,
}

thread_local! {
    /// Only ever used on the main thread.
    static OPEN: RefCell<Vec<Rc<OpenAlert>>> = const { RefCell::new(Vec::new()) };
}

fn find(tag: &str) -> Option<Rc<OpenAlert>> {
    OPEN.with_borrow(|open| open.iter().find(|alert| alert.tag == tag).cloned())
}

/// A button's title and the key that presses it, if any.
pub type Button<'a> = (&'a str, Option<&'a str>);

pub const RETURN_KEY: &str = "\r";
pub const ESCAPE_KEY: &str = "\u{1b}";

/// Shows an alert unless one with the same `tag` is open, which then comes to the front instead.
/// `on_close` runs on the main thread with the button that was clicked.
pub fn present(
    mtm: MainThreadMarker,
    tag: &str,
    style: NSAlertStyle,
    [title, body]: [&str; 2],
    buttons: &[Button<'_>],
    on_close: impl FnOnce(Choice) + 'static,
) {
    match find(tag) {
        Some(open) => screen::show(mtm, &open.alert.window()),
        None => show(
            mtm,
            build(mtm, tag, style, [title, body], buttons, on_close),
        ),
    }
}

/// Shows an error with a "Copy for AI" button, which hands the prompt to `copy`.
/// A report with the tag of an open alert replaces its contents.
pub fn present_error(mtm: MainThreadMarker, report: ErrorReport, copy: impl Fn(&str) + 'static) {
    let texts = [report.title.as_str(), report.summary.as_str()];
    let copy_title = t("ai.copy", &[]);
    if let Some(open) = find(report.tag) {
        set_texts(&open.alert, texts);
        if let Some(button) = open.alert.buttons().iter().nth(1) {
            button.setTitle(&NSString::from_str(&copy_title));
            button.setEnabled(true);
        }
        open.on_button
            .replace(Some(copy_button(&open.alert, report, copy)));
        open.alert.layout();
        return screen::show(mtm, &open.alert.window());
    }
    let ok = t("update.ok", &[]);
    let buttons = [(ok.as_str(), Some(RETURN_KEY)), (copy_title.as_str(), None)];
    let open = build(
        mtm,
        report.tag,
        NSAlertStyle::Warning,
        texts,
        &buttons,
        |_| {},
    );
    open.on_button
        .replace(Some(copy_button(&open.alert, report, copy)));
    show(mtm, open);
}

/// [`present_error`] with the host's clipboard.
pub(crate) fn report_error(mtm: MainThreadMarker, host: &Arc<dyn HubHost>, report: ErrorReport) {
    let host = host.clone();
    present_error(mtm, report, move |prompt| host.copy_text(prompt));
}

/// Offers `release`, and installs it if it is still the one on offer when the user agrees.
pub(crate) fn present_available_update(
    mtm: MainThreadMarker,
    host: &Arc<dyn HubHost>,
    release: &UpdateRelease,
) {
    let title = t("update.availableTitle", &[("version", &release.version)]);
    let (now, later) = (t("update.now", &[]), t("update.later", &[]));
    let buttons = [
        (now.as_str(), Some(RETURN_KEY)),
        (later.as_str(), Some(ESCAPE_KEY)),
    ];
    let (host, release) = (host.clone(), release.clone());
    let texts = [title.as_str(), &release.notes.clone()];
    present(
        mtm,
        "update-available",
        NSAlertStyle::Informational,
        texts,
        &buttons,
        move |choice| {
            if choice == Some(0) && host.updater_state() == UpdaterState::Available(release.clone())
            {
                host.install_update(&release);
            }
        },
    );
}

fn copy_button(
    alert: &Retained<NSAlert>,
    report: ErrorReport,
    copy: impl Fn(&str) + 'static,
) -> ButtonHook {
    let alert = objc2::rc::Weak::from_retained(alert);
    Rc::new(move |index, button| {
        if index != 1 {
            return false;
        }
        copy(&troubleshoot::prompt(
            &report.context,
            &report.raw_error,
            &report.status,
        ));
        if let Some(alert) = alert.load() {
            alert.setInformativeText(&NSString::from_str(&t("ai.copied", &[])));
        }
        button.setTitle(&NSString::from_str(&t("share.copied", &[])));
        button.setEnabled(false);
        true
    })
}

fn set_texts(alert: &NSAlert, [title, body]: [&str; 2]) {
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(body));
}

fn build(
    mtm: MainThreadMarker,
    tag: &str,
    style: NSAlertStyle,
    texts: [&str; 2],
    buttons: &[Button<'_>],
    on_close: impl FnOnce(Choice) + 'static,
) -> Rc<OpenAlert> {
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(style);
    set_texts(&alert, texts);
    for (title, key) in buttons {
        let button = alert.addButtonWithTitle(&NSString::from_str(title));
        if let Some(key) = key {
            button.setKeyEquivalent(&NSString::from_str(key));
        }
    }
    alert.layout();

    let open = Rc::new(OpenAlert {
        tag: tag.to_owned(),
        alert,
        on_button: RefCell::default(),
        on_close: RefCell::new(Some(Box::new(on_close))),
        targets: OnceCell::new(),
    });
    let on_click = {
        let open = Rc::downgrade(&open);
        ActionTarget::new(mtm, move |sender| {
            if let (Some(open), Some(button)) = (open.upgrade(), sender.downcast_ref::<NSButton>())
            {
                open.click(button);
            }
        })
    };
    let on_window_close = {
        let open = Rc::downgrade(&open);
        ActionTarget::new(mtm, move |_| {
            if let Some(open) = open.upgrade() {
                open.finish(None);
            }
        })
    };
    for button in open.alert.buttons().iter() {
        on_click.attach_to(&button);
    }
    // SAFETY: `fire:` takes the notification, and the center forgets observers that go away.
    unsafe {
        NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
            &on_window_close,
            sel!(fire:),
            Some(NSWindowWillCloseNotification),
            Some(&open.alert.window()),
        );
    }
    let _ = open.targets.set([on_click, on_window_close]);
    open
}

fn show(mtm: MainThreadMarker, open: Rc<OpenAlert>) {
    let window = open.alert.window();
    // SAFETY: the alert keeps its window alive.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setLevel(NSFloatingWindowLevel);
    window.center();
    OPEN.with_borrow_mut(|all| all.push(open));
    screen::show(mtm, &window);
}

impl OpenAlert {
    fn click(&self, button: &NSButton) {
        let index = self
            .alert
            .buttons()
            .iter()
            .position(|other| std::ptr::eq(&*other, button));
        let hook = self.on_button.borrow().clone();
        if let (Some(index), Some(hook)) = (index, hook)
            && hook(index, button)
        {
            return self.alert.window().layoutIfNeeded();
        }
        self.finish(index);
    }

    fn finish(&self, choice: Choice) {
        let Some(on_close) = self.on_close.take() else {
            return;
        };
        if choice.is_some() {
            self.alert.window().orderOut(None);
        }
        let closed = OPEN.with_borrow_mut(|open| {
            let index = open.iter().position(|alert| std::ptr::eq(&**alert, self))?;
            Some(open.remove(index))
        });
        on_close(choice);
        // AppKit may still be busy with the button that was clicked.
        if let Some(closed) = closed {
            let later = MainThreadBound::new(closed, self.alert.mtm());
            DispatchQueue::main().exec_async(move || drop(later));
        }
    }
}
