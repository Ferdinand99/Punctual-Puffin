//! A person's own settings (`/settings/me`): the weekly target, the vacation
//! days per calendar year, the pinned quick-start projects and the project
//! workouts go to.
//!
//! The weekly target is typed in hours (`37,5`, `37.5` or `37:30`) and
//! stored in minutes. It must split into five whole-minute days, so that a
//! full day of absence is exactly a fifth of it and a full week of holiday
//! leaves no rounding behind. A change applies from the Monday of the current
//! week; earlier weeks keep the target they had. The vacation days are those
//! of the current calendar year; other years keep theirs.

use std::collections::HashMap;

use askama::Template;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get as on_get;
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::{Timestamp, civil};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use vole_kit::auth::CurrentUser;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::{PageCtx, SettingsTab, TabAccess, flash};
use vole_kit::state::Core;

use crate::Puffin;
use crate::absences;
use crate::audit::{Actor, Subject, record_at};
use crate::db::write;
use crate::org::{self, DEFAULT_VACATION_DAYS, Org};
use crate::period;
use crate::projects::{self, Project, ProjectError};

/// The settings tab "Me" (everyone).
pub const TAB: SettingsTab = SettingsTab {
    id: "me",
    href: "/settings/me",
    label: "me.title",
    icon: "user",
    access: TabAccess::Everyone,
};

/// The highest weekly target: 120 hours, so that a full day (a fifth) is at
/// most 24 hours.
pub const MAX_WEEKLY_TARGET_MIN: i64 = 5 * 24 * 60;

/// The most vacation days per calendar year.
pub const MAX_VACATION_DAYS: i64 = 366;

/// Why a weekly target as typed is not one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetError {
    /// Not hours as `37,5`, `37.5` or `37:30`.
    Format,
    /// Not five equal days in whole minutes (for example `37,1`).
    Uneven,
    /// More than 120 hours (a full day would be over 24 hours).
    TooHigh,
}

impl TargetError {
    /// The catalog key of the message.
    pub fn key(&self) -> &'static str {
        match self {
            TargetError::Format => "me.err_target",
            TargetError::Uneven => "me.err_target_uneven",
            TargetError::TooHigh => "me.err_target_high",
        }
    }
}

/// A weekly target typed in hours, in minutes; `None` when empty or 0 (no
/// target). The minutes are a multiple of five, so a fifth of the target (a
/// full day) is whole minutes: `37,5` is 2250 and a day 450.
pub fn parse_weekly_target(s: &str) -> Result<Option<i64>, TargetError> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let secs = crate::entries::pages::parse_duration(s).ok_or(TargetError::Format)?;
    if secs % 60 != 0 {
        return Err(TargetError::Uneven);
    }
    let minutes = secs / 60;
    if minutes > MAX_WEEKLY_TARGET_MIN {
        return Err(TargetError::TooHigh);
    }
    if minutes % 5 != 0 {
        return Err(TargetError::Uneven);
    }
    Ok(Some(minutes).filter(|m| *m > 0))
}

/// The weekly target in hours as the form shows it: `37,5`, `40`, `37,25`.
pub fn fmt_weekly_target(minutes: i64) -> String {
    let (h, m) = (minutes / 60, minutes % 60);
    if m == 0 {
        return h.to_string();
    }
    if (m * 100) % 60 == 0 {
        let frac = format!("{:02}", m * 100 / 60);
        return format!("{h},{}", frac.trim_end_matches('0'));
    }
    format!("{h}:{m:02}")
}

/// Vacation days as typed; `None` when empty (the default applies).
pub(crate) fn parse_vacation_days(s: &str) -> Result<Option<i64>, ()> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    match s.parse::<i64>() {
        Ok(d) if (0..=MAX_VACATION_DAYS).contains(&d) => Ok(Some(d)),
        _ => Err(()),
    }
}

