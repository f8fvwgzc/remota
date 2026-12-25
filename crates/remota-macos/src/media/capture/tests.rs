use std::sync::atomic::AtomicUsize;
use std::thread::sleep;

use super::super::limits::hevc_limits;
use super::super::testing::{FakeScreens, eventually};
use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Push {
    timestamp_ns: i64,
    keyframe: bool,
    still: bool,
    wide: bool,
}

#[derive(Default)]
struct Sink {
    still: Mutex<bool>,
    pushes: Mutex<Vec<Push>>,
}

impl Sink {
    fn count(&self) -> usize {
        self.pushes.lock().len()
    }

    fn last(&self) -> Push {
        *self.pushes.lock().last().unwrap()
    }
}

impl PictureSink for Sink {
    fn push(&self, image: &Image, timestamp_ns: i64, keyframe: bool) {
        // SAFETY: reads an attachment of a live buffer.
        let wide = unsafe {
            let mut mode = CVAttachmentMode::ShouldNotPropagate;
            let primaries = image
                .attachment(kCVImageBufferColorPrimariesKey, &mut mode)
                .unwrap();
            assert_eq!(mode, CVAttachmentMode::ShouldPropagate);
            *primaries == **kCVImageBufferColorPrimaries_P3_D65
        };
        let still = *self.still.lock();
        self.pushes.lock().push(Push {
            timestamp_ns,
            keyframe,
            still,
            wide,
        });
    }

    fn set_still(&self, still: bool) {
        *self.still.lock() = still;
    }
}

struct Fixture {
    screens: Arc<FakeScreens>,
    sink: Arc<Sink>,
    capture: Arc<Capture>,
}

fn request(display: u32) -> CaptureRequest {
    CaptureRequest {
        display,
        fps: 60,
        limits: hevc_limits("", None),
        max_size: None,
        show_cursor: false,
    }
}

fn fixture() -> Fixture {
    let (screens, sink) = (FakeScreens::new(), Arc::new(Sink::default()));
    let capture = Capture::new(screens.clone(), sink.clone());
    capture.prepare(&request(1)).unwrap();
    Fixture {
        screens,
        sink,
        capture,
    }
}

impl Fixture {
    /// Waits for everything that was queued before.
    fn sync(&self) {
        self.screens.stream().events.queue.exec_sync(|| ());
    }
}

fn pause(ms: u64) {
    sleep(Duration::from_millis(ms));
}

#[test]
fn a_moving_picture_is_sharpened_nine_times_once_it_stops() {
    let f = fixture();
    let stream = f.screens.stream();
    stream.send_picture(1000);
    stream.send_picture(1016);
    assert_eq!(f.sink.count(), 2);
    assert!(!f.sink.last().still);
    eventually("nine more pictures", || f.sink.count() == 11);
    let pushes = f.sink.pushes.lock().clone();
    assert!(
        pushes[2..].iter().all(|push| push.still && !push.keyframe),
        "{pushes:?}"
    );
    assert!(pushes.is_sorted_by(|a, b| a.timestamp_ns < b.timestamp_ns));
    pause(200);
    assert_eq!(f.sink.count(), 11);
}

#[test]
fn new_pictures_start_the_sharpening_over_and_a_lone_one_needs_none() {
    let f = fixture();
    let stream = f.screens.stream();
    stream.send_picture(1000);
    pause(100);
    assert_eq!(f.sink.count(), 1);
    // Frames keep coming faster than the quiet time, so none is repeated.
    for frame in 1..=8 {
        stream.send_picture(1000 + frame * 16);
        pause(10);
    }
    assert!(
        f.sink
            .pushes
            .lock()
            .iter()
            .filter(|push| !push.still)
            .count()
            == 9
    );
    stream.send_picture(9000);
    let count = f.sink.count();
    pause(120);
    assert_eq!(f.sink.count(), count);
}

#[test]
fn a_dropped_picture_is_sent_again_and_counts_as_still() {
    let f = fixture();
    f.capture.note_frame_dropped();
    f.sync();
    pause(50);
    assert_eq!(f.sink.count(), 0);

    f.screens.stream().send_picture(1000);
    f.capture.note_frame_dropped();
    eventually("the retry", || f.sink.count() == 2);
    assert!(f.sink.last().still && !f.sink.last().keyframe);

    // A keyframe request resets that, and its picture may be dropped as well.
    f.capture.request_keyframe();
    f.sync();
    assert_eq!(f.sink.count(), 3);
    assert!(f.sink.last().keyframe && !f.sink.last().still);
}

