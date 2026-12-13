//! Clients: who the projects are for. A project can have one client.
//!
//! The model (functions over a connection) comes first; the pages under
//! `/settings/clients` follow. Names are unique per organisation without
//! regard to case (`crate::names`). A client is archived, never deleted: it
//! leaves the pickers and its projects keep it. Every lookup by id goes
//! through the organisation, and every change is written to the audit log at
//! the time the caller gives, which is the app clock.

use std::collections::HashMap;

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
use crate::names::{self, NameError};
use crate::scope::OrgScope;

/// The Settings tab for clients: everyone keeps the list of clients.
pub const TAB: SettingsTab = SettingsTab {
    id: "clients",
    href: "/settings/clients",
    label: "clients.title",
    icon: "users",
    access: TabAccess::Everyone,
};

/// A client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub id: i64,
    pub org_id: i64,
    pub name: String,
    pub archived: bool,
}

const SELECT: &str = "SELECT id, org_id, name, archived FROM clients";

fn client_row(r: &Row<'_>) -> rusqlite::Result<Client> {
    Ok(Client {
        id: r.get(0)?,
        org_id: r.get(1)?,
        name: r.get(2)?,
        archived: r.get(3)?,
    })
}

fn snapshot(c: &Client) -> Value {
    json!({ "name": c.name, "archived": c.archived })
}

/// The organisation's clients by name (case folded); archived ones only
/// when asked for.
pub fn list(
    conn: &Connection,
    org_id: i64,
    include_archived: bool,
) -> rusqlite::Result<Vec<Client>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE org_id = ?1 AND (?2 OR archived = 0) ORDER BY name_key, id"
    ))?;
    stmt.query_map(params![org_id, include_archived], client_row)?
        .collect()
}

/// The client with `id` in the organisation `org_id`, if there is one. A
/// client of another organisation is not found.
pub fn get(conn: &Connection, org_id: i64, id: i64) -> rusqlite::Result<Option<Client>> {
    conn.query_row(
        &format!("{SELECT} WHERE id = ?1 AND org_id = ?2"),
        params![id, org_id],
        client_row,
    )
    .optional()
}

/// Whether another client (not `except`) already has the name `key`.
fn taken(conn: &Connection, org_id: i64, key: &str, except: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM clients WHERE org_id = ?1 AND name_key = ?2 AND id <> ?3)",
        params![org_id, key, except],
        |r| r.get(0),
    )
}

/// Adds a client and returns its id. `now` is the app clock's time.
pub fn insert(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    name: &str,
) -> Result<i64, NameError> {
    let (name, key) = names::checked(name)?;
    write(conn, || {
        if taken(conn, org_id, &key, 0)? {
            return Err(NameError::Taken);
        }
        conn.execute(
            "INSERT INTO clients (org_id, name, name_key, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![org_id, name, key, ts(now)],
        )?;
        let id = conn.last_insert_rowid();
        let created = get(conn, org_id, id)?.ok_or(NameError::NotFound)?;
        record_at(
            conn,
            org_id,
            now,
            actor,
            None,
            Subject::Client(id),
            "create",
            None,
            Some(&snapshot(&created)),
        )?;
        Ok(id)
    })
}

/// Renames a client. Saving the name it already has changes nothing and
/// writes no audit row; only the case may change.
pub fn rename(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    id: i64,
    name: &str,
) -> Result<(), NameError> {
    let (name, key) = names::checked(name)?;
    write(conn, || {
        let before = get(conn, org_id, id)?.ok_or(NameError::NotFound)?;
        if before.name == name {
            return Ok(());
        }
        if taken(conn, org_id, &key, id)? {
            return Err(NameError::Taken);
        }
        conn.execute(
            "UPDATE clients SET name = ?2, name_key = ?3 WHERE id = ?1 AND org_id = ?4",
            params![id, name, key, org_id],
        )?;
        let after = Client {
            name,
            ..before.clone()
        };
        record_at(
            conn,
            org_id,
            now,
            actor,
            None,
            Subject::Client(id),
            "rename",
            Some(&snapshot(&before)),
            Some(&snapshot(&after)),
        )?;
        Ok(())
    })
}

