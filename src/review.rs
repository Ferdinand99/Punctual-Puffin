//! "Needs a look": entries and absences the person should check, and the
//! approval of changes someone else made to their time.
//!
//! Anything the app closed, stopped or changed by itself, and anything
//! another person (an administrator) changed in someone's time, has
//! `status = needs_review` with a `review_reason` until the person approves
//! it. Only the person may approve; an administrator sees the list but
//! cannot approve for them. Approving or undoing is the person's own
//! decision about their time, so a viewer (who otherwise only reads) may do
//! it too.
//!
//! A change by another person ([`by_other`], [`created_by_other`]) is saved
//! and marked `edited_by_other`. The first such change writes an audit row
//! `flag` whose `before` is the subject as it was before (with its tags and
//! breaks), or nothing when the other person made it. The person can then
//! approve it, or revert it ([`revert`]): back to that `before`, or deleted
//! when the other person made it. Later changes by others while it is still
//! marked keep that first `before`, so a revert undoes all of them. A revert
//! never undoes later changes: once the person has changed the item after
//! the mark, it is refused ([`ReviewError::EditedSince`]), and so it is once
//! the app has (closed it at its deadline, say: [`ReviewError::ChangedSince`]).
//!
//! The marking is done by the model (`entries`, `entries::breaks`,
//! `absences`), so every path that changes a person's time marks it. A stay
//! a zone made no entry of (other entries covered it, `zone_refusals`) is
//! listed too, until the person has seen it.
//! An earlier reason the app gave (say `auto_closed`) is kept in the flag
//! and shown next to the change ([`ReviewItem::first_reason`]).
//!
//! An approval sets `updated_at`: the zone reconciler treats an entry as
//! settled by what it knew when the entry was last written, so an approved
//! entry is marked again only by news.

use std::collections::HashMap;

use askama::Template;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Uri, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get as on_get, post};
use axum::{Extension, Json, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::Timestamp;
use jiff::civil;
use jiff::tz::TimeZone;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use vole_kit::auth::CurrentUser;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::{PageCtx, flash};
use vole_kit::state::Core;

use crate::Puffin;
use crate::absences;
use crate::access::{self, Picker, Want};
use crate::audit::{Actor, Subject, for_subject, record_at};
use crate::db::{ReviewReason, Status, parse_ts, ts, write};
use crate::entries::{self, breaks};
use crate::org::Org;
use crate::period::{self, IsoWeek};
use crate::projects;
use crate::scope::OrgScope;
use crate::summary::AbsenceKind;

/// The audit action of the first change by another person.
pub const FLAG: &str = "flag";

/// One entry or absence that needs a look.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewItem {
    pub subject: Subject,
    pub reason: ReviewReason,
    /// Who changed it, for a change or a stop by another person; `None` for
    /// the app.
    pub changed_by: Option<String>,
    /// For `edited_by_other`: the subject before the other person's first
    /// change (`None`: they made it).
    pub before: Option<Value>,
    /// For `edited_by_other`: the subject now.
    pub after: Option<Value>,
    /// For `edited_by_other`: the reason it already needed a look for before
    /// the other person's change (for example `auto_closed`).
    pub first_reason: Option<ReviewReason>,
    /// The other person made it (a revert deletes it).
    pub added_by_other: bool,
    /// The person can undo it: a change by another that the person has not
    /// changed since.
    pub revertible: bool,
}

/// Why an approval or a revert was refused.
#[derive(Debug)]
pub enum ReviewError {
    NotFound,
    /// Only the person may approve or revert.
    Forbidden,
    /// Only a change by another person can be reverted.
    NotRevertible,
    /// The old state no longer fits: another entry runs now, or the day has
    /// other absence.
    Conflict,
    /// The old state is a full day of absence, and its day has no weekly
    /// target now.
    NeedsTarget,
    /// The person has changed it since the other person did: undoing would
    /// undo the person's own edits.
    EditedSince,
    /// The app has changed it since the other person did (closed it at its
    /// deadline, say): undoing would undo that too.
    ChangedSince,
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for ReviewError {
    fn from(e: rusqlite::Error) -> Self {
        if let rusqlite::Error::SqliteFailure(f, _) = &e
            && f.code == rusqlite::ErrorCode::ConstraintViolation
        {
            return ReviewError::Conflict;
        }
        ReviewError::Db(e)
    }
}

impl std::fmt::Display for ReviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReviewError::NotFound => f.write_str("there is no such entry or absence"),
            ReviewError::Forbidden => f.write_str("only the person may do this"),
            ReviewError::NotRevertible => f.write_str("only a change by another can be reverted"),
            ReviewError::Conflict => f.write_str("the earlier state no longer fits"),
            ReviewError::NeedsTarget => f.write_str("a full day needs a weekly target"),
            ReviewError::EditedSince => f.write_str("the person has changed it since"),
            ReviewError::ChangedSince => f.write_str("the app has changed it since"),
            ReviewError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for ReviewError {}

/// The table of a subject that can need a look.
fn table(subject: Subject) -> Option<&'static str> {
    match subject {
        Subject::Entry(_) => Some("time_entries"),
        Subject::Absence(_) => Some("absences"),
        _ => None,
    }
}

