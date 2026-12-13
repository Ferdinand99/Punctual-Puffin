//! Time entries: the model (add, change, delete, list, the running entry),
//! the timer, breaks and the pages.
//!
//! Every function here takes the organisation, and every lookup by id goes
//! through it, so an id from a request can never reach another
//! organisation's data. Who may see whose entries is decided by the pages
//! (`crate::access`), not here. Every change is written to the audit log at
//! the time the caller gives, which is the app clock.
//!
//! Times are whole seconds (`end_at > start_at` is a check in the schema), so
//! every time is rounded down to the second first. A manual entry whose end is
//! not after its start is refused with [`EntryError::EndBeforeStart`]; a
//! running entry stopped in the same second as it started is dropped instead
//! (see [`timer`]).

pub mod breaks;
pub mod pages;
pub mod timer;

use std::collections::HashMap;

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};

use crate::audit::{Actor, Subject, record_at};
use crate::db::{ReviewReason, Source, Status, parse_ts_at, ts, write};
use crate::org;
use crate::period::{self, BreakError, BreakSpan};
use crate::projects::{self, Project};

pub use breaks::Break;

/// The longest entry: 24 hours.
pub const MAX_ENTRY_SECONDS: i64 = 24 * 3600;

/// The longest description, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 2000;

/// A time entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: i64,
    pub org_id: i64,
    pub user_id: i64,
    pub project_id: Option<i64>,
    pub task_id: Option<i64>,
    pub description: String,
    pub start: Timestamp,
    /// `None` while the entry runs.
    pub end: Option<Timestamp>,
    pub source: Source,
    pub status: Status,
    pub review_reason: Option<ReviewReason>,
    pub zone_id: Option<i64>,
    /// A person has taken the entry over: automation never changes it.
    pub locked: bool,
    pub updated_by: Option<i64>,
}

impl Entry {
    /// Whether the entry came from automation (a zone, a workout, an import).
    pub fn is_automatic(&self) -> bool {
        is_automatic(self.source)
    }
}

/// Whether entries from `source` are made by automation.
pub fn is_automatic(source: Source) -> bool {
    matches!(source, Source::Zone | Source::Workout | Source::Import)
}

/// What a person can set on an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryInput {
    pub project_id: Option<i64>,
    pub description: String,
    pub start: Timestamp,
    /// `None`: the entry runs.
    pub end: Option<Timestamp>,
    pub tag_ids: Vec<i64>,
}

/// Why an entry (or one of its breaks) could not be saved.
#[derive(Debug)]
pub enum EntryError {
    NotFound,
    /// Not used yet: the pages answer "not found" for other people's entries.
    Forbidden,
    /// The end is not after the start (also: the same second).
    EndBeforeStart,
    /// Longer than 24 hours.
    TooLong,
    /// The person already has a running entry.
    AlreadyRunning,
    /// The breaks do not fit the entry.
    Break(BreakError),
    /// Not one of the organisation's projects, or an archived one.
    UnknownProject,
    /// Not one of the organisation's tags.
    UnknownTag,
    DescriptionTooLong,
    /// A running entry cannot start after now.
    StartInFuture,
    /// A break can only be started or ended on a running entry.
    NotRunning,
    /// An automatic entry that started this very second cannot be stopped
    /// yet (it would have no length, and only timer entries are dropped).
    JustStarted,
    /// A person's entry can end at the latest at the end of today.
    EndInFuture,
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for EntryError {
    fn from(e: rusqlite::Error) -> Self {
        // The schema's unique indexes are the last line of defence against
        // two writers at once; they mean the same as the checks before them.
        if let rusqlite::Error::SqliteFailure(f, Some(msg)) = &e
            && f.code == rusqlite::ErrorCode::ConstraintViolation
        {
            if msg.contains("time_entries.user_id") {
                return EntryError::AlreadyRunning;
            }
            if msg.contains("breaks.entry_id") {
                return EntryError::Break(BreakError::Overlap);
            }
        }
        EntryError::Db(e)
    }
}

impl From<BreakError> for EntryError {
    fn from(e: BreakError) -> Self {
        EntryError::Break(e)
    }
}

impl std::fmt::Display for EntryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EntryError::NotFound => f.write_str("there is no such entry"),
            EntryError::Forbidden => f.write_str("not allowed"),
            EntryError::EndBeforeStart => f.write_str("the end is not after the start"),
            EntryError::TooLong => f.write_str("an entry can be at most 24 hours"),
            EntryError::AlreadyRunning => f.write_str("another entry is running"),
            EntryError::Break(e) => write!(f, "{e}"),
            EntryError::UnknownProject => f.write_str("there is no such project"),
            EntryError::UnknownTag => f.write_str("there is no such tag"),
            EntryError::DescriptionTooLong => write!(
                f,
                "the description is over {MAX_DESCRIPTION_CHARS} characters"
            ),
            EntryError::StartInFuture => f.write_str("a running entry cannot start after now"),
            EntryError::NotRunning => f.write_str("the entry is not running"),
            EntryError::JustStarted => f.write_str("the entry started this second"),
            EntryError::EndInFuture => f.write_str("the entry ends after today"),
            EntryError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for EntryError {}

/// `t` rounded down to the whole second, the precision that is stored.
pub fn whole_second(t: Timestamp) -> Timestamp {
    let floor = t.as_second() - i64::from(t.subsec_nanosecond() < 0);
    Timestamp::from_second(floor).unwrap_or(t)
}

const SELECT: &str = "SELECT id, org_id, user_id, project_id, task_id, description, start_at,
        end_at, source, status, review_reason, zone_id, locked, updated_by
   FROM time_entries";

fn text_col<T>(r: &Row<'_>, i: usize, parse: fn(&str) -> Option<T>) -> rusqlite::Result<T> {
    let s: String = r.get(i)?;
    parse(&s).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            i,
            rusqlite::types::Type::Text,
            format!("unexpected value {s:?}").into(),
        )
    })
}

