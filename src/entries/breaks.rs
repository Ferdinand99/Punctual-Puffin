//! Breaks inside an entry: a clock range, or just a number of minutes. They
//! are taken off the entry's time (`period::net_seconds` does the sums).
//!
//! A break started on the timer is open until it is ended. Like entries,
//! breaks are whole seconds and the schema wants the end after the start: a
//! break ended in the same second as it started is dropped.

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};

use super::{Entry, EntryError, check_breaks, get, opt_ts_col, whole_second};
use crate::audit::{Actor, Subject, record_at};
use crate::db::{ts, write};
use crate::period::{BreakError, BreakSpan};

/// A break.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Break {
    pub id: i64,
    pub entry_id: i64,
    pub start: Option<Timestamp>,
    /// `None` on a clock break: still open.
    pub end: Option<Timestamp>,
    /// Set instead of `start` and `end` on a break of a number of minutes.
    pub minutes: Option<i64>,
}

impl Break {
    /// Whether the break was started and not ended yet.
    pub fn is_open(&self) -> bool {
        self.start.is_some() && self.end.is_none() && self.minutes.is_none()
    }
}

fn break_row(r: &Row<'_>) -> rusqlite::Result<Break> {
    Ok(Break {
        id: r.get(0)?,
        entry_id: r.get(1)?,
        start: opt_ts_col(r, 2)?,
        end: opt_ts_col(r, 3)?,
        minutes: r.get(4)?,
    })
}

/// The breaks of the entry `entry_id` in the organisation `org_id`: clock
/// breaks by start, then breaks of minutes, each in the order added.
pub fn breaks_for(conn: &Connection, org_id: i64, entry_id: i64) -> rusqlite::Result<Vec<Break>> {
    let mut stmt = conn.prepare(
        "SELECT b.id, b.entry_id, b.start_at, b.end_at, b.minutes
           FROM breaks b JOIN time_entries e ON e.id = b.entry_id
          WHERE b.entry_id = ?1 AND e.org_id = ?2
          ORDER BY b.start_at IS NULL, b.start_at, b.id",
    )?;
    stmt.query_map(params![entry_id, org_id], break_row)?
        .collect()
}

fn get_break(
    conn: &Connection,
    org_id: i64,
    entry_id: i64,
    id: i64,
) -> rusqlite::Result<Option<Break>> {
    conn.query_row(
        "SELECT b.id, b.entry_id, b.start_at, b.end_at, b.minutes
           FROM breaks b JOIN time_entries e ON e.id = b.entry_id
          WHERE b.id = ?1 AND b.entry_id = ?2 AND e.org_id = ?3",
        params![id, entry_id, org_id],
        break_row,
    )
    .optional()
}

fn snapshot(b: &Break) -> Value {
    json!({
        "entry_id": b.entry_id,
        "start": b.start.map(ts),
        "end": b.end.map(ts),
        "minutes": b.minutes,
    })
}

/// All the breaks as JSON (for the audit row of a deleted entry).
pub(crate) fn snapshot_all(breaks: &[Break]) -> Value {
    Value::Array(breaks.iter().map(snapshot).collect())
}

fn audit(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    e: &Entry,
    action: &str,
    before: Option<&Break>,
    after: Option<&Break>,
) -> rusqlite::Result<i64> {
    let id = after.or(before).map_or(0, |b| b.id);
    record_at(
        conn,
        e.org_id,
        now,
        actor,
        Some(e.user_id),
        Subject::Break(id),
        action,
        before.map(snapshot).as_ref(),
        after.map(snapshot).as_ref(),
    )
}

/// Marks the entry as changed by `actor`. Breaks never hand an automatic
/// entry over to the person: a lunch break inside a zone leaves the end to
/// the zone (only a new end, or new times on a closed entry, lock it).
fn touch(conn: &Connection, now: Timestamp, actor: Actor, e: &Entry) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE time_entries SET updated_by = ?2, updated_at = ?3 WHERE id = ?1",
        params![e.id, actor.user_id(), ts(now)],
    )?;
    Ok(())
}

