//! Import from solidtime: an administrator uploads the organisation's export
//! (`solidtime` reads it), says which solidtime member is which Puffin
//! person, sees what the import would do, and imports.
//!
//! The import is idempotent. Clients, projects, tasks and tags are looked up
//! in `import_map` by their solidtime id; one that is not there yet is linked
//! to a Puffin one with the same name, or made. Entries are looked up by
//! their solidtime id (`external_source = 'solidtime'`, `external_id`). So the
//! same export imported twice changes nothing, and a later export adds what
//! is new and updates what changed in solidtime.
//!
//! What people did in Puffin wins over solidtime: an imported entry that a
//! person changed (any change, an approval of a flagged one included, or
//! breaks added) is left as it is, one they deleted is never made again
//! (`import_tombstones`), and clients, projects, tasks and tags that already
//! exist are never renamed or changed; one imported earlier and deleted here
//! since is not made again either (its `import_map` row stays). Projects are
//! matched on their name and their client: the same name under another
//! client is another project. Entries that were running, solidtime breaks,
//! entries of members who are not linked to a person, entries that end after
//! today or are longer than 24 hours are skipped and counted. An entry whose
//! times overlap one of the person's own entries in Puffin is kept and
//! marked "possible duplicate".
//!
//! Imported entries are made by the administrator who imports
//! (`created_by`, and the actor of every audit row, at the app clock's
//! time), but are not "changed by another person": `updated_by` stays empty,
//! as for the other automatic entries, so they are not flagged for review
//! and the timesheet shows no "changed by" on them.
//!
//! [`preview`] makes the very decisions [`apply`] makes, only reading (it
//! never takes the write lock), so the summary before the import is what the
//! import will do. [`apply`] writes the links and the catalog in one write
//! and the entries in short writes of at most [`CHUNK`] entries with a pause
//! between them, so other writes (timers, zones, webhooks) wait at most for
//! one chunk.

pub mod pages;
pub mod solidtime;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::audit::{Actor, Subject, record_at};
use crate::db::{ReviewReason, Source, Status, parse_ts_at, ts, write};
use crate::entries::{self, Entry, MAX_DESCRIPTION_CHARS, MAX_ENTRY_SECONDS, whole_second};
use crate::names;
use crate::period;
use crate::projects::{self, COLORS, DEFAULT_COLOR};
use crate::{clients, org, tags};

pub use solidtime::{Bundle, parse};

/// `external_source` of imported entries and `source` in `import_map`.
pub const SOURCE: &str = "solidtime";

/// How long an uploaded export waits for the import, in minutes.
pub const PENDING_MINUTES: i64 = 30;

/// The largest upload, in bytes.
pub const MAX_UPLOAD_BYTES: usize = 50 * 1024 * 1024;

