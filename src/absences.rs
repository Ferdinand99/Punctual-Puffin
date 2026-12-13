//! Absences: holiday and sickness, for a full day or a number of hours, with
//! an optional note. They are not work, but they count toward the weekly
//! target (`crate::summary`), and holiday uses up the vacation days.
//!
//! A full day is a fifth of the person's weekly target, so it needs one; it
//! can only be a working day (Monday to Friday, not a public holiday in the
//! organisation's calendar). A range of days is a full day on each working
//! day in it. The model (functions over a connection) comes first; the pages
//! under `/absences` follow. Every change is written to the audit log at the
//! time the caller gives, which is the app clock.

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get as on_get, post};
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::{Timestamp, ToSpan as _, civil};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};
use vole_kit::auth::CurrentUser;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::{PageCtx, flash};
use vole_kit::state::Core;

use crate::Puffin;
use crate::access::{self, Mode, Picker, Want};
use crate::audit::{Actor, Subject, record_at};
use crate::db::{ReviewReason, Status, ts, write};
use crate::org::{self, Member, Org};
use crate::period::{self, HolidayCalendar, TargetPlan};
use crate::scope::OrgScope;
use crate::summary::{self, AbsenceKind, AbsenceLine};

/// The longest note, in characters.
pub const MAX_NOTE_CHARS: usize = 500;

/// The most minutes of absence on one day.
pub const MAX_DAY_MINUTES: i64 = 24 * 60;

/// The longest range of days added at once.
pub const MAX_RANGE_DAYS: i64 = 366;

/// An absence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Absence {
    pub id: i64,
    pub org_id: i64,
    pub user_id: i64,
    /// The local date.
    pub day: civil::Date,
    pub kind: AbsenceKind,
    /// The minutes: those stored for a part of a day; for a full day a fifth
    /// of the weekly target in effect on its day (nothing is stored for a
    /// full day, so it follows the target; 0 if that day has no target).
    pub minutes: i64,
    /// A full day: one day of the vacation balance.
    pub full_day: bool,
    pub note: String,
    pub status: Status,
    pub review_reason: Option<ReviewReason>,
}

impl Absence {
    /// The absence as a line for `summary::totals`.
    pub fn line(&self) -> AbsenceLine {
        AbsenceLine {
            date: self.day,
            kind: self.kind,
            minutes: self.minutes,
            full_day: self.full_day,
        }
    }
}

/// What a person can set on an absence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbsenceInput {
    pub day: civil::Date,
    pub kind: AbsenceKind,
    /// The minutes of a part of a day; ignored for a full day.
    pub minutes: Option<i64>,
    pub full_day: bool,
    pub note: String,
}

/// Why an absence could not be saved.
#[derive(Debug)]
pub enum AbsenceError {
    /// A full day needs a weekly target, and a part of a day needs its hours.
    NeedsHours,
    /// The day would have more than 24 hours of absence.
    DayOverfull(civil::Date),
    /// A full day shares its day with no other absence: the day already has
    /// a full day, or the full day would join other absence on it.
    DayTaken(civil::Date),
    /// The member given is not the person the absence is for (the pages
    /// answer "not found" for other people's absences before this).
    Forbidden,
    NotFound,
    /// The minutes are not 1 to 1440.
    InvalidMinutes,
    /// A full day on a Saturday, a Sunday or a public holiday.
    NotWorkday,
    NoteTooLong,
    /// The range ends before it starts, or is longer than a year.
    BadRange,
    /// The range has no working day.
    NoWorkdays,
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for AbsenceError {
    fn from(e: rusqlite::Error) -> Self {
        AbsenceError::Db(e)
    }
}

impl std::fmt::Display for AbsenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AbsenceError::NeedsHours => f.write_str("the hours are needed"),
            AbsenceError::DayOverfull(d) => write!(f, "{d} would have over 24 hours of absence"),
            AbsenceError::DayTaken(d) => write!(f, "{d} has a full day or other absence"),
            AbsenceError::Forbidden => f.write_str("not allowed"),
            AbsenceError::NotFound => f.write_str("there is no such absence"),
            AbsenceError::InvalidMinutes => f.write_str("the minutes are not 1 to 1440"),
            AbsenceError::NotWorkday => f.write_str("a full day must be a working day"),
            AbsenceError::NoteTooLong => {
                write!(f, "the note is over {MAX_NOTE_CHARS} characters")
            }
            AbsenceError::BadRange => f.write_str("the range is not valid"),
            AbsenceError::NoWorkdays => f.write_str("the range has no working day"),
            AbsenceError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for AbsenceError {}

const SELECT: &str = "SELECT id, org_id, user_id, day, kind, minutes, full_day, note, status,
        review_reason
   FROM absences";

fn bad(col: usize, what: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, what.into())
}

fn absence_row(r: &Row<'_>) -> rusqlite::Result<Absence> {
    let day: String = r.get(3)?;
    let kind: String = r.get(4)?;
    let status: String = r.get(8)?;
    let reason: Option<String> = r.get(9)?;
    Ok(Absence {
        id: r.get(0)?,
        org_id: r.get(1)?,
        user_id: r.get(2)?,
        day: day
            .parse()
            .map_err(|e| bad(3, format!("not a date ({day:?}): {e}")))?,
        kind: AbsenceKind::parse(&kind).ok_or_else(|| bad(4, format!("kind {kind:?}")))?,
        // A full day's minutes come from the weekly target (`resolve`).
        minutes: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
        full_day: r.get(6)?,
        note: r.get(7)?,
        status: Status::parse(&status).ok_or_else(|| bad(8, format!("status {status:?}")))?,
        review_reason: match reason {
            Some(s) => Some(ReviewReason::parse(&s).ok_or_else(|| bad(9, format!("{s:?}")))?),
            None => None,
        },
    })
}

