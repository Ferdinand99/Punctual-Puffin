//! Puffin's migration set. The pool, the runner and the core tables (users,
//! sessions, settings) are vole-kit's.

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rusqlite::Connection;
use rusqlite::types::Type;
use vole_kit::db::migrate::{self, MigrationError, MigrationSet};

/// Puffin's own migrations, sorted by name. They run after the kit's core set.
const MIGRATION_FILES: &[(&str, &str)] = &[
    (
        "0001_puffin.sql",
        include_str!("../migrations/0001_puffin.sql"),
    ),
    (
        "0002_zone_reconcile.sql",
        include_str!("../migrations/0002_zone_reconcile.sql"),
    ),
    (
        "0003_followups.sql",
        include_str!("../migrations/0003_followups.sql"),
    ),
    (
        "0004_clients_tags.sql",
        include_str!("../migrations/0004_clients_tags.sql"),
    ),
    (
        "0005_privacy.sql",
        include_str!("../migrations/0005_privacy.sql"),
    ),
    (
        "0006_import.sql",
        include_str!("../migrations/0006_import.sql"),
    ),
];

fn migrations() -> Vec<(String, String)> {
    MIGRATION_FILES
        .iter()
        .map(|(name, sql)| ((*name).to_string(), (*sql).to_string()))
        .collect()
}

/// Run after the migrations at every start: puts back what a later kit
/// migration could have dropped. Migration 0005's trigger lives on the
/// kit's `users` table, and SQLite drops a table's triggers when a migration
/// rebuilds the table; without it, deleting an account would leave its
/// import links behind.
fn after_migrations(conn: &mut Connection) -> Result<(), MigrationError> {
    conn.execute_batch(IMPORT_LINKS_TRIGGER)?;
    Ok(())
}

/// The trigger of `0005_privacy.sql`, created when it is missing.
pub const IMPORT_LINKS_TRIGGER: &str = "
CREATE TRIGGER IF NOT EXISTS users_delete_import_links AFTER DELETE ON users
BEGIN
    DELETE FROM import_map WHERE kind = 'member' AND local_id = OLD.id;
END;";

/// The kit's core set first, then Puffin's (a fresh product: nothing to adopt).
pub static MIGRATIONS: MigrationSet = MigrationSet {
    core: migrate::CORE,
    adopt_core: None,
    migrations,
    fk_off_marker: "-- pf:foreign_keys=off",
    baseline: None,
    after: after_migrations,
};

/// Runs `f` as one write: all of it is kept or none of it.
///
/// Outside a transaction it is `BEGIN IMMEDIATE`, so the write lock is taken
/// before the first read: a second writer then waits for it (the pool's busy
/// timeout) instead of failing with "database is locked" when it tries to
/// turn its read into a write. Inside a caller's transaction it is a
/// savepoint, so writes compose (for example a timer start that stops the
/// running entry and inserts a new one).
///
/// When `f` fails, or panics, everything it wrote is undone, so the
/// connection never goes back to the pool in the middle of a transaction.
pub fn write<T, E>(conn: &Connection, f: impl FnOnce() -> Result<T, E>) -> Result<T, E>
where
    E: From<rusqlite::Error>,
{
    let nested = !conn.is_autocommit();
    if nested {
        conn.execute_batch("SAVEPOINT puffin_write")?;
    } else {
        conn.execute_batch("BEGIN IMMEDIATE")?;
    }
    // Undoes the write unless it is defused: on an error from `f` or the
    // commit, and while unwinding from a panic in `f`.
    let mut guard = Undo {
        conn,
        nested,
        armed: true,
    };
    let value = f()?;
    let done = if nested {
        conn.execute_batch("RELEASE puffin_write")
    } else {
        conn.execute_batch("COMMIT")
    };
    done?;
    guard.armed = false;
    Ok(value)
}

/// Undoes the write [`write`] started when it is dropped (an error or a
/// panic). Best effort: the error the caller needs is the first one.
struct Undo<'a> {
    conn: &'a Connection,
    nested: bool,
    armed: bool,
}

impl Drop for Undo<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self.nested {
            let _ = self.conn.execute_batch("ROLLBACK TO puffin_write");
            let _ = self.conn.execute_batch("RELEASE puffin_write");
        } else if !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

/// The stored form of a time: UTC, whole seconds, `YYYY-MM-DDTHH:MM:SSZ`.
pub fn ts(t: Timestamp) -> String {
    whole_seconds(t).strftime(TS_FORMAT).to_string()
}

