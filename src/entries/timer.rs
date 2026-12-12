//! The timer: start, stop, and closing timers people forgot.
//!
//! Whole seconds and `end_at > start_at` (see the module above): a timer
//! entry that is stopped in the same second as it started has no length, so
//! it is dropped (deleted, with a `discard` row in the audit log) instead of
//! being saved with an end equal to its start. That covers a double tap on
//! Start and Stop, and starting a second timer within the same second. An
//! automatic entry (zone, workout, import), and any entry stopped by another
//! (an administrator, a zone), is never dropped that way: it keeps running
//! and the stop is refused with [`EntryError::JustStarted`].
//!
//! An entry that already needs a look keeps its first reason when it is
//! closed again for another one; the audit log has the rest.

use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, params};

use super::breaks::fit_breaks;
use super::{
    Entry, EntryError, EntryInput, MAX_ENTRY_SECONDS, audit, insert, running, snapshot, tag_ids,
    whole_second,
};
use crate::audit::Actor;
use crate::db::{ReviewReason, Source, Status, ts, write};

/// What [`start_timer`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartOutcome {
    /// The new running entry.
    pub entry_id: i64,
    /// The entry that was running before and is now stopped (`None` when
    /// none was running, or when it had run less than a second and was
    /// dropped).
    pub stopped: Option<i64>,
}

/// Who stops a running entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The person whose entry it is (Stop, or starting another timer): a
    /// normal stop.
    Person,
    /// Something else (a zone, an administrator): the entry is marked for
    /// review (`stopped_by_other`) and locked, so the person looks at it.
    Other,
}

/// The status an entry gets when `reason` asks for a look: an entry that
/// already needs one keeps its first reason.
fn flagged(e: &Entry, reason: Option<ReviewReason>) -> (Status, Option<ReviewReason>) {
    match (e.status, reason) {
        (Status::NeedsReview, _) | (_, None) => (e.status, e.review_reason),
        (Status::Ok, Some(r)) => (Status::NeedsReview, Some(r)),
    }
}

/// Closes the running entry `e` at `at` (written at `now`, the app clock).
/// Returns its id, or `None` when it is a timer entry that started in the
/// second of `at` (or later) and was dropped. An entry that would pass 24
/// hours ends 24 hours after its start and is marked for review
/// (`auto_closed`); its breaks are made to fit.
fn close_running(
    conn: &Connection,
    now: Timestamp,
    at: Timestamp,
    actor: Actor,
    e: &Entry,
    why: StopReason,
) -> Result<Option<i64>, EntryError> {
    let tags = tag_ids(conn, e.id)?;
    let before = snapshot(e, &tags);
    if at <= e.start {
        // Only the person's own timer is dropped. A stop by another (an
        // administrator, a zone) never deletes the person's entry: it is
        // left running and the stop is refused.
        if e.source != Source::Timer || why == StopReason::Other {
            return Err(EntryError::JustStarted);
        }
        conn.execute("DELETE FROM time_entries WHERE id = ?1", [e.id])?;
        audit(conn, now, actor, e, "discard", Some(&before), None)?;
        return Ok(None);
    }
    let mut end = at;
    let mut reason = match why {
        StopReason::Person => None,
        StopReason::Other => Some(ReviewReason::StoppedByOther),
    };
    if at.as_second() - e.start.as_second() > MAX_ENTRY_SECONDS {
        end = e
            .start
            .checked_add(SignedDuration::from_secs(MAX_ENTRY_SECONDS))
            .unwrap_or(at);
        reason = Some(ReviewReason::AutoClosed);
    }
    fit_breaks(conn, now, actor, e, end)?;
    let (status, review_reason) = flagged(e, reason);
    // A person who stops an automatic entry takes it over; an entry stopped
    // by something else is locked so that nothing reopens it before the
    // person has looked.
    let locked =
        e.locked || why == StopReason::Other || (actor.user_id().is_some() && e.is_automatic());
    conn.execute(
        "UPDATE time_entries
            SET end_at = ?2, status = ?3, review_reason = ?4, locked = ?5,
                updated_by = ?6, updated_at = ?7
          WHERE id = ?1",
        params![
            e.id,
            ts(end),
            status.as_str(),
            review_reason.map(|r| r.as_str()),
            locked,
            actor.user_id(),
            ts(now),
        ],
    )?;
    let after = Entry {
        end: Some(end),
        status,
        review_reason,
        locked,
        updated_by: actor.user_id(),
        ..e.clone()
    };
    audit(
        conn,
        now,
        actor,
        &after,
        "stop",
        Some(&before),
        Some(&snapshot(&after, &tags)),
    )?;
    Ok(Some(e.id))
}

/// Starts a timer for `user_id` now. A running entry is stopped first, in
/// the same transaction: a normal stop when `actor` is the person, a stop by
/// another ([`StopReason::Other`]) when it is someone or something else.
/// A zone entry stopped this way records the takeover (`taken_over_by`), so
/// its zone takes the stay back after the timer. When the new timer cannot
/// start (an unknown project, say), nothing changes.
pub fn start_timer(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    user_id: i64,
    project_id: Option<i64>,
    description: &str,
) -> Result<StartOutcome, EntryError> {
    let now = whole_second(now);
    let why = if actor.user_id() == Some(user_id) {
        StopReason::Person
    } else {
        StopReason::Other
    };
    write(conn, || {
        let (stopped, zone_entry) = match running(conn, org_id, user_id)? {
            Some(old) => (
                close_running(conn, now, now, actor, &old, why)?,
                old.source == Source::Zone,
            ),
            None => (None, false),
        };
        let input = EntryInput {
            project_id,
            description: description.to_string(),
            start: now,
            end: None,
            tag_ids: Vec::new(),
        };
        let entry_id = insert(conn, now, actor, org_id, user_id, &input, Source::Timer)?;
        if let Some(old) = stopped.filter(|_| zone_entry) {
            record_takeover(conn, old, entry_id)?;
        }
        Ok(StartOutcome { entry_id, stopped })
    })
}