/// Gives every full day its minutes: a fifth of its person's weekly target
/// in effect on its day.
fn resolve(conn: &Connection, absences: &mut [Absence]) -> rusqlite::Result<()> {
    let mut plans: Vec<(i64, TargetPlan)> = Vec::new();
    for a in absences.iter_mut().filter(|a| a.full_day) {
        let plan = match plans.iter().position(|(u, _)| *u == a.user_id) {
            Some(i) => &plans[i].1,
            None => {
                plans.push((a.user_id, org::target_plan(conn, a.user_id)?));
                &plans[plans.len() - 1].1
            }
        };
        a.minutes = plan.day_minutes(a.day).unwrap_or(0);
    }
    Ok(())
}

/// The absence `id` in the organisation `org_id`, if there is one.
pub fn get(conn: &Connection, org_id: i64, id: i64) -> rusqlite::Result<Option<Absence>> {
    let found = conn
        .query_row(
            &format!("{SELECT} WHERE id = ?1 AND org_id = ?2"),
            params![id, org_id],
            absence_row,
        )
        .optional()?;
    let mut found: Vec<Absence> = found.into_iter().collect();
    resolve(conn, &mut found)?;
    Ok(found.pop())
}

/// The first full day of `user_id` on or after `from` whose day has no
/// weekly target: a full day needs one. `None` when there is none.
pub fn first_full_day_without_target(
    conn: &Connection,
    user_id: i64,
    from: civil::Date,
) -> rusqlite::Result<Option<civil::Date>> {
    let plan = org::target_plan(conn, user_id)?;
    let mut stmt = conn.prepare(
        "SELECT day FROM absences WHERE user_id = ?1 AND full_day = 1 AND day >= ?2
          ORDER BY day",
    )?;
    let days = stmt
        .query_map(params![user_id, from.to_string()], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for day in days {
        let d: civil::Date = day
            .parse()
            .map_err(|e| bad(0, format!("not a date ({day:?}): {e}")))?;
        if plan.day_minutes(d).is_none() {
            return Ok(Some(d));
        }
    }
    Ok(None)
}

/// The person's absences on the days `from` to `to` (both included), by day.
pub fn list_range(
    conn: &Connection,
    org_id: i64,
    user_id: i64,
    from: civil::Date,
    to: civil::Date,
) -> rusqlite::Result<Vec<Absence>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE user_id = ?1 AND org_id = ?2 AND day >= ?3 AND day <= ?4
          ORDER BY day, id"
    ))?;
    let mut found = stmt
        .query_map(
            params![user_id, org_id, from.to_string(), to.to_string()],
            absence_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    resolve(conn, &mut found)?;
    Ok(found)
}

/// Whether `d` is a working day: Monday to Friday and not a public holiday.
pub fn is_workday(cal: HolidayCalendar, d: civil::Date) -> bool {
    period::is_workday(cal, d)
}

/// The input as it will be stored: the note trimmed and every field checked.
/// A full day stores no minutes (they follow the weekly target), but its day
/// must have a target (`target`) and be a working day.
fn checked(
    org: &Org,
    input: &AbsenceInput,
    target: &TargetPlan,
) -> Result<AbsenceInput, AbsenceError> {
    let note = input.note.trim().to_string();
    if note.chars().count() > MAX_NOTE_CHARS {
        return Err(AbsenceError::NoteTooLong);
    }
    let minutes = if input.full_day {
        if !is_workday(org.holiday_calendar, input.day) {
            return Err(AbsenceError::NotWorkday);
        }
        target
            .day_minutes(input.day)
            .ok_or(AbsenceError::NeedsHours)?;
        None
    } else {
        let m = input.minutes.ok_or(AbsenceError::NeedsHours)?;
        if !(1..=MAX_DAY_MINUTES).contains(&m) {
            return Err(AbsenceError::InvalidMinutes);
        }
        Some(m)
    };
    Ok(AbsenceInput {
        day: input.day,
        kind: input.kind,
        minutes,
        full_day: input.full_day,
        note,
    })
}

/// Refuses a day where a full day would share the day with other absence
/// (either one being the full day), or that would get more than 24 hours of
/// absence. `except` is the absence being changed.
fn check_day(
    conn: &Connection,
    org_id: i64,
    user_id: i64,
    input: &AbsenceInput,
    except: Option<i64>,
) -> Result<(), AbsenceError> {
    let (count, sum, full): (i64, i64, bool) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(minutes), 0), COALESCE(MAX(full_day), 0) FROM absences
          WHERE user_id = ?1 AND org_id = ?2 AND day = ?3 AND id IS NOT ?4",
        params![user_id, org_id, input.day.to_string(), except],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if count > 0 && (full || input.full_day) {
        return Err(AbsenceError::DayTaken(input.day));
    }
    if sum + input.minutes.unwrap_or(0) > MAX_DAY_MINUTES {
        return Err(AbsenceError::DayOverfull(input.day));
    }
    Ok(())
}