/// Why an export could not be read or imported.
#[derive(Debug)]
pub enum ImportError {
    /// Not a ZIP file (or a damaged one).
    NotZip,
    /// A file unpacks to more than the limits allow.
    TooBig,
    /// More files in the archive than an export has.
    TooManyFiles,
    /// A file with more rows than an export of a household has.
    TooManyRows(&'static str),
    /// A row with more fields than any file of the export has.
    TooManyColumns(&'static str),
    /// A file name with a root, a drive, `..` or a backslash.
    UnsafeName(String),
    /// The same file twice (at the top and in a folder).
    DuplicateFile(&'static str),
    MissingFile(&'static str),
    /// A file without a column Puffin needs: (file, column).
    MissingColumn(&'static str, &'static str),
    NotUtf8(&'static str),
    /// A file that is not CSV as solidtime writes it.
    BadCsv {
        file: &'static str,
        line: usize,
    },
    /// A value that is not what its column holds (a time, a number, ...).
    BadValue {
        file: &'static str,
        line: usize,
        column: String,
    },
    /// A time entry with more tags than [`solidtime::MAX_TAGS`].
    TooManyTags {
        file: &'static str,
        line: usize,
    },
    /// A member linked to someone who is not an active person here.
    UnknownPerson(i64),
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for ImportError {
    fn from(e: rusqlite::Error) -> Self {
        ImportError::Db(e)
    }
}

impl From<names::NameError> for ImportError {
    fn from(e: names::NameError) -> Self {
        match e {
            names::NameError::Db(e) => ImportError::Db(e),
            // Names are checked (and looked up) before they are added.
            other => ImportError::Db(rusqlite::Error::ToSqlConversionFailure(other.into())),
        }
    }
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::NotZip => f.write_str("not a ZIP file"),
            ImportError::TooBig => f.write_str("the export unpacks to too much data"),
            ImportError::TooManyFiles => f.write_str("too many files in the archive"),
            ImportError::TooManyRows(n) => write!(f, "{n} has too many rows"),
            ImportError::TooManyColumns(n) => write!(f, "{n} has too many columns"),
            ImportError::UnsafeName(n) => write!(f, "a file name that is not allowed: {n:?}"),
            ImportError::DuplicateFile(n) => write!(f, "{n} is in the archive twice"),
            ImportError::MissingFile(n) => write!(f, "{n} is missing"),
            ImportError::MissingColumn(file, col) => write!(f, "{file} has no column {col}"),
            ImportError::NotUtf8(n) => write!(f, "{n} is not UTF-8"),
            ImportError::BadCsv { file, line } => write!(f, "{file}, line {line}: not CSV"),
            ImportError::BadValue { file, line, column } => {
                write!(
                    f,
                    "{file}, line {line}: {column} has a value that is not allowed"
                )
            }
            ImportError::TooManyTags { file, line } => write!(
                f,
                "{file}, line {line}: more than {} tags",
                solidtime::MAX_TAGS
            ),
            ImportError::UnknownPerson(id) => write!(f, "person {id} is not here"),
            ImportError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for ImportError {}

/// Who each solidtime member is here.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Mapping {
    /// The solidtime organisation whose entries are imported.
    pub organization: String,
    /// solidtime member id → Puffin user id; `None` = skip the member.
    pub members: HashMap<String, Option<i64>>,
}

/// How many of each kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Counts {
    pub clients: usize,
    pub projects: usize,
    pub tasks: usize,
    pub tags: usize,
    pub entries: usize,
}

/// What an import did (or, from [`preview`], would do).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ImportReport {
    /// Made new.
    pub created: Counts,
    /// Linked to one that was here with the same name.
    pub matched: Counts,
    /// Changed to what the export says (only entries are ever changed).
    pub updated: Counts,
    /// Entries imported before and the same in the export.
    pub unchanged: usize,
    /// Imported entries a person has changed here: left as they are.
    pub skipped_edited: usize,
    /// Imported entries a person deleted here: not made again.
    pub skipped_deleted: usize,
    /// Entries that were running when the export was made.
    pub skipped_running: usize,
    /// Entries of members who are not linked to a person.
    pub skipped_unmapped: usize,
    /// solidtime breaks (not work).
    pub skipped_breaks: usize,
    /// Entries whose end is not after their start, or longer than 24 hours.
    pub skipped_invalid: usize,
    /// Entries that end after today.
    pub skipped_future: usize,
    /// Imported entries whose member is now linked to another person: they
    /// stay with the person they were imported for.
    pub skipped_other_person: usize,
    /// New entries that overlap the person's own entries here, marked
    /// "possible duplicate".
    pub flagged_overlap: usize,
    /// Clients, projects, tasks or tags without a usable name: not made
    /// (their entries come without them).
    pub skipped_names: usize,
    /// Clients, projects, tasks or tags imported earlier and deleted here
    /// since: not made again (their entries come without them).
    #[serde(default)]
    pub skipped_deleted_items: usize,
}

impl ImportReport {
    /// Entries that were not imported, for whatever reason.
    pub fn skipped(&self) -> usize {
        self.skipped_edited
            + self.skipped_deleted
            + self.skipped_running
            + self.skipped_unmapped
            + self.skipped_breaks
            + self.skipped_invalid
            + self.skipped_future
            + self.skipped_other_person
    }
}

// ---------------------------------------------------------------------------
// Members and the mapping
// ---------------------------------------------------------------------------

/// A solidtime member as the mapping page lists them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberSummary {
    pub id: String,
    pub name: String,
    pub email: String,
    /// Work entries (not breaks).
    pub entries: usize,
    pub first: Option<Timestamp>,
    pub last: Option<Timestamp>,
}

/// Every member of the export with how many work entries they have and
/// when the first and the last start, in the order of `members.csv`.
pub fn member_summaries(bundle: &Bundle) -> Vec<MemberSummary> {
    let mut rows: Vec<MemberSummary> = bundle
        .members
        .iter()
        .map(|m| MemberSummary {
            id: m.id.clone(),
            name: m.name.clone(),
            email: m.email.clone(),
            entries: 0,
            first: None,
            last: None,
        })
        .collect();
    let index: HashMap<&str, usize> = bundle
        .members
        .iter()
        .enumerate()
        .map(|(i, m)| (m.id.as_str(), i))
        .collect();
    for e in bundle.entries.iter().filter(|e| !e.is_break) {
        let Some(&i) = e.member_id.as_deref().and_then(|m| index.get(m)) else {
            continue;
        };
        let row = &mut rows[i];
        row.entries += 1;
        row.first = Some(row.first.map_or(e.start, |f| f.min(e.start)));
        row.last = Some(row.last.map_or(e.start, |l| l.max(e.start)));
    }
    rows
}

/// The organisation to import: the export's own (`organizations.csv`), or
/// the one its entries name.
pub fn organization_of(bundle: &Bundle) -> String {
    bundle
        .organizations
        .first()
        .map(|o| o.id.clone())
        .or_else(|| {
            bundle
                .entries
                .iter()
                .find_map(|e| e.organization_id.clone())
        })
        .unwrap_or_default()
}

/// The mapping the page starts with: the person a member was linked to in
/// an earlier import, otherwise the active person whose user name is the
/// member's email (ignoring case), otherwise nobody. Users are never made.
pub fn default_mapping(
    conn: &Connection,
    org_id: i64,
    bundle: &Bundle,
) -> rusqlite::Result<Mapping> {
    let mut members = HashMap::new();
    for m in &bundle.members {
        let earlier: Option<i64> = conn
            .query_row(
                "SELECT u.id FROM import_map im JOIN users u ON u.id = im.local_id
                  WHERE im.org_id = ?1 AND im.source = ?2 AND im.kind = 'member'
                    AND im.external_id = ?3 AND u.active = 1",
                params![org_id, SOURCE, m.id],
                |r| r.get(0),
            )
            .optional()?;
        let by_email = || -> rusqlite::Result<Option<i64>> {
            let email = m.email.trim();
            if email.is_empty() {
                return Ok(None);
            }
            conn.query_row(
                "SELECT id FROM users WHERE active = 1 AND lower(username) = lower(?1)
                  ORDER BY id LIMIT 1",
                params![email],
                |r| r.get(0),
            )
            .optional()
        };
        let person = match earlier {
            Some(id) => Some(id),
            None => by_email()?,
        };
        // Only a person of this organisation can be linked here.
        let person = match person {
            Some(id) if !org::is_member_of(conn, id, org_id)? => None,
            other => other,
        };
        members.insert(m.id.clone(), person);
    }
    Ok(Mapping {
        organization: organization_of(bundle),
        members,
    })
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

/// The most entries written per write. The database's write lock is held
/// for one chunk at a time, so timers, zones and the webhooks go on during
/// an import.
pub const CHUNK: usize = 2_000;

/// A chunk also ends once it has held the write lock this long (a release
/// build writes about 2 000 entries in 100 ms).
const CHUNK_TIME: Duration = Duration::from_millis(300);

/// The pause between two chunks. A writer that waits for the lock tries
/// again at most every 100 ms (SQLite's busy handler), so a longer pause
/// lets it in instead of the next chunk.
const CHUNK_PAUSE: Duration = Duration::from_millis(120);

/// Imports `bundle` with `mapping` and logs the run in `imports` (with the
/// file's SHA-256 and the report). Returns the run's id and the report.
/// `now` is the app clock's time.
///
/// The links of the members and the clients, tags, projects and tasks are
/// one write; the entries follow in writes of [`CHUNK`]. Each entry is
/// decided inside the write that stores it, so what changed here in the
/// meantime is respected. Should a write fail half-way, the chunks before it
/// are kept; importing the same file again completes the import (it is
/// idempotent).
pub fn apply(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    bundle: &Bundle,
    mapping: &Mapping,
) -> Result<(i64, ImportReport), ImportError> {
    let now = whole_second(now);
    let w = Writer {
        conn,
        now,
        actor,
        org_id,
    };
    let mut report = ImportReport::default();
    let ids = write(conn, || -> Result<Resolver, ImportError> {
        members(conn, org_id, mapping, true)?;
        let catalog = plan_catalog(conn, org_id, bundle)?;
        catalog.tally(&mut report);
        w.make_catalog(bundle, &catalog)
    })?;
    let end_of_today = end_of_today(conn, now)?;
    let mut rest = bundle.entries.as_slice();
    while !rest.is_empty() {
        let done = write(conn, || -> Result<usize, ImportError> {
            let started = Instant::now();
            // A person whose data was deleted since the last chunk lost
            // their member link: their entries are not imported.
            let mapping = live_links(conn, org_id, mapping)?;
            let mut n = 0;
            for e in rest {
                if n == CHUNK || (n > 0 && started.elapsed() >= CHUNK_TIME) {
                    break;
                }
                let step = decide(conn, org_id, e, &mapping, &ids, end_of_today)?;
                step.tally(&mut report);
                w.store(&e.id, step)?;
                n += 1;
            }
            Ok(n)
        })?;
        rest = &rest[done..];
        if !rest.is_empty() {
            std::thread::sleep(CHUNK_PAUSE);
        }
    }
    let summary = serde_json::to_string(&report)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
    let run = write(conn, || -> rusqlite::Result<i64> {
        conn.execute(
            "INSERT INTO imports (org_id, kind, started_by, started_at, finished_at,
                                  file_sha256, status, summary_json)
             VALUES (?1, 'solidtime', ?2, ?3, ?3, ?4, 'done', ?5)",
            params![
                org_id,
                actor.user_id(),
                ts(now),
                bundle.file_sha256,
                summary
            ],
        )?;
        Ok(conn.last_insert_rowid())
    })?;
    Ok((run, report))
}

/// What [`apply`] would do, without writing anything and without taking
/// the database's write lock: the same decisions, made from what is here
/// now.
pub fn preview(
    conn: &Connection,
    now: Timestamp,
    org_id: i64,
    bundle: &Bundle,
    mapping: &Mapping,
) -> Result<ImportReport, ImportError> {
    let now = whole_second(now);
    let mut report = ImportReport::default();
    members(conn, org_id, mapping, false)?;
    let catalog = plan_catalog(conn, org_id, bundle)?;
    catalog.tally(&mut report);
    let ids = catalog.resolver();
    let end_of_today = end_of_today(conn, now)?;
    for e in &bundle.entries {
        decide(conn, org_id, e, mapping, &ids, end_of_today)?.tally(&mut report);
    }
    Ok(report)
}

/// The end of the local day `now` is in: entries may end at the latest
/// there, as a person's own may.
fn end_of_today(conn: &Connection, now: Timestamp) -> rusqlite::Result<Timestamp> {
    let tz = period::tz_from_name(&org::timezone(conn)?);
    Ok(period::day_bounds(period::local_date(now, &tz), &tz).1)
}

/// Logs an import that failed. Chunks written before the failure are kept;
/// importing the same file again completes the import.
pub fn record_failure(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    file_sha256: &str,
    error: &str,
) -> rusqlite::Result<()> {
    write(conn, || {
        conn.execute(
            "INSERT INTO imports (org_id, kind, started_by, started_at, finished_at,
                                  file_sha256, status, summary_json)
             VALUES (?1, 'solidtime', ?2, ?3, ?3, ?4, 'failed', ?5)",
            params![
                org_id,
                actor.user_id(),
                ts(whole_second(now)),
                file_sha256,
                json!({ "error": error }).to_string()
            ],
        )?;
        Ok(())
    })
}

/// A finished import in the log.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportRun {
    pub id: i64,
    pub started_by: Option<i64>,
    pub at: Timestamp,
    pub file_sha256: String,
    pub done: bool,
    /// `None` for a failed import.
    pub report: Option<ImportReport>,
}

fn run_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ImportRun> {
    let status: String = r.get(4)?;
    let summary: String = r.get(5)?;
    Ok(ImportRun {
        id: r.get(0)?,
        started_by: r.get(1)?,
        at: parse_ts_at(&r.get::<_, String>(2)?, 2)?,
        file_sha256: r.get(3)?,
        done: status == "done",
        report: serde_json::from_str(&summary).ok(),
    })
}

const RUN_SELECT: &str = "SELECT id, started_by, started_at, file_sha256, status, summary_json
                            FROM imports";

/// An import of the organisation by its id.
pub fn get_run(conn: &Connection, org_id: i64, id: i64) -> rusqlite::Result<Option<ImportRun>> {
    conn.query_row(
        &format!("{RUN_SELECT} WHERE id = ?1 AND org_id = ?2"),
        params![id, org_id],
        run_row,
    )
    .optional()
}

/// The organisation's latest imports, newest first.
pub fn recent_runs(conn: &Connection, org_id: i64, limit: i64) -> rusqlite::Result<Vec<ImportRun>> {
    let mut stmt = conn.prepare(&format!(
        "{RUN_SELECT} WHERE org_id = ?1 ORDER BY id DESC LIMIT ?2"
    ))?;
    stmt.query_map(params![org_id, limit], run_row)?.collect()
}

/// When this very file was last imported, if it was.
pub fn imported_before(
    conn: &Connection,
    org_id: i64,
    file_sha256: &str,
) -> rusqlite::Result<Option<Timestamp>> {
    let at: Option<String> = conn
        .query_row(
            "SELECT started_at FROM imports
              WHERE org_id = ?1 AND file_sha256 = ?2 AND status = 'done'
              ORDER BY id DESC LIMIT 1",
            params![org_id, file_sha256],
            |r| r.get(0),
        )
        .optional()?;
    at.map(|s| parse_ts_at(&s, 0)).transpose()
}

/// Checks that every member is linked to an active person of the
/// organisation; with
/// `keep`, also remembers the links for the next import (and forgets the
/// link of a member who is skipped now).
fn members(
    conn: &Connection,
    org_id: i64,
    mapping: &Mapping,
    keep: bool,
) -> Result<(), ImportError> {
    let mut links: Vec<(&String, &Option<i64>)> = mapping.members.iter().collect();
    links.sort();
    for (member, person) in links {
        match person {
            Some(user) => {
                let active: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM users WHERE id = ?1 AND active = 1)",
                    params![user],
                    |r| r.get(0),
                )?;
                // A person of another organisation is not linkable here.
                if !active || !org::is_member_of(conn, *user, org_id)? {
                    return Err(ImportError::UnknownPerson(*user));
                }
                if keep {
                    org::ensure_member(conn, *user)?;
                    remember(conn, org_id, "member", member, *user)?;
                }
            }
            None if keep => {
                conn.execute(
                    "DELETE FROM import_map
                      WHERE org_id = ?1 AND source = ?2 AND kind = 'member' AND external_id = ?3",
                    params![org_id, SOURCE, member],
                )?;
            }
            None => {}
        }
    }
    Ok(())
}

