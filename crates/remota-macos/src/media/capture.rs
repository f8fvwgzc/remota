//! Turns a stream of screen pictures into encoder input: resends pictures the encoder dropped,
//! sharpens the last one after motion stops, and follows display changes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2_core_video::{
    CVAttachmentMode, kCVImageBufferColorPrimaries_ITU_R_709_2,
    kCVImageBufferColorPrimaries_P3_D65, kCVImageBufferColorPrimariesKey,
    kCVImageBufferTransferFunction_sRGB, kCVImageBufferTransferFunctionKey,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVImageBufferYCbCrMatrixKey,
};
use parking_lot::{Mutex, MutexGuard};
use remota_core::traits::DisplayId;
use remota_core::{PlatformError, Result};

use super::limits::{CaptureLimits, fitted_pixel_size};
use super::screen_kit::ScreenFilter;
use super::shared::{Image, host_time_ns};
use super::timer::QueueTimer;
use super::video::PictureSink;

const SETTLE_INTERVALS_MS: [i64; 9] = [28, 35, 45, 55, 65, 80, 95, 110, 120];
const SETTLE_LEEWAY: Duration = Duration::from_millis(5);
const DROP_RETRY_LEEWAY: Duration = Duration::from_millis(2);
const INITIAL_DROP_RETRY_DELAY_MS: i64 = 30;
const STILL_DROP_RETRY_DELAY_MS: i64 = 4;
const MAX_DROP_RETRIES: u32 = 96;
const MS: i64 = 1_000_000;
/// Two pictures closer together than this are motion.
const MOTION_GAP_NS: i64 = 300 * MS;
const FAST_MOTION_GAP_NS: i64 = 60 * MS;
/// How often the first picture is repeated until the viewer says it can see one.
const FIRST_PICTURE_REPEAT_NS: i64 = 250 * MS;

pub(super) fn session_closed() -> PlatformError {
    PlatformError::internal("Session closed.")
}

/// How a stream should produce pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StreamConfig {
    pub size: (i64, i64),
    pub fps: i64,
    pub show_cursor: bool,
    pub wide_gamut: bool,
}

/// A display as it is right now.
pub(super) struct Screen {
    pub pixel_size: (i64, i64),
    pub wide_gamut: bool,
    pub filter: Option<ScreenFilter>,
}

pub(super) enum StreamEvent {
    Picture {
        image: Image,
        timestamp_ns: i64,
    },
    /// Nothing changed since the last picture.
    Idle {
        timestamp_ns: i64,
    },
    /// The display went blank or the stream is pausing.
    Blank,
    Stopped {
        error: String,
    },
}

pub(super) trait ScreenSource: Send + Sync {
    /// `None` when the display is gone.
    fn find(&self, display: DisplayId) -> Result<Option<Screen>>;
    /// Creates a stream that will report to `events` once started.
    fn open(
        &self,
        screen: &Screen,
        config: &StreamConfig,
        events: StreamEvents,
    ) -> Result<Arc<dyn CaptureStream>>;
}

/// One capture stream. Every method blocks until the change took effect.
pub(super) trait CaptureStream: Send + Sync {
    fn start(&self) -> Result<()>;
    /// Stops capturing. Errors do not matter to anyone by then.
    fn stop(&self);
    /// Stops delivering events to the capture queue.
    fn detach(&self);
    fn set_config(&self, config: &StreamConfig) -> Result<()>;
    fn set_screen(&self, screen: &Screen) -> Result<()>;
}

/// Carries one stream's events to its [`Capture`]. Outdated streams are ignored.
#[derive(Clone)]
pub(super) struct StreamEvents {
    capture: Weak<Capture>,
    stream_id: u64,
    pub queue: DispatchRetained<DispatchQueue>,
}

impl StreamEvents {
    #[cfg(test)]
    pub(super) fn nowhere(queue: DispatchRetained<DispatchQueue>) -> Self {
        Self {
            capture: Weak::new(),
            stream_id: 0,
            queue,
        }
    }

    /// Must be called on `queue`.
    pub(super) fn deliver(&self, event: StreamEvent) {
        if let Some(capture) = self.capture.upgrade() {
            capture.handle(self.stream_id, event);
        }
    }

