//! The hub window and what the rest of the app can do with it.

use std::cell::{Cell, OnceCell, RefCell};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use block2::{RcBlock, StackBlock};
use dispatch2::{DispatchQueue, DispatchTime};
use objc2::rc::{Retained, Weak};
use objc2::runtime::ProtocolObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::*;
use objc2_core_foundation::CGFloat;
use objc2_foundation::{
    NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer,
};
use objc2_quartz_core::{CAMediaTimingFunction, kCAMediaTimingFunctionEaseInEaseOut};
use remota_core::brand;

use crate::host::{ErrorReport, HubHost, UpdateRelease};
use crate::hub_view::HubView;
use crate::model::{HubViewModel, Job, Shell};
use crate::theme::{
    INITIAL_HEIGHT, MAX_AUTO_HEIGHT, MAX_MANUAL_HEIGHT, MIN_HEIGHT, TITLEBAR_HEIGHT, WINDOW_WIDTH,
};
use crate::{alert, screen};

const LOCAL_POLL_SECONDS: f64 = 2.0;
const PEER_POLL_SECONDS: f64 = 8.0;

/// The app's main window. It is built when first shown and only hidden when closed.
pub struct Hub {
    mtm: MainThreadMarker,
    host: Arc<dyn HubHost>,
    model: Arc<HubViewModel>,
    window: OnceCell<Retained<HubWindow>>,
}

impl Hub {
    pub fn new(mtm: MainThreadMarker, host: Arc<dyn HubHost>) -> Self {
        let model = HubViewModel::new(host.clone(), Arc::new(MainQueue { host: host.clone() }));
        Self {
            mtm,
            host,
            model,
            window: OnceCell::new(),
        }
    }

    /// Brings the window to the front, along with the app's Dock icon.
    pub fn show(&self, refresh_peers: bool) {
        let window = self.hub_window();
        self.model.refresh_local();
        self.model.notify();
        // Becoming the key window would search again right away.
        window
            .ivars()
            .skip_next_refresh
            .set(!refresh_peers && !window.isKeyWindow());
        screen::set_in_dock(self.mtm, true);
        screen::show(self.mtm, window);
        window.place_traffic_lights();
        window.start_polling();
        if refresh_peers {
            self.model.refresh_peers(false, false);
        }
    }

    /// The window, which is not on screen until `show`.
    pub fn window(&self) -> &NSWindow {
        self.hub_window()
    }

    fn hub_window(&self) -> &HubWindow {
        self.window
            .get_or_init(|| HubWindow::new(self.mtm, &self.model))
    }

    /// Reads the host's status again, for example after a permission or connection changed.
    /// Does nothing until the window was opened for the first time, which reads it anyway.
    pub fn refresh_local(&self) {
        if self.window.get().is_some() {
            self.model.refresh_local();
        }
    }

    /// Looks for devices, first letting Tailscale reconnect unless `skip_sync` is set.
    /// Does nothing until the window was opened for the first time, so that an app started at
    /// login does not search the network for a list nobody sees.
    pub fn refresh_peers(&self, skip_sync: bool) {
        if self.window.get().is_some() {
            self.model.refresh_peers(skip_sync, false);
        }
    }

    /// Shows a spinner on the Connect button of these devices.
    pub fn set_connecting_peers(&self, ids: Vec<String>) {
        self.model.set_connecting_peers(ids);
    }

    /// Marks a device as being viewed from this Mac, before the next search finds out.
    pub fn set_peer_viewing(&self, id: &str, viewing: bool) {
        self.model.set_peer_viewing(id, viewing);
    }

    /// Call after the language or the updater's state changed.
    pub fn rerender(&self) {
        self.model.notify();
    }

    /// Shows an error with a button that copies a prompt for an AI assistant.
    pub fn present_error(&self, report: ErrorReport) {
        alert::report_error(self.mtm, &self.host, report);
    }

    /// Offers to install `release`.
    pub fn present_available_update(&self, release: &UpdateRelease) {
        alert::present_available_update(self.mtm, &self.host, release);
    }
}

/// The real main thread. Alerts may be requested from anywhere.
struct MainQueue {
    host: Arc<dyn HubHost>,
}

impl Shell for MainQueue {
    fn post(&self, job: Job) {
        DispatchQueue::main().exec_async(job);
    }

    fn post_after(&self, delay: Duration, job: Job) {
        let when = DispatchTime::try_from(delay).unwrap_or(DispatchTime::NOW);
        // INFALLIBLE: the main queue accepts any time.
        let _ = DispatchQueue::main().after(when, job);
    }

    fn present_error(&self, report: ErrorReport) {
        let host = self.host.clone();
        self.post(Box::new(move || {
            // INFALLIBLE: the main queue runs on the main thread.
            if let Some(mtm) = MainThreadMarker::new() {
                alert::report_error(mtm, &host, report);
            }
        }));
    }
}