/// `mapping` with only the member links that are still stored: deleting a
/// person's data removes their links (`privacy::delete_person_data`), so an
/// import that is running then skips the rest of their entries.
fn live_links(conn: &Connection, org_id: i64, mapping: &Mapping) -> rusqlite::Result<Mapping> {
    let mut live = mapping.clone();
    for (member, person) in live.members.iter_mut() {
        if let Some(user) = *person
            && mapped(conn, org_id, "member", member)? != Some(user)
        {
            *person = None;
        }
    }
    Ok(live)
}

/// The Puffin id an earlier import gave the solidtime `kind` `id`.
fn mapped(conn: &Connection, org_id: i64, kind: &str, id: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT local_id FROM import_map
          WHERE org_id = ?1 AND source = ?2 AND kind = ?3 AND external_id = ?4",
        params![org_id, SOURCE, kind, id],
        |r| r.get(0),
    )
    .optional()
}

fn remember(
    conn: &Connection,
    org_id: i64,
    kind: &str,
    id: &str,
    local: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO import_map (org_id, source, kind, external_id, local_id)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (org_id, source, kind, external_id) DO UPDATE SET local_id = excluded.local_id",
        params![org_id, SOURCE, kind, id, local],
    )?;
    Ok(())
}

/// Whether a row with `id` of the organisation is still here; `sql` takes
/// the id and the organisation.
fn still_here(conn: &Connection, sql: &str, id: i64, org_id: i64) -> rusqlite::Result<bool> {
    conn.query_row(sql, params![id, org_id], |r| r.get(0))
}

// ---------------------------------------------------------------------------
// Clients, tags, projects and tasks
// ---------------------------------------------------------------------------

/// What the import does with one client, tag, project or task.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// Linked by an earlier import, and still here.
    Keep(i64),
    /// Linked now to one here with the same name (a project: and the same
    /// client; a task: in the same project).
    Match(i64),
    /// Made now.
    Create,
    /// Linked now to the one made earlier in this run from the solidtime id
    /// given (the same name, client or project).
    SameAs(String),
    /// Linked by an earlier import and deleted here since: never made again.
    Deleted,
    /// No usable name: not made.
    BadName,
    /// A task whose project is not here: not made.
    NoPlace,
}

impl Step {
    fn count(
        &self,
        created: &mut usize,
        matched: &mut usize,
        report_skips: (&mut usize, &mut usize),
    ) {
        let (deleted, bad) = report_skips;
        match self {
            Step::Match(_) | Step::SameAs(_) => *matched += 1,
            Step::Create => *created += 1,
            Step::Deleted => *deleted += 1,
            Step::BadName => *bad += 1,
            Step::Keep(_) | Step::NoPlace => {}
        }
    }
}

