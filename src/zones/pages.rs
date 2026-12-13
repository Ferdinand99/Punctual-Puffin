//! The zone pages: a person's zones (`/zones`), adding and changing one, its
//! recent events, switching it off or deleting it, and its Home Assistant
//! recipe (`/zones/{id}/ha`).
//!
//! Every page shows and changes the signed-in person's own zones only:
//! another person's zone is "not found". A viewer reads and changes nothing.

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get as on_get, post};
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use rusqlite::{Connection, OptionalExtension, params};
use vole_kit::auth::CurrentUser;
use vole_kit::db::settings;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::{PageCtx, flash};
use vole_kit::state::Core;

use super::{Deleted, Zone, ZoneError, ZoneInput, ha};
use crate::Puffin;
use crate::audit::Actor;
use crate::db::parse_ts_at;
use crate::entries::pages::TagChoice;
use crate::org::member_org;
use crate::{org, period, projects, tags};

/// How many events the zone page lists.
pub const EVENTS_SHOWN: i64 = 50;

/// The routes of the zone pages.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/zones", on_get(list_page))
        .route("/zones/new", on_get(new_page).post(create))
        .route("/zones/{id}", on_get(edit_page).post(save))
        .route("/zones/{id}/delete", post(delete_zone))
        .route("/zones/{id}/ha", on_get(recipe_page))
}

/// One zone in the list.
pub struct ZoneRow {
    pub zone: Zone,
    pub project: String,
    pub rules: String,
}

impl ZoneRow {
    /// The id of the copy field of the zone's public id.
    pub fn copy_id(&self) -> String {
        format!("zone-{}-id", self.zone.id)
    }
}

/// One project in the picker.
pub struct ProjectChoice {
    pub id: i64,
    pub name: String,
    pub selected: bool,
}

/// One logged event on the zone page.
pub struct EventRow {
    pub at: String,
    pub kind: String,
    pub outcome: String,
    /// `ok` for recorded and duplicate events, `warn` for rejected ones.
    pub tone: &'static str,
    pub entry_href: String,
    pub entry_label: String,
}

/// The add or edit form (`id` 0: add). The rules are in whole minutes and
/// hours, as typed.
pub struct ZoneForm {
    pub id: i64,
    pub name: String,
    pub project_id: Option<i64>,
    pub enter_delay_min: String,
    pub leave_grace_min: String,
    pub max_open_h: String,
    pub close_at_midnight: bool,
    pub active: bool,
    pub tag_ids: Vec<i64>,
    pub name_error: String,
    pub error: String,
}

impl ZoneForm {
    fn new() -> Self {
        let std = ZoneInput::new("");
        ZoneForm {
            id: 0,
            name: String::new(),
            project_id: None,
            enter_delay_min: (std.enter_delay_s / 60).to_string(),
            leave_grace_min: (std.leave_grace_s / 60).to_string(),
            max_open_h: std.max_open_h.to_string(),
            close_at_midnight: std.close_at_midnight,
            active: true,
            tag_ids: Vec::new(),
            name_error: String::new(),
            error: String::new(),
        }
    }

    fn of(z: &Zone) -> Self {
        ZoneForm {
            id: z.id,
            name: z.name.clone(),
            project_id: z.project_id,
            enter_delay_min: (z.enter_delay_s / 60).to_string(),
            leave_grace_min: (z.leave_grace_s / 60).to_string(),
            max_open_h: z.max_open_h.to_string(),
            close_at_midnight: z.close_at_midnight,
            active: z.active,
            tag_ids: z.tag_ids.clone(),
            name_error: String::new(),
            error: String::new(),
        }
    }

    pub fn recipe_href(&self) -> String {
        format!("/zones/{}/ha", self.id)
    }

    pub fn action(&self) -> String {
        if self.id == 0 {
            "/zones/new".into()
        } else {
            format!("/zones/{}", self.id)
        }
    }
}

#[derive(Template)]
#[template(path = "zones.html")]
struct ListPage {
    ctx: PageCtx,
    rows: Vec<ZoneRow>,
    can_edit: bool,
}

