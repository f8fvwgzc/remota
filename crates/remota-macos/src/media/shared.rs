//! Moving Apple's reference-counted objects between threads.

use std::ops::Deref;

use objc2_core_foundation::{CFArray, CFDictionary, CFRetained, CFString, CFType};
use objc2_core_media::{CMClock, CMSampleBuffer, CMTime, CMTimeRoundingMethod};
use objc2_core_video::CVPixelBuffer;

pub(super) const NANOS_PER_SECOND: i32 = 1_000_000_000;

/// An object the bindings call thread-bound although its framework lets any thread use it.
#[derive(Debug, Clone)]
pub(super) struct ThreadSafe<T>(T);

// SAFETY: `ThreadSafe::new` requires that `T` may be used and released from any thread.
unsafe impl<T> Send for ThreadSafe<T> {}
// SAFETY: as above.
unsafe impl<T> Sync for ThreadSafe<T> {}

impl<T> ThreadSafe<T> {
    /// # Safety
    ///
    /// `value` must be safe to use and release from any thread, also several at once.
    pub(super) unsafe fn new(value: T) -> Self {
        Self(value)
    }
}

impl<T> Deref for ThreadSafe<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

/// A captured picture. Nobody writes to it once it exists.
pub(super) type Image = ThreadSafe<CFRetained<CVPixelBuffer>>;

pub(super) fn image(buffer: CFRetained<CVPixelBuffer>) -> Image {
    // SAFETY: CoreVideo buffers have atomic reference counts and locked attachments, and the
    // pixels of a finished picture are only read.
    unsafe { ThreadSafe::new(buffer) }
}

pub(super) fn cm_time_ns(time: CMTime) -> i64 {
    // SAFETY: a pure conversion of a plain value.
    unsafe { time.convert_scale(NANOS_PER_SECOND, CMTimeRoundingMethod::Default) }.value
}

/// The clock ScreenCaptureKit stamps its frames with.
pub(super) fn host_time_ns() -> i64 {
    // SAFETY: the host clock always exists and may be read from any thread.
    cm_time_ns(unsafe { CMClock::host_time_clock().time() })
}

/// A value from the metadata of the first (and, for video, only) sample in `sample`.
pub(super) fn sample_attachment(
    sample: &CMSampleBuffer,
    key: &CFString,
) -> Option<CFRetained<CFType>> {
    // SAFETY: CoreMedia documents this as an array of dictionaries from strings to objects.
    unsafe {
        let array = sample.sample_attachments_array(false)?;
        let array: CFRetained<CFArray<CFDictionary<CFString, CFType>>> =
            CFRetained::cast_unchecked(array);
        array.get(0)?.get(key)
    }
}

/// Runs `work` on its own thread. False when the system has no thread to spare.
pub(super) fn spawn(name: &str, work: impl FnOnce() + Send + 'static) -> bool {
    let spawned = std::thread::Builder::new().name(name.into()).spawn(work);
    if let Err(error) = &spawned {
        log::error!("Could not start thread {name}: {error}");
    }
    spawned.is_ok()
}
