//! Moves one person into an organisation of their own ("Move to own
//! organisation"): the model behind the split page. [`plan`] says what would
//! happen without writing anything; [`apply`] does it in one write and
//! checks the result before it keeps it; [`mismatches`] lists every
//! reference between two organisations.
//!
//! The person is U and the organisation they are in is A. What is U's is
//! moved, what U and others share is copied, and what U does not use stays:
//!
//! - A project is used by U when U has entries or zones on it, when it is
//!   U's workout project, when U has pinned it, or when an entry of U has a
//!   task of it. A tag is used by U when it is on an entry or a zone of U.
//!   "Used by others" is the same for any other person.
//! - Used by U only: the row moves (same id, `org_id` changes). Used by U
//!   and others: the row is copied into the new organisation (the same
//!   fields, a new id) and U's rows point at the copy. Not used by U: stays.
//! - Clients follow the projects. The new organisation needs the clients of
//!   the projects that moved or were copied; A needs the clients of the
//!   projects that stay (the original of a copy included). Needed only in
//!   the new one: moves. Needed in both: copied. Otherwise: stays.
//! - The tasks of a copied project are copied with it. The tasks of a
//!   moved project go along because they belong to the project.
//! - No time changes. Start and end, description, status, review reason,
//!   lock, source, the external ids and the breaks are not written, and
//!   `apply` checks that.
//!
//! The history (`audit_log`) of U's rows and of the projects, clients and
//! tags that moved follows to the new organisation (its `org_id`; nothing
//! else of it changes). The history of what was copied stays where it was:
//! it is the original's. The split writes one row of its own in each
//! organisation. The run log of imports (`imports`) stays in A.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get as on_get;
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::Timestamp;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::json;
use vole_kit::auth::CurrentUser;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::{PageCtx, flash};
use vole_kit::state::Core;

use crate::Puffin;
use crate::audit::{Actor, Subject, record_at};
use crate::db::write;
use crate::org::{self, DEFAULT_ORG_ID};
use crate::scope::OrgScope;

/// The longest name of an organisation, in characters (as the organisation
/// page has it).
pub const MAX_NAME_CHARS: usize = crate::admin::MAX_NAME_CHARS;

/// What the split does with every table of Puffin's (the kit's tables hold
/// nothing that belongs to an organisation). A test compares this list with
/// the schema, so a new table has to be decided on here.
pub const TABLES: &[(&str, &str)] = &[
    (
        "organisations",
        "a new row (the settings of A); A's row is untouched",
    ),
    (
        "members",
        "U's row: org_id = the new organisation, org_admin = 1, workout_project_id repointed",
    ),
    ("member_targets", "per person (user_id only): untouched"),
    ("member_vacation", "per person (user_id only): untouched"),
    (
        "pinned_projects",
        "U's pins repointed to the copy of a copied project",
    ),
    (
        "clients",
        "moved, copied or left, by what the projects need",
    ),
    ("projects", "moved, copied or left, by who used them"),
    (
        "tasks",
        "go with their project; the tasks of a copied project are copied",
    ),
    ("tags", "moved, copied or left, by who used them"),
    (
        "time_entries",
        "U's entries: org_id = the new organisation, project, task and tags repointed; no time changes",
    ),
    (
        "entry_tags",
        "U's entries' tags repointed to the copy of a copied tag",
    ),
    ("breaks", "untouched (they belong to the entry)"),
    ("absences", "U's absences: org_id = the new organisation"),
    (
        "zones",
        "U's zones: org_id = the new organisation, project repointed",
    ),
    (
        "zone_tags",
        "U's zones' tags repointed to the copy of a copied tag",
    ),
    (
        "zone_events",
        "per person and zone (the zone keeps its id): untouched",
    ),
    ("zone_refusals", "per person and zone: untouched"),
    ("zone_tombstones", "per person and zone: untouched"),
    (
        "hook_keys",
        "per person (user_id only): untouched; the keys keep working",
    ),
    (
        "workouts",
        "per person; they point at U's entries, which keep their ids: untouched",
    ),
    ("exports", "the rows about U: org_id = the new organisation"),
    (
        "audit_log",
        "the rows about U's rows and about the moved projects, clients and tags: org_id; two new rows (split_in, split_out); other history untouched",
    ),
    ("imports", "the run log stays in A"),
    (
        "import_map",
        "U's member links and the links of moved rows move; links of copied rows are copied with the copy's id",
    ),
    (
        "import_tombstones",
        "all of A's are copied to the new organisation (a deleted import stays deleted)",
    ),
];

/// A row with its name, as the page lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    pub id: i64,
    pub name: String,
}

/// Why a person cannot be moved now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocker {
    /// The person has an entry that is still running (a timer, or a stay in
    /// a zone).
    OpenEntry,
    /// The person is the only active member of their organisation.
    AloneInOrg,
}

/// What a split would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitPlan {
    pub user_id: i64,
    pub from_org: i64,
    pub entries: i64,
    pub absences: i64,
    pub zones: i64,
    pub exports: i64,
    pub projects_moved: Vec<Named>,
    pub projects_copied: Vec<Named>,
    pub projects_left: i64,
    pub clients_moved: Vec<Named>,
    pub clients_copied: Vec<Named>,
    pub clients_left: i64,
    pub tags_moved: Vec<Named>,
    pub tags_copied: Vec<Named>,
    pub tags_left: i64,
    pub blockers: Vec<Blocker>,
}

/// What a split did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitReport {
    pub new_org_id: i64,
    pub plan: SplitPlan,
}

/// Why a split did not happen. Nothing was changed in any of them.
#[derive(Debug)]
pub enum SplitError {
    /// There is no such person.
    NotFound,
    /// The name is empty or too long.
    Name,
    Blocked(Blocker),
    /// The result had a reference between two organisations, or a time
    /// changed (or the database was not in order before): the list says
    /// what.
    Integrity(Vec<String>),
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for SplitError {
    fn from(e: rusqlite::Error) -> Self {
        SplitError::Db(e)
    }
}

impl fmt::Display for SplitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SplitError::NotFound => f.write_str("there is no such person"),
            SplitError::Name => write!(f, "the name must be 1 to {MAX_NAME_CHARS} characters"),
            SplitError::Blocked(Blocker::OpenEntry) => {
                f.write_str("the person has a running entry")
            }
            SplitError::Blocked(Blocker::AloneInOrg) => {
                f.write_str("the person is alone in the organisation")
            }
            SplitError::Integrity(list) => {
                write!(
                    f,
                    "the split was undone, the data is not in order: {}",
                    list.join("; ")
                )
            }
            SplitError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for SplitError {}

// ---------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------

/// The organisation `user_id` is in: the member row's, or the first one for
/// a user who has not made a row yet. `None` when there is no such user.
/// Reads only.
fn home_org(conn: &Connection, user_id: i64) -> rusqlite::Result<Option<i64>> {
    if let Some(m) = org::member(conn, user_id)? {
        return Ok(Some(m.org_id));
    }
    let exists: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM users WHERE id = ?1)",
        params![user_id],
        |r| r.get(0),
    )?;
    Ok(exists.then_some(DEFAULT_ORG_ID))
}

/// The ids a query returns (its first column).
fn id_set(conn: &Connection, sql: &str, args: &[i64]) -> rusqlite::Result<BTreeSet<i64>> {
    conn.prepare(sql)?
        .query_map(params_from_iter(args), |r| r.get(0))?
        .collect()
}

/// The projects used by the people for whom `user_id <op> ?1` holds (`=`:
/// U, `<>`: everybody else).
fn used_projects(conn: &Connection, op: &str, user: i64) -> rusqlite::Result<BTreeSet<i64>> {
    id_set(
        conn,
        &format!(
            "SELECT project_id FROM time_entries WHERE user_id {op} ?1 AND project_id IS NOT NULL
             UNION
             SELECT t.project_id FROM time_entries e JOIN tasks t ON t.id = e.task_id
              WHERE e.user_id {op} ?1
             UNION
             SELECT project_id FROM zones WHERE user_id {op} ?1 AND project_id IS NOT NULL
             UNION
             SELECT workout_project_id FROM members
              WHERE user_id {op} ?1 AND workout_project_id IS NOT NULL
             UNION
             SELECT project_id FROM pinned_projects WHERE user_id {op} ?1"
        ),
        &[user],
    )
}

