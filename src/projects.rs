//! Projects: what time is booked on, whether it counts toward the weekly
//! target, and each person's pinned quick-start list.
//!
//! The model (functions over a connection) comes first; the pages under
//! `/settings/projects` and the pin route follow. Every change is written to
//! the audit log at the time the caller gives, which is the app clock.

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get as on_get, post};
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};
use vole_kit::auth::CurrentUser;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::{PageCtx, SettingsTab, TabAccess, flash};
use vole_kit::state::Core;

use crate::Puffin;
use crate::audit::{Actor, Subject, record_at};
use crate::db::{ts, write};
use crate::org;
use crate::scope::OrgScope;

/// The colours a project can have, in the order the form shows them. Each has
/// a CSS class `pf-dot-<name>` in `puffin.css`.
pub const COLORS: &[&str] = &[
    "slate", "red", "orange", "amber", "green", "teal", "blue", "violet", "pink",
];

/// The colour a new project starts with.
pub const DEFAULT_COLOR: &str = "slate";

/// The longest project name, in characters.
pub const MAX_NAME_CHARS: usize = 200;

/// The Settings tab for projects: everyone keeps the list of projects.
pub const TAB: SettingsTab = SettingsTab {
    id: "projects",
    href: "/settings/projects",
    label: "projects.title",
    icon: "box",
    access: TabAccess::Everyone,
};

/// A project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: i64,
    pub org_id: i64,
    pub client_id: Option<i64>,
    pub name: String,
    pub color: String,
    /// Whether time on the project counts toward the weekly target.
    pub counts_toward_target: bool,
    pub archived: bool,
}

/// What a person can set on a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectInput {
    pub name: String,
    pub color: String,
    pub client_id: Option<i64>,
    pub counts_toward_target: bool,
}

/// Why a project could not be saved.
#[derive(Debug)]
pub enum ProjectError {
    EmptyName,
    NameTooLong,
    UnknownColor,
    UnknownClient,
    NotFound,
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for ProjectError {
    fn from(e: rusqlite::Error) -> Self {
        ProjectError::Db(e)
    }
}

impl std::fmt::Display for ProjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProjectError::EmptyName => f.write_str("the project needs a name"),
            ProjectError::NameTooLong => write!(f, "the name is over {MAX_NAME_CHARS} characters"),
            ProjectError::UnknownColor => f.write_str("not one of the project colours"),
            ProjectError::UnknownClient => f.write_str("there is no such client"),
            ProjectError::NotFound => f.write_str("there is no such project"),
            ProjectError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for ProjectError {}

const SELECT: &str = "SELECT id, org_id, client_id, name, color, counts_toward_target, archived
                        FROM projects";

fn project_row(r: &Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: r.get(0)?,
        org_id: r.get(1)?,
        client_id: r.get(2)?,
        name: r.get(3)?,
        color: r.get(4)?,
        counts_toward_target: r.get(5)?,
        archived: r.get(6)?,
    })
}

/// Sorts by name, ignoring case in every script (SQLite's `NOCASE` only
/// folds ASCII), then by id.
fn sort_by_name(projects: &mut [Project]) {
    projects.sort_by_cached_key(|p| (p.name.to_lowercase(), p.id));
}

/// The organisation's projects by name; archived ones only when asked for.
pub fn list(
    conn: &Connection,
    org_id: i64,
    include_archived: bool,
) -> rusqlite::Result<Vec<Project>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE org_id = ?1 AND (?2 OR archived = 0)"
    ))?;
    let mut projects = stmt
        .query_map(params![org_id, include_archived], project_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    sort_by_name(&mut projects);
    Ok(projects)
}

/// The project with `id` in the organisation `org_id`, if there is one. A
/// project of another organisation is not found: every lookup and write by id
/// goes through the organisation, so an id from a request can never reach
/// another organisation's data.
pub fn get(conn: &Connection, org_id: i64, id: i64) -> rusqlite::Result<Option<Project>> {
    conn.query_row(
        &format!("{SELECT} WHERE id = ?1 AND org_id = ?2"),
        params![id, org_id],
        project_row,
    )
    .optional()
}