pub(crate) fn ts_col(r: &Row<'_>, i: usize) -> rusqlite::Result<Timestamp> {
    parse_ts_at(&r.get::<_, String>(i)?, i)
}

pub(crate) fn opt_ts_col(r: &Row<'_>, i: usize) -> rusqlite::Result<Option<Timestamp>> {
    r.get::<_, Option<String>>(i)?
        .map(|s| parse_ts_at(&s, i))
        .transpose()
}

fn entry_row(r: &Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: r.get(0)?,
        org_id: r.get(1)?,
        user_id: r.get(2)?,
        project_id: r.get(3)?,
        task_id: r.get(4)?,
        description: r.get(5)?,
        start: ts_col(r, 6)?,
        end: opt_ts_col(r, 7)?,
        source: text_col(r, 8, Source::parse)?,
        status: text_col(r, 9, Status::parse)?,
        review_reason: match r.get::<_, Option<String>>(10)? {
            Some(_) => Some(text_col(r, 10, ReviewReason::parse)?),
            None => None,
        },
        zone_id: r.get(11)?,
        locked: r.get(12)?,
        updated_by: r.get(13)?,
    })
}

/// The entry with `id` in the organisation `org_id`, if there is one.
pub fn get(conn: &Connection, org_id: i64, id: i64) -> rusqlite::Result<Option<Entry>> {
    conn.query_row(
        &format!("{SELECT} WHERE id = ?1 AND org_id = ?2"),
        params![id, org_id],
        entry_row,
    )
    .optional()
}

/// The person's running entry, if there is one (at most one: the schema
/// allows no more).
pub fn running(conn: &Connection, org_id: i64, user_id: i64) -> rusqlite::Result<Option<Entry>> {
    conn.query_row(
        &format!("{SELECT} WHERE user_id = ?1 AND org_id = ?2 AND end_at IS NULL"),
        params![user_id, org_id],
        entry_row,
    )
    .optional()
}

/// The ids of the entry's tags, smallest first.
pub fn tag_ids(conn: &Connection, entry_id: i64) -> rusqlite::Result<Vec<i64>> {
    let mut stmt =
        conn.prepare("SELECT tag_id FROM entry_tags WHERE entry_id = ?1 ORDER BY tag_id")?;
    stmt.query_map([entry_id], |r| r.get(0))?.collect()
}

fn set_tags(conn: &Connection, entry_id: i64, tags: &[i64]) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM entry_tags WHERE entry_id = ?1", [entry_id])?;
    for tag in tags {
        conn.execute(
            "INSERT INTO entry_tags (entry_id, tag_id) VALUES (?1, ?2)",
            params![entry_id, tag],
        )?;
    }
    Ok(())
}