/// The absence as JSON for the audit log.
pub(crate) fn snapshot(a: &Absence) -> Value {
    json!({
        "user_id": a.user_id,
        "day": a.day.to_string(),
        "kind": a.kind.as_str(),
        // A full day stores no minutes: they follow the weekly target.
        "minutes": (!a.full_day).then_some(a.minutes),
        "full_day": a.full_day,
        "note": a.note,
        "status": a.status.as_str(),
        "review_reason": a.review_reason.map(|r| r.as_str()),
    })
}

fn audit(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    a: &Absence,
    action: &str,
    before: Option<&Value>,
    after: Option<&Value>,
) -> rusqlite::Result<i64> {
    record_at(
        conn,
        a.org_id,
        now,
        actor,
        Some(a.user_id),
        Subject::Absence(a.id),
        action,
        before,
        after,
    )
}

/// Adds a checked absence; the caller holds the write.
fn add(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org: &Org,
    user_id: i64,
    input: &AbsenceInput,
) -> Result<i64, AbsenceError> {
    check_day(conn, org.id, user_id, input, None)?;
    conn.execute(
        "INSERT INTO absences
             (org_id, user_id, day, kind, minutes, full_day, note,
              created_by, updated_by, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9, ?9)",
        params![
            org.id,
            user_id,
            input.day.to_string(),
            input.kind.as_str(),
            input.minutes,
            input.full_day,
            input.note,
            actor.user_id(),
            ts(now),
        ],
    )?;
    let id = conn.last_insert_rowid();
    let added = get(conn, org.id, id)?.ok_or(AbsenceError::NotFound)?;
    audit(
        conn,
        now,
        actor,
        &added,
        "create",
        None,
        Some(&snapshot(&added)),
    )?;
    Ok(id)
}

/// Adds an absence for `user_id` (whose member row is `member`) and returns
/// its id. A full day is a fifth of the weekly target in effect on its day.
pub fn insert(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org: &Org,
    user_id: i64,
    input: &AbsenceInput,
    member: &Member,
) -> Result<i64, AbsenceError> {
    if member.user_id != user_id {
        return Err(AbsenceError::Forbidden);
    }
    write(conn, || {
        if !org::is_member_of(conn, user_id, org.id)? {
            return Err(AbsenceError::NotFound);
        }
        let target = org::target_plan(conn, user_id)?;
        let input = checked(org, input, &target)?;
        let id = add(conn, now, actor, org, user_id, &input)?;
        // Made by someone else: the person approves it.
        crate::review::created_by_other(conn, now, actor, org.id, Subject::Absence(id))?;
        Ok(id)
    })
}

/// Adds a full day of `kind` on every working day from `from` to `to` (both
/// included) and returns the ids. All of them are added, or none: a day that
/// already has any absence refuses the whole range, and the error names it.
#[allow(clippy::too_many_arguments)]
pub fn insert_range(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org: &Org,
    user_id: i64,
    from: civil::Date,
    to: civil::Date,
    kind: AbsenceKind,
    note: &str,
    member: &Member,
) -> Result<Vec<i64>, AbsenceError> {
    if member.user_id != user_id {
        return Err(AbsenceError::Forbidden);
    }
    let length = (to - from).get_days();
    if to < from || i64::from(length) >= MAX_RANGE_DAYS {
        return Err(AbsenceError::BadRange);
    }
    let days: Vec<civil::Date> = (0..=length)
        .filter_map(|i| from.checked_add(i.days()).ok())
        .filter(|d| is_workday(org.holiday_calendar, *d))
        .collect();
    if days.is_empty() {
        return Err(AbsenceError::NoWorkdays);
    }
    write(conn, || {
        if !org::is_member_of(conn, user_id, org.id)? {
            return Err(AbsenceError::NotFound);
        }
        let target = org::target_plan(conn, user_id)?;
        let mut ids = Vec::with_capacity(days.len());
        for day in &days {
            let input = checked(
                org,
                &AbsenceInput {
                    day: *day,
                    kind,
                    minutes: None,
                    full_day: true,
                    note: note.to_string(),
                },
                &target,
            )?;
            let id = add(conn, now, actor, org, user_id, &input)?;
            crate::review::created_by_other(conn, now, actor, org.id, Subject::Absence(id))?;
            ids.push(id);
        }
        Ok(ids)
    })
}

