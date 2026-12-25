//! A moving test picture, for exercising the encoder and the network without the Screen Recording
//! permission.

use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use parking_lot::Mutex;
use remota_core::Result;
use remota_core::traits::DisplayId;

use super::capture::{
    CaptureStream, Screen, ScreenSource, StreamConfig, StreamEvent, StreamEvents,
};
use super::shared::{Image, host_time_ns, image};

/// Pretends that every display shows the pattern at this size and refresh rate.
pub(super) struct TestPattern {
    pub size: (i64, i64),
    pub refresh_hz: i64,
}

impl ScreenSource for TestPattern {
    fn find(&self, _display: DisplayId) -> Result<Option<Screen>> {
        let even = |size: i64| (size / 2 * 2).max(2);
        Ok(Some(Screen {
            pixel_size: (even(self.size.0), even(self.size.1)),
            wide_gamut: false,
            filter: None,
        }))
    }

    fn open(
        &self,
        _screen: &Screen,
        config: &StreamConfig,
        events: StreamEvents,
    ) -> Result<Arc<dyn CaptureStream>> {
        let shared = Arc::new(Shared {
            config: Mutex::new(*config),
            refresh_hz: self.refresh_hz.max(1),
            stopped: AtomicBool::new(false),
            detached: AtomicBool::new(false),
            events,
        });
        Ok(Arc::new(PatternStream {
            shared,
            thread: Mutex::new(None),
        }))
    }
}

struct Shared {
    config: Mutex<StreamConfig>,
    refresh_hz: i64,
    stopped: AtomicBool,
    detached: AtomicBool,
    events: StreamEvents,
}

struct PatternStream {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl CaptureStream for PatternStream {
    fn start(&self) -> Result<()> {
        let shared = self.shared.clone();
        let thread = thread::Builder::new()
            .name("remota-test-pattern".into())
            .spawn(move || shared.run())?;
        *self.thread.lock() = Some(thread);
        Ok(())
    }

    fn stop(&self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.lock().take()
            && thread.join().is_err()
        {
            log::error!("The test pattern thread panicked");
        }
    }

    fn detach(&self) {
        self.shared.detached.store(true, Ordering::SeqCst);
    }

    fn set_config(&self, config: &StreamConfig) -> Result<()> {
        *self.shared.config.lock() = *config;
        Ok(())
    }

    fn set_screen(&self, _screen: &Screen) -> Result<()> {
        Ok(())
    }
}

impl Drop for PatternStream {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
    }
}

impl Shared {
    fn run(&self) {
        let mut painter: Option<Painter> = None;
        let mut due = Instant::now();
        for frame in 0.. {
            thread::sleep(due.saturating_duration_since(Instant::now()));
            if self.stopped.load(Ordering::SeqCst) {
                return;
            }
            let config = *self.config.lock();
            if painter
                .as_ref()
                .is_none_or(|painter| painter.size != config.size)
            {
                painter = Painter::new(config.size);
            }
            let Some(picture) = painter.as_ref().and_then(|painter| painter.paint(frame)) else {
                self.events
                    .stopped("The test pattern could not be drawn.".into());
                return;
            };
            if !self.detached.load(Ordering::SeqCst) {
                let event = StreamEvent::Picture {
                    image: picture,
                    timestamp_ns: host_time_ns(),
                };
                self.events.queue.exec_sync(|| self.events.deliver(event));
            }
            let rate = self.refresh_hz.min(config.fps).max(1);
            // After a pause, continue from now instead of catching up.
            due = (due + Duration::from_nanos(1_000_000_000 / rate.unsigned_abs()))
                .max(Instant::now());
        }
    }
}

const PERIOD: usize = 512;
const PIXELS_PER_FRAME: usize = 6;
const BLACK: u8 = 16;
const WHITE: u8 = 235;

/// 3 by 5 pixel digits, one row per octal digit from the top.
const DIGITS: [u16; 10] = [
    0o75557, 0o26227, 0o71747, 0o71717, 0o55711, 0o74717, 0o74757, 0o71111, 0o75757, 0o75717,
];

pub(super) struct Painter {
    pub size: (i64, i64),
    pool: CFRetained<CVPixelBufferPool>,
    luma: Vec<u8>,
    chroma: Vec<u8>,
}