/// Archives a client (it leaves the pickers; its projects keep it) or brings
/// it back. Doing what is already done changes nothing.
pub fn set_archived(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    id: i64,
    archived: bool,
) -> Result<(), NameError> {
    write(conn, || {
        let before = get(conn, org_id, id)?.ok_or(NameError::NotFound)?;
        if before.archived == archived {
            return Ok(());
        }
        conn.execute(
            "UPDATE clients SET archived = ?2 WHERE id = ?1 AND org_id = ?3",
            params![id, archived, org_id],
        )?;
        let after = Client {
            archived,
            ..before.clone()
        };
        record_at(
            conn,
            org_id,
            now,
            actor,
            None,
            Subject::Client(id),
            if archived { "archive" } else { "unarchive" },
            Some(&snapshot(&before)),
            Some(&snapshot(&after)),
        )?;
        Ok(())
    })
}

/// The names of the organisation's clients (archived ones too) by id.
pub fn names(conn: &Connection, org_id: i64) -> rusqlite::Result<HashMap<i64, String>> {
    let mut stmt = conn.prepare("SELECT id, name FROM clients WHERE org_id = ?1")?;
    stmt.query_map([org_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

/// What a picker shows for a project: its name, and its client's in
/// brackets, so that two projects with one name are told apart.
pub fn project_label(name: &str, client_id: Option<i64>, clients: &HashMap<i64, String>) -> String {
    match client_id.and_then(|id| clients.get(&id)) {
        Some(client) => format!("{name} ({client})"),
        None => name.to_string(),
    }
}

/// How many projects that are not archived each client has.
pub fn project_counts(conn: &Connection, org_id: i64) -> rusqlite::Result<HashMap<i64, i64>> {
    let mut stmt = conn.prepare(
        "SELECT client_id, COUNT(*) FROM projects
          WHERE org_id = ?1 AND client_id IS NOT NULL AND archived = 0
          GROUP BY client_id",
    )?;
    stmt.query_map([org_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

// ---------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------

/// The routes of the client pages.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/settings/clients", on_get(list_page).post(create))
        .route("/settings/clients/{id}", post(rename_client))
        .route("/settings/clients/{id}/archive", post(archive))
}

/// One line of the list.
pub struct ClientRow {
    pub client: Client,
    pub projects: i64,
}

#[derive(Template)]
#[template(path = "clients.html")]
struct ListPage {
    ctx: PageCtx,
    rows: Vec<ClientRow>,
    show_archived: bool,
    has_archived: bool,
    /// Not a viewer (who only reads).
    can_edit: bool,
    /// What is wrong with the last change; shown above the list.
    error: String,
    /// What was typed in the add field.
    add_value: String,
    /// The client whose rename was refused (0: none) and what was typed.
    edit_id: i64,
    edit_value: String,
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

/// The words for a refused name.
pub(crate) fn name_error_text(e: &NameError) -> Option<&'static str> {
    match e {
        NameError::Empty => Some(i18n::t("names.err_empty")),
        NameError::TooLong => Some(i18n::t("names.err_long")),
        NameError::Taken => Some(i18n::t("names.err_taken")),
        NameError::BadChars => Some(i18n::t("names.err_chars")),
        NameError::NotFound | NameError::Db(_) => None,
    }
}

/// Turns a model error that is not the person's to fix into the page error.
fn fatal(e: NameError) -> ApiError {
    match e {
        NameError::NotFound => ApiError::NotFound,
        other => ApiError::internal(other),
    }
}

/// What the page shows besides the list.
#[derive(Default)]
struct Extra {
    error: String,
    add_value: String,
    edit_id: i64,
    edit_value: String,
}

async fn render_list(
    core: &Core,
    user: &CurrentUser,
    org_id: i64,
    jar: &SignedCookieJar,
    show_archived: bool,
    extra: Extra,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<ListPage>)> {
    let (rows, has_archived) = core
        .with_conn(move |c| {
            let all = list(c, org_id, true)?;
            let counts = project_counts(c, org_id)?;
            let has_archived = all.iter().any(|x| x.archived);
            let rows = all
                .into_iter()
                .filter(|x| show_archived || !x.archived)
                .map(|x| ClientRow {
                    projects: counts.get(&x.id).copied().unwrap_or(0),
                    client: x,
                })
                .collect();
            Ok((rows, has_archived))
        })
        .await?;
    let (ctx, jar) = PageCtx::build(
        core,
        Some(user),
        jar,
        i18n::t("clients.title"),
        "settings",
        "clients",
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
            error: extra.error,
            add_value: extra.add_value,
            edit_id: extra.edit_id,
            edit_value: extra.edit_value,
        }),
    ))
}

async fn list_page(
    State(core): State<Core>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    uri: axum::http::Uri,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<ListPage>)> {
    let show_archived = uri
        .query()
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes()).any(|(k, v)| k == "archived" && truthy(&v))
        })
        .unwrap_or(false);
    render_list(
        &core,
        &user,
        scope.id(),
        &jar,
        show_archived,
        Extra::default(),
    )
    .await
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
    let name = form_value(&body, "name").unwrap_or_default();
    let (now, actor) = (puffin.clock.now(), Actor::User(user.id));
    let typed = name.clone();
    let saved = core
        .with_conn(move |c| Ok(insert(c, now, actor, org_id, &typed)))
        .await?;
    match saved {
        Ok(_) => {
            let jar = flash(
                jar,
                "success",
                i18n::tf("clients.added", &[("name", name.trim())]),
            );
            Ok((jar, Redirect::to("/settings/clients")).into_response())
        }
        Err(e) => match name_error_text(&e) {
            Some(text) => {
                let extra = Extra {
                    error: text.to_string(),
                    add_value: name,
                    ..Extra::default()
                };
                let page = render_list(&core, &user, org_id, &jar, false, extra).await?;
                Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
            }
            None => Err(fatal(e)),
        },
    }
}