/// The parent of a project (its client) or of a task (its project) while
/// the import is planned.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Parent {
    None,
    Here(i64),
    /// Made by this import from the solidtime id given.
    New(String),
}

/// The steps for the export's clients, tags, projects and tasks, in the
/// export's order.
struct Catalog {
    clients: Vec<(String, Step)>,
    tags: Vec<(String, Step)>,
    projects: Vec<(String, Step)>,
    tasks: Vec<(String, Step)>,
}

/// Where something of the export is here: already, or made by this import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Ref {
    Here(i64),
    /// Made by this import (not yet, in a preview).
    New,
}

/// The export's projects, tasks and tags as they are here.
struct Resolver {
    projects: HashMap<String, Ref>,
    tasks: HashMap<String, Ref>,
    tags: HashMap<String, Ref>,
}

impl Catalog {
    fn tally(&self, r: &mut ImportReport) {
        for (_, s) in &self.clients {
            s.count(
                &mut r.created.clients,
                &mut r.matched.clients,
                (&mut r.skipped_deleted_items, &mut r.skipped_names),
            );
        }
        for (_, s) in &self.tags {
            s.count(
                &mut r.created.tags,
                &mut r.matched.tags,
                (&mut r.skipped_deleted_items, &mut r.skipped_names),
            );
        }
        for (_, s) in &self.projects {
            s.count(
                &mut r.created.projects,
                &mut r.matched.projects,
                (&mut r.skipped_deleted_items, &mut r.skipped_names),
            );
        }
        for (_, s) in &self.tasks {
            s.count(
                &mut r.created.tasks,
                &mut r.matched.tasks,
                (&mut r.skipped_deleted_items, &mut r.skipped_names),
            );
        }
    }

    /// The references a preview works with (nothing is made).
    fn resolver(&self) -> Resolver {
        fn refs(steps: &[(String, Step)]) -> HashMap<String, Ref> {
            steps
                .iter()
                .filter_map(|(id, s)| match s {
                    Step::Keep(local) | Step::Match(local) => Some((id.clone(), Ref::Here(*local))),
                    Step::Create | Step::SameAs(_) => Some((id.clone(), Ref::New)),
                    Step::Deleted | Step::BadName | Step::NoPlace => None,
                })
                .collect()
        }
        Resolver {
            projects: refs(&self.projects),
            tasks: refs(&self.tasks),
            tags: refs(&self.tags),
        }
    }
}

/// The parent a step stands for, for the ones after it.
fn parent_of(id: &str, step: Option<&Step>) -> Parent {
    match step {
        Some(Step::Keep(local) | Step::Match(local)) => Parent::Here(*local),
        Some(Step::Create) => Parent::New(id.to_string()),
        Some(Step::SameAs(first)) => Parent::New(first.clone()),
        _ => Parent::None,
    }
}

/// Plans clients or tags (`table` is `clients` or `tags`): names are unique
/// per organisation by their key.
fn plan_named<'a>(
    conn: &Connection,
    org_id: i64,
    kind: &str,
    table: &str,
    items: impl Iterator<Item = (&'a str, &'a str)>,
) -> rusqlite::Result<Vec<(String, Step)>> {
    let mut steps = Vec::new();
    let mut new_keys: HashMap<String, String> = HashMap::new();
    for (id, name) in items {
        let step = if let Some(local) = mapped(conn, org_id, kind, id)? {
            let sql =
                format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE id = ?1 AND org_id = ?2)");
            if still_here(conn, &sql, local, org_id)? {
                Step::Keep(local)
            } else {
                Step::Deleted
            }
        } else {
            match names::checked(name) {
                Err(_) => Step::BadName,
                Ok((_, key)) => {
                    let found: Option<i64> = conn
                        .query_row(
                            &format!("SELECT id FROM {table} WHERE org_id = ?1 AND name_key = ?2"),
                            params![org_id, key],
                            |r| r.get(0),
                        )
                        .optional()?;
                    match (found, new_keys.get(&key)) {
                        (Some(local), _) => Step::Match(local),
                        (None, Some(first)) => Step::SameAs(first.clone()),
                        (None, None) => {
                            new_keys.insert(key, id.to_string());
                            Step::Create
                        }
                    }
                }
            }
        };
        steps.push((id.to_string(), step));
    }
    Ok(steps)
}

/// A usable project or task name: trimmed, not empty, not too long.
fn usable(name: &str) -> Option<&str> {
    let name = name.trim();
    (!name.is_empty() && name.chars().count() <= projects::MAX_NAME_CHARS).then_some(name)
}

/// Decides, without writing, what happens to every client, tag, project and
/// task of the export.
fn plan_catalog(conn: &Connection, org_id: i64, bundle: &Bundle) -> rusqlite::Result<Catalog> {
    let clients = plan_named(
        conn,
        org_id,
        "client",
        "clients",
        bundle
            .clients
            .iter()
            .map(|c| (c.id.as_str(), c.name.as_str())),
    )?;
    let tags = plan_named(
        conn,
        org_id,
        "tag",
        "tags",
        bundle.tags.iter().map(|t| (t.id.as_str(), t.name.as_str())),
    )?;
    let client_steps: HashMap<&str, &Step> =
        clients.iter().map(|(id, s)| (id.as_str(), s)).collect();

    // Projects: by name key and client. The same name under another client
    // (or without one) is another project.
    let here: Vec<(String, Option<i64>, i64)> = projects::list(conn, org_id, true)?
        .into_iter()
        .map(|p| (names::key(&p.name), p.client_id, p.id))
        .collect();
    let mut new_projects: HashMap<(String, Parent), String> = HashMap::new();
    let mut project_steps = Vec::new();
    for p in &bundle.projects {
        let step = if let Some(local) = mapped(conn, org_id, "project", &p.id)? {
            if still_here(
                conn,
                "SELECT EXISTS (SELECT 1 FROM projects WHERE id = ?1 AND org_id = ?2)",
                local,
                org_id,
            )? {
                Step::Keep(local)
            } else {
                Step::Deleted
            }
        } else if let Some(name) = usable(&p.name) {
            let key = names::key(name);
            let parent = match &p.client_id {
                None => Parent::None,
                Some(c) => parent_of(c, client_steps.get(c.as_str()).copied()),
            };
            let found = match &parent {
                Parent::None => here.iter().find(|(k, c, _)| *k == key && c.is_none()),
                Parent::Here(client) => here
                    .iter()
                    .find(|(k, c, _)| *k == key && *c == Some(*client)),
                Parent::New(_) => None,
            }
            .map(|(_, _, id)| *id);
            match found {
                Some(local) => Step::Match(local),
                None => match new_projects.get(&(key.clone(), parent.clone())) {
                    Some(first) => Step::SameAs(first.clone()),
                    None => {
                        new_projects.insert((key, parent), p.id.clone());
                        Step::Create
                    }
                },
            }
        } else {
            Step::BadName
        };
        project_steps.push((p.id.clone(), step));
    }

    // Tasks: by name key within their project.
    let project_by_id: HashMap<&str, &Step> = project_steps
        .iter()
        .map(|(id, s)| (id.as_str(), s))
        .collect();
    let mut new_tasks: HashMap<(String, Parent), String> = HashMap::new();
    let mut task_steps = Vec::new();
    for t in &bundle.tasks {
        let step = if let Some(local) = mapped(conn, org_id, "task", &t.id)? {
            if still_here(
                conn,
                "SELECT EXISTS (SELECT 1 FROM tasks t JOIN projects p ON p.id = t.project_id
                                 WHERE t.id = ?1 AND p.org_id = ?2)",
                local,
                org_id,
            )? {
                Step::Keep(local)
            } else {
                Step::Deleted
            }
        } else {
            let parent = match &t.project_id {
                None => Parent::None,
                Some(p) => parent_of(p, project_by_id.get(p.as_str()).copied()),
            };
            match (&parent, usable(&t.name)) {
                (Parent::None, _) => Step::NoPlace,
                (_, None) => Step::BadName,
                (_, Some(name)) => {
                    let key = names::key(name);
                    let found = match &parent {
                        Parent::Here(project) => {
                            let names_here: Vec<(i64, String)> = conn
                                .prepare(
                                    "SELECT id, name FROM tasks WHERE project_id = ?1 ORDER BY id",
                                )?
                                .query_map(params![project], |r| Ok((r.get(0)?, r.get(1)?)))?
                                .collect::<rusqlite::Result<_>>()?;
                            names_here
                                .into_iter()
                                .find(|(_, n)| names::key(n) == key)
                                .map(|(id, _)| id)
                        }
                        _ => None,
                    };
                    match found {
                        Some(local) => Step::Match(local),
                        None => match new_tasks.get(&(key.clone(), parent.clone())) {
                            Some(first) => Step::SameAs(first.clone()),
                            None => {
                                new_tasks.insert((key, parent), t.id.clone());
                                Step::Create
                            }
                        },
                    }
                }
            }
        };
        task_steps.push((t.id.clone(), step));
    }
    Ok(Catalog {
        clients,
        tags,
        projects: project_steps,
        tasks: task_steps,
    })
}