/// The tags used by the people for whom `user_id <op> ?1` holds.
fn used_tags(conn: &Connection, op: &str, user: i64) -> rusqlite::Result<BTreeSet<i64>> {
    id_set(
        conn,
        &format!(
            "SELECT et.tag_id FROM entry_tags et JOIN time_entries e ON e.id = et.entry_id
              WHERE e.user_id {op} ?1
             UNION
             SELECT zt.tag_id FROM zone_tags zt JOIN zones z ON z.id = zt.zone_id
              WHERE z.user_id {op} ?1"
        ),
        &[user],
    )
}

/// The rows of `table` (`projects`, `clients` or `tags`) of the
/// organisation, by name.
fn rows_of(conn: &Connection, table: &str, org_id: i64) -> rusqlite::Result<Vec<Named>> {
    conn.prepare(&format!(
        "SELECT id, name FROM {table} WHERE org_id = ?1 ORDER BY name, id"
    ))?
    .query_map(params![org_id], |r| {
        Ok(Named {
            id: r.get(0)?,
            name: r.get(1)?,
        })
    })?
    .collect()
}

/// Rows split by use: (moved, copied, left).
fn by_use(
    rows: Vec<Named>,
    mine: &BTreeSet<i64>,
    others: &BTreeSet<i64>,
) -> (Vec<Named>, Vec<Named>, i64) {
    let (mut moved, mut copied, mut left) = (Vec::new(), Vec::new(), 0);
    for row in rows {
        match (mine.contains(&row.id), others.contains(&row.id)) {
            (true, false) => moved.push(row),
            (true, true) => copied.push(row),
            (false, _) => left += 1,
        }
    }
    (moved, copied, left)
}

fn count(conn: &Connection, sql: &str, args: &[i64]) -> rusqlite::Result<i64> {
    conn.query_row(sql, params_from_iter(args), |r| r.get(0))
}

/// What a split of `user_id` would do, from the database as it is now; the
/// one calculation that both [`plan`] and [`apply`] use.
fn compute(conn: &Connection, user_id: i64) -> rusqlite::Result<Option<SplitPlan>> {
    let Some(from_org) = home_org(conn, user_id)? else {
        return Ok(None);
    };

    let (projects_moved, projects_copied, projects_left) = by_use(
        rows_of(conn, "projects", from_org)?,
        &used_projects(conn, "=", user_id)?,
        &used_projects(conn, "<>", user_id)?,
    );
    let (tags_moved, tags_copied, tags_left) = by_use(
        rows_of(conn, "tags", from_org)?,
        &used_tags(conn, "=", user_id)?,
        &used_tags(conn, "<>", user_id)?,
    );

    // The clients: needed in the new organisation by the projects that go
    // there, and in this one by the projects that stay (a copied project's
    // original stays).
    let client_of: BTreeMap<i64, Option<i64>> = conn
        .prepare("SELECT id, client_id FROM projects WHERE org_id = ?1")?
        .query_map(params![from_org], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let going: BTreeSet<i64> = projects_moved.iter().map(|p| p.id).collect();
    let (mut needed_there, mut needed_here) = (BTreeSet::new(), BTreeSet::new());
    for (project, client) in &client_of {
        let Some(client) = client else { continue };
        let copied = projects_copied.iter().any(|p| p.id == *project);
        if going.contains(project) || copied {
            needed_there.insert(*client);
        }
        if !going.contains(project) {
            needed_here.insert(*client);
        }
    }
    let (mut clients_moved, mut clients_copied, mut clients_left) = (Vec::new(), Vec::new(), 0);
    for client in rows_of(conn, "clients", from_org)? {
        match (
            needed_there.contains(&client.id),
            needed_here.contains(&client.id),
        ) {
            (true, false) => clients_moved.push(client),
            (true, true) => clients_copied.push(client),
            (false, _) => clients_left += 1,
        }
    }

    let mut blockers = Vec::new();
    if count(
        conn,
        "SELECT COUNT(*) FROM time_entries WHERE user_id = ?1 AND end_at IS NULL",
        &[user_id],
    )? > 0
    {
        blockers.push(Blocker::OpenEntry);
    }
    // The company: active members of the organisation; in the first one
    // also the active people who have not made a member row yet.
    let company = count(
        conn,
        "SELECT COUNT(*) FROM members m JOIN users u ON u.id = m.user_id
          WHERE m.org_id = ?1 AND m.user_id <> ?2 AND u.active = 1",
        &[from_org, user_id],
    )? + if from_org == DEFAULT_ORG_ID {
        count(
            conn,
            "SELECT COUNT(*) FROM users u
              WHERE u.active = 1 AND u.id <> ?1
                AND NOT EXISTS (SELECT 1 FROM members m WHERE m.user_id = u.id)",
            &[user_id],
        )?
    } else {
        0
    };
    if company == 0 {
        blockers.push(Blocker::AloneInOrg);
    }

    Ok(Some(SplitPlan {
        user_id,
        from_org,
        entries: count(
            conn,
            "SELECT COUNT(*) FROM time_entries WHERE user_id = ?1",
            &[user_id],
        )?,
        absences: count(
            conn,
            "SELECT COUNT(*) FROM absences WHERE user_id = ?1",
            &[user_id],
        )?,
        zones: count(
            conn,
            "SELECT COUNT(*) FROM zones WHERE user_id = ?1",
            &[user_id],
        )?,
        exports: count(
            conn,
            "SELECT COUNT(*) FROM exports WHERE subject_user_id = ?1",
            &[user_id],
        )?,
        projects_moved,
        projects_copied,
        projects_left,
        clients_moved,
        clients_copied,
        clients_left,
        tags_moved,
        tags_copied,
        tags_left,
        blockers,
    }))
}

/// A read transaction that is always ended: rolled back when it is dropped,
/// also while unwinding from a panic (as `db::write` undoes a write), so that
/// the connection never stays inside it.
struct ReadTx<'a>(&'a Connection);

impl<'a> ReadTx<'a> {
    fn begin(conn: &'a Connection) -> rusqlite::Result<Self> {
        conn.execute_batch("BEGIN DEFERRED")?;
        Ok(ReadTx(conn))
    }
}

impl Drop for ReadTx<'_> {
    fn drop(&mut self) {
        // Best effort: a drop has nobody to report to, and the answer the
        // caller needs came first.
        if !self.0.is_autocommit() {
            let _ = self.0.execute_batch("ROLLBACK");
        }
    }
}

/// Runs `f` in one read transaction (inside a caller's transaction it already
/// is one), so that everything `f` reads is of the same moment even while
/// others write. The transaction ends when `f` does, whichever way.
fn in_read_tx<T>(conn: &Connection, f: impl FnOnce() -> T) -> rusqlite::Result<T> {
    if !conn.is_autocommit() {
        return Ok(f());
    }
    let _tx = ReadTx::begin(conn)?;
    Ok(f())
}

/// What moving `user_id` to an organisation of their own would do: what
/// moves, what is copied, what stays, and what stands in the way. Writes
/// nothing. `None` when there is no such person.
pub fn plan(conn: &Connection, user_id: i64) -> rusqlite::Result<Option<SplitPlan>> {
    in_read_tx(conn, || compute(conn, user_id))?
}

// ---------------------------------------------------------------------------
// The split
// ---------------------------------------------------------------------------