/// The input as it will be stored: name trimmed, and every field checked.
/// The client must be one of the organisation's and not archived, except the
/// one the project already has (`current_client`), which stays selectable.
fn checked(
    conn: &Connection,
    org_id: i64,
    input: &ProjectInput,
    current_client: Option<i64>,
) -> Result<ProjectInput, ProjectError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(ProjectError::EmptyName);
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(ProjectError::NameTooLong);
    }
    if !COLORS.contains(&input.color.as_str()) {
        return Err(ProjectError::UnknownColor);
    }
    if let Some(client) = input.client_id {
        let known: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM clients
                             WHERE id = ?1 AND org_id = ?2 AND (archived = 0 OR id = ?3))",
            params![client, org_id, current_client],
            |r| r.get(0),
        )?;
        if !known {
            return Err(ProjectError::UnknownClient);
        }
    }
    Ok(ProjectInput {
        name: name.to_string(),
        ..input.clone()
    })
}

fn snapshot(p: &Project) -> Value {
    json!({
        "name": p.name,
        "color": p.color,
        "client_id": p.client_id,
        "counts_toward_target": p.counts_toward_target,
        "archived": p.archived,
    })
}

/// Adds a project and returns its id. `now` is the app clock's time (it
/// stamps the project and the audit row).
pub fn insert(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    input: &ProjectInput,
) -> Result<i64, ProjectError> {
    write(conn, || {
        let input = checked(conn, org_id, input, None)?;
        conn.execute(
            "INSERT INTO projects
                 (org_id, client_id, name, color, counts_toward_target, created_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                org_id,
                input.client_id,
                input.name,
                input.color,
                input.counts_toward_target,
                actor.user_id(),
                ts(now),
            ],
        )?;
        let id = conn.last_insert_rowid();
        let created = get(conn, org_id, id)?.ok_or(ProjectError::NotFound)?;
        record_at(
            conn,
            org_id,
            now,
            actor,
            None,
            Subject::Project(id),
            "create",
            None,
            Some(&snapshot(&created)),
        )?;
        Ok(id)
    })
}

/// Changes a project's name, colour, client and target switch. Saving what is
/// already there changes nothing and writes no audit row.
pub fn update(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    id: i64,
    input: &ProjectInput,
) -> Result<(), ProjectError> {
    write(conn, || {
        let before = get(conn, org_id, id)?.ok_or(ProjectError::NotFound)?;
        let input = checked(conn, org_id, input, before.client_id)?;
        conn.execute(
            "UPDATE projects
                SET name = ?2, color = ?3, client_id = ?4, counts_toward_target = ?5
              WHERE id = ?1",
            params![
                id,
                input.name,
                input.color,
                input.client_id,
                input.counts_toward_target
            ],
        )?;
        let after = get(conn, org_id, id)?.ok_or(ProjectError::NotFound)?;
        if before != after {
            record_at(
                conn,
                org_id,
                now,
                actor,
                None,
                Subject::Project(id),
                "update",
                Some(&snapshot(&before)),
                Some(&snapshot(&after)),
            )?;
        }
        Ok(())
    })
}