/// The person and the review state of `subject`, if it exists in `org_id`.
fn head(
    conn: &Connection,
    org_id: i64,
    subject: Subject,
) -> rusqlite::Result<Option<(i64, Status, Option<ReviewReason>)>> {
    if let Subject::ZoneRefusal(id) = subject {
        return conn
            .query_row(
                "SELECT r.user_id, r.seen_at IS NULL
                   FROM zone_refusals r JOIN zones z ON z.id = r.zone_id
                  WHERE r.id = ?1 AND z.org_id = ?2",
                params![id, org_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
            )
            .optional()
            .map(|row| {
                row.map(|(user, unseen)| {
                    let status = if unseen {
                        Status::NeedsReview
                    } else {
                        Status::Ok
                    };
                    (user, status, Some(ReviewReason::PossibleDuplicate))
                })
            });
    }
    let Some(table) = table(subject) else {
        return Ok(None);
    };
    let row: Option<(i64, String, Option<String>)> = conn
        .query_row(
            &format!(
                "SELECT user_id, status, review_reason FROM {table} WHERE id = ?1 AND org_id = ?2"
            ),
            params![subject.id(), org_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(row.map(|(user, status, reason)| {
        (
            user,
            Status::parse(&status).unwrap_or(Status::NeedsReview),
            reason.as_deref().and_then(ReviewReason::parse),
        )
    }))
}

/// The subject as JSON: what the audit log keeps, and what a revert restores
/// (an entry with its tags and breaks). `None` when it does not exist.
pub fn state(conn: &Connection, org_id: i64, subject: Subject) -> rusqlite::Result<Option<Value>> {
    match subject {
        Subject::Entry(id) => {
            let Some(e) = entries::get(conn, org_id, id)? else {
                return Ok(None);
            };
            let mut snap = entries::snapshot(&e, &entries::tag_ids(conn, id)?);
            snap["breaks"] = breaks::snapshot_all(&breaks::breaks_for(conn, org_id, id)?);
            Ok(Some(snap))
        }
        Subject::Absence(id) => {
            Ok(absences::get(conn, org_id, id)?.map(|a| absences::snapshot(&a)))
        }
        Subject::ZoneRefusal(id) => Ok(refusal(conn, org_id, id)?.map(|r| {
            serde_json::json!({
                "zone_id": r.zone_id,
                "zone_start": ts(r.start),
                "seen_at": r.seen_at.map(ts),
            })
        })),
        _ => Ok(None),
    }
}

/// A stay a zone made no entry of: the person's other entries covered it.
#[derive(Debug, Clone)]
pub struct Refusal {
    pub id: i64,
    pub zone_id: i64,
    pub zone_name: String,
    /// The zone's project (its colour on the page).
    pub project_id: Option<i64>,
    /// When the stay began.
    pub start: Timestamp,
    /// When the person saw it on the review page (`None`: it needs a look).
    pub seen_at: Option<Timestamp>,
}

/// Refusal `id`, if its zone is in `org_id`.
pub fn refusal(conn: &Connection, org_id: i64, id: i64) -> rusqlite::Result<Option<Refusal>> {
    conn.query_row(
        "SELECT r.id, r.zone_id, z.name, z.project_id, r.zone_start_at, r.seen_at
           FROM zone_refusals r JOIN zones z ON z.id = r.zone_id
          WHERE r.id = ?1 AND z.org_id = ?2",
        params![id, org_id],
        |r| {
            Ok(Refusal {
                id: r.get(0)?,
                zone_id: r.get(1)?,
                zone_name: r.get(2)?,
                project_id: r.get(3)?,
                start: crate::db::parse_ts_at(&r.get::<_, String>(4)?, 4)?,
                seen_at: r
                    .get::<_, Option<String>>(5)?
                    .map(|s| crate::db::parse_ts_at(&s, 5))
                    .transpose()?,
            })
        },
    )
    .optional()
}

/// Whether `actor` is a person other than `person`.
fn is_other(actor: Actor, person: i64) -> bool {
    actor.user_id().is_some_and(|id| id != person)
}

/// Runs `f`, a change of `subject`, as one write. When `actor` is not the
/// subject's person and `f` changed something, the subject is marked
/// `edited_by_other` for the person to approve.
pub fn by_other<T, E>(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    subject: Subject,
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E>
where
    E: From<rusqlite::Error>,
{
    write(conn, || {
        let person = head(conn, org_id, subject)?.map(|(p, _, _)| p);
        let before = state(conn, org_id, subject)?;
        let value = f()?;
        if person.is_some_and(|p| is_other(actor, p)) {
            let after = state(conn, org_id, subject)?;
            if after.is_some() && after != before {
                mark(conn, now, actor, org_id, subject, before.as_ref())?;
            }
        }
        Ok(value)
    })
}

/// Marks `subject`, which `actor` has just made, `edited_by_other` when
/// `actor` is not its person. Call it in the write that made it.
pub fn created_by_other(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    subject: Subject,
) -> rusqlite::Result<()> {
    match head(conn, org_id, subject)? {
        Some((person, _, _)) if is_other(actor, person) => {
            mark(conn, now, actor, org_id, subject, None)
        }
        _ => Ok(()),
    }
}

/// Marks `subject` `edited_by_other`. The first mark (the subject was not
/// marked so yet) writes the `flag` row with `baseline`, what a revert goes
/// back to.
fn mark(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    subject: Subject,
    baseline: Option<&Value>,
) -> rusqlite::Result<()> {
    let (Some(table), Some((person, _, reason))) = (table(subject), head(conn, org_id, subject)?)
    else {
        return Ok(());
    };
    if reason == Some(ReviewReason::EditedByOther) {
        return Ok(());
    }
    conn.execute(
        &format!(
            "UPDATE {table} SET status = 'needs_review', review_reason = 'edited_by_other',
                    updated_by = ?3, updated_at = ?4
              WHERE id = ?1 AND org_id = ?2"
        ),
        params![subject.id(), org_id, actor.user_id(), ts(now)],
    )?;
    let after = state(conn, org_id, subject)?;
    record_at(
        conn,
        org_id,
        now,
        actor,
        Some(person),
        subject,
        FLAG,
        baseline,
        after.as_ref(),
    )?;
    Ok(())
}

/// The name of user `id` (the display name, or the user name).
fn user_name(conn: &Connection, id: i64) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT CASE WHEN TRIM(display_name) = '' THEN username ELSE display_name END
           FROM users WHERE id = ?1",
        params![id],
        |r| r.get(0),
    )
    .optional()
}

/// The latest `flag` row of `subject`.
fn last_flag(
    conn: &Connection,
    subject: Subject,
) -> rusqlite::Result<Option<crate::audit::AuditRow>> {
    Ok(for_subject(conn, subject)?
        .into_iter()
        .rev()
        .find(|r| r.action == FLAG))
}

/// Why `subject` can no longer be undone to the audit row `since` (a
/// `flag`): `person` has changed it after that row ([`ReviewError::EditedSince`]),
/// or the app has ([`ReviewError::ChangedSince`]: closed it at its deadline,
/// or a zone moved its end). A change of the subject itself counts (an
/// approval aside), or for an entry, of one of its breaks. `None`: it can be
/// undone.
fn changed_since(
    conn: &Connection,
    subject: Subject,
    person: i64,
    since: i64,
) -> rusqlite::Result<Option<ReviewError>> {
    let by = |who: &str| -> rusqlite::Result<bool> {
        conn.query_row(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM audit_log
                                 WHERE id > ?1 AND {who}
                                   AND ((subject_kind = ?3 AND subject_id = ?4
                                         AND action != 'approve')
                                     OR (?3 = 'entry' AND subject_kind = 'break'
                                         AND (json_extract(before_json, '$.entry_id') = ?4
                                           OR json_extract(after_json, '$.entry_id') = ?4))))"
            ),
            params![since, person, subject.kind(), subject.id()],
            |r| r.get(0),
        )
    };
    if by("actor_user_id = ?2")? {
        return Ok(Some(ReviewError::EditedSince));
    }
    if by("actor_user_id IS NULL AND ?2 IS NOT NULL")? {
        return Ok(Some(ReviewError::ChangedSince));
    }
    Ok(None)
}