/// Copies row `id` of `table` into a new row (a new id) with the same
/// values, but `set` columns given other values. Takes the columns from the
/// schema, so a column added later is copied too. Returns the new id.
fn copy_row(
    conn: &Connection,
    table: &str,
    id: i64,
    set: &[(&str, Option<i64>)],
) -> rusqlite::Result<i64> {
    let columns: Vec<String> = conn
        .prepare(&format!("PRAGMA table_info(\"{table}\")"))?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    if let Some((missing, _)) = set.iter().find(|(c, _)| !columns.iter().any(|k| k == c)) {
        return Err(rusqlite::Error::InvalidColumnName((*missing).to_string()));
    }
    let columns: Vec<&String> = columns.iter().filter(|c| *c != "id").collect();
    let mut values = vec![Value::Integer(id)];
    let select: Vec<String> = columns
        .iter()
        .map(|c| match set.iter().find(|(name, _)| name == c) {
            Some((_, v)) => {
                values.push(v.map_or(Value::Null, Value::Integer));
                format!("?{}", values.len())
            }
            None => format!("\"{c}\""),
        })
        .collect();
    let names: Vec<String> = columns.iter().map(|c| format!("\"{c}\"")).collect();
    let rows = conn.execute(
        &format!(
            "INSERT INTO \"{table}\" ({}) SELECT {} FROM \"{table}\" WHERE id = ?1",
            names.join(", "),
            select.join(", ")
        ),
        params_from_iter(values),
    )?;
    if rows != 1 {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    Ok(conn.last_insert_rowid())
}

/// Moves row `id` of `table` from organisation `from` to `to`.
fn move_row(conn: &Connection, table: &str, id: i64, from: i64, to: i64) -> Result<(), SplitError> {
    let rows = conn.execute(
        &format!("UPDATE \"{table}\" SET org_id = ?1 WHERE id = ?2 AND org_id = ?3"),
        params![to, id, from],
    )?;
    if rows != 1 {
        return Err(SplitError::Integrity(vec![format!(
            "{table} {id} is not in organisation {from}"
        )]));
    }
    Ok(())
}

/// Where each row went: the id of the row in the new organisation.
type Map = BTreeMap<i64, i64>;

/// The copies in `map` (the rows that got a new id) as `{"old": new}`.
fn id_map(map: &Map) -> serde_json::Value {
    map.iter()
        .filter(|(old, new)| old != new)
        .map(|(old, new)| (old.to_string(), json!(new)))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// Follows `map` for `id`: the row itself when it is not in the map.
fn mapped(map: &Map, id: i64) -> i64 {
    map.get(&id).copied().unwrap_or(id)
}

/// One row of a table as values.
type Row = Vec<Value>;

fn rows_by(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<Row>> {
    let mut stmt = conn.prepare(sql)?;
    let n = stmt.column_count();
    stmt.query_map([], |r| (0..n).map(|i| r.get::<_, Value>(i)).collect())?
        .collect()
}

/// Every entry and every break with all they hold that a split must keep:
/// who, which project and task, the times, the text, the status, the lock,
/// the source and the external ids, the zone, and who made and changed it
/// when. The organisation is not in it (it is what moves).
fn hours(conn: &Connection) -> rusqlite::Result<(Vec<Row>, Vec<Row>)> {
    let entries = rows_by(
        conn,
        &format!(
            "SELECT {} FROM time_entries ORDER BY id",
            ENTRY_COLUMNS.join(", ")
        ),
    )?;
    let breaks = rows_by(
        conn,
        &format!(
            "SELECT {} FROM breaks ORDER BY id",
            BREAK_COLUMNS.join(", ")
        ),
    )?;
    Ok((entries, breaks))
}

/// The columns of [`hours`]' entries, in order (the messages about a changed
/// entry name them).
const ENTRY_COLUMNS: &[&str] = &[
    "id",
    "user_id",
    "project_id",
    "task_id",
    "description",
    "start_at",
    "end_at",
    "status",
    "review_reason",
    "locked",
    "source",
    "external_source",
    "external_id",
    "zone_id",
    "zone_start_at",
    "taken_over_by",
    "billable",
    "billable_rate_cents",
    "created_by",
    "updated_by",
    "created_at",
    "updated_at",
];

/// The columns of [`hours`]' breaks, in order.
const BREAK_COLUMNS: &[&str] = &["id", "entry_id", "start_at", "end_at", "minutes"];

/// What differs between `want` and `got`, one line per row that differs:
/// "<kind> <id>: differs in <column>, <column>". It names the row by its id
/// and the columns that differ, never what they hold (that is the person's
/// text). At most [`MAX_PER_CHECK`] lines, then one that says there are more.
fn changed_rows(kind: &str, names: &[&str], want: &[Row], got: &[Row]) -> Vec<String> {
    let mut lines = Vec::new();
    for (w, g) in want.iter().zip(got).filter(|(w, g)| w != g) {
        if lines.len() == MAX_PER_CHECK {
            lines.push("and more of the same kind".to_string());
            break;
        }
        let id = match &w[0] {
            Value::Integer(id) => id.to_string(),
            _ => "?".to_string(),
        };
        let columns: Vec<&str> = names
            .iter()
            .zip(w.iter().zip(g))
            .filter(|(_, (a, b))| a != b)
            .map(|(name, _)| *name)
            .collect();
        lines.push(format!("{kind} {id}: differs in {}", columns.join(", ")));
    }
    lines
}

/// The entries and breaks that are not as they must be after the split (see
/// [`hours_after`]), as short lines (see [`changed_rows`]).
fn changed_hours(entries: (&[Row], &[Row]), breaks: (&[Row], &[Row])) -> Vec<String> {
    let mut problems = Vec::new();
    if entries.0.len() == entries.1.len() {
        problems.extend(changed_rows("entry", ENTRY_COLUMNS, entries.0, entries.1));
    } else {
        problems.push("the number of entries changed".to_string());
    }
    if breaks.0.len() == breaks.1.len() {
        problems.extend(changed_rows("break", BREAK_COLUMNS, breaks.0, breaks.1));
    } else {
        problems.push("the number of breaks changed".to_string());
    }
    problems
}

/// `hours` as they must be after the split: the same, except that the
/// project and task of the person's own entries are the copies where the
/// project or task was copied.
fn hours_after(mut entries: Vec<Row>, user_id: i64, projects: &Map, tasks: &Map) -> Vec<Row> {
    let follow = |v: &Value, map: &Map| match v {
        Value::Integer(id) => Value::Integer(mapped(map, *id)),
        other => other.clone(),
    };
    for row in &mut entries {
        if row[1] == Value::Integer(user_id) {
            row[2] = follow(&row[2], projects);
            row[3] = follow(&row[3], tasks);
        }
    }
    entries
}

/// Moves person `user_id` to an organisation of their own called `name`
/// (trimmed, 1 to [`MAX_NAME_CHARS`] characters), made like the one they
/// leave, and makes them its administrator. See the module documentation
/// for what moves, what is copied and what stays.
///
/// All of it is one write: the plan is made again inside it, the rows are
/// moved and copied, the split is written to the audit log (`split_in` in the
/// new organisation, `split_out` in the old one, both about the person), and
/// then [`mismatches`] and the times are checked. If anything is wrong,
/// nothing is kept.
pub fn apply(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    user_id: i64,
    name: &str,
) -> Result<SplitReport, SplitError> {
    let name = clean_name(name).ok_or(SplitError::Name)?;
    write(conn, || -> Result<SplitReport, SplitError> {
        if home_org(conn, user_id)?.is_none() {
            return Err(SplitError::NotFound);
        }
        org::ensure_member(conn, user_id)?;
        let plan = compute(conn, user_id)?.ok_or(SplitError::NotFound)?;
        if let Some(blocker) = plan.blockers.first() {
            return Err(SplitError::Blocked(*blocker));
        }
        let hours_before = hours(conn)?;
        let from = plan.from_org;
        let new = org::create(conn, name, &org::org(conn, from)?)?;

        // The clients, then the projects (which point at them), their tasks
        // and the tags. The new rows' ids are always above every old id (the
        // ids are AUTOINCREMENT), so a repoint never meets an id of the
        // other kind.
        let mut clients = Map::new();
        for c in &plan.clients_moved {
            move_row(conn, "clients", c.id, from, new)?;
            clients.insert(c.id, c.id);
        }
        for c in &plan.clients_copied {
            clients.insert(
                c.id,
                copy_row(conn, "clients", c.id, &[("org_id", Some(new))])?,
            );
        }
        let mut projects = Map::new();
        let mut tasks = Map::new();
        for p in &plan.projects_moved {
            let client: Option<i64> = conn.query_row(
                "SELECT client_id FROM projects WHERE id = ?1",
                params![p.id],
                |r| r.get(0),
            )?;
            move_row(conn, "projects", p.id, from, new)?;
            conn.execute(
                "UPDATE projects SET client_id = ?2 WHERE id = ?1",
                params![p.id, client.map(|c| mapped(&clients, c))],
            )?;
            projects.insert(p.id, p.id);
        }
        for p in &plan.projects_copied {
            let client: Option<i64> = conn.query_row(
                "SELECT client_id FROM projects WHERE id = ?1",
                params![p.id],
                |r| r.get(0),
            )?;
            let copy = copy_row(
                conn,
                "projects",
                p.id,
                &[
                    ("org_id", Some(new)),
                    ("client_id", client.map(|c| mapped(&clients, c))),
                ],
            )?;
            projects.insert(p.id, copy);
            let originals = id_set(conn, "SELECT id FROM tasks WHERE project_id = ?1", &[p.id])?;
            for task in originals {
                tasks.insert(
                    task,
                    copy_row(conn, "tasks", task, &[("project_id", Some(copy))])?,
                );
            }
        }
        let mut tags = Map::new();
        for t in &plan.tags_moved {
            move_row(conn, "tags", t.id, from, new)?;
            tags.insert(t.id, t.id);
        }
        for t in &plan.tags_copied {
            tags.insert(
                t.id,
                copy_row(conn, "tags", t.id, &[("org_id", Some(new))])?,
            );
        }

        // The person's own rows.
        let u = user_id;
        conn.execute(
            "UPDATE time_entries SET org_id = ?1 WHERE user_id = ?2",
            params![new, u],
        )?;
        for (old, copy) in projects.iter().filter(|(o, c)| o != c) {
            conn.execute(
                "UPDATE time_entries SET project_id = ?1 WHERE user_id = ?2 AND project_id = ?3",
                params![copy, u, old],
            )?;
            conn.execute(
                "UPDATE zones SET project_id = ?1 WHERE user_id = ?2 AND project_id = ?3",
                params![copy, u, old],
            )?;
            conn.execute(
                "UPDATE members SET workout_project_id = ?1
                  WHERE user_id = ?2 AND workout_project_id = ?3",
                params![copy, u, old],
            )?;
            conn.execute(
                "UPDATE pinned_projects SET project_id = ?1 WHERE user_id = ?2 AND project_id = ?3",
                params![copy, u, old],
            )?;
        }
        for (old, copy) in tasks.iter().filter(|(o, c)| o != c) {
            conn.execute(
                "UPDATE time_entries SET task_id = ?1 WHERE user_id = ?2 AND task_id = ?3",
                params![copy, u, old],
            )?;
        }
        for (old, copy) in tags.iter().filter(|(o, c)| o != c) {
            conn.execute(
                "UPDATE entry_tags SET tag_id = ?1 WHERE tag_id = ?2
                    AND entry_id IN (SELECT id FROM time_entries WHERE user_id = ?3)",
                params![copy, old, u],
            )?;
            conn.execute(
                "UPDATE zone_tags SET tag_id = ?1 WHERE tag_id = ?2
                    AND zone_id IN (SELECT id FROM zones WHERE user_id = ?3)",
                params![copy, old, u],
            )?;
        }
        conn.execute(
            "UPDATE absences SET org_id = ?1 WHERE user_id = ?2",
            params![new, u],
        )?;
        conn.execute(
            "UPDATE zones SET org_id = ?1 WHERE user_id = ?2",
            params![new, u],
        )?;
        conn.execute(
            "UPDATE exports SET org_id = ?1 WHERE subject_user_id = ?2",
            params![new, u],
        )?;
        conn.execute(
            "UPDATE members SET org_id = ?1, org_admin = 1 WHERE user_id = ?2",
            params![new, u],
        )?;

        move_history(conn, from, new, u, &plan)?;
        move_import_links(
            conn, from, new, u, &plan, &clients, &projects, &tasks, &tags,
        )?;

        // The split itself, in both organisations.
        let after = json!({
            "user_id": u,
            "from_org": from,
            "to_org": new,
            "name": name,
            "entries": plan.entries,
            "absences": plan.absences,
            "zones": plan.zones,
            "exports": plan.exports,
            "projects_moved": plan.projects_moved.len(),
            "projects_copied": plan.projects_copied.len(),
            "projects_left": plan.projects_left,
            "clients_moved": plan.clients_moved.len(),
            "clients_copied": plan.clients_copied.len(),
            "clients_left": plan.clients_left,
            "tags_moved": plan.tags_moved.len(),
            "tags_copied": plan.tags_copied.len(),
            "tags_left": plan.tags_left,
            // Which row of the new organisation is the copy of which row of
            // the old one (old id: new id), and the ids of the rows that
            // moved: the only record of it.
            "copied": {
                "clients": id_map(&clients),
                "projects": id_map(&projects),
                "tasks": id_map(&tasks),
                "tags": id_map(&tags),
            },
            "moved": {
                "clients": plan.clients_moved.iter().map(|c| c.id).collect::<Vec<_>>(),
                "projects": plan.projects_moved.iter().map(|p| p.id).collect::<Vec<_>>(),
                "tags": plan.tags_moved.iter().map(|t| t.id).collect::<Vec<_>>(),
            },
        });
        for (org_id, action) in [(new, "split_in"), (from, "split_out")] {
            record_at(
                conn,
                org_id,
                now,
                actor,
                Some(u),
                Subject::Org(org_id),
                action,
                None,
                Some(&after),
            )?;
        }

        // Nothing may refer across organisations, and no time may differ.
        let mut problems = mismatches(conn)?;
        let (entries_after, breaks_after) = hours(conn)?;
        let expected = hours_after(hours_before.0, u, &projects, &tasks);
        problems.extend(changed_hours(
            (&expected, &entries_after),
            (&hours_before.1, &breaks_after),
        ));
        if !problems.is_empty() {
            return Err(SplitError::Integrity(problems));
        }
        Ok(SplitReport {
            new_org_id: new,
            plan,
        })
    })
}

/// The history that goes with the person: the audit rows about them and
/// their rows, and about the projects, clients and tags that moved.
fn move_history(
    conn: &Connection,
    from: i64,
    new: i64,
    u: i64,
    plan: &SplitPlan,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE audit_log SET org_id = ?1
          WHERE subject_kind <> 'org'
            AND (subject_user_id = ?2
                 OR (subject_kind = 'member' AND subject_id = ?2)
                 OR (subject_kind = 'entry'
                     AND subject_id IN (SELECT id FROM time_entries WHERE user_id = ?2))
                 OR (subject_kind = 'break'
                     AND subject_id IN (SELECT b.id FROM breaks b
                                          JOIN time_entries t ON t.id = b.entry_id
                                         WHERE t.user_id = ?2))
                 OR (subject_kind = 'absence'
                     AND subject_id IN (SELECT id FROM absences WHERE user_id = ?2))
                 OR (subject_kind = 'zone'
                     AND subject_id IN (SELECT id FROM zones WHERE user_id = ?2))
                 OR (subject_kind = 'hook_key'
                     AND subject_id IN (SELECT id FROM hook_keys WHERE user_id = ?2))
                 OR (subject_kind = 'export'
                     AND subject_id IN (SELECT id FROM exports WHERE subject_user_id = ?2))
                 OR (subject_kind = 'zone_refusal'
                     AND subject_id IN (SELECT id FROM zone_refusals WHERE user_id = ?2)))",
        params![new, u],
    )?;
    for (kind, moved) in [
        ("project", &plan.projects_moved),
        ("client", &plan.clients_moved),
        ("tag", &plan.tags_moved),
    ] {
        for row in moved {
            conn.execute(
                "UPDATE audit_log SET org_id = ?1
                  WHERE subject_kind = ?2 AND subject_id = ?3 AND org_id = ?4",
                params![new, kind, row.id, from],
            )?;
        }
    }
    Ok(())
}

/// The import's links: the person's member links and the links of the rows
/// that moved go to the new organisation; the links of the rows that were
/// copied are copied with the copy's id; every tombstone is copied.
#[allow(clippy::too_many_arguments)]
fn move_import_links(
    conn: &Connection,
    from: i64,
    new: i64,
    u: i64,
    plan: &SplitPlan,
    clients: &Map,
    projects: &Map,
    tasks: &Map,
    tags: &Map,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE import_map SET org_id = ?1
          WHERE org_id = ?2 AND kind = 'member' AND local_id = ?3",
        params![new, from, u],
    )?;
    let moved_tasks: Vec<i64> = plan
        .projects_moved
        .iter()
        .map(|p| id_set(conn, "SELECT id FROM tasks WHERE project_id = ?1", &[p.id]))
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    let groups: [(&str, Vec<i64>, &Map); 4] = [
        (
            "client",
            plan.clients_moved.iter().map(|c| c.id).collect(),
            clients,
        ),
        (
            "project",
            plan.projects_moved.iter().map(|p| p.id).collect(),
            projects,
        ),
        ("task", moved_tasks, tasks),
        ("tag", plan.tags_moved.iter().map(|t| t.id).collect(), tags),
    ];
    for (kind, moved, map) in groups {
        for id in moved {
            conn.execute(
                "UPDATE import_map SET org_id = ?1
                  WHERE org_id = ?2 AND kind = ?3 AND local_id = ?4",
                params![new, from, kind, id],
            )?;
        }
        for (old, copy) in map.iter().filter(|(o, c)| o != c) {
            conn.execute(
                "INSERT INTO import_map (org_id, source, kind, external_id, local_id)
                 SELECT ?1, source, kind, external_id, ?2 FROM import_map
                  WHERE org_id = ?3 AND kind = ?4 AND local_id = ?5",
                params![new, copy, from, kind, old],
            )?;
        }
    }
    conn.execute(
        "INSERT OR IGNORE INTO import_tombstones (org_id, source, external_id, deleted_at)
         SELECT ?1, source, external_id, deleted_at FROM import_tombstones WHERE org_id = ?2",
        params![new, from],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// The check
// ---------------------------------------------------------------------------

/// The most messages one check gives (one more line says there are more).
/// The messages name rows by their ids and columns; none holds a person's
/// text.
pub const MAX_PER_CHECK: usize = 50;

/// SQL for the organisation of the person whose id `user` (an expression)
/// is: the member row's, or the first organisation for a person without a
/// row.
fn person_org(user: &str) -> String {
    format!("COALESCE((SELECT org_id FROM members WHERE user_id = {user}), {DEFAULT_ORG_ID})")
}

/// Whose organisation a row is in, for the references it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// The row's own `org_id`.
    Own,
    /// The organisation of the row it belongs to: `(parent table, the
    /// column that holds the parent's id)`.
    Via(&'static str, &'static str),
    /// The organisation of the person in this column.
    Person(&'static str),
}

/// How a column that holds an organisation, or points at a row that belongs
/// to one, is kept in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// The row's `org_id` is the organisation of the person in this column.
    OrgOfPerson(&'static str),
    /// The row it points at (in this table) is in the owner's organisation.
    SameOrg(&'static str, Owner),
    /// Checked by its own query in [`mismatches`].
    Custom(&'static str),
    /// Nothing to check, for this reason.
    Intrinsic(&'static str),
}

/// Every column of Puffin's tables that holds an organisation, or points at
/// a row that belongs to one (an organisation, a client, a project, a task,
/// a tag, a zone or an entry), and how [`mismatches`] keeps it in order. A
/// test compares this list with the schema (`org_id` columns and foreign keys
/// to those tables), so a column added later has to be decided on here;
/// [`mismatches`] builds its queries from it. `taken_over_by` and the
/// import's `local_id` have no foreign key but point at rows all the same.
pub const ORG_COLUMNS: &[(&str, &str, Check)] = &[
    (
        "clients",
        "org_id",
        Check::Intrinsic("its own organisation (moved or copied)"),
    ),
    (
        "projects",
        "org_id",
        Check::Intrinsic("its own organisation (moved or copied)"),
    ),
    (
        "projects",
        "client_id",
        Check::SameOrg("clients", Owner::Own),
    ),
    (
        "tasks",
        "project_id",
        Check::Intrinsic("a task is in its project's organisation"),
    ),
    (
        "tags",
        "org_id",
        Check::Intrinsic("its own organisation (moved or copied)"),
    ),
    (
        "members",
        "org_id",
        Check::Intrinsic("the person's organisation: what the others are compared with"),
    ),
    (
        "members",
        "workout_project_id",
        Check::SameOrg("projects", Owner::Own),
    ),
    (
        "pinned_projects",
        "project_id",
        Check::SameOrg("projects", Owner::Person("user_id")),
    ),
    ("zones", "org_id", Check::OrgOfPerson("user_id")),
    (
        "zones",
        "project_id",
        Check::SameOrg("projects", Owner::Own),
    ),
    (
        "zone_tags",
        "zone_id",
        Check::Intrinsic("belongs to its zone"),
    ),
    (
        "zone_tags",
        "tag_id",
        Check::SameOrg("tags", Owner::Via("zones", "zone_id")),
    ),
    ("time_entries", "org_id", Check::OrgOfPerson("user_id")),
    (
        "time_entries",
        "project_id",
        Check::SameOrg("projects", Owner::Own),
    ),
    (
        "time_entries",
        "task_id",
        Check::SameOrg("tasks", Owner::Own),
    ),
    (
        "time_entries",
        "zone_id",
        Check::SameOrg("zones", Owner::Own),
    ),
    (
        "time_entries",
        "taken_over_by",
        Check::SameOrg("time_entries", Owner::Own),
    ),
    (
        "entry_tags",
        "entry_id",
        Check::Intrinsic("belongs to its entry"),
    ),
    (
        "entry_tags",
        "tag_id",
        Check::SameOrg("tags", Owner::Via("time_entries", "entry_id")),
    ),
    (
        "breaks",
        "entry_id",
        Check::Intrinsic("belongs to its entry"),
    ),
    ("absences", "org_id", Check::OrgOfPerson("user_id")),
    (
        "zone_events",
        "zone_id",
        Check::Intrinsic("the zone keeps its id and its person"),
    ),
    (
        "zone_refusals",
        "zone_id",
        Check::Intrinsic("the zone keeps its id and its person"),
    ),
    (
        "zone_tombstones",
        "zone_id",
        Check::Intrinsic("the zone keeps its id and its person"),
    ),
    (
        "workouts",
        "entry_id",
        Check::Custom("its entry is the same person's"),
    ),
    (
        "imports",
        "org_id",
        Check::Intrinsic("the run log stays in the old organisation"),
    ),
    (
        "import_map",
        "org_id",
        Check::Intrinsic("compared with what local_id points at"),
    ),
    (
        "import_map",
        "local_id",
        Check::Custom("by kind: person, client, project, task, tag"),
    ),
    (
        "import_tombstones",
        "org_id",
        Check::Intrinsic("a deleted import is remembered in both"),
    ),
    (
        "audit_log",
        "org_id",
        Check::Intrinsic("history: the organisation the change was made in"),
    ),
    (
        "audit_log",
        "subject_id",
        Check::Intrinsic("history: a row of any kind"),
    ),
    ("exports", "org_id", Check::OrgOfPerson("subject_user_id")),
];

fn owner_org(owner: Owner) -> String {
    match owner {
        Owner::Own => "t.org_id".to_string(),
        Owner::Via(parent, column) => {
            format!("(SELECT org_id FROM {parent} WHERE id = t.{column})")
        }
        Owner::Person(column) => person_org(&format!("t.{column}")),
    }
}

/// The query of one column of [`ORG_COLUMNS`] (`None` for those that have
/// no query here).
fn column_check(table: &str, column: &str, check: Check) -> Option<String> {
    match check {
        Check::OrgOfPerson(user) => Some(format!(
            "SELECT '{table} ' || t.rowid || ' ({column}): in org ' || t.{column}
                    || ', but its person ' || t.{user} || ' is in org ' || {person}
               FROM {table} t
              WHERE t.{user} IS NOT NULL AND t.{column} <> {person}",
            person = person_org(&format!("t.{user}"))
        )),
        Check::SameOrg(target, owner) => {
            let there = if target == "tasks" {
                "(SELECT org_id FROM projects WHERE id = o.project_id)"
            } else {
                "o.org_id"
            };
            let here = owner_org(owner);
            Some(format!(
                "SELECT '{table} ' || t.rowid || ' ({column}): {target} ' || o.id
                        || ' is in org ' || {there} || ', not in org ' || {here}
                   FROM {table} t JOIN {target} o ON o.id = t.{column}
                  WHERE {there} <> {here}"
            ))
        }
        Check::Custom(_) | Check::Intrinsic(_) => None,
    }
}

/// Every reference between two organisations, as one line each. Empty on a
/// database that is in order: what [`ORG_COLUMNS`] lists is in the
/// organisation of whoever holds it (entries, zones, absences and exports
/// in their person's, their projects, tasks, tags and zones, the projects'
/// clients, the workout projects, the pins and the tags of zones and
/// entries in the owner's), and the import's links point at rows of their
/// own organisation; a workout's entry is the same person's.
pub fn mismatches(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut checks: Vec<String> = ORG_COLUMNS
        .iter()
        .filter_map(|(table, column, check)| column_check(table, column, *check))
        .collect();
    checks.push(
        "SELECT 'workouts ' || w.id || ' (entry_id): its entry ' || e.id
                || ' is another person''s'
           FROM workouts w JOIN time_entries e ON e.id = w.entry_id
          WHERE e.user_id <> w.user_id"
            .into(),
    );
    checks.push(format!(
        "SELECT 'import_map ' || im.org_id || '/member'
                || ': person ' || im.local_id || ' is in org ' || {person}
           FROM import_map im
          WHERE im.kind = 'member' AND im.org_id <> {person}",
        person = person_org("im.local_id")
    ));
    checks.push(import_map_check("project", "projects", "o.org_id"));
    checks.push(import_map_check("client", "clients", "o.org_id"));
    checks.push(import_map_check("tag", "tags", "o.org_id"));
    checks.push(
        "SELECT 'import_map ' || im.org_id || '/task: task ' || t.id
                || ' is of project ' || p.id || ' in org ' || p.org_id
           FROM import_map im JOIN tasks t ON t.id = im.local_id
                              JOIN projects p ON p.id = t.project_id
          WHERE im.kind = 'task' AND p.org_id <> im.org_id"
            .into(),
    );
    let mut found = Vec::new();
    for sql in checks {
        let mut rows: Vec<String> = conn
            .prepare(&format!("{sql} LIMIT {}", MAX_PER_CHECK + 1))?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if rows.len() > MAX_PER_CHECK {
            rows.truncate(MAX_PER_CHECK);
            rows.push("and more of the same kind".to_string());
        }
        found.extend(rows);
    }
    Ok(found)
}

/// The check of the import's links to one kind of row in an organisation's
/// own table.
fn import_map_check(kind: &str, table: &str, org: &str) -> String {
    format!(
        "SELECT 'import_map ' || im.org_id || '/{kind}: {kind} '
                || o.id || ' is in org ' || {org}
           FROM import_map im JOIN {table} o ON o.id = im.local_id
          WHERE im.kind = '{kind}' AND o.org_id <> im.org_id"
    )
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

/// The most lines of a refused split's list the page shows (each check gives
/// at most [`MAX_PER_CHECK`] of its own).
const MAX_SHOWN: usize = 100;

/// The name of the folder under the data directory that holds the copies,
/// and the label the copy of a split carries in its file name.
const BACKUP_DIR: &str = "backups";
/// The nightly clean-up tells a split's copy from an upgrade's by it.
pub const BACKUP_LABEL: &str = "split";

/// Held around the whole copy and move, so two requests for the same split
/// (a double click, two tabs) cannot both make a copy and move. Holds the
/// copies a refused split left behind, which the next run replaces.
static RUN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// A person moved by this process: the backup folder (which stands for the
/// installation), the person and the organisation they left. A late request
/// of a double click finds the person gone from the organisation; this tells
/// it from a person who never was there.
type Moved = (PathBuf, i64, i64);
static MOVED: Mutex<VecDeque<Moved>> = Mutex::new(VecDeque::new());
const MOVED_REMEMBERED: usize = 32;

/// Locks `m`, whatever happened to a thread that held it.
fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn remember_moved(dir: &FsPath, user_id: i64, org_id: i64) {
    let mut moved = locked(&MOVED);
    moved.push_back((dir.to_path_buf(), user_id, org_id));
    while moved.len() > MOVED_REMEMBERED {
        moved.pop_front();
    }
}

fn forget_moved(dir: &FsPath, user_id: i64, org_id: i64) {
    locked(&MOVED).retain(|(d, u, o)| !(d == dir && *u == user_id && *o == org_id));
}

fn was_moved(dir: &FsPath, user_id: i64, org_id: i64) -> bool {
    locked(&MOVED)
        .iter()
        .any(|(d, u, o)| d == dir && *u == user_id && *o == org_id)
}

/// Deletes a copy no move came of, with the kit's marker next to it.
fn remove_copy(copy: &FsPath) {
    let _ = std::fs::remove_file(copy);
    let mut marker = copy.as_os_str().to_owned();
    marker.push(".plaintext-secrets");
    let _ = std::fs::remove_file(marker);
}

/// A short fingerprint of what the page shows (the plan and whether an entry
/// is running). The form carries it back, and the server only compares: a
/// plan that changed since the page was drawn is shown again before it is
/// applied. It decides nothing else, so it needs no secret.
fn digest_of(l: &Loaded) -> String {
    use sha2::{Digest, Sha256};
    let text = format!("{:?}|{}|{}", l.plan, l.open_timer, l.open_zone);
    Sha256::digest(text.as_bytes())
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The routes of the split page.
pub fn router() -> Router<Core> {
    Router::new().route("/settings/org/people/{id}/split", on_get(page).post(submit))
}

/// The name as the new organisation gets it: trimmed, 1 to
/// [`MAX_NAME_CHARS`] characters; `None` otherwise.
fn clean_name(name: &str) -> Option<&str> {
    let name = name.trim();
    (!name.is_empty() && name.chars().count() <= MAX_NAME_CHARS).then_some(name)
}

/// The person the page is about.
struct Who {
    id: i64,
    /// The display name, or the user name when there is none.
    name: String,
    /// An administrator of the whole instance.
    instance_admin: bool,
    active: bool,
}

/// What the page shows: the person, the plan and what stands in the way.
struct Loaded {
    who: Who,
    plan: SplitPlan,
    /// A timer is running (an entry without an end that no zone made).
    open_timer: bool,
    /// A stay in a zone is running (an entry a zone made, without an end).
    open_zone: bool,
}

/// Person `id` with the plan for them, when they are a member of
/// organisation `org_id` (a person without a member row counts as one of the
/// first organisation); `None` for anyone else. Reads only.
fn load(conn: &Connection, org_id: i64, id: i64) -> rusqlite::Result<Option<Loaded>> {
    in_read_tx(conn, || -> rusqlite::Result<Option<Loaded>> {
        let who = conn
            .query_row(
                "SELECT CASE WHEN TRIM(u.display_name) = '' THEN u.username ELSE u.display_name END,
                        COALESCE(m.org_id, ?2), u.role = 'admin', u.active
                   FROM users u LEFT JOIN members m ON m.user_id = u.id
                  WHERE u.id = ?1",
                params![id, DEFAULT_ORG_ID],
                |r| {
                    Ok((
                        Who {
                            id,
                            name: r.get(0)?,
                            instance_admin: r.get(2)?,
                            active: r.get(3)?,
                        },
                        r.get::<_, i64>(1)?,
                    ))
                },
            )
            .optional()?;
        let Some((who, home)) = who else {
            return Ok(None);
        };
        if home != org_id {
            return Ok(None);
        }
        let Some(plan) = compute(conn, id)? else {
            return Ok(None);
        };
        let open = |zone: bool| {
            conn.query_row(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM time_entries
                      WHERE user_id = ?1 AND end_at IS NULL AND zone_id IS {} NULL)",
                    if zone { "NOT" } else { "" }
                ),
                params![id],
                |r| r.get::<_, bool>(0),
            )
        };
        Ok(Some(Loaded {
            plan,
            open_timer: open(false)?,
            open_zone: open(true)?,
            who,
        }))
    })?
}

/// A group of rows as the page lists them: what moves, what is copied (by
/// name) and how many stay.
struct Group {
    title: String,
    moved: String,
    copied: String,
    left: String,
}

/// One figure of the plan.
struct Count {
    label: String,
    n: i64,
}

/// What was typed, and what is wrong with it or with the split.
#[derive(Default)]
struct Typed {
    name: String,
    name_error: String,
    password_error: String,
    /// The copy of the database could not be made.
    backup_error: String,
    /// What the check after the move found (the move was undone).
    integrity: Vec<String>,
    /// The plan changed since the page was drawn.
    notice: String,
    /// A copy was written and then the move was refused: where it is.
    copy_note: String,
}

#[derive(Template)]
#[template(path = "org_split.html")]
struct SplitPage {
    ctx: PageCtx,
    name: String,
    lead: String,
    back: String,
    action: String,
    counts: Vec<Count>,
    groups: Vec<Group>,
    warnings: Vec<String>,
    blockers: Vec<String>,
    /// The person is alone in their organisation: nothing to move.
    no_change: bool,
    alone: String,
    typed_name: String,
    name_error: String,
    password_error: String,
    backup_error: String,
    integrity: Vec<String>,
    more: String,
    digest: String,
    notice: String,
    copy_note: String,
}

/// "a, b, c", or the word for none.
fn list(rows: &[Named]) -> String {
    if rows.is_empty() {
        i18n::t("org.split_none").to_string()
    } else {
        rows.iter()
            .map(|r| r.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn groups(plan: &SplitPlan) -> Vec<Group> {
    let group = |title: &'static str, moved: &[Named], copied: &[Named], left: i64| Group {
        title: i18n::t(title).to_string(),
        moved: list(moved),
        copied: list(copied),
        left: left.to_string(),
    };
    vec![
        group(
            "org.split_projects",
            &plan.projects_moved,
            &plan.projects_copied,
            plan.projects_left,
        ),
        group(
            "org.split_clients",
            &plan.clients_moved,
            &plan.clients_copied,
            plan.clients_left,
        ),
        group(
            "org.split_tags",
            &plan.tags_moved,
            &plan.tags_copied,
            plan.tags_left,
        ),
    ]
}

/// What stands in the way, in words (a person who is alone is not one: the
/// page says "no change" for that).
fn blockers(l: &Loaded) -> Vec<String> {
    let name = [("name", l.who.name.as_str())];
    let mut out = Vec::new();
    if l.plan.blockers.contains(&Blocker::OpenEntry) {
        if l.open_timer {
            out.push(i18n::tf("org.split_open_timer", &name));
        }
        if l.open_zone {
            out.push(i18n::tf("org.split_open_zone", &name));
        }
        if out.is_empty() {
            out.push(i18n::tf("org.split_open_entry", &name));
        }
    }
    out
}

fn alone(l: &Loaded) -> bool {
    l.plan.blockers.contains(&Blocker::AloneInOrg)
}

/// What to think about before the split; none of it stops it.
fn warnings(l: &Loaded) -> Vec<String> {
    let name = [("name", l.who.name.as_str())];
    let mut out = Vec::new();
    if l.who.instance_admin {
        out.push(i18n::tf("org.split_warn_admin", &name));
    }
    if !l.who.active {
        out.push(i18n::tf("org.split_warn_inactive", &name));
    }
    out
}

async fn render(
    core: &Core,
    user: &CurrentUser,
    jar: &SignedCookieJar,
    status: StatusCode,
    l: Loaded,
    mut typed: Typed,
) -> ApiResult<Response> {
    let (ctx, jar) = PageCtx::build(
        core,
        Some(user),
        jar,
        i18n::t("org.split_title"),
        "settings",
        "org",
    )
    .await;
    let p = &l.plan;
    let counts = [
        ("org.split_n_entries", p.entries),
        ("org.split_n_absences", p.absences),
        ("org.split_n_zones", p.zones),
        ("org.split_n_exports", p.exports),
    ]
    .into_iter()
    .map(|(key, n)| Count {
        label: i18n::t(key).to_string(),
        n,
    })
    .collect();
    let more = if typed.integrity.len() > MAX_SHOWN {
        let n = typed.integrity.len() - MAX_SHOWN;
        typed.integrity.truncate(MAX_SHOWN);
        i18n::tf("org.split_more", &[("n", &n.to_string())])
    } else {
        String::new()
    };
    let no_change = alone(&l);
    let digest = digest_of(&l);
    let page = SplitPage {
        ctx,
        lead: i18n::tf("org.split_lead", &[("name", &l.who.name)]),
        back: format!("/settings/org/people/{}", l.who.id),
        action: format!("/settings/org/people/{}/split", l.who.id),
        counts,
        groups: groups(p),
        warnings: if no_change { Vec::new() } else { warnings(&l) },
        blockers: if no_change { Vec::new() } else { blockers(&l) },
        no_change,
        alone: i18n::tf("org.split_alone", &[("name", &l.who.name)]),
        typed_name: typed.name,
        name_error: typed.name_error,
        password_error: typed.password_error,
        backup_error: typed.backup_error,
        integrity: typed.integrity,
        more,
        digest,
        notice: typed.notice,
        copy_note: typed.copy_note,
        name: l.who.name,
    };
    Ok((status, (jar, HtmlTemplate(page))).into_response())
}

/// The person `id` of the organisation the request works in, for an
/// instance administrator. Anyone else is refused, and a person of another
/// organisation (or nobody) is "not found".
async fn loaded(core: &Core, user: &CurrentUser, scope: &OrgScope, id: i64) -> ApiResult<Loaded> {
    user.require_admin()?;
    let org_id = scope.id();
    core.with_conn(move |c| load(c, org_id, id))
        .await?
        .ok_or(ApiError::NotFound)
}

async fn page(
    State(core): State<Core>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let l = loaded(&core, &user, &scope, id).await?;
    let typed = Typed {
        name: l.who.name.clone(),
        ..Typed::default()
    };
    render(&core, &user, &jar, StatusCode::OK, l, typed).await
}

/// Why the split did not happen.
enum Failed {
    /// The copy of the database could not be made; nothing was moved.
    Backup(String),
    /// Refused before the copy.
    Split(SplitError),
    /// Refused after the copy was written: nothing was moved, and the copy
    /// is still there.
    Refused(SplitError, PathBuf),
}

impl From<SplitError> for Failed {
    fn from(e: SplitError) -> Self {
        Failed::Split(e)
    }
}

impl From<rusqlite::Error> for Failed {
    fn from(e: rusqlite::Error) -> Self {
        Failed::Split(SplitError::Db(e))
    }
}

/// What one split is asked to do.
#[derive(Clone, Copy)]
struct Run<'a> {
    now: Timestamp,
    actor: Actor,
    /// The organisation the request works in, which the person must be in.
    org_id: i64,
    user_id: i64,
    name: &'a str,
    /// The folder of the copies.
    dir: &'a FsPath,
    /// What the page showed, see [`digest_of`].
    digest: &'a str,
}

/// What came of a run that was not refused.
enum Outcome {
    Moved(Box<SplitReport>, PathBuf),
    /// The person is not in the organisation any more: another request for
    /// the same split got there first. Nothing was done.
    AlreadyMoved,
    /// The plan is not the one the page showed. Nothing was done.
    Changed,
}

/// Makes the copy of the database in `dir`, then moves the person: the copy
/// is done before the first row moves.
///
/// One run at a time, so a second request for the same split (a double
/// click, two tabs) waits, finds the person already gone and does nothing:
/// no second copy and no false "not moved". Once it has the turn, the person
/// and the plan are read again. A split that would be refused anyway (no
/// such person, blockers, a plan other than the one the page showed) is
/// refused before the copy is made, so a refusal leaves no file. A copy that
/// a refused move left behind is replaced by the next run's.
fn split_after_backup(conn: &Connection, run: &Run<'_>) -> Result<Outcome, Failed> {
    let Run {
        now,
        actor,
        org_id,
        user_id,
        name,
        dir,
        digest,
    } = *run;
    let mut unused = locked(&RUN);
    let Some(fresh) = load(conn, org_id, user_id)? else {
        // Gone since the page was read: "already moved" only if a request of
        // this process moved them; a person deleted in the gap is simply not
        // found.
        return if was_moved(dir, user_id, org_id) {
            Ok(Outcome::AlreadyMoved)
        } else {
            Err(SplitError::NotFound.into())
        };
    };
    if let Some(blocker) = fresh.plan.blockers.first() {
        return Err(SplitError::Blocked(*blocker).into());
    }
    if digest_of(&fresh) != digest {
        return Ok(Outcome::Changed);
    }
    unused.retain(|copy| {
        let here = copy.parent() == Some(dir);
        if here {
            remove_copy(copy);
        }
        !here
    });
    let copy = vole_kit::db::migrate::backup_before_migration(conn, dir, BACKUP_LABEL)
        .map_err(|e| Failed::Backup(e.to_string()))?;
    // Remembered before the move, so a request that finds the person gone
    // finds this too.
    remember_moved(dir, user_id, org_id);
    match apply(conn, now, actor, user_id, name) {
        Ok(report) => Ok(Outcome::Moved(Box::new(report), copy)),
        Err(e) => {
            forget_moved(dir, user_id, org_id);
            unused.push(copy.clone());
            Err(Failed::Refused(e, copy))
        }
    }
}

fn form_value(body: &[u8], key: &str) -> String {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
        .unwrap_or_default()
}

/// Back to the organisation page: someone (or an earlier click) already did
/// the split.
fn already_moved(jar: SignedCookieJar) -> Response {
    let jar = flash(jar, "info", i18n::t("org.split_already"));
    (jar, Redirect::to("/settings/org")).into_response()
}

/// The split: the name, then the password of whoever asks (throttled like
/// the other dangerous actions), then a copy of the database, then the move.
/// Every refusal shows the page again with what was typed and changes
/// nothing.
async fn submit(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    let dir = puffin.data_dir.join(BACKUP_DIR);
    let l = match loaded(&core, &user, &scope, id).await {
        Err(ApiError::NotFound) if was_moved(&dir, id, scope.id()) => {
            return Ok(already_moved(jar));
        }
        other => other?,
    };
    let typed_name = form_value(&body, "name");
    let digest = form_value(&body, "digest");
    let mut typed = Typed {
        name: typed_name.clone(),
        ..Typed::default()
    };
    let refuse = |l, typed| {
        render(
            &core,
            &user,
            &jar,
            StatusCode::UNPROCESSABLE_ENTITY,
            l,
            typed,
        )
    };
    if !l.plan.blockers.is_empty() {
        return refuse(l, typed).await;
    }
    // The plan is not the one the form was drawn from: show the new one
    // first, before the password counts as an attempt.
    if digest_of(&l) != digest {
        typed.notice = i18n::t("org.split_changed").to_string();
        return refuse(l, typed).await;
    }
    let Some(name) = clean_name(&typed_name).map(str::to_string) else {
        typed.name_error = i18n::t("org.err_name").to_string();
        return refuse(l, typed).await;
    };
    let password = form_value(&body, "password");
    if let Err(message) = crate::privacy::confirm_password(&core, &user, password).await? {
        typed.password_error = message;
        return refuse(l, typed).await;
    }

    let now = puffin.clock.now();
    let actor = Actor::User(user.id);
    let org_id = scope.id();
    let new_name = name.clone();
    let run_dir = dir.clone();
    let result = core
        .with_conn(move |c| {
            let run = Run {
                now,
                actor,
                org_id,
                user_id: id,
                name: &new_name,
                dir: &run_dir,
                digest: &digest,
            };
            Ok(split_after_backup(c, &run))
        })
        .await?;
    match result {
        Ok(Outcome::Moved(report, copy)) => {
            // A solidtime upload waiting for its import: the person's own,
            // or one that would import their time again.
            puffin.imports.forget_user(id);
            tracing::info!(
                actor = user.id,
                person = id,
                to_org = report.new_org_id,
                entries = report.plan.entries,
                "a person was moved to an organisation of their own"
            );
            let message = i18n::tf(
                "org.split_done",
                &[
                    ("name", &l.who.name),
                    ("org", &name),
                    ("path", &copy.display().to_string()),
                ],
            );
            let jar = flash(jar, "success", message);
            Ok((jar, Redirect::to("/settings/org")).into_response())
        }
        Ok(Outcome::AlreadyMoved) => Ok(already_moved(jar)),
        Ok(Outcome::Changed) => {
            let fresh = loaded(&core, &user, &scope, id).await?;
            typed.notice = i18n::t("org.split_changed").to_string();
            refuse(fresh, typed).await
        }
        Err(Failed::Backup(err)) => {
            tracing::error!(%err, "the copy of the database before a split could not be made");
            typed.backup_error = i18n::t("org.split_err_backup").to_string();
            render(
                &core,
                &user,
                &jar,
                StatusCode::INTERNAL_SERVER_ERROR,
                l,
                typed,
            )
            .await
        }
        Err(Failed::Refused(SplitError::Integrity(lines), copy)) => {
            tracing::error!(
                lines = lines.len(),
                "a split was undone: the data was not in order"
            );
            typed.integrity = lines;
            typed.copy_note = copy_note(&copy);
            refuse(l, typed).await
        }
        // The state changed between the page and the move (a timer was
        // started): show it as it is, and where the copy is.
        Err(Failed::Refused(
            SplitError::Blocked(_) | SplitError::NotFound | SplitError::Name,
            copy,
        )) => {
            let fresh = loaded(&core, &user, &scope, id).await?;
            typed.copy_note = copy_note(&copy);
            refuse(fresh, typed).await
        }
        Err(Failed::Refused(SplitError::Db(e), _)) => Err(ApiError::internal(e)),
        // The state changed before the copy (a timer was started, the
        // person was moved by someone else): show it as it is.
        Err(Failed::Split(SplitError::Db(e))) => Err(ApiError::internal(e)),
        Err(Failed::Split(_)) => {
            let fresh = loaded(&core, &user, &scope, id).await?;
            refuse(fresh, typed).await
        }
    }
}

/// Says that a copy was written although nothing moved.
fn copy_note(copy: &FsPath) -> String {
    i18n::tf(
        "org.split_copy_kept",
        &[("path", &copy.display().to_string())],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_read_transaction_ends_when_the_work_panics() {
        let conn = Connection::open_in_memory().unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            in_read_tx(&conn, || {
                assert!(
                    !conn.is_autocommit(),
                    "the work runs inside the transaction"
                );
                panic!("the work fails");
            })
        }));
        assert!(result.is_err());
        assert!(conn.is_autocommit(), "the transaction was rolled back");
    }

    #[test]
    fn the_read_transaction_ends_after_the_work_and_leaves_a_callers_alone() {
        let conn = Connection::open_in_memory().unwrap();
        assert_eq!(in_read_tx(&conn, || 7).unwrap(), 7);
        assert!(conn.is_autocommit());
        // Inside the caller's own transaction: no new one, and it stays.
        conn.execute_batch("BEGIN").unwrap();
        assert_eq!(in_read_tx(&conn, || 8).unwrap(), 8);
        assert!(!conn.is_autocommit());
        conn.execute_batch("ROLLBACK").unwrap();
    }

    /// A database with no people, as far as the split reads them.
    fn empty_people() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, username TEXT, display_name TEXT,
                                 role TEXT, active INTEGER);
             CREATE TABLE members (user_id INTEGER PRIMARY KEY, org_id INTEGER);",
        )
        .unwrap();
        conn
    }

    fn run_for(dir: &FsPath, user_id: i64) -> Run<'_> {
        Run {
            now: Timestamp::UNIX_EPOCH,
            actor: Actor::User(1),
            org_id: 1,
            user_id,
            name: "Name",
            dir,
            digest: "",
        }
    }

    #[test]
    fn a_person_deleted_in_the_gap_is_not_found_not_already_moved() {
        let conn = empty_people();
        let dir = FsPath::new("gap-test-never-moved");
        let outcome = split_after_backup(&conn, &run_for(dir, 77));
        assert!(
            matches!(outcome, Err(Failed::Split(SplitError::NotFound))),
            "a person nobody moved is a plain not found"
        );
    }

    #[test]
    fn a_person_this_process_moved_is_already_moved() {
        let conn = empty_people();
        let dir = FsPath::new("gap-test-moved");
        remember_moved(dir, 78, 1);
        let outcome = split_after_backup(&conn, &run_for(dir, 78));
        forget_moved(dir, 78, 1);
        assert!(matches!(outcome, Ok(Outcome::AlreadyMoved)));
    }
}
