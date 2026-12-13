//! Privacy: deleting a person's data, and the nightly clean-up of what has
//! passed its keeping time.
//!
//! **Deleting a person's data** ([`delete_person_data`]) removes everything
//! Puffin holds about them: entries (with their breaks and tags), absences,
//! zones with their events and the zone automation's notes, webhook keys,
//! workouts, the settings on the Me page, the export log and the audit rows
//! about them. The kit's user account stays (signing in, passkeys, the role):
//! deleting the account is done on the Users page, and the database's
//! `ON DELETE CASCADE` then removes the rest. Changes the person made to
//! other people's time or to shared projects stay in those records' history;
//! they belong to the other person. There is no soft delete and no undo. One
//! audit row records that the data was deleted, by whom and how many rows of
//! each kind, never what they held.
//!
//! The pages (`/settings/me/delete` for the person, and
//! `/settings/org/people/{id}/delete-data` for an administrator of their
//! organisation) say what is stored and for how long, name what will be
//! deleted, and ask for the person's user name and the current password of
//! whoever deletes.
//!
//! After a deletion the database file is rewritten ([`scrub`]): SQLite
//! leaves deleted rows readable in free pages and the write-ahead log until
//! then.
//!
//! **The clean-up** ([`nightly`]) runs once a night from the zone ticker:
//! [`prune`] removes what has passed its keeping time (it keeps the zone
//! events the reconciler reads, [`machine::LOOKBACK`], with a wide margin,
//! see the checks below), and [`prune_backups`] removes old copies of the
//! database that the kit takes before an upgrade and that a split takes.

use std::path::Path as FsPath;
use std::time::Instant;

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get as on_get;
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, params};
use serde_json::json;
use vole_kit::auth::CurrentUser;
use vole_kit::db::users as kit_users;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::{PageCtx, flash};
use vole_kit::state::Core;

use crate::Puffin;
use crate::audit::{Actor, Subject, record_at};
use crate::db::{ts, write};
use crate::org;
use crate::scope::OrgScope;
use crate::zones::machine;

// ---------------------------------------------------------------------------
// Keeping times
// ---------------------------------------------------------------------------

/// How long zone events are kept: 90 days.
pub const ZONE_EVENTS_KEPT: SignedDuration = SignedDuration::from_hours(90 * 24);
/// How long the zone automation's notes are kept (stays it refused to make
/// an entry of, and hours whose entries the person deleted): 90 days, like
/// the events they come from.
pub const ZONE_NOTES_KEPT: SignedDuration = SignedDuration::from_hours(90 * 24);
/// How long the export log is kept: two years (730 days).
pub const EXPORTS_KEPT: SignedDuration = SignedDuration::from_hours(730 * 24);
/// How long a copy of the database taken before an upgrade or a split is
/// kept: 30 days, apart from the [`BACKUPS_ALWAYS_KEPT`] newest upgrade copies.
pub const BACKUPS_KEPT: SignedDuration = SignedDuration::from_hours(30 * 24);
/// The newest copies taken before an upgrade are kept whatever their age:
/// the way back from the last two upgrades. Copies of a split are not among
/// them.
pub const BACKUPS_ALWAYS_KEPT: usize = 2;

// The reconciler derives stays from the events of the last `LOOKBACK` and
// reads the notes about those stays: the clean-up must never take either
// away while it can still matter (a week of margin at the least).
const MARGIN: SignedDuration = SignedDuration::from_hours(7 * 24);
const _: () = assert!(ZONE_EVENTS_KEPT.as_secs() >= machine::LOOKBACK.as_secs() + MARGIN.as_secs());
const _: () = assert!(ZONE_NOTES_KEPT.as_secs() >= machine::LOOKBACK.as_secs() + MARGIN.as_secs());

/// [`ZONE_EVENTS_KEPT`] in whole days (for the privacy page).
pub fn zone_event_days() -> i64 {
    ZONE_EVENTS_KEPT.as_secs() / 86_400
}

/// [`EXPORTS_KEPT`] in whole days (for the privacy page).
pub fn export_days() -> i64 {
    EXPORTS_KEPT.as_secs() / 86_400
}

/// [`BACKUPS_KEPT`] in whole days (for the privacy page).
pub fn backup_days() -> i64 {
    BACKUPS_KEPT.as_secs() / 86_400
}

