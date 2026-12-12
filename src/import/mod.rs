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
//! person changed (any change, or breaks added) is left as it is, one they
//! deleted is never made again (`import_tombstones`), and clients, projects,
//! tasks and tags that already exist are never renamed or changed. Entries
//! that were running, solidtime breaks, entries of members who are not
//! linked to a person, entries that end after today or are longer than 24
//! hours are skipped and counted. A new entry that overlaps one of the
//! person's own entries in Puffin is kept and marked "possible duplicate".
//!
//! Everything is one write ([`apply`]); [`preview`] runs the very same code
//! and undoes it, so the summary before the import is exactly what the import
//! will do. Every change is in the audit log, at the app clock's time, with
//! the administrator who imported as the actor.

pub mod pages;
pub mod solidtime;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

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

/// Imports `bundle` with `mapping` as one write and logs the run in
/// `imports` (with the file's SHA-256 and the report). Returns the run's id
/// and the report. `now` is the app clock's time.
pub fn apply(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    bundle: &Bundle,
    mapping: &Mapping,
) -> Result<(i64, ImportReport), ImportError> {
    let now = whole_second(now);
    write(conn, || {
        let report = run(conn, now, actor, org_id, bundle, mapping)?;
        let summary = serde_json::to_string(&report)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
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
        Ok((conn.last_insert_rowid(), report))
    })
}

/// What [`apply`] would do, without keeping any of it: the same code runs
/// in a write that is undone.
pub fn preview(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    bundle: &Bundle,
    mapping: &Mapping,
) -> Result<ImportReport, ImportError> {
    /// Stops the write after the run, so that it is undone.
    enum Stop {
        Done(Box<ImportReport>),
        Failed(ImportError),
    }
    impl From<rusqlite::Error> for Stop {
        fn from(e: rusqlite::Error) -> Self {
            Stop::Failed(ImportError::Db(e))
        }
    }
    let now = whole_second(now);
    let result: Result<(), Stop> = write(conn, || {
        match run(conn, now, actor, org_id, bundle, mapping) {
            Ok(report) => Err(Stop::Done(Box::new(report))),
            Err(e) => Err(Stop::Failed(e)),
        }
    });
    match result {
        Err(Stop::Done(report)) => Ok(*report),
        Err(Stop::Failed(e)) => Err(e),
        Ok(()) => unreachable!("the preview never keeps its write"),
    }
}

/// Logs an import that failed (nothing of it was kept).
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

/// The import itself; the caller holds the write.
fn run(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    bundle: &Bundle,
    mapping: &Mapping,
) -> Result<ImportReport, ImportError> {
    let mut im = Importer {
        conn,
        now,
        actor,
        org_id,
        report: ImportReport::default(),
    };
    im.members(mapping)?;
    let clients = im.clients(bundle)?;
    let tags = im.tags(bundle)?;
    let projects = im.projects(bundle, &clients)?;
    let tasks = im.tasks(bundle, &projects)?;
    im.entries(
        bundle,
        mapping,
        &Ids {
            projects,
            tasks,
            tags,
        },
    )?;
    Ok(im.report)
}

/// The Puffin ids of the export's projects, tasks and tags.
struct Ids {
    projects: HashMap<String, i64>,
    tasks: HashMap<String, i64>,
    tags: HashMap<String, i64>,
}

struct Importer<'a> {
    conn: &'a Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    report: ImportReport,
}