/// Adds a break to an entry and returns its id. A clock break must lie inside
/// the entry (a running entry: up to now) and not overlap another; all
/// breaks together must fit the entry.
pub fn add_break(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    entry_id: i64,
    span: BreakSpan,
) -> Result<i64, EntryError> {
    let now = whole_second(now);
    crate::review::by_other(conn, now, actor, org_id, Subject::Entry(entry_id), || {
        let e = get(conn, org_id, entry_id)?.ok_or(EntryError::NotFound)?;
        let new = match span {
            BreakSpan::Range(a, b) => Break {
                id: 0,
                entry_id,
                start: Some(whole_second(a)),
                end: Some(whole_second(b)),
                minutes: None,
            },
            BreakSpan::Minutes(m) => Break {
                id: 0,
                entry_id,
                start: None,
                end: None,
                minutes: Some(m),
            },
        };
        if new.minutes.is_some_and(|m| m <= 0)
            || new.start.zip(new.end).is_some_and(|(a, b)| b <= a)
        {
            return Err(EntryError::Break(BreakError::Invalid));
        }
        let mut all = breaks_for(conn, org_id, entry_id)?;
        all.push(new.clone());
        check_breaks(e.start, e.end.unwrap_or(now), &all)?;
        conn.execute(
            "INSERT INTO breaks (entry_id, start_at, end_at, minutes) VALUES (?1, ?2, ?3, ?4)",
            params![entry_id, new.start.map(ts), new.end.map(ts), new.minutes],
        )?;
        let id = conn.last_insert_rowid();
        touch(conn, now, actor, &e)?;
        let added = Break { id, ..new };
        audit(conn, now, actor, &e, "create", None, Some(&added))?;
        Ok(id)
    })
}

/// Starts a break now on a running entry and returns its id. There can be
/// one open break at a time.
pub fn start_break(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    entry_id: i64,
) -> Result<i64, EntryError> {
    let now = whole_second(now);
    crate::review::by_other(conn, now, actor, org_id, Subject::Entry(entry_id), || {
        let e = get(conn, org_id, entry_id)?.ok_or(EntryError::NotFound)?;
        if e.end.is_some() {
            return Err(EntryError::NotRunning);
        }
        if now < e.start {
            return Err(EntryError::Break(BreakError::Outside));
        }
        if breaks_for(conn, org_id, entry_id)?
            .iter()
            .any(Break::is_open)
        {
            return Err(EntryError::Break(BreakError::Overlap));
        }
        conn.execute(
            "INSERT INTO breaks (entry_id, start_at) VALUES (?1, ?2)",
            params![entry_id, ts(now)],
        )?;
        let id = conn.last_insert_rowid();
        touch(conn, now, actor, &e)?;
        let started = Break {
            id,
            entry_id,
            start: Some(now),
            end: None,
            minutes: None,
        };
        audit(conn, now, actor, &e, "start", None, Some(&started))?;
        Ok(id)
    })
}

/// Ends the entry's open break now. Returns the break's id, or `None` when
/// there was no open break, or when it started this same second and was
/// dropped (a break needs at least a second).
pub fn end_break(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    entry_id: i64,
) -> Result<Option<i64>, EntryError> {
    let now = whole_second(now);
    crate::review::by_other(conn, now, actor, org_id, Subject::Entry(entry_id), || {
        let e = get(conn, org_id, entry_id)?.ok_or(EntryError::NotFound)?;
        let Some(open) = breaks_for(conn, org_id, entry_id)?
            .into_iter()
            .find(Break::is_open)
        else {
            return Ok(None);
        };
        touch(conn, now, actor, &e)?;
        if open.start.is_some_and(|s| now <= s) {
            conn.execute("DELETE FROM breaks WHERE id = ?1", [open.id])?;
            audit(conn, now, actor, &e, "discard", Some(&open), None)?;
            return Ok(None);
        }
        conn.execute(
            "UPDATE breaks SET end_at = ?2 WHERE id = ?1",
            params![open.id, ts(now)],
        )?;
        let ended = Break {
            end: Some(now),
            ..open.clone()
        };
        audit(conn, now, actor, &e, "end", Some(&open), Some(&ended))?;
        Ok(Some(open.id))
    })
}

/// What the Pause button asks for: what the person saw on the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakButton {
    /// Pause: start a break.
    Start,
    /// Resume: end the open break.
    End,
}

/// The Pause and Resume button on the person's running entry. It does what
/// the page showed, never the opposite: when the entry changed meanwhile (a
/// zone ended the paused entry and started a new one, say), a Resume with no
/// open break, or a Pause while one is open, changes nothing and returns
/// `false`. The lookup of the running entry and the change are one write, so
/// a Stop that lands at the same moment is either before it (no running
/// entry: [`EntryError::NotRunning`]) or after it, never in between.
pub fn break_button(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    user_id: i64,
    button: BreakButton,
) -> Result<bool, EntryError> {
    write(conn, || {
        let e = super::running(conn, org_id, user_id)?.ok_or(EntryError::NotRunning)?;
        let open = breaks_for(conn, org_id, e.id)?.iter().any(Break::is_open);
        match (button, open) {
            (BreakButton::Start, false) => {
                start_break(conn, now, actor, org_id, e.id).map(|_| true)
            }
            (BreakButton::End, true) => end_break(conn, now, actor, org_id, e.id).map(|_| true),
            _ => Ok(false),
        }
    })
}