/// What [`prune`] removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// Zone events past their keeping time.
    pub zone_events: usize,
    /// Refused zone stays past their keeping time.
    pub zone_refusals: usize,
    /// Notes of deleted zone hours past their keeping time.
    pub zone_tombstones: usize,
    /// Export log rows past their keeping time.
    pub exports: usize,
    /// Copies of the database taken before an upgrade, past their keeping
    /// time ([`nightly`] only).
    pub backups: usize,
}

impl PruneReport {
    /// Whether rows were removed from the database.
    pub fn removed_rows(&self) -> bool {
        self.zone_events + self.zone_refusals + self.zone_tombstones + self.exports > 0
    }
}

fn cutoff(now: Timestamp, kept: SignedDuration) -> String {
    ts(now.checked_sub(kept).unwrap_or(Timestamp::MIN))
}

/// Removes what has passed its keeping time at `now` (the app's clock), in
/// one write. The ticker runs it once a night.
///
/// - zone events that happened more than [`ZONE_EVENTS_KEPT`] ago;
/// - refused stays and deleted-hours notes whose times are all more than
///   [`ZONE_NOTES_KEPT`] ago;
/// - export log rows more than [`EXPORTS_KEPT`] old.
pub fn prune(conn: &Connection, now: Timestamp) -> rusqlite::Result<PruneReport> {
    let events = cutoff(now, ZONE_EVENTS_KEPT);
    let notes = cutoff(now, ZONE_NOTES_KEPT);
    let exports = cutoff(now, EXPORTS_KEPT);
    write(conn, || {
        Ok(PruneReport {
            zone_events: conn.execute(
                "DELETE FROM zone_events WHERE occurred_at < ?1",
                params![events],
            )?,
            // Stored times of one form compare like the times themselves;
            // the latest of a note's times decides.
            zone_refusals: conn.execute(
                "DELETE FROM zone_refusals WHERE MAX(zone_start_at, created_at) < ?1",
                params![notes],
            )?,
            zone_tombstones: conn.execute(
                "DELETE FROM zone_tombstones
                  WHERE MAX(zone_start_at, from_at, COALESCE(zone_end_at, created_at),
                            created_at) < ?1",
                params![notes],
            )?,
            exports: conn.execute("DELETE FROM exports WHERE at < ?1", params![exports])?,
            backups: 0,
        })
    })
}

/// Rewrites the database file without the free pages and empties the
/// write-ahead log, so that rows just deleted leave no readable copy on
/// disk (SQLite keeps their bytes in free pages and the log otherwise).
/// Runs outside a transaction. A household's database takes milliseconds.
///
/// A reader that holds the log open blocks the checkpoint (SQLite answers
/// `busy` rather than failing): the old bytes then stay in the log until a
/// later checkpoint, and a warning says so.
pub fn scrub(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("VACUUM")?;
    let (busy, log, done): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    if busy != 0 {
        tracing::warn!(
            log_pages = log,
            checkpointed = done,
            "a reader blocked emptying the database log; deleted rows stay in it until the next checkpoint"
        );
    }
    Ok(())
}

/// The nightly clean-up at `now`: [`prune`], then [`scrub`] when rows were
/// removed (so that expired rows are gone from the file too), then
/// [`prune_backups`] in `data_dir/backups`. A failed scrub is logged: the
/// rows are gone from the tables either way.
pub fn nightly(
    conn: &Connection,
    data_dir: &FsPath,
    now: Timestamp,
) -> rusqlite::Result<PruneReport> {
    let mut report = prune(conn, now)?;
    if report.removed_rows()
        && let Err(err) = scrub(conn)
    {
        tracing::warn!(%err, "couldn't rewrite the database after the clean-up");
    }
    report.backups = prune_backups(
        &data_dir.join("backups"),
        crate::product::KIT.backup_prefix,
        now,
    );
    Ok(report)
}