// --- Window ---

pub(crate) struct WindowIvars {
    model: Arc<HubViewModel>,
    view: OnceCell<Rc<HubView>>,
    polling: RefCell<Option<Polling>>,
    /// The user chose a height, which from then on only grows by itself.
    user_resized: Cell<bool>,
    last_target_height: Cell<CGFloat>,
    skip_next_refresh: Cell<bool>,
}

define_class!(
    /// A window that is its own delegate, as tall as its content up to a limit.
    // SAFETY: NSWindow has no subclassing requirements, and HubWindow does not implement Drop.
    #[unsafe(super(NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = WindowIvars]
    pub(crate) struct HubWindow;

    unsafe impl NSObjectProtocol for HubWindow {}

    impl HubWindow {
        #[unsafe(method(layoutIfNeeded))]
        fn layout_if_needed(&self) {
            // SAFETY: calls the overridden method.
            let () = unsafe { msg_send![super(self), layoutIfNeeded] };
            self.place_traffic_lights();
        }
    }

    unsafe impl NSWindowDelegate for HubWindow {
        #[unsafe(method(windowDidResize:))]
        fn did_resize(&self, _notification: &NSNotification) {
            self.place_traffic_lights();
        }

        #[unsafe(method(windowWillStartLiveResize:))]
        fn will_start_live_resize(&self, _notification: &NSNotification) {
            self.ivars().user_resized.set(true);
        }

        #[unsafe(method(windowDidEndLiveResize:))]
        fn did_end_live_resize(&self, _notification: &NSNotification) {
            self.place_traffic_lights();
        }

        #[unsafe(method(windowDidBecomeKey:))]
        fn did_become_key(&self, _notification: &NSNotification) {
            let model = &self.ivars().model;
            model.refresh_local();
            if !self.ivars().skip_next_refresh.replace(false) {
                model.refresh_viewing_peers();
                model.refresh_peers(false, false);
            }
        }

        #[unsafe(method(windowWillClose:))]
        fn will_close(&self, _notification: &NSNotification) {
            self.ivars().polling.take();
            DispatchQueue::main().exec_async(leave_dock_without_windows);
        }
    }
);

/// Hides the Dock icon once no main window is left.
fn leave_dock_without_windows() {
    // INFALLIBLE: this runs on the main queue.
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let has_window = NSApplication::sharedApplication(mtm)
        .windows()
        .iter()
        .any(|window| {
            window.isVisible()
                && window.canBecomeMainWindow()
                && window.downcast_ref::<NSPanel>().is_none()
        });
    if !has_window {
        screen::set_in_dock(mtm, false);
    }
}

impl HubWindow {
    fn new(mtm: MainThreadMarker, model: &Arc<HubViewModel>) -> Retained<Self> {
        let content = NSRect::new(NSPoint::ZERO, NSSize::new(WINDOW_WIDTH, INITIAL_HEIGHT));
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable
            | NSWindowStyleMask::FullSizeContentView;
        let this = Self::alloc(mtm).set_ivars(WindowIvars {
            model: model.clone(),
            view: OnceCell::new(),
            polling: RefCell::default(),
            user_resized: Cell::new(false),
            last_target_height: Cell::new(INITIAL_HEIGHT),
            skip_next_refresh: Cell::new(false),
        });
        // SAFETY: this is NSWindow's designated initialiser, and the window outlives being closed.
        let window: Retained<Self> = unsafe {
            let window: Retained<Self> = msg_send![
                super(this),
                initWithContentRect: content,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ];
            window.setReleasedWhenClosed(false);
            window
        };
        window.configure();
        let this = Weak::from_retained(&window);
        let view = HubView::new(mtm, model, move |height| {
            // The first height is applied below, once the window is in place.
            if let Some(window) = this
                .load()
                .filter(|window| window.ivars().view.get().is_some())
            {
                window.fit_height(height);
            }
        });
        window.setContentView(Some(&view.root));
        window.center();
        window.place_traffic_lights();
        window.fit_height(view.natural_height());
        let _ = window.ivars().view.set(view);
        window
    }

    fn configure(&self) {
        self.setTitle(&NSString::from_str(brand::APP_NAME));
        self.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        self.setTitlebarAppearsTransparent(true);
        self.setTitlebarSeparatorStyle(NSTitlebarSeparatorStyle::None);
        self.setCollectionBehavior(
            self.collectionBehavior() | NSWindowCollectionBehavior::FullScreenNone,
        );
        self.setMovableByWindowBackground(true);
        self.setContentMinSize(NSSize::new(WINDOW_WIDTH, MIN_HEIGHT));
        self.setContentMaxSize(NSSize::new(WINDOW_WIDTH, MAX_MANUAL_HEIGHT));
        self.setDelegate(Some(ProtocolObject::from_ref(self)));
    }

