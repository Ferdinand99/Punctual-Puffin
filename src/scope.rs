//! The organisation a request works in.
//!
//! Every person belongs to one organisation (`members.org_id`), their home
//! organisation. An instance administrator (the kit's `admin` role) may
//! choose another organisation with the picker (`POST /org/switch`); the
//! choice is kept in a signed cookie that is bound to that user. A request
//! then works in the chosen organisation ([`OrgScope::foreign`]), and the
//! administrator sees and changes the people there as an administrator of it.
//!
//! The cookie is never trusted beyond what it says: a missing, changed or
//! unsigned cookie, one that belongs to somebody else, one for an
//! organisation that is gone, and one for a user who is no longer an
//! instance administrator all mean the home organisation, without an error.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{FromRequestParts, State};
use axum::http::header;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get as on_get, post};
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use rusqlite::Connection;
use serde_json::json;
use vole_kit::auth::CurrentUser;
use vole_kit::auth::session::{base_url_is_https, removal_cookie};
use vole_kit::http::{ApiError, ApiResult};
use vole_kit::state::Core;

use crate::org::{self, Org};

/// Signed cookie with the organisation an instance administrator chose:
/// "<user_id>:<org_id>". Path=/, HttpOnly, SameSite=Lax, Secure when the
/// public URL is https, no Max-Age (lasts the browser session).
pub const ORG_COOKIE: &str = "pf_org";

/// The organisation one request works in, and the viewer's standing in it.
#[derive(Debug, Clone)]
pub struct OrgScope {
    /// The organisation this request works in.
    pub org: Org,
    /// The viewer's own organisation (`members.org_id`).
    pub home_org_id: i64,
    /// An instance administrator in an organisation that is not their own.
    pub foreign: bool,
    /// An administrator of [`Self::org`]: the instance administrator in an
    /// organisation not their own, or an administrator of their own.
    pub org_admin: bool,
}

impl OrgScope {
    /// The id of the organisation the request works in.
    pub fn id(&self) -> i64 {
        self.org.id
    }

    /// [`ApiError::Forbidden`] unless the viewer administers the
    /// organisation the request works in.
    pub fn require_org_admin(&self) -> Result<(), ApiError> {
        if self.org_admin {
            Ok(())
        } else {
            Err(ApiError::Forbidden)
        }
    }
}

/// The scope of `viewer`: the organisation `chosen` when the viewer is an
/// instance administrator and it is another one that exists, else their
/// own.
pub fn resolve(
    conn: &Connection,
    viewer: &CurrentUser,
    chosen: Option<i64>,
) -> rusqlite::Result<OrgScope> {
    let member = org::ensure_member(conn, viewer.id)?;
    let home_org_id = member.org_id;
    if viewer.is_admin()
        && let Some(id) = chosen.filter(|id| *id != home_org_id)
        && let Some(org) = org::get(conn, id)?
    {
        return Ok(OrgScope {
            org,
            home_org_id,
            foreign: true,
            org_admin: true,
        });
    }
    // The administrator role counts as it is on this request (a read-only
    // token caps it), the organisation flag only for those without the role.
    let org_admin = viewer.is_admin() || (member.is_admin && !viewer.account_role.is_admin());
    Ok(OrgScope {
        org: org::org(conn, home_org_id)?,
        home_org_id,
        foreign: false,
        org_admin,
    })
}

/// The organisation id in the viewer's choice cookie, if there is one that
/// was signed for this viewer.
pub fn chosen(jar: &SignedCookieJar, viewer: &CurrentUser) -> Option<i64> {
    let cookie = jar.get(ORG_COOKIE)?;
    let (user, org) = cookie.value().split_once(':')?;
    if user.parse::<i64>().ok()? != viewer.id {
        return None;
    }
    org.parse().ok()
}

/// The cookie that keeps `viewer_id`'s choice of organisation `org_id`. Like
/// the kit's other cookies it is `Secure` when the public URL is https.
pub fn choice_cookie(viewer_id: i64, org_id: i64) -> Cookie<'static> {
    let mut cookie = Cookie::new(ORG_COOKIE, format!("{viewer_id}:{org_id}"));
    cookie.set_path("/");
    cookie.set_http_only(true);
    cookie.set_same_site(SameSite::Lax);
    cookie.set_secure(base_url_is_https());
    cookie
}

impl FromRequestParts<Core> for OrgScope {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, core: &Core) -> Result<Self, ApiError> {
        let viewer = CurrentUser::from_request_parts(parts, core).await?;
        let jar = match SignedCookieJar::from_request_parts(parts, core).await {
            Ok(jar) => jar,
            Err(never) => match never {},
        };
        let choice = chosen(&jar, &viewer);
        core.with_conn(move |c| resolve(c, &viewer, choice)).await
    }
}

// ---------------------------------------------------------------------------
// The picker's routes
// ---------------------------------------------------------------------------

/// The routes of the organisation picker.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/org/current", on_get(current))
        .route("/org/switch", post(switch))
}

/// `GET /org/current`: the organisation of this request and, for an instance
/// administrator when there are at least two, the organisations to choose
/// from (`{"name", "foreign", "choices": [{"id", "name", "selected"}]}`).
async fn current(
    State(core): State<Core>,
    user: CurrentUser,
    scope: OrgScope,
) -> ApiResult<Response> {
    let viewer_is_admin = user.is_admin();
    let selected = scope.id();
    let all = if viewer_is_admin {
        core.with_conn(|c| org::all(c)).await?
    } else {
        Vec::new()
    };
    let choices: Vec<_> = if all.len() >= 2 {
        all.iter()
            .map(|o| json!({"id": o.id, "name": o.name, "selected": o.id == selected}))
            .collect()
    } else {
        Vec::new()
    };
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "name": scope.org.name,
            "foreign": scope.foreign,
            "choices": choices,
        })),
    )
        .into_response())
}

/// `POST /org/switch` with `org=<id>`: an instance administrator chooses the
/// organisation the pages work in. The home organisation clears the choice.
/// Anyone else is refused, an organisation that does not exist is "not
/// found".
async fn switch(
    State(core): State<Core>,
    user: CurrentUser,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    user.require_admin()?;
    let id: i64 = url::form_urlencoded::parse(&body)
        .filter(|(k, _)| k == "org")
        .map(|(_, v)| v.into_owned())
        .last()
        .and_then(|v| v.trim().parse().ok())
        .ok_or(ApiError::NotFound)?;
    let uid = user.id;
    let (home, exists) = core
        .with_conn(move |c| Ok((org::member_org(c, uid)?, org::get(c, id)?.is_some())))
        .await?;
    if !exists {
        return Err(ApiError::NotFound);
    }
    // Whether the cookie is `Secure` follows the public URL, read here the
    // way the kit reads it.
    if vole_kit::auth::session::base_url_stale() {
        core.base_url().await;
    }
    let jar = if id == home {
        jar.remove(removal_cookie(ORG_COOKIE))
    } else {
        jar.add(choice_cookie(uid, id))
    };
    Ok((jar, Redirect::to("/")).into_response())
}