/// The time in a name the kit gives a copy taken before an upgrade:
/// `{prefix}{migration}-{unix seconds}.db`, or `…-{seconds}-{n}.db` for a
/// second copy within one second. `None` for any other name.
fn backup_stamp(name: &str, prefix: &str) -> Option<i64> {
    let rest = name.strip_prefix(prefix)?.strip_suffix(".db")?;
    let parts: Vec<&str> = rest.split('-').collect();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let stamp = match parts.as_slice() {
        [label @ .., stamp, n] if !label.is_empty() && digits(stamp) && digits(n) => stamp,
        [label @ .., stamp] if !label.is_empty() && digits(stamp) => stamp,
        _ => return None,
    };
    stamp.parse().ok()
}

/// Deletes the copies of the database the kit took before an upgrade or a
/// split (in `dir`, named with `prefix`) that are older than [`BACKUPS_KEPT`]
/// at `now`, keeping the [`BACKUPS_ALWAYS_KEPT`] newest upgrade copies
/// whatever their age (a split's copy does not count among them).
/// Only regular files with the kit's name pattern are touched (and the
/// kit's marker file next to a deleted copy). Returns how many copies went.
pub fn prune_backups(dir: &FsPath, prefix: &str, now: Timestamp) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut copies: Vec<(i64, String)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            Some((backup_stamp(&name, prefix)?, name))
        })
        .collect();
    // Newest first.
    copies.sort_by(|a, b| b.cmp(a));
    let oldest_kept = now
        .checked_sub(BACKUPS_KEPT)
        .unwrap_or(Timestamp::MIN)
        .as_second();
    let mut deleted = 0;
    let split_label = format!("{prefix}{}-", crate::org_split::BACKUP_LABEL);
    let mut kept = 0;
    for (stamp, name) in copies {
        // The newest copies of upgrades stay whatever their age. A copy a
        // split took holds the whole database and is not the way back from
        // an upgrade: it takes none of those places and goes after 30 days.
        if !name.starts_with(&split_label) && kept < BACKUPS_ALWAYS_KEPT {
            kept += 1;
            continue;
        }
        if stamp >= oldest_kept {
            continue;
        }
        let path = dir.join(&name);
        match std::fs::remove_file(&path) {
            Ok(()) => {
                deleted += 1;
                let _ = std::fs::remove_file(dir.join(format!("{name}.plaintext-secrets")));
            }
            Err(err) => {
                tracing::warn!(%err, path = %path.display(), "couldn't delete an old database copy");
            }
        }
    }
    deleted
}

// ---------------------------------------------------------------------------
// Deleting a person's data
// ---------------------------------------------------------------------------

/// What happens to a column that holds a user id when that person's data is
/// deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handling {
    /// The row is the person's: deleted.
    Delete,
    /// The person changed or asked for something (an editor, an exporter):
    /// the row belongs to its own subject and stays as it is. The database
    /// clears the reference when the account itself is deleted.
    Actor,
    /// The person's membership: kept with the account, its settings reset.
    Member,
    /// Audit rows about the person: deleted, apart from the records of
    /// earlier deletions.
    Audit,
}

/// Every column of Puffin's tables that refers to a user, and what deleting
/// that person's data does with it. A test compares this list with the
/// schema: a new table or column with a user id must be added here (and
/// thereby decided on) before the tests pass again.
pub const PERSON_COLUMNS: &[(&str, &str, Handling)] = &[
    ("absences", "user_id", Handling::Delete),
    ("absences", "created_by", Handling::Actor),
    ("absences", "updated_by", Handling::Actor),
    ("audit_log", "subject_user_id", Handling::Audit),
    ("audit_log", "actor_user_id", Handling::Actor),
    ("exports", "subject_user_id", Handling::Delete),
    ("exports", "requested_by", Handling::Actor),
    ("hook_keys", "user_id", Handling::Delete),
    ("imports", "started_by", Handling::Actor),
    ("member_targets", "user_id", Handling::Delete),
    ("member_vacation", "user_id", Handling::Delete),
    ("members", "user_id", Handling::Member),
    ("pinned_projects", "user_id", Handling::Delete),
    ("projects", "created_by", Handling::Actor),
    ("time_entries", "user_id", Handling::Delete),
    ("time_entries", "created_by", Handling::Actor),
    ("time_entries", "updated_by", Handling::Actor),
    ("workouts", "user_id", Handling::Delete),
    ("zone_events", "user_id", Handling::Delete),
    ("zone_refusals", "user_id", Handling::Delete),
    ("zone_tombstones", "user_id", Handling::Delete),
    ("zones", "user_id", Handling::Delete),
];

