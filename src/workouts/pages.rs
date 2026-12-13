//! The workout pages: "Log a workout" (`/workouts/quick`), the fallback that
//! always works, and the Home Assistant recipe for Garmin
//! (`/settings/me/workouts`).
//!
//! Both are for the signed-in person's own time.

use askama::Template;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get as on_get;
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::{SignedDuration, Timestamp, civil};
use vole_kit::auth::CurrentUser;
use vole_kit::db::settings;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::{PageCtx, flash};
use vole_kit::state::Core;

use super::{ha, types};
use crate::Puffin;
use crate::access;
use crate::audit::Actor;
use crate::db::{Source, write};
use crate::entries::pages::ProjectChoice;
use crate::entries::{self, EntryError, EntryInput};
use crate::me::{self, MeError};
use crate::org;
use crate::period;
use crate::projects;

/// The routes of the workout pages.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/workouts/quick", on_get(quick_page).post(quick_log))
        .route("/settings/me/workouts", on_get(recipes_page))
}

/// The longest workout the form takes, in minutes.
const MAX_MINUTES: i64 = 24 * 60;

/// One type in the form's list.
pub struct TypeChoice {
    pub value: &'static str,
    pub label: String,
    pub selected: bool,
}

/// What the "Log a workout" form holds (what was typed).
pub struct QuickForm {
    pub kind: String,
    pub date: String,
    pub start: String,
    pub minutes: String,
    pub name: String,
    pub project_id: Option<i64>,
    /// Keep the chosen project as the workout project.
    pub remember: bool,
    pub error: String,
}

#[derive(Template)]
#[template(path = "workout_quick.html")]
struct QuickPage {
    ctx: PageCtx,
    form: QuickForm,
    types: Vec<TypeChoice>,
    /// The person's workout project; empty when there is none (the form then
    /// asks for a project).
    project_name: String,
    projects: Vec<ProjectChoice>,
}

#[derive(Template)]
#[template(path = "workout_recipes.html")]
struct RecipesPage {
    ctx: PageCtx,
    sensor: String,
    sensor_error: String,
    /// The secret's name in `secrets.yaml`.
    secret: String,
    /// The person's workout project; empty when there is none.
    project_name: String,
    recipe: Option<crate::hooks::recipe::Recipe>,
    /// Send the workouts' names (the form's checkbox; on unless unticked).
    with_name: bool,
    /// No public address is set: the recipe uses the address of this
    /// request.
    guessed_url: bool,
}

fn form_value(body: &[u8], key: &str) -> Option<String> {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
}

fn query_value(uri: &Uri, key: &str) -> Option<String> {
    form_value(uri.query().unwrap_or("").as_bytes(), key)
}

/// A project id that no project has: what a value that is not a number
/// reads as, so the model answers "no such project".
const NO_SUCH_PROJECT: i64 = -1;

fn type_choices(selected: &str) -> Vec<TypeChoice> {
    types::KNOWN
        .iter()
        .map(|value| TypeChoice {
            value,
            label: types::type_label(value),
            selected: *value == selected,
        })
        .collect()
}

/// The person's usable workout project and its name, if they have one.
fn workout_project(
    conn: &rusqlite::Connection,
    user_id: i64,
) -> rusqlite::Result<Option<(i64, String)>> {
    let member = org::ensure_member(conn, user_id)?;
    let Some(id) = super::project_for(conn, &member)? else {
        return Ok(None);
    };
    Ok(projects::get(conn, member.org_id, id)?.map(|p| (id, p.name)))
}

async fn render_quick(
    core: &Core,
    user: &CurrentUser,
    jar: &SignedCookieJar,
    form: QuickForm,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<QuickPage>)> {
    let uid = user.id;
    let (project, all) = core
        .with_conn(move |c| {
            // The person's own organisation's projects, whichever one an
            // instance administrator has switched to.
            let own_org = org::member_org(c, uid)?;
            Ok((workout_project(c, uid)?, projects::list(c, own_org, false)?))
        })
        .await?;
    let projects = all
        .iter()
        .map(|p| ProjectChoice {
            id: p.id,
            name: p.name.clone(),
            selected: form.project_id == Some(p.id),
        })
        .collect();
    let (ctx, jar) = PageCtx::build(
        core,
        Some(user),
        jar,
        i18n::t("workouts.quick_title"),
        "today",
        "",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(QuickPage {
            ctx,
            types: type_choices(&form.kind),
            form,
            project_name: project.map(|(_, name)| name).unwrap_or_default(),
            projects,
        }),
    ))
}

