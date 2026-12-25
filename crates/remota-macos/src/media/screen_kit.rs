//! ScreenCaptureKit: finding displays and streaming their pictures or the system's sound.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use block2::{DynBlock, RcBlock};
use dispatch2::DispatchQueue;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, Message, define_class, msg_send, sel};
use objc2_core_foundation::{CFNumber, CFRetained, CFString};
use objc2_core_graphics::{
    CGDisplayCopyColorSpace, CGDisplayCopyDisplayMode, CGDisplayMode, kCGColorSpaceDisplayP3,
    kCGColorSpaceSRGB, kCGDisplayStreamYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
};
use remota_core::traits::DisplayId;
use remota_core::{PlatformError, Result};

use super::capture::{
    CaptureStream, Screen, ScreenSource, StreamConfig, StreamEvent, StreamEvents,
};
use super::shared::{ThreadSafe, cm_time_ns, image, sample_attachment};

/// ScreenCaptureKit answers within milliseconds. If it never does, fail the request instead of
/// blocking its thread forever.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
const QUEUE_DEPTH: isize = 6;

pub(super) type ScreenFilter = ThreadSafe<Retained<SCContentFilter>>;

fn describe(error: *mut NSError) -> String {
    // SAFETY: completion handlers get null or an error that lives until they return.
    unsafe { error.as_ref() }.map_or_else(
        || "Screen capture failed.".into(),
        |error| error.localizedDescription().to_string(),
    )
}

fn no_reply() -> PlatformError {
    PlatformError::internal("Screen capture did not respond.")
}

/// Runs an operation that reports through a completion handler and waits for it.
fn wait_for(operation: impl FnOnce(&DynBlock<dyn Fn(*mut NSError)>)) -> Result<()> {
    wait_at_most(REPLY_TIMEOUT, operation, || ())
}

/// Like [`wait_for`]. `undo` runs when the operation succeeds after this has already failed.
fn wait_at_most(
    timeout: Duration,
    operation: impl FnOnce(&DynBlock<dyn Fn(*mut NSError)>),
    undo: impl Fn() + 'static,
) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    // Whoever comes first, the reply or the timeout, decides how this ends.
    let decided = Arc::new(AtomicBool::new(false));
    let is_late = decided.clone();
    let handler = RcBlock::new(move |error: *mut NSError| {
        let result = if error.is_null() {
            Ok(())
        } else {
            Err(describe(error))
        };
        if !is_late.swap(true, Ordering::SeqCst) {
            let _ = tx.send(result);
        } else if result.is_ok() {
            undo();
        }
    });
    autoreleasepool(|_| operation(&handler));
    let reply = match rx.recv_timeout(timeout) {
        Err(RecvTimeoutError::Timeout) if decided.swap(true, Ordering::SeqCst) => {
            // The reply is being sent right now.
            rx.recv().map_err(|_| no_reply())?
        }
        reply => reply.map_err(|_| no_reply())?,
    };
    reply.map_err(PlatformError::internal)
}

/// Asks what can be captured. This is the call that needs the Screen Recording permission.
fn displays(exclude_desktop_windows: bool) -> Result<ThreadSafe<Retained<NSArray<SCDisplay>>>> {
    let (tx, rx) = mpsc::channel();
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            // SAFETY: the content is null or an object that lives until the handler returns. The array
            // it hands out is immutable, and so are the displays in it.
            let found = unsafe {
                content
                    .as_ref()
                    .map(|content| ThreadSafe::new(content.displays()))
            };
            let _ = tx.send(found.ok_or_else(|| describe(error)));
        },
    );
    // SAFETY: the framework copies the handler, whose captures may move between threads.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            exclude_desktop_windows,
            true,
            &handler,
        );
    }
    rx.recv_timeout(REPLY_TIMEOUT)
        .map_err(|_| no_reply())?
        .map_err(PlatformError::internal)
}