/// What a person can set here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MySettings {
    /// The weekly target of the current week (a change applies from its
    /// Monday).
    pub weekly_target_min: Option<i64>,
    /// The vacation days set for the current year; `None` = the default.
    pub vacation_days: Option<i64>,
    pub workout_project_id: Option<i64>,
    /// The pinned projects, in the order they were pinned.
    pub pinned: Vec<i64>,
}

/// Why the settings could not be saved.
#[derive(Debug)]
pub enum MeError {
    Target(TargetError),
    VacationDays,
    /// The workout project or a pinned one is not the organisation's, or is
    /// archived.
    UnknownProject,
    /// The person is not a member of the organisation.
    NotFound,
    /// The target would be cleared while a full day of absence on or after
    /// this day needs it (the first such day).
    FullDayNeedsTarget(civil::Date),
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for MeError {
    fn from(e: rusqlite::Error) -> Self {
        MeError::Db(e)
    }
}

impl From<ProjectError> for MeError {
    fn from(e: ProjectError) -> Self {
        match e {
            ProjectError::Db(e) => MeError::Db(e),
            _ => MeError::UnknownProject,
        }
    }
}

impl std::fmt::Display for MeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MeError::Target(e) => write!(f, "the weekly target is not valid ({e:?})"),
            MeError::VacationDays => f.write_str("the vacation days are not 0 to 366"),
            MeError::UnknownProject => f.write_str("there is no such project"),
            MeError::NotFound => f.write_str("the person is not in the organisation"),
            MeError::FullDayNeedsTarget(d) => write!(f, "the full day on {d} needs a target"),
            MeError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for MeError {}

/// The person's settings as they are on the local day `today`.
pub fn load(
    conn: &Connection,
    org_id: i64,
    user_id: i64,
    today: civil::Date,
) -> rusqlite::Result<MySettings> {
    let member = org::ensure_member(conn, user_id)?;
    Ok(MySettings {
        weekly_target_min: org::target_plan(conn, user_id)?.at(today),
        vacation_days: org::vacation_days_set(conn, user_id, today.year())?,
        workout_project_id: member.workout_project_id,
        pinned: projects::pinned(conn, org_id, user_id)?
            .iter()
            .map(|p| p.id)
            .collect(),
    })
}

fn snapshot(s: &MySettings, today: civil::Date) -> Value {
    json!({
        "weekly_target_min": s.weekly_target_min,
        "target_from": period::iso_week(today).monday().to_string(),
        "vacation_days": s.vacation_days,
        "vacation_year": today.year(),
        "workout_project_id": s.workout_project_id,
        "pinned": s.pinned,
    })
}

/// Whether `id` is one of the organisation's projects that is not archived,
/// or `keep` (a project the person already has, which stays allowed).
fn usable_project(
    conn: &Connection,
    org_id: i64,
    id: i64,
    keep: Option<i64>,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM projects
                         WHERE id = ?1 AND org_id = ?2 AND (archived = 0 OR id IS ?3))",
        params![id, org_id, keep],
        |r| r.get(0),
    )
}

/// Saves the person's settings on the local day `today`: a new weekly target
/// applies from the Monday of this week (earlier weeks keep theirs), and the
/// vacation days are this year's. Pins that are added go to the end of the
/// quick-start list; the others keep their place. A change is written to the
/// audit log (subject: the member); saving what is there writes nothing.
#[allow(clippy::too_many_arguments)]
pub fn save(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    user_id: i64,
    today: civil::Date,
    settings: &MySettings,
) -> Result<(), MeError> {
    check_values(settings.weekly_target_min, settings.vacation_days)?;
    write(conn, || {
        refuse_outsider(conn, org_id, user_id)?;
        let before = load(conn, org_id, user_id, today)?;
        if let Some(p) = settings.workout_project_id
            && !usable_project(conn, org_id, p, before.workout_project_id)?
        {
            return Err(MeError::UnknownProject);
        }
        for p in &settings.pinned {
            if !before.pinned.contains(p) && !usable_project(conn, org_id, *p, None)? {
                return Err(MeError::UnknownProject);
            }
        }
        apply_target_and_days(
            conn,
            user_id,
            today,
            &before,
            settings.weekly_target_min,
            settings.vacation_days,
        )?;
        org::set_workout_project(conn, user_id, settings.workout_project_id)?;
        for p in &before.pinned {
            if !settings.pinned.contains(p) {
                projects::pin(conn, org_id, user_id, *p, false)?;
            }
        }
        for p in &settings.pinned {
            if !before.pinned.contains(p) {
                projects::pin(conn, org_id, user_id, *p, true)?;
            }
        }
        audit_change(conn, now, actor, org_id, user_id, today, &before)
    })
}