impl Painter {
    pub(super) fn new(size: (i64, i64)) -> Option<Self> {
        let width = usize::try_from(size.0).ok()?;
        let wave = |x: usize, low: u8, high: u8| {
            let x = x % PERIOD;
            let height = x.min(PERIOD - x) * 2;
            low + (usize::from(high - low) * height / PERIOD) as u8
        };
        Some(Self {
            size,
            pool: create_pool(size)?,
            luma: (0..width + PERIOD).map(|x| wave(x, 40, 220)).collect(),
            chroma: (0..width + PERIOD)
                .map(|x| {
                    if x % 2 == 0 {
                        wave(x, 80, 180)
                    } else {
                        wave(x + PERIOD / 3, 90, 170)
                    }
                })
                .collect(),
        })
    }

    /// Draws a diagonal gradient that moves with `frame`, and the number itself on top.
    pub(super) fn paint(&self, frame: usize) -> Option<Image> {
        let mut buffer: *mut CVPixelBuffer = ptr::null_mut();
        // SAFETY: the out-pointer outlives the call, which hands over a new reference.
        let buffer = unsafe {
            let status = CVPixelBufferPool::create_pixel_buffer(
                None,
                &self.pool,
                NonNull::from(&mut buffer),
            );
            if status != 0 {
                return None;
            }
            CFRetained::from_raw(NonNull::new(buffer)?)
        };
        // SAFETY: the buffer is new, so nobody else reads or writes it until it is returned.
        let drawn = unsafe {
            if CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) != 0 {
                return None;
            }
            let drawn = self.draw(&buffer, frame);
            CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
            drawn
        };
        drawn.map(|()| image(buffer))
    }

    /// # Safety
    ///
    /// `buffer` must be locked for writing, unshared, and of this painter's size.
    unsafe fn draw(&self, buffer: &CVPixelBuffer, frame: usize) -> Option<()> {
        let (width, height) = (self.size.0 as usize, self.size.1 as usize);
        let shift = |row: usize| (frame * PIXELS_PER_FRAME + row) % PERIOD / 2 * 2;
        for (plane, rows, wave) in [(0, height, &self.luma), (1, height / 2, &self.chroma)] {
            // SAFETY: the buffer is locked, and a row of either plane has `width` bytes.
            unsafe {
                let base =
                    NonNull::new(CVPixelBufferGetBaseAddressOfPlane(buffer, plane))?.cast::<u8>();
                let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, plane);
                for y in 0..rows {
                    let row = std::slice::from_raw_parts_mut(base.add(y * stride).as_ptr(), width);
                    row.copy_from_slice(&wave[shift(y << plane)..][..width]);
                    if plane == 0 {
                        draw_number(row, y, height, frame);
                    }
                }
            }
        }
        Some(())
    }
}

/// Draws the part of `number` that crosses picture row `y`, white on black in the top left corner.
fn draw_number(row: &mut [u8], y: usize, height: usize, number: usize) {
    let scale = (height / 90).max(1);
    let line = y / scale;
    if line >= 7 {
        return;
    }
    let text = number.to_string();
    let end = ((text.len() * 4 + 1) * scale).min(row.len());
    row[..end].fill(BLACK);
    if !(1..=5).contains(&line) {
        return;
    }
    for (index, digit) in text.bytes().enumerate() {
        let bits = DIGITS[usize::from(digit - b'0')] >> ((5 - line) * 3);
        for column in (0..3).filter(|column| bits >> (2 - column) & 1 == 1) {
            let start = (index * 4 + 1 + column) * scale;
            if let Some(pixels) = row.get_mut(start..start + scale) {
                pixels.fill(WHITE);
            }
        }
    }
}

fn create_pool(size: (i64, i64)) -> Option<CFRetained<CVPixelBufferPool>> {
    let format = CFNumber::new_i64(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange.into());
    let (width, height) = (CFNumber::new_i64(size.0), CFNumber::new_i64(size.1));
    let surface = CFDictionary::<CFString, CFType>::empty();
    // SAFETY: constants of the linked framework.
    let keys = unsafe {
        [
            kCVPixelBufferPixelFormatTypeKey,
            kCVPixelBufferWidthKey,
            kCVPixelBufferHeightKey,
            kCVPixelBufferIOSurfacePropertiesKey,
        ]
    };
    let attributes = CFDictionary::<CFString, CFType>::from_slices(
        &keys,
        &[
            format.as_ref(),
            width.as_ref(),
            height.as_ref(),
            surface.as_ref(),
        ],
    );
    let mut pool = ptr::null_mut();
    // SAFETY: the attributes have the documented types; the call hands over a new reference.
    unsafe {
        let status = CVPixelBufferPool::create(
            None,
            None,
            Some(attributes.as_opaque()),
            NonNull::from(&mut pool),
        );
        (status == 0).then_some(())?;
        Some(CFRetained::from_raw(NonNull::new(pool)?))
    }
}
