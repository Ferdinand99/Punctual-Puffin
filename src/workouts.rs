//! Workouts: sessions that arrive from Garmin (through Home Assistant), the
//! Health app or another program, made into time entries.
//!
//! A workout is stored with five things only: its id at the source, its
//! start, its length, its type and its name. Coordinates, heart rate and
//! everything else a source may send are never read.
//!
//! The same workout comes again and again (Home Assistant sends Garmin's
//! whole list of recent workouts at every change), so intake is idempotent:
//! each workout has a dedupe key ([`dedupe_key`]) and is made into an entry
//! once. Later copies change the entry only while no person has taken it
//! over; an entry the person changed is marked for a look instead, and one
//! the person deleted is never made again (the schema's trigger marks the
//! workout dismissed). A workout that drops out of a later list is kept.

pub mod ha;
pub mod pages;
pub mod types;

use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OptionalExtension, params};
use vole_kit::db::settings;
use vole_kit::i18n::Lang;

use crate::audit::Actor;
use crate::db::{ReviewReason, Source, Status, parse_ts_at, ts, whole_seconds, write};
use crate::entries::{self, Entry, EntryError, EntryInput};
use crate::org::{self, Member};

/// The oldest start taken: 31 days before now.
pub const MAX_AGE: SignedDuration = SignedDuration::from_hours(31 * 24);
/// The latest start, and the latest end, taken: 5 minutes after now
/// (clocks drift).
pub const MAX_AHEAD: SignedDuration = SignedDuration::from_mins(5);
/// The shortest workout, in seconds.
pub const MIN_DURATION_S: i64 = 60;
/// The longest workout, in seconds.
pub const MAX_DURATION_S: i64 = 86_400;
/// The longest type, in characters.
pub const MAX_TYPE_CHARS: usize = 60;
/// The longest name, in characters.
pub const MAX_NAME_CHARS: usize = 200;
/// The longest id at the source, in characters.
pub const MAX_EXTERNAL_ID_CHARS: usize = 100;

/// Where a workout came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Garmin,
    Health,
    Other,
}

impl Origin {
    /// The text in requests and in `workouts.origin`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Origin::Garmin => "garmin",
            Origin::Health => "health",
            Origin::Other => "other",
        }
    }

    /// The origin written as `s`, or `None` for anything else.
    pub fn parse(s: &str) -> Option<Origin> {
        match s {
            "garmin" => Some(Origin::Garmin),
            "health" => Some(Origin::Health),
            "other" => Some(Origin::Other),
            _ => None,
        }
    }
}

/// One workout as it arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkoutIn {
    /// The workout's id at the source (Garmin's `activityId`), if it has one.
    pub external_id: Option<String>,
    pub start: Timestamp,
    pub duration_s: i64,
    /// The source's type (`running`); [`types::type_label`] names it.
    pub activity_type: String,
    /// The workout's own name; may be empty.
    pub name: String,
}

/// What intake did with one workout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntakeStatus {
    /// A new entry was made.
    Created,
    /// The workout's start or length changed, and so did its entry.
    Updated,
    /// Seen before, nothing changed.
    Unchanged,
    /// The workout changed, but the person has changed its entry: the entry
    /// is kept and marked `workout_changed`.
    KeptEdited,
    /// The person deleted the entry: it is not made again.
    Dismissed,
    /// A new entry was made and marked `possible_duplicate`: it overlaps
    /// another workout entry by more than half of the shorter one.
    PossibleDuplicate,
    /// Started more than 31 days ago.
    TooOld,
    /// Starts or ends more than 5 minutes from now.
    InFuture,
    /// A length, type, name or id out of bounds.
    Invalid,
}

impl IntakeStatus {
    /// The text in the webhook's answer.
    pub fn as_str(&self) -> &'static str {
        match self {
            IntakeStatus::Created => "created",
            IntakeStatus::Updated => "updated",
            IntakeStatus::Unchanged => "unchanged",
            IntakeStatus::KeptEdited => "kept_edited",
            IntakeStatus::Dismissed => "dismissed",
            IntakeStatus::PossibleDuplicate => "possible_duplicate",
            IntakeStatus::TooOld => "too_old",
            IntakeStatus::InFuture => "in_future",
            IntakeStatus::Invalid => "invalid",
        }
    }
}

