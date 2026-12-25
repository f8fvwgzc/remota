//! Captures displays and sound and streams them to viewers.

mod capture;
mod cursor;
mod encoder;
mod engine;
mod limits;
mod link;
mod opus;
mod pattern;
mod presence;
mod screen_kit;
mod session;
mod shared;
mod sound;
#[cfg(test)]
mod testing;
mod timer;
mod transport;
mod video;

use std::sync::Arc;

use remota_core::traits::DisplayId;

pub use engine::MediaEngine;

/// Plays one viewer's keyboard and mouse messages on this Mac.
pub trait InputSession: Send + Sync {
    /// Handles one binary control message. Called from the session's thread, in order.
    fn handle(&self, data: &[u8]);
    /// The viewer now looks at another display.
    fn set_display(&self, id: DisplayId);
    /// Lets go of every key and button the viewer still holds. May overlap with `handle`.
    fn release_held(&self);
}

impl InputSession for crate::input::InputSession {
    fn handle(&self, data: &[u8]) {
        self.handle(data);
    }

    fn set_display(&self, id: DisplayId) {
        self.set_display(id);
    }

    fn release_held(&self) {
        self.release_held();
    }
}

/// Creates the [`InputSession`] of a new viewer that starts out on the given display.
pub type InputFactory = Arc<dyn Fn(DisplayId) -> Arc<dyn InputSession> + Send + Sync>;

/// Where pictures and sound come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaSource {
    /// The displays and the system's sound. Needs the Screen Recording permission.
    #[default]
    Screen,
    /// A moving gradient with a frame counter in place of every display, and no sound. Needs no
    /// permission. Only the code that creates the engine can choose it.
    TestPattern {
        width: i64,
        height: i64,
        refresh_hz: i64,
    },
}