    pub(super) fn stopped(&self, error: String) {
        let events = self.clone();
        self.queue
            .exec_async(move || events.deliver(StreamEvent::Stopped { error }));
    }
}

/// What the session thinks the stream looks like.
struct Control {
    stream: Option<(Arc<dyn CaptureStream>, StreamConfig)>,
    next_stream_id: u64,
    display: DisplayId,
    native_size: (i64, i64),
    fps: i64,
    show_cursor: bool,
    limits: Option<CaptureLimits>,
    max_size: Option<(i64, i64)>,
}

impl Control {
    fn config(&self, wide_gamut: bool) -> StreamConfig {
        let limits = self.limits.unwrap_or(CaptureLimits {
            block_size: 1,
            max_blocks_per_frame: i64::MAX,
            max_blocks_per_second: i64::MAX,
        });
        StreamConfig {
            size: fitted_pixel_size(self.native_size, self.fps, &limits, self.max_size),
            fps: self.fps,
            show_cursor: self.show_cursor,
            wide_gamut,
        }
    }

    fn set_stream_config(&mut self, config: StreamConfig) {
        if let Some((_, current)) = &mut self.stream {
            *current = config;
        }
    }
}

/// What to capture, as negotiated with the viewer.
#[derive(Debug, Clone, Copy)]
pub(super) struct CaptureRequest {
    pub display: DisplayId,
    pub fps: i64,
    pub limits: CaptureLimits,
    pub max_size: Option<(i64, i64)>,
    pub show_cursor: bool,
}

struct FrameState {
    active_stream: Option<u64>,
    wide_gamut: bool,
    /// Pictures of unknown colour space arrive while the stream changes its own.
    changing_colors: bool,
    fps: i64,
    awaiting_first_picture: bool,
    force_next_keyframe: bool,
    first_picture: Option<Image>,
    last_picture: Option<Image>,
    last_submission_ns: i64,
    last_content_ns: i64,
    last_content_host_ns: i64,
    last_was_motion: bool,
    motion_interval_ms: i64,
    settle_frames_left: usize,
    settle_armed: bool,
    drop_retries_left: u32,
    drop_retry_armed: bool,
    /// The picture stopped moving and is only being sharpened.
    still: bool,
}

struct Timers {
    settle: QueueTimer,
    drop_retry: QueueTimer,
}

pub(super) struct Capture {
    this: Weak<Self>,
    queue: DispatchRetained<DispatchQueue>,
    source: Arc<dyn ScreenSource>,
    sink: Arc<dyn PictureSink>,
    stopped: AtomicBool,
    control: Mutex<Control>,
    /// Taken by work on `queue` and by session threads; never by encoder callbacks, which can run
    /// inside [`PictureSink::push`] and therefore hop to `queue` first.
    frames: Mutex<FrameState>,
    timers: Timers,
    on_stopped: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl Capture {
    pub(super) fn new(source: Arc<dyn ScreenSource>, sink: Arc<dyn PictureSink>) -> Arc<Self> {
        let attributes = DispatchQueueAttr::with_qos_class(
            DispatchQueueAttr::SERIAL,
            DispatchQoS::UserInteractive,
            0,
        );
        let queue = DispatchQueue::new("Remota.capture", Some(&attributes));
        Arc::new_cyclic(|this: &Weak<Self>| {
            let timer = |fire: fn(&Self)| {
                let this = this.clone();
                QueueTimer::new(&queue, move || {
                    if let Some(capture) = this.upgrade() {
                        fire(&capture);
                    }
                })
            };
            let timers = Timers {
                settle: timer(Self::settle),
                drop_retry: timer(Self::retry_dropped),
            };
            Self {
                this: this.clone(),
                source,
                sink,
                stopped: AtomicBool::new(false),
                control: Mutex::new(Control {
                    stream: None,
                    next_stream_id: 1,
                    display: 0,
                    native_size: (2, 2),
                    fps: 60,
                    show_cursor: false,
                    limits: None,
                    max_size: None,
                }),
                frames: Mutex::new(FrameState {
                    active_stream: None,
                    wide_gamut: false,
                    changing_colors: false,
                    fps: 60,
                    awaiting_first_picture: true,
                    force_next_keyframe: false,
                    first_picture: None,
                    last_picture: None,
                    last_submission_ns: 0,
                    last_content_ns: 0,
                    last_content_host_ns: 0,
                    last_was_motion: false,
                    motion_interval_ms: 0,
                    settle_frames_left: 0,
                    settle_armed: false,
                    drop_retries_left: 0,
                    drop_retry_armed: false,
                    still: false,
                }),
                timers,
                on_stopped: OnceLock::new(),
                queue,
            }
        })
    }

    /// `callback` runs on the capture queue when the system ends the stream.
    pub(super) fn on_stopped(&self, callback: impl Fn() + Send + Sync + 'static) {
        // Set once, by the session that owns the capture.
        let _ = self.on_stopped.set(Box::new(callback));
    }

    fn on_queue(&self, work: impl FnOnce(&Self) + Send + 'static) {
        let this = self.this.clone();
        self.queue.exec_async(move || {
            if let Some(capture) = this.upgrade() {
                work(&capture);
            }
        });
    }

    // -----------------------------------------------------------------------------------------
    // Stream control, called by the session

    pub(super) fn stream(&self) -> Option<Arc<dyn CaptureStream>> {
        self.control
            .lock()
            .stream
            .as_ref()
            .map(|(stream, _)| stream.clone())
    }

    /// Forgets the stream and ignores whatever it still delivers.
    pub(super) fn take_stream(&self) -> Option<Arc<dyn CaptureStream>> {
        let stream = self.control.lock().stream.take();
        self.frames.lock().active_stream = None;
        stream.map(|(stream, _)| stream)
    }

    /// Ends all picture work for good.
    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.on_queue(|capture| {
            let mut frames = capture.frames.lock();
            capture.forget_pictures(&mut frames);
            frames.still = false;
            frames.last_was_motion = false;
            frames.last_content_host_ns = 0;
        });
    }