#[derive(Template)]
#[template(path = "zone_edit.html")]
struct EditPage {
    ctx: PageCtx,
    title: String,
    form: ZoneForm,
    public_id: String,
    projects: Vec<ProjectChoice>,
    tags: Vec<TagChoice>,
    events: Vec<EventRow>,
    can_edit: bool,
}

#[derive(Template)]
#[template(path = "zone_ha.html")]
struct RecipePage {
    ctx: PageCtx,
    zone: Zone,
    back_href: String,
    person: String,
    ha_zone: String,
    person_error: String,
    ha_zone_error: String,
    recipe: Option<crate::hooks::recipe::Recipe>,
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
    url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
}

fn truthy(v: &str) -> bool {
    matches!(v.trim(), "true" | "on" | "1" | "yes")
}

/// A project id that no project has: what a value that is not a number
/// reads as, so the model answers "no such project".
const NO_SUCH_PROJECT: i64 = -1;

/// A tag id that no tag has: what a value that is not a number reads as, so
/// the model answers "no such tag".
const NO_SUCH_TAG: i64 = -1;

/// What the form says; `base` is the zone being edited (`None`: a new one).
/// The page's own form always sends both switches (a hidden `false` first).
fn read_form(body: &[u8], base: Option<&Zone>) -> ZoneForm {
    let mut form = base.map_or_else(ZoneForm::new, ZoneForm::of);
    form.name = form_value(body, "name")
        .unwrap_or_default()
        .trim()
        .to_string();
    if let Some(raw) = form_value(body, "project_id") {
        form.project_id = match raw.trim() {
            "" => None,
            v => Some(v.parse().unwrap_or(NO_SUCH_PROJECT)),
        };
    }
    for (key, field) in [
        ("enter_delay_min", &mut form.enter_delay_min),
        ("leave_grace_min", &mut form.leave_grace_min),
        ("max_open_h", &mut form.max_open_h),
    ] {
        if let Some(v) = form_value(body, key) {
            *field = v.trim().to_string();
        }
    }
    if let Some(v) = form_value(body, "close_at_midnight") {
        form.close_at_midnight = truthy(&v);
    }
    if let Some(v) = form_value(body, "active") {
        form.active = truthy(&v);
    }
    // The page's form lists the tags (a hidden `tags`) when there are tags
    // to pick from; a post without it leaves the zone's tags as they are.
    if form_value(body, "tags").is_some() {
        form.tag_ids = url::form_urlencoded::parse(body)
            .filter(|(k, _)| k == "tag_id")
            .map(|(_, v)| v.trim().parse().unwrap_or(NO_SUCH_TAG))
            .collect();
    }
    form
}

/// The input the form stands for, or the form with its mistakes marked.
fn input_of(form: &mut ZoneForm) -> Option<ZoneInput> {
    let number = |s: &str| s.trim().parse::<i64>().ok();
    let (Some(delay), Some(grace), Some(hours)) = (
        number(&form.enter_delay_min),
        number(&form.leave_grace_min),
        number(&form.max_open_h),
    ) else {
        form.error = i18n::t("zones.err_number").to_string();
        return None;
    };
    Some(ZoneInput {
        name: form.name.clone(),
        project_id: form.project_id,
        enter_delay_s: delay.saturating_mul(60),
        leave_grace_s: grace.saturating_mul(60),
        max_open_h: hours,
        close_at_midnight: form.close_at_midnight,
        active: form.active,
        tag_ids: form.tag_ids.clone(),
    })
}

/// Puts the person's mistake on the form. `false`: not theirs to fix.
fn show_error(form: &mut ZoneForm, e: &ZoneError) -> bool {
    let key = match e {
        ZoneError::NameEmpty => {
            form.name_error = i18n::t("zones.err_name_empty").into();
            return true;
        }
        ZoneError::NameTooLong => {
            form.name_error = i18n::t("zones.err_name_long").into();
            return true;
        }
        ZoneError::EnterDelayOutOfRange => "zones.err_enter_delay",
        ZoneError::LeaveGraceOutOfRange => "zones.err_leave_grace",
        ZoneError::MaxOpenOutOfRange => "zones.err_max_open",
        ZoneError::UnknownProject => "zones.err_project",
        ZoneError::UnknownTag => "zones.err_tag",
        ZoneError::NotFound | ZoneError::Db(_) => return false,
    };
    form.error = i18n::t(key).into();
    true
}

