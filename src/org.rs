//! The organisations (there can be several; each person belongs to one) and
//! their members.

use jiff::civil;
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};
use vole_kit::db::settings;

use crate::period::{HolidayCalendar, TargetPlan};

/// The id of the first organisation: the one a new member goes to.
pub const DEFAULT_ORG_ID: i64 = 1;

/// The id the code used while there was one organisation. Callers move to
/// the organisation of the request one by one; this goes when the last has.
pub const ORG_ID: i64 = DEFAULT_ORG_ID;

/// The time zone when none is set.
pub const DEFAULT_TIMEZONE: &str = "Europe/Oslo";

/// The organisation's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Org {
    pub id: i64,
    pub name: String,
    /// IANA name; used for display, day limits and weeks. It is the kit's
    /// `timezone` setting ([`timezone`]), the one place it is kept.
    pub timezone: String,
    /// Whether an admin may see every member's entries.
    pub admin_sees_all: bool,
    /// A running timer is closed and marked for review after this many hours.
    pub max_timer_hours: i64,
    /// The public holidays that lower the weekly target.
    pub holiday_calendar: HolidayCalendar,
}

/// The organisation's time zone: the kit's `timezone` setting (which the
/// General page and [`update_org`] write), or [`DEFAULT_TIMEZONE`] when it is
/// not set or not a zone. Every reader of the time zone goes through here.
pub fn timezone(conn: &Connection) -> rusqlite::Result<String> {
    Ok(settings::get(conn, settings::TIMEZONE)?
        .filter(|z| vole_kit::tz::valid_timezone(z))
        .unwrap_or_else(|| DEFAULT_TIMEZONE.to_string()))
}

const ORG_SELECT: &str = "SELECT id, name, admin_sees_all, max_timer_hours, holiday_calendar
                            FROM organisations";

fn org_row(r: &Row<'_>, timezone: String) -> rusqlite::Result<Org> {
    let cal: String = r.get(4)?;
    Ok(Org {
        id: r.get(0)?,
        name: r.get(1)?,
        timezone,
        admin_sees_all: r.get(2)?,
        max_timer_hours: r.get(3)?,
        holiday_calendar: HolidayCalendar::parse(&cal).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                4,
                Type::Text,
                format!("unexpected holiday calendar {cal:?}").into(),
            )
        })?,
    })
}

/// The organisation `org_id`. Fails with `QueryReturnedNoRows` when there is
/// none.
pub fn org(conn: &Connection, org_id: i64) -> rusqlite::Result<Org> {
    let timezone = timezone(conn)?;
    conn.query_row(
        &format!("{ORG_SELECT} WHERE id = ?1"),
        params![org_id],
        |r| org_row(r, timezone),
    )
}

/// The organisation `org_id`, or `None` when there is none.
pub fn get(conn: &Connection, org_id: i64) -> rusqlite::Result<Option<Org>> {
    org(conn, org_id).optional()
}

/// Every organisation, by id.
pub fn all(conn: &Connection) -> rusqlite::Result<Vec<Org>> {
    let timezone = timezone(conn)?;
    let mut stmt = conn.prepare(&format!("{ORG_SELECT} ORDER BY id"))?;
    stmt.query_map([], |r| org_row(r, timezone.clone()))?
        .collect()
}

/// Makes a new organisation called `name` with the settings of `like`
/// (whether an administrator sees everyone, the longest timer, the holiday
/// calendar), and returns its id. The time zone is the instance's.
pub fn create(conn: &Connection, name: &str, like: &Org) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO organisations (name, admin_sees_all, max_timer_hours, holiday_calendar)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            name,
            like.admin_sees_all,
            like.max_timer_hours,
            like.holiday_calendar.as_str()
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Saves the organisation. The time zone goes to the kit's `timezone`
/// setting, where it is kept ([`timezone`]). Both writes are one unit
/// (`db::write`), so it also works inside the caller's transaction. Fails
/// with `QueryReturnedNoRows` when there is no organisation `org.id`.
pub fn update_org(conn: &Connection, org: &Org) -> rusqlite::Result<()> {
    crate::db::write(conn, || write_org(conn, org))
}