    pub(super) fn reset_for_restart(&self) {
        let mut frames = self.frames.lock();
        self.forget_pictures(&mut frames);
        frames.still = false;
        frames.last_was_motion = false;
        frames.last_content_host_ns = 0;
        frames.force_next_keyframe = true;
    }

    pub(super) fn prepare(&self, request: &CaptureRequest) -> Result<()> {
        {
            let mut control = self.control.lock();
            control.fps = request.fps;
            control.limits = Some(request.limits);
            control.max_size = request.max_size;
            control.show_cursor = request.show_cursor;
        }
        self.open(request.display)
    }

    /// Opens a new stream with the settings of the last one.
    pub(super) fn reopen(&self, display: DisplayId) -> Result<()> {
        if self.control.lock().limits.is_none() {
            return Err(PlatformError::internal("Capture stream is not configured."));
        }
        self.open(display)
    }

    fn open(&self, display: DisplayId) -> Result<()> {
        let fps = {
            let mut control = self.control.lock();
            control.display = display;
            control.fps
        };
        self.set_queue_fps(fps);
        let screen = self.source.find(display)?.ok_or_else(|| {
            PlatformError::internal("The selected display is no longer available.")
        })?;
        self.check_running()?;
        let (stream_id, config) = {
            let mut control = self.control.lock();
            control.native_size = screen.pixel_size;
            control.next_stream_id += 1;
            (control.next_stream_id, control.config(screen.wide_gamut))
        };
        {
            let mut frames = self.frames.lock();
            frames.active_stream = Some(stream_id);
            frames.wide_gamut = screen.wide_gamut;
            frames.changing_colors = false;
        }
        let events = StreamEvents {
            capture: self.this.clone(),
            stream_id,
            queue: self.queue.clone(),
        };
        let opened = self
            .source
            .open(&screen, &config, events)
            .and_then(|stream| {
                self.check_running().inspect_err(|_| stream.detach())?;
                Ok(stream)
            });
        match opened {
            Ok(stream) => {
                self.control.lock().stream = Some((stream, config));
                Ok(())
            }
            Err(error) => {
                let mut frames = self.frames.lock();
                if frames.active_stream == Some(stream_id) {
                    frames.active_stream = None;
                }
                Err(error)
            }
        }
    }

    fn check_running(&self) -> Result<()> {
        if self.stopped.load(Ordering::SeqCst) {
            Err(session_closed())
        } else {
            Ok(())
        }
    }

    fn set_queue_fps(&self, fps: i64) {
        let mut frames = self.frames.lock();
        frames.fps = fps.max(1);
        frames.motion_interval_ms = 0;
    }

