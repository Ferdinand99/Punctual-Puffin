//! The inputs for programs: webhook keys ([`keys`]) and Home Assistant's
//! zone events ([`ha`]). This module also has the Keys settings page
//! (`/settings/keys`), where a person makes and revokes their own keys.

pub mod ha;
pub mod keys;
pub mod recipe;
pub mod workout;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get as on_get, post};
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::Timestamp;
use vole_kit::auth::CurrentUser;
use vole_kit::http::{ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::{PageCtx, SettingsTab, TabAccess, flash};
use vole_kit::state::Core;

use crate::Puffin;
use crate::audit::Actor;
use crate::{org, period};
use keys::{HookKey, HookKind, LABEL_MAX_CHARS, NewKey};

/// The Settings tab for webhook keys: everyone keeps their own.
pub const TAB: SettingsTab = SettingsTab {
    id: "keys",
    href: "/settings/keys",
    label: "keys.title",
    icon: "key",
    access: TabAccess::Everyone,
};

/// The routes of the Keys page.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/settings/keys", on_get(page).post(create_key))
        .route("/settings/keys/{id}/revoke", post(revoke_key))
}

/// One key in the list.
pub struct KeyRow {
    pub key: HookKey,
    pub kind_label: String,
    pub created: String,
    pub last_used: String,
}

/// How long a key just made waits to be shown before it is dropped.
const FRESH_FOR: Duration = Duration::from_secs(10 * 60);

/// Keys just made, per person, waiting for the Keys page to show them once.
///
/// "Make a key" answers with a redirect (so a reload never makes a second
/// key), and the key must not travel in the redirect or a cookie: it waits
/// here, in memory, until the person's next look at the Keys page takes it.
/// A restart drops it; the person then makes another key.
#[derive(Clone, Default)]
pub struct FreshKeys(Arc<Mutex<HashMap<i64, (Fresh, Instant)>>>);

impl FreshKeys {
    fn put(&self, user_id: i64, fresh: Fresh) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, (_, at)| at.elapsed() < FRESH_FOR);
        map.insert(user_id, (fresh, Instant::now()));
    }

    /// The key waiting for `user_id`, taken out: it is shown only once.
    fn take(&self, user_id: i64) -> Option<Fresh> {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&user_id)
            .filter(|(_, at)| at.elapsed() < FRESH_FOR)
            .map(|(fresh, _)| fresh)
    }

    /// Drops the key waiting for `user_id`, if any (their data was deleted).
    pub fn forget(&self, user_id: i64) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&user_id);
    }
}

/// A key just made, shown once.
#[derive(Clone)]
pub struct Fresh {
    pub key: String,
    /// The `secrets.yaml` line for the key, named for its kind and person.
    pub secret_line: String,
}

#[derive(Template)]
#[template(path = "keys.html")]
struct KeysPage {
    ctx: PageCtx,
    rows: Vec<KeyRow>,
    fresh: Option<Fresh>,
    label_value: String,
    kind: String,
    error: String,
    can_edit: bool,
}

fn kind_label(kind: HookKind) -> String {
    match kind {
        HookKind::Zone => i18n::t("keys.kind_zone"),
        HookKind::Workout => i18n::t("keys.kind_workout"),
    }
    .to_string()
}

fn form_value(body: &[u8], key: &str) -> Option<String> {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
}

async fn render(
    core: &Core,
    user: &CurrentUser,
    jar: &SignedCookieJar,
    fresh: Option<Fresh>,
    label: String,
    kind: String,
    error: String,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<KeysPage>)> {
    let uid = user.id;
    let (keys, tz) = core
        .with_conn(move |c| Ok((keys::list(c, uid)?, org::timezone(c)?)))
        .await?;
    let tz = period::tz_from_name(&tz);
    let when = |t: Timestamp| {
        format!(
            "{} {}",
            period::fmt_date_nb(period::local_date(t, &tz)),
            period::fmt_hm(t, &tz)
        )
    };
    let rows = keys
        .into_iter()
        .map(|k| KeyRow {
            kind_label: kind_label(k.kind),
            created: when(k.created_at),
            last_used: k
                .last_used_at
                .map(when)
                .unwrap_or_else(|| i18n::t("common.never").to_string()),
            key: k,
        })
        .collect();
    let (ctx, jar) = PageCtx::build(
        core,
        Some(user),
        jar,
        i18n::t("keys.title"),
        "settings",
        "keys",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(KeysPage {
            ctx,
            rows,
            fresh,
            label_value: label,
            kind,
            error,
            can_edit: user.can_edit(),
        }),
    ))
}

async fn page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
) -> ApiResult<impl IntoResponse> {
    let fresh = puffin.fresh_keys.take(user.id);
    render(
        &core,
        &user,
        &jar,
        fresh,
        String::new(),
        "zone".into(),
        String::new(),
    )
    .await
}

async fn create_key(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    crate::access::require_write(&user)?;
    let label = form_value(&body, "label")
        .unwrap_or_default()
        .trim()
        .to_string();
    let kind_raw = form_value(&body, "kind").unwrap_or_default();
    let Some(kind) = HookKind::parse(kind_raw.trim()) else {
        let page = render(
            &core,
            &user,
            &jar,
            None,
            label,
            "zone".into(),
            i18n::t("keys.err_kind").to_string(),
        )
        .await?;
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response());
    };
    if label.chars().count() > LABEL_MAX_CHARS {
        let page = render(
            &core,
            &user,
            &jar,
            None,
            label,
            kind.as_str().into(),
            i18n::t("keys.err_label_long").to_string(),
        )
        .await?;
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response());
    }
    let (now, uid) = (puffin.clock.now(), user.id);
    let stored = label.clone();
    let NewKey { key, .. } = core
        .with_conn(move |c| keys::create(c, now, Actor::User(uid), uid, kind, &stored))
        .await?;
    let secret_line = match kind {
        HookKind::Zone => {
            let slug = crate::zones::ha::person_slug(&user.username, user.id);
            crate::zones::ha::secret_line(&slug, &key)
        }
        HookKind::Workout => {
            let slug = crate::zones::ha::person_slug(&user.username, user.id);
            crate::workouts::ha::secret_line(&slug, &key)
        }
    };
    // Post, redirect, get: the key waits in memory for the next look at the
    // page (never in the redirect, a cookie or the database), so a reload
    // shows the list and makes no second key.
    puffin.fresh_keys.put(uid, Fresh { key, secret_line });
    Ok(Redirect::to("/settings/keys#new-key").into_response())
}

async fn revoke_key(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    // Anyone may revoke their own key, a viewer too: revoking only takes
    // access away (a person made a viewer keeps the keys they made before).
    let (now, uid) = (puffin.clock.now(), user.id);
    let done = core
        .with_conn(move |c| keys::revoke(c, now, Actor::User(uid), uid, id))
        .await?;
    if !done {
        return Err(vole_kit::http::ApiError::NotFound);
    }
    let jar = flash(jar, "success", i18n::t("keys.revoked_done"));
    Ok((jar, Redirect::to("/settings/keys")).into_response())
}