fn write_org(conn: &Connection, org: &Org) -> rusqlite::Result<()> {
    let rows = conn.execute(
        "UPDATE organisations
            SET name = ?2, admin_sees_all = ?3, max_timer_hours = ?4, holiday_calendar = ?5
          WHERE id = ?1",
        params![
            org.id,
            org.name,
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
/// The weekly target and the vacation days change over time and live in their
/// own tables ([`target_plan`], [`vacation_days`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub user_id: i64,
    pub org_id: i64,
    /// The display name, or the user name when there is none.
    pub display_name: String,
    /// An administrator of the organisation: the instance's administrator
    /// role, or the organisation administrator flag ([`set_org_admin`]).
    pub is_admin: bool,
    /// The project a workout entry goes to; `None` = no project.
    pub workout_project_id: Option<i64>,
}

/// Vacation days per calendar year for a year the person has not set.
pub const DEFAULT_VACATION_DAYS: i64 = 25;

const MEMBER_SELECT: &str = "SELECT m.user_id, m.org_id,
        CASE WHEN TRIM(u.display_name) = '' THEN u.username ELSE u.display_name END,
        (m.org_admin = 1 OR u.role = 'admin'), m.workout_project_id
   FROM members m JOIN users u ON u.id = m.user_id";

fn member_row(r: &Row<'_>) -> rusqlite::Result<Member> {
    Ok(Member {
        user_id: r.get(0)?,
        org_id: r.get(1)?,
        display_name: r.get(2)?,
        is_admin: r.get(3)?,
        workout_project_id: r.get(4)?,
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
        params![user_id, DEFAULT_ORG_ID],
    )?;
    conn.query_row(
        &format!("{MEMBER_SELECT} WHERE m.user_id = ?1"),
        params![user_id],
        member_row,
    )
}

/// The organisation `user_id` belongs to. The member row is made at the
/// first call, as [`ensure_member`] does. Fails when the user does not exist.
pub fn member_org(conn: &Connection, user_id: i64) -> rusqlite::Result<i64> {
    Ok(ensure_member(conn, user_id)?.org_id)
}

/// Whether `user_id` is a member of organisation `org_id`. A user with no
/// member row yet counts as a member of [`DEFAULT_ORG_ID`] only; a user id
/// that does not exist is a member of nothing.
pub fn is_member_of(conn: &Connection, user_id: i64, org_id: i64) -> rusqlite::Result<bool> {
    Ok(match member(conn, user_id)? {
        Some(m) => m.org_id == org_id,
        None => {
            org_id == DEFAULT_ORG_ID
                && conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM users WHERE id = ?1)",
                    params![user_id],
                    |r| r.get::<_, bool>(0),
                )?
        }
    })
}

/// Makes the person an administrator of their organisation, or takes it
/// away. This is not the instance's administrator role. Fails when the user
/// does not exist.
pub fn set_org_admin(conn: &Connection, user_id: i64, on: bool) -> rusqlite::Result<()> {
    ensure_member(conn, user_id)?;
    conn.execute(
        "UPDATE members SET org_admin = ?2 WHERE user_id = ?1",
        params![user_id, on],
    )?;
    Ok(())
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

/// Makes the member row of every active user who has none yet (someone added
/// on the Users page who has not signed in), so that lists of people show
/// them. Reads first: it writes only when a row is missing.
pub fn ensure_members(conn: &Connection) -> rusqlite::Result<()> {
    let missing: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM users u WHERE u.active = 1
                          AND NOT EXISTS (SELECT 1 FROM members m WHERE m.user_id = u.id))",
        [],
        |r| r.get(0),
    )?;
    if missing {
        conn.execute(
            "INSERT OR IGNORE INTO members (user_id, org_id)
             SELECT id, ?1 FROM users WHERE active = 1",
            params![DEFAULT_ORG_ID],
        )?;
    }
    Ok(())
}

/// The members of the organisation whose user is active, by name.
pub fn members(conn: &Connection, org_id: i64) -> rusqlite::Result<Vec<Member>> {
    let mut stmt = conn.prepare(&format!(
        "{MEMBER_SELECT} WHERE m.org_id = ?1 AND u.active = 1
          ORDER BY 3 COLLATE NOCASE, m.user_id"
    ))?;
    stmt.query_map(params![org_id], member_row)?.collect()
}

/// The person's weekly target over time.
pub fn target_plan(conn: &Connection, user_id: i64) -> rusqlite::Result<TargetPlan> {
    let mut stmt = conn.prepare(
        "SELECT valid_from, weekly_target_min FROM member_targets
          WHERE user_id = ?1 ORDER BY valid_from",
    )?;
    let steps = stmt
        .query_map(params![user_id], |r| {
            let from: String = r.get(0)?;
            let date = from.parse::<civil::Date>().map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(e))
            })?;
            Ok((date, r.get::<_, Option<i64>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(TargetPlan::new(steps))
}

/// Sets the weekly target in minutes (5 to 7200, a multiple of five; `None`
/// or 0 = no target) from the week that starts on Monday `from` on; a target
/// already set from that Monday is replaced. Weeks before `from` keep theirs.
/// The schema refuses a `from` that is not a Monday.
pub fn set_weekly_target(
    conn: &Connection,
    user_id: i64,
    from: civil::Date,
    minutes: Option<i64>,
) -> rusqlite::Result<()> {
    ensure_member(conn, user_id)?;
    conn.execute(
        "INSERT INTO member_targets (user_id, valid_from, weekly_target_min)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (user_id, valid_from) DO UPDATE SET weekly_target_min = excluded.weekly_target_min",
        params![user_id, from.to_string(), minutes.filter(|m| *m != 0)],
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

/// The vacation days the person has set for calendar year `year`, if any.
pub fn vacation_days_set(
    conn: &Connection,
    user_id: i64,
    year: i16,
) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT days FROM member_vacation WHERE user_id = ?1 AND year = ?2",
        params![user_id, year],
        |r| r.get(0),
    )
    .optional()
}

/// The vacation days of calendar year `year`: what the person set, or
/// [`DEFAULT_VACATION_DAYS`].
pub fn vacation_days(conn: &Connection, user_id: i64, year: i16) -> rusqlite::Result<i64> {
    Ok(vacation_days_set(conn, user_id, year)?.unwrap_or(DEFAULT_VACATION_DAYS))
}

/// Sets the vacation days (0 to 366) of calendar year `year`; `None` goes
/// back to the default. Other years keep theirs.
pub fn set_vacation_days(
    conn: &Connection,
    user_id: i64,
    year: i16,
    days: Option<i64>,
) -> rusqlite::Result<()> {
    ensure_member(conn, user_id)?;
    match days {
        Some(days) => conn.execute(
            "INSERT INTO member_vacation (user_id, year, days) VALUES (?1, ?2, ?3)
             ON CONFLICT (user_id, year) DO UPDATE SET days = excluded.days",
            params![user_id, year, days],
        )?,
        None => conn.execute(
            "DELETE FROM member_vacation WHERE user_id = ?1 AND year = ?2",
            params![user_id, year],
        )?,
    };
    Ok(())
}
