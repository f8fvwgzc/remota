//! Drops files natively: starts a real drag at a point near the target and moves it there.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use objc2_app_kit::NSDragOperation;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGEventType;
use parking_lot::{Condvar, Mutex};
use remota_core::traits::{ClipboardFile, DisplayId, DropPoint, DropResult};

const DRAG_TIMEOUT: Duration = Duration::from_millis(1500);
const DRAG_STEPS: u32 = 6;
const START_OFFSET: f64 = 24.0;
const PANEL_SIZE: f64 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropOutcome {
    Dropped,
    /// Definitely not accepted, so pasting instead cannot deliver the files twice.
    Rejected,
    Cancelled,
    /// The drag was released, but the target has not answered yet.
    Indeterminate,
}

/// Interrupts drags, for example because the app is quitting. Cannot be undone.
#[derive(Default)]
pub struct Cancel {
    cancelled: Mutex<bool>,
    changed: Condvar,
}

impl Cancel {
    pub fn cancel(&self) {
        *self.cancelled.lock() = true;
        self.changed.notify_all();
    }

    pub fn is_cancelled(&self) -> bool {
        *self.cancelled.lock()
    }

    /// Sleeps, but not past a cancellation. Returns whether there was one.
    fn sleep(&self, time: Duration) -> bool {
        let mut cancelled = self.cancelled.lock();
        self.changed
            .wait_while_for(&mut cancelled, |cancelled| !*cancelled, time);
        *cancelled
    }
}

// ---------------------------------------------------------------------------------------------
// Geometry

#[derive(Debug, Clone, PartialEq)]
pub struct DragGeometry {
    pub target: CGPoint,
    pub start: CGPoint,
    pub steps: Vec<CGPoint>,
    /// Where the invisible window the drag starts from goes, in AppKit's bottom-up coordinates.
    pub panel: CGRect,
}

impl DragGeometry {
    /// Plans a drag to a point of a display, both axes 0 to 1, staying inside the display.
    pub fn new(x: f64, y: f64, display: CGRect, primary_height: f64, steps: u32) -> Self {
        let size = CGSize {
            width: PANEL_SIZE,
            height: PANEL_SIZE,
        };
        if display.size.width <= 0.0 || display.size.height <= 0.0 {
            let panel = CGRect {
                origin: CGPoint::ZERO,
                size,
            };
            return Self {
                target: CGPoint::ZERO,
                start: CGPoint::ZERO,
                steps: vec![CGPoint::ZERO],
                panel,
            };
        }
        let (target_x, start_x) = plan_axis(x, display.origin.x, display.size.width);
        let (target_y, start_y) = plan_axis(y, display.origin.y, display.size.height);
        let steps = steps.max(1);
        let path = (1..=steps).map(|step| {
            let t = f64::from(step) / f64::from(steps);
            CGPoint {
                x: start_x + (target_x - start_x) * t,
                y: start_y + (target_y - start_y) * t,
            }
        });
        let origin = CGPoint {
            x: start_x - PANEL_SIZE / 2.0,
            y: primary_height - start_y - PANEL_SIZE / 2.0,
        };
        Self {
            target: CGPoint {
                x: target_x,
                y: target_y,
            },
            start: CGPoint {
                x: start_x,
                y: start_y,
            },
            steps: path.collect(),
            panel: CGRect { origin, size },
        }
    }
}

/// Target and start on one axis. The start is a little before the target, or after it when there
/// is no room.
fn plan_axis(position: f64, origin: f64, length: f64) -> (f64, f64) {
    let (end, middle) = (origin + length, origin + length / 2.0);
    let wanted = origin + position.clamp(0.0, 1.0) * length;
    let target = if length > 2.0 {
        wanted.min(end - 1.0).max(origin + 1.0)
    } else {
        middle
    };
    let margin = PANEL_SIZE / 2.0;
    if length <= 2.0 * margin {
        return (target, middle);
    }
    let has_room = target - origin >= START_OFFSET + margin;
    let start = if has_room {
        target - START_OFFSET
    } else {
        target + START_OFFSET
    };
    (target, start.min(end - margin).max(origin + margin))
}

// ---------------------------------------------------------------------------------------------
// The sequence of events