async fn quick_page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
) -> ApiResult<impl IntoResponse> {
    access::require_write(&user)?;
    let uid = user.id;
    let org = core
        .with_conn(move |c| org::org(c, org::member_org(c, uid)?))
        .await?;
    let today = period::local_date(puffin.clock.now(), &period::tz_of(&org));
    let form = QuickForm {
        kind: "running".into(),
        date: today.to_string(),
        start: String::new(),
        minutes: String::new(),
        name: String::new(),
        project_id: None,
        remember: true,
        error: String::new(),
    };
    render_quick(&core, &user, &jar, form).await
}

/// Why a workout could not be logged.
enum QuickError {
    /// A mistake the person can fix: the catalog key.
    Fix(&'static str),
    Entry(EntryError),
    Me(MeError),
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for QuickError {
    fn from(e: rusqlite::Error) -> Self {
        QuickError::Db(e)
    }
}

impl From<EntryError> for QuickError {
    fn from(e: EntryError) -> Self {
        QuickError::Entry(e)
    }
}

impl From<MeError> for QuickError {
    fn from(e: MeError) -> Self {
        QuickError::Me(e)
    }
}

/// The catalog key of a mistake in the form the person can fix.
fn entry_error_key(e: &EntryError) -> Option<&'static str> {
    Some(match e {
        EntryError::EndBeforeStart => "entries.err_end_before_start",
        EntryError::TooLong => "entries.err_too_long",
        EntryError::UnknownProject => "workouts.err_project",
        EntryError::DescriptionTooLong => "workouts.err_name_long",
        EntryError::EndInFuture => "entries.err_end_future",
        _ => return None,
    })
}

/// What the form asks for, read and checked: the start, the length in
/// seconds and the type; or the catalog key of what is wrong.
fn read_quick(
    form: &QuickForm,
    tz: &jiff::tz::TimeZone,
) -> Result<(Timestamp, i64, String), &'static str> {
    let kind = form.kind.trim().to_string();
    if kind.is_empty() || kind.chars().count() > super::MAX_TYPE_CHARS {
        return Err("workouts.err_type");
    }
    if form.name.trim().chars().count() > super::MAX_NAME_CHARS {
        return Err("workouts.err_name_long");
    }
    let start = period::parse_local(&form.date, &form.start, tz).map_err(|e| match e {
        period::PeriodError::InvalidDate => "entries.err_date",
        _ => "entries.err_start",
    })?;
    let minutes: i64 = form
        .minutes
        .trim()
        .parse()
        .ok()
        .filter(|m| (1..=MAX_MINUTES).contains(m))
        .ok_or("workouts.err_minutes")?;
    Ok((start, minutes * 60, kind))
}