/// What needs a look in `user_id`'s time: entries by start, then absences by
/// day.
pub fn pending(conn: &Connection, org_id: i64, user_id: i64) -> rusqlite::Result<Vec<ReviewItem>> {
    let mut found: Vec<(Subject, String, Option<i64>)> = Vec::new();
    for (table, order) in [("time_entries", "start_at"), ("absences", "day")] {
        let mut stmt = conn.prepare(&format!(
            "SELECT id, review_reason, updated_by FROM {table}
              WHERE org_id = ?1 AND user_id = ?2 AND status = 'needs_review'
              ORDER BY {order}, id"
        ))?;
        let rows = stmt
            .query_map(params![org_id, user_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, reason, by) in rows {
            let subject = if table == "absences" {
                Subject::Absence(id)
            } else {
                Subject::Entry(id)
            };
            found.push((subject, reason.unwrap_or_default(), by));
        }
    }
    // Stays a zone made no entry of, by when they began.
    let mut stmt = conn.prepare(
        "SELECT r.id FROM zone_refusals r JOIN zones z ON z.id = r.zone_id
          WHERE z.org_id = ?1 AND r.user_id = ?2 AND r.seen_at IS NULL
          ORDER BY r.zone_start_at, r.id",
    )?;
    let refused = stmt
        .query_map(params![org_id, user_id], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in refused {
        found.push((
            Subject::ZoneRefusal(id),
            ReviewReason::PossibleDuplicate.as_str().to_string(),
            None,
        ));
    }
    let mut items = Vec::with_capacity(found.len());
    for (subject, reason, updated_by) in found {
        let Some(reason) = ReviewReason::parse(&reason) else {
            continue;
        };
        let flag = match reason {
            ReviewReason::EditedByOther => last_flag(conn, subject)?,
            _ => None,
        };
        let (by, before, after, added_by_other, revertible) = match flag {
            Some(flag) => {
                let revertible = changed_since(conn, subject, user_id, flag.id)?.is_none();
                (
                    flag.actor_user_id,
                    flag.before.clone(),
                    state(conn, org_id, subject)?,
                    flag.before.is_none(),
                    revertible,
                )
            }
            None => (updated_by, None, None, false, false),
        };
        // The reason it needed a look for before the other person's change.
        let first_reason = before
            .as_ref()
            .filter(|b| b.get("status").and_then(Value::as_str) == Some("needs_review"))
            .and_then(|b| b.get("review_reason").and_then(Value::as_str))
            .and_then(ReviewReason::parse)
            .filter(|r| *r != ReviewReason::EditedByOther);
        let changed_by = match by.filter(|id| *id != user_id) {
            Some(id) => user_name(conn, id)?,
            None => None,
        };
        items.push(ReviewItem {
            subject,
            reason,
            changed_by,
            before,
            after,
            first_reason,
            added_by_other,
            revertible,
        });
    }
    Ok(items)
}

/// Sets `subject` back to `ok`, by `person`; the caller holds the write.
fn set_ok(
    conn: &Connection,
    now: Timestamp,
    person: i64,
    org_id: i64,
    subject: Subject,
) -> rusqlite::Result<()> {
    let before = state(conn, org_id, subject)?;
    match (subject, table(subject)) {
        (Subject::ZoneRefusal(id), _) => {
            conn.execute(
                "UPDATE zone_refusals SET seen_at = ?2 WHERE id = ?1",
                params![id, ts(now)],
            )?;
        }
        (_, Some(table)) => {
            conn.execute(
                &format!(
                    "UPDATE {table} SET status = 'ok', review_reason = NULL, updated_by = ?3,
                            updated_at = ?4
                      WHERE id = ?1 AND org_id = ?2"
                ),
                params![subject.id(), org_id, person, ts(now)],
            )?;
        }
        _ => return Ok(()),
    }
    let after = state(conn, org_id, subject)?;
    record_at(
        conn,
        org_id,
        now,
        Actor::User(person),
        Some(person),
        subject,
        "approve",
        before.as_ref(),
        after.as_ref(),
    )?;
    Ok(())
}

/// The person approves `subject`: it is `ok` again. Only the person may
/// approve ([`ReviewError::Forbidden`] for anyone else, an administrator
/// too). Approving what needs no look changes nothing.
pub fn approve(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    subject: Subject,
) -> Result<(), ReviewError> {
    let now = entries::whole_second(now);
    write(conn, || {
        let (person, status, _) = head(conn, org_id, subject)?.ok_or(ReviewError::NotFound)?;
        if actor.user_id() != Some(person) {
            return Err(ReviewError::Forbidden);
        }
        if status == Status::NeedsReview {
            set_ok(conn, now, person, org_id, subject)?;
        }
        Ok(())
    })
}

/// The person approves everything of theirs that needs a look in `week`
/// (entries that start in it, absences on its days, in the organisation's
/// time zone). Returns how many were approved.
pub fn approve_week(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org: &Org,
    user_id: i64,
    week: IsoWeek,
) -> Result<usize, ReviewError> {
    if actor.user_id() != Some(user_id) {
        return Err(ReviewError::Forbidden);
    }
    let now = entries::whole_second(now);
    let tz = period::tz_of(org);
    let days = week.days();
    let from = period::day_bounds(days[0], &tz).0;
    let to = period::day_bounds(days[6], &tz).1;
    write(conn, || {
        let mut subjects: Vec<Subject> = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT id FROM time_entries
              WHERE org_id = ?1 AND user_id = ?2 AND status = 'needs_review'
                AND start_at >= ?3 AND start_at < ?4 ORDER BY start_at, id",
        )?;
        for id in stmt.query_map(params![org.id, user_id, ts(from), ts(to)], |r| r.get(0))? {
            subjects.push(Subject::Entry(id?));
        }
        let mut stmt = conn.prepare(
            "SELECT id FROM absences
              WHERE org_id = ?1 AND user_id = ?2 AND status = 'needs_review'
                AND day >= ?3 AND day <= ?4 ORDER BY day, id",
        )?;
        for id in stmt.query_map(
            params![org.id, user_id, days[0].to_string(), days[6].to_string()],
            |r| r.get(0),
        )? {
            subjects.push(Subject::Absence(id?));
        }
        let mut stmt = conn.prepare(
            "SELECT r.id FROM zone_refusals r JOIN zones z ON z.id = r.zone_id
              WHERE z.org_id = ?1 AND r.user_id = ?2 AND r.seen_at IS NULL
                AND r.zone_start_at >= ?3 AND r.zone_start_at < ?4
              ORDER BY r.zone_start_at, r.id",
        )?;
        for id in stmt.query_map(params![org.id, user_id, ts(from), ts(to)], |r| r.get(0))? {
            subjects.push(Subject::ZoneRefusal(id?));
        }
        for subject in &subjects {
            set_ok(conn, now, user_id, org.id, *subject)?;
        }
        Ok(subjects.len())
    })
}

/// The person undoes another person's change of `subject`: it goes back to
/// what it was before the other person's first change (status and reason
/// included), or is deleted when the other person made it. Only for
/// `edited_by_other`, and only by the person.
pub fn revert(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org: &Org,
    subject: Subject,
) -> Result<(), ReviewError> {
    let now = entries::whole_second(now);
    write(conn, || {
        let (person, _, reason) = head(conn, org.id, subject)?.ok_or(ReviewError::NotFound)?;
        if actor.user_id() != Some(person) {
            return Err(ReviewError::Forbidden);
        }
        if reason != Some(ReviewReason::EditedByOther) {
            return Err(ReviewError::NotRevertible);
        }
        let flag = last_flag(conn, subject)?.ok_or(ReviewError::NotRevertible)?;
        if let Some(why) = changed_since(conn, subject, person, flag.id)? {
            return Err(why);
        }
        let current = state(conn, org.id, subject)?;
        match (&flag.before, subject) {
            (None, Subject::Entry(id)) => {
                entries::delete(conn, now, actor, org.id, id).map_err(|e| match e {
                    entries::EntryError::Db(e) => ReviewError::from(e),
                    _ => ReviewError::NotFound,
                })?;
            }
            (None, Subject::Absence(id)) => {
                absences::delete(conn, now, actor, org.id, id).map_err(|e| match e {
                    absences::AbsenceError::Db(e) => ReviewError::from(e),
                    _ => ReviewError::NotFound,
                })?;
            }
            (Some(before), Subject::Entry(id)) => {
                restore_entry(conn, now, person, org.id, id, before)?;
            }
            (Some(before), Subject::Absence(id)) => {
                absences::restore(conn, now, person, org, id, before).map_err(|e| match e {
                    absences::AbsenceError::Db(e) => ReviewError::from(e),
                    absences::AbsenceError::NotFound => ReviewError::NotFound,
                    absences::AbsenceError::NeedsHours => ReviewError::NeedsTarget,
                    _ => ReviewError::Conflict,
                })?;
            }
            _ => return Err(ReviewError::NotRevertible),
        }
        let after = state(conn, org.id, subject)?;
        record_at(
            conn,
            org.id,
            now,
            actor,
            Some(person),
            subject,
            "revert",
            current.as_ref(),
            after.as_ref(),
        )?;
        Ok(())
    })
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

fn time(v: &Value, key: &str) -> Result<Option<Timestamp>, ReviewError> {
    text(v, key)
        .map(|s| parse_ts(&s).map_err(ReviewError::from))
        .transpose()
}

/// Puts entry `id` back to the audit snapshot `snap` (fields, tags and
/// breaks), by `person`. A project or tag that is gone is left out.
fn restore_entry(
    conn: &Connection,
    now: Timestamp,
    person: i64,
    org_id: i64,
    id: i64,
    snap: &Value,
) -> Result<(), ReviewError> {
    let start = time(snap, "start")?.ok_or(ReviewError::NotRevertible)?;
    let end = time(snap, "end")?;
    let project = match snap.get("project_id").and_then(Value::as_i64) {
        Some(p) => projects::get(conn, org_id, p)?.map(|p| p.id),
        None => None,
    };
    let status = text(snap, "status")
        .as_deref()
        .and_then(Status::parse)
        .unwrap_or(Status::Ok);
    let reason = text(snap, "review_reason")
        .as_deref()
        .and_then(ReviewReason::parse)
        .filter(|_| status == Status::NeedsReview);
    let status = if reason.is_some() { status } else { Status::Ok };
    if end.is_none() {
        let other_running: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM time_entries
                             WHERE user_id = ?1 AND end_at IS NULL AND id != ?2)",
            params![person, id],
            |r| r.get(0),
        )?;
        if other_running {
            return Err(ReviewError::Conflict);
        }
    }
    conn.execute(
        "UPDATE time_entries
            SET project_id = ?3, description = ?4, start_at = ?5, end_at = ?6,
                status = ?7, review_reason = ?8, locked = ?9, updated_by = ?10, updated_at = ?11
          WHERE id = ?1 AND org_id = ?2",
        params![
            id,
            org_id,
            project,
            text(snap, "description").unwrap_or_default(),
            ts(start),
            end.map(ts),
            status.as_str(),
            reason.map(|r| r.as_str()),
            snap.get("locked").and_then(Value::as_bool).unwrap_or(false),
            person,
            ts(now),
        ],
    )?;
    conn.execute("DELETE FROM entry_tags WHERE entry_id = ?1", [id])?;
    for tag in snap
        .get("tag_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
    {
        conn.execute(
            "INSERT OR IGNORE INTO entry_tags (entry_id, tag_id)
             SELECT ?1, id FROM tags WHERE id = ?2 AND org_id = ?3",
            params![id, tag, org_id],
        )?;
    }
    conn.execute("DELETE FROM breaks WHERE entry_id = ?1", [id])?;
    for b in snap
        .get("breaks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        conn.execute(
            "INSERT INTO breaks (entry_id, start_at, end_at, minutes) VALUES (?1, ?2, ?3, ?4)",
            params![
                id,
                time(b, "start")?.map(ts),
                time(b, "end")?.map(ts),
                b.get("minutes").and_then(Value::as_i64),
            ],
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

/// The routes of the review page and its buttons.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/review", on_get(page))
        .route("/review/approve", post(approve_one))
        .route("/review/revert", post(revert_one))
        .route("/review/approve-week", post(approve_whole_week))
        .route("/review/count", on_get(count))
}

/// `GET /review/count`: how many things need a look (`{"count": n}`), the
/// number the side menu shows beside the review page: the page's own list
/// ([`pending`]) for the person it opens on, in the organisation of the
/// request. For an administrator in another organisation that is the person
/// the page opens on there; nobody there is zero.
async fn count(
    State(core): State<Core>,
    user: CurrentUser,
    scope: OrgScope,
) -> ApiResult<Response> {
    let n = core
        .with_conn(move |c| {
            Ok(match access::shown(c, &user, &scope, None)? {
                Some(shown) => pending(c, scope.id(), shown.user_id)?.len(),
                None => 0,
            })
        })
        .await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "count": n })),
    )
        .into_response())
}