/// What the drag does to the desktop, so that the order of events can be tested without one.
pub trait DragActions {
    /// `previous` is the last position while dragging. Returns whether the event was posted.
    fn post_mouse(&mut self, kind: CGEventType, at: CGPoint, previous: Option<CGPoint>) -> bool;
    fn press_escape(&mut self);
    fn wait_for_start(&mut self) -> bool;
    /// `None` when the drag has not ended in time.
    fn wait_for_end(&mut self) -> Option<NSDragOperation>;
}

#[derive(Debug, Clone, Copy)]
pub struct DragTiming {
    pub before_press: Duration,
    pub between_steps: Duration,
    pub before_release: Duration,
}

impl Default for DragTiming {
    fn default() -> Self {
        Self {
            before_press: Duration::from_millis(15),
            between_steps: Duration::from_millis(12),
            before_release: Duration::from_millis(40),
        }
    }
}

struct Pointer {
    at: CGPoint,
    is_down: bool,
}

/// Presses, drags and releases. The button is always released again, whatever goes wrong.
pub fn run_drag(
    actions: &mut impl DragActions,
    geometry: &DragGeometry,
    timing: DragTiming,
    cancel: &Cancel,
) -> DropOutcome {
    let mut pointer = Pointer {
        at: geometry.start,
        is_down: false,
    };
    let outcome = drag_to_target(actions, geometry, timing, cancel, &mut pointer);
    if pointer.is_down {
        let cancelled = cancel.is_cancelled();
        if cancelled {
            actions.press_escape();
        }
        // Away from the target, so that this release drops nothing on it.
        let at = if cancelled || pointer.at == geometry.target {
            geometry.start
        } else {
            pointer.at
        };
        actions.post_mouse(CGEventType::LeftMouseUp, at, None);
    }
    outcome
}

fn drag_to_target(
    actions: &mut impl DragActions,
    geometry: &DragGeometry,
    timing: DragTiming,
    cancel: &Cancel,
    pointer: &mut Pointer,
) -> DropOutcome {
    use DropOutcome::{Cancelled, Dropped, Indeterminate, Rejected};

    if cancel.is_cancelled() {
        return Cancelled;
    }
    if !actions.post_mouse(CGEventType::MouseMoved, geometry.start, None) {
        return Rejected;
    }
    if cancel.sleep(timing.before_press) {
        return Cancelled;
    }
    if !actions.post_mouse(CGEventType::LeftMouseDown, geometry.start, None) {
        return Rejected;
    }
    pointer.is_down = true;
    let started = actions.wait_for_start();
    if cancel.is_cancelled() {
        return Cancelled;
    }
    if !started {
        return Rejected;
    }
    for &step in &geometry.steps {
        let previous = std::mem::replace(&mut pointer.at, step);
        // A lost step is harmless; the next one still moves towards the target.
        actions.post_mouse(CGEventType::LeftMouseDragged, step, Some(previous));
        if cancel.sleep(timing.between_steps) {
            return Cancelled;
        }
    }
    if cancel.sleep(timing.before_release) {
        return Cancelled;
    }
    pointer.at = geometry.target;
    if !actions.post_mouse(CGEventType::LeftMouseUp, geometry.target, None) {
        return Indeterminate;
    }
    pointer.is_down = false;
    match actions.wait_for_end() {
        None => Indeterminate,
        Some(operation) if operation.is_empty() => Rejected,
        Some(_) => Dropped,
    }
}

// ---------------------------------------------------------------------------------------------
// One drag at a time

#[derive(Default)]
struct Queue {
    busy: bool,
    waiting: VecDeque<u64>,
    next_ticket: u64,
}

/// Lets drags through one at a time, in the order they arrived.
#[derive(Default)]
struct Turnstile {
    queue: Mutex<Queue>,
    moved: Condvar,
}

/// The right to drag, passed on to the next in line when dropped.
struct Turn(Arc<Turnstile>);

impl Drop for Turn {
    fn drop(&mut self) {
        let mut queue = self.0.queue.lock();
        // Stays busy when there is a next one: its ticket leaving the line is what admits it.
        queue.busy = queue.waiting.pop_front().is_some();
        self.0.moved.notify_all();
    }
}