/// Columns whose names look like a person's but hold something else, with
/// what they hold. The schema test asks every column ending in `_by` or
/// naming a user, person or member (and the like) to be in [`PERSON_COLUMNS`] or
/// here.
pub const NOT_A_PERSON: &[(&str, &str, &str)] = &[(
    "time_entries",
    "taken_over_by",
    "the id of the entry that took over",
)];

/// The audit action that records a deletion of a person's data.
pub const DELETE_ACTION: &str = "delete_data";

/// How many rows of each kind a person has (before a deletion: what it will
/// remove), or had (what a deletion removed).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeleteReport {
    /// Time entries.
    pub entries: usize,
    /// Breaks in those entries.
    pub breaks: usize,
    /// Days and hours of absence.
    pub absences: usize,
    /// Zones.
    pub zones: usize,
    /// Zone events.
    pub events: usize,
    /// Webhook keys.
    pub keys: usize,
    /// Workouts.
    pub workouts: usize,
    /// Weekly targets, vacation days per year and pinned projects.
    pub settings: usize,
    /// Rows of the export log.
    pub exports: usize,
    /// Audit rows about the person.
    pub audit: usize,
    /// The zone automation's notes and anything else.
    pub other: usize,
}

impl DeleteReport {
    /// All rows together.
    pub fn total(&self) -> usize {
        self.entries
            + self.breaks
            + self.absences
            + self.zones
            + self.events
            + self.keys
            + self.workouts
            + self.settings
            + self.exports
            + self.audit
            + self.other
    }

    fn add(&mut self, table: &str, n: usize) {
        let slot = match table {
            "time_entries" => &mut self.entries,
            "absences" => &mut self.absences,
            "zones" => &mut self.zones,
            "zone_events" => &mut self.events,
            "hook_keys" => &mut self.keys,
            "workouts" => &mut self.workouts,
            "member_targets" | "member_vacation" | "pinned_projects" => &mut self.settings,
            "exports" => &mut self.exports,
            _ => &mut self.other,
        };
        *slot += n;
    }
}

/// The audit rows about person `?1` that a deletion removes: those with the
/// person as subject, and those about rows of theirs (should one lack the
/// subject person). Earlier deletion records stay.
const AUDIT_ABOUT: &str = "FROM audit_log
  WHERE NOT (subject_kind = 'member' AND subject_id = ?1 AND action = 'delete_data')
    AND (subject_user_id = ?1
         OR (subject_kind = 'member' AND subject_id = ?1)
         OR (subject_kind = 'entry'
             AND subject_id IN (SELECT id FROM time_entries WHERE user_id = ?1))
         OR (subject_kind = 'break'
             AND subject_id IN (SELECT b.id FROM breaks b
                                  JOIN time_entries t ON t.id = b.entry_id
                                 WHERE t.user_id = ?1))
         OR (subject_kind = 'absence'
             AND subject_id IN (SELECT id FROM absences WHERE user_id = ?1))
         OR (subject_kind = 'zone'
             AND subject_id IN (SELECT id FROM zones WHERE user_id = ?1))
         OR (subject_kind = 'hook_key'
             AND subject_id IN (SELECT id FROM hook_keys WHERE user_id = ?1))
         OR (subject_kind = 'export'
             AND subject_id IN (SELECT id FROM exports WHERE subject_user_id = ?1))
         OR (subject_kind = 'zone_refusal'
             AND subject_id IN (SELECT id FROM zone_refusals WHERE user_id = ?1)))";

fn count(conn: &Connection, sql: &str, user_id: i64) -> rusqlite::Result<usize> {
    let n: i64 = conn.query_row(sql, params![user_id], |r| r.get(0))?;
    Ok(usize::try_from(n).unwrap_or(0))
}