#[test]
fn a_new_picture_cancels_the_retry() {
    let f = fixture();
    f.screens.stream().send_picture(1000);
    f.capture.note_frame_dropped();
    f.sync();
    f.screens.stream().send_picture(5000);
    pause(80);
    assert_eq!(f.sink.count(), 2);
}

#[test]
fn a_keyframe_needs_a_picture() {
    let f = fixture();
    f.capture.request_keyframe();
    f.sync();
    assert_eq!(f.sink.count(), 0);
}

#[test]
fn the_first_picture_repeats_until_the_viewer_sees_one() {
    let f = fixture();
    let stream = f.screens.stream();
    let idle = |ms: i64| {
        stream.send(StreamEvent::Idle {
            timestamp_ns: ms * MS,
        })
    };
    idle(500);
    assert_eq!(f.sink.count(), 0);
    stream.send_picture(1000);
    idle(1249);
    assert_eq!(f.sink.count(), 1);
    idle(1250);
    assert_eq!(f.sink.last().timestamp_ns, 1250 * MS);
    idle(1400);
    assert_eq!(f.sink.count(), 2);
    f.capture.viewer_has_picture();
    idle(2000);
    assert_eq!(f.sink.count(), 2);
}

#[test]
fn timestamps_always_increase() {
    let f = fixture();
    let stream = f.screens.stream();
    stream.send_picture(5000);
    stream.send_picture(4000);
    assert_eq!(f.sink.last().timestamp_ns, 5001 * MS);
}

#[test]
fn a_blank_display_forgets_the_picture() {
    let f = fixture();
    let stream = f.screens.stream();
    stream.send_picture(1000);
    stream.send_picture(1016);
    stream.send(StreamEvent::Blank);
    f.capture.request_keyframe();
    f.sync();
    pause(100);
    assert_eq!(f.sink.count(), 2);
}

#[test]
fn a_stopped_stream_is_reported_once_and_a_forgotten_one_never() {
    let f = fixture();
    let stopped = Arc::new(AtomicUsize::new(0));
    let count = stopped.clone();
    f.capture.on_stopped(move || {
        count.fetch_add(1, Ordering::SeqCst);
    });
    let old = f.screens.stream();
    old.events.stopped("display unplugged".into());
    old.events.stopped("again".into());
    f.sync();
    assert_eq!(stopped.load(Ordering::SeqCst), 1);
    old.send_picture(1000);
    assert_eq!(f.sink.count(), 0);

    f.capture.reopen(1).unwrap();
    assert!(f.capture.take_stream().is_some());
    assert!(f.capture.take_stream().is_none());
    f.screens.stream().events.stopped("too late".into());
    f.screens.stream().send_picture(2000);
    f.sync();
    assert_eq!((stopped.load(Ordering::SeqCst), f.sink.count()), (1, 0));
}

#[test]
fn a_restarted_stream_begins_with_a_keyframe() {
    let f = fixture();
    f.screens.stream().send_picture(1000);
    f.capture.take_stream();
    f.capture.reset_for_restart();
    f.capture.reopen(1).unwrap();
    f.capture.request_keyframe();
    f.sync();
    assert_eq!(f.sink.count(), 1);
    f.screens.stream().send_picture(2000);
    assert!(f.sink.last().keyframe);
    f.screens.stream().send_picture(3000);
    assert!(!f.sink.last().keyframe);
}

#[test]
fn problems_are_named() {
    let screens = FakeScreens::new();
    let capture = Capture::new(screens.clone(), Arc::new(Sink::default()));
    let error = |result: remota_core::Result<()>| result.unwrap_err().message;
    assert_eq!(
        error(capture.reopen(1)),
        "Capture stream is not configured."
    );
    assert_eq!(
        error(capture.switch_display(1, None, None)),
        "Capture stream is not active."
    );
    assert_eq!(
        error(capture.prepare(&request(9))),
        "The selected display is no longer available."
    );
    capture.prepare(&request(1)).unwrap();
    assert_eq!(
        error(capture.switch_display(9, None, None)),
        "Display not found."
    );
    capture.stop();
    assert_eq!(error(capture.prepare(&request(1))), "Session closed.");
}