impl Importer<'_> {
    /// The Puffin id an earlier import gave the solidtime `kind` `id`.
    fn mapped(&self, kind: &str, id: &str) -> rusqlite::Result<Option<i64>> {
        self.conn
            .query_row(
                "SELECT local_id FROM import_map
                  WHERE org_id = ?1 AND source = ?2 AND kind = ?3 AND external_id = ?4",
                params![self.org_id, SOURCE, kind, id],
                |r| r.get(0),
            )
            .optional()
    }

    fn remember(&self, kind: &str, id: &str, local: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO import_map (org_id, source, kind, external_id, local_id)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (org_id, source, kind, external_id) DO UPDATE SET local_id = excluded.local_id",
            params![self.org_id, SOURCE, kind, id, local],
        )?;
        Ok(())
    }

    fn exists(&self, sql: &str, id: i64) -> rusqlite::Result<bool> {
        self.conn
            .query_row(sql, params![id, self.org_id], |r| r.get(0))
    }

    /// Checks the people and remembers the links for the next import.
    fn members(&mut self, mapping: &Mapping) -> Result<(), ImportError> {
        let mut ids: Vec<(&String, &Option<i64>)> = mapping.members.iter().collect();
        ids.sort();
        for (member, person) in ids {
            match person {
                Some(user) => {
                    let active: bool = self.conn.query_row(
                        "SELECT EXISTS (SELECT 1 FROM users WHERE id = ?1 AND active = 1)",
                        params![user],
                        |r| r.get(0),
                    )?;
                    if !active {
                        return Err(ImportError::UnknownPerson(*user));
                    }
                    org::ensure_member(self.conn, *user)?;
                    self.remember("member", member, *user)?;
                }
                None => {
                    self.conn.execute(
                        "DELETE FROM import_map
                          WHERE org_id = ?1 AND source = ?2 AND kind = 'member' AND external_id = ?3",
                        params![self.org_id, SOURCE, member],
                    )?;
                }
            }
        }
        Ok(())
    }

    fn clients(&mut self, bundle: &Bundle) -> Result<HashMap<String, i64>, ImportError> {
        let mut ids = HashMap::new();
        for c in &bundle.clients {
            if let Some(local) = self.mapped("client", &c.id)?
                && self.exists(
                    "SELECT EXISTS (SELECT 1 FROM clients WHERE id = ?1 AND org_id = ?2)",
                    local,
                )?
            {
                ids.insert(c.id.clone(), local);
                continue;
            }
            let Ok((name, key)) = names::checked(&c.name) else {
                self.report.skipped_names += 1;
                continue;
            };
            let found: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM clients WHERE org_id = ?1 AND name_key = ?2",
                    params![self.org_id, key],
                    |r| r.get(0),
                )
                .optional()?;
            let local = match found {
                Some(id) => {
                    self.report.matched.clients += 1;
                    id
                }
                None => {
                    let id = clients::insert(self.conn, self.now, self.actor, self.org_id, &name)?;
                    if c.archived {
                        clients::set_archived(
                            self.conn,
                            self.now,
                            self.actor,
                            self.org_id,
                            id,
                            true,
                        )?;
                    }
                    self.report.created.clients += 1;
                    id
                }
            };
            self.remember("client", &c.id, local)?;
            ids.insert(c.id.clone(), local);
        }
        Ok(ids)
    }

    fn tags(&mut self, bundle: &Bundle) -> Result<HashMap<String, i64>, ImportError> {
        let mut ids = HashMap::new();
        for t in &bundle.tags {
            if let Some(local) = self.mapped("tag", &t.id)?
                && self.exists(
                    "SELECT EXISTS (SELECT 1 FROM tags WHERE id = ?1 AND org_id = ?2)",
                    local,
                )?
            {
                ids.insert(t.id.clone(), local);
                continue;
            }
            let Ok((name, key)) = names::checked(&t.name) else {
                self.report.skipped_names += 1;
                continue;
            };
            let found: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM tags WHERE org_id = ?1 AND name_key = ?2",
                    params![self.org_id, key],
                    |r| r.get(0),
                )
                .optional()?;
            let local = match found {
                Some(id) => {
                    self.report.matched.tags += 1;
                    id
                }
                None => {
                    self.report.created.tags += 1;
                    tags::insert(self.conn, self.now, self.actor, self.org_id, &name)?
                }
            };
            self.remember("tag", &t.id, local)?;
            ids.insert(t.id.clone(), local);
        }
        Ok(ids)
    }

    fn projects(
        &mut self,
        bundle: &Bundle,
        clients: &HashMap<String, i64>,
    ) -> Result<HashMap<String, i64>, ImportError> {
        // The projects here by name key (project names are not unique).
        let mut here: Vec<(String, Option<i64>, i64)> =
            projects::list(self.conn, self.org_id, true)?
                .into_iter()
                .map(|p| (names::key(&p.name), p.client_id, p.id))
                .collect();
        here.sort_by_key(|(_, _, id)| *id);
        let mut ids = HashMap::new();
        for p in &bundle.projects {
            if let Some(local) = self.mapped("project", &p.id)?
                && self.exists(
                    "SELECT EXISTS (SELECT 1 FROM projects WHERE id = ?1 AND org_id = ?2)",
                    local,
                )?
            {
                ids.insert(p.id.clone(), local);
                continue;
            }
            let name = p.name.trim();
            if name.is_empty() || name.chars().count() > projects::MAX_NAME_CHARS {
                self.report.skipped_names += 1;
                continue;
            }
            let client = p.client_id.as_ref().and_then(|c| clients.get(c)).copied();
            let key = names::key(name);
            // The same name with the same client first, then the same name.
            let found = here
                .iter()
                .find(|(k, c, _)| *k == key && *c == client)
                .or_else(|| here.iter().find(|(k, _, _)| *k == key))
                .map(|(_, _, id)| *id);
            let local = match found {
                Some(id) => {
                    self.report.matched.projects += 1;
                    id
                }
                None => {
                    let id = self.insert_project(p, name, client)?;
                    here.push((key, client, id));
                    self.report.created.projects += 1;
                    id
                }
            };
            self.remember("project", &p.id, local)?;
            ids.insert(p.id.clone(), local);
        }
        Ok(ids)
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

    fn tasks(
        &mut self,
        bundle: &Bundle,
        projects: &HashMap<String, i64>,
    ) -> Result<HashMap<String, i64>, ImportError> {
        let mut ids = HashMap::new();
        for t in &bundle.tasks {
            if let Some(local) = self.mapped("task", &t.id)?
                && self.exists(
                    "SELECT EXISTS (SELECT 1 FROM tasks t JOIN projects p ON p.id = t.project_id
                                     WHERE t.id = ?1 AND p.org_id = ?2)",
                    local,
                )?
            {
                ids.insert(t.id.clone(), local);
                continue;
            }
            // A task belongs to a project; without one it has no place here.
            let Some(&project) = t.project_id.as_ref().and_then(|p| projects.get(p)) else {
                continue;
            };
            let name = t.name.trim();
            if name.is_empty() || name.chars().count() > projects::MAX_NAME_CHARS {
                self.report.skipped_names += 1;
                continue;
            }
            let key = names::key(name);
            let here: Vec<(i64, String)> = self
                .conn
                .prepare("SELECT id, name FROM tasks WHERE project_id = ?1 ORDER BY id")?
                .query_map(params![project], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let local = match here.iter().find(|(_, n)| names::key(n) == key) {
                Some((id, _)) => {
                    self.report.matched.tasks += 1;
                    *id
                }
                None => {
                    self.conn.execute(
                        "INSERT INTO tasks (project_id, name, done) VALUES (?1, ?2, ?3)",
                        params![project, name, t.done],
                    )?;
                    self.report.created.tasks += 1;
                    self.conn.last_insert_rowid()
                }
            };
            self.remember("task", &t.id, local)?;
            ids.insert(t.id.clone(), local);
        }
        Ok(ids)
    }

    fn entries(
        &mut self,
        bundle: &Bundle,
        mapping: &Mapping,
        ids: &Ids,
    ) -> Result<(), ImportError> {
        let tz = period::tz_from_name(&org::timezone(self.conn)?);
        let end_of_today = period::day_bounds(period::local_date(self.now, &tz), &tz).1;
        for e in &bundle.entries {
            let other_org = e
                .organization_id
                .as_ref()
                .is_some_and(|o| !mapping.organization.is_empty() && *o != mapping.organization);
            if e.is_break {
                self.report.skipped_breaks += 1;
                continue;
            }
            let Some(end) = e.end else {
                self.report.skipped_running += 1;
                continue;
            };
            let person = e
                .member_id
                .as_ref()
                .and_then(|m| mapping.members.get(m).copied().flatten());
            let Some(user) = person.filter(|_| !other_org) else {
                self.report.skipped_unmapped += 1;
                continue;
            };
            let (start, end) = (whole_second(e.start), whole_second(end));
            if end <= start || end.as_second() - start.as_second() > MAX_ENTRY_SECONDS {
                self.report.skipped_invalid += 1;
                continue;
            }
            if end > end_of_today {
                self.report.skipped_future += 1;
                continue;
            }
            let project = e
                .project_id
                .as_ref()
                .and_then(|p| ids.projects.get(p))
                .copied();
            let mut tag_ids: Vec<i64> = e
                .tags
                .iter()
                .filter_map(|t| ids.tags.get(t).copied())
                .collect();
            tag_ids.sort_unstable();
            tag_ids.dedup();
            let row = Imported {
                user,
                project,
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
                tags: tag_ids,
            };
            self.entry(&e.id, &row)?;
        }
        Ok(())
    }

    /// Adds, updates or leaves one entry.
    fn entry(&mut self, external_id: &str, row: &Imported) -> Result<(), ImportError> {
        let existing: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM time_entries
                  WHERE org_id = ?1 AND external_source = ?2 AND external_id = ?3",
                params![self.org_id, SOURCE, external_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = existing else {
            let deleted: bool = self.conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM import_tombstones
                                 WHERE org_id = ?1 AND source = ?2 AND external_id = ?3)",
                params![self.org_id, SOURCE, external_id],
                |r| r.get(0),
            )?;
            if deleted {
                self.report.skipped_deleted += 1;
            } else {
                self.insert_entry(external_id, row)?;
            }
            return Ok(());
        };
        let before = entries::get(self.conn, self.org_id, id)?
            .ok_or(ImportError::Db(rusqlite::Error::QueryReturnedNoRows))?;
        if before.user_id != row.user {
            self.report.skipped_other_person += 1;
            return Ok(());
        }
        if self.edited_here(&before)? {
            self.report.skipped_edited += 1;
            return Ok(());
        }
        let stored = self.stored(&before)?;
        if stored == *row {
            self.report.unchanged += 1;
            return Ok(());
        }
        self.conn.execute(
            "UPDATE time_entries
                SET project_id = ?2, task_id = ?3, description = ?4, start_at = ?5, end_at = ?6,
                    billable = ?7, billable_rate_cents = ?8, updated_by = ?9, updated_at = ?10
              WHERE id = ?1",
            params![
                id,
                row.project,
                row.task,
                row.description,
                ts(row.start),
                ts(row.end),
                row.billable,
                row.rate,
                self.actor.user_id(),
                ts(self.now),
            ],
        )?;
        set_tags(self.conn, id, &row.tags)?;
        let after = entries::get(self.conn, self.org_id, id)?
            .ok_or(ImportError::Db(rusqlite::Error::QueryReturnedNoRows))?;
        entries::audit(
            self.conn,
            self.now,
            self.actor,
            &after,
            "import_update",
            Some(&snapshot(&before, &stored, external_id)),
            Some(&snapshot(&after, row, external_id)),
        )?;
        self.report.updated.entries += 1;
        Ok(())
    }

    fn insert_entry(&mut self, external_id: &str, row: &Imported) -> Result<(), ImportError> {
        // The person's own entries here (not imported ones) at the same time.
        let overlaps: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM time_entries
                             WHERE org_id = ?1 AND user_id = ?2 AND source <> 'import'
                               AND start_at < ?4 AND (end_at IS NULL OR end_at > ?3))",
            params![self.org_id, row.user, ts(row.start), ts(row.end)],
            |r| r.get(0),
        )?;
        let (status, reason) = if overlaps {
            self.report.flagged_overlap += 1;
            (Status::NeedsReview, Some(ReviewReason::PossibleDuplicate))
        } else {
            (Status::Ok, None)
        };
        self.conn.execute(
            "INSERT INTO time_entries
                 (org_id, user_id, project_id, task_id, description, start_at, end_at, source,
                  status, review_reason, billable, billable_rate_cents, external_source,
                  external_id, created_by, updated_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15,
                     ?16, ?16)",
            params![
                self.org_id,
                row.user,
                row.project,
                row.task,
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
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        set_tags(self.conn, id, &row.tags)?;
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
        self.report.created.entries += 1;
        Ok(())
    }

    /// Whether a person has touched an imported entry here: taken it over,
    /// changed anything (an audit row by a person that is not an import), or
    /// added a break.
    fn edited_here(&self, e: &Entry) -> rusqlite::Result<bool> {
        if e.locked {
            return Ok(true);
        }
        self.conn.query_row(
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
    fn stored(&self, e: &Entry) -> rusqlite::Result<Imported> {
        let (billable, rate): (bool, Option<i64>) = self.conn.query_row(
            "SELECT billable, billable_rate_cents FROM time_entries WHERE id = ?1",
            params![e.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(Imported {
            user: e.user_id,
            project: e.project_id,
            task: e.task_id,
            description: e.description.clone(),
            start: e.start,
            end: e.end.unwrap_or(e.start),
            billable,
            rate,
            tags: entries::tag_ids(self.conn, e.id)?,
        })
    }
}

/// An entry as the import stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Imported {
    user: i64,
    project: Option<i64>,
    task: Option<i64>,
    description: String,
    start: Timestamp,
    end: Timestamp,
    billable: bool,
    rate: Option<i64>,
    /// Sorted, no repeats.
    tags: Vec<i64>,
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
fn snapshot(e: &Entry, row: &Imported, external_id: &str) -> serde_json::Value {
    let mut snap = entries::snapshot(e, &row.tags);
    snap["task_id"] = json!(row.task);
    snap["billable"] = json!(row.billable);
    snap["billable_rate_cents"] = json!(row.rate);
    snap["external_source"] = json!(SOURCE);
    snap["external_id"] = json!(external_id);
    snap
}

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
    pub at: Timestamp,
    pub file_name: String,
    pub bundle: Arc<Bundle>,
    /// Set when the summary before the import was shown.
    pub mapping: Option<Mapping>,
}

/// The uploads waiting, by id. One per person: a new upload replaces the
/// person's earlier one, so memory stays bounded.
#[derive(Debug, Clone, Default)]
pub struct Pending(Arc<Mutex<HashMap<String, Upload>>>);

impl Pending {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Upload>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn expired(u: &Upload, now: Timestamp) -> bool {
        now.as_second() - u.at.as_second() > PENDING_MINUTES * 60
    }

    /// Keeps `bundle` for `user_id` and returns its id (random, 128 bits).
    pub fn put(&self, user_id: i64, now: Timestamp, file_name: &str, bundle: Bundle) -> String {
        let mut bytes = [0u8; 16];
        rand::fill(&mut bytes);
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let mut map = self.lock();
        map.retain(|_, u| u.user_id != user_id && !Self::expired(u, now));
        map.insert(
            id.clone(),
            Upload {
                id: id.clone(),
                user_id,
                at: now,
                file_name: file_name.to_string(),
                bundle: Arc::new(bundle),
                mapping: None,
            },
        );
        id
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
        let id = pending.put(1, t0, "export.zip", bundle());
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
        let first = pending.put(1, t0, "a.zip", bundle());
        let other = pending.put(2, t0, "b.zip", bundle());
        let second = pending.put(1, t0, "c.zip", bundle());
        assert_ne!(first, second);
        assert!(pending.get(&first, 1, t0).is_none());
        assert!(pending.get(&second, 1, t0).is_some());
        assert!(pending.get(&other, 2, t0).is_some());
        assert!(pending.take(&second, 1, t0).is_some());
        assert!(pending.take(&second, 1, t0).is_none());
    }
}