    /// Changes the frame rate or cursor. Without a stream, the next one starts with them.
    pub(super) fn update(&self, fps: Option<i64>, show_cursor: Option<bool>) -> Result<()> {
        if let Some(fps) = fps {
            self.control.lock().fps = fps;
            self.set_queue_fps(fps);
        }
        let (stream, config) = {
            let mut control = self.control.lock();
            control.show_cursor = show_cursor.unwrap_or(control.show_cursor);
            let Some((stream, mut config)) = control.stream.clone() else {
                return Ok(());
            };
            if fps.is_some() {
                config = control.config(config.wide_gamut);
            }
            config.show_cursor = show_cursor.unwrap_or(config.show_cursor);
            control.set_stream_config(config);
            (stream, config)
        };
        stream.set_config(&config)
    }

    /// Follows a change of the captured display's resolution or colours.
    pub(super) fn refresh_geometry(&self) -> Result<()> {
        let (stream, previous, display) = {
            let control = self.control.lock();
            let Some((stream, config)) = control.stream.clone() else {
                return Ok(());
            };
            (stream, config, control.display)
        };
        if display == 0 {
            return Ok(());
        }
        let Some(screen) = self.source.find(display)? else {
            return Ok(());
        };
        self.check_running()?;
        let config = {
            let mut control = self.control.lock();
            control.native_size = screen.pixel_size;
            let config = control.config(screen.wide_gamut);
            control.set_stream_config(config);
            config
        };
        let recolored = config.wide_gamut != previous.wide_gamut;
        if recolored {
            self.frames.lock().changing_colors = true;
        }
        let applied = stream
            .set_screen(&screen)
            .and_then(|()| stream.set_config(&config));
        if applied.is_err() {
            let config = StreamConfig {
                wide_gamut: previous.wide_gamut,
                ..config
            };
            self.control.lock().set_stream_config(config);
        }
        if recolored {
            match &applied {
                Ok(()) => self.start_over_with_colors(&mut self.frames.lock(), config.wide_gamut),
                Err(_) => self.frames.lock().changing_colors = false,
            }
        }
        applied
    }

    pub(super) fn switch_display(
        &self,
        display: DisplayId,
        fps: Option<i64>,
        show_cursor: Option<bool>,
    ) -> Result<()> {
        if self.stream().is_none() {
            return Err(PlatformError::internal("Capture stream is not active."));
        }
        let screen = self
            .source
            .find(display)?
            .ok_or_else(|| PlatformError::internal("Display not found."))?;
        let (stream, previous, undo, config) = {
            let mut control = self.control.lock();
            // The session may have closed during the lookup.
            let Some((stream, previous)) = control.stream.clone() else {
                return Err(session_closed());
            };
            let undo = (control.display, control.native_size, control.fps);
            control.display = display;
            control.native_size = screen.pixel_size;
            control.fps = fps.unwrap_or(control.fps);
            control.show_cursor = show_cursor.unwrap_or(previous.show_cursor);
            let config = control.config(screen.wide_gamut);
            control.set_stream_config(config);
            (stream, previous, undo, config)
        };
        let recolored = config.wide_gamut != previous.wide_gamut;
        if recolored {
            self.frames.lock().changing_colors = true;
        }
        let configured = stream.set_config(&config);
        let applied = configured.clone().and_then(|()| {
            {
                let mut frames = self.frames.lock();
                frames.fps = config.fps.max(1);
                frames.motion_interval_ms = 0;
                self.disarm_settle(&mut frames);
                self.cancel_drop_retry(&mut frames);
                self.start_over_with_colors(&mut frames, config.wide_gamut);
            }
            stream.set_screen(&screen)
        });
        if applied.is_ok() {
            return Ok(());
        }
        let restored = {
            let mut control = self.control.lock();
            (control.display, control.native_size, control.fps) = undo;
            control.show_cursor = previous.show_cursor;
            let config = control.config(previous.wide_gamut);
            control.set_stream_config(config);
            config
        };
        if configured.is_err() {
            self.frames.lock().changing_colors = false;
            return applied;
        }
        self.frames.lock().changing_colors = recolored;
        if stream.set_config(&restored).is_ok() {
            self.start_over_with_colors(&mut self.frames.lock(), previous.wide_gamut);
        } else {
            self.control.lock().set_stream_config(StreamConfig {
                wide_gamut: config.wide_gamut,
                ..restored
            });
            self.frames.lock().changing_colors = false;
        }
        applied
    }