fn whole_display_filter(display: &SCDisplay) -> ScreenFilter {
    // SAFETY: a plain initializer. Filters are immutable once created.
    unsafe {
        let filter = SCContentFilter::alloc();
        ThreadSafe::new(SCContentFilter::initWithDisplay_excludingWindows(
            filter,
            display,
            &NSArray::new(),
        ))
    }
}

fn pixel_size(display: &SCDisplay, filter: &SCContentFilter, id: DisplayId) -> (i64, i64) {
    let (width, height) = if filter.respondsToSelector(sel!(pointPixelScale)) {
        // SAFETY: getters that exist on this system (macOS 14 and later).
        let (rect, scale) = unsafe { (filter.contentRect(), f64::from(filter.pointPixelScale())) };
        (rect.size.width * scale, rect.size.height * scale)
    } else if let Some(mode) = CGDisplayCopyDisplayMode(id) {
        let mode = Some(&*mode);
        (
            CGDisplayMode::pixel_width(mode) as f64,
            CGDisplayMode::pixel_height(mode) as f64,
        )
    } else {
        // SAFETY: plain getters.
        unsafe { (display.width() as f64, display.height() as f64) }
    };
    let even = |size: f64| (size.round() as i64 / 2 * 2).max(2);
    (even(width), even(height))
}

fn color_space_name(wide_gamut: bool) -> &'static CFString {
    // SAFETY: constants of the linked framework.
    unsafe {
        if wide_gamut {
            kCGColorSpaceDisplayP3
        } else {
            kCGColorSpaceSRGB
        }
    }
}

/// Slightly shorter than a frame, so that a display running at exactly `fps` loses none.
fn minimum_frame_interval(fps: i64) -> CMTime {
    let timescale = i32::try_from(fps.max(1) * 100).unwrap_or(i32::MAX);
    // SAFETY: builds a plain value.
    unsafe { CMTime::new(85, timescale) }
}

fn stream_configuration(config: &StreamConfig) -> Retained<SCStreamConfiguration> {
    // SAFETY: plain setters on an object nobody else has yet.
    unsafe {
        let native = SCStreamConfiguration::new();
        native.setWidth(config.size.0.unsigned_abs() as usize);
        native.setHeight(config.size.1.unsigned_abs() as usize);
        native.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
        native.setColorSpaceName(color_space_name(config.wide_gamut));
        native.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
        native.setMinimumFrameInterval(minimum_frame_interval(config.fps));
        native.setQueueDepth(QUEUE_DEPTH);
        native.setShowsCursor(config.show_cursor);
        native
    }
}

/// Captures real displays.
pub(super) struct ScreenKit;

impl ScreenSource for ScreenKit {
    fn find(&self, id: DisplayId) -> Result<Option<Screen>> {
        let displays = displays(false)?;
        // SAFETY: a plain getter.
        let Some(display) = displays
            .iter()
            .find(|display| unsafe { display.displayID() } == id)
        else {
            return Ok(None);
        };
        let filter = whole_display_filter(&display);
        Ok(Some(Screen {
            pixel_size: pixel_size(&display, &filter, id),
            wide_gamut: CGDisplayCopyColorSpace(id).is_wide_gamut_rgb(),
            filter: Some(filter),
        }))
    }

    fn open(
        &self,
        screen: &Screen,
        config: &StreamConfig,
        events: StreamEvents,
    ) -> Result<Arc<dyn CaptureStream>> {
        let filter = screen
            .filter
            .as_ref()
            .ok_or_else(|| PlatformError::internal("Display not found."))?;
        let queue = events.queue.clone();
        let output = VideoOutput::new(events);
        let delegate = ProtocolObject::from_ref(&*output);
        // SAFETY: a plain initializer. The stream does not retain the delegate; `ScreenStream`
        // keeps it alive for as long as the stream.
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                filter,
                &stream_configuration(config),
                Some(delegate),
            )
        };
        add_output(
            &stream,
            ProtocolObject::from_ref(&*output),
            SCStreamOutputType::Screen,
            &queue,
        )?;
        // SAFETY: ScreenCaptureKit streams may be used from any thread, and the output object only
        // holds `StreamEvents`, which is `Send` and `Sync`.
        let (stream, output) = unsafe { (ThreadSafe::new(stream), ThreadSafe::new(output)) };
        Ok(Arc::new(ScreenStream { stream, output }))
    }
}

