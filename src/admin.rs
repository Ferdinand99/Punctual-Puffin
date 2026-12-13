//! The organisation's settings (`/settings/org`, administrators of the
//! organisation): its name, public holiday calendar, whether administrators
//! see everyone's time and how long a forgotten timer runs; and each person's
//! weekly target and vacation days (`/settings/org/people/{id}`). The time
//! zone is the instance's (Settings, General). The page works in the
//! organisation of the request ([`OrgScope`]): the viewer's own, or the one
//! an instance administrator switched to.

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get as on_get;
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::{Timestamp, civil};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use vole_kit::auth::CurrentUser;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::{PageCtx, SettingsTab, TabAccess, flash};
use vole_kit::state::Core;

use crate::Puffin;
use crate::audit::{Actor, Subject, record_at};
use crate::db::write;
use crate::me::{self, MeError};
use crate::org::{self, DEFAULT_VACATION_DAYS, Org};
use crate::period::{self, HolidayCalendar};
use crate::scope::OrgScope;

/// The settings tab "Organisation". Editors see it; the page itself is for
/// the administrators of the organisation and refuses everyone else.
pub const TAB: SettingsTab = SettingsTab {
    id: "org",
    href: "/settings/org",
    label: "org.title",
    icon: "globe",
    access: TabAccess::Editors,
};

/// The longest organisation name, in characters.
pub const MAX_NAME_CHARS: usize = 100;

/// The routes of the organisation's settings.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/settings/org", on_get(org_page).post(org_submit))
        .route(
            "/settings/org/people/{id}",
            on_get(person_page).post(person_submit),
        )
}

/// What an administrator can set about the organisation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgInput {
    pub name: String,
    pub admin_sees_all: bool,
    pub max_timer_hours: i64,
    pub holiday_calendar: HolidayCalendar,
}

/// Why the organisation's settings could not be saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrgError {
    /// Empty, or longer than [`MAX_NAME_CHARS`].
    Name,
    /// Not 1 to 24 hours.
    MaxTimerHours,
}

impl OrgError {
    fn key(&self) -> &'static str {
        match self {
            OrgError::Name => "org.err_name",
            OrgError::MaxTimerHours => "org.err_max_hours",
        }
    }
}

fn org_snapshot(o: &Org) -> Value {
    json!({
        "name": o.name,
        "admin_sees_all": o.admin_sees_all,
        "max_timer_hours": o.max_timer_hours,
        "holiday_calendar": o.holiday_calendar.as_str(),
    })
}

/// Saves the settings of organisation `org_id`, checked, with an audit row
/// (subject: the organisation). Saving what is there writes nothing.
pub fn save_org(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    input: &OrgInput,
) -> Result<(), SaveError> {
    let name = input.name.trim().to_string();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(SaveError::Invalid(OrgError::Name));
    }
    if !(1..=24).contains(&input.max_timer_hours) {
        return Err(SaveError::Invalid(OrgError::MaxTimerHours));
    }
    write(conn, || {
        let before = org::org(conn, org_id)?;
        let after = Org {
            name,
            admin_sees_all: input.admin_sees_all,
            max_timer_hours: input.max_timer_hours,
            holiday_calendar: input.holiday_calendar,
            ..before.clone()
        };
        if after == before {
            return Ok(());
        }
        org::update_org(conn, &after)?;
        record_at(
            conn,
            before.id,
            now,
            actor,
            None,
            Subject::Org(before.id),
            "update",
            Some(&org_snapshot(&before)),
            Some(&org_snapshot(&after)),
        )?;
        Ok(())
    })
}