/// Writes for one import: the app clock's time and the administrator.
struct Writer<'a> {
    conn: &'a Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
}

impl Writer<'_> {
    /// Carries out the catalog's steps (inside the caller's write) and
    /// returns where everything is now.
    fn make_catalog(&self, bundle: &Bundle, catalog: &Catalog) -> Result<Resolver, ImportError> {
        let (conn, org_id) = (self.conn, self.org_id);
        let mut clients_here: HashMap<String, i64> = HashMap::new();
        for (c, (id, step)) in bundle.clients.iter().zip(&catalog.clients) {
            let local = match step {
                Step::Keep(local) => Some(*local),
                Step::Match(local) => Some(*local),
                Step::Create => {
                    let (name, _) = names::checked(&c.name)?;
                    let local = clients::insert(conn, self.now, self.actor, org_id, &name)?;
                    if c.archived {
                        clients::set_archived(conn, self.now, self.actor, org_id, local, true)?;
                    }
                    Some(local)
                }
                Step::SameAs(first) => clients_here.get(first).copied(),
                Step::Deleted | Step::BadName | Step::NoPlace => None,
            };
            if let Some(local) = local {
                if !matches!(step, Step::Keep(_)) {
                    remember(conn, org_id, "client", id, local)?;
                }
                clients_here.insert(id.clone(), local);
            }
        }
        let mut tags_here: HashMap<String, i64> = HashMap::new();
        for (t, (id, step)) in bundle.tags.iter().zip(&catalog.tags) {
            let local = match step {
                Step::Keep(local) | Step::Match(local) => Some(*local),
                Step::Create => {
                    let (name, _) = names::checked(&t.name)?;
                    Some(tags::insert(conn, self.now, self.actor, org_id, &name)?)
                }
                Step::SameAs(first) => tags_here.get(first).copied(),
                Step::Deleted | Step::BadName | Step::NoPlace => None,
            };
            if let Some(local) = local {
                if !matches!(step, Step::Keep(_)) {
                    remember(conn, org_id, "tag", id, local)?;
                }
                tags_here.insert(id.clone(), local);
            }
        }
        let mut projects_here: HashMap<String, i64> = HashMap::new();
        for (p, (id, step)) in bundle.projects.iter().zip(&catalog.projects) {
            let local = match step {
                Step::Keep(local) | Step::Match(local) => Some(*local),
                Step::Create => {
                    let client = p
                        .client_id
                        .as_ref()
                        .and_then(|c| clients_here.get(c))
                        .copied();
                    let name = usable(&p.name).unwrap_or_default();
                    Some(self.insert_project(p, name, client)?)
                }
                Step::SameAs(first) => projects_here.get(first).copied(),
                Step::Deleted | Step::BadName | Step::NoPlace => None,
            };
            if let Some(local) = local {
                if !matches!(step, Step::Keep(_)) {
                    remember(conn, org_id, "project", id, local)?;
                }
                projects_here.insert(id.clone(), local);
            }
        }
        let mut tasks_here: HashMap<String, i64> = HashMap::new();
        for (t, (id, step)) in bundle.tasks.iter().zip(&catalog.tasks) {
            let local = match step {
                Step::Keep(local) | Step::Match(local) => Some(*local),
                Step::Create => {
                    let project = t
                        .project_id
                        .as_ref()
                        .and_then(|p| projects_here.get(p))
                        .copied();
                    match project {
                        Some(project) => {
                            conn.execute(
                                "INSERT INTO tasks (project_id, name, done) VALUES (?1, ?2, ?3)",
                                params![project, usable(&t.name).unwrap_or_default(), t.done],
                            )?;
                            Some(conn.last_insert_rowid())
                        }
                        None => None,
                    }
                }
                Step::SameAs(first) => tasks_here.get(first).copied(),
                Step::Deleted | Step::BadName | Step::NoPlace => None,
            };
            if let Some(local) = local {
                if !matches!(step, Step::Keep(_)) {
                    remember(conn, org_id, "task", id, local)?;
                }
                tasks_here.insert(id.clone(), local);
            }
        }
        let refs = |m: HashMap<String, i64>| -> HashMap<String, Ref> {
            m.into_iter().map(|(k, v)| (k, Ref::Here(v))).collect()
        };
        Ok(Resolver {
            projects: refs(projects_here),
            tasks: refs(tasks_here),
            tags: refs(tags_here),
        })
    }

    /// A new project from solidtime: it counts toward the weekly target, as
    /// every new project does.
    fn insert_project(
        &self,
        p: &solidtime::SProject,
        name: &str,
        client: Option<i64>,
    ) -> rusqlite::Result<i64> {
        let color = color_of(&p.color);
        self.conn.execute(
            "INSERT INTO projects
                 (org_id, client_id, name, color, counts_toward_target, archived,
                  billable_default, billable_rate_cents, estimated_s, created_by, created_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                self.org_id,
                client,
                name,
                color,
                p.archived,
                p.is_billable,
                p.billable_rate,
                p.estimated_time,
                self.actor.user_id(),
                ts(self.now),
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        record_at(
            self.conn,
            self.org_id,
            self.now,
            self.actor,
            None,
            Subject::Project(id),
            "import",
            None,
            Some(&json!({
                "name": name,
                "color": color,
                "client_id": client,
                "counts_toward_target": true,
                "archived": p.archived,
                "billable_default": p.is_billable,
                "billable_rate_cents": p.billable_rate,
                "external_id": p.id,
            })),
        )?;
        Ok(id)
    }

    /// Carries out one entry's step (inside the caller's write).
    fn store(&self, external_id: &str, step: EntryStep) -> Result<(), ImportError> {
        match step {
            EntryStep::Skip(_) | EntryStep::Unchanged => Ok(()),
            EntryStep::Insert { row, overlap } => self.insert_entry(external_id, &row, overlap),
            EntryStep::Update(u) => {
                self.update_entry(external_id, u.id, &u.before, &u.stored, &u.row, u.flag)
            }
        }
    }

    /// A new entry. `created_by` is the administrator who imported it, but
    /// `updated_by` stays empty (the system): an import is not a change by
    /// another person, so the timesheet shows no "changed by".
    fn insert_entry(&self, external_id: &str, row: &Row, overlap: bool) -> Result<(), ImportError> {
        let (status, reason) = if overlap {
            (Status::NeedsReview, Some(ReviewReason::PossibleDuplicate))
        } else {
            (Status::Ok, None)
        };
        self.conn
            .prepare_cached(
                "INSERT INTO time_entries
                 (org_id, user_id, project_id, task_id, description, start_at, end_at, source,
                  status, review_reason, billable, billable_rate_cents, external_source,
                  external_id, created_by, updated_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, NULL,
                     ?16, ?16)",
            )?
            .execute(params![
                self.org_id,
                row.user,
                row.project_id(),
                row.task_id(),
                row.description,
                ts(row.start),
                ts(row.end),
                Source::Import.as_str(),
                status.as_str(),
                reason.map(|r| r.as_str()),
                row.billable,
                row.rate,
                SOURCE,
                external_id,
                self.actor.user_id(),
                ts(self.now),
            ])?;
        let id = self.conn.last_insert_rowid();
        if !row.tags.is_empty() {
            set_tags(self.conn, id, &row.tag_ids())?;
        }
        let created = entries::get(self.conn, self.org_id, id)?
            .ok_or(ImportError::Db(rusqlite::Error::QueryReturnedNoRows))?;
        entries::audit(
            self.conn,
            self.now,
            self.actor,
            &created,
            "import",
            None,
            Some(&snapshot(&created, row, external_id)),
        )?;
        Ok(())
    }

    /// An entry that changed in solidtime and that nobody touched here.
    fn update_entry(
        &self,
        external_id: &str,
        id: i64,
        before: &Entry,
        stored: &Row,
        row: &Row,
        flag: bool,
    ) -> Result<(), ImportError> {
        self.conn.execute(
            "UPDATE time_entries
                SET project_id = ?2, task_id = ?3, description = ?4, start_at = ?5, end_at = ?6,
                    billable = ?7, billable_rate_cents = ?8, updated_by = NULL, updated_at = ?9
              WHERE id = ?1",
            params![
                id,
                row.project_id(),
                row.task_id(),
                row.description,
                ts(row.start),
                ts(row.end),
                row.billable,
                row.rate,
                ts(self.now),
            ],
        )?;
        if flag {
            self.conn.execute(
                "UPDATE time_entries SET status = 'needs_review', review_reason = 'possible_duplicate'
                  WHERE id = ?1 AND status = 'ok'",
                params![id],
            )?;
        }
        set_tags(self.conn, id, &row.tag_ids())?;
        let after = entries::get(self.conn, self.org_id, id)?
            .ok_or(ImportError::Db(rusqlite::Error::QueryReturnedNoRows))?;
        entries::audit(
            self.conn,
            self.now,
            self.actor,
            &after,
            "import_update",
            Some(&snapshot(before, stored, external_id)),
            Some(&snapshot(&after, row, external_id)),
        )?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Entries
// ---------------------------------------------------------------------------

/// Why an entry is not imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Skip {
    Break,
    Running,
    Unmapped,
    Invalid,
    Future,
    Deleted,
    OtherPerson,
    Edited,
}

/// An entry that changed in solidtime and that nobody touched here.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Update {
    id: i64,
    before: Entry,
    stored: Row,
    row: Row,
    /// Its new times overlap the person's own entries.
    flag: bool,
}

/// What the import does with one entry.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryStep {
    Skip(Skip),
    Insert {
        row: Row,
        /// It overlaps the person's own entries: "possible duplicate".
        overlap: bool,
    },
    Update(Box<Update>),
    Unchanged,
}

