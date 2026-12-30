//! Request-phase timing logs. Enable with `RUST_LOG=maxio::perf=trace` (all phases)
//! or `RUST_LOG=maxio::perf=debug` (phases of 5ms or more). Phases of 1s or more
//! are logged at WARN, so they show at the default log level.
//!
//! Put path: `storage_write_object` (hash + temp write), `storage_publish_object`
//! (rename + cache update). Client body reads are intentionally untimed.

use std::time::{Duration, Instant};

pub const TARGET: &str = "maxio::perf";

/// Phases at or above this duration log at DEBUG.
const DEBUG_THRESHOLD: Duration = Duration::from_millis(5);
/// Phases at or above this duration log at WARN; normal large transfers stay below it.
const WARN_THRESHOLD: Duration = Duration::from_secs(1);

#[inline]
pub fn log(phase: &str, elapsed: Duration, detail: &str) {
    let us = elapsed.as_micros();
    if elapsed >= WARN_THRESHOLD {
        tracing::warn!(target: TARGET, phase, elapsed_us = us, detail);
    } else if elapsed >= DEBUG_THRESHOLD {
        tracing::debug!(target: TARGET, phase, elapsed_us = us, detail);
    } else {
        tracing::trace!(target: TARGET, phase, elapsed_us = us, detail);
    }
}

#[inline]
pub fn start() -> Instant {
    Instant::now()
}

#[inline]
pub fn done(phase: &str, started: Instant) {
    log(phase, started.elapsed(), "");
}

#[inline]
pub fn done_detail(phase: &str, started: Instant, detail: &str) {
    log(phase, started.elapsed(), detail);
}
