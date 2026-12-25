//! Sends log records to the unified log and, in a terminal, to standard error.

use log::{LevelFilter, Log, Metadata, Record};
use objc2_foundation::{NSString, ns_string};

unsafe extern "C" {
    fn NSLog(format: &NSString, ...);
}

struct SystemLog;

impl Log for SystemLog {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            let text = NSString::from_str(&format!("{}: {}", record.level(), record.args()));
            // SAFETY: the format takes exactly one object, which outlives the call.
            unsafe { NSLog(ns_string!("%@"), &raw const *text) };
        }
    }

    fn flush(&self) {}
}

/// `REMOTA_LOG=debug` shows more.
pub fn install() {
    let level = std::env::var("REMOTA_LOG")
        .ok()
        .and_then(|level| level.parse().ok());
    log::set_max_level(level.unwrap_or(LevelFilter::Info));
    let _ = log::set_logger(&SystemLog);
}