impl Turnstile {
    /// `None` when cancelled while waiting.
    fn enter(self: &Arc<Self>, cancel: &Cancel) -> Option<Turn> {
        let mut queue = self.queue.lock();
        if cancel.is_cancelled() {
            return None;
        }
        if !queue.busy {
            queue.busy = true;
            return Some(Turn(self.clone()));
        }
        let ticket = queue.next_ticket;
        queue.next_ticket += 1;
        queue.waiting.push_back(ticket);
        while queue.waiting.contains(&ticket) {
            if cancel.is_cancelled() {
                queue.waiting.retain(|waiting| *waiting != ticket);
                return None;
            }
            self.moved.wait(&mut queue);
        }
        drop(queue);
        let turn = Turn(self.clone());
        (!cancel.is_cancelled()).then_some(turn)
    }

    fn wake_all(&self) {
        // Taking the lock first makes sure nobody is between checking and going to sleep.
        drop(self.queue.lock());
        self.moved.notify_all();
    }
}

// ---------------------------------------------------------------------------------------------
// Dropping files

pub type Settled = Box<dyn FnOnce() + Send>;

pub struct DragRun {
    pub outcome: DropOutcome,
    /// Set while the system still has the drag: calls back once it is really over.
    pub when_settled: Option<Box<dyn FnOnce(Settled) + Send>>,
}

impl DragRun {
    pub fn over(outcome: DropOutcome) -> Self {
        Self {
            outcome,
            when_settled: None,
        }
    }
}

/// The desktop as seen by [`FileDrag`].
pub trait DragHost: Send + Sync {
    fn may_post_events(&self) -> bool;
    fn display_bounds(&self, display: DisplayId) -> CGRect;
    fn primary_display_height(&self) -> f64;
    fn drag(
        &self,
        files: &[PathBuf],
        geometry: &DragGeometry,
        timeout: Duration,
        cancel: &Cancel,
    ) -> DragRun;
}

pub struct FileDrag<H> {
    host: H,
    turnstile: Arc<Turnstile>,
    cancel: Cancel,
}

impl<H: DragHost> FileDrag<H> {
    pub fn new(host: H) -> Self {
        Self {
            host,
            turnstile: Arc::default(),
            cancel: Cancel::default(),
        }
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
        self.turnstile.wake_all();
    }

    /// Runs `paste` only when it is certain that the drag delivered nothing.
    pub fn drop_files(
        &self,
        files: &[ClipboardFile],
        point: DropPoint,
        paste: &dyn Fn() -> bool,
    ) -> DropResult {
        let nothing = DropResult::default();
        if files.is_empty() || !point.x.is_finite() || !point.y.is_finite() {
            return nothing;
        }
        let Some(turn) = self.turnstile.enter(&self.cancel) else {
            return nothing;
        };
        let run = match self.plan(point) {
            None => DragRun::over(DropOutcome::Rejected),
            Some(_) if self.cancel.is_cancelled() => DragRun::over(DropOutcome::Cancelled),
            Some(geometry) => {
                let files: Vec<_> = files.iter().map(|file| file.path.clone()).collect();
                self.host
                    .drag(&files, &geometry, DRAG_TIMEOUT, &self.cancel)
            }
        };
        // The next drag has to wait until this one is over, or until the paste is.
        let _turn = match run.when_settled {
            Some(when_settled) => {
                when_settled(Box::new(move || drop(turn)));
                None
            }
            None => Some(turn),
        };
        match run.outcome {
            DropOutcome::Dropped => DropResult {
                pasted: true,
                dropped: true,
                pending: false,
            },
            DropOutcome::Indeterminate => DropResult {
                pending: true,
                ..nothing
            },
            DropOutcome::Rejected if !self.cancel.is_cancelled() => DropResult {
                pasted: paste(),
                ..nothing
            },
            DropOutcome::Rejected | DropOutcome::Cancelled => nothing,
        }
    }