#[test]
fn updates_change_only_what_they_name() {
    let f = fixture();
    let stream = f.screens.stream();
    f.capture.update(Some(30), None).unwrap();
    f.capture.update(None, Some(true)).unwrap();
    f.capture.update(Some(120), Some(false)).unwrap();
    assert_eq!(
        stream.log.lock()[..],
        [
            "open 1920 1920x1080@60 cursor=false wide=false",
            "config 1920x1080@30 cursor=false wide=false",
            "config 1920x1080@30 cursor=true wide=false",
            "config 1920x1080@120 cursor=false wide=false",
        ]
    );
    // Without a stream, the next one starts with the new settings.
    f.capture.take_stream();
    f.capture.update(Some(24), Some(true)).unwrap();
    f.capture.reopen(1).unwrap();
    assert!(
        f.screens
            .stream()
            .did("open 1920 1920x1080@24 cursor=true wide=false")
    );
}

#[test]
fn switching_displays_reconfigures_the_stream_and_starts_over() {
    let f = fixture();
    let stream = f.screens.stream();
    stream.send_picture(1000);
    assert!(!f.sink.last().wide);
    f.capture.switch_display(2, Some(30), Some(true)).unwrap();
    assert_eq!(
        stream.log.lock()[1..],
        ["config 2560x1440@30 cursor=true wide=true", "screen 2560"]
    );
    f.capture.request_keyframe();
    f.sync();
    assert_eq!(f.sink.count(), 1);
    stream.send_picture(2000);
    assert!(f.sink.last().keyframe && f.sink.last().wide);
}

#[test]
fn a_failed_switch_goes_back_to_the_old_display() {
    let f = fixture();
    let stream = f.screens.stream();
    stream.screen_fails.store(true, Ordering::SeqCst);
    let error = f
        .capture
        .switch_display(2, Some(30), Some(true))
        .unwrap_err();
    assert_eq!(error.message, "could not screen 2560");
    assert_eq!(
        stream.log.lock()[1..],
        [
            "config 2560x1440@30 cursor=true wide=true",
            "failed screen 2560",
            "config 1920x1080@60 cursor=false wide=false",
        ]
    );
    stream.send_picture(1000);
    assert!(f.sink.last().keyframe && !f.sink.last().wide);

    stream.config_fails.store(true, Ordering::SeqCst);
    assert!(f.capture.switch_display(2, None, None).is_err());
    stream.send_picture(2000);
    assert!(!f.sink.last().keyframe && !f.sink.last().wide);
    // The next change still talks about the old display.
    stream.config_fails.store(false, Ordering::SeqCst);
    f.capture.update(None, None).unwrap();
    assert_eq!(
        stream.log.lock().last().unwrap(),
        "config 1920x1080@60 cursor=false wide=false"
    );
}

#[test]
fn new_display_geometry_is_applied_without_a_new_stream() {
    let f = fixture();
    let stream = f.screens.stream();
    f.screens.displays.lock().insert(1, ((3024, 1964), true));
    f.capture.refresh_geometry().unwrap();
    assert_eq!(
        stream.log.lock()[1..],
        ["screen 3024", "config 3024x1964@60 cursor=false wide=true"]
    );
    stream.send_picture(1000);
    assert!(f.sink.last().keyframe && f.sink.last().wide);

    stream.config_fails.store(true, Ordering::SeqCst);
    f.screens.displays.lock().insert(1, ((3024, 1964), false));
    assert!(f.capture.refresh_geometry().is_err());
    stream.send_picture(2000);
    assert!(f.sink.last().wide);
    // A display that is gone is somebody else's problem.
    f.screens.displays.lock().clear();
    f.capture.refresh_geometry().unwrap();
}

#[test]
fn nothing_keeps_a_capture_alive() {
    let f = fixture();
    f.screens.stream().send_picture(1000);
    f.screens.stream().send_picture(1016);
    let weak = Arc::downgrade(&f.capture);
    drop(f.capture);
    eventually("the capture is gone", || weak.upgrade().is_none());
    let count = f.sink.count();
    pause(100);
    assert_eq!(f.sink.count(), count);
}