fn fatal(e: ZoneError) -> ApiError {
    match e {
        ZoneError::NotFound => ApiError::NotFound,
        other => ApiError::internal(other),
    }
}

/// Zone `id` if it is the signed-in person's, in their own organisation
/// (zones are personal: the organisation an instance administrator switched
/// to does not matter here).
async fn own_zone(core: &Core, user: &CurrentUser, id: i64) -> ApiResult<Zone> {
    let uid = user.id;
    core.with_conn(move |c| Ok((super::get(c, id)?, member_org(c, uid)?)))
        .await
        .map(|(zone, own_org)| zone.filter(|z| z.user_id == uid && z.org_id == own_org))?
        .ok_or(ApiError::NotFound)
}

/// The projects a zone can be linked to: the ones not archived, and the
/// zone's own even if it is.
fn project_choices(
    conn: &Connection,
    org_id: i64,
    selected: Option<i64>,
) -> rusqlite::Result<Vec<ProjectChoice>> {
    let clients = crate::clients::names(conn, org_id)?;
    Ok(projects::list(conn, org_id, true)?
        .into_iter()
        .filter(|p| !p.archived || Some(p.id) == selected)
        .map(|p| ProjectChoice {
            selected: Some(p.id) == selected,
            id: p.id,
            name: crate::clients::project_label(&p.name, p.client_id, &clients),
        })
        .collect())
}

fn local(t: Timestamp, tz: &TimeZone) -> String {
    format!(
        "{} {}",
        period::fmt_date_nb(period::local_date(t, tz)),
        t.to_zoned_datetime(tz.clone()).strftime("%H:%M:%S")
    )
}