/// Records that entry `by` took over from the zone entry `zone_entry` when it
/// started (and stopped it): the zone takes the stay back after `by` ends.
/// Only this record counts as a takeover; a Stop or a new end followed by
/// another entry that starts in the same second does not.
pub fn record_takeover(conn: &Connection, zone_entry: i64, by: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE time_entries SET taken_over_by = ?2 WHERE id = ?1",
        params![zone_entry, by],
    )?;
    Ok(())
}

/// Stops the person's running entry now (whatever started it) and ends its
/// open break. Returns the stopped entry, or `None` when nothing was running
/// or the entry had run less than a second and was dropped.
///
/// `why` only counts for the system: a person who stops someone else's entry
/// is always a stop by another ([`StopReason::Other`]), so the entry is
/// marked for its person to look at.
pub fn stop_timer(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    user_id: i64,
    why: StopReason,
) -> Result<Option<i64>, EntryError> {
    stop_timer_at(conn, now, now, actor, org_id, user_id, why)
}

/// [`stop_timer`] with the end at `at` instead of now (a zone entry that
/// started before the ticker saw it stops the running entry at its own
/// start). `at` is held to `now` at the latest; the change is written at
/// `now`. An entry that started in the second of `at` or later is not given
/// an end: a timer entry is dropped, any other is refused with
/// [`EntryError::JustStarted`] (callers that must never drop one check the
/// start first).
pub fn stop_timer_at(
    conn: &Connection,
    now: Timestamp,
    at: Timestamp,
    actor: Actor,
    org_id: i64,
    user_id: i64,
    why: StopReason,
) -> Result<Option<i64>, EntryError> {
    let now = whole_second(now);
    let at = whole_second(at).min(now);
    let why = match actor.user_id() {
        Some(id) if id != user_id => StopReason::Other,
        _ => why,
    };
    write(conn, || match running(conn, org_id, user_id)? {
        Some(e) => close_running(conn, now, at, actor, &e, why),
        None => Ok(None),
    })
}

/// Closes the organisation's forgotten timers: every running entry from the
/// timer that started `max_hours` or more ago ends `max_hours` after its
/// start. A running zone entry that a person has taken over (`locked`, so the
/// zone no longer ends it) ends at its zone's deadline from its start (the
/// longest entry or local midnight; `max_hours` when the zone is gone). Each
/// is marked for review (`auto_closed`, unless it already needs a look for
/// another reason), by the system, with its breaks made to fit. Returns the
/// closed entries. `max_hours` is held to 1 to 24.
pub fn close_stale(
    conn: &Connection,
    now: Timestamp,
    org_id: i64,
    max_hours: i64,
) -> rusqlite::Result<Vec<i64>> {
    let now = whole_second(now);
    let limit = SignedDuration::from_hours(max_hours.clamp(1, 24));
    write(conn, || {
        let mut stmt = conn.prepare(&format!(
            "{} WHERE org_id = ?1 AND end_at IS NULL
                  AND (source = 'timer' OR (source = 'zone' AND locked = 1))
                ORDER BY id",
            super::SELECT
        ))?;
        let running: Vec<Entry> = stmt
            .query_map([org_id], super::entry_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let tz = crate::period::tz_from_name(&crate::org::timezone(conn)?);
        let mut closed = Vec::new();
        for e in running {
            let zone = match e.zone_id.filter(|_| e.source == Source::Zone) {
                Some(id) => crate::zones::get(conn, id)?,
                None => None,
            };
            let end = match zone {
                Some(zone) => crate::zones::rules(&zone, tz.clone()).deadline(e.start),
                None => match e.start.checked_add(limit) {
                    Ok(end) => end,
                    Err(_) => continue,
                },
            };
            if end > now {
                continue;
            }
            auto_close(conn, now, &e, end)?;
            closed.push(e.id);
        }
        Ok(closed)
    })
}

/// Ends the running entry `e` at `end`, marked `auto_closed`, by the system.
fn auto_close(
    conn: &Connection,
    now: Timestamp,
    e: &Entry,
    end: Timestamp,
) -> rusqlite::Result<()> {
    let tags = tag_ids(conn, e.id)?;
    fit_breaks(conn, now, Actor::System, e, end)?;
    let (status, review_reason) = flagged(e, Some(ReviewReason::AutoClosed));
    conn.execute(
        "UPDATE time_entries
            SET end_at = ?2, status = ?3, review_reason = ?4,
                updated_by = NULL, updated_at = ?5
          WHERE id = ?1",
        params![
            e.id,
            ts(end),
            status.as_str(),
            review_reason.map(|r| r.as_str()),
            ts(now)
        ],
    )?;
    let after = Entry {
        end: Some(end),
        status,
        review_reason,
        updated_by: None,
        ..e.clone()
    };
    audit(
        conn,
        now,
        Actor::System,
        &after,
        "auto_close",
        Some(&snapshot(e, &tags)),
        Some(&snapshot(&after, &tags)),
    )?;
    Ok(())
}