/// What deleting person `user_id`'s data would remove now.
pub fn count_person_data(conn: &Connection, user_id: i64) -> rusqlite::Result<DeleteReport> {
    let mut report = DeleteReport::default();
    for (table, column, how) in PERSON_COLUMNS {
        if *how == Handling::Delete {
            let n = count(
                conn,
                &format!("SELECT COUNT(*) FROM {table} WHERE {column} = ?1"),
                user_id,
            )?;
            report.add(table, n);
        }
    }
    report.breaks = count(
        conn,
        "SELECT COUNT(*) FROM breaks b JOIN time_entries t ON t.id = b.entry_id
          WHERE t.user_id = ?1",
        user_id,
    )?;
    report.other += count(
        conn,
        "SELECT COUNT(*) FROM import_map WHERE kind = 'member' AND local_id = ?1",
        user_id,
    )?;
    report.audit = count(conn, &format!("SELECT COUNT(*) {AUDIT_ABOUT}"), user_id)?;
    Ok(report)
}

/// Deletes everything Puffin holds about person `user_id` (see the module
/// documentation), in one write, and records the deletion (who, when, how
/// many rows of each kind) in the audit log. The kit's user account and the
/// membership stay; the membership's settings go back to the defaults.
/// Returns what was removed.
pub fn delete_person_data(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    user_id: i64,
) -> rusqlite::Result<DeleteReport> {
    write(conn, || {
        // The person's own organisation, read before anything goes: the
        // membership stays, so the row says where the data was.
        let org_id = org::member_org(conn, user_id)?;
        let report = count_person_data(conn, user_id)?;
        // The audit rows first: they are found through the rows they are about.
        conn.execute(&format!("DELETE {AUDIT_ABOUT}"), params![user_id])?;
        for (table, column, how) in PERSON_COLUMNS {
            if *how == Handling::Delete {
                conn.execute(
                    &format!("DELETE FROM {table} WHERE {column} = ?1"),
                    params![user_id],
                )?;
            }
        }
        // Which solidtime member was this person (import).
        conn.execute(
            "DELETE FROM import_map WHERE kind = 'member' AND local_id = ?1",
            params![user_id],
        )?;
        conn.execute(
            "UPDATE members SET workout_project_id = NULL WHERE user_id = ?1",
            params![user_id],
        )?;
        let counts = json!({
            "entries": report.entries,
            "breaks": report.breaks,
            "absences": report.absences,
            "zones": report.zones,
            "events": report.events,
            "keys": report.keys,
            "workouts": report.workouts,
            "settings": report.settings,
            "exports": report.exports,
            "audit": report.audit,
            "other": report.other,
        });
        record_at(
            conn,
            org_id,
            now,
            actor,
            Some(user_id),
            Subject::Member(user_id),
            DELETE_ACTION,
            None,
            Some(&counts),
        )?;
        Ok(report)
    })
}

// ---------------------------------------------------------------------------
// The pages
// ---------------------------------------------------------------------------

/// The routes: the person's own page and an administrator's.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/settings/me/delete", on_get(my_page).post(my_submit))
        .route(
            "/settings/org/people/{id}/delete-data",
            on_get(person_page).post(person_submit),
        )
}

/// One kind of data and how many rows of it.
pub struct CountRow {
    pub label: String,
    pub n: usize,
}

/// One line of "what Puffin stores".
pub struct StoreRow {
    pub what: String,
    pub kept: String,
}

#[derive(Template)]
#[template(path = "privacy.html")]
struct PrivacyPage {
    ctx: PageCtx,
    /// The person whose data the page is about: their name and user name.
    name: String,
    username: String,
    /// The person's own page (or an administrator's for someone else).
    own: bool,
    action: String,
    back: String,
    back_label: String,
    stored: Vec<StoreRow>,
    backup_days: i64,
    backups_newest: usize,
    counts: Vec<CountRow>,
    total: usize,
    confirm: String,
    confirm_error: String,
    password_error: String,
}

/// The person whose data a page is about.
struct Person {
    id: i64,
    name: String,
    username: String,
}

/// Person `id` when they are a member of organisation `org_id`; `None` for
/// anyone else.
fn person(conn: &Connection, org_id: i64, id: i64) -> rusqlite::Result<Option<Person>> {
    let Some(user) = kit_users::get_user(conn, id)? else {
        return Ok(None);
    };
    let member = org::ensure_member(conn, id)?;
    Ok((member.org_id == org_id).then_some(Person {
        id,
        name: member.display_name,
        username: user.username,
    }))
}

