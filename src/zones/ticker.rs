//! The clock that drives the automation. Every [`INTERVAL`] it reconciles
//! the zones and closes forgotten timers; when a zone event arrives
//! (`Puffin::zone_wake`), it reconciles at once the zones of the people whose
//! events came in; wakes never hold up the full tick. Once a night, at [`PRUNE_HOUR`] local time (or on the
//! first tick after it), it runs the privacy clean-up.
//!
//! Each zone is reconciled on its own connection call and in its own
//! transaction: a zone that fails (or panics) is logged and the others go
//! on. "Now" is always the app's clock (`Puffin::clock`), so tests drive the
//! ticker with a manual clock through [`tick`] and [`wake`].

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, params};
use vole_kit::http::ApiError;

use super::machine::ACT_WINDOW;
use super::reconcile::{self, Report};
use crate::Puffin;
use crate::db::{ts, whole_seconds};
use crate::entries::timer::close_stale;
use crate::{org, period, privacy};

/// How often the ticker runs without being woken.
pub const INTERVAL: Duration = Duration::from_secs(30);
/// The local hour of the nightly clean-up.
pub const PRUNE_HOUR: i8 = 3;

/// How old the last full tick may get before `/healthz/ticker` answers 503: ten
/// intervals, so one slow tick or a busy database does not set it off.
pub const STALE_AFTER: SignedDuration = SignedDuration::from_mins(5);

/// When the ticker last finished a full tick, by the app clock; shared with
/// `/healthz/ticker`, so a ticker that died or hangs shows on that check.
/// Empty until a ticker is started in this process.
#[derive(Clone, Debug)]
pub struct LastTick(Arc<AtomicI64>);

/// The value of a [`LastTick`] no ticker has stamped.
const NO_TICKER: i64 = i64::MIN;

impl Default for LastTick {
    fn default() -> Self {
        LastTick(Arc::new(AtomicI64::new(NO_TICKER)))
    }
}

impl LastTick {
    /// Records a full tick (or a ticker start) at `at`.
    pub fn stamp(&self, at: Timestamp) {
        self.0.store(at.as_second(), Ordering::Relaxed);
    }

    /// The last stamp, if a ticker has made one.
    pub fn get(&self) -> Option<Timestamp> {
        match self.0.load(Ordering::Relaxed) {
            NO_TICKER => None,
            secs => Timestamp::from_second(secs).ok(),
        }
    }
}

/// How long ago the last full tick was, when that is more than
/// [`STALE_AFTER`] at the app clock's now. `None` while the ticker keeps up,
/// and when no ticker was started in this process.
///
/// It reads the app clock, as the stamps do (so tests can drive it), and in
/// production that is the wall clock. A forward step of the system clock
/// by more than [`STALE_AFTER`] (NTP correcting a board without a
/// real-time clock after boot, say) shows a stall until the next full tick,
/// at most one [`INTERVAL`] later; a backward step hides a real stall for
/// the size of the step. Both are short-lived or rare, which is acceptable
/// for a health check.
pub fn stalled(p: &Puffin) -> Option<SignedDuration> {
    let last = p.last_tick.get()?;
    let age = p.clock.now().duration_since(last);
    (age > STALE_AFTER).then_some(age)
}

/// What one tick did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Zones reconciled.
    pub zones: usize,
    /// What the zones changed, added up.
    pub entries: Report,
    /// Forgotten timers closed.
    pub timers_closed: usize,
}

/// Starts the ticker on the runtime; it runs until the process ends.
pub fn spawn(p: Puffin) -> tokio::task::JoinHandle<()> {
    spawn_every(p, INTERVAL)
}

