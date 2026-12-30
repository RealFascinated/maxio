//! Startup raise of the open-file limit. Every client connection holds a file
//! descriptor, so the common 1024 soft limit caps concurrent connections and
//! makes `accept()` fail with EMFILE once they are exhausted.

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

/// Raises the soft `RLIMIT_NOFILE` to the hard limit and logs the old and new
/// values. A limit that cannot be raised, or a failed raise, is logged as a
/// warning and startup continues: a low limit only restricts concurrency.
pub fn raise_open_file_limit() {
    let current = getrlimit(Resource::Nofile);
    let raised = Rlimit {
        current: current.maximum,
        maximum: current.maximum,
    };

    match setrlimit(Resource::Nofile, raised) {
        Ok(()) if raised.current == current.current => tracing::info!(
            "open file limit is {}, already at the hard limit",
            describe(current.current)
        ),
        Ok(()) => tracing::info!(
            "open file limit raised: {} -> {}",
            describe(current.current),
            describe(raised.current)
        ),
        Err(error) => tracing::warn!(
            "could not raise open file limit from {} (hard limit {}): {error}; continuing with the current limit",
            describe(current.current),
            describe(current.maximum)
        ),
    }
}

/// Formats an rlimit value, where `None` means unlimited.
fn describe(limit: Option<u64>) -> String {
    match limit {
        Some(value) => value.to_string(),
        None => "unlimited".to_string(),
    }
}
