//! Tags: labels on time entries and zones. Everyone in the organisation
//! shares the same tags.
//!
//! The model (functions over a connection) comes first; the pages under
//! `/settings/tags` follow. Names are unique per organisation without regard
//! to case (`crate::names`). Deleting a tag takes it off its entries and
//! zones and keeps them. Every lookup by id goes through the organisation,
//! and every change is written to the audit log at the time the caller
//! gives, which is the app clock. A tag set on an entry or a zone is written
//! by `entries::update` and `zones::update` (and audited there).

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
use crate::clients::name_error_text;
use crate::db::write;
use crate::names::{self, NameError};
use crate::scope::OrgScope;

/// The Settings tab for tags: everyone keeps the list of tags.
pub const TAB: SettingsTab = SettingsTab {
    id: "tags",
    href: "/settings/tags",
    label: "tags.title",
    icon: "tag",
    access: TabAccess::Everyone,
};

/// A tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub id: i64,
    pub org_id: i64,
    pub name: String,
}

const SELECT: &str = "SELECT id, org_id, name FROM tags";

fn tag_row(r: &Row<'_>) -> rusqlite::Result<Tag> {
    Ok(Tag {
        id: r.get(0)?,
        org_id: r.get(1)?,
        name: r.get(2)?,
    })
}

/// The organisation's tags by name (case folded).
pub fn list(conn: &Connection, org_id: i64) -> rusqlite::Result<Vec<Tag>> {
    let mut stmt = conn.prepare(&format!("{SELECT} WHERE org_id = ?1 ORDER BY name_key, id"))?;
    stmt.query_map([org_id], tag_row)?.collect()
}

/// The tag with `id` in the organisation `org_id`, if there is one. A tag of
/// another organisation is not found.
pub fn get(conn: &Connection, org_id: i64, id: i64) -> rusqlite::Result<Option<Tag>> {
    conn.query_row(
        &format!("{SELECT} WHERE id = ?1 AND org_id = ?2"),
        params![id, org_id],
        tag_row,
    )
    .optional()
}

/// The tags of an entry, by name.
pub fn for_entry(conn: &Connection, entry_id: i64) -> rusqlite::Result<Vec<Tag>> {
    let mut stmt = conn.prepare_cached(
        "SELECT t.id, t.org_id, t.name
           FROM entry_tags et JOIN tags t ON t.id = et.tag_id
          WHERE et.entry_id = ?1 ORDER BY t.name_key, t.id",
    )?;
    stmt.query_map([entry_id], tag_row)?.collect()
}

/// The tags of each of the entries `ids` (an entry without tags is left
/// out), by name.
pub fn for_entries(
    conn: &Connection,
    ids: impl IntoIterator<Item = i64>,
) -> rusqlite::Result<HashMap<i64, Vec<Tag>>> {
    let mut map = HashMap::new();
    for id in ids {
        let tags = for_entry(conn, id)?;
        if !tags.is_empty() {
            map.insert(id, tags);
        }
    }
    Ok(map)
}

fn snapshot(t: &Tag) -> Value {
    json!({ "name": t.name })
}

/// Whether another tag (not `except`) already has the name `key`.
fn taken(conn: &Connection, org_id: i64, key: &str, except: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM tags WHERE org_id = ?1 AND name_key = ?2 AND id <> ?3)",
        params![org_id, key, except],
        |r| r.get(0),
    )
}

/// Adds a tag and returns its id. `now` is the app clock's time.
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
            "INSERT INTO tags (org_id, name, name_key) VALUES (?1, ?2, ?3)",
            params![org_id, name, key],
        )?;
        let id = conn.last_insert_rowid();
        let created = get(conn, org_id, id)?.ok_or(NameError::NotFound)?;
        record_at(
            conn,
            org_id,
            now,
            actor,
            None,
            Subject::Tag(id),
            "create",
            None,
            Some(&snapshot(&created)),
        )?;
        Ok(id)
    })
}

/// Renames a tag. Saving the name it already has changes nothing and writes
/// no audit row; only the case may change.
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
            "UPDATE tags SET name = ?2, name_key = ?3 WHERE id = ?1 AND org_id = ?4",
            params![id, name, key, org_id],
        )?;
        let after = Tag {
            name,
            ..before.clone()
        };
        record_at(
            conn,
            org_id,
            now,
            actor,
            None,
            Subject::Tag(id),
            "rename",
            Some(&snapshot(&before)),
            Some(&snapshot(&after)),
        )?;
        Ok(())
    })
}