/// One item on the page.
pub struct ReviewRow {
    /// `entry`, `absence` or `refusal` (the form's `kind`).
    pub kind: &'static str,
    pub id: i64,
    pub href: String,
    pub title: String,
    pub color: String,
    /// The tile's icon: `clock` (entry), `sun` (holiday), `heart` (sickness)
    /// or `signal` (a refused zone stay).
    pub icon: &'static str,
    /// A line that explains the item; empty for most.
    pub note: String,
    /// The day and times, or the day of an absence.
    pub when: String,
    /// Net hours of an entry, the length of an absence; empty for a refused
    /// zone stay.
    pub hours: String,
    pub reason: String,
    /// The reason it needed a look for before another person's change;
    /// empty when there was none.
    pub first_reason: String,
    /// Empty when the app did it.
    pub changed_by: String,
    /// What it was before another person's change; empty when they made it
    /// or for other reasons.
    pub before: String,
    pub added_by_other: bool,
    pub can_revert: bool,
    /// `{title}, {when}`: names the row for the buttons' accessible names.
    pub label: String,
}

/// The items of one week.
pub struct ReviewWeek {
    pub title: String,
    /// `YYYY-Www` for the approve-week button.
    pub week: String,
    pub rows: Vec<ReviewRow>,
}

#[derive(Template)]
#[template(path = "review.html")]
struct ReviewPage {
    ctx: PageCtx,
    weeks: Vec<ReviewWeek>,
    picker: Option<Picker>,
    other_name: String,
    /// The person themself, who may approve (a viewer too: it is their
    /// decision about their own time).
    can_act: bool,
    /// The user may change time (not a viewer): the "Fix" link.
    can_edit: bool,
    count: usize,
}