/// [`spawn`] with a full tick every `interval` (tests use a short one). A
/// full tick runs whenever `interval` has passed since the last one, however
/// many wakes come in between, so a stream of zone events never holds up
/// the forgotten-timer close, other zones' deadlines or the clean-up.
pub fn spawn_every(p: Puffin, interval: Duration) -> tokio::task::JoinHandle<()> {
    // A fresh ticker counts as on time until its first full tick is due.
    p.last_tick.stamp(p.clock.now());
    tokio::spawn(async move {
        let mut pruned: Option<Date> = None;
        let mut seen_event = 0;
        let mut last_full: Option<Instant> = None;
        let mut woken = false;
        loop {
            if last_full.is_none_or(|t| t.elapsed() >= interval) {
                last_full = Some(Instant::now());
                // Everything up to here is covered by the full tick.
                match p.core.with_conn(move |c| newest_event(c, seen_event)).await {
                    Ok(id) => seen_event = id,
                    Err(err) => tracing::warn!(%err, "zone ticker: no event log"),
                }
                match tick(&p).await {
                    Ok(_) => p.last_tick.stamp(p.clock.now()),
                    Err(err) => tracing::warn!(%err, "zone ticker failed"),
                }
                match prune_if_due(&p, pruned).await {
                    Ok(day) => pruned = day,
                    Err(err) => tracing::warn!(%err, "nightly clean-up failed"),
                }
            } else if woken {
                match wake(&p, seen_event).await {
                    Ok((_, id)) => seen_event = id,
                    Err(err) => tracing::warn!(%err, "zone ticker failed"),
                }
            }
            let wait = last_full.map_or(Duration::ZERO, |t| interval.saturating_sub(t.elapsed()));
            woken = tokio::select! {
                () = tokio::time::sleep(wait) => false,
                () = p.zone_wake.notified() => true,
            };
        }
    })
}

/// One full tick at the app clock's now: reconciles every active zone with
/// a project that has events in the act window or an open entry, then
/// closes the organisation's forgotten timers.
pub async fn tick(p: &Puffin) -> Result<TickReport, ApiError> {
    let now = whole_seconds(p.clock.now());
    let ids = p.core.with_conn(move |c| due_zones(c, now, None)).await?;
    let mut report = reconcile_each(p, now, ids).await;
    // Every organisation closes its own forgotten timers, each after its
    // own limit.
    report.timers_closed = p
        .core
        .with_conn(move |c| {
            let mut closed = 0;
            for o in org::all(c)? {
                closed += close_stale(c, now, o.id, o.max_timer_hours)?.len();
            }
            Ok(closed)
        })
        .await?;
    Ok(report)
}

/// A tick after a wake: reconciles only the zones of the people whose events
/// came in after event row `after`. Returns what it did and the newest event
/// row id (the next wake's `after`).
pub async fn wake(p: &Puffin, after: i64) -> Result<(TickReport, i64), ApiError> {
    let now = whole_seconds(p.clock.now());
    let (ids, newest) = p
        .core
        .with_conn(move |c| {
            let newest = newest_event(c, after)?;
            Ok((due_zones(c, now, Some(after))?, newest))
        })
        .await?;
    Ok((reconcile_each(p, now, ids).await, newest))
}

/// Reconciles each zone in `ids` on its own connection call: a zone that
/// fails is logged and the rest go on.
async fn reconcile_each(p: &Puffin, now: Timestamp, ids: Vec<i64>) -> TickReport {
    let mut report = TickReport::default();
    for id in ids {
        match p.core.with_conn(move |c| reconcile_zone(c, id, now)).await {
            Ok(r) => {
                report.zones += 1;
                report.entries += r;
            }
            Err(err) => tracing::warn!(zone = id, %err, "reconciling a zone failed"),
        }
    }
    report
}

/// Reconciles zone `zone_id` at `now` with the instance's time zone.
pub fn reconcile_zone(conn: &Connection, zone_id: i64, now: Timestamp) -> rusqlite::Result<Report> {
    let timezone = org::timezone(conn)?;
    let Some(zone) = super::get(conn, zone_id)? else {
        return Ok(Report::default());
    };
    let rules = super::rules(&zone, period::tz_from_name(&timezone));
    reconcile::reconcile(conn, &zone, &rules, now)
}