    fn start_over_with_colors(&self, frames: &mut FrameState, wide_gamut: bool) {
        frames.wide_gamut = wide_gamut;
        frames.changing_colors = false;
        frames.first_picture = None;
        frames.last_picture = None;
        frames.force_next_keyframe = true;
    }

    // -----------------------------------------------------------------------------------------
    // Pictures

    pub(super) fn viewer_has_picture(&self) {
        self.on_queue(|capture| {
            let mut frames = capture.frames.lock();
            frames.awaiting_first_picture = false;
            frames.first_picture = None;
        });
    }

    pub(super) fn request_keyframe(&self) {
        self.on_queue(|capture| {
            let mut frames = capture.frames.lock();
            let Some(image) = frames.last_picture.clone() else {
                return;
            };
            frames.drop_retries_left = frames.drop_retries_left.max(MAX_DROP_RETRIES);
            capture.sink.set_still(false);
            capture.submit(&mut frames, &image, host_time_ns(), true);
        });
    }

    /// The encoder threw the last picture away; send it again soon.
    pub(super) fn note_frame_dropped(&self) {
        self.on_queue(|capture| {
            let mut frames = capture.frames.lock();
            if frames.last_picture.is_none() || frames.drop_retries_left == 0 {
                return;
            }
            let delay = if frames.still {
                STILL_DROP_RETRY_DELAY_MS
            } else {
                frames.quiet_delay_ms()
            };
            frames.drop_retries_left -= 1;
            frames.settle_armed = false;
            capture.timers.settle.disarm();
            frames.drop_retry_armed = true;
            capture
                .timers
                .drop_retry
                .arm(millis(delay), DROP_RETRY_LEEWAY);
        });
    }

    fn retry_dropped(&self) {
        let mut frames = self.frames.lock();
        if !std::mem::take(&mut frames.drop_retry_armed) {
            return;
        }
        let Some(image) = frames.last_picture.clone() else {
            return;
        };
        let now = host_time_ns();
        let quiet = frames.still
            || !frames.last_was_motion
            || now - frames.last_content_host_ns >= frames.quiet_delay_ms() * MS;
        if quiet {
            frames.still = true;
            self.sink.set_still(true);
        }
        self.submit(&mut frames, &image, now, false);
        self.schedule_settle(&mut frames);
    }

    /// Sends the last picture once more, so the encoder can make it sharper.
    fn settle(&self) {
        let mut frames = self.frames.lock();
        if !frames.settle_armed {
            return;
        }
        let Some(image) = frames
            .last_picture
            .clone()
            .filter(|_| frames.settle_frames_left > 0)
        else {
            self.disarm_settle(&mut frames);
            return;
        };
        frames.settle_frames_left -= 1;
        frames.still = true;
        self.sink.set_still(true);
        self.submit(&mut frames, &image, host_time_ns(), false);
        self.schedule_settle(&mut frames);
    }

    fn schedule_settle(&self, frames: &mut FrameState) {
        if frames.settle_frames_left == 0 || frames.last_picture.is_none() {
            self.disarm_settle(frames);
            return;
        }
        let step = SETTLE_INTERVALS_MS.len() - frames.settle_frames_left;
        let mut delay = SETTLE_INTERVALS_MS[step];
        if step == 0 {
            delay = delay.max(frames.quiet_delay_ms());
        }
        frames.settle_armed = true;
        self.timers.settle.arm(millis(delay), SETTLE_LEEWAY);
    }

    fn disarm_settle(&self, frames: &mut FrameState) {
        frames.settle_armed = false;
        frames.settle_frames_left = 0;
        self.timers.settle.disarm();
    }

    fn cancel_drop_retry(&self, frames: &mut FrameState) {
        frames.drop_retry_armed = false;
        self.timers.drop_retry.disarm();
    }

    fn forget_pictures(&self, frames: &mut FrameState) {
        self.disarm_settle(frames);
        self.cancel_drop_retry(frames);
        frames.first_picture = None;
        frames.last_picture = None;
    }

