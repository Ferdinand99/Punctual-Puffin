//! Privacy: the nightly clean-up (and, later, deleting a person's data).
//!
//! The clean-up itself comes with the privacy work; until then [`prune`]
//! removes nothing. Whatever it removes later, it must keep the zone events
//! the reconciler reads (`zones::machine::LOOKBACK`).

use jiff::Timestamp;
use rusqlite::Connection;

/// What [`prune`] removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// Zone events past their keeping time.
    pub zone_events: usize,
    /// Export log rows past their keeping time.
    pub exports: usize,
}

/// Removes what has passed its keeping time at `now`. The ticker runs it
/// once a night. Nothing is removed yet.
pub fn prune(_conn: &Connection, _now: Timestamp) -> rusqlite::Result<PruneReport> {
    Ok(PruneReport::default())
}
