//! Getting a scan out of the process: for another tool to read, or for a later
//! run of this one to compare against.

pub mod ncdu;
pub mod snapshot;

pub use snapshot::{Change, Snapshot, compare, mismatch};

/// Now, as Unix seconds. Zero if the clock is before the epoch.
pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs() as i64)
        .unwrap_or(0)
}