    /// `None` when a drag is not possible.
    fn plan(&self, point: DropPoint) -> Option<DragGeometry> {
        if !self.host.may_post_events() {
            return None;
        }
        let bounds = self.host.display_bounds(point.display);
        if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
            return None;
        }
        Some(DragGeometry::new(
            point.x,
            point.y,
            bounds,
            self.host.primary_display_height(),
            DRAG_STEPS,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    use super::*;

    const SCREEN: CGRect = CGRect {
        origin: CGPoint { x: 0.0, y: 0.0 },
        size: CGSize {
            width: 1000.0,
            height: 800.0,
        },
    };
    const INSTANT: DragTiming = DragTiming {
        before_press: Duration::ZERO,
        between_steps: Duration::ZERO,
        before_release: Duration::ZERO,
    };

    fn geometry(steps: u32) -> DragGeometry {
        DragGeometry::new(0.5, 0.5, SCREEN, 800.0, steps)
    }

    fn at(x: f64, y: f64) -> CGPoint {
        CGPoint { x, y }
    }

    type PostHook<'a> = Box<dyn FnMut(CGEventType, CGPoint) -> bool + 'a>;

    struct FakeActions<'a> {
        log: Vec<(&'static str, CGPoint)>,
        post: PostHook<'a>,
        starts: bool,
        end: Option<NSDragOperation>,
    }

    impl<'a> FakeActions<'a> {
        fn new(post: impl FnMut(CGEventType, CGPoint) -> bool + 'a) -> Self {
            Self {
                log: Vec::new(),
                post: Box::new(post),
                starts: true,
                end: Some(NSDragOperation::Copy),
            }
        }

        fn names(&self) -> Vec<&'static str> {
            self.log.iter().map(|(name, _)| *name).collect()
        }
    }

    impl DragActions for FakeActions<'_> {
        fn post_mouse(
            &mut self,
            kind: CGEventType,
            at: CGPoint,
            _previous: Option<CGPoint>,
        ) -> bool {
            let name = match kind {
                CGEventType::MouseMoved => "move",
                CGEventType::LeftMouseDown => "down",
                CGEventType::LeftMouseDragged => "drag",
                CGEventType::LeftMouseUp => "up",
                _ => "other",
            };
            self.log.push((name, at));
            (self.post)(kind, at)
        }

        fn press_escape(&mut self) {
            self.log.push(("escape", CGPoint::ZERO));
        }

        fn wait_for_start(&mut self) -> bool {
            self.starts
        }

        fn wait_for_end(&mut self) -> Option<NSDragOperation> {
            self.end
        }
    }

    #[test]
    fn the_button_is_released_when_the_drag_does_not_start() {
        let mut actions = FakeActions::new(|_, _| true);
        actions.starts = false;
        assert_eq!(
            run_drag(&mut actions, &geometry(3), INSTANT, &Cancel::default()),
            DropOutcome::Rejected
        );
        assert_eq!(actions.names(), ["move", "down", "up"]);
    }