/// Changes an absence (whose person's member row is `member`). Saving what is
/// already there changes nothing and writes no audit row. A change by
/// someone other than the person is marked for them to approve
/// (`edited_by_other`, see `crate::review`).
pub fn update(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org: &Org,
    id: i64,
    input: &AbsenceInput,
    member: &Member,
) -> Result<(), AbsenceError> {
    crate::review::by_other(conn, now, actor, org.id, Subject::Absence(id), || {
        let before = get(conn, org.id, id)?.ok_or(AbsenceError::NotFound)?;
        if member.user_id != before.user_id {
            return Err(AbsenceError::Forbidden);
        }
        let target = org::target_plan(conn, before.user_id)?;
        let input = checked(org, input, &target)?;
        let unchanged = before.day == input.day
            && before.kind == input.kind
            && (input.full_day || Some(before.minutes) == input.minutes)
            && before.full_day == input.full_day
            && before.note == input.note;
        if unchanged {
            return Ok(());
        }
        check_day(conn, org.id, before.user_id, &input, Some(id))?;
        conn.execute(
            "UPDATE absences
                SET day = ?2, kind = ?3, minutes = ?4, full_day = ?5, note = ?6,
                    updated_by = ?7, updated_at = ?8
              WHERE id = ?1 AND org_id = ?9",
            params![
                id,
                input.day.to_string(),
                input.kind.as_str(),
                input.minutes,
                input.full_day,
                input.note,
                actor.user_id(),
                ts(now),
                org.id,
            ],
        )?;
        let after = get(conn, org.id, id)?.ok_or(AbsenceError::NotFound)?;
        audit(
            conn,
            now,
            actor,
            &after,
            "update",
            Some(&snapshot(&before)),
            Some(&snapshot(&after)),
        )?;
        Ok(())
    })
}

/// Deletes an absence.
pub fn delete(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    id: i64,
) -> Result<(), AbsenceError> {
    write(conn, || {
        let before = get(conn, org_id, id)?.ok_or(AbsenceError::NotFound)?;
        conn.execute(
            "DELETE FROM absences WHERE id = ?1 AND org_id = ?2",
            params![id, org_id],
        )?;
        audit(
            conn,
            now,
            actor,
            &before,
            "delete",
            Some(&snapshot(&before)),
            None,
        )?;
        Ok(())
    })
}

/// Puts absence `id` back to the audit snapshot `snap`, by `person` (a
/// revert of another person's change, `crate::review`). The old values are
/// checked again: a day that has other absence now, or a full day whose day
/// no longer has a weekly target, refuses it. The caller holds the write and
/// writes the audit row.
pub(crate) fn restore(
    conn: &Connection,
    now: Timestamp,
    person: i64,
    org: &Org,
    id: i64,
    snap: &Value,
) -> Result<(), AbsenceError> {
    let current = get(conn, org.id, id)?.ok_or(AbsenceError::NotFound)?;
    let text = |key: &str| snap.get(key).and_then(Value::as_str).map(str::to_string);
    let day = text("day")
        .and_then(|d| d.parse::<civil::Date>().ok())
        .ok_or(AbsenceError::BadRange)?;
    let kind = text("kind")
        .as_deref()
        .and_then(AbsenceKind::parse)
        .ok_or(AbsenceError::BadRange)?;
    let wanted = AbsenceInput {
        day,
        kind,
        minutes: snap.get("minutes").and_then(Value::as_i64),
        full_day: snap
            .get("full_day")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        note: text("note").unwrap_or_default(),
    };
    let target = org::target_plan(conn, current.user_id)?;
    let input = checked(org, &wanted, &target)?;
    check_day(conn, org.id, current.user_id, &input, Some(id))?;
    let reason = text("review_reason")
        .as_deref()
        .and_then(ReviewReason::parse);
    let status = if reason.is_some() {
        Status::NeedsReview
    } else {
        Status::Ok
    };
    conn.execute(
        "UPDATE absences
            SET day = ?3, kind = ?4, minutes = ?5, full_day = ?6, note = ?7, status = ?8,
                review_reason = ?9, updated_by = ?10, updated_at = ?11
          WHERE id = ?1 AND org_id = ?2",
        params![
            id,
            org.id,
            input.day.to_string(),
            input.kind.as_str(),
            input.minutes,
            input.full_day,
            input.note,
            status.as_str(),
            reason.map(|r| r.as_str()),
            person,
            ts(now),
        ],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------

/// The routes of the absence pages.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/absences", on_get(list_page).post(create))
        .route("/absences/{id}", on_get(edit_page).post(save))
        .route("/absences/{id}/delete", post(delete_absence))
}

/// The vacation balance as the pages show it (Today, the absence page).
pub struct VacationView {
    pub year: i16,
    /// Empty when the balance cannot be measured (no weekly target).
    pub used: String,
    pub total: String,
    pub left: String,
    /// `text-bad` when more is taken than the year allows.
    pub left_class: &'static str,
}

impl VacationView {
    /// Whether there is a balance to show (else: ask for a weekly target).
    pub fn known(&self) -> bool {
        !self.used.is_empty()
    }
}

/// The vacation balance for `year` with that year's `total` days, the weekly
/// target over time and the year's absences.
pub fn vacation_view(
    total: i64,
    target: &TargetPlan,
    year: i16,
    absences: &[AbsenceLine],
) -> VacationView {
    match summary::vacation_balance(total, target, year, absences) {
        Some(b) => VacationView {
            year,
            used: summary::fmt_days(b.used_days()),
            total: total.to_string(),
            left: summary::fmt_days(b.left_days()),
            left_class: if b.left_days() < 0.0 { "text-bad" } else { "" },
        },
        None => VacationView {
            year,
            used: String::new(),
            total: total.to_string(),
            left: String::new(),
            left_class: "",
        },
    }
}

/// The vacation balance of `user_id` for `year`, loaded.
pub fn load_vacation(
    conn: &Connection,
    org_id: i64,
    user_id: i64,
    year: i16,
) -> rusqlite::Result<VacationView> {
    let (from, to) = year_bounds(year);
    let lines = summary::absence_lines(conn, org_id, user_id, from, to)?;
    let total = org::vacation_days(conn, user_id, year)?;
    let target = org::target_plan(conn, user_id)?;
    Ok(vacation_view(total, &target, year, &lines))
}

fn year_bounds(year: i16) -> (civil::Date, civil::Date) {
    (civil::date(year, 1, 1), civil::date(year, 12, 31))
}

/// One absence in the list.
pub struct AbsenceRow {
    pub href: String,
    pub day: String,
    pub kind: String,
    /// `Full day · 7,50 h` or `3,75 h`.
    pub length: String,
    pub note: String,
    pub holiday: bool,
    /// Why it needs a look; empty when it does not.
    pub review: String,
}

/// Why the absence needs a look, as the pages show it; empty when it does
/// not.
fn review_text(a: &Absence) -> String {
    match (a.status, a.review_reason) {
        (Status::NeedsReview, Some(r)) => crate::review::reason_label(r).to_string(),
        (Status::NeedsReview, None) => i18n::t("entries.needs_review").to_string(),
        (Status::Ok, _) => String::new(),
    }
}

/// The absence as a list row.
pub fn row_of(a: &Absence) -> AbsenceRow {
    AbsenceRow {
        href: format!("/absences/{}", a.id),
        day: i18n::fmt_weekday_day_month_in(i18n::current(), a.day),
        kind: kind_label(a.kind).to_string(),
        length: length_label(a),
        note: a.note.clone(),
        holiday: a.kind == AbsenceKind::Holiday,
        review: review_text(a),
    }
}

fn kind_label(k: AbsenceKind) -> &'static str {
    match k {
        AbsenceKind::Holiday => i18n::t("absences.kind_holiday"),
        AbsenceKind::Sickness => i18n::t("absences.kind_sickness"),
    }
}