/// Why a save failed: a field, or the database.
#[derive(Debug)]
pub enum SaveError {
    Invalid(OrgError),
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for SaveError {
    fn from(e: rusqlite::Error) -> Self {
        SaveError::Db(e)
    }
}

// ---------------------------------------------------------------------------
// The organisation page
// ---------------------------------------------------------------------------

/// The organisation form: what was typed, and what is wrong.
pub struct OrgForm {
    pub name: String,
    pub name_error: String,
    pub admin_sees_all: bool,
    pub max_timer_hours: String,
    pub max_hours_error: String,
    pub holiday_calendar: String,
    pub calendar_error: String,
}

impl OrgForm {
    fn of(o: &Org) -> Self {
        OrgForm {
            name: o.name.clone(),
            name_error: String::new(),
            admin_sees_all: o.admin_sees_all,
            max_timer_hours: o.max_timer_hours.to_string(),
            max_hours_error: String::new(),
            holiday_calendar: o.holiday_calendar.as_str().to_string(),
            calendar_error: String::new(),
        }
    }
}

/// One choice in a picker.
pub struct Choice {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

/// One person in the list.
pub struct PersonRow {
    pub href: String,
    pub name: String,
    pub role: String,
    /// The weekly target this week in hours; empty without one.
    pub target: String,
    pub vacation_days: i64,
}

#[derive(Template)]
#[template(path = "settings_org.html")]
struct OrgPage {
    ctx: PageCtx,
    form: OrgForm,
    calendars: Vec<Choice>,
    people: Vec<PersonRow>,
    year: i16,
    /// The organisations an instance administrator can switch to (the one
    /// the page works in is selected); empty for anyone else, and when there
    /// is only one.
    switch: Vec<Choice>,
}

fn form_value(body: &[u8], key: &str) -> Option<String> {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
}

fn truthy(v: &str) -> bool {
    matches!(v.trim(), "true" | "on" | "1" | "yes")
}

fn today_in(org: &Org, now: Timestamp) -> civil::Date {
    period::local_date(now, &period::tz_of(org))
}

async fn render_org(
    core: &Core,
    user: &CurrentUser,
    jar: &SignedCookieJar,
    org_id: i64,
    today: civil::Date,
    form: OrgForm,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<OrgPage>)> {
    let year = today.year();
    let people = core
        .with_conn(move |c| {
            let mut rows = Vec::new();
            org::ensure_members(c)?;
            for m in org::members(c, org_id)? {
                let target = org::target_plan(c, m.user_id)?.at(today);
                // The instance administrator role, told apart from an
                // administrator of this organisation only.
                let instance_admin: bool = c.query_row(
                    "SELECT role = 'admin' FROM users WHERE id = ?1",
                    [m.user_id],
                    |r| r.get(0),
                )?;
                rows.push((
                    m.user_id,
                    m.display_name,
                    if instance_admin {
                        Some(false)
                    } else if m.is_admin {
                        Some(true)
                    } else {
                        None
                    },
                    target,
                    org::vacation_days(c, m.user_id, year)?,
                ));
            }
            Ok(rows)
        })
        .await?
        .into_iter()
        .map(|(id, name, admin, target, days)| PersonRow {
            href: format!("/settings/org/people/{id}"),
            name,
            role: match admin {
                Some(false) => i18n::t("role.admin").to_string(),
                Some(true) => i18n::t("org.role_org_admin").to_string(),
                None => String::new(),
            },
            target: target.map(me::fmt_weekly_target).unwrap_or_default(),
            vacation_days: days,
        })
        .collect();
    let switch = if user.is_admin() {
        core.with_conn(|c| org::all(c)).await?
    } else {
        Vec::new()
    };
    let switch = if switch.len() >= 2 {
        switch
            .into_iter()
            .map(|o| Choice {
                value: o.id.to_string(),
                label: o.name,
                selected: o.id == org_id,
            })
            .collect()
    } else {
        Vec::new()
    };
    let calendars = [
        (HolidayCalendar::Norway, "org.calendar_no"),
        (HolidayCalendar::None, "org.calendar_none"),
    ]
    .into_iter()
    .map(|(cal, key)| Choice {
        value: cal.as_str().to_string(),
        label: i18n::t(key).to_string(),
        selected: cal.as_str() == form.holiday_calendar,
    })
    .collect();
    let (ctx, jar) = PageCtx::build(
        core,
        Some(user),
        jar,
        i18n::t("org.title"),
        "settings",
        "org",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(OrgPage {
            ctx,
            form,
            calendars,
            people,
            year,
            switch,
        }),
    ))
}

async fn org_page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
) -> ApiResult<impl IntoResponse> {
    scope.require_org_admin()?;
    let today = today_in(&scope.org, puffin.clock.now());
    render_org(
        &core,
        &user,
        &jar,
        scope.id(),
        today,
        OrgForm::of(&scope.org),
    )
    .await
}