    fn submit(&self, frames: &mut FrameState, image: &Image, timestamp_ns: i64, keyframe: bool) {
        // Encoders need strictly increasing timestamps.
        let timestamp_ns = timestamp_ns.max(frames.last_submission_ns + MS);
        frames.last_submission_ns = timestamp_ns;
        self.sink.push(image, timestamp_ns, keyframe);
    }

    fn handle(&self, stream_id: u64, event: StreamEvent) {
        let mut frames = self.frames.lock();
        if frames.active_stream != Some(stream_id) {
            return;
        }
        match event {
            StreamEvent::Stopped { error } => self.handle_stopped(frames, &error),
            _ if frames.changing_colors => {}
            StreamEvent::Picture {
                image,
                timestamp_ns,
            } => {
                tag_color_space(&image, frames.wide_gamut);
                if frames.awaiting_first_picture {
                    frames.first_picture = Some(image.clone());
                }
                self.handle_picture(&mut frames, image, timestamp_ns);
            }
            StreamEvent::Idle { timestamp_ns } => {
                let due = timestamp_ns - frames.last_submission_ns >= FIRST_PICTURE_REPEAT_NS;
                if let Some(image) = frames.first_picture.clone().filter(|_| due) {
                    let keyframe = std::mem::take(&mut frames.force_next_keyframe);
                    self.submit(&mut frames, &image, timestamp_ns, keyframe);
                }
            }
            StreamEvent::Blank => self.forget_pictures(&mut frames),
        }
    }

    fn handle_picture(&self, frames: &mut FrameState, image: Image, timestamp_ns: i64) {
        let had_content = frames.last_content_ns > 0;
        let gap = if had_content {
            timestamp_ns - frames.last_content_ns
        } else {
            0
        };
        if gap > 0 && gap <= FAST_MOTION_GAP_NS {
            frames.motion_interval_ms = (gap + MS - 1) / MS;
        }
        frames.last_content_ns = timestamp_ns;
        frames.last_content_host_ns = host_time_ns();
        frames.last_was_motion = had_content && gap <= MOTION_GAP_NS;
        frames.last_picture = Some(image.clone());
        self.cancel_drop_retry(frames);
        frames.still = false;
        self.sink.set_still(false);
        frames.drop_retries_left = MAX_DROP_RETRIES;
        if frames.last_was_motion {
            frames.settle_frames_left = SETTLE_INTERVALS_MS.len();
            self.schedule_settle(frames);
        } else {
            self.disarm_settle(frames);
        }
        let keyframe = std::mem::take(&mut frames.force_next_keyframe);
        self.submit(frames, &image, timestamp_ns, keyframe);
    }

    fn handle_stopped(&self, mut frames: MutexGuard<'_, FrameState>, error: &str) {
        frames.active_stream = None;
        self.forget_pictures(&mut frames);
        drop(frames);
        log::warn!("Screen capture stopped: {error}");
        if let Some(callback) = self.on_stopped.get() {
            callback();
        }
    }
}

impl FrameState {
    fn quiet_delay_ms(&self) -> i64 {
        if !self.last_was_motion {
            return INITIAL_DROP_RETRY_DELAY_MS;
        }
        let frame_ms = (1000 + self.fps - 1) / self.fps;
        INITIAL_DROP_RETRY_DELAY_MS.max(frame_ms.max(self.motion_interval_ms) * 2 + 12)
    }
}

fn millis(ms: i64) -> Duration {
    Duration::from_millis(ms.unsigned_abs())
}

fn tag_color_space(image: &Image, wide_gamut: bool) {
    // SAFETY: attachments may be set on any live buffer; keys and values are the documented pairs.
    unsafe {
        let primaries = match wide_gamut {
            true => kCVImageBufferColorPrimaries_P3_D65,
            false => kCVImageBufferColorPrimaries_ITU_R_709_2,
        };
        for (key, value) in [
            (kCVImageBufferColorPrimariesKey, primaries),
            (
                kCVImageBufferTransferFunctionKey,
                kCVImageBufferTransferFunction_sRGB,
            ),
            (
                kCVImageBufferYCbCrMatrixKey,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            ),
        ] {
            image.set_attachment(key, value, CVAttachmentMode::ShouldPropagate);
        }
    }
}

#[cfg(test)]
mod tests;