/// The newest event row id (`after` when there is none newer).
fn newest_event(conn: &Connection, after: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT MAX(?1, COALESCE(MAX(id), 0)) FROM zone_events",
        params![after],
        |r| r.get(0),
    )
}

/// The active zones with a project that have recorded events in the act
/// window or an open entry, in every organisation; with `after`, only those
/// of people with an event row after it.
fn due_zones(conn: &Connection, now: Timestamp, after: Option<i64>) -> rusqlite::Result<Vec<i64>> {
    let act_from = now.checked_sub(ACT_WINDOW).unwrap_or(Timestamp::MIN);
    let mut stmt = conn.prepare(
        "SELECT z.id FROM zones z
          WHERE z.active = 1 AND z.project_id IS NOT NULL
            AND (?2 IS NULL
                 OR z.user_id IN (SELECT user_id FROM zone_events WHERE id > ?2))
            AND (EXISTS (SELECT 1 FROM zone_events e
                          WHERE e.zone_id = z.id AND e.outcome = 'recorded'
                            AND e.occurred_at >= ?1)
                 OR EXISTS (SELECT 1 FROM time_entries t
                             WHERE t.zone_id = z.id AND t.end_at IS NULL))
          ORDER BY z.id",
    )?;
    stmt.query_map(params![ts(act_from), after], |r| r.get(0))?
        .collect()
}

/// The day to run the nightly clean-up for at `now`, or `None` when it is
/// not due: it runs once a local day, from [`PRUNE_HOUR`] on. `last` is the
/// day it last ran.
pub fn prune_due(last: Option<Date>, now: Timestamp, tz: &TimeZone) -> Option<Date> {
    let local = now.to_zoned_datetime(tz.clone());
    let today = local.date();
    (local.hour() >= PRUNE_HOUR && last != Some(today)).then_some(today)
}

async fn prune_if_due(p: &Puffin, last: Option<Date>) -> Result<Option<Date>, ApiError> {
    let now = p.clock.now();
    let zone = p.core.with_conn(|c| org::timezone(c)).await?;
    let Some(day) = prune_due(last, now, &period::tz_from_name(&zone)) else {
        return Ok(last);
    };
    let dir = p.data_dir.clone();
    let pruned = p
        .core
        .with_conn(move |c| privacy::nightly(c, &dir, now))
        .await?;
    tracing::debug!(?pruned, "nightly clean-up");
    Ok(Some(day))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oslo() -> TimeZone {
        TimeZone::get("Europe/Oslo").unwrap()
    }

    fn utc(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn prune_runs_once_a_night_from_three() {
        let tz = oslo();
        let day: Date = "2026-12-10".parse().unwrap();
        // 02:59 local: not yet.
        assert_eq!(prune_due(None, utc("2026-12-10T01:59:00Z"), &tz), None);
        // 03:00 local: due.
        assert_eq!(prune_due(None, utc("2026-12-10T02:00:00Z"), &tz), Some(day));
        // Later the same day, after it ran: not again.
        assert_eq!(prune_due(Some(day), utc("2026-12-10T20:00:00Z"), &tz), None);
        // The next night.
        assert_eq!(
            prune_due(Some(day), utc("2026-12-11T02:00:00Z"), &tz),
            Some(day.tomorrow().unwrap())
        );
        // Started in the afternoon: runs on the first tick.
        assert_eq!(prune_due(None, utc("2026-12-10T14:00:00Z"), &tz), Some(day));
    }

    #[test]
    fn prune_follows_the_spring_night() {
        // 2026-03-29: 02:00 local does not exist; 03:00 CEST is 01:00Z.
        let tz = oslo();
        assert_eq!(prune_due(None, utc("2026-03-29T00:59:59Z"), &tz), None);
        assert_eq!(
            prune_due(None, utc("2026-03-29T01:00:00Z"), &tz),
            Some("2026-03-29".parse().unwrap())
        );
    }
}