/// The newest [`EVENTS_SHOWN`] events of zone `zone_id`, with the entry each
/// recorded one falls in.
fn events(conn: &Connection, zone_id: i64, tz: &TimeZone) -> rusqlite::Result<Vec<EventRow>> {
    let mut stmt = conn.prepare(
        "SELECT kind, occurred_at, outcome FROM zone_events
          WHERE zone_id = ?1 ORDER BY occurred_at DESC, id DESC LIMIT ?2",
    )?;
    let raw: Vec<(String, String, String)> = stmt
        .query_map(params![zone_id, EVENTS_SHOWN], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut entry = conn.prepare_cached(
        "SELECT id, start_at, end_at FROM time_entries
          WHERE zone_id = ?1 AND COALESCE(zone_start_at, start_at) <= ?2
            AND (end_at IS NULL OR end_at >= ?2)
          ORDER BY start_at DESC LIMIT 1",
    )?;
    let mut rows = Vec::with_capacity(raw.len());
    for (kind, occurred, outcome) in raw {
        let at = parse_ts_at(&occurred, 1)?;
        let (mut entry_href, mut entry_label) = (String::new(), String::new());
        if outcome == "recorded" {
            let found: Option<(i64, String, Option<String>)> = entry
                .query_row(params![zone_id, occurred], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;
            if let Some((id, start, end)) = found {
                let start = parse_ts_at(&start, 1)?;
                let end = match end {
                    Some(e) => period::fmt_hm(parse_ts_at(&e, 2)?, tz),
                    None => "…".into(),
                };
                entry_href = format!("/entries/{id}");
                entry_label = format!("{}–{end}", period::fmt_hm(start, tz));
            }
        }
        rows.push(EventRow {
            at: local(at, tz),
            kind: match kind.as_str() {
                "enter" => i18n::t("zones.event_enter"),
                _ => i18n::t("zones.event_leave"),
            }
            .to_string(),
            tone: if matches!(outcome.as_str(), "recorded" | "duplicate") {
                "ok"
            } else {
                "warn"
            },
            outcome: match outcome.as_str() {
                "recorded" => i18n::t("zones.outcome_recorded"),
                "duplicate" => i18n::t("zones.outcome_duplicate"),
                "conflict" => i18n::t("zones.outcome_conflict"),
                "too_old" => i18n::t("zones.outcome_too_old"),
                _ => i18n::t("zones.outcome_in_future"),
            }
            .to_string(),
            entry_href,
            entry_label,
        });
    }
    Ok(rows)
}

fn rules_text(z: &Zone) -> String {
    let mut s = i18n::tf(
        "zones.rules_short",
        &[
            ("delay", &(z.enter_delay_s / 60).to_string()),
            ("grace", &(z.leave_grace_s / 60).to_string()),
            ("hours", &z.max_open_h.to_string()),
        ],
    )
    .to_string();
    if z.close_at_midnight {
        s.push_str(" · ");
        s.push_str(i18n::t("zones.midnight_short"));
    }
    s
}

async fn list_page(
    State(core): State<Core>,
    user: CurrentUser,
    jar: SignedCookieJar,
) -> ApiResult<impl IntoResponse> {
    let uid = user.id;
    let rows = core
        .with_conn(move |c| {
            // Zones are the person's own: their organisation's projects.
            let own_org = member_org(c, uid)?;
            let names: std::collections::HashMap<i64, String> = projects::list(c, own_org, true)?
                .into_iter()
                .map(|p| (p.id, p.name))
                .collect();
            Ok(super::list_for_user(c, uid)?
                .into_iter()
                .filter(|z| z.org_id == own_org)
                .map(|z| ZoneRow {
                    project: z
                        .project_id
                        .and_then(|id| names.get(&id).cloned())
                        .unwrap_or_default(),
                    rules: rules_text(&z),
                    zone: z,
                })
                .collect::<Vec<_>>())
        })
        .await?;
    let (ctx, jar) = PageCtx::build(
        &core,
        Some(&user),
        &jar,
        i18n::t("zones.title"),
        "zones",
        "",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(ListPage {
            ctx,
            rows,
            can_edit: user.can_edit(),
        }),
    ))
}

async fn render_edit(
    core: &Core,
    user: &CurrentUser,
    jar: &SignedCookieJar,
    form: ZoneForm,
    stored: Option<&Zone>,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<EditPage>)> {
    let title = match stored {
        Some(z) => z.name.clone(),
        None => i18n::t("zones.add").to_string(),
    };
    let selected = form.project_id;
    let uid = user.id;
    let zone_id = stored.map(|z| z.id);
    let ticked = form.tag_ids.clone();
    let (projects, tag_choices, events) = core
        .with_conn(move |c| {
            let tz = period::tz_from_name(&org::timezone(c)?);
            let events = match zone_id {
                Some(id) => events(c, id, &tz)?,
                None => Vec::new(),
            };
            let own_org = member_org(c, uid)?;
            let tag_choices = tags::list(c, own_org)?
                .into_iter()
                .map(|t| TagChoice {
                    checked: ticked.contains(&t.id),
                    id: t.id,
                    name: t.name,
                })
                .collect();
            Ok((project_choices(c, own_org, selected)?, tag_choices, events))
        })
        .await?;
    let (ctx, jar) = PageCtx::build(core, Some(user), jar, title.clone(), "zones", "").await;
    Ok((
        jar,
        HtmlTemplate(EditPage {
            ctx,
            title,
            public_id: stored.map(|z| z.public_id.clone()).unwrap_or_default(),
            form,
            projects,
            tags: tag_choices,
            events,
            can_edit: user.can_edit(),
        }),
    ))
}

async fn new_page(
    State(core): State<Core>,
    user: CurrentUser,
    jar: SignedCookieJar,
) -> ApiResult<impl IntoResponse> {
    crate::access::require_write(&user)?;
    render_edit(&core, &user, &jar, ZoneForm::new(), None).await
}

async fn create(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    crate::access::require_write(&user)?;
    let mut form = read_form(&body, None);
    let saved = match input_of(&mut form) {
        Some(input) => {
            let (now, uid) = (puffin.clock.now(), user.id);
            Some(
                core.with_conn(move |c| Ok(super::insert(c, now, Actor::User(uid), uid, &input)))
                    .await?,
            )
        }
        None => None,
    };
    match saved {
        Some(Ok(id)) => {
            let jar = flash(
                jar,
                "success",
                i18n::tf("zones.added", &[("name", &form.name)]),
            );
            Ok((jar, Redirect::to(&format!("/zones/{id}/ha"))).into_response())
        }
        Some(Err(e)) if !show_error(&mut form, &e) => Err(fatal(e)),
        _ => {
            let page = render_edit(&core, &user, &jar, form, None).await?;
            Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
        }
    }
}

async fn edit_page(
    State(core): State<Core>,
    user: CurrentUser,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    let zone = own_zone(&core, &user, id).await?;
    render_edit(&core, &user, &jar, ZoneForm::of(&zone), Some(&zone)).await
}

async fn save(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    crate::access::require_write(&user)?;
    let zone = own_zone(&core, &user, id).await?;
    let mut form = read_form(&body, Some(&zone));
    let saved = match input_of(&mut form) {
        Some(input) => {
            let (now, uid) = (puffin.clock.now(), user.id);
            Some(
                core.with_conn(move |c| Ok(super::update(c, now, Actor::User(uid), id, &input)))
                    .await?,
            )
        }
        None => None,
    };
    match saved {
        Some(Ok(())) => {
            let jar = flash(
                jar,
                "success",
                i18n::tf("zones.saved", &[("name", &form.name)]),
            );
            Ok((jar, Redirect::to("/zones")).into_response())
        }
        Some(Err(e)) if !show_error(&mut form, &e) => Err(fatal(e)),
        _ => {
            let page = render_edit(&core, &user, &jar, form, Some(&zone)).await?;
            Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
        }
    }
}

async fn delete_zone(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    crate::access::require_write(&user)?;
    let zone = own_zone(&core, &user, id).await?;
    let (now, uid) = (puffin.clock.now(), user.id);
    let done = core
        .with_conn(move |c| Ok(super::delete(c, now, Actor::User(uid), id)))
        .await?
        .map_err(fatal)?;
    let key = match done {
        Deleted::Removed => "zones.deleted_done",
        Deleted::Deactivated => "zones.deactivated_done",
    };
    let jar = flash(jar, "success", i18n::tf(key, &[("name", &zone.name)]));
    Ok((jar, Redirect::to("/zones")).into_response())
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

async fn recipe_page(
    State(core): State<Core>,
    user: CurrentUser,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    let zone = own_zone(&core, &user, id).await?;
    let person = query_value(&uri, "person")
        .unwrap_or_default()
        .trim()
        .to_string();
    let ha_zone = query_value(&uri, "ha_zone")
        .unwrap_or_default()
        .trim()
        .to_string();
    let asked = uri.query().is_some_and(|q| !q.is_empty());
    let mut person_error = String::new();
    let mut ha_zone_error = String::new();
    if asked && !ha::is_tracked_entity(&person) {
        person_error = i18n::t("zones.err_person").to_string();
    }
    if asked && !ha::is_entity(&ha_zone, "zone") {
        ha_zone_error = i18n::t("zones.err_ha_zone").to_string();
    }
    let stored = core.with_conn(|c| settings::base_url(c)).await?;
    let (url, guessed_url) = base_url(stored, &headers);
    let recipe = if asked && person_error.is_empty() && ha_zone_error.is_empty() {
        Some(ha::snippet(
            &url,
            &zone,
            &ha::person_slug(&user.username, user.id),
            &person,
            &ha_zone,
        ))
    } else {
        None
    };
    let title = i18n::tf("zones.recipe_title", &[("name", &zone.name)]).to_string();
    let (ctx, jar) = PageCtx::build(&core, Some(&user), &jar, title, "zones", "").await;
    Ok((
        jar,
        HtmlTemplate(RecipePage {
            ctx,
            back_href: format!("/zones/{}", zone.id),
            zone,
            person,
            ha_zone,
            person_error,
            ha_zone_error,
            recipe,
            guessed_url,
        }),
    ))
}