impl EntryStep {
    fn tally(&self, r: &mut ImportReport) {
        match self {
            EntryStep::Skip(why) => {
                let n = match why {
                    Skip::Break => &mut r.skipped_breaks,
                    Skip::Running => &mut r.skipped_running,
                    Skip::Unmapped => &mut r.skipped_unmapped,
                    Skip::Invalid => &mut r.skipped_invalid,
                    Skip::Future => &mut r.skipped_future,
                    Skip::Deleted => &mut r.skipped_deleted,
                    Skip::OtherPerson => &mut r.skipped_other_person,
                    Skip::Edited => &mut r.skipped_edited,
                };
                *n += 1;
            }
            EntryStep::Insert { overlap, .. } => {
                r.created.entries += 1;
                r.flagged_overlap += usize::from(*overlap);
            }
            EntryStep::Update(u) => {
                r.updated.entries += 1;
                r.flagged_overlap += usize::from(u.flag);
            }
            EntryStep::Unchanged => r.unchanged += 1,
        }
    }
}

/// An entry as the import stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    user: i64,
    project: Option<Ref>,
    task: Option<Ref>,
    description: String,
    start: Timestamp,
    end: Timestamp,
    billable: bool,
    rate: Option<i64>,
    /// Sorted, no repeats.
    tags: Vec<Ref>,
}

impl Row {
    fn here(r: Option<Ref>) -> Option<i64> {
        match r {
            Some(Ref::Here(id)) => Some(id),
            _ => None,
        }
    }

    fn project_id(&self) -> Option<i64> {
        Self::here(self.project)
    }

    fn task_id(&self) -> Option<i64> {
        Self::here(self.task)
    }

    fn tag_ids(&self) -> Vec<i64> {
        self.tags
            .iter()
            .filter_map(|t| Self::here(Some(*t)))
            .collect()
    }
}

/// Decides, without writing, what happens to one entry.
fn decide(
    conn: &Connection,
    org_id: i64,
    e: &solidtime::SEntry,
    mapping: &Mapping,
    ids: &Resolver,
    end_of_today: Timestamp,
) -> rusqlite::Result<EntryStep> {
    let other_org = e
        .organization_id
        .as_ref()
        .is_some_and(|o| !mapping.organization.is_empty() && *o != mapping.organization);
    if e.is_break {
        return Ok(EntryStep::Skip(Skip::Break));
    }
    let Some(end) = e.end else {
        return Ok(EntryStep::Skip(Skip::Running));
    };
    let person = e
        .member_id
        .as_ref()
        .and_then(|m| mapping.members.get(m).copied().flatten());
    let Some(user) = person.filter(|_| !other_org) else {
        return Ok(EntryStep::Skip(Skip::Unmapped));
    };
    let (start, end) = (whole_second(e.start), whole_second(end));
    if end <= start || end.as_second() - start.as_second() > MAX_ENTRY_SECONDS {
        return Ok(EntryStep::Skip(Skip::Invalid));
    }
    if end > end_of_today {
        return Ok(EntryStep::Skip(Skip::Future));
    }
    let mut tags: Vec<Ref> = e
        .tags
        .iter()
        .filter_map(|t| ids.tags.get(t).copied())
        .collect();
    tags.sort_unstable();
    tags.dedup();
    let row = Row {
        user,
        project: e
            .project_id
            .as_ref()
            .and_then(|p| ids.projects.get(p))
            .copied(),
        task: e.task_id.as_ref().and_then(|t| ids.tasks.get(t)).copied(),
        description: e
            .description
            .trim()
            .chars()
            .take(MAX_DESCRIPTION_CHARS)
            .collect(),
        start,
        end,
        billable: e.billable,
        rate: e.billable_rate,
        tags,
    };
    let existing: Option<i64> = conn
        .prepare_cached(
            "SELECT id FROM time_entries
              WHERE org_id = ?1 AND external_source = ?2 AND external_id = ?3",
        )?
        .query_row(params![org_id, SOURCE, e.id], |r| r.get(0))
        .optional()?;
    let Some(id) = existing else {
        let deleted: bool = conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM import_tombstones
                             WHERE org_id = ?1 AND source = ?2 AND external_id = ?3)",
            )?
            .query_row(params![org_id, SOURCE, e.id], |r| r.get(0))?;
        if deleted {
            return Ok(EntryStep::Skip(Skip::Deleted));
        }
        let overlap = overlaps(conn, org_id, user, start, end)?;
        return Ok(EntryStep::Insert { row, overlap });
    };
    let Some(before) = entries::get(conn, org_id, id)? else {
        return Ok(EntryStep::Skip(Skip::Deleted));
    };
    if before.user_id != user {
        return Ok(EntryStep::Skip(Skip::OtherPerson));
    }
    if edited_here(conn, &before)? {
        return Ok(EntryStep::Skip(Skip::Edited));
    }
    let stored = stored(conn, &before)?;
    if stored == row {
        return Ok(EntryStep::Unchanged);
    }
    let moved = stored.start != row.start || stored.end != row.end;
    let flag = moved && before.status == Status::Ok && overlaps(conn, org_id, user, start, end)?;
    Ok(EntryStep::Update(Box::new(Update {
        id,
        before,
        stored,
        row,
        flag,
    })))
}

