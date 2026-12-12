//! Zones: places that start and stop entries for one person.
//!
//! A zone belongs to one person and may be linked to a project. Home Assistant
//! (or later the phone) reports "went in" and "went out" with a time; the raw
//! events are kept in `zone_events`, rejected ones too, so a person can see
//! what came in. [`machine`] turns the recorded events into entries,
//! [`reconcile`] keeps the entries in step with them, and [`ticker`] runs
//! that on the app's clock.

pub mod ha;
pub mod machine;
pub mod pages;
pub mod reconcile;
pub mod ticker;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};

use crate::audit::{self, Actor, Subject};
use crate::db::{parse_ts_at, ts, whole_seconds};
use crate::org;
use machine::{ACT_WINDOW, Ev, Kind, Rules};

/// The longest zone name, in characters.
pub const NAME_MAX_CHARS: usize = 100;
/// The prefix of a zone's public id.
pub const PUBLIC_ID_PREFIX: &str = "pz_";
/// The number of base62 characters after the prefix.
pub const PUBLIC_ID_LEN: usize = 16;
/// Events older than this (against the time they were received) are
/// rejected: the window in which entries are still created and changed
/// ([`ACT_WINDOW`]). Every accepted event is inside the log the machine reads
/// ([`machine::LOOKBACK`], which is longer: see the check there).
pub const MAX_AGE: SignedDuration = ACT_WINDOW;
/// Events this far ahead of the time they were received are still accepted
/// (clocks that are a little apart); later ones are rejected.
pub const MAX_AHEAD: SignedDuration = SignedDuration::from_mins(5);

/// A zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Zone {
    pub id: i64,
    pub org_id: i64,
    pub user_id: i64,
    /// `pz_` + 16 base62 characters; names the zone in the Home Assistant
    /// recipe.
    pub public_id: String,
    pub name: String,
    /// `None` = the zone only logs its events and never tracks time.
    pub project_id: Option<i64>,
    pub enter_delay_s: i64,
    pub leave_grace_s: i64,
    pub max_open_h: i64,
    pub close_at_midnight: bool,
    pub active: bool,
    /// When the zone last started making entries: made, switched on, or
    /// linked to a project. No entry is made or made longer from before it.
    pub active_since: Timestamp,
    /// The tags its entries get, by id.
    pub tag_ids: Vec<i64>,
}

/// What a person sets on a zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneInput {
    pub name: String,
    pub project_id: Option<i64>,
    /// Seconds inside before an entry starts (0 to 3600).
    pub enter_delay_s: i64,
    /// Seconds outside before an entry ends (0 to 7200).
    pub leave_grace_s: i64,
    /// Hours an entry may stay open (1 to 24).
    pub max_open_h: i64,
    pub close_at_midnight: bool,
    pub active: bool,
    pub tag_ids: Vec<i64>,
}

impl ZoneInput {
    /// A zone called `name` with the standard rules, no project and no tags.
    pub fn new(name: impl Into<String>) -> ZoneInput {
        ZoneInput {
            name: name.into(),
            project_id: None,
            enter_delay_s: Rules::ENTER_DELAY.as_secs(),
            leave_grace_s: Rules::LEAVE_GRACE.as_secs(),
            max_open_h: Rules::MAX_OPEN.as_hours(),
            close_at_midnight: true,
            active: true,
            tag_ids: Vec::new(),
        }
    }
}

/// Why a zone could not be saved.
#[derive(Debug)]
pub enum ZoneError {
    /// The name is empty (or only spaces).
    NameEmpty,
    /// The name is longer than [`NAME_MAX_CHARS`].
    NameTooLong,
    EnterDelayOutOfRange,
    LeaveGraceOutOfRange,
    MaxOpenOutOfRange,
    /// The project is not one of the organisation's.
    UnknownProject,
    /// A tag is not one of the organisation's.
    UnknownTag,
    /// There is no such zone.
    NotFound,
    Db(rusqlite::Error),
}

impl std::fmt::Display for ZoneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ZoneError::NameEmpty => f.write_str("the zone needs a name"),
            ZoneError::NameTooLong => {
                write!(f, "the name is longer than {NAME_MAX_CHARS} characters")
            }
            ZoneError::EnterDelayOutOfRange => {
                f.write_str("the delay before an entry starts must be 0 to 3600 seconds")
            }
            ZoneError::LeaveGraceOutOfRange => {
                f.write_str("the grace before an entry ends must be 0 to 7200 seconds")
            }
            ZoneError::MaxOpenOutOfRange => {
                f.write_str("the longest open entry must be 1 to 24 hours")
            }
            ZoneError::UnknownProject => f.write_str("no such project"),
            ZoneError::UnknownTag => f.write_str("no such tag"),
            ZoneError::NotFound => f.write_str("no such zone"),
            ZoneError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for ZoneError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ZoneError::Db(e) => Some(e),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for ZoneError {
    fn from(e: rusqlite::Error) -> Self {
        ZoneError::Db(e)
    }
}