fn stored_rows() -> Vec<StoreRow> {
    let days = |n: i64| i18n::tf("privacy.kept_days", &[("n", &n.to_string())]);
    let until = || i18n::t("privacy.kept_until").to_string();
    [
        ("privacy.store_entries", until()),
        ("privacy.store_absences", until()),
        ("privacy.store_zones", until()),
        ("privacy.store_events", days(zone_event_days())),
        ("privacy.store_workouts", until()),
        ("privacy.store_keys", until()),
        ("privacy.store_settings", until()),
        ("privacy.store_exports", days(export_days())),
        ("privacy.store_audit", until()),
        ("privacy.store_import", until()),
        (
            "privacy.store_account",
            i18n::t("privacy.kept_account").to_string(),
        ),
        (
            "privacy.store_backups",
            i18n::tf(
                "privacy.kept_backups",
                &[
                    ("n", &backup_days().to_string()),
                    ("newest", &BACKUPS_ALWAYS_KEPT.to_string()),
                ],
            ),
        ),
        (
            "privacy.store_logs",
            i18n::t("privacy.kept_logs").to_string(),
        ),
    ]
    .into_iter()
    .map(|(key, kept)| StoreRow {
        what: i18n::t(key).to_string(),
        kept,
    })
    .collect()
}

fn count_rows(r: &DeleteReport) -> Vec<CountRow> {
    [
        ("privacy.n_entries", r.entries),
        ("privacy.n_breaks", r.breaks),
        ("privacy.n_absences", r.absences),
        ("privacy.n_zones", r.zones),
        ("privacy.n_events", r.events),
        ("privacy.n_keys", r.keys),
        ("privacy.n_workouts", r.workouts),
        ("privacy.n_settings", r.settings),
        ("privacy.n_exports", r.exports),
        ("privacy.n_audit", r.audit),
        ("privacy.n_other", r.other),
    ]
    .into_iter()
    .map(|(key, n)| CountRow {
        label: i18n::t(key).to_string(),
        n,
    })
    .collect()
}

/// What was typed, and what is wrong with it.
#[derive(Default)]
struct Typed {
    confirm: String,
    confirm_error: String,
    password_error: String,
}

async fn render(
    core: &Core,
    user: &CurrentUser,
    jar: &SignedCookieJar,
    who: Person,
    typed: Typed,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<PrivacyPage>)> {
    let own = who.id == user.id;
    let id = who.id;
    let report = core.with_conn(move |c| count_person_data(c, id)).await?;
    let (subnav, action, back, back_label) = if own {
        (
            "me",
            "/settings/me/delete".to_string(),
            "/settings/me".to_string(),
            i18n::t("me.title").to_string(),
        )
    } else {
        (
            "org",
            format!("/settings/org/people/{id}/delete-data"),
            format!("/settings/org/people/{id}"),
            who.name.clone(),
        )
    };
    let (ctx, jar) = PageCtx::build(
        core,
        Some(user),
        jar,
        i18n::t("privacy.title"),
        "settings",
        subnav,
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(PrivacyPage {
            ctx,
            name: who.name,
            username: who.username,
            own,
            action,
            back,
            back_label,
            stored: stored_rows(),
            backup_days: backup_days(),
            backups_newest: BACKUPS_ALWAYS_KEPT,
            counts: count_rows(&report),
            total: report.total(),
            confirm: typed.confirm,
            confirm_error: typed.confirm_error,
            password_error: typed.password_error,
        }),
    ))
}

fn form_value(body: &[u8], key: &str) -> String {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
        .unwrap_or_default()
}

/// Checks `password` against the current password of `user`, throttled per
/// user with the kit's own confirmation counter, so a taken-over session
/// cannot be used to guess the password. The attempt is counted before the
/// slow check. `Err` holds the message for the form.
pub(crate) async fn confirm_password(
    core: &Core,
    user: &CurrentUser,
    password: String,
) -> ApiResult<Result<(), String>> {
    if password.is_empty() {
        return Ok(Err(i18n::t("privacy.err_password").to_string()));
    }
    let key = format!("reauth:{}", user.id);
    if let Err(wait) = core.limits.account.reserve(&key, Instant::now()) {
        let secs = wait.as_secs().max(1).to_string();
        return Ok(Err(i18n::tf("sec.too_many_secs", &[("n", &secs)])));
    }
    let id = user.id;
    let record = match core.with_conn(move |c| kit_users::get_user(c, id)).await {
        Ok(Some(record)) => record,
        other => {
            // Not a guess: don't count it.
            core.limits.account.release(&key);
            return Err(other.err().unwrap_or(ApiError::Unauthorized));
        }
    };
    if password.len() <= vole_kit::auth::MAX_PASSWORD_LEN
        && vole_kit::auth::verify_password_async(record.password_hash, password).await?
    {
        core.limits.account.clear(&key);
        Ok(Ok(()))
    } else {
        Ok(Err(i18n::t("sec.wrong_password").to_string()))
    }
}