/// Saves only the weekly target (from this week's Monday) and this year's
/// vacation days of `user_id`, with the same checks and audit row as
/// [`save`]: what an administrator sets for someone. The person's pins and
/// workout project are not read or written, so nothing the person changes
/// meanwhile is put back.
#[allow(clippy::too_many_arguments)]
pub fn save_target_and_days(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    user_id: i64,
    today: civil::Date,
    weekly_target_min: Option<i64>,
    vacation_days: Option<i64>,
) -> Result<(), MeError> {
    check_values(weekly_target_min, vacation_days)?;
    write(conn, || {
        refuse_outsider(conn, org_id, user_id)?;
        let before = load(conn, org_id, user_id, today)?;
        apply_target_and_days(
            conn,
            user_id,
            today,
            &before,
            weekly_target_min,
            vacation_days,
        )?;
        audit_change(conn, now, actor, org_id, user_id, today, &before)
    })
}

/// A person's settings are saved in the person's own organisation only, so
/// the workout project and the pins cannot name another organisation's.
fn refuse_outsider(conn: &Connection, org_id: i64, user_id: i64) -> Result<(), MeError> {
    if org::is_member_of(conn, user_id, org_id)? {
        Ok(())
    } else {
        Err(MeError::NotFound)
    }
}

/// The ranges of a weekly target and of vacation days.
fn check_values(target: Option<i64>, days: Option<i64>) -> Result<(), MeError> {
    if let Some(t) = target {
        if !(0..=MAX_WEEKLY_TARGET_MIN).contains(&t) {
            return Err(MeError::Target(TargetError::TooHigh));
        }
        if t % 5 != 0 {
            return Err(MeError::Target(TargetError::Uneven));
        }
    }
    if days.is_some_and(|d| !(0..=MAX_VACATION_DAYS).contains(&d)) {
        return Err(MeError::VacationDays);
    }
    Ok(())
}

/// Writes a new weekly target (from this week's Monday) and this year's
/// vacation days where they differ from `before`; the caller holds the write.
fn apply_target_and_days(
    conn: &Connection,
    user_id: i64,
    today: civil::Date,
    before: &MySettings,
    target: Option<i64>,
    days: Option<i64>,
) -> Result<(), MeError> {
    let target = target.filter(|t| *t > 0);
    if target != before.weekly_target_min {
        let monday = period::iso_week(today).monday();
        org::set_weekly_target(conn, user_id, monday, target)?;
        // A full day is a fifth of the target on its day: it follows a new
        // target by itself, but it cannot be left without one.
        if let Some(day) = absences::first_full_day_without_target(conn, user_id, monday)? {
            return Err(MeError::FullDayNeedsTarget(day));
        }
    }
    if days != before.vacation_days {
        org::set_vacation_days(conn, user_id, today.year(), days)?;
    }
    Ok(())
}

/// Writes the audit row (subject: the member) when the settings differ from
/// `before`; the caller holds the write.
fn audit_change(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    user_id: i64,
    today: civil::Date,
    before: &MySettings,
) -> Result<(), MeError> {
    let after = load(conn, org_id, user_id, today)?;
    if after != *before {
        record_at(
            conn,
            // The person's own organisation.
            org::member_org(conn, user_id)?,
            now,
            actor,
            Some(user_id),
            Subject::Member(user_id),
            "update",
            Some(&snapshot(before, today)),
            Some(&snapshot(&after, today)),
        )?;
    }
    Ok(())
}