/// The breaks as spans for `period::net_seconds`, with an open break running
/// until `until`. An open break that has not lasted a second yet counts as
/// nothing.
fn spans(breaks: &[Break], until: Timestamp) -> Vec<BreakSpan> {
    breaks
        .iter()
        .filter_map(|b| match (b.minutes, b.start, b.end) {
            (Some(m), _, _) => Some(BreakSpan::Minutes(m)),
            (None, Some(s), Some(e)) => Some(BreakSpan::Range(s, e)),
            (None, Some(s), None) if until > s => Some(BreakSpan::Range(s, until)),
            _ => None,
        })
        .collect()
}

/// The net seconds of an entry from `start` to `until` with `breaks`, or why
/// the breaks do not fit. An open break must lie inside the entry so far.
/// An entry with no length yet has nothing to check unless it has breaks.
pub(crate) fn check_breaks(
    start: Timestamp,
    until: Timestamp,
    breaks: &[Break],
) -> Result<i64, EntryError> {
    let open_outside = breaks
        .iter()
        .any(|b| b.end.is_none() && b.start.is_some_and(|s| s < start || s > until));
    if open_outside {
        return Err(EntryError::Break(BreakError::Outside));
    }
    let spans = spans(breaks, until);
    if until <= start {
        return if spans.is_empty() {
            Ok(0)
        } else {
            Err(EntryError::Break(BreakError::ExceedsEntry))
        };
    }
    Ok(period::net_seconds(start, until, &spans)?)
}

/// The end of the local day `now` is in, in the organisation's zone.
fn end_of_today(conn: &Connection, now: Timestamp) -> rusqlite::Result<Timestamp> {
    let tz = period::tz_from_name(&crate::org::timezone(conn)?);
    Ok(period::day_bounds(period::local_date(now, &tz), &tz).1)
}

/// The input as it will be stored: times in whole seconds, the description
/// trimmed, and every field checked. The project must be the organisation's
/// and not archived, except the one the entry already has (`current.0`),
/// which stays allowed. An end a person types may be at the latest at the end
/// of today (a typo in the year must not add hours to a future week); an end
/// the entry already has (`current.1`) is not checked again, so an automatic
/// or imported entry stays editable, and automation is not held to it.
fn checked(
    conn: &Connection,
    org_id: i64,
    input: &EntryInput,
    current: (Option<i64>, Option<Timestamp>),
    now: Timestamp,
    by_person: bool,
) -> Result<EntryInput, EntryError> {
    let (current_project, current_end) = current;
    let description = input.description.trim().to_string();
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(EntryError::DescriptionTooLong);
    }
    let start = whole_second(input.start);
    let end = input.end.map(whole_second);
    match end {
        Some(end) if end <= start => return Err(EntryError::EndBeforeStart),
        Some(end) if end.as_second() - start.as_second() > MAX_ENTRY_SECONDS => {
            return Err(EntryError::TooLong);
        }
        None if start > now => return Err(EntryError::StartInFuture),
        _ => {}
    }
    if by_person
        && let Some(end) = end
        && Some(end) != current_end
        && end > end_of_today(conn, now)?
    {
        return Err(EntryError::EndInFuture);
    }
    if let Some(project) = input.project_id {
        let known: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM projects
                             WHERE id = ?1 AND org_id = ?2 AND (archived = 0 OR id IS ?3))",
            params![project, org_id, current_project],
            |r| r.get(0),
        )?;
        if !known {
            return Err(EntryError::UnknownProject);
        }
    }
    let mut tag_ids = input.tag_ids.clone();
    tag_ids.sort_unstable();
    tag_ids.dedup();
    for tag in &tag_ids {
        let known: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM tags WHERE id = ?1 AND org_id = ?2)",
            params![tag, org_id],
            |r| r.get(0),
        )?;
        if !known {
            return Err(EntryError::UnknownTag);
        }
    }
    Ok(EntryInput {
        project_id: input.project_id,
        description,
        start,
        end,
        tag_ids,
    })
}

/// The entry as JSON for the audit log.
pub(crate) fn snapshot(e: &Entry, tags: &[i64]) -> Value {
    json!({
        "user_id": e.user_id,
        "project_id": e.project_id,
        "description": e.description,
        "start": ts(e.start),
        "end": e.end.map(ts),
        "source": e.source.as_str(),
        "status": e.status.as_str(),
        "review_reason": e.review_reason.map(|r| r.as_str()),
        "locked": e.locked,
        "tag_ids": tags,
    })
}