/// Deletes a tag: it comes off its entries and zones, which stay. The audit
/// row says how many there were.
pub fn delete(
    conn: &Connection,
    now: Timestamp,
    actor: Actor,
    org_id: i64,
    id: i64,
) -> Result<(), NameError> {
    write(conn, || {
        let before = get(conn, org_id, id)?.ok_or(NameError::NotFound)?;
        let entries: i64 = conn.query_row(
            "SELECT COUNT(*) FROM entry_tags WHERE tag_id = ?1",
            [id],
            |r| r.get(0),
        )?;
        let zones: i64 = conn.query_row(
            "SELECT COUNT(*) FROM zone_tags WHERE tag_id = ?1",
            [id],
            |r| r.get(0),
        )?;
        conn.execute("DELETE FROM entry_tags WHERE tag_id = ?1", [id])?;
        conn.execute("DELETE FROM zone_tags WHERE tag_id = ?1", [id])?;
        conn.execute(
            "DELETE FROM tags WHERE id = ?1 AND org_id = ?2",
            params![id, org_id],
        )?;
        let mut was = snapshot(&before);
        was["entries"] = json!(entries);
        was["zones"] = json!(zones);
        record_at(
            conn,
            org_id,
            now,
            actor,
            None,
            Subject::Tag(id),
            "delete",
            Some(&was),
            None,
        )?;
        Ok(())
    })
}

/// How many entries each tag is on.
pub fn entry_counts(conn: &Connection, org_id: i64) -> rusqlite::Result<HashMap<i64, i64>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, COUNT(et.entry_id)
           FROM tags t JOIN entry_tags et ON et.tag_id = t.id
          WHERE t.org_id = ?1 GROUP BY t.id",
    )?;
    stmt.query_map([org_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

// ---------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------

/// The routes of the tag pages.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/settings/tags", on_get(list_page).post(create))
        .route("/settings/tags/{id}", post(rename_tag))
        .route("/settings/tags/{id}/delete", post(delete_tag))
}

/// One line of the list.
pub struct TagRow {
    pub tag: Tag,
    pub entries: i64,
}

#[derive(Template)]
#[template(path = "tags.html")]
struct ListPage {
    ctx: PageCtx,
    rows: Vec<TagRow>,
    /// Not a viewer (who only reads).
    can_edit: bool,
    /// What is wrong with the last change; shown above the list.
    error: String,
    /// What was typed in the add field.
    add_value: String,
    /// The tag whose rename was refused (0: none) and what was typed.
    edit_id: i64,
    edit_value: String,
}

fn form_value(body: &[u8], key: &str) -> Option<String> {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
}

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
    extra: Extra,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<ListPage>)> {
    let rows = core
        .with_conn(move |c| {
            let counts = entry_counts(c, org_id)?;
            Ok(list(c, org_id)?
                .into_iter()
                .map(|t| TagRow {
                    entries: counts.get(&t.id).copied().unwrap_or(0),
                    tag: t,
                })
                .collect())
        })
        .await?;
    let (ctx, jar) = PageCtx::build(
        core,
        Some(user),
        jar,
        i18n::t("tags.title"),
        "settings",
        "tags",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(ListPage {
            ctx,
            rows,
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
) -> ApiResult<(SignedCookieJar, HtmlTemplate<ListPage>)> {
    render_list(&core, &user, scope.id(), &jar, Extra::default()).await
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
                i18n::tf("tags.added", &[("name", name.trim())]),
            );
            Ok((jar, Redirect::to("/settings/tags")).into_response())
        }
        Err(e) => match name_error_text(&e) {
            Some(text) => {
                let extra = Extra {
                    error: text.to_string(),
                    add_value: name,
                    ..Extra::default()
                };
                let page = render_list(&core, &user, org_id, &jar, extra).await?;
                Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
            }
            None => Err(fatal(e)),
        },
    }
}

async fn load(core: &Core, org_id: i64, id: i64) -> ApiResult<Tag> {
    core.with_conn(move |c| get(c, org_id, id))
        .await?
        .ok_or(ApiError::NotFound)
}

async fn rename_tag(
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
                i18n::tf("tags.saved", &[("name", name.trim())]),
            );
            Ok((jar, Redirect::to("/settings/tags")).into_response())
        }
        Err(e) => match name_error_text(&e) {
            Some(text) => {
                let extra = Extra {
                    error: text.to_string(),
                    edit_id: before.id,
                    edit_value: name,
                    ..Extra::default()
                };
                let page = render_list(&core, &user, org_id, &jar, extra).await?;
                Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
            }
            None => Err(fatal(e)),
        },
    }
}

async fn delete_tag(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    crate::access::require_write(&user)?;
    let org_id = scope.id();
    let tag = load(&core, org_id, id).await?;
    let (now, actor) = (puffin.clock.now(), Actor::User(user.id));
    core.with_conn(move |c| Ok(delete(c, now, actor, org_id, id)))
        .await?
        .map_err(fatal)?;
    let jar = flash(
        jar,
        "success",
        i18n::tf("tags.deleted", &[("name", &tag.name)]),
    );
    Ok((jar, Redirect::to("/settings/tags")).into_response())
}