/// Checks `input` and returns the trimmed name and the sorted, unique tags.
/// The project and the tags must be in organisation `org_id`.
fn validate(
    conn: &Connection,
    org_id: i64,
    input: &ZoneInput,
) -> Result<(String, Vec<i64>), ZoneError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(ZoneError::NameEmpty);
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(ZoneError::NameTooLong);
    }
    if !(0..=3600).contains(&input.enter_delay_s) {
        return Err(ZoneError::EnterDelayOutOfRange);
    }
    if !(0..=7200).contains(&input.leave_grace_s) {
        return Err(ZoneError::LeaveGraceOutOfRange);
    }
    if !(1..=24).contains(&input.max_open_h) {
        return Err(ZoneError::MaxOpenOutOfRange);
    }
    if let Some(project) = input.project_id {
        let known = conn
            .query_row(
                "SELECT 1 FROM projects WHERE id = ?1 AND org_id = ?2",
                params![project, org_id],
                |_| Ok(()),
            )
            .optional()?;
        if known.is_none() {
            return Err(ZoneError::UnknownProject);
        }
    }
    let mut tags = input.tag_ids.clone();
    tags.sort_unstable();
    tags.dedup();
    for tag in &tags {
        let known = conn
            .query_row(
                "SELECT 1 FROM tags WHERE id = ?1 AND org_id = ?2",
                params![tag, org_id],
                |_| Ok(()),
            )
            .optional()?;
        if known.is_none() {
            return Err(ZoneError::UnknownTag);
        }
    }
    Ok((name.to_string(), tags))
}

const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// A new public id: `pz_` + 16 base62 characters from the OS-seeded random
/// source (about 95 bits).
fn new_public_id() -> String {
    let mut id = String::with_capacity(PUBLIC_ID_PREFIX.len() + PUBLIC_ID_LEN);
    id.push_str(PUBLIC_ID_PREFIX);
    let mut buf = [0u8; 32];
    while id.len() < PUBLIC_ID_PREFIX.len() + PUBLIC_ID_LEN {
        rand::fill(&mut buf);
        // Rejection sampling: 248 = 4 × 62, so `b % 62` is uniform for b < 248.
        for b in buf.into_iter().filter(|b| *b < 248) {
            if id.len() == PUBLIC_ID_PREFIX.len() + PUBLIC_ID_LEN {
                break;
            }
            id.push(char::from(BASE62[usize::from(b % 62)]));
        }
    }
    id
}

fn set_tags(conn: &Connection, zone_id: i64, tags: &[i64]) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM zone_tags WHERE zone_id = ?1", params![zone_id])?;
    for tag in tags {
        conn.execute(
            "INSERT INTO zone_tags (zone_id, tag_id) VALUES (?1, ?2)",
            params![zone_id, tag],
        )?;
    }
    Ok(())
}

/// The zone as the audit log stores it.
fn zone_json(z: &Zone) -> Value {
    json!({
        "name": z.name,
        "public_id": z.public_id,
        "project_id": z.project_id,
        "enter_delay_s": z.enter_delay_s,
        "leave_grace_s": z.leave_grace_s,
        "max_open_h": z.max_open_h,
        "close_at_midnight": z.close_at_midnight,
        "active": z.active,
        "tag_ids": z.tag_ids,
    })
}

/// Adds a zone for `user_id` and returns its id. `at` is the app's clock (for
/// the audit log).
pub fn insert(
    conn: &Connection,
    at: Timestamp,
    actor: Actor,
    user_id: i64,
    input: &ZoneInput,
) -> Result<i64, ZoneError> {
    crate::db::write(conn, || {
        // The zone is in its person's own organisation.
        let org_id = org::member_org(conn, user_id)?;
        let (name, tags) = validate(conn, org_id, input)?;
        let public_id = loop {
            // 62^16 ids: a clash is all but impossible, but cheap to rule out.
            let candidate = new_public_id();
            let taken = conn
                .query_row(
                    "SELECT 1 FROM zones WHERE public_id = ?1",
                    params![candidate],
                    |_| Ok(()),
                )
                .optional()?;
            if taken.is_none() {
                break candidate;
            }
        };
        conn.execute(
            "INSERT INTO zones (org_id, user_id, public_id, name, project_id, enter_delay_s,
                                leave_grace_s, max_open_h, close_at_midnight, active, active_since,
                                created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
            params![
                org_id,
                user_id,
                public_id,
                name,
                input.project_id,
                input.enter_delay_s,
                input.leave_grace_s,
                input.max_open_h,
                input.close_at_midnight,
                input.active,
                ts(at),
            ],
        )?;
        let id = conn.last_insert_rowid();
        set_tags(conn, id, &tags)?;
        let zone = get(conn, id)?.ok_or(ZoneError::NotFound)?;
        audit::record_at(
            conn,
            org_id,
            at,
            actor,
            Some(user_id),
            Subject::Zone(id),
            "create",
            None,
            Some(&zone_json(&zone)),
        )?;
        Ok(id)
    })
}

