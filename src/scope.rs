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
use axum::extract::Request;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get as on_get, post};
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use rusqlite::Connection;
use serde_json::json;
use vole_kit::auth::CurrentUser;
use vole_kit::auth::guard::secure_cookies;
use vole_kit::auth::session::{base_url_is_https, removal_cookie};
use vole_kit::http::{ApiError, ApiResult};
use vole_kit::i18n;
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
    // The person's own organisation. Should its row be gone (the schema
    // keeps it from happening), they work in the first one rather than get
    // "not found" on every page.
    // The organisation flag belongs to the organisation that is gone, so in
    // that case only the instance administrator role counts.
    let (home_org_id, home, flag) = match org::get(conn, member.org_id)? {
        Some(org) => (member.org_id, org, member.is_admin),
        None => {
            tracing::warn!(
                user = viewer.id,
                org = member.org_id,
                "the person's organisation does not exist; using the first one"
            );
            (
                org::DEFAULT_ORG_ID,
                org::org(conn, org::DEFAULT_ORG_ID)?,
                viewer.is_admin(),
            )
        }
    };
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
    // Puffin has no API tokens, so a request is a session and its role is the
    // account's: an administrator of the organisation is the instance
    // administrator role or the organisation flag, which `is_admin` reads.
    Ok(OrgScope {
        org: home,
        home_org_id,
        foreign: false,
        org_admin: flag,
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

/// Signing out ends the choice too: the answer to `POST /logout` also
/// removes the `pf_org` cookie, so signing in again starts at home.
pub async fn clear_on_logout(request: Request, next: Next) -> Response {
    let logout = request.method() == Method::POST && request.uri().path() == "/logout";
    let mut response = next.run(request).await;
    if logout {
        let mut cookie = removal_cookie(ORG_COOKIE);
        cookie.make_removal();
        if let Ok(value) = HeaderValue::from_str(&cookie.to_string()) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

/// The routes of the organisation picker.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/org/current", on_get(current))
        .route("/org/switch", post(switch))
}

/// `GET /org/current`: what the side menu (`static/puffin-shell.js`) needs.
///
/// `{"user_id", "name", "foreign", "org_admin", "home_id", "label", "switch",
/// "choices": [{"id", "name", "selected"}]}`, and for an instance
/// administrator in another organisation also `"banner"` and `"back"`, the
/// texts of the notice at the top of the page and of its way home.
///
/// - `choices` has the organisations to pick from, only for an instance
///   administrator and only when there are at least two.
/// - `org_admin` is whether the viewer administers the organisation they
///   work in: the menu shows "Organisation", "Import" and the "Manage"
///   heading to them and to nobody else.
async fn current(
    State(core): State<Core>,
    user: CurrentUser,
    scope: OrgScope,
) -> ApiResult<Response> {
    let viewer_is_admin = user.is_admin();
    let selected = scope.id();
    let home_id = scope.home_org_id;
    let (all, home) = core
        .with_conn(move |c| {
            let all = if viewer_is_admin {
                org::all(c)?
            } else {
                Vec::new()
            };
            let home = if scope.foreign {
                org::get(c, home_id)?
            } else {
                None
            };
            Ok((all, home))
        })
        .await?;
    let choices: Vec<_> = if all.len() >= 2 {
        all.iter()
            .map(|o| json!({"id": o.id, "name": o.name, "selected": o.id == selected}))
            .collect()
    } else {
        Vec::new()
    };
    let mut answer = json!({
        "user_id": user.id,
        "name": scope.org.name,
        "foreign": scope.foreign,
        "org_admin": scope.org_admin,
        "home_id": home_id,
        "label": i18n::t("org.picker"),
        "switch": i18n::t("org.switch"),
        "choices": choices,
    });
    if scope.foreign {
        answer["banner"] = json!(banner_text(&scope));
        if let Some(home) = home {
            answer["back"] = json!(back_text(&home));
        }
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(answer)).into_response())
}

/// The words of the notice in another organisation (`org.viewing`).
fn banner_text(scope: &OrgScope) -> String {
    i18n::tf(
        "org.viewing",
        &[
            ("name", &scope.org.name),
            ("review", i18n::t("review.title")),
        ],
    )
}

/// The words of the button back home (`org.back`).
fn back_text(home: &Org) -> String {
    i18n::tf("org.back", &[("name", &home.name)])
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// The notice at the top of a page in another organisation, as markup. The
/// same elements `static/puffin-shell.js` would build, so that script leaves
/// it alone when it is there.
fn banner_html(scope: &OrgScope, home: Option<&Org>) -> String {
    let back = home.map_or_else(String::new, |home| {
        format!(
            "<form class=\"pf-org-back\" method=\"post\" action=\"/org/switch\" hx-boost=\"false\">\
             <input type=\"hidden\" name=\"org\" value=\"{}\">\
             <button class=\"btn btn-secondary btn-sm\" type=\"submit\">{}</button></form>",
            scope.home_org_id,
            escape(&back_text(home)),
        )
    });
    format!(
        "<div class=\"callout status-info pf-org-banner\" data-pf-org-banner>\
         <svg class=\"icon\" aria-hidden=\"true\"><use href=\"/static/icons.svg#info\"></use></svg>\
         <div class=\"callout-body\"><p class=\"pf-org-banner-text\">{}</p>{back}</div></div>",
        escape(&banner_text(scope)),
    )
}

/// The biggest page the banner is put into.
const BANNER_PAGE_LIMIT: usize = 8 * 1024 * 1024;

/// Puts the notice of [`banner_html`] at the top of every page of an instance
/// administrator who works in another organisation, so it is there without
/// JavaScript too. A request that does not carry the choice cookie, and an
/// answer that is not a page with a main area, are passed on untouched.
pub async fn banner(State(core): State<Core>, request: Request, next: Next) -> Response {
    let has_choice = request
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .any(|v| v.to_str().is_ok_and(|v| v.contains(ORG_COOKIE)));
    if !has_choice {
        return next.run(request).await;
    }
    let (mut parts, body) = request.into_parts();
    let scope = OrgScope::from_request_parts(&mut parts, &core)
        .await
        .ok()
        .filter(|scope| scope.foreign);
    let response = next.run(Request::from_parts(parts, body)).await;
    let Some(scope) = scope else {
        return response;
    };
    let is_page = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"));
    if !is_page {
        return response;
    }
    let (mut head, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, BANNER_PAGE_LIMIT).await else {
        return (head.status, "page too large").into_response();
    };
    let home_id = scope.home_org_id;
    let home = core
        .with_conn(move |c| org::get(c, home_id))
        .await
        .ok()
        .flatten();
    let placed = std::str::from_utf8(&bytes).ok().and_then(|page| {
        let main = page.find("<main id=\"main\"")?;
        let at = main + page[main..].find('>')? + 1;
        Some(format!(
            "{}{}{}",
            &page[..at],
            banner_html(&scope, home.as_ref()),
            &page[at..]
        ))
    });
    let bytes = placed.map_or(bytes, |page| page.into_bytes().into());
    head.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(head, axum::body::Body::from(bytes))
}

/// `POST /org/switch` with `org=<id>`: an instance administrator chooses the
/// organisation the pages work in. The home organisation clears the choice.
/// Anyone else is refused, an organisation that does not exist is "not
/// found".
async fn switch(
    State(core): State<Core>,
    user: CurrentUser,
    jar: SignedCookieJar,
    headers: HeaderMap,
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
        let mut cookie = choice_cookie(uid, id);
        // As the session cookie: also `Secure` when the request came in over
        // https behind a trusted proxy.
        if secure_cookies(&headers) {
            cookie.set_secure(true);
        }
        jar.add(cookie)
    };
    Ok((jar, Redirect::to("/")).into_response())
}