/// `t` rounded down to the whole second: the instant [`ts`] stores.
pub fn whole_seconds(t: Timestamp) -> Timestamp {
    // Round down (as_second truncates towards zero, which differs before 1970).
    let floor = t.as_second() - i64::from(t.subsec_nanosecond() < 0);
    Timestamp::from_second(floor).unwrap_or(t)
}

const TS_FORMAT: &str = "%Y-%m-%dT%H:%M:%SZ";

/// Reads a stored time. Strict: only the form [`ts`] writes is accepted, so a
/// value in another form (a space instead of `T`, an offset, no `Z`) is an
/// error instead of a silent guess.
pub fn parse_ts(s: &str) -> rusqlite::Result<Timestamp> {
    parse_ts_at(s, 0)
}

/// [`parse_ts`] for the value in column `col` of a row, so that the error names
/// the column.
pub fn parse_ts_at(s: &str, col: usize) -> rusqlite::Result<Timestamp> {
    let bad = |why: String| rusqlite::Error::FromSqlConversionFailure(col, Type::Text, why.into());
    let parsed = jiff::fmt::strtime::parse(TS_FORMAT, s)
        .and_then(|t| t.to_datetime())
        .and_then(|dt| dt.to_zoned(TimeZone::UTC))
        .map_err(|e| bad(format!("not a stored time ({s:?}): {e}")))?
        .timestamp();
    if ts(parsed) != s {
        return Err(bad(format!("not a stored time ({s:?})")));
    }
    Ok(parsed)
}

macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            /// Every value, in the order of the schema's `CHECK`.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            /// The text stored in the database.
            pub fn as_str(&self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }

            /// The value stored as `s`, or `None` for anything else.
            pub fn parse(s: &str) -> Option<Self> {
                match s {
                    $($text => Some($name::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

text_enum! {
    /// Where an entry came from (`time_entries.source`).
    Source {
        Manual => "manual",
        Timer => "timer",
        Zone => "zone",
        Workout => "workout",
        Import => "import",
    }
}

text_enum! {
    /// Whether an entry is settled (`time_entries.status`).
    Status {
        Ok => "ok",
        NeedsReview => "needs_review",
    }
}

text_enum! {
    /// Why an entry needs a look (`time_entries.review_reason`).
    ReviewReason {
        AutoClosed => "auto_closed",
        StoppedByOther => "stopped_by_other",
        LateEvent => "late_event",
        EditedByOther => "edited_by_other",
        WorkoutChanged => "workout_changed",
        PossibleDuplicate => "possible_duplicate",
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::*;

    fn table() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (v INTEGER NOT NULL)")
            .unwrap();
        conn
    }

    fn count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap()
    }

    fn add(conn: &Connection, v: i64) -> rusqlite::Result<()> {
        conn.execute("INSERT INTO t (v) VALUES (?1)", [v])
            .map(|_| ())
    }

    #[test]
    fn write_keeps_all_or_nothing() {
        let conn = table();
        write(&conn, || add(&conn, 1)).unwrap();
        let failed: rusqlite::Result<()> = write(&conn, || {
            add(&conn, 2)?;
            Err(rusqlite::Error::QueryReturnedNoRows)
        });
        assert!(failed.is_err());
        assert_eq!(count(&conn), 1);
        assert!(conn.is_autocommit());
    }

    #[test]
    fn a_panic_inside_write_rolls_back() {
        let conn = table();
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _: rusqlite::Result<()> = write(&conn, || {
                add(&conn, 1)?;
                panic!("boom");
            });
        }));
        assert!(result.is_err());
        // No transaction left open, nothing kept, and the next write works.
        assert!(conn.is_autocommit());
        assert_eq!(count(&conn), 0);
        write(&conn, || add(&conn, 2)).unwrap();
        assert_eq!(count(&conn), 1);
    }

    #[test]
    fn a_panic_inside_a_nested_write_undoes_only_its_part() {
        let conn = table();
        conn.execute_batch("BEGIN").unwrap();
        add(&conn, 1).unwrap();
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _: rusqlite::Result<()> = write(&conn, || {
                add(&conn, 2)?;
                panic!("boom");
            });
        }));
        assert!(result.is_err());
        // The caller's transaction is still open, without the savepoint.
        assert!(!conn.is_autocommit());
        conn.execute_batch("COMMIT").unwrap();
        let kept: Vec<i64> = conn
            .prepare("SELECT v FROM t")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(kept, [1]);
    }
}