/// One weekly target in a person's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetStep {
    /// The Monday it applies from.
    pub from: civil::Date,
    /// `None`: no target from then on.
    pub minutes: Option<i64>,
    /// Who set it and when, from the audit log (`None` when the log has no
    /// row for it).
    pub changed: Option<(String, Timestamp)>,
}

/// The vacation days of one year in a person's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VacationYear {
    pub year: i16,
    pub days: i64,
    pub changed: Option<(String, Timestamp)>,
}

/// The person's weekly targets over time and vacation days per year, newest
/// first, each with who set it and when.
pub fn history(
    conn: &Connection,
    user_id: i64,
) -> rusqlite::Result<(Vec<TargetStep>, Vec<VacationYear>)> {
    // Who last set each Monday's target and each year's days.
    let mut target_by: HashMap<String, (Option<i64>, Timestamp)> = HashMap::new();
    let mut days_by: HashMap<i64, (Option<i64>, Timestamp)> = HashMap::new();
    for row in crate::audit::for_subject(conn, Subject::Member(user_id))? {
        let (Some(before), Some(after)) = (&row.before, &row.after) else {
            continue;
        };
        if before.get("weekly_target_min") != after.get("weekly_target_min")
            && let Some(from) = after.get("target_from").and_then(Value::as_str)
        {
            target_by.insert(from.to_string(), (row.actor_user_id, row.at));
        }
        if before.get("vacation_days") != after.get("vacation_days")
            && let Some(year) = after.get("vacation_year").and_then(Value::as_i64)
        {
            days_by.insert(year, (row.actor_user_id, row.at));
        }
    }
    let name = |id: Option<i64>| -> rusqlite::Result<String> {
        Ok(match id {
            Some(id) => conn
                .query_row(
                    "SELECT CASE WHEN TRIM(display_name) = '' THEN username ELSE display_name END
                       FROM users WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap_or_default(),
            None => String::new(),
        })
    };
    let mut steps = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT valid_from, weekly_target_min FROM member_targets
          WHERE user_id = ?1 ORDER BY valid_from DESC",
    )?;
    let rows = stmt
        .query_map(params![user_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (from, minutes) in rows {
        let Ok(date) = from.parse::<civil::Date>() else {
            continue;
        };
        let changed = match target_by.get(&from) {
            Some((by, at)) => Some((name(*by)?, *at)),
            None => None,
        };
        steps.push(TargetStep {
            from: date,
            minutes,
            changed,
        });
    }
    let mut years = Vec::new();
    let mut stmt = conn
        .prepare("SELECT year, days FROM member_vacation WHERE user_id = ?1 ORDER BY year DESC")?;
    let rows = stmt
        .query_map(params![user_id], |r| {
            Ok((r.get::<_, i16>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (year, days) in rows {
        let changed = match days_by.get(&i64::from(year)) {
            Some((by, at)) => Some((name(*by)?, *at)),
            None => None,
        };
        years.push(VacationYear {
            year,
            days,
            changed,
        });
    }
    Ok((steps, years))
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

/// The route of the page.
pub fn router() -> Router<Core> {
    Router::new().route("/settings/me", on_get(page).post(submit))
}

/// One project in the pickers.
pub struct ProjectChoice {
    pub id: i64,
    pub name: String,
    pub color: String,
    pub selected: bool,
}

/// The form: what was typed, and what is wrong with it.
pub struct MeForm {
    pub target: String,
    pub target_error: String,
    pub vacation_days: String,
    pub vacation_error: String,
    pub workout_project_id: Option<i64>,
    pub pinned: Vec<i64>,
    pub error: String,
}

impl MeForm {
    fn of(s: &MySettings) -> Self {
        MeForm {
            target: s
                .weekly_target_min
                .map(fmt_weekly_target)
                .unwrap_or_default(),
            target_error: String::new(),
            vacation_days: s.vacation_days.map(|d| d.to_string()).unwrap_or_default(),
            vacation_error: String::new(),
            workout_project_id: s.workout_project_id,
            pinned: s.pinned.clone(),
            error: String::new(),
        }
    }
}

#[derive(Template)]
#[template(path = "me.html")]
struct MePage {
    ctx: PageCtx,
    form: MeForm,
    /// Projects to pin: not archived, by name.
    pin_choices: Vec<ProjectChoice>,
    /// Projects for workouts: not archived, plus the current one.
    workout_choices: Vec<ProjectChoice>,
    default_days: i64,
    /// The ISO week a new target applies from, and the year of the days.
    week: i8,
    year: i16,
    /// Not a viewer (who only reads).
    can_edit: bool,
    targets: Vec<HistoryRow>,
    vacation_years: Vec<HistoryRow>,
}

/// One line of the history on the page.
pub struct HistoryRow {
    /// `From Mon, Dec 14: 30 h` or `2026: 20 days`.
    pub what: String,
    /// `Changed by root on Dec 20, 2026`; empty when the log does not say.
    pub by: String,
}

fn changed_text(changed: &Option<(String, Timestamp)>, tz: &jiff::tz::TimeZone) -> String {
    match changed {
        Some((name, at)) => i18n::tf(
            "me.changed_by",
            &[
                ("name", name),
                (
                    "date",
                    &i18n::fmt_date_in(i18n::current(), period::local_date(*at, tz)),
                ),
            ],
        ),
        None => String::new(),
    }
}

fn form_values(body: &[u8], key: &str) -> Vec<String> {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .collect()
}

fn form_value(body: &[u8], key: &str) -> Option<String> {
    form_values(body, key).pop()
}

/// A project id that no project has: what an id that is not a number reads
/// as, so the model answers "no such project".
const NO_SUCH_PROJECT: i64 = -1;

/// What the form says on top of the stored settings. A field the form leaves
/// out keeps its value; the pin list counts as sent when the page's hidden
/// `pins` field is there (a browser sends nothing for unchecked boxes).
fn read_form(body: &[u8], stored: &MySettings) -> (MeForm, Result<MySettings, ()>) {
    let mut form = MeForm::of(stored);
    let mut wanted = stored.clone();
    let mut ok = true;
    if let Some(target) = form_value(body, "target") {
        form.target = target.trim().to_string();
        match parse_weekly_target(&target) {
            Ok(t) => wanted.weekly_target_min = t,
            Err(e) => {
                form.target_error = i18n::t(e.key()).to_string();
                ok = false;
            }
        }
    }
    if let Some(days) = form_value(body, "vacation_days") {
        form.vacation_days = days.trim().to_string();
        match parse_vacation_days(&days) {
            Ok(d) => wanted.vacation_days = d,
            Err(()) => {
                form.vacation_error = i18n::t("me.err_vacation_days").to_string();
                ok = false;
            }
        }
    }
    if let Some(raw) = form_value(body, "workout_project_id") {
        let raw = raw.trim();
        wanted.workout_project_id = match raw {
            "" => None,
            _ => Some(raw.parse().unwrap_or(NO_SUCH_PROJECT)),
        };
        form.workout_project_id = wanted.workout_project_id;
    }
    if form_value(body, "pins").is_some() {
        let mut pinned: Vec<i64> = Vec::new();
        for raw in form_values(body, "pinned") {
            let id = raw.trim().parse().unwrap_or(NO_SUCH_PROJECT);
            if !pinned.contains(&id) {
                pinned.push(id);
            }
        }
        // Keep the stored order; new pins go last.
        let mut ordered: Vec<i64> = stored
            .pinned
            .iter()
            .copied()
            .filter(|p| pinned.contains(p))
            .collect();
        ordered.extend(pinned.iter().filter(|p| !stored.pinned.contains(p)));
        wanted.pinned = ordered;
        form.pinned = wanted.pinned.clone();
    }
    (form, if ok { Ok(wanted) } else { Err(()) })
}

fn choice(p: &Project, selected: bool) -> ProjectChoice {
    ProjectChoice {
        id: p.id,
        name: p.name.clone(),
        color: p.color.clone(),
        selected,
    }
}

async fn render(
    core: &Core,
    user: &CurrentUser,
    jar: &SignedCookieJar,
    org: &Org,
    today: civil::Date,
    form: MeForm,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<MePage>)> {
    let workout = form.workout_project_id;
    let uid = user.id;
    let org_id = org.id;
    let (all, (steps, years)) = core
        .with_conn(move |c| {
            let mut all = projects::list(c, org_id, false)?;
            // An archived workout project stays in its picker.
            if let Some(pid) = workout
                && !all.iter().any(|p| p.id == pid)
                && let Some(p) = projects::get(c, org_id, pid)?
            {
                all.push(p);
            }
            Ok((all, history(c, uid)?))
        })
        .await?;
    let tz = period::tz_of(org);
    let targets = steps
        .iter()
        .map(|s| HistoryRow {
            what: i18n::tf(
                "me.target_from",
                &[
                    ("day", &i18n::fmt_date_in(i18n::current(), s.from)),
                    (
                        "hours",
                        &match s.minutes {
                            Some(m) => fmt_weekly_target(m),
                            None => i18n::t("common.none").to_string(),
                        },
                    ),
                ],
            ),
            by: changed_text(&s.changed, &tz),
        })
        .collect();
    let vacation_years = years
        .iter()
        .map(|y| HistoryRow {
            what: i18n::tf(
                "me.days_in_year",
                &[("year", &y.year.to_string()), ("days", &y.days.to_string())],
            ),
            by: changed_text(&y.changed, &tz),
        })
        .collect();
    let pin_choices = all
        .iter()
        .filter(|p| !p.archived)
        .map(|p| choice(p, form.pinned.contains(&p.id)))
        .collect();
    let workout_choices = all
        .iter()
        .map(|p| choice(p, form.workout_project_id == Some(p.id)))
        .collect();
    let (ctx, jar) =
        PageCtx::build(core, Some(user), jar, i18n::t("me.title"), "settings", "me").await;
    Ok((
        jar,
        HtmlTemplate(MePage {
            ctx,
            form,
            pin_choices,
            workout_choices,
            default_days: DEFAULT_VACATION_DAYS,
            week: period::iso_week(today).week(),
            year: today.year(),
            can_edit: user.can_edit(),
            targets,
            vacation_years,
        }),
    ))
}

/// The person's own organisation (not the one an instance administrator
/// switched to: the settings page is about the person) and the local date
/// now.
async fn today_of(core: &Core, puffin: &Puffin, uid: i64) -> ApiResult<(Org, civil::Date)> {
    let org = core
        .with_conn(move |c| org::org(c, org::member_org(c, uid)?))
        .await?;
    let today = period::local_date(puffin.clock.now(), &period::tz_of(&org));
    Ok((org, today))
}

async fn page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
) -> ApiResult<impl IntoResponse> {
    let uid = user.id;
    let (org, today) = today_of(&core, &puffin, uid).await?;
    let org_id = org.id;
    let stored = core.with_conn(move |c| load(c, org_id, uid, today)).await?;
    render(&core, &user, &jar, &org, today, MeForm::of(&stored)).await
}

async fn submit(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    crate::access::require_write(&user)?;
    let now = puffin.clock.now();
    let uid = user.id;
    let (org, today) = today_of(&core, &puffin, uid).await?;
    let org_id = org.id;
    let stored = core.with_conn(move |c| load(c, org_id, uid, today)).await?;
    let (mut form, wanted) = read_form(&body, &stored);
    if let Ok(wanted) = wanted {
        let saved = core
            .with_conn(move |c| Ok(save(c, now, Actor::User(uid), org_id, uid, today, &wanted)))
            .await?;
        match saved {
            Ok(()) => {
                let jar = flash(jar, "success", i18n::t("me.saved"));
                return Ok((jar, Redirect::to("/settings/me")).into_response());
            }
            Err(MeError::Target(e)) => form.target_error = i18n::t(e.key()).to_string(),
            Err(MeError::VacationDays) => {
                form.vacation_error = i18n::t("me.err_vacation_days").to_string();
            }
            Err(MeError::UnknownProject) => form.error = i18n::t("me.err_project").to_string(),
            Err(MeError::NotFound) => return Err(ApiError::NotFound),
            Err(MeError::FullDayNeedsTarget(day)) => {
                let day = i18n::fmt_date_in(i18n::current(), day);
                form.target_error = i18n::tf("me.err_target_full_days", &[("day", &day)]);
            }
            Err(MeError::Db(e)) => return Err(ApiError::internal(e)),
        }
    }
    let page = render(&core, &user, &jar, &org, today, form).await?;
    Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weekly_targets_in_hours() {
        assert_eq!(parse_weekly_target("37,5"), Ok(Some(2250)));
        assert_eq!(parse_weekly_target("37.5"), Ok(Some(2250)));
        assert_eq!(parse_weekly_target("37:30"), Ok(Some(2250)));
        assert_eq!(parse_weekly_target(" 40 "), Ok(Some(2400)));
        assert_eq!(parse_weekly_target("37,25"), Ok(Some(2235)));
        // 0 is no target.
        assert_eq!(parse_weekly_target("0"), Ok(None));
        assert_eq!(parse_weekly_target("0:00"), Ok(None));
        assert_eq!(parse_weekly_target("120"), Ok(Some(7200)));
        assert_eq!(parse_weekly_target(""), Ok(None));
        // A fifth of 37,1 h (2226 min) is not whole minutes.
        assert_eq!(parse_weekly_target("37,1"), Err(TargetError::Uneven));
        assert_eq!(parse_weekly_target("37:31"), Err(TargetError::Uneven));
        // 0,01 h is 36 seconds.
        assert_eq!(parse_weekly_target("37,01"), Err(TargetError::Uneven));
        assert_eq!(parse_weekly_target("120,25"), Err(TargetError::TooHigh));
        assert_eq!(parse_weekly_target("168"), Err(TargetError::TooHigh));
        for bad in ["x", "-1", "37,", "37,5 h", "1e2"] {
            assert_eq!(parse_weekly_target(bad), Err(TargetError::Format), "{bad}");
        }
    }

    #[test]
    fn every_accepted_target_has_whole_minute_days() {
        for minutes in (5..=MAX_WEEKLY_TARGET_MIN).step_by(5) {
            let shown = fmt_weekly_target(minutes);
            assert_eq!(parse_weekly_target(&shown), Ok(Some(minutes)), "{shown}");
            assert_eq!(crate::period::day_target_minutes(minutes) * 5, minutes);
        }
    }

    #[test]
    fn targets_shown_in_hours() {
        assert_eq!(fmt_weekly_target(2250), "37,5");
        assert_eq!(fmt_weekly_target(2400), "40");
        assert_eq!(fmt_weekly_target(2235), "37,25");
        assert_eq!(fmt_weekly_target(2245), "37:25");
    }

    #[test]
    fn vacation_days_typed() {
        assert_eq!(parse_vacation_days(""), Ok(None));
        assert_eq!(parse_vacation_days("25"), Ok(Some(25)));
        assert_eq!(parse_vacation_days("0"), Ok(Some(0)));
        assert_eq!(parse_vacation_days("367"), Err(()));
        assert_eq!(parse_vacation_days("2,5"), Err(()));
    }
}