/// A reason as the pages show it.
pub fn reason_label(r: ReviewReason) -> &'static str {
    match r {
        ReviewReason::AutoClosed => i18n::t("entries.reason_auto_closed"),
        ReviewReason::StoppedByOther => i18n::t("entries.reason_stopped_by_other"),
        ReviewReason::LateEvent => i18n::t("entries.reason_late_event"),
        ReviewReason::EditedByOther => i18n::t("entries.reason_edited_by_other"),
        ReviewReason::WorkoutChanged => i18n::t("entries.reason_workout_changed"),
        ReviewReason::PossibleDuplicate => i18n::t("entries.reason_possible_duplicate"),
    }
}

/// An entry snapshot in words: day, times, project, description.
fn describe_entry(v: &Value, tz: &TimeZone, names: &HashMap<i64, String>) -> String {
    let start = text(v, "start").and_then(|s| parse_ts(&s).ok());
    let end = text(v, "end").and_then(|s| parse_ts(&s).ok());
    let Some(start) = start else {
        return String::new();
    };
    let mut out = format!(
        "{} {}\u{2013}{}",
        i18n::fmt_weekday_day_month_in(i18n::current(), period::local_date(start, tz)),
        period::fmt_hm(start, tz),
        end.map(|e| period::fmt_hm(e, tz)).unwrap_or_default()
    );
    let project = v
        .get("project_id")
        .and_then(Value::as_i64)
        .and_then(|p| names.get(&p).cloned())
        .unwrap_or_else(|| i18n::t("entries.no_project").to_string());
    out.push_str(" · ");
    out.push_str(&project);
    if let Some(d) = text(v, "description").filter(|d| !d.is_empty()) {
        out.push_str(" · ");
        out.push_str(&d);
    }
    out
}