/// Logs a workout the person did: an entry on their workout project (or the
/// project they pick, which they may keep as their workout project),
/// described by the type and name.
async fn quick_log(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    access::require_write(&user)?;
    let now = puffin.clock.now();
    let uid = user.id;
    // The person's own organisation: a workout is theirs, wherever an
    // instance administrator has switched to.
    let org = core
        .with_conn(move |c| org::org(c, org::member_org(c, uid)?))
        .await?;
    let org_id = org.id;
    let tz = period::tz_of(&org);
    let today: civil::Date = period::local_date(now, &tz);
    let field = |key: &str| form_value(&body, key).unwrap_or_default();
    let mut form = QuickForm {
        kind: field("type").trim().to_string(),
        date: field("date").trim().to_string(),
        start: field("start").trim().to_string(),
        minutes: field("minutes").trim().to_string(),
        name: field("name").trim().to_string(),
        project_id: match field("project_id").trim() {
            "" => None,
            raw => Some(raw.parse().unwrap_or(NO_SUCH_PROJECT)),
        },
        remember: matches!(field("remember").trim(), "1" | "on" | "true"),
        error: String::new(),
    };
    let key = match read_quick(&form, &tz) {
        Err(key) => key,
        Ok((start, seconds, kind)) => {
            let description = types::description_in(i18n::current(), &kind, &form.name);
            let (chosen, remember) = (form.project_id, form.remember);
            let logged = core
                .with_conn(move |c| {
                    let c: &rusqlite::Connection = c;
                    let own = workout_project(c, uid)?.map(|(id, _)| id);
                    let Some(project) = own.or(chosen) else {
                        return Ok(Err(QuickError::Fix("workouts.err_project")));
                    };
                    let input = EntryInput {
                        project_id: Some(project),
                        description: description.clone(),
                        start,
                        end: Some(start + SignedDuration::from_secs(seconds)),
                        tag_ids: Vec::new(),
                    };
                    let actor = Actor::User(uid);
                    Ok(write(c, || {
                        let id =
                            entries::insert(c, now, actor, org_id, uid, &input, Source::Manual)?;
                        if own.is_none() && remember {
                            let mut wanted = me::load(c, org_id, uid, today)?;
                            wanted.workout_project_id = Some(project);
                            me::save(c, now, actor, org_id, uid, today, &wanted)?;
                        }
                        Ok::<i64, QuickError>(id)
                    }))
                })
                .await?;
            match logged {
                Ok(_) => {
                    let jar = flash(jar, "success", i18n::t("workouts.logged"));
                    return Ok((jar, Redirect::to("/")).into_response());
                }
                Err(QuickError::Fix(key)) => key,
                // The person is no member of the organisation: nothing there
                // to log on.
                Err(QuickError::Entry(EntryError::NotFound)) => return Err(ApiError::NotFound),
                Err(QuickError::Entry(e)) => match entry_error_key(&e) {
                    Some(key) => key,
                    None => return Err(ApiError::internal(e)),
                },
                Err(QuickError::Me(MeError::UnknownProject)) => "workouts.err_project",
                Err(QuickError::Me(MeError::NotFound)) => return Err(ApiError::NotFound),
                Err(QuickError::Me(e)) => return Err(ApiError::internal(e)),
                Err(QuickError::Db(e)) => return Err(ApiError::internal(e)),
            }
        }
    };
    form.error = i18n::t(key).to_string();
    let page = render_quick(&core, &user, &jar, form).await?;
    Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
}

/// Puffin's public address, or the address of this request when none is set
/// (`true`).
fn base_url(stored: Option<String>, headers: &HeaderMap) -> (String, bool) {
    if let Some(url) = stored
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return (url, false);
    }
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost:3020");
    (format!("http://{host}"), true)
}

async fn recipes_page(
    State(core): State<Core>,
    user: CurrentUser,
    jar: SignedCookieJar,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    let sensor = query_value(&uri, "sensor")
        .unwrap_or_default()
        .trim()
        .to_string();
    let asked = uri.query().is_some_and(|q| !q.is_empty());
    let sensor_error = if asked && !ha::is_sensor(&sensor) {
        i18n::t("workouts.err_sensor").to_string()
    } else {
        String::new()
    };
    let uid = user.id;
    let (stored, project) = core
        .with_conn(move |c| Ok((settings::base_url(c)?, workout_project(c, uid)?)))
        .await?;
    let (url, guessed_url) = base_url(stored, &headers);
    let slug = crate::zones::ha::person_slug(&user.username, user.id);
    // The form sends `with_name=0` and, when ticked, `with_name=1` after it.
    let with_name = query_value(&uri, "with_name").is_none_or(|v| v.trim() != "0");
    let recipe = (asked && sensor_error.is_empty())
        .then(|| ha::garmin_snippet(&url, &slug, &sensor, with_name));
    let (ctx, jar) = PageCtx::build(
        &core,
        Some(&user),
        &jar,
        i18n::t("workouts.recipes_title"),
        "settings",
        "me",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(RecipesPage {
            ctx,
            sensor,
            sensor_error,
            secret: ha::secret_name(&slug),
            project_name: project.map(|(_, name)| name).unwrap_or_default(),
            recipe,
            with_name,
            guessed_url,
        }),
    ))
}