/// Writes the audit row for a change of entry `e`.
pub(crate) fn audit(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    e: &Entry,
    action: &str,
    before: Option<&Value>,
    after: Option<&Value>,
) -> rusqlite::Result<i64> {
    record_at(
        conn,
        e.org_id,
        now,
        actor,
        Some(e.user_id),
        Subject::Entry(e.id),
        action,
        before,
        after,
    )
}

/// Adds an entry for `user_id` and returns its id. `now` is the app clock's
/// time (it stamps the entry and the audit row). An entry without an end
/// runs; a person has at most one running entry.
pub fn insert(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    user_id: i64,
    input: &EntryInput,
    source: Source,
) -> Result<i64, EntryError> {
    let now = whole_second(now);
    write(conn, || {
        // An entry belongs to the organisation of its person.
        if !org::is_member_of(conn, user_id, org_id)? {
            return Err(EntryError::NotFound);
        }
        let input = checked(
            conn,
            org_id,
            input,
            (None, None),
            now,
            actor.user_id().is_some(),
        )?;
        if input.end.is_none() && running(conn, org_id, user_id)?.is_some() {
            return Err(EntryError::AlreadyRunning);
        }
        conn.execute(
            "INSERT INTO time_entries
                 (org_id, user_id, project_id, description, start_at, end_at, source,
                  created_by, updated_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9, ?9)",
            params![
                org_id,
                user_id,
                input.project_id,
                input.description,
                ts(input.start),
                input.end.map(ts),
                source.as_str(),
                actor.user_id(),
                ts(now),
            ],
        )?;
        let id = conn.last_insert_rowid();
        set_tags(conn, id, &input.tag_ids)?;
        let created = get(conn, org_id, id)?.ok_or(EntryError::NotFound)?;
        audit(
            conn,
            now,
            actor,
            &created,
            "create",
            None,
            Some(&snapshot(&created, &input.tag_ids)),
        )?;
        // Made by someone else: the person approves it.
        crate::review::created_by_other(conn, now, actor, org_id, Subject::Entry(id))?;
        Ok(id)
    })
}

/// Changes an entry's project, description, times and tags. A person who
/// sets the end of an automatic entry (zone, workout, import), or moves the
/// start or end of a closed one, takes it over: it is locked, so automation
/// never changes its times again. The breaks must still fit.
/// Saving what is already there changes nothing and writes no audit row.
/// A change by someone other than the person is marked for them to approve
/// (`edited_by_other`, see `crate::review`).
pub fn update(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    id: i64,
    input: &EntryInput,
) -> Result<(), EntryError> {
    let now = whole_second(now);
    crate::review::by_other(conn, now, actor, org_id, Subject::Entry(id), || {
        let before = get(conn, org_id, id)?.ok_or(EntryError::NotFound)?;
        let tags_before = tag_ids(conn, id)?;
        let input = checked(
            conn,
            org_id,
            input,
            (before.project_id, before.end),
            now,
            actor.user_id().is_some(),
        )?;
        let unchanged = before.project_id == input.project_id
            && before.description == input.description
            && before.start == input.start
            && before.end == input.end
            && tags_before == input.tag_ids;
        if unchanged {
            return Ok(());
        }
        if input.end.is_none()
            && before.end.is_some()
            && running(conn, org_id, before.user_id)?.is_some()
        {
            return Err(EntryError::AlreadyRunning);
        }
        // A running entry that gets its end: its open break ends there too,
        // or now when the end is later today (a break never runs into the
        // future), and goes when it starts at or after that.
        if let (None, Some(end)) = (before.end, input.end) {
            breaks::end_open_break(conn, now, actor, &before, end.min(now))?;
        }
        check_breaks(
            input.start,
            input.end.unwrap_or(now),
            &breaks::breaks_for(conn, org_id, id)?,
        )?;
        // A person who sets an automatic entry's end, or moves the start or
        // end of a closed one, takes it over. A new start of a running entry
        // leaves its end to automation, and so do a new description, project
        // or tags.
        let takes_over =
            before.end != input.end || (before.end.is_some() && before.start != input.start);
        let locked =
            before.locked || (actor.user_id().is_some() && before.is_automatic() && takes_over);
        conn.execute(
            "UPDATE time_entries
                SET project_id = ?2, description = ?3, start_at = ?4, end_at = ?5,
                    locked = ?6, updated_by = ?7, updated_at = ?8
              WHERE id = ?1",
            params![
                id,
                input.project_id,
                input.description,
                ts(input.start),
                input.end.map(ts),
                locked,
                actor.user_id(),
                ts(now),
            ],
        )?;
        set_tags(conn, id, &input.tag_ids)?;
        let after = get(conn, org_id, id)?.ok_or(EntryError::NotFound)?;
        audit(
            conn,
            now,
            actor,
            &after,
            "update",
            Some(&snapshot(&before, &tags_before)),
            Some(&snapshot(&after, &input.tag_ids)),
        )?;
        Ok(())
    })
}