/// Saves the settings of zone `id` (its person and public id stay). A zone
/// that is switched off or loses its project stops making entries: its open
/// entry is closed at `at` and marked for review (see
/// [`reconcile::close_open`]). New rules apply to the entries that start in
/// the act window from the next reconcile on.
pub fn update(
    conn: &Connection,
    at: Timestamp,
    actor: Actor,
    id: i64,
    input: &ZoneInput,
) -> Result<(), ZoneError> {
    crate::db::write(conn, || {
        let before = get(conn, id)?.ok_or(ZoneError::NotFound)?;
        let (name, tags) = validate(conn, before.org_id, input)?;
        // Switched on, or linked to a (new) project: entries start from now.
        let starts = (!before.active && input.active)
            || (input.project_id.is_some() && input.project_id != before.project_id);
        let active_since = if starts { at } else { before.active_since };
        conn.execute(
            "UPDATE zones
                SET name = ?2, project_id = ?3, enter_delay_s = ?4, leave_grace_s = ?5,
                    max_open_h = ?6, close_at_midnight = ?7, active = ?8, active_since = ?9
              WHERE id = ?1",
            params![
                id,
                name,
                input.project_id,
                input.enter_delay_s,
                input.leave_grace_s,
                input.max_open_h,
                input.close_at_midnight,
                input.active,
                ts(whole_seconds(active_since)),
            ],
        )?;
        set_tags(conn, id, &tags)?;
        let after = get(conn, id)?.ok_or(ZoneError::NotFound)?;
        // A zone that stops making entries, or moves to another project,
        // closes its open entry here; the stay goes on in a new piece from
        // `active_since` under the new project.
        let makes_entries = |z: &Zone| z.active && z.project_id.is_some();
        let moved = before.project_id.is_some()
            && after.project_id.is_some()
            && before.project_id != after.project_id;
        if makes_entries(&before) && (!makes_entries(&after) || moved) {
            reconcile::close_open(conn, id, at)?;
        }
        audit::record_at(
            conn,
            before.org_id,
            at,
            actor,
            Some(before.user_id),
            Subject::Zone(id),
            "update",
            Some(&zone_json(&before)),
            Some(&zone_json(&after)),
        )?;
        Ok(())
    })
}

/// What [`delete`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deleted {
    /// The zone had no events and no entries: it is gone.
    Removed,
    /// The zone has events or entries, which are the record behind a
    /// timesheet: it was switched off instead and keeps its log until the
    /// privacy clean-up removes it.
    Deactivated,
}

/// Deletes zone `id` if nothing refers to it; otherwise switches it off
/// (it then takes no events and starts no entries, and its open entry is
/// closed at `at` for review). Deleting a zone that is already off changes
/// nothing.
pub fn delete(
    conn: &Connection,
    at: Timestamp,
    actor: Actor,
    id: i64,
) -> Result<Deleted, ZoneError> {
    crate::db::write(conn, || {
        let before = get(conn, id)?.ok_or(ZoneError::NotFound)?;
        let used: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM zone_events WHERE zone_id = ?1)
                 OR EXISTS (SELECT 1 FROM time_entries WHERE zone_id = ?1)",
            params![id],
            |r| r.get(0),
        )?;
        if used && !before.active {
            return Ok(Deleted::Deactivated);
        }
        let (done, action, after) = if used {
            conn.execute("UPDATE zones SET active = 0 WHERE id = ?1", params![id])?;
            reconcile::close_open(conn, id, at)?;
            let after = get(conn, id)?.ok_or(ZoneError::NotFound)?;
            (Deleted::Deactivated, "deactivate", Some(zone_json(&after)))
        } else {
            conn.execute("DELETE FROM zones WHERE id = ?1", params![id])?;
            (Deleted::Removed, "delete", None)
        };
        audit::record_at(
            conn,
            before.org_id,
            at,
            actor,
            Some(before.user_id),
            Subject::Zone(id),
            action,
            Some(&zone_json(&before)),
            after.as_ref(),
        )?;
        Ok(done)
    })
}