fn length_label(a: &Absence) -> String {
    let hours = period::fmt_hours(a.minutes * 60);
    if a.full_day {
        i18n::tf("absences.full_day_hours", &[("hours", &hours)])
    } else {
        i18n::tf("absences.hours", &[("hours", &hours)])
    }
}

/// One kind in the form's picker.
pub struct KindChoice {
    pub value: &'static str,
    pub label: &'static str,
    pub checked: bool,
}

/// The add or edit form (`id` 0: add). The fields hold what was typed.
pub struct AbsenceForm {
    pub id: i64,
    pub day: String,
    /// The last day of a range (add only); empty for one day.
    pub to: String,
    pub kind: AbsenceKind,
    /// The form sent a kind that is not one (shown as an error, never
    /// guessed).
    pub bad_kind: bool,
    pub full_day: bool,
    pub hours: String,
    pub note: String,
    pub error: String,
}

impl AbsenceForm {
    pub fn action(&self) -> String {
        if self.id == 0 {
            "/absences".to_string()
        } else {
            format!("/absences/{}", self.id)
        }
    }

    pub fn delete_action(&self) -> String {
        format!("/absences/{}/delete", self.id)
    }

    pub fn kinds(&self) -> Vec<KindChoice> {
        [AbsenceKind::Holiday, AbsenceKind::Sickness]
            .into_iter()
            .map(|k| KindChoice {
                value: k.as_str(),
                label: kind_label(k),
                checked: k == self.kind,
            })
            .collect()
    }

    fn new(day: civil::Date) -> Self {
        AbsenceForm {
            id: 0,
            day: day.to_string(),
            to: String::new(),
            kind: AbsenceKind::Holiday,
            bad_kind: false,
            full_day: true,
            hours: String::new(),
            note: String::new(),
            error: String::new(),
        }
    }

    fn of(a: &Absence) -> Self {
        AbsenceForm {
            id: a.id,
            day: a.day.to_string(),
            to: String::new(),
            kind: a.kind,
            bad_kind: false,
            full_day: a.full_day,
            hours: if a.full_day {
                String::new()
            } else {
                period::fmt_hours(a.minutes * 60)
            },
            note: a.note.clone(),
            error: String::new(),
        }
    }
}

#[derive(Template)]
#[template(path = "absences.html")]
struct ListPage {
    ctx: PageCtx,
    year: i16,
    prev_href: String,
    next_href: String,
    rows: Vec<AbsenceRow>,
    holiday_total: String,
    sickness_total: String,
    vacation: VacationView,
    form: AbsenceForm,
    has_target: bool,
    /// Not a viewer.
    can_edit: bool,
    /// The person's id when it is not the viewer (a hidden field), else empty.
    user_field: String,
    /// The person's name when it is not the viewer.
    other_name: String,
    picker: Option<Picker>,
    /// The year shown (the picker keeps it).
    year_field: i16,
}

#[derive(Template)]
#[template(path = "absence_edit.html")]
struct EditPage {
    ctx: PageCtx,
    back_href: String,
    form: AbsenceForm,
    has_target: bool,
    /// Why it needs a look; empty when it does not.
    review: String,
    can_edit: bool,
    can_delete: bool,
    /// The person's name when it is not the viewer.
    other_name: String,
}

fn form_value(body: &[u8], key: &str) -> Option<String> {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
}

fn truthy(v: &str) -> bool {
    matches!(v.trim(), "true" | "on" | "1" | "yes")
}

