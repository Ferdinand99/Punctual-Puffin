//! The timer: start, stop, and closing timers people forgot.
//!
//! Whole seconds and `end_at > start_at` (see the module above): a running
//! entry that is stopped in the same second as it started has no length, so
//! it is dropped (deleted, with a `discard` row in the audit log) instead of
//! being saved with an end equal to its start. That covers a double tap on
//! Start and Stop, and starting a second timer within the same second.

use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, params};

use super::breaks::close_open_break;
use super::{
    Entry, EntryError, EntryInput, MAX_ENTRY_SECONDS, atomically, audit, insert, running, snapshot,
    tag_ids, whole_second,
};
use crate::audit::Actor;
use crate::db::{ReviewReason, Source, Status, ts};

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

/// Why a running entry is being closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Close {
    /// The person pressed Stop.
    Stop,
    /// Another timer was started: the person should look at the old one.
    StoppedByOther,
}

/// Closes the running entry `e` at `now`. Returns its id, or `None` when it
/// started this same second (or later) and was dropped. An entry that would
/// pass 24 hours ends 24 hours after its start and is marked for review
/// (`auto_closed`). The open break, if any, ends with the entry.
fn close_running(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    e: &Entry,
    how: Close,
) -> Result<Option<i64>, EntryError> {
    let tags = tag_ids(conn, e.id)?;
    let before = snapshot(e, &tags);
    if now <= e.start {
        conn.execute("DELETE FROM time_entries WHERE id = ?1", [e.id])?;
        audit(conn, now, actor, e, "discard", Some(&before), None)?;
        return Ok(None);
    }
    let mut end = now;
    let mut reason = match how {
        Close::Stop => None,
        Close::StoppedByOther => Some(ReviewReason::StoppedByOther),
    };
    if now.as_second() - e.start.as_second() > MAX_ENTRY_SECONDS {
        end = e
            .start
            .checked_add(SignedDuration::from_secs(MAX_ENTRY_SECONDS))
            .unwrap_or(now);
        reason = Some(ReviewReason::AutoClosed);
    }
    close_open_break(conn, e.id, end)?;
    let (status, review_reason) = match reason {
        Some(r) => (Status::NeedsReview, Some(r)),
        None => (e.status, e.review_reason),
    };
    // A person who stops an automatic entry takes it over; an entry stopped
    // by another timer is locked so that nothing reopens it before the
    // person has looked.
    let locked =
        e.locked || how == Close::StoppedByOther || (actor.user_id().is_some() && e.is_automatic());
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
/// the same transaction, and marked for review (`stopped_by_other`, locked).
/// When the new timer cannot start (an unknown project, say), nothing
/// changes.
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
    atomically(conn, "puffin_timer_start", || {
        let stopped = match running(conn, org_id, user_id)? {
            Some(old) => close_running(conn, now, actor, &old, Close::StoppedByOther)?,
            None => None,
        };
        let input = EntryInput {
            project_id,
            description: description.to_string(),
            start: now,
            end: None,
            tag_ids: Vec::new(),
        };
        let entry_id = insert(conn, now, actor, org_id, user_id, &input, Source::Timer)?;
        Ok(StartOutcome { entry_id, stopped })
    })
}

/// Stops the person's running entry now (whatever started it) and ends its
/// open break. Returns the stopped entry, or `None` when nothing was running
/// or the entry had run less than a second and was dropped.
pub fn stop_timer(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    user_id: i64,
) -> Result<Option<i64>, EntryError> {
    let now = whole_second(now);
    atomically(conn, "puffin_timer_stop", || {
        match running(conn, org_id, user_id)? {
            Some(e) => close_running(conn, now, actor, &e, Close::Stop),
            None => Ok(None),
        }
    })
}

/// Closes the organisation's forgotten timers: every running entry from the
/// timer (not zones, which have their own rules) that started `max_hours` or
/// more ago ends `max_hours` after its start and is marked for review
/// (`auto_closed`), by the system. Returns the closed entries. `max_hours`
/// is held to 1 to 24.
pub fn close_stale(
    conn: &Connection,
    now: Timestamp,
    org_id: i64,
    max_hours: i64,
) -> rusqlite::Result<Vec<i64>> {
    let now = whole_second(now);
    let limit = SignedDuration::from_hours(max_hours.clamp(1, 24));
    let closed = atomically(conn, "puffin_timer_close_stale", || {
        let mut stmt = conn.prepare(&format!(
            "{} WHERE org_id = ?1 AND end_at IS NULL AND source = 'timer' ORDER BY id",
            super::SELECT
        ))?;
        let stale: Vec<Entry> = stmt
            .query_map([org_id], super::entry_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|e| e.start.checked_add(limit).is_ok_and(|end| end <= now))
            .collect();
        let mut closed = Vec::with_capacity(stale.len());
        for e in stale {
            let Ok(end) = e.start.checked_add(limit) else {
                continue;
            };
            let tags = tag_ids(conn, e.id)?;
            close_open_break(conn, e.id, end)?;
            conn.execute(
                "UPDATE time_entries
                    SET end_at = ?2, status = 'needs_review', review_reason = 'auto_closed',
                        updated_by = NULL, updated_at = ?3
                  WHERE id = ?1",
                params![e.id, ts(end), ts(now)],
            )?;
            let after = Entry {
                end: Some(end),
                status: Status::NeedsReview,
                review_reason: Some(ReviewReason::AutoClosed),
                updated_by: None,
                ..e.clone()
            };
            audit(
                conn,
                now,
                Actor::System,
                &after,
                "auto_close",
                Some(&snapshot(&e, &tags)),
                Some(&snapshot(&after, &tags)),
            )?;
            closed.push(e.id);
        }
        Ok(closed)
    });
    match closed {
        Ok(ids) => Ok(ids),
        Err(EntryError::Db(e)) => Err(e),
        Err(other) => Err(rusqlite::Error::ToSqlConversionFailure(Box::new(other))),
    }
}
