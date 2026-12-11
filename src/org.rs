//! The organisation (one row, id 1) and its members.

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};
use vole_kit::db::settings;

use crate::period::HolidayCalendar;

/// The id of the one organisation.
pub const ORG_ID: i64 = 1;

/// The organisation's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Org {
    pub id: i64,
    pub name: String,
    /// IANA name; used for display, day limits and weeks.
    pub timezone: String,
    /// Whether an admin may see every member's entries.
    pub admin_sees_all: bool,
    /// A running timer is closed and marked for review after this many hours.
    pub max_timer_hours: i64,
    /// The public holidays that lower the weekly target.
    pub holiday_calendar: HolidayCalendar,
}

/// The organisation (the row with id 1).
pub fn org(conn: &Connection) -> rusqlite::Result<Org> {
    conn.query_row(
        "SELECT id, name, timezone, admin_sees_all, max_timer_hours, holiday_calendar
           FROM organisations WHERE id = ?1",
        params![ORG_ID],
        |r| {
            let cal: String = r.get(5)?;
            Ok(Org {
                id: r.get(0)?,
                name: r.get(1)?,
                timezone: r.get(2)?,
                admin_sees_all: r.get(3)?,
                max_timer_hours: r.get(4)?,
                holiday_calendar: HolidayCalendar::parse(&cal).ok_or_else(|| {
                    rusqlite::Error::FromSqlConversionFailure(
                        5,
                        Type::Text,
                        format!("unexpected holiday calendar {cal:?}").into(),
                    )
                })?,
            })
        },
    )
}

/// Saves the organisation. The time zone is also written to the kit's
/// `timezone` setting, so the kit's pages and Puffin agree. Both writes are
/// one unit (`db::write`), so it also works inside the caller's transaction.
/// Fails with `QueryReturnedNoRows` when there is no organisation `org.id`.
pub fn update_org(conn: &Connection, org: &Org) -> rusqlite::Result<()> {
    crate::db::write(conn, || write_org(conn, org))
}

fn write_org(conn: &Connection, org: &Org) -> rusqlite::Result<()> {
    let rows = conn.execute(
        "UPDATE organisations
            SET name = ?2, timezone = ?3, admin_sees_all = ?4, max_timer_hours = ?5,
                holiday_calendar = ?6
          WHERE id = ?1",
        params![
            org.id,
            org.name,
            org.timezone,
            org.admin_sees_all,
            org.max_timer_hours,
            org.holiday_calendar.as_str()
        ],
    )?;
    if rows == 0 {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    settings::set(conn, settings::TIMEZONE, &org.timezone)
}

/// A person who tracks time: the kit's user plus Puffin's per-person settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub user_id: i64,
    pub org_id: i64,
    /// The display name, or the user name when there is none.
    pub display_name: String,
    pub is_admin: bool,
    /// Minutes per week (37,5 h = 2250), always a multiple of five so that a
    /// full day is whole minutes; `None` = no target.
    pub weekly_target_min: Option<i64>,
    /// The project a workout entry goes to; `None` = no project.
    pub workout_project_id: Option<i64>,
    /// Vacation days per calendar year; `None` = not set (the default,
    /// [`DEFAULT_VACATION_DAYS`], applies).
    pub vacation_days: Option<i64>,
}

/// Vacation days per calendar year for a person who has not set their own.
pub const DEFAULT_VACATION_DAYS: i64 = 25;

impl Member {
    /// The vacation days per calendar year, the default when not set.
    pub fn vacation_days_or_default(&self) -> i64 {
        self.vacation_days.unwrap_or(DEFAULT_VACATION_DAYS)
    }
}

const MEMBER_SELECT: &str = "SELECT m.user_id, m.org_id,
        CASE WHEN TRIM(u.display_name) = '' THEN u.username ELSE u.display_name END,
        u.role = 'admin', m.weekly_target_min, m.workout_project_id, m.vacation_days
   FROM members m JOIN users u ON u.id = m.user_id";

fn member_row(r: &Row<'_>) -> rusqlite::Result<Member> {
    Ok(Member {
        user_id: r.get(0)?,
        org_id: r.get(1)?,
        display_name: r.get(2)?,
        is_admin: r.get(3)?,
        weekly_target_min: r.get(4)?,
        workout_project_id: r.get(5)?,
        vacation_days: r.get(6)?,
    })
}

/// The member row of `user_id`, made at the first visit. Fails when the user
/// does not exist.
pub fn ensure_member(conn: &Connection, user_id: i64) -> rusqlite::Result<Member> {
    // Read first: the row exists on every visit but the first, and a write
    // would take the database's write lock each time.
    if let Some(found) = member(conn, user_id)? {
        return Ok(found);
    }
    conn.execute(
        "INSERT OR IGNORE INTO members (user_id, org_id) VALUES (?1, ?2)",
        params![user_id, ORG_ID],
    )?;
    conn.query_row(
        &format!("{MEMBER_SELECT} WHERE m.user_id = ?1"),
        params![user_id],
        member_row,
    )
}

/// The member row of `user_id`, if it has been made (also for a user who is
/// no longer active, so their entries stay readable).
pub fn member(conn: &Connection, user_id: i64) -> rusqlite::Result<Option<Member>> {
    conn.query_row(
        &format!("{MEMBER_SELECT} WHERE m.user_id = ?1"),
        params![user_id],
        member_row,
    )
    .optional()
}

/// The members of the organisation whose user is active, by name.
pub fn members(conn: &Connection, org_id: i64) -> rusqlite::Result<Vec<Member>> {
    let mut stmt = conn.prepare(&format!(
        "{MEMBER_SELECT} WHERE m.org_id = ?1 AND u.active = 1
          ORDER BY 3 COLLATE NOCASE, m.user_id"
    ))?;
    stmt.query_map(params![org_id], member_row)?.collect()
}

/// Sets the weekly target in minutes (0 to 10080, a multiple of five), or
/// removes it.
pub fn set_weekly_target(
    conn: &Connection,
    user_id: i64,
    minutes: Option<i64>,
) -> rusqlite::Result<()> {
    ensure_member(conn, user_id)?;
    conn.execute(
        "UPDATE members SET weekly_target_min = ?2 WHERE user_id = ?1",
        params![user_id, minutes],
    )?;
    Ok(())
}

/// Sets the project workouts are booked on, or removes it.
pub fn set_workout_project(
    conn: &Connection,
    user_id: i64,
    project_id: Option<i64>,
) -> rusqlite::Result<()> {
    ensure_member(conn, user_id)?;
    conn.execute(
        "UPDATE members SET workout_project_id = ?2 WHERE user_id = ?1",
        params![user_id, project_id],
    )?;
    Ok(())
}

/// Sets the vacation days per calendar year (0 to 366), or removes them.
pub fn set_vacation_days(
    conn: &Connection,
    user_id: i64,
    days: Option<i64>,
) -> rusqlite::Result<()> {
    ensure_member(conn, user_id)?;
    conn.execute(
        "UPDATE members SET vacation_days = ?2 WHERE user_id = ?1",
        params![user_id, days],
    )?;
    Ok(())
}