/// Deletes an entry with its breaks and tags. A workout's entry is deleted
/// through the schema's trigger, which marks the workout dismissed so it is
/// never made again; a zone entry leaves a tombstone for its stay
/// (`zone_tombstones`), so the zone never makes it again either.
pub fn delete(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    id: i64,
) -> Result<(), EntryError> {
    let now = whole_second(now);
    write(conn, || {
        let before = get(conn, org_id, id)?.ok_or(EntryError::NotFound)?;
        let tags = tag_ids(conn, id)?;
        let mut snap = snapshot(&before, &tags);
        snap["breaks"] = breaks::snapshot_all(&breaks::breaks_for(conn, org_id, id)?);
        // The hours of a zone entry are never made into an entry again: the
        // tombstone covers the entry's start to its end (no end for a
        // running one: the rest of its stay). Each delete keeps its own
        // tombstone, so a later delete never widens an earlier one.
        conn.execute(
            "INSERT INTO zone_tombstones
                 (zone_id, user_id, zone_start_at, from_at, zone_end_at, created_at)
             SELECT zone_id, user_id, zone_start_at, start_at, end_at, ?3
               FROM time_entries
              WHERE id = ?1 AND org_id = ?2
                AND zone_id IS NOT NULL AND zone_start_at IS NOT NULL",
            params![id, org_id, ts(now)],
        )?;
        conn.execute(
            "DELETE FROM time_entries WHERE id = ?1 AND org_id = ?2",
            params![id, org_id],
        )?;
        audit(conn, now, actor, &before, "delete", Some(&snap), None)?;
        Ok(())
    })
}

/// An entry with what the pages show next to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryView {
    pub entry: Entry,
    pub breaks: Vec<Break>,
    /// Length minus breaks; a running entry counts until `now`.
    pub net_s: i64,
    pub project: Option<Project>,
}

/// The net seconds of `entry` with `breaks`: a running entry counts until
/// `now`. Stored breaks that do not fit (which the checks prevent) are
/// ignored rather than hiding the entry's time.
pub fn net_of(entry: &Entry, breaks: &[Break], now: Timestamp) -> i64 {
    let until = entry.end.unwrap_or(whole_second(now));
    if until <= entry.start {
        return 0;
    }
    check_breaks(entry.start, until, breaks)
        .unwrap_or_else(|_| until.as_second() - entry.start.as_second())
}

/// The person's entries that start in `[from, to)`, oldest first, with their
/// breaks, net time and project. `now` is where a running entry's time ends.
pub fn list_range(
    conn: &Connection,
    org_id: i64,
    user_id: i64,
    from: Timestamp,
    to: Timestamp,
    now: Timestamp,
) -> rusqlite::Result<Vec<EntryView>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE user_id = ?1 AND org_id = ?2 AND start_at >= ?3 AND start_at < ?4
          ORDER BY start_at, id"
    ))?;
    let entries = stmt
        .query_map(params![user_id, org_id, ts(from), ts(to)], entry_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut projects: HashMap<i64, Option<Project>> = HashMap::new();
    let mut views = Vec::with_capacity(entries.len());
    for entry in entries {
        let breaks = breaks::breaks_for(conn, org_id, entry.id)?;
        let project = match entry.project_id {
            Some(pid) => match projects.get(&pid) {
                Some(p) => p.clone(),
                None => {
                    let p = projects::get(conn, org_id, pid)?;
                    projects.insert(pid, p.clone());
                    p
                }
            },
            None => None,
        };
        views.push(EntryView {
            net_s: net_of(&entry, &breaks, now),
            entry,
            breaks,
            project,
        });
    }
    Ok(views)
}