/// Why a workout could not be taken in.
#[derive(Debug)]
pub enum IntakeError {
    /// The person has no project for workouts (or it is archived or gone),
    /// so a new workout has nowhere to go.
    NoWorkoutProject,
    /// The entry could not be saved.
    Entry(EntryError),
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for IntakeError {
    fn from(e: rusqlite::Error) -> Self {
        IntakeError::Db(e)
    }
}

impl From<EntryError> for IntakeError {
    fn from(e: EntryError) -> Self {
        match e {
            EntryError::UnknownProject => IntakeError::NoWorkoutProject,
            EntryError::Db(e) => IntakeError::Db(e),
            other => IntakeError::Entry(other),
        }
    }
}

impl std::fmt::Display for IntakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IntakeError::NoWorkoutProject => f.write_str("the person has no workout project"),
            IntakeError::Entry(e) => write!(f, "the entry could not be saved: {e}"),
            IntakeError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for IntakeError {}

/// The key that makes a workout the same workout when it comes again:
/// `x:<origin>:<id>` when it has an id at the source, else
/// `s:<start in UTC, rounded down to the minute>|<type in lowercase>`.
pub fn dedupe_key(origin: Origin, w: &WorkoutIn) -> String {
    match w
        .external_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(id) => format!("x:{}:{id}", origin.as_str()),
        None => {
            let minute = w.start.as_second().div_euclid(60) * 60;
            let minute = Timestamp::from_second(minute).unwrap_or(w.start);
            format!("s:{}|{}", ts(minute), w.activity_type.trim().to_lowercase())
        }
    }
}

/// Why `w` is not taken in at `now`, if it is not.
fn refusal(w: &WorkoutIn, now: Timestamp) -> Option<IntakeStatus> {
    let chars = |s: &str| s.trim().chars().count();
    if !(MIN_DURATION_S..=MAX_DURATION_S).contains(&w.duration_s)
        || !(1..=MAX_TYPE_CHARS).contains(&chars(&w.activity_type))
        || chars(&w.name) > MAX_NAME_CHARS
        || w.external_id
            .as_deref()
            .is_some_and(|id| chars(id) > MAX_EXTERNAL_ID_CHARS)
    {
        return Some(IntakeStatus::Invalid);
    }
    if now
        .checked_sub(MAX_AGE)
        .is_ok_and(|oldest| w.start < oldest)
    {
        return Some(IntakeStatus::TooOld);
    }
    // A workout comes in finished: neither its start nor its end may be
    // later than now (give or take the clocks' drift). Otherwise it would
    // count before the hours exist and cut a zone stay for its whole length.
    let end = w.start.checked_add(SignedDuration::from_secs(w.duration_s));
    if now
        .checked_add(MAX_AHEAD)
        .is_ok_and(|latest| w.start > latest || end.is_ok_and(|end| end > latest))
    {
        return Some(IntakeStatus::InFuture);
    }
    None
}

/// The language a person's workout entries are named in: their own, else
/// the site's, else English. Intake runs outside a page, so the request has
/// none.
fn language_of(conn: &Connection, user_id: i64) -> rusqlite::Result<Lang> {
    let own: Option<String> = conn
        .query_row(
            "SELECT language FROM users WHERE id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let code = match own.filter(|c| !c.trim().is_empty()) {
        Some(code) => Some(code),
        None => settings::get(conn, settings::LANGUAGE)?,
    };
    Ok(code
        .as_deref()
        .and_then(Lang::from_code)
        .unwrap_or_default())
}

/// A workout as stored.
struct Stored {
    id: i64,
    start: Timestamp,
    duration_s: i64,
    activity_type: String,
    name: String,
    entry_id: Option<i64>,
    dismissed: bool,
}