const ZONE_SELECT: &str = "SELECT id, org_id, user_id, public_id, name, project_id, enter_delay_s,
        leave_grace_s, max_open_h, close_at_midnight, active, active_since
   FROM zones";

fn zone_row(r: &Row<'_>) -> rusqlite::Result<Zone> {
    Ok(Zone {
        id: r.get(0)?,
        org_id: r.get(1)?,
        user_id: r.get(2)?,
        public_id: r.get(3)?,
        name: r.get(4)?,
        project_id: r.get(5)?,
        enter_delay_s: r.get(6)?,
        leave_grace_s: r.get(7)?,
        max_open_h: r.get(8)?,
        close_at_midnight: r.get(9)?,
        active: r.get(10)?,
        active_since: parse_ts_at(&r.get::<_, String>(11)?, 11)?,
        tag_ids: Vec::new(),
    })
}

fn with_tags(conn: &Connection, mut zone: Zone) -> rusqlite::Result<Zone> {
    let mut stmt =
        conn.prepare_cached("SELECT tag_id FROM zone_tags WHERE zone_id = ?1 ORDER BY tag_id")?;
    zone.tag_ids = stmt
        .query_map(params![zone.id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(zone)
}

/// Zone `id`, active or not.
pub fn get(conn: &Connection, id: i64) -> rusqlite::Result<Option<Zone>> {
    conn.query_row(
        &format!("{ZONE_SELECT} WHERE id = ?1"),
        params![id],
        zone_row,
    )
    .optional()?
    .map(|z| with_tags(conn, z))
    .transpose()
}

/// The zones of `user_id`, active or not, by name.
pub fn list_for_user(conn: &Connection, user_id: i64) -> rusqlite::Result<Vec<Zone>> {
    let mut stmt = conn.prepare(&format!(
        "{ZONE_SELECT} WHERE user_id = ?1 ORDER BY name COLLATE NOCASE, id"
    ))?;
    let zones = stmt
        .query_map(params![user_id], zone_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    zones.into_iter().map(|z| with_tags(conn, z)).collect()
}

/// The zone with `public_id`, only if it is one of `user_id`'s own and active
/// (what a webhook may report events for).
pub fn get_by_public_id(
    conn: &Connection,
    user_id: i64,
    public_id: &str,
) -> rusqlite::Result<Option<Zone>> {
    conn.query_row(
        &format!("{ZONE_SELECT} WHERE public_id = ?1 AND user_id = ?2 AND active = 1"),
        params![public_id, user_id],
        zone_row,
    )
    .optional()?
    .map(|z| with_tags(conn, z))
    .transpose()
}

/// The rules of `zone` in the organisation's time zone `tz`.
pub fn rules(zone: &Zone, tz: TimeZone) -> Rules {
    Rules {
        enter_delay: SignedDuration::from_secs(zone.enter_delay_s),
        leave_grace: SignedDuration::from_secs(zone.leave_grace_s),
        max_open: SignedDuration::from_hours(zone.max_open_h),
        close_at_midnight: zone.close_at_midnight,
        tz,
    }
}

/// What became of a reported event (`zone_events.outcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Kept; the machine uses it.
    Recorded,
    /// The same event was recorded before (same event id with the same kind
    /// and time, or the same kind and time).
    Duplicate,
    /// An event with this id was recorded before with another kind or time:
    /// the sender reused an id. Kept out, so that neither is silently lost
    /// in favour of the other without a trace.
    Conflict,
    /// Older than [`MAX_AGE`] when it came in.
    TooOld,
    /// More than [`MAX_AHEAD`] ahead of the time it came in.
    InFuture,
}

impl Outcome {
    /// The text stored in `zone_events.outcome`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Recorded => "recorded",
            Outcome::Duplicate => "duplicate",
            Outcome::Conflict => "conflict",
            Outcome::TooOld => "too_old",
            Outcome::InFuture => "in_future",
        }
    }

    /// The outcome stored as `s`, or `None` for anything else.
    pub fn parse(s: &str) -> Option<Outcome> {
        match s {
            "recorded" => Some(Outcome::Recorded),
            "duplicate" => Some(Outcome::Duplicate),
            "conflict" => Some(Outcome::Conflict),
            "too_old" => Some(Outcome::TooOld),
            "in_future" => Some(Outcome::InFuture),
            _ => None,
        }
    }
}

fn is_unique_violation(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _)
        if f.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
}