pub(super) fn add_output(
    stream: &SCStream,
    output: &ProtocolObject<dyn SCStreamOutput>,
    kind: SCStreamOutputType,
    queue: &DispatchQueue,
) -> Result<()> {
    // SAFETY: the output implements the protocol and tolerates being called on `queue`.
    unsafe { stream.addStreamOutput_type_sampleHandlerQueue_error(output, kind, Some(queue)) }
        .map_err(|error| PlatformError::internal(error.localizedDescription().to_string()))
}

/// A stream that starts only after this gave up is stopped again, as nobody would do it later.
pub(super) fn start(stream: &SCStream) -> Result<()> {
    let late = stream.retain();
    wait_at_most(
        REPLY_TIMEOUT,
        // SAFETY: the framework copies the handler, whose captures may move between threads.
        |handler| unsafe { stream.startCaptureWithCompletionHandler(Some(handler)) },
        // SAFETY: ScreenCaptureKit streams may be used from any thread.
        move || unsafe { late.stopCaptureWithCompletionHandler(None) },
    )
}

pub(super) fn stop(stream: &SCStream) {
    // SAFETY: as in `start`.
    let stopped =
        wait_for(|handler| unsafe { stream.stopCaptureWithCompletionHandler(Some(handler)) });
    if let Err(error) = stopped {
        log::debug!("Stopping screen capture: {error}");
    }
}

pub(super) fn remove_output(
    stream: &SCStream,
    output: &ProtocolObject<dyn SCStreamOutput>,
    kind: SCStreamOutputType,
) {
    // SAFETY: a plain call. It fails when the output was already removed, which is fine.
    let _ = unsafe { stream.removeStreamOutput_type_error(output, kind) };
}

struct ScreenStream {
    stream: ThreadSafe<Retained<SCStream>>,
    output: ThreadSafe<Retained<VideoOutput>>,
}

impl CaptureStream for ScreenStream {
    fn start(&self) -> Result<()> {
        start(&self.stream)
    }

    fn stop(&self) {
        stop(&self.stream);
    }

    fn detach(&self) {
        remove_output(
            &self.stream,
            ProtocolObject::from_ref(&**self.output),
            SCStreamOutputType::Screen,
        );
    }

    fn set_config(&self, config: &StreamConfig) -> Result<()> {
        let config = stream_configuration(config);
        // SAFETY: as in `start`.
        wait_for(|handler| unsafe {
            self.stream
                .updateConfiguration_completionHandler(&config, Some(handler));
        })
    }

    fn set_screen(&self, screen: &Screen) -> Result<()> {
        let Some(filter) = &screen.filter else {
            return Ok(());
        };
        // SAFETY: as in `start`.
        wait_for(|handler| unsafe {
            self.stream
                .updateContentFilter_completionHandler(filter, Some(handler));
        })
    }
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements, and `VideoOutput` does not implement
    // `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "RemotaVideoOutput"]
    #[ivars = StreamEvents]
    struct VideoOutput;

    unsafe impl NSObjectProtocol for VideoOutput {}

    unsafe impl SCStreamOutput for VideoOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind == SCStreamOutputType::Screen
                && let Some(event) = read_sample(sample)
            {
                self.ivars().deliver(event);
            }
        }
    }

    unsafe impl SCStreamDelegate for VideoOutput {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            self.ivars()
                .stopped(error.localizedDescription().to_string());
        }
    }
);