    #[test]
    fn cancelling_presses_escape_and_releases_away_from_the_target() {
        let geometry = geometry(4);
        let cancel = &Cancel::default();
        let (dragging, wait_for_drag) = mpsc::channel();
        let timing = DragTiming {
            between_steps: Duration::from_secs(10),
            before_release: Duration::from_secs(10),
            ..INSTANT
        };
        let mut actions = FakeActions::new(move |kind, _| {
            if kind == CGEventType::LeftMouseDragged {
                dragging.send(()).unwrap();
            }
            true
        });
        let began = Instant::now();
        let outcome = thread::scope(|scope| {
            scope.spawn(move || {
                wait_for_drag.recv().unwrap();
                cancel.cancel();
            });
            run_drag(&mut actions, &geometry, timing, cancel)
        });
        assert_eq!(outcome, DropOutcome::Cancelled);
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "cancelling must not wait for the step to finish"
        );
        assert_eq!(actions.names(), ["move", "down", "drag", "escape", "up"]);
        assert_eq!(actions.log.last(), Some(&("up", geometry.start)));
    }

    #[test]
    fn a_failed_release_is_retried_away_from_the_target() {
        let geometry = geometry(2);
        let start = geometry.start;
        let mut actions =
            FakeActions::new(move |kind, at| kind != CGEventType::LeftMouseUp || at == start);
        assert_eq!(
            run_drag(&mut actions, &geometry, INSTANT, &Cancel::default()),
            DropOutcome::Indeterminate
        );
        let releases: Vec<_> = actions
            .log
            .iter()
            .filter(|(name, _)| *name == "up")
            .map(|(_, at)| *at)
            .collect();
        assert_eq!(releases, [geometry.target, geometry.start]);
    }

    #[test]
    fn the_answer_of_the_target_decides() {
        for (end, expected) in [
            (Some(NSDragOperation::Copy), DropOutcome::Dropped),
            (Some(NSDragOperation::None), DropOutcome::Rejected),
            (None, DropOutcome::Indeterminate),
        ] {
            let mut actions = FakeActions::new(|_, _| true);
            actions.end = end;
            assert_eq!(
                run_drag(&mut actions, &geometry(2), INSTANT, &Cancel::default()),
                expected
            );
            assert_eq!(actions.names(), ["move", "down", "drag", "drag", "up"]);
        }
    }

    #[test]
    fn nothing_is_pressed_when_events_fail_or_the_drag_is_cancelled() {
        let mut actions = FakeActions::new(|kind, _| kind != CGEventType::LeftMouseDown);
        assert_eq!(
            run_drag(&mut actions, &geometry(2), INSTANT, &Cancel::default()),
            DropOutcome::Rejected
        );
        assert_eq!(actions.names(), ["move", "down"]);
        let cancel = Cancel::default();
        cancel.cancel();
        let mut actions = FakeActions::new(|_, _| true);
        assert_eq!(
            run_drag(&mut actions, &geometry(2), INSTANT, &cancel),
            DropOutcome::Cancelled
        );
        assert!(actions.log.is_empty());
    }

    #[test]
    fn drags_are_planned_inside_the_display() {
        let middle = geometry(2);
        assert_eq!(
            (middle.target, middle.start),
            (at(500.0, 400.0), at(476.0, 376.0))
        );
        assert_eq!(middle.steps, [at(488.0, 388.0), at(500.0, 400.0)]);
        let size = CGSize {
            width: 12.0,
            height: 12.0,
        };
        assert_eq!(
            middle.panel,
            CGRect {
                origin: at(470.0, 418.0),
                size
            }
        );

        // No room before the target, so the drag starts after it.
        let corner = DragGeometry::new(-1.0, 0.0, SCREEN, 800.0, 6);
        assert_eq!(
            (corner.target, corner.start),
            (at(1.0, 1.0), at(25.0, 25.0))
        );
        let corner = DragGeometry::new(1.0, 9.0, SCREEN, 800.0, 6);
        assert_eq!(
            (corner.target, corner.start),
            (at(999.0, 799.0), at(975.0, 775.0))
        );

        // A second display to the left of and above the main one.
        let left = CGRect {
            origin: at(-500.0, -300.0),
            size: CGSize {
                width: 500.0,
                height: 300.0,
            },
        };
        let left = DragGeometry::new(0.5, 0.5, left, 800.0, 1);
        assert_eq!(
            (left.target, left.start),
            (at(-250.0, -150.0), at(-274.0, -174.0))
        );
        assert_eq!(left.panel.origin, at(-280.0, 968.0));

        let tiny = CGRect {
            origin: at(10.0, 10.0),
            size: CGSize {
                width: 2.0,
                height: 12.0,
            },
        };
        let tiny = DragGeometry::new(0.0, 0.0, tiny, 800.0, 0);
        assert_eq!(
            (tiny.target, tiny.start, tiny.steps.len()),
            (at(11.0, 11.0), at(11.0, 16.0), 1)
        );
        assert_eq!(
            DragGeometry::new(0.5, 0.5, CGRect::ZERO, 800.0, 6).steps,
            [CGPoint::ZERO]
        );
    }

    /// Answers each drag with the next outcome, and keeps unfinished ones until told otherwise.
    struct FakeHost {
        allowed: bool,
        outcomes: Mutex<VecDeque<DropOutcome>>,
        unfinished: Mutex<Vec<Settled>>,
        drags: AtomicUsize,
    }

    impl DragHost for Arc<FakeHost> {
        fn may_post_events(&self) -> bool {
            self.allowed
        }

        fn display_bounds(&self, display: DisplayId) -> CGRect {
            if display == 1 { SCREEN } else { CGRect::ZERO }
        }

        fn primary_display_height(&self) -> f64 {
            800.0
        }

        fn drag(
            &self,
            files: &[PathBuf],
            geometry: &DragGeometry,
            _: Duration,
            _: &Cancel,
        ) -> DragRun {
            assert_eq!((files.len(), geometry.steps.len()), (1, 6));
            self.drags.fetch_add(1, Ordering::SeqCst);
            let outcome = self.outcomes.lock().pop_front().expect("an outcome");
            let host = self.clone();
            let when_settled =
                Box::new(move |settled| host.unfinished.lock().push(settled)) as Box<_>;
            let unfinished = outcome == DropOutcome::Indeterminate;
            DragRun {
                outcome,
                when_settled: unfinished.then_some(when_settled),
            }
        }
    }

    fn drag_with(
        allowed: bool,
        outcomes: &[DropOutcome],
    ) -> (Arc<FakeHost>, Arc<FileDrag<Arc<FakeHost>>>) {
        let host = Arc::new(FakeHost {
            allowed,
            outcomes: Mutex::new(outcomes.iter().copied().collect()),
            unfinished: Mutex::default(),
            drags: AtomicUsize::new(0),
        });
        (host.clone(), Arc::new(FileDrag::new(host)))
    }

    fn files() -> Vec<ClipboardFile> {
        vec![ClipboardFile {
            path: "/tmp/x".into(),
            is_regular_file: true,
        }]
    }

    fn point(x: f64, display: DisplayId) -> DropPoint {
        DropPoint { x, y: 0.5, display }
    }

    fn result(pasted: bool, dropped: bool, pending: bool) -> DropResult {
        DropResult {
            pasted,
            dropped,
            pending,
        }
    }

    #[test]
    fn pasting_is_only_tried_after_a_definite_refusal() {
        use DropOutcome::*;
        for (outcome, expected, pastes) in [
            (Dropped, result(true, true, false), 0),
            (Rejected, result(true, false, false), 1),
            (Cancelled, result(false, false, false), 0),
            (Indeterminate, result(false, false, true), 0),
        ] {
            let (_, drag) = drag_with(true, &[outcome]);
            let pasted = AtomicUsize::new(0);
            let paste = || pasted.fetch_add(1, Ordering::SeqCst) == 0;
            assert_eq!(drag.drop_files(&files(), point(0.5, 1), &paste), expected);
            assert_eq!(pasted.into_inner(), pastes, "{outcome:?}");
        }
    }

    #[test]
    fn pastes_directly_when_a_drag_is_impossible() {
        for (allowed, display) in [(false, 1), (true, 2)] {
            let (host, drag) = drag_with(allowed, &[]);
            assert_eq!(
                drag.drop_files(&files(), point(0.5, display), &|| true),
                result(true, false, false)
            );
            assert_eq!(
                drag.drop_files(&files(), point(0.5, display), &|| false),
                result(false, false, false)
            );
            assert_eq!(host.drags.load(Ordering::SeqCst), 0);
        }
        let (_, drag) = drag_with(true, &[]);
        let never = || panic!("nothing to paste");
        assert_eq!(
            drag.drop_files(&[], point(0.5, 1), &never),
            DropResult::default()
        );
        assert_eq!(
            drag.drop_files(&files(), point(f64::NAN, 1), &never),
            DropResult::default()
        );
    }

    fn wait_until(condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn drags_wait_their_turn_until_the_system_is_done() {
        use DropOutcome::*;
        let (host, drag) = drag_with(true, &[Indeterminate, Dropped, Rejected]);
        assert!(drag.drop_files(&files(), point(0.5, 1), &|| false).pending);

        let line =
            |length: usize| wait_until(|| drag.turnstile.queue.lock().waiting.len() == length);
        let spawn = || {
            let drag = drag.clone();
            thread::spawn(move || drag.drop_files(&files(), point(0.5, 1), &|| false))
        };
        let second = spawn();
        line(1);
        let third = spawn();
        line(2);
        assert_eq!(host.drags.load(Ordering::SeqCst), 1);

        let settled = host.unfinished.lock().pop().unwrap();
        settled();
        assert!(second.join().unwrap().dropped);
        assert_eq!(third.join().unwrap(), DropResult::default());
        assert!(!drag.turnstile.queue.lock().busy);
    }

    #[test]
    fn cancelling_releases_everyone_in_line() {
        let (host, drag) = drag_with(true, &[DropOutcome::Indeterminate]);
        assert!(drag.drop_files(&files(), point(0.5, 1), &|| false).pending);
        let waiting: Vec<_> = (0..3)
            .map(|_| {
                let drag = drag.clone();
                thread::spawn(move || {
                    drag.drop_files(&files(), point(0.5, 1), &|| panic!("cancelled"))
                })
            })
            .collect();
        wait_until(|| drag.turnstile.queue.lock().waiting.len() == 3);
        drag.cancel();
        for thread in waiting {
            assert_eq!(thread.join().unwrap(), DropResult::default());
        }
        assert_eq!(
            drag.drop_files(&files(), point(0.5, 1), &|| true),
            DropResult::default()
        );
        assert_eq!(host.drags.load(Ordering::SeqCst), 1);
    }
}
