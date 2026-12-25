//! A real AppKit drag, started from an invisible window by a synthetic mouse press on it.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dispatch2::MainThreadBound;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSDragOperation, NSDraggingContext, NSDraggingFormation,
    NSDraggingItem, NSDraggingSession, NSDraggingSource, NSEvent, NSPanel, NSStatusWindowLevel,
    NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGDisplayBounds, CGEvent, CGEventField, CGEventType, CGMainDisplayID};
use objc2_foundation::{NSArray, NSPoint};
use parking_lot::{Condvar, Mutex};
use remota_core::traits::DisplayId;

use super::drag::{
    Cancel, DragActions, DragGeometry, DragHost, DragRun, DragTiming, DropOutcome, Settled,
    run_drag,
};
use super::events::{self, EventSource, KEY_ESCAPE};
use super::paths;
use crate::main_thread::{run_async, run_sync};

const MAX_START_WAIT: Duration = Duration::from_millis(350);

// ---------------------------------------------------------------------------------------------
// Progress

#[derive(Default)]
struct Progress {
    started: bool,
    ended: Option<NSDragOperation>,
    when_ended: Vec<Settled>,
}

/// Carries what AppKit reports on the main thread to the thread that moves the pointer.
#[derive(Default)]
struct Session {
    progress: Mutex<Progress>,
    changed: Condvar,
}

impl Session {
    fn mark_started(&self) {
        self.progress.lock().started = true;
        self.changed.notify_all();
    }

    fn mark_ended(&self, operation: NSDragOperation) {
        let mut progress = self.progress.lock();
        if progress.ended.is_some() {
            return;
        }
        progress.ended = Some(operation);
        let when_ended = std::mem::take(&mut progress.when_ended);
        drop(progress);
        self.changed.notify_all();
        for settled in when_ended {
            settled();
        }
    }

    /// Calls back when the drag ends, or at once if it already has.
    fn when_ended(&self, settled: Settled) {
        let mut progress = self.progress.lock();
        if progress.ended.is_none() {
            progress.when_ended.push(settled);
            return;
        }
        drop(progress);
        settled();
    }

    fn wait<R>(&self, timeout: Duration, read: impl Fn(&Progress) -> Option<R>) -> Option<R> {
        let deadline = Instant::now() + timeout;
        let mut progress = self.progress.lock();
        loop {
            if let Some(result) = read(&progress) {
                return Some(result);
            }
            if self.changed.wait_until(&mut progress, deadline).timed_out() {
                return read(&progress);
            }
        }
    }

    fn wait_for_start(&self, timeout: Duration) -> bool {
        self.wait(timeout, |progress| progress.started.then_some(()))
            .is_some()
    }

    fn wait_for_end(&self, timeout: Duration) -> Option<NSDragOperation> {
        self.wait(timeout, |progress| progress.ended)
    }

    fn is_running(&self) -> bool {
        let progress = self.progress.lock();
        progress.started && progress.ended.is_none()
    }
}

/// While the system still has the drag, a refusal is not final.
fn settle_outcome(outcome: DropOutcome, still_running: bool) -> DropOutcome {
    match outcome {
        DropOutcome::Cancelled => DropOutcome::Cancelled,
        _ if still_running => DropOutcome::Indeterminate,
        outcome => outcome,
    }
}

/// Returns whether the system still has the drag. Decided on the main thread, where drags start, so
/// that none can start between looking and closing.
fn close_unless_running(session: &Session, close: impl FnOnce(MainThreadMarker) + Send) -> bool {
    run_sync(|mtm| {
        let running = session.is_running();
        if !running {
            close(mtm);
        }
        running
    })
}

// ---------------------------------------------------------------------------------------------
// The invisible window

define_class!(
    // SAFETY: `NSPanel` may be subclassed, and the overrides only answer questions.
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[name = "RemotaDragPanel"]
    struct DragPanel;

    impl DragPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            false
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            false
        }
    }
);