/// The confirmation and the deletion, for either page: the person's user
/// name typed exactly, then the current password of whoever deletes.
async fn submit(
    core: &Core,
    puffin: &Puffin,
    user: &CurrentUser,
    jar: SignedCookieJar,
    who: Person,
    body: &[u8],
) -> ApiResult<Response> {
    let mut typed = Typed {
        confirm: form_value(body, "confirm").trim().to_string(),
        ..Typed::default()
    };
    if typed.confirm != who.username {
        typed.confirm_error = i18n::tf("privacy.err_confirm", &[("name", &who.username)]);
    } else if let Err(message) = confirm_password(core, user, form_value(body, "password")).await? {
        typed.password_error = message;
    }
    if !typed.confirm_error.is_empty() || !typed.password_error.is_empty() {
        let page = render(core, user, &jar, who, typed).await?;
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response());
    }
    let now = puffin.clock.now();
    let (actor, id) = (Actor::User(user.id), who.id);
    let report = core
        .with_conn(move |c| {
            let report = delete_person_data(c, now, actor, id)?;
            if let Err(err) = scrub(c) {
                tracing::warn!(%err, "couldn't rewrite the database after a deletion");
            }
            Ok(report)
        })
        .await?;
    // A key made just before is dead now: never show it.
    puffin.fresh_keys.forget(id);
    // A solidtime upload waiting for its import: the person's own, or one
    // that would import their time again.
    puffin.imports.forget_user(id);
    tracing::info!(
        actor = user.id,
        person = id,
        rows = report.total(),
        "a person's data was deleted"
    );
    let (message, back) = if id == user.id {
        (i18n::t("privacy.deleted_own").to_string(), "/settings/me")
    } else {
        (
            i18n::tf("privacy.deleted_other", &[("name", &who.name)]),
            "/settings/org",
        )
    };
    let jar = flash(jar, "success", message);
    Ok((jar, Redirect::to(back)).into_response())
}

/// The signed-in person themself.
async fn me(core: &Core, user: &CurrentUser) -> ApiResult<Person> {
    let id = user.id;
    // The person's own organisation, whichever one an instance
    // administrator has switched to.
    core.with_conn(move |c| person(c, org::member_org(c, id)?, id))
        .await?
        .ok_or(ApiError::NotFound)
}

/// Person `id`, for an instance administrator, when they are a member of
/// the organisation the request works in. Anyone else is "not found".
async fn for_admin(
    core: &Core,
    user: &CurrentUser,
    scope: &OrgScope,
    id: i64,
) -> ApiResult<Person> {
    user.require_admin()?;
    let org_id = scope.id();
    core.with_conn(move |c| person(c, org_id, id))
        .await?
        .ok_or(ApiError::NotFound)
}

async fn my_page(
    State(core): State<Core>,
    user: CurrentUser,
    jar: SignedCookieJar,
) -> ApiResult<impl IntoResponse> {
    let who = me(&core, &user).await?;
    render(&core, &user, &jar, who, Typed::default()).await
}

/// Deleting one's own data is open to every role, viewers too: it is the
/// person's own data.
async fn my_submit(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    let who = me(&core, &user).await?;
    submit(&core, &puffin, &user, jar, who, &body).await
}

async fn person_page(
    State(core): State<Core>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    let who = for_admin(&core, &user, &scope, id).await?;
    render(&core, &user, &jar, who, Typed::default()).await
}

async fn person_submit(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    let who = for_admin(&core, &user, &scope, id).await?;
    submit(&core, &puffin, &user, jar, who, &body).await
}