/// The form on top of the stored settings; a field left out keeps its value.
/// The switch sends nothing when off; the page sends a hidden `false` first.
fn read_org_form(body: &[u8], stored: &Org) -> (OrgForm, Result<OrgInput, ()>) {
    let mut form = OrgForm::of(stored);
    let mut ok = true;
    if let Some(name) = form_value(body, "name") {
        form.name = name.trim().to_string();
    }
    if let Some(v) = form_value(body, "admin_sees_all") {
        form.admin_sees_all = truthy(&v);
    }
    if let Some(v) = form_value(body, "max_timer_hours") {
        form.max_timer_hours = v.trim().to_string();
    }
    let max_hours = form.max_timer_hours.parse::<i64>().unwrap_or(0);
    let calendar = match form_value(body, "holiday_calendar") {
        Some(v) => match HolidayCalendar::parse(v.trim()) {
            Some(cal) => cal,
            None => {
                form.calendar_error = i18n::t("org.err_calendar").to_string();
                ok = false;
                stored.holiday_calendar
            }
        },
        None => stored.holiday_calendar,
    };
    form.holiday_calendar = calendar.as_str().to_string();
    let input = OrgInput {
        name: form.name.clone(),
        admin_sees_all: form.admin_sees_all,
        max_timer_hours: max_hours,
        holiday_calendar: calendar,
    };
    (form, if ok { Ok(input) } else { Err(()) })
}

async fn org_submit(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    scope.require_org_admin()?;
    crate::access::require_write(&user)?;
    let (org, org_id) = (&scope.org, scope.id());
    let now = puffin.clock.now();
    let (mut form, input) = read_org_form(&body, org);
    let Ok(input) = input else {
        // A picker value that is not one.
        let page = render_org(&core, &user, &jar, org_id, today_in(org, now), form).await?;
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response());
    };
    let actor = Actor::User(user.id);
    let saved = core
        .with_conn(move |c| Ok(save_org(c, now, actor, org_id, &input)))
        .await?;
    match saved {
        Ok(()) => {
            let jar = flash(jar, "success", i18n::t("org.saved"));
            Ok((jar, Redirect::to("/settings/org")).into_response())
        }
        Err(SaveError::Invalid(e)) => {
            let text = i18n::t(e.key()).to_string();
            match e {
                OrgError::Name => form.name_error = text,
                OrgError::MaxTimerHours => form.max_hours_error = text,
            }
            let page = render_org(&core, &user, &jar, org_id, today_in(org, now), form).await?;
            Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
        }
        Err(SaveError::Db(e)) => Err(ApiError::internal(e)),
    }
}

// ---------------------------------------------------------------------------
// A person's target and vacation days
// ---------------------------------------------------------------------------

/// The person form: what was typed, and what is wrong.
pub struct PersonForm {
    pub target: String,
    pub target_error: String,
    pub vacation_days: String,
    pub vacation_error: String,
}

#[derive(Template)]
#[template(path = "org_person.html")]
struct PersonPage {
    ctx: PageCtx,
    name: String,
    action: String,
    form: PersonForm,
    default_days: i64,
    week: i8,
    year: i16,
    /// May save (not a viewer).
    can_edit: bool,
    /// May open the privacy page of a person: the instance administrator.
    can_delete_data: bool,
    /// May open the page that moves the person to an organisation of their
    /// own: the instance administrator.
    can_split: bool,
}

/// The name of person `id` when they are a member of organisation `org_id`;
/// `None` for anyone else, also for a person who does not exist.
fn person_name(conn: &Connection, org_id: i64, id: i64) -> rusqlite::Result<Option<String>> {
    let exists: Option<i64> = conn
        .query_row("SELECT id FROM users WHERE id = ?1", params![id], |r| {
            r.get(0)
        })
        .optional()?;
    if exists.is_none() {
        return Ok(None);
    }
    let member = org::ensure_member(conn, id)?;
    Ok((member.org_id == org_id).then_some(member.display_name))
}