/// What the form says on top of `base`. A field the form leaves out keeps
/// `base`'s value. The full-day switch sends nothing when it is off; the
/// page sends a hidden `false` before it, so the page's own form always says
/// which. A client that leaves `full_day` out gets `base`'s value, which for
/// a new absence is a full day: anything other than this page (a webhook, an
/// import) must not reuse this reader. A `kind` that is not one is an error,
/// not a guess.
fn read_form(body: &[u8], base: AbsenceForm) -> AbsenceForm {
    let field = |key: &str| form_value(body, key).map(|v| v.trim().to_string());
    let kind = field("kind").map(|k| AbsenceKind::parse(&k));
    AbsenceForm {
        day: field("day").unwrap_or(base.day),
        to: field("to").unwrap_or(base.to),
        kind: kind.flatten().unwrap_or(base.kind),
        bad_kind: matches!(kind, Some(None)),
        full_day: field("full_day").map_or(base.full_day, |v| truthy(&v)),
        hours: field("hours").unwrap_or(base.hours),
        note: form_value(body, "note").unwrap_or(base.note),
        error: String::new(),
        ..base
    }
}

/// Hours as typed (`3:45`, `3,75`) in whole minutes, or `None`.
fn parse_minutes(s: &str) -> Option<i64> {
    let secs = crate::entries::pages::parse_duration(s)?;
    (secs % 60 == 0).then_some(secs / 60)
}

fn parse_day(s: &str) -> Option<civil::Date> {
    // The same strict form the entry form uses (`YYYY-MM-DD`).
    period::parse_local(s, "00:00", &jiff::tz::TimeZone::UTC)
        .ok()
        .map(|t| t.to_zoned_datetime(jiff::tz::TimeZone::UTC).date())
}

/// What the person asked for: one day, or a range of full days.
enum Request {
    One(AbsenceInput),
    Range {
        from: civil::Date,
        to: civil::Date,
        kind: AbsenceKind,
        note: String,
    },
}

/// The request the form makes, or the catalog key of what is wrong.
fn request_of(form: &AbsenceForm) -> Result<Request, &'static str> {
    if form.bad_kind {
        return Err("absences.err_kind");
    }
    let day = parse_day(&form.day).ok_or("absences.err_day")?;
    let to = if form.to.is_empty() {
        None
    } else {
        Some(parse_day(&form.to).ok_or("absences.err_to")?)
    };
    if let Some(to) = to.filter(|t| *t != day) {
        if !form.full_day {
            return Err("absences.err_range_full_day");
        }
        return Ok(Request::Range {
            from: day,
            to,
            kind: form.kind,
            note: form.note.clone(),
        });
    }
    let minutes = if form.full_day || form.hours.is_empty() {
        None
    } else {
        Some(parse_minutes(&form.hours).ok_or("absences.err_hours")?)
    };
    Ok(Request::One(AbsenceInput {
        day,
        kind: form.kind,
        minutes,
        full_day: form.full_day,
        note: form.note.clone(),
    }))
}

/// The message of a mistake the person can fix; `None` for the rest. A day
/// that is taken or full is named, so a refused range says which day.
fn error_text(e: &AbsenceError) -> Option<String> {
    let day_text = |key: &'static str, d: &civil::Date| {
        i18n::tf(key, &[("day", &i18n::fmt_date_in(i18n::current(), *d))])
    };
    let key = match e {
        AbsenceError::DayOverfull(d) => return Some(day_text("absences.err_day_overfull", d)),
        AbsenceError::DayTaken(d) => return Some(day_text("absences.err_day_taken", d)),
        AbsenceError::NeedsHours => "absences.err_needs_hours",
        AbsenceError::InvalidMinutes => "absences.err_hours",
        AbsenceError::NotWorkday => "absences.err_not_workday",
        AbsenceError::NoteTooLong => "absences.err_note_long",
        AbsenceError::BadRange => "absences.err_range",
        AbsenceError::NoWorkdays => "absences.err_no_workdays",
        AbsenceError::NotFound | AbsenceError::Forbidden | AbsenceError::Db(_) => return None,
    };
    Some(i18n::t(key).to_string())
}

fn fatal(e: AbsenceError) -> ApiError {
    match e {
        AbsenceError::NotFound | AbsenceError::Forbidden => ApiError::NotFound,
        other => ApiError::internal(other),
    }
}

/// The absence page of `year`, for another person when `user_q` is set
/// (`&user=<id>`).
fn year_href(year: i16, user_q: &str) -> String {
    format!("/absences?year={year}{user_q}")
}

/// `?year=` when it is a sensible year, else `fallback`.
fn year_query(uri: &Uri, fallback: i16) -> i16 {
    form_value(uri.query().unwrap_or("").as_bytes(), "year")
        .and_then(|y| y.trim().parse::<i16>().ok())
        .filter(|y| (1900..=9998).contains(y))
        .unwrap_or(fallback)
}

/// The person whose absences are shown (`user` in the query or the form),
/// with what the page needs to show it.
async fn shown_person(
    core: &Core,
    user: &CurrentUser,
    scope: &OrgScope,
    asked: Option<String>,
) -> ApiResult<access::Shown> {
    let (viewer, scope) = (user.clone(), scope.clone());
    core.with_conn(move |c| access::shown(c, &viewer, &scope, asked.as_deref()))
        .await?
        .ok_or(ApiError::NotFound)
}