impl VideoOutput {
    fn new(events: StreamEvents) -> Retained<Self> {
        let this = Self::alloc().set_ivars(events);
        // SAFETY: `NSObject`'s `init` has this signature.
        unsafe { msg_send![super(this), init] }
    }
}

fn read_sample(sample: &CMSampleBuffer) -> Option<StreamEvent> {
    // SAFETY: a constant of the linked framework; `NSString` and `CFString` are the same objects.
    let key: &CFString = unsafe { SCStreamFrameInfoStatus }.as_ref();
    // SAFETY: a plain getter on a live sample.
    if !unsafe { sample.is_valid() } {
        return None;
    }
    let status: CFRetained<CFNumber> = sample_attachment(sample, key)?.downcast().ok()?;
    // SAFETY: a plain getter on a live sample.
    let timestamp_ns = cm_time_ns(unsafe { sample.presentation_time_stamp() });
    match SCFrameStatus(status.as_isize()?) {
        SCFrameStatus::Complete | SCFrameStatus::Started => {
            // SAFETY: a plain getter on a live sample.
            let buffer = unsafe { sample.image_buffer() }?;
            Some(StreamEvent::Picture {
                image: image(buffer),
                timestamp_ns,
            })
        }
        SCFrameStatus::Idle => Some(StreamEvent::Idle { timestamp_ns }),
        _ => Some(StreamEvent::Blank),
    }
}

/// The first display, for a stream that only wants the system's sound.
pub(super) fn any_display_filter() -> Result<Option<ScreenFilter>> {
    Ok(displays(true)?
        .iter()
        .next()
        .map(|display| whole_display_filter(&display)))
}

#[cfg(test)]
mod tests {
    use std::ptr::{self, NonNull};

    use objc2_core_foundation::{CFMutableDictionary, CFType};
    use objc2_core_media::{
        CMSampleTimingInfo, CMVideoFormatDescriptionCreateForImageBuffer, kCMTimeInvalid,
    };
    use objc2_foundation::NSObjectProtocol;

    use super::super::testing::picture;
    use super::*;

    /// A sample as ScreenCaptureKit delivers it, taken one second after the clock started.
    fn sample(status: Option<isize>) -> CFRetained<CMSampleBuffer> {
        let picture = picture();
        // SAFETY: every pointer outlives the call it is passed to, results are new references, and
        // the attachments are mutable dictionaries with string keys.
        unsafe {
            let mut format = ptr::null();
            let created = CMVideoFormatDescriptionCreateForImageBuffer(
                None,
                &picture,
                NonNull::from(&mut format),
            );
            assert_eq!(created, 0);
            let format = CFRetained::from_raw(NonNull::new(format.cast_mut()).unwrap());
            let mut timing = CMSampleTimingInfo {
                duration: kCMTimeInvalid,
                presentationTimeStamp: CMTime::new(600, 600),
                decodeTimeStamp: kCMTimeInvalid,
            };
            let mut sample = ptr::null_mut();
            let created = CMSampleBuffer::create_ready_with_image_buffer(
                None,
                &picture,
                &format,
                NonNull::from(&mut timing),
                NonNull::from(&mut sample),
            );
            assert_eq!(created, 0);
            let sample = CFRetained::from_raw(NonNull::new(sample).unwrap());
            if let Some(status) = status {
                let array = sample.sample_attachments_array(true).unwrap();
                let row: *const CFMutableDictionary<CFString, CFType> =
                    array.value_at_index(0).cast();
                let key: &CFString = SCStreamFrameInfoStatus.as_ref();
                (*row).set(key, CFNumber::new_isize(status).as_ref());
            }
            sample
        }
    }