struct DragSource {
    files: Vec<PathBuf>,
    session: RefCell<Option<Arc<Session>>>,
    started: Cell<bool>,
}

define_class!(
    // SAFETY: `NSView` may be subclassed, and nothing here breaks what it promises.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "RemotaDragSourceView"]
    #[ivars = DragSource]
    struct DragSourceView;

    impl DragSourceView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.start_drag(event);
        }
    }

    // SAFETY: `NSObjectProtocol` has no safety requirements.
    unsafe impl NSObjectProtocol for DragSourceView {}

    // SAFETY: the methods have the signatures the protocol asks for.
    unsafe impl NSDraggingSource for DragSourceView {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operations(&self, _session: &NSDraggingSession, _context: NSDraggingContext) -> NSDragOperation {
            NSDragOperation::Copy | NSDragOperation::Generic
        }

        #[unsafe(method(ignoreModifierKeysForDraggingSession:))]
        fn ignores_modifier_keys(&self, _session: &NSDraggingSession) -> bool {
            true
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, _point: NSPoint, operation: NSDragOperation) {
            if let Some(session) = self.session() {
                session.mark_ended(operation);
            }
        }
    }
);

impl DragSourceView {
    fn new(
        mtm: MainThreadMarker,
        size: CGSize,
        files: &[PathBuf],
        session: Arc<Session>,
    ) -> Retained<Self> {
        let ivars = DragSource {
            files: files.to_vec(),
            session: Some(session).into(),
            started: Cell::new(false),
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        let frame = CGRect {
            origin: CGPoint::ZERO,
            size,
        };
        // SAFETY: the designated initializer of `NSView`.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    /// Cloned out of the cell, so that a callback may let go of the session.
    fn session(&self) -> Option<Arc<Session>> {
        self.ivars().session.borrow().clone()
    }

    fn start_drag(&self, event: &NSEvent) {
        if self.ivars().started.replace(true) {
            return;
        }
        let items: Vec<_> = self
            .ivars()
            .files
            .iter()
            .filter_map(|file| dragging_item(file))
            .collect();
        let source = ProtocolObject::from_ref(self);
        let items = NSArray::from_retained_slice(&items);
        let session = self.beginDraggingSessionWithItems_event_source(&items, event, source);
        session.setAnimatesToStartingPositionsOnCancelOrFail(false);
        session.setDraggingFormation(NSDraggingFormation::None);
        // Out of the way, so that the drag can land on whatever is below.
        if let Some(window) = self.window() {
            window.setIgnoresMouseEvents(true);
            window.orderOut(None);
        }
        if let Some(session) = self.session() {
            session.mark_started();
        }
    }
}

fn dragging_item(file: &Path) -> Option<Retained<NSDraggingItem>> {
    let url = paths::file_url(&file.to_string_lossy())?;
    let item = NSDraggingItem::initWithPasteboardWriter(
        NSDraggingItem::alloc(),
        ProtocolObject::from_ref(&*url),
    );
    let frame = CGRect {
        origin: CGPoint::ZERO,
        size: CGSize {
            width: 16.0,
            height: 16.0,
        },
    };
    // SAFETY: no contents, so there is no type to get wrong.
    unsafe { item.setDraggingFrame_contents(frame, None) };
    Some(item)
}

struct DragWindow {
    panel: Retained<DragPanel>,
    view: Retained<DragSourceView>,
}

impl DragWindow {
    fn open(
        mtm: MainThreadMarker,
        frame: CGRect,
        files: &[PathBuf],
        session: Arc<Session>,
    ) -> Self {
        let this = DragPanel::alloc(mtm).set_ivars(());
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        // SAFETY: the designated initializer of `NSPanel`.
        let panel: Retained<DragPanel> = unsafe {
            msg_send![
                super(this),
                initWithContentRect: frame,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(false);
        panel.setLevel(NSStatusWindowLevel);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        // SAFETY: we own the panel and release it ourselves.
        unsafe { panel.setReleasedWhenClosed(false) };
        // Said explicitly, because AppKit lets clicks through transparent windows.
        panel.setIgnoresMouseEvents(false);
        let view = DragSourceView::new(mtm, frame.size, files, session);
        panel.setContentView(Some(&view));
        panel.orderFrontRegardless();
        Self { panel, view }
    }

    fn close(&self) {
        self.view.ivars().session.take();
        self.panel.setIgnoresMouseEvents(true);
        self.panel.orderOut(None);
        self.panel.close();
    }
}

// ---------------------------------------------------------------------------------------------
// The drag

struct LiveActions<'a> {
    source: EventSource,
    /// Made in advance, so that the button can be released even when no event can be made later.
    release: CFRetained<CGEvent>,
    session: &'a Session,
    timeout: Duration,
}

impl DragActions for LiveActions<'_> {
    fn post_mouse(&mut self, kind: CGEventType, at: CGPoint, previous: Option<CGPoint>) -> bool {
        let Some(event) = self.source.mouse(kind, at) else {
            if kind != CGEventType::LeftMouseUp {
                return false;
            }
            CGEvent::set_location(Some(&self.release), at);
            events::post(&self.release);
            return true;
        };
        match (kind, previous) {
            (CGEventType::LeftMouseDown | CGEventType::LeftMouseUp, _) => {
                events::set_field(&event, CGEventField::MouseEventClickState, 1);
            }
            (CGEventType::LeftMouseDragged, Some(previous)) => {
                events::set_field(
                    &event,
                    CGEventField::MouseEventDeltaX,
                    (at.x - previous.x).round() as i64,
                );
                events::set_field(
                    &event,
                    CGEventField::MouseEventDeltaY,
                    (at.y - previous.y).round() as i64,
                );
            }
            _ => {}
        }
        events::post(&event);
        true
    }

    fn press_escape(&mut self) {
        for down in [true, false] {
            if let Some(event) = self.source.key(KEY_ESCAPE, down) {
                events::post(&event);
            }
        }
    }

    fn wait_for_start(&mut self) -> bool {
        self.session
            .wait_for_start(self.timeout.min(MAX_START_WAIT))
    }

    fn wait_for_end(&mut self) -> Option<NSDragOperation> {
        self.session.wait_for_end(self.timeout)
    }
}

/// Drags on the real desktop. Must be called off the main thread, which has to be free to handle
/// the events.
pub struct LiveDragHost;

impl DragHost for LiveDragHost {
    fn may_post_events(&self) -> bool {
        events::may_post()
    }

    fn display_bounds(&self, display: DisplayId) -> CGRect {
        CGDisplayBounds(display)
    }

    fn primary_display_height(&self) -> f64 {
        CGDisplayBounds(CGMainDisplayID()).size.height
    }

    fn drag(
        &self,
        files: &[PathBuf],
        geometry: &DragGeometry,
        timeout: Duration,
        cancel: &Cancel,
    ) -> DragRun {
        let source = EventSource::new();
        let Some(release) = source.mouse(CGEventType::LeftMouseUp, geometry.start) else {
            return DragRun::over(DropOutcome::Rejected);
        };
        events::set_field(&release, CGEventField::MouseEventClickState, 1);

        let session = Arc::new(Session::default());
        let window = run_sync(|mtm| {
            let window =
                autoreleasepool(|_| DragWindow::open(mtm, geometry.panel, files, session.clone()));
            Arc::new(MainThreadBound::new(window, mtm))
        });
        let mut actions = LiveActions {
            source,
            release,
            session: &session,
            timeout,
        };
        let outcome = run_drag(&mut actions, geometry, DragTiming::default(), cancel);

        let still_running = close_unless_running(&session, |mtm| window.get(mtm).close());
        let outcome = settle_outcome(outcome, still_running);
        if !still_running {
            return DragRun::over(outcome);
        }
        // The hidden window has to outlive the drag that started from it.
        let when_settled = move |settled: Settled| {
            session.when_ended(Box::new(move || {
                // Not right here: this may be running inside a method of the view being closed.
                run_async(move |mtm| {
                    window.get(mtm).close();
                    settled();
                });
            }));
        };
        DragRun {
            outcome,
            when_settled: Some(Box::new(when_settled)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;

    use objc2::ClassType;

    use super::*;

    /// Registering a class checks every method against its superclass and protocols. No window is
    /// opened.
    #[test]
    fn classes_are_well_formed() {
        assert_eq!(DragPanel::class().superclass(), Some(NSPanel::class()));
        let view = DragSourceView::class();
        assert_eq!(view.superclass(), Some(NSView::class()));
        assert!(
            view.conforms_to(<dyn NSDraggingSource as objc2::ProtocolType>::protocol().unwrap())
        );
    }

    #[test]
    fn an_unfinished_drag_is_not_a_refusal() {
        use DropOutcome::*;
        for (outcome, running, expected) in [
            (Rejected, true, Indeterminate),
            (Dropped, true, Indeterminate),
            (Cancelled, true, Cancelled),
            (Rejected, false, Rejected),
            (Dropped, false, Dropped),
            (Indeterminate, false, Indeterminate),
        ] {
            assert_eq!(settle_outcome(outcome, running), expected);
        }
    }

    /// The press can be handled just after the wait for it timed out, when the main thread was busy.
    #[test]
    fn a_drag_that_starts_late_is_not_taken_for_a_refusal() {
        let session = Session::default();
        let closed = AtomicBool::new(false);
        let (busy, main_is_busy) = mpsc::channel();
        let still_running = thread::scope(|scope| {
            scope.spawn(|| {
                run_sync(|_| {
                    busy.send(()).unwrap();
                    thread::sleep(Duration::from_millis(50));
                    session.mark_started();
                });
            });
            main_is_busy.recv().unwrap();
            close_unless_running(&session, |_| closed.store(true, Ordering::SeqCst))
        });
        assert!(still_running, "pasting now could deliver the files twice");
        assert!(!closed.into_inner(), "the drag still needs its window");
    }

    #[test]
    fn progress_is_passed_between_threads() {
        let session = Arc::new(Session::default());
        assert!(!session.wait_for_start(Duration::from_millis(1)) && !session.is_running());
        let reporter = {
            let session = session.clone();
            thread::spawn(move || {
                session.mark_started();
                thread::sleep(Duration::from_millis(5));
                session.mark_ended(NSDragOperation::Copy);
                session.mark_ended(NSDragOperation::None);
            })
        };
        let long = Duration::from_secs(10);
        assert!(session.wait_for_start(long));
        assert_eq!(session.wait_for_end(long), Some(NSDragOperation::Copy));
        reporter.join().unwrap();
        assert_eq!(
            session.wait_for_end(Duration::ZERO),
            Some(NSDragOperation::Copy)
        );
        assert!(!session.is_running());
    }

    #[test]
    fn everyone_waiting_for_the_end_is_told_once() {
        let session = Session::default();
        let told = Arc::new(AtomicUsize::new(0));
        let tell = || -> Settled {
            let told = told.clone();
            Box::new(move || {
                told.fetch_add(1, Ordering::SeqCst);
            })
        };
        session.mark_started();
        assert!(session.is_running());
        session.when_ended(tell());
        assert_eq!(told.load(Ordering::SeqCst), 0);
        session.mark_ended(NSDragOperation::None);
        session.mark_ended(NSDragOperation::None);
        assert_eq!(told.load(Ordering::SeqCst), 1);
        session.when_ended(tell());
        assert_eq!(told.load(Ordering::SeqCst), 2);
    }
}