/// Whether `start`–`end` overlaps one of the person's own entries here (not
/// imported ones). Entries are at most 24 hours long, so only entries that
/// start less than that before `start` can reach it, and the running entry
/// (at most one) is checked on its own: both use an index.
fn overlaps(
    conn: &Connection,
    org_id: i64,
    user: i64,
    start: Timestamp,
    end: Timestamp,
) -> rusqlite::Result<bool> {
    let earliest = Timestamp::from_second(start.as_second() - MAX_ENTRY_SECONDS).unwrap_or(start);
    let finished: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM time_entries
                             WHERE user_id = ?2 AND start_at > ?5 AND start_at < ?4
                               AND end_at > ?3 AND org_id = ?1 AND source <> 'import')",
        )?
        .query_row(
            params![org_id, user, ts(start), ts(end), ts(earliest)],
            |r| r.get(0),
        )?;
    if finished {
        return Ok(true);
    }
    // The running entry, through its own (partial) index.
    let running: Option<String> = conn
        .prepare_cached(
            "SELECT start_at FROM time_entries
              WHERE user_id = ?1 AND end_at IS NULL AND org_id = ?2 AND source <> 'import'",
        )?
        .query_row(params![user, org_id], |r| r.get(0))
        .optional()?;
    Ok(running.is_some_and(|s| s < ts(end)))
}

/// Whether a person has touched an imported entry here: taken it over,
/// changed anything (an audit row by a person that is not an import, an
/// approval included), or added a break.
fn edited_here(conn: &Connection, e: &Entry) -> rusqlite::Result<bool> {
    if e.locked {
        return Ok(true);
    }
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM audit_log
                         WHERE subject_kind = 'entry' AND subject_id = ?1
                           AND actor_user_id IS NOT NULL
                           AND action NOT IN ('import', 'import_update'))
             OR EXISTS (SELECT 1 FROM breaks WHERE entry_id = ?1)",
        params![e.id],
        |r| r.get(0),
    )
}