/// Logs an event for `zone`: the person went in or out (`kind`) at `at`, and
/// it came in at `received` (the app's clock), through hook key `key_id`.
/// Every event is logged, rejected ones too, with what became of it. Times
/// are stored in whole seconds; an empty `event_id` counts as none.
pub fn record_event(
    conn: &Connection,
    zone: &Zone,
    key_id: Option<i64>,
    kind: Kind,
    at: Timestamp,
    received: Timestamp,
    event_id: Option<&str>,
) -> rusqlite::Result<Outcome> {
    let at = whole_seconds(at);
    let received = whole_seconds(received);
    let event_id = event_id.filter(|id| !id.is_empty());
    let outcome = if received.checked_sub(MAX_AGE).is_ok_and(|floor| at < floor) {
        Outcome::TooOld
    } else if received.checked_add(MAX_AHEAD).is_ok_and(|ceil| at > ceil) {
        Outcome::InFuture
    } else {
        Outcome::Recorded
    };
    let log = |outcome: Outcome| {
        conn.execute(
            "INSERT INTO zone_events
                 (zone_id, user_id, key_id, kind, occurred_at, received_at, event_id, outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                zone.id,
                zone.user_id,
                key_id,
                kind.as_str(),
                ts(at),
                ts(received),
                event_id,
                outcome.as_str(),
            ],
        )
    };
    if outcome != Outcome::Recorded {
        log(outcome)?;
        return Ok(outcome);
    }
    // The unique indexes on recorded events decide what is a copy, in one
    // statement, so two requests at once cannot both record it.
    match log(Outcome::Recorded) {
        Ok(_) => Ok(Outcome::Recorded),
        Err(e) if is_unique_violation(&e) => {
            let same_id: Option<(String, String)> = match event_id {
                Some(id) => conn
                    .query_row(
                        "SELECT kind, occurred_at FROM zone_events
                          WHERE zone_id = ?1 AND event_id = ?2 AND outcome = 'recorded'",
                        params![zone.id, id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?,
                None => None,
            };
            let outcome = match same_id {
                Some((k, t)) if k != kind.as_str() || t != ts(at) => Outcome::Conflict,
                _ => Outcome::Duplicate,
            };
            log(outcome)?;
            Ok(outcome)
        }
        Err(e) => Err(e),
    }
}

/// The recorded events of zone `zone_id` from `since` on, oldest first. For
/// [`machine::derive_window`], load from `now - LOOKBACK` (not from the act
/// window, see there).
pub fn recorded_events(
    conn: &Connection,
    zone_id: i64,
    since: Timestamp,
) -> rusqlite::Result<Vec<Ev>> {
    let mut stmt = conn.prepare_cached(
        "SELECT kind, occurred_at FROM zone_events
          WHERE zone_id = ?1 AND outcome = 'recorded' AND occurred_at >= ?2
          ORDER BY occurred_at, id",
    )?;
    stmt.query_map(params![zone_id, ts(since)], |r| {
        let kind: String = r.get(0)?;
        let kind = Kind::parse(&kind).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                format!("not an event kind ({kind:?})").into(),
            )
        })?;
        Ok(Ev {
            at: parse_ts_at(&r.get::<_, String>(1)?, 1)?,
            kind,
        })
    })?
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_text_round_trips() {
        for o in [
            Outcome::Recorded,
            Outcome::Duplicate,
            Outcome::Conflict,
            Outcome::TooOld,
            Outcome::InFuture,
        ] {
            assert_eq!(Outcome::parse(o.as_str()), Some(o));
        }
        assert_eq!(Outcome::parse("ok"), None);
    }

    #[test]
    fn public_ids_have_the_documented_shape() {
        let id = new_public_id();
        let body = id.strip_prefix(PUBLIC_ID_PREFIX).unwrap();
        assert_eq!(body.len(), PUBLIC_ID_LEN);
        assert!(body.bytes().all(|b| b.is_ascii_alphanumeric()), "{id}");
        assert_ne!(new_public_id(), id);
        // Every base62 character turns up (the sampling is not biased to a
        // part of the alphabet).
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            seen.extend(new_public_id().bytes().skip(PUBLIC_ID_PREFIX.len()));
        }
        assert_eq!(seen.len(), 62);
    }

    #[test]
    fn standard_input_matches_the_schema_defaults() {
        let input = ZoneInput::new("Office");
        assert_eq!(input.enter_delay_s, 180);
        assert_eq!(input.leave_grace_s, 600);
        assert_eq!(input.max_open_h, 12);
        assert!(input.close_at_midnight && input.active);
    }
}
