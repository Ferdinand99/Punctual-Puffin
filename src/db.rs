//! Puffin's migration set. The pool, the runner and the core tables (users,
//! sessions, settings) are vole-kit's.

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rusqlite::Connection;
use rusqlite::types::Type;
use vole_kit::db::migrate::{self, MigrationError, MigrationSet};

/// Puffin's own migrations, sorted by name. They run after the kit's core set.
const MIGRATION_FILES: &[(&str, &str)] = &[(
    "0001_puffin.sql",
    include_str!("../migrations/0001_puffin.sql"),
)];

fn migrations() -> Vec<(String, String)> {
    MIGRATION_FILES
        .iter()
        .map(|(name, sql)| ((*name).to_string(), (*sql).to_string()))
        .collect()
}

fn no_fixups(_: &mut Connection) -> Result<(), MigrationError> {
    Ok(())
}

/// The kit's core set first, then Puffin's (a fresh product: nothing to adopt).
pub static MIGRATIONS: MigrationSet = MigrationSet {
    core: migrate::CORE,
    adopt_core: None,
    migrations,
    fk_off_marker: "-- pf:foreign_keys=off",
    baseline: None,
    after: no_fixups,
};

/// Runs `f` as one write: all of it is kept or none of it.
///
/// Outside a transaction it is `BEGIN IMMEDIATE`, so the write lock is taken
/// before the first read: a second writer then waits for it (the pool's busy
/// timeout) instead of failing with "database is locked" when it tries to
/// turn its read into a write. Inside a caller's transaction it is a
/// savepoint, so writes compose (for example a timer start that stops the
/// running entry and inserts a new one).
pub fn write<T, E>(conn: &Connection, f: impl FnOnce() -> Result<T, E>) -> Result<T, E>
where
    E: From<rusqlite::Error>,
{
    if conn.is_autocommit() {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        return match f() {
            Ok(value) => match conn.execute_batch("COMMIT") {
                Ok(()) => Ok(value),
                Err(e) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(e.into())
                }
            },
            Err(e) => {
                // Best effort: the error the caller needs is `f`'s.
                let _ = conn.execute_batch("ROLLBACK");
                Err(e)
            }
        };
    }
    conn.execute_batch("SAVEPOINT puffin_write")?;
    let done = f().and_then(|value| {
        conn.execute_batch("RELEASE puffin_write")?;
        Ok(value)
    });
    if done.is_err() {
        let _ = conn.execute_batch("ROLLBACK TO puffin_write");
        let _ = conn.execute_batch("RELEASE puffin_write");
    }
    done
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