fn stored(conn: &Connection, user_id: i64, key: &str) -> rusqlite::Result<Option<Stored>> {
    conn.query_row(
        "SELECT id, start_at, duration_s, activity_type, name, entry_id, dismissed
           FROM workouts WHERE user_id = ?1 AND dedupe_key = ?2",
        params![user_id, key],
        |r| {
            Ok(Stored {
                id: r.get(0)?,
                start: parse_ts_at(&r.get::<_, String>(1)?, 1)?,
                duration_s: r.get(2)?,
                activity_type: r.get(3)?,
                name: r.get(4)?,
                entry_id: r.get(5)?,
                dismissed: r.get(6)?,
            })
        },
    )
    .optional()
}

/// The project a new workout of `member` goes to: their workout project,
/// when it is one of the organisation's and not archived.
pub fn project_for(conn: &Connection, member: &Member) -> rusqlite::Result<Option<i64>> {
    let Some(project) = member.workout_project_id else {
        return Ok(None);
    };
    let usable: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM projects WHERE id = ?1 AND org_id = ?2 AND archived = 0)",
        params![project, member.org_id],
        |r| r.get(0),
    )?;
    Ok(usable.then_some(project))
}

/// Whether a workout from `start` to `end` overlaps one of the person's
/// other workout entries (a workout's entry, or any entry on the workout
/// project) by more than half of the shorter of the two.
fn overlaps_a_workout(
    conn: &Connection,
    member: &Member,
    project_id: i64,
    start: Timestamp,
    end: Timestamp,
) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare(
        "SELECT start_at, end_at FROM time_entries
          WHERE org_id = ?1 AND user_id = ?2 AND end_at IS NOT NULL
            AND start_at < ?4 AND end_at > ?3
            AND (source = 'workout' OR project_id = ?5)",
    )?;
    let others = stmt
        .query_map(
            params![
                member.org_id,
                member.user_id,
                ts(start),
                ts(end),
                project_id
            ],
            |r| {
                Ok((
                    parse_ts_at(&r.get::<_, String>(0)?, 0)?,
                    parse_ts_at(&r.get::<_, String>(1)?, 1)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let length = end.as_second() - start.as_second();
    Ok(others.into_iter().any(|(s, e)| {
        let overlap = e.min(end).as_second() - s.max(start).as_second();
        let shorter = length.min(e.as_second() - s.as_second());
        overlap * 2 > shorter
    }))
}

/// Marks `e` for review with `reason` unless it already needs a look (it
/// then keeps its first reason).
fn flag(
    conn: &Connection,
    now: Timestamp,
    e: &Entry,
    reason: ReviewReason,
) -> rusqlite::Result<()> {
    if e.status == Status::NeedsReview {
        return Ok(());
    }
    let tags = entries::tag_ids(conn, e.id)?;
    conn.execute(
        "UPDATE time_entries
            SET status = 'needs_review', review_reason = ?2, updated_by = NULL, updated_at = ?3
          WHERE id = ?1",
        params![e.id, reason.as_str(), ts(now)],
    )?;
    let after = Entry {
        status: Status::NeedsReview,
        review_reason: Some(reason),
        updated_by: None,
        ..e.clone()
    };
    entries::audit(
        conn,
        now,
        Actor::System,
        &after,
        "flag",
        Some(&entries::snapshot(e, &tags)),
        Some(&entries::snapshot(&after, &tags)),
    )?;
    Ok(())
}

/// The end of a workout that starts at `start` and lasts `duration_s`.
fn end_of(start: Timestamp, duration_s: i64) -> Timestamp {
    start
        .checked_add(SignedDuration::from_secs(duration_s))
        .unwrap_or(start)
}

/// Takes in workout `w` of `user_id` (whose member row is `member`) from
/// `origin` at `now`, as one write, and says what it did, with the id of the
/// workout's entry when it has one.
///
/// - A new workout becomes an entry on the person's workout project
///   (`source = workout`), described as "<type> – <name>" in the person's
///   language. It is marked `possible_duplicate` when it overlaps another
///   workout entry by more than half of the shorter one (the same session
///   from both Garmin and the Health app).
/// - The same workout with the same start and length: `Unchanged`.
/// - A new start or length: the entry follows (`Updated`), unless a person
///   has taken it over (`locked`): it is then kept and marked
///   `workout_changed` (`KeptEdited`).
/// - A workout whose entry the person deleted: `Dismissed`, nothing made.
///
/// Fails with [`IntakeError::NoWorkoutProject`] when a new workout has no
/// usable project to go to.
pub fn intake(
    conn: &Connection,
    user_id: i64,
    member: &Member,
    origin: Origin,
    w: &WorkoutIn,
    now: Timestamp,
) -> Result<(IntakeStatus, Option<i64>), IntakeError> {
    let now = whole_seconds(now);
    if let Some(status) = refusal(w, now) {
        return Ok((status, None));
    }
    let start = whole_seconds(w.start);
    let end = end_of(start, w.duration_s);
    let activity_type = w.activity_type.trim().to_string();
    let name = w.name.trim().to_string();
    let key = dedupe_key(origin, w);
    write(conn, || {
        // The person's organisation and workout project, read again here:
        // the caller read `member` before this write, and a person moved to
        // an organisation of their own in between (or a changed workout
        // project) must send this workout to where they are now.
        let current = org::member(conn, user_id)?;
        let member = current.as_ref().unwrap_or(member);
        let lang = language_of(conn, user_id)?;
        let Some(old) = stored(conn, user_id, &key)? else {
            let project = project_for(conn, member)?
                .filter(|_| member.user_id == user_id)
                .ok_or(IntakeError::NoWorkoutProject)?;
            let duplicate = overlaps_a_workout(conn, member, project, start, end)?;
            let input = EntryInput {
                project_id: Some(project),
                description: types::description_in(lang, &activity_type, &name),
                start,
                end: Some(end),
                tag_ids: Vec::new(),
            };
            let entry_id = entries::insert(
                conn,
                now,
                Actor::System,
                member.org_id,
                user_id,
                &input,
                Source::Workout,
            )?;
            if duplicate && let Some(e) = entries::get(conn, member.org_id, entry_id)? {
                flag(conn, now, &e, ReviewReason::PossibleDuplicate)?;
            }
            conn.execute(
                "INSERT INTO workouts (user_id, origin, dedupe_key, external_id, start_at,
                     duration_s, activity_type, name, entry_id, first_seen_at, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
                params![
                    user_id,
                    origin.as_str(),
                    key,
                    w.external_id.as_deref().map(str::trim),
                    ts(start),
                    w.duration_s,
                    activity_type,
                    name,
                    entry_id,
                    ts(now),
                ],
            )?;
            let status = if duplicate {
                IntakeStatus::PossibleDuplicate
            } else {
                IntakeStatus::Created
            };
            return Ok((status, Some(entry_id)));
        };
        conn.execute(
            "UPDATE workouts SET last_seen_at = ?2 WHERE id = ?1",
            params![old.id, ts(now)],
        )?;
        let entry = match old.entry_id.filter(|_| !old.dismissed) {
            Some(id) => entries::get(conn, member.org_id, id)?,
            None => None,
        };
        let Some(entry) = entry else {
            return Ok((IntakeStatus::Dismissed, None));
        };
        if old.start == start && old.duration_s == w.duration_s {
            return Ok((IntakeStatus::Unchanged, Some(entry.id)));
        }
        // The stored workout follows the source, so the same change is
        // handled once: a person who approved a kept entry is not asked
        // again by the next copy of the list.
        conn.execute(
            "UPDATE workouts SET start_at = ?2, duration_s = ?3, activity_type = ?4, name = ?5
              WHERE id = ?1",
            params![old.id, ts(start), w.duration_s, activity_type, name],
        )?;
        if entry.locked {
            flag(conn, now, &entry, ReviewReason::WorkoutChanged)?;
            return Ok((IntakeStatus::KeptEdited, Some(entry.id)));
        }
        // A description the person wrote stays; the one made from the old
        // type and name follows the new ones.
        let description =
            if entry.description == types::description_in(lang, &old.activity_type, &old.name) {
                types::description_in(lang, &activity_type, &name)
            } else {
                entry.description.clone()
            };
        let input = EntryInput {
            project_id: entry.project_id,
            description,
            start,
            end: Some(end),
            tag_ids: entries::tag_ids(conn, entry.id)?,
        };
        match entries::update(conn, now, Actor::System, member.org_id, entry.id, &input) {
            Ok(()) => Ok((IntakeStatus::Updated, Some(entry.id))),
            // The person's breaks no longer fit the new length: keep the
            // entry and ask.
            Err(EntryError::Break(_)) => {
                flag(conn, now, &entry, ReviewReason::WorkoutChanged)?;
                Ok((IntakeStatus::KeptEdited, Some(entry.id)))
            }
            Err(e) => Err(e.into()),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(id: Option<&str>, start: &str, kind: &str) -> WorkoutIn {
        WorkoutIn {
            external_id: id.map(str::to_string),
            start: start.parse().unwrap(),
            duration_s: 2700,
            activity_type: kind.into(),
            name: String::new(),
        }
    }

    #[test]
    fn dedupe_keys() {
        assert_eq!(
            dedupe_key(
                Origin::Garmin,
                &w(Some("1000000001"), "2026-11-18T21:36:06Z", "running")
            ),
            "x:garmin:1000000001"
        );
        assert_eq!(
            dedupe_key(Origin::Health, &w(None, "2026-11-18T21:36:06Z", "Running")),
            "s:2026-11-18T21:36:00Z|running"
        );
        assert_eq!(
            dedupe_key(
                Origin::Health,
                &w(Some("  "), "2026-11-18T21:36:59Z", "running")
            ),
            "s:2026-11-18T21:36:00Z|running"
        );
    }

    #[test]
    fn bounds() {
        let now: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
        let ok = w(None, "2026-12-10T10:00:00Z", "running");
        assert_eq!(refusal(&ok, now), None);
        let too_short = WorkoutIn {
            duration_s: 59,
            ..ok.clone()
        };
        assert_eq!(refusal(&too_short, now), Some(IntakeStatus::Invalid));
        let no_type = WorkoutIn {
            activity_type: " ".into(),
            ..ok.clone()
        };
        assert_eq!(refusal(&no_type, now), Some(IntakeStatus::Invalid));
        let old = w(None, "2026-11-08T11:59:59Z", "running");
        assert_eq!(refusal(&old, now), Some(IntakeStatus::TooOld));
        let ahead = w(None, "2026-12-10T12:05:01Z", "running");
        assert_eq!(refusal(&ahead, now), Some(IntakeStatus::InFuture));
        // The shortest workout, ending right at the drift's limit.
        let just = WorkoutIn {
            duration_s: 60,
            ..w(None, "2026-12-10T12:04:00Z", "running")
        };
        assert_eq!(refusal(&just, now), None);
        // A finished workout cannot end after now: the end is bounded too,
        // with the same 5 minutes of drift.
        let ends_tomorrow = WorkoutIn {
            duration_s: 86_400,
            ..w(None, "2026-12-10T12:00:00Z", "running")
        };
        assert_eq!(refusal(&ends_tomorrow, now), Some(IntakeStatus::InFuture));
        let ends_just_in_time = WorkoutIn {
            duration_s: 7_500,
            ..ok.clone()
        };
        assert_eq!(refusal(&ends_just_in_time, now), None);
        let ends_too_late = WorkoutIn {
            duration_s: 7_501,
            ..ok.clone()
        };
        assert_eq!(refusal(&ends_too_late, now), Some(IntakeStatus::InFuture));
    }

    #[test]
    fn origins_round_trip() {
        for o in [Origin::Garmin, Origin::Health, Origin::Other] {
            assert_eq!(Origin::parse(o.as_str()), Some(o));
        }
        assert_eq!(Origin::parse("strava"), None);
    }
}