/// The imported fields of an entry as they are stored.
fn stored(conn: &Connection, e: &Entry) -> rusqlite::Result<Row> {
    let (billable, rate): (bool, Option<i64>) = conn.query_row(
        "SELECT billable, billable_rate_cents FROM time_entries WHERE id = ?1",
        params![e.id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(Row {
        user: e.user_id,
        project: e.project_id.map(Ref::Here),
        task: e.task_id.map(Ref::Here),
        description: e.description.clone(),
        start: e.start,
        end: e.end.unwrap_or(e.start),
        billable,
        rate,
        tags: entries::tag_ids(conn, e.id)?
            .into_iter()
            .map(Ref::Here)
            .collect(),
    })
}

fn set_tags(conn: &Connection, entry_id: i64, tag_ids: &[i64]) -> rusqlite::Result<()> {
    let have: HashSet<i64> = entries::tag_ids(conn, entry_id)?.into_iter().collect();
    let want: HashSet<i64> = tag_ids.iter().copied().collect();
    for gone in have.difference(&want) {
        conn.execute(
            "DELETE FROM entry_tags WHERE entry_id = ?1 AND tag_id = ?2",
            params![entry_id, gone],
        )?;
    }
    for new in want.difference(&have) {
        conn.execute(
            "INSERT INTO entry_tags (entry_id, tag_id) VALUES (?1, ?2)",
            params![entry_id, new],
        )?;
    }
    Ok(())
}

/// The audit snapshot of an imported entry: the entry's usual fields and
/// what only an import sets.
fn snapshot(e: &Entry, row: &Row, external_id: &str) -> serde_json::Value {
    let mut snap = entries::snapshot(e, &row.tag_ids());
    snap["task_id"] = json!(row.task_id());
    snap["billable"] = json!(row.billable);
    snap["billable_rate_cents"] = json!(row.rate);
    snap["external_source"] = json!(SOURCE);
    snap["external_id"] = json!(external_id);
    snap
}

// ---------------------------------------------------------------------------
// Colours
// ---------------------------------------------------------------------------

/// The project colour closest to a solidtime colour (`#rrggbb`): grey ones
/// are slate, the others go by their hue. Anything else is the default.
pub fn color_of(hex: &str) -> &'static str {
    let h = hex.trim().trim_start_matches('#');
    if h.len() != 6 || !h.is_ascii() {
        return DEFAULT_COLOR;
    }
    let channel = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok().map(f64::from);
    let (Some(r), Some(g), Some(b)) = (channel(0), channel(2), channel(4)) else {
        return DEFAULT_COLOR;
    };
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let delta = max - min;
    // Low saturation (or very dark): grey.
    if max < 40.0 || delta / max < 0.25 {
        return "slate";
    }
    let hue = if max == r {
        60.0 * (((g - b) / delta).rem_euclid(6.0))
    } else if max == g {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };
    let name = match hue {
        h if !(12.0..345.0).contains(&h) => "red",
        h if h < 40.0 => "orange",
        h if h < 65.0 => "amber",
        h if h < 160.0 => "green",
        h if h < 195.0 => "teal",
        h if h < 250.0 => "blue",
        h if h < 290.0 => "violet",
        _ => "pink",
    };
    debug_assert!(COLORS.contains(&name));
    name
}

// ---------------------------------------------------------------------------
// Uploads waiting for the import
// ---------------------------------------------------------------------------

/// An export that was uploaded and read, waiting for its mapping and the
/// import. It lives in memory only, for [`PENDING_MINUTES`].
#[derive(Debug, Clone)]
pub struct Upload {
    pub id: String,
    /// Who uploaded it; nobody else can see or import it.
    pub user_id: i64,
    /// The organisation it was uploaded in: it can only be mapped and
    /// imported there.
    pub org_id: i64,
    pub at: Timestamp,
    pub file_name: String,
    pub bundle: Arc<Bundle>,
    /// Set when the summary before the import was shown.
    pub mapping: Option<Mapping>,
}

/// The most uploads waiting at once (one per administrator).
pub const MAX_PENDING: usize = 4;

/// The uploads waiting, by id. One per person (a new upload replaces the
/// person's earlier one) and at most [`MAX_PENDING`] in all, and only one
/// upload is read at a time ([`Pending::reading`]), so memory stays bounded.
#[derive(Debug, Clone)]
pub struct Pending {
    uploads: Arc<Mutex<HashMap<String, Upload>>>,
    reading: Arc<tokio::sync::Semaphore>,
}

impl Default for Pending {
    fn default() -> Self {
        Pending {
            uploads: Arc::default(),
            reading: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
}

impl Pending {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Upload>> {
        self.uploads.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn expired(u: &Upload, now: Timestamp) -> bool {
        now.as_second() - u.at.as_second() > PENDING_MINUTES * 60
    }

    /// The right to receive and read one upload; `None` while another one
    /// is being read.
    pub fn reading(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.reading.clone().try_acquire_owned().ok()
    }

    /// Keeps `bundle` for `user_id`, uploaded in organisation `org_id`, and
    /// returns its id (random, 128 bits); `None` when [`MAX_PENDING`] other
    /// people's uploads are waiting.
    pub fn put(
        &self,
        user_id: i64,
        org_id: i64,
        now: Timestamp,
        file_name: &str,
        bundle: Bundle,
    ) -> Option<String> {
        let mut bytes = [0u8; 16];
        rand::fill(&mut bytes);
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let mut map = self.lock();
        map.retain(|_, u| u.user_id != user_id && !Self::expired(u, now));
        if map.len() >= MAX_PENDING {
            return None;
        }
        map.insert(
            id.clone(),
            Upload {
                id: id.clone(),
                user_id,
                org_id,
                at: now,
                file_name: file_name.to_string(),
                bundle: Arc::new(bundle),
                mapping: None,
            },
        );
        Some(id)
    }

    /// Forgets what is waiting about a person whose data is deleted: their
    /// own uploads, and every upload whose summary links a member to them
    /// (it would import their time again).
    pub fn forget_user(&self, user_id: i64) {
        self.lock().retain(|_, u| {
            u.user_id != user_id
                && !u
                    .mapping
                    .as_ref()
                    .is_some_and(|m| m.members.values().any(|p| *p == Some(user_id)))
        });
    }

    /// The upload `id` of `user_id`, if it is still there.
    pub fn get(&self, id: &str, user_id: i64, now: Timestamp) -> Option<Upload> {
        let mut map = self.lock();
        map.retain(|_, u| !Self::expired(u, now));
        map.get(id).filter(|u| u.user_id == user_id).cloned()
    }

    /// Stores the mapping the summary was made with.
    pub fn set_mapping(&self, id: &str, user_id: i64, mapping: Mapping) -> bool {
        match self.lock().get_mut(id).filter(|u| u.user_id == user_id) {
            Some(u) => {
                u.mapping = Some(mapping);
                true
            }
            None => false,
        }
    }

    /// Takes the upload out (it is imported once).
    pub fn take(&self, id: &str, user_id: i64, now: Timestamp) -> Option<Upload> {
        let mut map = self.lock();
        map.retain(|_, u| !Self::expired(u, now));
        if map.get(id).is_some_and(|u| u.user_id == user_id) {
            map.remove(id)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solidtime_colours_map_to_project_colours() {
        assert_eq!(color_of("#ef5350"), "red");
        assert_eq!(color_of("#ff9800"), "orange");
        assert_eq!(color_of("#ffc107"), "amber");
        assert_eq!(color_of("#4caf50"), "green");
        assert_eq!(color_of("#009688"), "teal");
        assert_eq!(color_of("#2196f3"), "blue");
        assert_eq!(color_of("#673ab7"), "violet");
        assert_eq!(color_of("#e91e63"), "pink");
        assert_eq!(color_of("#9e9e9e"), "slate");
        assert_eq!(color_of("#000000"), "slate");
        assert_eq!(color_of("not a colour"), DEFAULT_COLOR);
        assert_eq!(color_of("#ééé"), DEFAULT_COLOR);
    }

    fn bundle() -> Bundle {
        Bundle {
            organizations: Vec::new(),
            members: Vec::new(),
            clients: Vec::new(),
            projects: Vec::new(),
            tasks: Vec::new(),
            tags: Vec::new(),
            entries: Vec::new(),
            version: KNOWN.to_string(),
            file_sha256: String::new(),
        }
    }

    const KNOWN: &str = solidtime::KNOWN_VERSION;

    #[test]
    fn an_upload_is_only_its_uploaders_and_expires() {
        let pending = Pending::default();
        let t0: Timestamp = "2026-12-12T10:00:00Z".parse().unwrap();
        let id = pending.put(1, 1, t0, "export.zip", bundle()).unwrap();
        assert!(pending.get(&id, 1, t0).is_some());
        assert!(pending.get(&id, 2, t0).is_none());
        assert!(pending.take(&id, 2, t0).is_none());
        let later = Timestamp::from_second(t0.as_second() + PENDING_MINUTES * 60 + 1).unwrap();
        assert!(pending.get(&id, 1, later).is_none());
    }

    #[test]
    fn a_new_upload_replaces_the_persons_earlier_one() {
        let pending = Pending::default();
        let t0: Timestamp = "2026-12-12T10:00:00Z".parse().unwrap();
        let first = pending.put(1, 1, t0, "a.zip", bundle()).unwrap();
        let other = pending.put(2, 1, t0, "b.zip", bundle()).unwrap();
        let second = pending.put(1, 1, t0, "c.zip", bundle()).unwrap();
        assert_ne!(first, second);
        assert!(pending.get(&first, 1, t0).is_none());
        assert!(pending.get(&second, 1, t0).is_some());
        assert!(pending.get(&other, 2, t0).is_some());
        assert!(pending.take(&second, 1, t0).is_some());
        assert!(pending.take(&second, 1, t0).is_none());
    }

    #[test]
    fn uploads_waiting_are_capped() {
        let pending = Pending::default();
        let t0: Timestamp = "2026-12-12T10:00:00Z".parse().unwrap();
        for user in 0..MAX_PENDING as i64 {
            assert!(pending.put(user, 1, t0, "a.zip", bundle()).is_some());
        }
        assert!(pending.put(99, 1, t0, "a.zip", bundle()).is_none());
        // A person's new upload replaces their own.
        assert!(pending.put(0, 1, t0, "b.zip", bundle()).is_some());
        // One upload is read at a time.
        let permit = pending.reading().unwrap();
        assert!(pending.reading().is_none());
        drop(permit);
        assert!(pending.reading().is_some());
    }

    #[test]
    fn deleting_a_persons_data_forgets_their_uploads() {
        let pending = Pending::default();
        let t0: Timestamp = "2026-12-12T10:00:00Z".parse().unwrap();
        let own = pending.put(1, 1, t0, "a.zip", bundle()).unwrap();
        let about = pending.put(2, 1, t0, "b.zip", bundle()).unwrap();
        let other = pending.put(3, 1, t0, "c.zip", bundle()).unwrap();
        let mut m = Mapping::default();
        m.members.insert("member-1".into(), Some(1));
        assert!(pending.set_mapping(&about, 2, m));
        pending.forget_user(1);
        assert!(pending.get(&own, 1, t0).is_none());
        assert!(pending.get(&about, 2, t0).is_none());
        assert!(pending.get(&other, 3, t0).is_some());
    }
}