/// [`shown_person`] for a form post: in another organisation the person must
/// be named.
async fn shown_person_for_write(
    core: &Core,
    user: &CurrentUser,
    scope: &OrgScope,
    asked: Option<String>,
) -> ApiResult<access::Shown> {
    let (viewer, scope) = (user.clone(), scope.clone());
    core.with_conn(move |c| access::shown_for_write(c, &viewer, &scope, asked.as_deref()))
        .await?
        .ok_or(ApiError::NotFound)
}

async fn render_list(
    core: &Core,
    user: &CurrentUser,
    jar: &SignedCookieJar,
    org: &Org,
    shown: access::Shown,
    year: i16,
    form: AbsenceForm,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<ListPage>)> {
    let uid = shown.user_id;
    let org_id = org.id;
    let form_day = parse_day(&form.day);
    let (absences, target, total) = core
        .with_conn(move |c| {
            org::ensure_member(c, uid)?;
            let (from, to) = year_bounds(year);
            Ok((
                list_range(c, org_id, uid, from, to)?,
                org::target_plan(c, uid)?,
                org::vacation_days(c, uid, year)?,
            ))
        })
        .await?;
    let lines: Vec<AbsenceLine> = absences.iter().map(Absence::line).collect();
    let (from, to) = year_bounds(year);
    let sums = summary::totals(
        &[],
        &lines,
        &TargetPlan::none(),
        from,
        to,
        org.holiday_calendar,
    );
    let (ctx, jar) = PageCtx::build(
        core,
        Some(user),
        jar,
        i18n::t("absences.title"),
        "absences",
        "",
    )
    .await;
    let user_q = shown.query('&');
    Ok((
        jar,
        HtmlTemplate(ListPage {
            ctx,
            year,
            prev_href: year_href(year.saturating_sub(1), &user_q),
            next_href: year_href(year.saturating_add(1), &user_q),
            rows: absences.iter().map(row_of).collect(),
            holiday_total: period::fmt_hours(sums.holiday_s),
            sickness_total: period::fmt_hours(sums.sickness_s),
            vacation: vacation_view(total, &target, year, &lines),
            has_target: form_day.is_some_and(|d| target.day_minutes(d).is_some()),
            form,
            can_edit: user.can_edit(),
            user_field: if shown.is_other() {
                shown.user_id.to_string()
            } else {
                String::new()
            },
            other_name: shown.other_name,
            picker: shown.picker,
            year_field: year,
        }),
    ))
}

async fn list_page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    uri: Uri,
) -> ApiResult<impl IntoResponse> {
    let org = &scope.org;
    let asked = form_value(uri.query().unwrap_or("").as_bytes(), "user");
    let shown = shown_person(&core, &user, &scope, asked).await?;
    let today = period::local_date(puffin.clock.now(), &period::tz_of(org));
    let year = year_query(&uri, today.year());
    let form = AbsenceForm::new(if year == today.year() {
        today
    } else {
        civil::date(year, 1, 1)
    });
    render_list(&core, &user, &jar, org, shown, year, form).await
}

/// After a save: back to the year of `day`, with a message.
fn saved(jar: SignedCookieJar, key: &'static str, day: civil::Date, user_q: &str) -> Response {
    let jar = flash(jar, "success", i18n::t(key));
    (jar, Redirect::to(&year_href(day.year(), user_q))).into_response()
}

async fn create(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    let now = puffin.clock.now();
    let org = &scope.org;
    let shown = shown_person_for_write(&core, &user, &scope, form_value(&body, "user")).await?;
    access::require_write(&user)?;
    let user_q = shown.query('&');
    let today = period::local_date(now, &period::tz_of(org));
    let mut form = read_form(&body, AbsenceForm::new(today));
    let message = match request_of(&form) {
        Err(key) => i18n::t(key).to_string(),
        Ok(request) => {
            let (person, org2, actor) = (shown.user_id, org.clone(), Actor::User(user.id));
            let day = match &request {
                Request::One(input) => input.day,
                Request::Range { from, .. } => *from,
            };
            let added = core
                .with_conn(move |c| {
                    let member = org::ensure_member(c, person)?;
                    Ok(write(c, || {
                        let ids = match request {
                            Request::One(input) => {
                                vec![insert(c, now, actor, &org2, person, &input, &member)?]
                            }
                            Request::Range {
                                from,
                                to,
                                kind,
                                note,
                            } => insert_range(
                                c, now, actor, &org2, person, from, to, kind, &note, &member,
                            )?,
                        };
                        Ok::<_, AbsenceError>(ids)
                    }))
                })
                .await?;
            match added {
                Ok(ids) if ids.len() > 1 => {
                    let jar = flash(
                        jar,
                        "success",
                        i18n::tf("absences.added_days", &[("days", &ids.len().to_string())]),
                    );
                    return Ok((jar, Redirect::to(&year_href(day.year(), &user_q))).into_response());
                }
                Ok(_) => return Ok(saved(jar, "absences.added", day, &user_q)),
                Err(e) => error_text(&e).ok_or_else(|| fatal(e))?,
            }
        }
    };
    form.error = message;
    let year = parse_day(&form.day).map_or(today.year(), |d| d.year());
    let page = render_list(&core, &user, &jar, org, shown, year, form).await?;
    Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
}