async fn render_person(
    core: &Core,
    user: &CurrentUser,
    jar: &SignedCookieJar,
    id: i64,
    name: String,
    today: civil::Date,
    form: PersonForm,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<PersonPage>)> {
    let (ctx, jar) = PageCtx::build(core, Some(user), jar, name.clone(), "settings", "org").await;
    Ok((
        jar,
        HtmlTemplate(PersonPage {
            ctx,
            name,
            action: format!("/settings/org/people/{id}"),
            form,
            default_days: DEFAULT_VACATION_DAYS,
            week: period::iso_week(today).week(),
            year: today.year(),
            can_edit: user.can_edit(),
            can_delete_data: user.is_admin(),
            can_split: user.is_admin(),
        }),
    ))
}

/// The person `id` with their settings today; "not found" when there is no
/// such person.
async fn load_person(
    core: &Core,
    org_id: i64,
    id: i64,
    today: civil::Date,
) -> ApiResult<(String, me::MySettings)> {
    core.with_conn(move |c| {
        Ok(match person_name(c, org_id, id)? {
            Some(name) => Some((name, me::load(c, org_id, id, today)?)),
            None => None,
        })
    })
    .await?
    .ok_or(ApiError::NotFound)
}

fn person_form(s: &me::MySettings) -> PersonForm {
    PersonForm {
        target: s
            .weekly_target_min
            .map(me::fmt_weekly_target)
            .unwrap_or_default(),
        target_error: String::new(),
        vacation_days: s.vacation_days.map(|d| d.to_string()).unwrap_or_default(),
        vacation_error: String::new(),
    }
}

async fn person_page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    scope.require_org_admin()?;
    let today = today_in(&scope.org, puffin.clock.now());
    let (name, stored) = load_person(&core, scope.id(), id, today).await?;
    render_person(&core, &user, &jar, id, name, today, person_form(&stored)).await
}

/// Saves the person's weekly target (from this week's Monday; earlier weeks
/// keep theirs) and this year's vacation days, through the same rules as the
/// person's own settings (`crate::me`).
async fn person_submit(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    scope.require_org_admin()?;
    crate::access::require_write(&user)?;
    let org_id = scope.id();
    let now = puffin.clock.now();
    let today = today_in(&scope.org, now);
    let (name, stored) = load_person(&core, org_id, id, today).await?;
    let mut form = person_form(&stored);
    let mut wanted = stored.clone();
    let mut ok = true;
    if let Some(target) = form_value(&body, "target") {
        form.target = target.trim().to_string();
        match me::parse_weekly_target(&target) {
            Ok(t) => wanted.weekly_target_min = t,
            Err(e) => {
                form.target_error = i18n::t(e.key()).to_string();
                ok = false;
            }
        }
    }
    if let Some(days) = form_value(&body, "vacation_days") {
        form.vacation_days = days.trim().to_string();
        match me::parse_vacation_days(&days) {
            Ok(d) => wanted.vacation_days = d,
            Err(()) => {
                form.vacation_error = i18n::t("me.err_vacation_days").to_string();
                ok = false;
            }
        }
    }
    if ok {
        let actor = Actor::User(user.id);
        let (target, days) = (wanted.weekly_target_min, wanted.vacation_days);
        let saved = core
            .with_conn(move |c| {
                Ok(me::save_target_and_days(
                    c, now, actor, org_id, id, today, target, days,
                ))
            })
            .await?;
        match saved {
            Ok(()) => {
                let jar = flash(
                    jar,
                    "success",
                    i18n::tf("org.person_saved", &[("name", &name)]),
                );
                return Ok((jar, Redirect::to("/settings/org")).into_response());
            }
            Err(MeError::Target(e)) => form.target_error = i18n::t(e.key()).to_string(),
            Err(MeError::VacationDays) => {
                form.vacation_error = i18n::t("me.err_vacation_days").to_string();
            }
            Err(MeError::FullDayNeedsTarget(day)) => {
                let day = i18n::fmt_date_in(i18n::current(), day);
                form.target_error = i18n::tf("me.err_target_full_days", &[("day", &day)]);
            }
            // Only the target and the days are saved here.
            Err(MeError::UnknownProject) => {
                form.target_error = i18n::t("me.err_project").to_string()
            }
            Err(MeError::NotFound) => return Err(ApiError::NotFound),
            Err(MeError::Db(e)) => return Err(ApiError::internal(e)),
        }
    }
    let page = render_person(&core, &user, &jar, id, name, today, form).await?;
    Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
}