/// An absence snapshot in words: day, kind, length.
fn describe_absence(v: &Value) -> String {
    let day = text(v, "day").and_then(|d| d.parse::<civil::Date>().ok());
    let kind = text(v, "kind").as_deref().and_then(AbsenceKind::parse);
    let (Some(day), Some(kind)) = (day, kind) else {
        return String::new();
    };
    let kind = match kind {
        AbsenceKind::Holiday => i18n::t("absences.kind_holiday"),
        AbsenceKind::Sickness => i18n::t("absences.kind_sickness"),
    };
    let length = if v.get("full_day").and_then(Value::as_bool).unwrap_or(false) {
        i18n::t("absences.full_day").to_string()
    } else {
        let minutes = v.get("minutes").and_then(Value::as_i64).unwrap_or(0);
        i18n::tf(
            "absences.hours",
            &[("hours", &period::fmt_hours(minutes * 60))],
        )
    };
    format!(
        "{} · {kind} · {length}",
        i18n::fmt_weekday_day_month_in(i18n::current(), day)
    )
}

fn query_user(uri: &Uri) -> Option<String> {
    url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .filter(|(k, _)| k == "user")
        .map(|(_, v)| v.into_owned())
        .last()
}

fn form_value(body: &[u8], key: &str) -> Option<String> {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
}

/// What the page loads in one go.
struct Loaded {
    shown: access::Shown,
    items: Vec<ReviewItem>,
    entries: HashMap<i64, entries::Entry>,
    nets: HashMap<i64, i64>,
    absences: HashMap<i64, absences::Absence>,
    refusals: HashMap<i64, Refusal>,
    names: HashMap<i64, String>,
    colors: HashMap<i64, String>,
}