/// The absence `id` and whose it is, if the user may do `want` with it;
/// else "not found" (or "forbidden" for a change by a viewer).
async fn load_absence(
    core: &Core,
    user: &CurrentUser,
    scope: &OrgScope,
    id: i64,
    want: Want,
) -> ApiResult<(Absence, Mode)> {
    let (viewer, scope) = (user.clone(), scope.clone());
    core.with_conn(move |c| {
        Ok(match get(c, scope.id(), id)? {
            Some(a) => access::check(c, &viewer, &scope, a.user_id, want).map(|m| (a, m)),
            None => Err(ApiError::NotFound),
        })
    })
    .await?
}

async fn render_edit(
    core: &Core,
    user: &CurrentUser,
    jar: &SignedCookieJar,
    absence: &Absence,
    mode: Mode,
    form: AbsenceForm,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<EditPage>)> {
    let subject = absence.user_id;
    let (target, other_name) = core
        .with_conn(move |c| {
            let name = match mode {
                Mode::Own => String::new(),
                Mode::Other => org::member(c, subject)?
                    .map(|m| m.display_name)
                    .unwrap_or_default(),
            };
            Ok((org::target_plan(c, subject)?, name))
        })
        .await?;
    let day = parse_day(&form.day).unwrap_or(absence.day);
    let (ctx, jar) = PageCtx::build(
        core,
        Some(user),
        jar,
        i18n::t("absences.edit_title"),
        "absences",
        "",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(EditPage {
            ctx,
            back_href: year_href(absence.day.year(), &access::user_query(subject, mode, '&')),
            form,
            has_target: target.day_minutes(day).is_some(),
            review: review_text(absence),
            can_edit: user.can_edit(),
            // Only the person deletes their absence; another changes it, and
            // the person approves the change.
            can_delete: user.can_edit() && mode == Mode::Own,
            other_name,
        }),
    ))
}

async fn edit_page(
    State(core): State<Core>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    let (absence, mode) = load_absence(&core, &user, &scope, id, Want::View).await?;
    let form = AbsenceForm::of(&absence);
    render_edit(&core, &user, &jar, &absence, mode, form).await
}

async fn save(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    let now = puffin.clock.now();
    let org = &scope.org;
    let (absence, mode) = load_absence(&core, &user, &scope, id, Want::Edit).await?;
    let mut form = read_form(&body, AbsenceForm::of(&absence));
    // One absence is one day: the edit form has no range.
    form.to = String::new();
    let message = match request_of(&form) {
        Err(key) => i18n::t(key).to_string(),
        Ok(Request::Range { .. }) => i18n::t("absences.err_range").to_string(),
        Ok(Request::One(input)) => {
            let (actor, subject, org2) = (Actor::User(user.id), absence.user_id, org.clone());
            let day = input.day;
            let result = core
                .with_conn(move |c| {
                    let member = org::ensure_member(c, subject)?;
                    Ok(update(c, now, actor, &org2, id, &input, &member))
                })
                .await?;
            match result {
                Ok(()) => {
                    let user_q = access::user_query(subject, mode, '&');
                    return Ok(saved(jar, "absences.saved", day, &user_q));
                }
                Err(e) => error_text(&e).ok_or_else(|| fatal(e))?,
            }
        }
    };
    form.error = message;
    let page = render_edit(&core, &user, &jar, &absence, mode, form).await?;
    Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
}

async fn delete_absence(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let now = puffin.clock.now();
    let org = &scope.org;
    let (absence, mode) = load_absence(&core, &user, &scope, id, Want::Edit).await?;
    // A deletion leaves nothing to approve: only the person deletes.
    if mode == Mode::Other {
        return Err(ApiError::Forbidden);
    }
    let actor = Actor::User(user.id);
    let org_id = org.id;
    core.with_conn(move |c| Ok(delete(c, now, actor, org_id, id)))
        .await?
        .map_err(fatal)?;
    Ok(saved(jar, "absences.deleted", absence.day, ""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hours_are_whole_minutes() {
        assert_eq!(parse_minutes("3,75"), Some(225));
        assert_eq!(parse_minutes("3:45"), Some(225));
        assert_eq!(parse_minutes("7.5"), Some(450));
        assert_eq!(parse_minutes("8"), Some(480));
        // 0,01 h is 36 seconds: not whole minutes.
        assert_eq!(parse_minutes("1,01"), None);
        assert_eq!(parse_minutes("x"), None);
    }

    #[test]
    fn a_range_must_be_full_days() {
        let mut form = AbsenceForm::new(civil::date(2026, 12, 7));
        form.to = "2026-12-11".into();
        assert!(matches!(
            request_of(&form),
            Ok(Request::Range { from, to, .. })
                if from == civil::date(2026, 12, 7) && to == civil::date(2026, 12, 11)
        ));
        form.full_day = false;
        form.hours = "2".into();
        assert!(matches!(
            request_of(&form),
            Err("absences.err_range_full_day")
        ));
        // The same day twice is one day.
        form.to = "2026-12-07".into();
        assert!(matches!(request_of(&form), Ok(Request::One(_))));
        form.day = "07.12.2026".into();
        assert!(matches!(request_of(&form), Err("absences.err_day")));
    }
}
