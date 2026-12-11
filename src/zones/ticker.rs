//! The clock that drives the automation: every [`INTERVAL`], and at once
//! when a zone event arrives (`Puffin::zone_wake`), it reconciles the zones
//! and closes forgotten timers. Once a night, at [`PRUNE_HOUR`] local time
//! (or on the first tick after it), it runs the privacy clean-up.
//!
//! "Now" is always the app's clock (`Puffin::clock`), so tests drive the
//! ticker with a manual clock through [`tick`].

use std::time::Duration;

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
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
    tokio::spawn(async move {
        let mut pruned: Option<Date> = None;
        loop {
            if let Err(err) = tick(&p).await {
                tracing::warn!(%err, "zone ticker failed");
            }
            match prune_if_due(&p, pruned).await {
                Ok(day) => pruned = day,
                Err(err) => tracing::warn!(%err, "nightly clean-up failed"),
            }
            tokio::select! {
                () = tokio::time::sleep(INTERVAL) => {}
                () = p.zone_wake.notified() => {}
            }
        }
    })
}

/// One tick at the app clock's now (see [`run`]).
pub async fn tick(p: &Puffin) -> Result<TickReport, ApiError> {
    let now = p.clock.now();
    p.core.with_conn(move |c| run(c, now)).await
}

/// Reconciles every active zone with a project that has events in the act
/// window or an open entry, each in its own transaction (a zone that fails
/// is logged and the rest go on), then closes the organisation's forgotten
/// timers.
pub fn run(conn: &Connection, now: Timestamp) -> rusqlite::Result<TickReport> {
    let now = whole_seconds(now);
    let org = org::org(conn)?;
    let tz = period::tz_from_name(&org.timezone);
    let act_from = now.checked_sub(ACT_WINDOW).unwrap_or(Timestamp::MIN);
    let ids: Vec<i64> = {
        let mut stmt = conn.prepare(
            "SELECT z.id FROM zones z
              WHERE z.org_id = ?1 AND z.active = 1 AND z.project_id IS NOT NULL
                AND (EXISTS (SELECT 1 FROM zone_events e
                              WHERE e.zone_id = z.id AND e.outcome = 'recorded'
                                AND e.occurred_at >= ?2)
                     OR EXISTS (SELECT 1 FROM time_entries t
                                 WHERE t.zone_id = z.id AND t.end_at IS NULL))
              ORDER BY z.id",
        )?;
        stmt.query_map(params![org.id, ts(act_from)], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut report = TickReport::default();
    for id in ids {
        let Some(zone) = super::get(conn, id)? else {
            continue;
        };
        let rules = super::rules(&zone, tz.clone());
        match reconcile::reconcile(conn, &zone, &rules, now) {
            Ok(r) => {
                report.zones += 1;
                report.entries += r;
            }
            Err(err) => tracing::warn!(zone = id, %err, "reconciling a zone failed"),
        }
    }
    report.timers_closed = close_stale(conn, now, org.id, org.max_timer_hours)?.len();
    Ok(report)
}

/// The day to run the nightly clean-up for at `now`, or `None` when it is
/// not due: it runs once a local day, from [`PRUNE_HOUR`] on. `last` is the
/// day it last ran.
pub fn prune_due(last: Option<Date>, now: Timestamp, tz: &TimeZone) -> Option<Date> {
    let local = now.to_zoned(tz.clone());
    let today = local.date();
    (local.hour() >= PRUNE_HOUR && last != Some(today)).then_some(today)
}

async fn prune_if_due(p: &Puffin, last: Option<Date>) -> Result<Option<Date>, ApiError> {
    let now = p.clock.now();
    let zone = p.core.with_conn(|c| Ok(org::org(c)?.timezone)).await?;
    let Some(day) = prune_due(last, now, &period::tz_from_name(&zone)) else {
        return Ok(last);
    };
    let pruned = p.core.with_conn(move |c| privacy::prune(c, now)).await?;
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