async fn page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    uri: Uri,
) -> ApiResult<impl IntoResponse> {
    let now = puffin.clock.now();
    let tz = period::tz_of(&scope.org);
    let asked = query_user(&uri);
    let (viewer, scope2) = (user.clone(), scope.clone());
    let loaded = core
        .with_conn(move |c| {
            let org2 = &scope2.org;
            let Some(shown) = access::shown(c, &viewer, &scope2, asked.as_deref())? else {
                return Ok(None);
            };
            let items = pending(c, org2.id, shown.user_id)?;
            let mut entries = HashMap::new();
            let mut nets = HashMap::new();
            let mut absences_by_id = HashMap::new();
            let mut refusals = HashMap::new();
            for item in &items {
                match item.subject {
                    Subject::Entry(id) => {
                        if let Some(e) = entries::get(c, org2.id, id)? {
                            let b = breaks::breaks_for(c, org2.id, id)?;
                            nets.insert(id, entries::net_of(&e, &b, now));
                            entries.insert(id, e);
                        }
                    }
                    Subject::Absence(id) => {
                        if let Some(a) = absences::get(c, org2.id, id)? {
                            absences_by_id.insert(id, a);
                        }
                    }
                    Subject::ZoneRefusal(id) => {
                        if let Some(r) = refusal(c, org2.id, id)? {
                            refusals.insert(id, r);
                        }
                    }
                    _ => {}
                }
            }
            let all = projects::list(c, org2.id, true)?;
            let colors = all.iter().map(|p| (p.id, p.color.clone())).collect();
            let names = all.into_iter().map(|p| (p.id, p.name)).collect();
            Ok(Some(Loaded {
                shown,
                items,
                entries,
                nets,
                absences: absences_by_id,
                refusals,
                names,
                colors,
            }))
        })
        .await?
        .ok_or(ApiError::NotFound)?;
    let can_act = !loaded.shown.is_other();
    let user_q = if loaded.shown.is_other() {
        format!("&user={}", loaded.shown.user_id)
    } else {
        String::new()
    };
    let mut by_week: Vec<(IsoWeek, civil::Date, ReviewRow)> = Vec::new();
    for item in &loaded.items {
        let changed_by = item.changed_by.clone().unwrap_or_default();
        let before = item.before.as_ref();
        let added_by_other = item.added_by_other;
        let first_reason = item
            .first_reason
            .map(|r| reason_label(r).to_string())
            .unwrap_or_default();
        let row = match item.subject {
            Subject::Entry(id) => {
                let Some(e) = loaded.entries.get(&id) else {
                    continue;
                };
                let day = period::local_date(e.start, &tz);
                let title = e
                    .project_id
                    .and_then(|p| loaded.names.get(&p).cloned())
                    .unwrap_or_else(|| i18n::t("entries.no_project").to_string());
                let end = e.end.map(|t| period::fmt_hm(t, &tz)).unwrap_or_default();
                (
                    day,
                    ReviewRow {
                        kind: "entry",
                        id,
                        href: format!("/entries/{id}"),
                        title,
                        color: e
                            .project_id
                            .and_then(|p| loaded.colors.get(&p).cloned())
                            .unwrap_or_default(),
                        icon: "clock",
                        note: String::new(),
                        when: format!(
                            "{} {}\u{2013}{end}",
                            i18n::fmt_weekday_day_month_in(i18n::current(), day),
                            period::fmt_hm(e.start, &tz)
                        ),
                        hours: period::fmt_hours(loaded.nets.get(&id).copied().unwrap_or(0)),
                        reason: reason_label(item.reason).to_string(),
                        first_reason: first_reason.clone(),
                        changed_by,
                        before: before
                            .map(|b| describe_entry(b, &tz, &loaded.names))
                            .unwrap_or_default(),
                        added_by_other,
                        can_revert: item.revertible,
                        label: String::new(),
                    },
                )
            }
            Subject::Absence(id) => {
                let Some(a) = loaded.absences.get(&id) else {
                    continue;
                };
                let row = absences::row_of(a);
                (
                    a.day,
                    ReviewRow {
                        kind: "absence",
                        id,
                        href: row.href,
                        title: row.kind,
                        color: if row.holiday { "teal" } else { "violet" }.to_string(),
                        icon: if row.holiday { "sun" } else { "heart" },
                        note: String::new(),
                        when: row.day,
                        hours: row.length,
                        reason: reason_label(item.reason).to_string(),
                        first_reason: first_reason.clone(),
                        changed_by,
                        before: before.map(describe_absence).unwrap_or_default(),
                        added_by_other,
                        can_revert: item.revertible,
                        label: String::new(),
                    },
                )
            }
            Subject::ZoneRefusal(id) => {
                let Some(r) = loaded.refusals.get(&id) else {
                    continue;
                };
                let day = period::local_date(r.start, &tz);
                (
                    day,
                    ReviewRow {
                        kind: "refusal",
                        id,
                        href: format!("/entries?week={}{user_q}", period::iso_week(day)),
                        title: r.zone_name.clone(),
                        color: r
                            .project_id
                            .and_then(|p| loaded.colors.get(&p).cloned())
                            .unwrap_or_default(),
                        icon: "signal",
                        note: i18n::t("review.refused_note").to_string(),
                        when: i18n::tf(
                            "review.refused_when",
                            &[
                                ("day", &i18n::fmt_weekday_day_month_in(i18n::current(), day)),
                                ("time", &period::fmt_hm(r.start, &tz)),
                            ],
                        ),
                        hours: String::new(),
                        reason: i18n::t("review.reason_zone_refused").to_string(),
                        first_reason: String::new(),
                        changed_by,
                        before: String::new(),
                        added_by_other,
                        can_revert: false,
                        label: String::new(),
                    },
                )
            }
            _ => continue,
        };
        let (day, mut row) = row;
        row.label = format!("{}, {}", row.title, row.when);
        by_week.push((period::iso_week(day), day, row));
    }
    by_week.sort_by_key(|(w, d, _)| (w.monday(), *d));
    let count = by_week.len();
    let mut weeks: Vec<ReviewWeek> = Vec::new();
    for (week, _, row) in by_week {
        let key = week.to_string();
        match weeks.last_mut() {
            Some(w) if w.week == key => w.rows.push(row),
            _ => weeks.push(ReviewWeek {
                title: i18n::tf(
                    "entries.week_title",
                    &[
                        ("week", &week.week().to_string()),
                        ("year", &week.year().to_string()),
                    ],
                ),
                week: key,
                rows: vec![row],
            }),
        }
    }
    let (ctx, jar) = PageCtx::build(
        &core,
        Some(&user),
        &jar,
        i18n::t("review.title"),
        "review",
        "",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(ReviewPage {
            ctx,
            weeks,
            other_name: loaded.shown.other_name.clone(),
            picker: loaded.shown.picker,
            can_act,
            can_edit: user.can_edit(),
            count,
        }),
    ))
}

