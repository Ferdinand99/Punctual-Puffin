//! The audit log: who changed what, with the value before and after.

use jiff::Timestamp;
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::db::{parse_ts_at, ts};

/// Who made a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    User(i64),
    /// The app itself (a zone, a workout, the ticker).
    System,
}

impl Actor {
    /// The user id, or `None` for the system (stored as NULL).
    pub fn user_id(&self) -> Option<i64> {
        match self {
            Actor::User(id) => Some(*id),
            Actor::System => None,
        }
    }
}

/// What was changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subject {
    Entry(i64),
    Break(i64),
    Absence(i64),
    Project(i64),
    Client(i64),
    Tag(i64),
    Zone(i64),
    HookKey(i64),
    /// A person's own settings (weekly target, vacation days, workout
    /// project); the id is the user's.
    Member(i64),
    /// A file handed out (a row in `exports`).
    Export(i64),
    /// A stay a zone made no entry of, because the person's other entries
    /// covered it (a row in `zone_refusals`).
    ZoneRefusal(i64),
    /// An organisation; the id is the organisation's own.
    Org(i64),
}

impl Subject {
    /// The stored `subject_kind`.
    pub fn kind(&self) -> &'static str {
        match self {
            Subject::Entry(_) => "entry",
            Subject::Break(_) => "break",
            Subject::Absence(_) => "absence",
            Subject::Project(_) => "project",
            Subject::Client(_) => "client",
            Subject::Tag(_) => "tag",
            Subject::Zone(_) => "zone",
            Subject::HookKey(_) => "hook_key",
            Subject::Member(_) => "member",
            Subject::Export(_) => "export",
            Subject::ZoneRefusal(_) => "zone_refusal",
            Subject::Org(_) => "org",
        }
    }

    /// The stored `subject_id` (the organisation's own id for `Org`).
    pub fn id(&self) -> i64 {
        match self {
            Subject::Entry(id)
            | Subject::Break(id)
            | Subject::Absence(id)
            | Subject::Project(id)
            | Subject::Client(id)
            | Subject::Tag(id)
            | Subject::Zone(id)
            | Subject::HookKey(id)
            | Subject::Member(id)
            | Subject::Export(id)
            | Subject::ZoneRefusal(id)
            | Subject::Org(id) => *id,
        }
    }
}

/// One row of the log.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditRow {
    pub id: i64,
    pub at: Timestamp,
    /// `None` = the system.
    pub actor_user_id: Option<i64>,
    /// Whose data it is, if it is one person's.
    pub subject_user_id: Option<i64>,
    pub subject_kind: String,
    pub subject_id: i64,
    pub action: String,
    pub before: Option<Value>,
    pub after: Option<Value>,
}

/// Writes a row at `at`, which is the app's clock (`Puffin::clock`), never the
/// wall clock, so that a test driving a manual clock sees its own times.
/// Returns the row's id. `org_id` is the organisation the row belongs to: the
/// one the changed data is in (a person's own things go to the person's
/// organisation). `before` and `after` are the values as JSON (`None` =
/// none, e.g. a create has no before).
#[allow(clippy::too_many_arguments)]
pub fn record_at(
    conn: &Connection,
    org_id: i64,
    at: Timestamp,
    actor: Actor,
    subject_user: Option<i64>,
    subject: Subject,
    action: &str,
    before: Option<&Value>,
    after: Option<&Value>,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO audit_log
             (org_id, at, actor_user_id, subject_user_id, subject_kind, subject_id,
              action, before_json, after_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            org_id,
            ts(at),
            actor.user_id(),
            subject_user,
            subject.kind(),
            subject.id(),
            action,
            before.map(Value::to_string),
            after.map(Value::to_string),
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

fn json_col(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Option<Value>> {
    let text: Option<String> = r.get(i)?;
    text.map(|t| {
        serde_json::from_str(&t).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e))
        })
    })
    .transpose()
}

/// The log of one subject, oldest first.
pub fn for_subject(conn: &Connection, subject: Subject) -> rusqlite::Result<Vec<AuditRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, at, actor_user_id, subject_user_id, subject_kind, subject_id,
                action, before_json, after_json
           FROM audit_log WHERE subject_kind = ?1 AND subject_id = ?2
          ORDER BY id",
    )?;
    stmt.query_map(params![subject.kind(), subject.id()], |r| {
        Ok(AuditRow {
            id: r.get(0)?,
            at: parse_ts_at(&r.get::<_, String>(1)?, 1)?,
            actor_user_id: r.get(2)?,
            subject_user_id: r.get(3)?,
            subject_kind: r.get(4)?,
            subject_id: r.get(5)?,
            action: r.get(6)?,
            before: json_col(r, 7)?,
            after: json_col(r, 8)?,
        })
    })?
    .collect()
}