    #[test]
    fn samples_become_events_by_their_status() {
        let read = |status: SCFrameStatus| read_sample(&sample(Some(status.0)));
        for status in [SCFrameStatus::Complete, SCFrameStatus::Started] {
            let Some(StreamEvent::Picture { timestamp_ns, .. }) = read(status) else {
                panic!("{status:?} is a picture");
            };
            assert_eq!(timestamp_ns, 1_000_000_000);
        }
        let idle = read(SCFrameStatus::Idle);
        assert!(matches!(
            idle,
            Some(StreamEvent::Idle {
                timestamp_ns: 1_000_000_000
            })
        ));
        for status in [
            SCFrameStatus::Blank,
            SCFrameStatus::Suspended,
            SCFrameStatus::Stopped,
        ] {
            assert!(matches!(read(status), Some(StreamEvent::Blank)));
        }
        assert!(read_sample(&sample(None)).is_none());
    }

    #[test]
    fn a_stream_is_configured_like_the_original() {
        let config = StreamConfig {
            size: (1920, 1080),
            fps: 60,
            show_cursor: true,
            wide_gamut: true,
        };
        let native = stream_configuration(&config);
        // SAFETY: plain getters.
        unsafe {
            assert_eq!((native.width(), native.height()), (1920, 1080));
            assert_eq!(
                native.pixelFormat(),
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            );
            assert_eq!(*native.colorSpaceName(), *kCGColorSpaceDisplayP3);
            assert_eq!(
                *native.colorMatrix(),
                *kCGDisplayStreamYCbCrMatrix_ITU_R_709_2
            );
            let interval = native.minimumFrameInterval();
            assert_eq!(
                { interval.value } * 6000,
                85 * i64::from({ interval.timescale })
            );
            assert_eq!(native.queueDepth(), 6);
            assert!(native.showsCursor());
            let plain = stream_configuration(&StreamConfig {
                wide_gamut: false,
                ..config
            });
            assert_eq!(*plain.colorSpaceName(), *kCGColorSpaceSRGB);
        }
    }

    /// Keeps the completion handler, for the test to call when it likes.
    fn unanswered(undone: &Arc<AtomicBool>) -> (Result<()>, RcBlock<dyn Fn(*mut NSError)>) {
        let (mut handler, undone) = (None, undone.clone());
        let result = wait_at_most(
            Duration::from_millis(5),
            |given| handler = Some(given.copy()),
            move || undone.store(true, Ordering::SeqCst),
        );
        (result, handler.unwrap())
    }

    #[test]
    fn what_succeeds_too_late_is_undone() {
        let undone = Arc::new(AtomicBool::new(false));
        let (result, handler) = unanswered(&undone);
        assert_eq!(result.unwrap_err().to_string(), no_reply().to_string());
        assert!(!undone.load(Ordering::SeqCst));
        handler.call((ptr::null_mut(),));
        assert!(undone.load(Ordering::SeqCst));
    }

    #[test]
    fn what_fails_too_late_needs_no_undoing() {
        let undone = Arc::new(AtomicBool::new(false));
        let (_, handler) = unanswered(&undone);
        let error = NSError::new(1, objc2_foundation::ns_string!("test"));
        handler.call((Retained::as_ptr(&error).cast_mut(),));
        assert!(!undone.load(Ordering::SeqCst));
    }

    #[test]
    fn a_reply_in_time_is_the_result() {
        let undo = || panic!("nothing to undo");
        let answer = |error: *mut NSError| {
            wait_at_most(REPLY_TIMEOUT, move |given| given.call((error,)), undo)
        };
        assert!(answer(ptr::null_mut()).is_ok());
        let error = NSError::new(1, objc2_foundation::ns_string!("test"));
        let expected = error.localizedDescription().to_string();
        let failed = answer(Retained::as_ptr(&error).cast_mut()).unwrap_err();
        assert!(failed.to_string().contains(&expected));
    }

    #[test]
    fn the_output_object_answers_the_system() {
        let queue = DispatchQueue::new("remota.test.output", None);
        let output = VideoOutput::new(StreamEvents::nowhere(queue));
        assert!(output.respondsToSelector(sel!(stream:didOutputSampleBuffer:ofType:)));
        assert!(output.respondsToSelector(sel!(stream:didStopWithError:)));
    }
}