    /// Centres the close, minimise and zoom buttons in the header, which is taller than AppKit's.
    fn place_traffic_lights(&self) {
        const CENTER_FROM_TOP: CGFloat = 24.0;
        self.grow_titlebar();
        let buttons = [
            (NSWindowButton::CloseButton, 18.0),
            (NSWindowButton::MiniaturizeButton, 38.0),
            (NSWindowButton::ZoomButton, 58.0),
        ];
        for (button, x) in buttons {
            let Some(button) = self.standardWindowButton(button) else {
                continue;
            };
            // SAFETY: the button keeps no strong reference, but the window owns both views.
            let Some(parent) = (unsafe { button.superview() }) else {
                continue;
            };
            let height = button.frame().size.height;
            let top = CENTER_FROM_TOP - height * 0.5;
            let y = if parent.isFlipped() {
                top
            } else {
                (parent.bounds().size.height - top - height).max(2.0)
            };
            button.setFrameOrigin(NSPoint::new(x, y));
        }
    }

    fn grow_titlebar(&self) {
        let Some(close) = self.standardWindowButton(NSWindowButton::CloseButton) else {
            return;
        };
        // SAFETY: the window owns all of these views.
        let Some(titlebar) = (unsafe { close.superview() }) else {
            return;
        };
        // SAFETY: as above.
        let Some(container) = (unsafe { titlebar.superview() }) else {
            return;
        };
        let mut frame = container.frame();
        let missing = TITLEBAR_HEIGHT - frame.size.height;
        if missing <= 0.0 {
            return;
        }
        // SAFETY: as above.
        let is_flipped = unsafe { container.superview() }.is_some_and(|parent| parent.isFlipped());
        if !is_flipped {
            frame.origin.y -= missing;
        }
        frame.size.height = TITLEBAR_HEIGHT;
        container.setFrame(frame);
        titlebar.setFrame(container.bounds());
    }

    /// Follows the content's height within limits, keeping the top edge in place.
    fn fit_height(&self, desired: CGFloat) {
        let screen_height = self
            .screen()
            .map_or(760.0, |screen| screen.visibleFrame().size.height);
        let max_height = MAX_AUTO_HEIGHT.min((screen_height - 48.0).max(INITIAL_HEIGHT));
        let height = desired.ceil().max(MIN_HEIGHT).min(max_height);
        let old = self.frame();
        let current = self.contentRectForFrameRect(old).size.height;
        let last = &self.ivars().last_target_height;
        if (self.ivars().user_resized.get() && height < current)
            || (height - current).abs() < 2.0
            || (height - last.get()).abs() < 1.0
        {
            return;
        }
        last.set(height);

        let content = NSRect::new(NSPoint::ZERO, NSSize::new(old.size.width, height));
        let mut frame = old;
        frame.size.height = self.frameRectForContentRect(content).size.height;
        frame.origin.y = old.max().y - frame.size.height;
        if !self.isVisible() {
            return self.setFrame_display(frame, true);
        }
        NSAnimationContext::runAnimationGroup(&StackBlock::new(
            |context: NonNull<NSAnimationContext>| {
                // SAFETY: AppKit passes a valid context, and the static is a constant.
                let (context, curve) =
                    unsafe { (context.as_ref(), kCAMediaTimingFunctionEaseInEaseOut) };
                context.setDuration(0.22);
                context.setTimingFunction(Some(&CAMediaTimingFunction::functionWithName(curve)));
                self.animator().setFrame_display(frame, true);
            },
        ));
    }

    fn start_polling(&self) {
        let model = &self.ivars().model;
        let timers = [
            repeat(LOCAL_POLL_SECONDS, model, HubViewModel::refresh_local),
            repeat(PEER_POLL_SECONDS, model, |model| {
                model.refresh_peers(false, true)
            }),
        ];
        self.ivars().polling.replace(Some(Polling(timers)));
    }
}

/// The run loop keeps timers alive, so they have to be told when the window is gone.
struct Polling([Retained<NSTimer>; 2]);

impl Drop for Polling {
    fn drop(&mut self) {
        self.0.iter().for_each(|timer| timer.invalidate());
    }
}

fn repeat(seconds: f64, model: &Arc<HubViewModel>, job: fn(&HubViewModel)) -> Retained<NSTimer> {
    let model = Arc::downgrade(model);
    let tick = RcBlock::new(move |_timer: NonNull<NSTimer>| {
        if let Some(model) = model.upgrade() {
            job(&model);
        }
    });
    // SAFETY: the block runs on this thread's run loop, the main one.
    unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(seconds, true, &tick) }
}