/// Archives a project (it leaves the pickers; its entries stay) or brings it
/// back. Doing what is already done changes nothing.
pub fn set_archived(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    id: i64,
    archived: bool,
) -> Result<(), ProjectError> {
    write(conn, || {
        let before = get(conn, org_id, id)?.ok_or(ProjectError::NotFound)?;
        if before.archived == archived {
            return Ok(());
        }
        conn.execute(
            "UPDATE projects SET archived = ?2 WHERE id = ?1",
            params![id, archived],
        )?;
        if !archived {
            // Its zones make entries again from now on, not from the stays
            // they only logged while it was archived (each zone's log says
            // so too).
            let zones: Vec<(i64, i64, String)> = conn
                .prepare("SELECT id, user_id, active_since FROM zones WHERE project_id = ?1 AND org_id = ?2")?
                .query_map(params![id, org_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let since = crate::db::ts(now);
            for (zone, user, before) in zones {
                conn.execute(
                    "UPDATE zones SET active_since = ?2 WHERE id = ?1",
                    params![zone, since],
                )?;
                record_at(
                    conn,
                    org_id,
                    now,
                    actor,
                    Some(user),
                    Subject::Zone(zone),
                    "project_unarchived",
                    Some(&json!({ "active_since": before })),
                    Some(&json!({ "active_since": since })),
                )?;
            }
        }
        let after = Project {
            archived,
            ..before.clone()
        };
        record_at(
            conn,
            org_id,
            now,
            actor,
            None,
            Subject::Project(id),
            if archived { "archive" } else { "unarchive" },
            Some(&snapshot(&before)),
            Some(&snapshot(&after)),
        )?;
        Ok(())
    })
}

/// Pins a project to the person's quick-start list (at the end), or takes it
/// off. Pinning twice keeps one place.
pub fn pin(
    conn: &Connection,
    org_id: i64,
    user_id: i64,
    project_id: i64,
    pinned: bool,
) -> Result<(), ProjectError> {
    write(conn, || {
        if get(conn, org_id, project_id)?.is_none() {
            return Err(ProjectError::NotFound);
        }
        if pinned {
            conn.execute(
                "INSERT OR IGNORE INTO pinned_projects (user_id, project_id, position)
                 VALUES (?1, ?2,
                         (SELECT COALESCE(MAX(position) + 1, 0)
                            FROM pinned_projects WHERE user_id = ?1))",
                params![user_id, project_id],
            )?;
        } else {
            conn.execute(
                "DELETE FROM pinned_projects WHERE user_id = ?1 AND project_id = ?2",
                params![user_id, project_id],
            )?;
        }
        Ok(())
    })
}

/// The person's pinned projects that are not archived, in the order pinned.
pub fn pinned(conn: &Connection, org_id: i64, user_id: i64) -> rusqlite::Result<Vec<Project>> {
    let mut stmt = conn.prepare(
        "SELECT p.id, p.org_id, p.client_id, p.name, p.color, p.counts_toward_target, p.archived
           FROM pinned_projects pp JOIN projects p ON p.id = pp.project_id
          WHERE pp.user_id = ?1 AND p.org_id = ?2 AND p.archived = 0
          ORDER BY pp.position, p.id",
    )?;
    stmt.query_map(params![user_id, org_id], project_row)?
        .collect()
}

// ---------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------

/// The routes of the project pages and the pin button.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/settings/projects", on_get(list_page))
        .route("/settings/projects/new", on_get(new_page).post(create))
        .route(
            "/settings/projects/{id}",
            on_get(edit_page).post(update_project),
        )
        .route("/settings/projects/{id}/archive", post(archive))
        .route("/projects/{id}/pin", post(pin_project))
}

/// One line of the list.
pub struct ProjectRow {
    pub project: Project,
    pub client: String,
    pub pinned: bool,
}

/// One colour in the form.
pub struct ColorChoice {
    pub value: &'static str,
    pub label: String,
    pub checked: bool,
}

/// One client in the form's picker.
pub struct ClientChoice {
    pub id: i64,
    pub name: String,
    pub selected: bool,
}

/// The add or edit form (`id` 0: add).
pub struct ProjectForm {
    pub id: i64,
    pub name: String,
    pub color: String,
    pub client_id: Option<i64>,
    pub counts: bool,
    pub archived: bool,
    /// What is wrong with the name; shown at the name field.
    pub name_error: String,
    /// What is wrong with anything else; shown above the form.
    pub error: String,
}

impl ProjectForm {
    fn new() -> Self {
        ProjectForm {
            id: 0,
            name: String::new(),
            color: DEFAULT_COLOR.into(),
            client_id: None,
            counts: true,
            archived: false,
            name_error: String::new(),
            error: String::new(),
        }
    }

    fn of(p: &Project) -> Self {
        ProjectForm {
            id: p.id,
            name: p.name.clone(),
            color: p.color.clone(),
            client_id: p.client_id,
            counts: p.counts_toward_target,
            archived: p.archived,
            name_error: String::new(),
            error: String::new(),
        }
    }

    pub fn action(&self) -> String {
        if self.id == 0 {
            "/settings/projects/new".into()
        } else {
            format!("/settings/projects/{}", self.id)
        }
    }

    pub fn archive_action(&self) -> String {
        format!("/settings/projects/{}/archive", self.id)
    }

    /// The colours, labelled in the current language, with this form's one
    /// checked.
    fn colors(&self) -> Vec<ColorChoice> {
        COLORS
            .iter()
            .map(|c| ColorChoice {
                value: c,
                label: color_label(c),
                checked: *c == self.color,
            })
            .collect()
    }
}

fn color_label(color: &str) -> String {
    match color {
        "slate" => i18n::t("projects.color_slate"),
        "red" => i18n::t("projects.color_red"),
        "orange" => i18n::t("projects.color_orange"),
        "amber" => i18n::t("projects.color_amber"),
        "green" => i18n::t("projects.color_green"),
        "teal" => i18n::t("projects.color_teal"),
        "blue" => i18n::t("projects.color_blue"),
        "violet" => i18n::t("projects.color_violet"),
        "pink" => i18n::t("projects.color_pink"),
        other => return other.to_string(),
    }
    .to_string()
}

#[derive(Template)]
#[template(path = "projects.html")]
struct ListPage {
    ctx: PageCtx,
    rows: Vec<ProjectRow>,
    show_archived: bool,
    has_archived: bool,
    /// Not a viewer (who only reads).
    can_edit: bool,
    /// Pins are the person's own: not offered in another organisation.
    can_pin: bool,
}

#[derive(Template)]
#[template(path = "project_edit.html")]
struct EditPage {
    ctx: PageCtx,
    /// The heading: the stored name of a project being edited, never what
    /// was typed in a rejected form.
    title: String,
    form: ProjectForm,
    colors: Vec<ColorChoice>,
    clients: Vec<ClientChoice>,
}

fn form_values(body: &[u8], key: &str) -> Vec<String> {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .collect()
}

/// The last value sent for `key` (a hidden field first, a checkbox after it:
/// the checkbox wins when it is checked).
fn form_value(body: &[u8], key: &str) -> Option<String> {
    form_values(body, key).pop()
}

fn truthy(v: &str) -> bool {
    matches!(v.trim(), "true" | "on" | "1" | "yes")
}

/// A client id that no client has: what a `client_id` that is not a number
/// reads as, so that the model answers "no such client" (a 422) instead of
/// the page quietly dropping the client.
const NO_SUCH_CLIENT: i64 = -1;

/// What the form says; `base` is the project being edited (`None`: a new
/// one). A field the form leaves out keeps the project's value (a new
/// project: the default). The exception is the target switch: the browser
/// sends nothing for an unchecked box, so an edit without it turns the switch
/// off, while a new project without it counts. The page's own form always
/// sends the switch (a hidden `false` first, the switch after it), so it never
/// depends on either default. The edit route replaces the whole form.
fn read_form(body: &[u8], base: Option<&Project>) -> ProjectForm {
    let mut form = base.map_or_else(ProjectForm::new, ProjectForm::of);
    form.name = form_value(body, "name")
        .unwrap_or_default()
        .trim()
        .to_string();
    if let Some(color) = form_value(body, "color") {
        form.color = color;
    }
    if let Some(raw) = form_value(body, "client_id") {
        let raw = raw.trim();
        form.client_id = match raw {
            "" => None,
            _ => Some(raw.parse().unwrap_or(NO_SUCH_CLIENT)),
        };
    }
    form.counts = form_value(body, "counts_toward_target")
        .map(|v| truthy(&v))
        .unwrap_or(base.is_none());
    form
}

fn input_of(form: &ProjectForm) -> ProjectInput {
    ProjectInput {
        name: form.name.clone(),
        color: form.color.clone(),
        client_id: form.client_id,
        counts_toward_target: form.counts,
    }
}

/// Puts the person's mistake on the form (at the name field when it is the
/// name). `false`: not a mistake the person can fix.
fn show_error(form: &mut ProjectForm, e: &ProjectError) -> bool {
    match e {
        ProjectError::EmptyName => form.name_error = i18n::t("projects.err_name_empty").into(),
        ProjectError::NameTooLong => form.name_error = i18n::t("projects.err_name_long").into(),
        ProjectError::UnknownColor => form.error = i18n::t("projects.err_color").into(),
        ProjectError::UnknownClient => form.error = i18n::t("projects.err_client").into(),
        ProjectError::NotFound | ProjectError::Db(_) => return false,
    }
    true
}

/// Turns a model error that is not the person's to fix into the page error.
fn fatal(e: ProjectError) -> ApiError {
    match e {
        ProjectError::NotFound => ApiError::NotFound,
        other => ApiError::internal(other),
    }
}

/// The organisation's clients a project can be linked to: not archived ones,
/// and the `selected` one (the project's own) even if it is archived.
async fn clients_for(
    core: &Core,
    org_id: i64,
    selected: Option<i64>,
) -> ApiResult<Vec<ClientChoice>> {
    core.with_conn(move |c| {
        let mut stmt = c.prepare(
            "SELECT id, name FROM clients WHERE org_id = ?1 AND (archived = 0 OR id = ?2)",
        )?;
        let mut rows = stmt
            .query_map(params![org_id, selected], |r| {
                Ok(ClientChoice {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    selected: selected == Some(r.get::<_, i64>(0)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.sort_by_cached_key(|c| (c.name.to_lowercase(), c.id));
        Ok(rows)
    })
    .await
}

async fn render_edit(
    core: &Core,
    user: &CurrentUser,
    org_id: i64,
    jar: &SignedCookieJar,
    form: ProjectForm,
    stored_name: Option<&str>,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<EditPage>)> {
    let title = match stored_name {
        Some(name) => name.to_string(),
        None => i18n::t("projects.add").to_string(),
    };
    let clients = clients_for(core, org_id, form.client_id).await?;
    let (ctx, jar) =
        PageCtx::build(core, Some(user), jar, title.clone(), "settings", "projects").await;
    let colors = form.colors();
    Ok((
        jar,
        HtmlTemplate(EditPage {
            ctx,
            title,
            form,
            colors,
            clients,
        }),
    ))
}

#[derive(Default)]
struct ListQuery {
    archived: bool,
}

fn list_query(query: Option<&str>) -> ListQuery {
    let archived = query
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes()).any(|(k, v)| k == "archived" && truthy(&v))
        })
        .unwrap_or(false);
    ListQuery { archived }
}

async fn list_page(
    State(core): State<Core>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    uri: axum::http::Uri,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<ListPage>)> {
    let ListQuery {
        archived: show_archived,
    } = list_query(uri.query());
    let user_id = user.id;
    let org_id = scope.id();
    let (rows, has_archived) = core
        .with_conn(move |c| {
            let projects = list(c, org_id, true)?;
            // Pins are the person's own, in their own organisation (as the
            // pin route has it).
            let pins_org = org::member_org(c, user_id)?;
            let pinned: Vec<i64> = pinned(c, pins_org, user_id)?.iter().map(|p| p.id).collect();
            let mut names = c.prepare("SELECT id, name FROM clients WHERE org_id = ?1")?;
            let clients: std::collections::HashMap<i64, String> = names
                .query_map([org_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let has_archived = projects.iter().any(|p| p.archived);
            let rows = projects
                .into_iter()
                .filter(|p| show_archived || !p.archived)
                .map(|p| ProjectRow {
                    client: p
                        .client_id
                        .and_then(|id| clients.get(&id).cloned())
                        .unwrap_or_default(),
                    pinned: pinned.contains(&p.id),
                    project: p,
                })
                .collect();
            Ok((rows, has_archived))
        })
        .await?;
    let (ctx, jar) = PageCtx::build(
        &core,
        Some(&user),
        &jar,
        i18n::t("projects.title"),
        "settings",
        "projects",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(ListPage {
            ctx,
            rows,
            show_archived,
            has_archived,
            can_edit: user.can_edit(),
            can_pin: user.can_edit() && !scope.foreign,
        }),
    ))
}

async fn new_page(
    State(core): State<Core>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
) -> ApiResult<impl IntoResponse> {
    crate::access::require_write(&user)?;
    render_edit(&core, &user, scope.id(), &jar, ProjectForm::new(), None).await
}

async fn create(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    crate::access::require_write(&user)?;
    let org_id = scope.id();
    let mut form = read_form(&body, None);
    let input = input_of(&form);
    let (now, actor) = (puffin.clock.now(), Actor::User(user.id));
    let saved = core
        .with_conn(move |c| Ok(insert(c, now, actor, org_id, &input)))
        .await?;
    match saved {
        Ok(_) => {
            let jar = flash(
                jar,
                "success",
                i18n::tf("projects.added", &[("name", &form.name)]),
            );
            Ok((jar, Redirect::to("/settings/projects")).into_response())
        }
        Err(e) if show_error(&mut form, &e) => {
            let page = render_edit(&core, &user, org_id, &jar, form, None).await?;
            Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
        }
        Err(e) => Err(fatal(e)),
    }
}

async fn load(core: &Core, org_id: i64, id: i64) -> ApiResult<Project> {
    core.with_conn(move |c| get(c, org_id, id))
        .await?
        .ok_or(ApiError::NotFound)
}

async fn edit_page(
    State(core): State<Core>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    crate::access::require_write(&user)?;
    let org_id = scope.id();
    let project = load(&core, org_id, id).await?;
    render_edit(
        &core,
        &user,
        org_id,
        &jar,
        ProjectForm::of(&project),
        Some(&project.name),
    )
    .await
}

async fn update_project(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    crate::access::require_write(&user)?;
    let org_id = scope.id();
    let before = load(&core, org_id, id).await?;
    let mut form = read_form(&body, Some(&before));
    let input = input_of(&form);
    let (now, actor) = (puffin.clock.now(), Actor::User(user.id));
    let saved = core
        .with_conn(move |c| Ok(update(c, now, actor, org_id, id, &input)))
        .await?;
    match saved {
        Ok(()) => {
            let jar = flash(
                jar,
                "success",
                i18n::tf("projects.saved", &[("name", &form.name)]),
            );
            Ok((jar, Redirect::to("/settings/projects")).into_response())
        }
        Err(e) if show_error(&mut form, &e) => {
            let page = render_edit(&core, &user, org_id, &jar, form, Some(&before.name)).await?;
            Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
        }
        Err(e) => Err(fatal(e)),
    }
}

async fn archive(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    crate::access::require_write(&user)?;
    let org_id = scope.id();
    let project = load(&core, org_id, id).await?;
    // `archived=false` brings it back; anything else archives it.
    let archived = form_value(&body, "archived")
        .map(|v| !matches!(v.trim(), "false" | "0" | "no"))
        .unwrap_or(true);
    let (now, actor) = (puffin.clock.now(), Actor::User(user.id));
    core.with_conn(move |c| Ok(set_archived(c, now, actor, org_id, id, archived)))
        .await?
        .map_err(fatal)?;
    let key = if archived {
        "projects.archived_done"
    } else {
        "projects.restored_done"
    };
    let jar = flash(jar, "success", i18n::tf(key, &[("name", &project.name)]));
    Ok((jar, Redirect::to("/settings/projects")).into_response())
}

/// Where to go after pinning: a path on this site, else the project list.
/// Only a visible ASCII path that starts with a single `/` counts (no `//`,
/// no backslash, no space or control character, nothing outside ASCII): such
/// a value can be sent in a `Location` header as it is and never leaves the
/// site.
fn safe_next(next: Option<String>) -> String {
    match next {
        Some(n)
            if n.starts_with('/')
                && !n.starts_with("//")
                && !n.contains('\\')
                && n.bytes().all(|b| (0x21..0x7f).contains(&b)) =>
        {
            n
        }
        _ => "/settings/projects".into(),
    }
}

async fn pin_project(
    State(core): State<Core>,
    user: CurrentUser,
    Path(id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    crate::access::require_write(&user)?;
    let pinned = form_value(&body, "pinned")
        .map(|v| truthy(&v))
        .unwrap_or(true);
    let user_id = user.id;
    // A pin is the person's own: it needs a project of their own organisation.
    core.with_conn(move |c| {
        let own = org::member_org(c, user_id)?;
        Ok(pin(c, own, user_id, id, pinned))
    })
    .await?
    .map_err(fatal)?;
    Ok(Redirect::to(&safe_next(form_value(&body, "next"))).into_response())
}