/// The subject a button names (`kind` and `id`), if it is one.
fn subject_of(body: &[u8]) -> Option<Subject> {
    let id: i64 = form_value(body, "id")?.trim().parse().ok()?;
    match form_value(body, "kind")?.trim() {
        "entry" => Some(Subject::Entry(id)),
        "absence" => Some(Subject::Absence(id)),
        "refusal" => Some(Subject::ZoneRefusal(id)),
        _ => None,
    }
}

/// Checks that the user may see `subject` (else "not found"); the model then
/// refuses anyone but its person ("forbidden").
async fn checked_subject(
    core: &Core,
    user: &CurrentUser,
    scope: &OrgScope,
    body: &[u8],
) -> ApiResult<Subject> {
    let subject = subject_of(body).ok_or(ApiError::NotFound)?;
    let org_id = scope.id();
    let person = core
        .with_conn(move |c| head(c, org_id, subject))
        .await?
        .ok_or(ApiError::NotFound)?
        .0;
    // Approving or undoing is the person's decision about their own time:
    // seeing it is enough here, and the model lets only the person do it.
    let (viewer, scope) = (user.clone(), scope.clone());
    core.with_conn(move |c| Ok(access::check(c, &viewer, &scope, person, Want::View)))
        .await??;
    Ok(subject)
}

/// The page error of a refusal; `Ok` with a message key for what the person
/// can read on the page.
fn refused(e: ReviewError) -> Result<&'static str, ApiError> {
    match e {
        ReviewError::NotFound => Err(ApiError::NotFound),
        ReviewError::Forbidden => Err(ApiError::Forbidden),
        ReviewError::NotRevertible => Ok("review.err_not_revertible"),
        ReviewError::Conflict => Ok("review.err_conflict"),
        ReviewError::NeedsTarget => Ok("review.err_needs_target"),
        ReviewError::EditedSince => Ok("review.err_edited_since"),
        ReviewError::ChangedSince => Ok("review.err_changed_since"),
        ReviewError::Db(e) => Err(ApiError::internal(e)),
    }
}

fn back(jar: SignedCookieJar, kind: &str, text: String) -> Response {
    (flash(jar, kind, text), Redirect::to("/review")).into_response()
}

async fn approve_one(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    let now = puffin.clock.now();
    let subject = checked_subject(&core, &user, &scope, &body).await?;
    let (actor, org_id) = (Actor::User(user.id), scope.id());
    let done = core
        .with_conn(move |c| Ok(approve(c, now, actor, org_id, subject)))
        .await?;
    match done {
        Ok(()) => Ok(back(jar, "success", i18n::t("review.approved").to_string())),
        Err(e) => Ok(back(jar, "error", i18n::t(refused(e)?).to_string())),
    }
}

async fn revert_one(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    let now = puffin.clock.now();
    let subject = checked_subject(&core, &user, &scope, &body).await?;
    let (actor, org2) = (Actor::User(user.id), scope.org.clone());
    let done = core
        .with_conn(move |c| Ok(revert(c, now, actor, &org2, subject)))
        .await?;
    match done {
        Ok(()) => Ok(back(jar, "success", i18n::t("review.reverted").to_string())),
        Err(e) => Ok(back(jar, "error", i18n::t(refused(e)?).to_string())),
    }
}

async fn approve_whole_week(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    let now = puffin.clock.now();
    // Approving is the person's own decision, in the organisation of the
    // request like approving one item: an administrator in another
    // organisation is nobody there.
    if scope.foreign {
        return Err(ApiError::NotFound);
    }
    let week = form_value(&body, "week")
        .and_then(|w| IsoWeek::parse(w.trim()))
        .ok_or_else(|| ApiError::bad_request(i18n::t("review.err_week")))?;
    let (actor, uid) = (Actor::User(user.id), user.id);
    let org = scope.org.clone();
    let done = core
        .with_conn(move |c| Ok(approve_week(c, now, actor, &org, uid, week)))
        .await?;
    match done {
        Ok(n) => Ok(back(
            jar,
            "success",
            i18n::tf("review.approved_week", &[("count", &n.to_string())]),
        )),
        Err(e) => Ok(back(jar, "error", i18n::t(refused(e)?).to_string())),
    }
}