/// Deletes the break `break_id` of the entry `entry_id`.
pub fn delete_break(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    entry_id: i64,
    break_id: i64,
) -> Result<(), EntryError> {
    let now = whole_second(now);
    crate::review::by_other(conn, now, actor, org_id, Subject::Entry(entry_id), || {
        let e = get(conn, org_id, entry_id)?.ok_or(EntryError::NotFound)?;
        let before = get_break(conn, org_id, entry_id, break_id)?.ok_or(EntryError::NotFound)?;
        conn.execute("DELETE FROM breaks WHERE id = ?1", [break_id])?;
        touch(conn, now, actor, &e)?;
        audit(conn, now, actor, &e, "delete", Some(&before), None)?;
        Ok(())
    })
}

/// Ends the entry's open break at `end`, when the entry gets its end (a
/// stop, or an end typed on the form). A break that starts at or after `end`
/// is dropped, so no break is ever zero long. Each change is in the audit log.
pub(crate) fn end_open_break(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    e: &Entry,
    end: Timestamp,
) -> rusqlite::Result<()> {
    for b in breaks_for(conn, e.org_id, e.id)? {
        if !b.is_open() {
            continue;
        }
        if b.start.is_some_and(|s| s >= end) {
            conn.execute("DELETE FROM breaks WHERE id = ?1", [b.id])?;
            audit(conn, now, actor, e, "discard", Some(&b), None)?;
        } else {
            conn.execute(
                "UPDATE breaks SET end_at = ?2 WHERE id = ?1",
                params![b.id, ts(end)],
            )?;
            let ended = Break {
                end: Some(end),
                ..b.clone()
            };
            audit(conn, now, actor, e, "end", Some(&b), Some(&ended))?;
        }
    }
    Ok(())
}

/// Makes the breaks fit an entry that automation (or the 24-hour limit) has
/// just ended at `end`, earlier than some breaks reach: the open break ends
/// at `end`, a clock break that starts at or after `end` is dropped, one that
/// runs past it ends at it, and breaks of minutes shrink (or go) so that all
/// breaks together are at most as long as the entry. Each change is in the
/// audit log.
pub(crate) fn fit_breaks(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    e: &Entry,
    end: Timestamp,
) -> rusqlite::Result<()> {
    end_open_break(conn, now, actor, e, end)?;
    let length = end.as_second() - e.start.as_second();
    let mut used: i64 = 0;
    let breaks = breaks_for(conn, e.org_id, e.id)?;
    // Clock breaks first: they are where they are.
    for b in breaks.iter().filter(|b| b.minutes.is_none()) {
        let (Some(start), Some(stop)) = (b.start, b.end) else {
            continue;
        };
        if start >= end {
            conn.execute("DELETE FROM breaks WHERE id = ?1", [b.id])?;
            audit(conn, now, actor, e, "discard", Some(b), None)?;
            continue;
        }
        let stop = if stop > end {
            conn.execute(
                "UPDATE breaks SET end_at = ?2 WHERE id = ?1",
                params![b.id, ts(end)],
            )?;
            let clipped = Break {
                end: Some(end),
                ..b.clone()
            };
            audit(conn, now, actor, e, "update", Some(b), Some(&clipped))?;
            end
        } else {
            stop
        };
        used = used.saturating_add(stop.as_second() - start.as_second());
    }
    for b in breaks.iter().filter(|b| b.minutes.is_some()) {
        let minutes = b.minutes.unwrap_or(0);
        let room = (length - used).max(0) / 60;
        if minutes <= room {
            used = used.saturating_add(minutes.saturating_mul(60));
        } else if room > 0 {
            conn.execute(
                "UPDATE breaks SET minutes = ?2 WHERE id = ?1",
                params![b.id, room],
            )?;
            let shrunk = Break {
                minutes: Some(room),
                ..b.clone()
            };
            audit(conn, now, actor, e, "update", Some(b), Some(&shrunk))?;
            used = used.saturating_add(room * 60);
        } else {
            conn.execute("DELETE FROM breaks WHERE id = ?1", [b.id])?;
            audit(conn, now, actor, e, "discard", Some(b), None)?;
        }
    }
    Ok(())
}