async fn load(core: &Core, org_id: i64, id: i64) -> ApiResult<Client> {
    core.with_conn(move |c| get(c, org_id, id))
        .await?
        .ok_or(ApiError::NotFound)
}

async fn rename_client(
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
    let name = form_value(&body, "name").unwrap_or_default();
    let (now, actor) = (puffin.clock.now(), Actor::User(user.id));
    let typed = name.clone();
    let saved = core
        .with_conn(move |c| Ok(rename(c, now, actor, org_id, id, &typed)))
        .await?;
    match saved {
        Ok(()) => {
            let jar = flash(
                jar,
                "success",
                i18n::tf("clients.saved", &[("name", name.trim())]),
            );
            Ok((jar, Redirect::to("/settings/clients")).into_response())
        }
        Err(e) => match name_error_text(&e) {
            Some(text) => {
                let extra = Extra {
                    error: text.to_string(),
                    edit_id: before.id,
                    edit_value: name,
                    ..Extra::default()
                };
                let page = render_list(&core, &user, org_id, &jar, before.archived, extra).await?;
                Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
            }
            None => Err(fatal(e)),
        },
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
    let client = load(&core, org_id, id).await?;
    // `archived=false` brings it back; anything else archives it.
    let archived = form_value(&body, "archived")
        .map(|v| !matches!(v.trim(), "false" | "0" | "no"))
        .unwrap_or(true);
    let (now, actor) = (puffin.clock.now(), Actor::User(user.id));
    core.with_conn(move |c| Ok(set_archived(c, now, actor, org_id, id, archived)))
        .await?
        .map_err(fatal)?;
    let key = if archived {
        "clients.archived_done"
    } else {
        "clients.restored_done"
    };
    let jar = flash(jar, "success", i18n::tf(key, &[("name", &client.name)]));
    let to = if archived {
        "/settings/clients"
    } else {
        "/settings/clients?archived=1"
    };
    Ok((jar, Redirect::to(to)).into_response())
}
