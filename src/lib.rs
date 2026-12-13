//! Punctual Puffin: a self-hosted time tracker with location-based entries.
//!
//! Sign-in, setup, users, Security and General come from vole-kit. This crate
//! is the skeleton: the product configuration, the database with its own
//! migration set, the process configuration, the clock and the router, which
//! mounts the kit's routers (see [`router`]).

#![forbid(unsafe_code)]

pub mod absences;
pub mod access;
pub mod admin;
pub mod audit;
pub mod calendar;
pub mod clients;
pub mod clock;
pub mod config;
pub mod db;
pub mod entries;
pub mod hooks;
pub mod import;
pub mod me;
pub mod names;
pub mod org;
pub mod org_split;
pub mod period;
pub mod privacy;
pub mod product;
pub mod projects;
pub mod reports;
pub mod review;
pub mod scope;
pub mod server;
pub mod shell;
pub mod summary;
pub mod tags;
pub mod timesheet;
pub mod workouts;
pub mod zones;

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use axum::middleware::{from_fn, from_fn_with_state, map_response};
use axum::response::{IntoResponse as _, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use vole_kit::auth::{CurrentUser, guard, pages as kit_pages};
use vole_kit::db::settings;
use vole_kit::http::headers;
use vole_kit::http::ratelimit::TokenBuckets;
use vole_kit::state::Core;

use crate::clock::{Clock, SystemClock};

pub use product::{VERSION, install};

/// Why Puffin could not start.
pub type StartError = Box<dyn std::error::Error + Send + Sync>;

/// A running Puffin: the kit's state and what the zone and workout inputs
/// share.
#[derive(Clone)]
pub struct Puffin {
    pub core: Core,
    /// Where "now" comes from (the system clock, or a manual one in tests).
    pub clock: Arc<dyn Clock>,
    /// Webhook requests per key.
    pub hook_budgets: Arc<TokenBuckets<i64>>,
    /// Webhook requests with an unknown key, per client address.
    pub hook_fail_budgets: Arc<TokenBuckets<IpAddr>>,
    /// Wakes the zone ticker when an event arrives.
    pub zone_wake: Arc<tokio::sync::Notify>,
    /// When the zone ticker last finished a full tick (read by `/healthz/ticker`).
    pub last_tick: zones::ticker::LastTick,
    /// Webhook keys just made, per person, waiting to be shown once on the
    /// Keys page after the redirect (never in a cookie or the database).
    pub fresh_keys: hooks::FreshKeys,
    /// solidtime exports uploaded and waiting for their import (memory only).
    pub imports: import::Pending,
    /// The data directory (the database, and the copies taken before an
    /// upgrade in `backups`).
    pub data_dir: PathBuf,
}

/// Installs the configuration, opens and migrates the database in
/// `data_dir` and returns the state. `public_url` (`PUFFIN_PUBLIC_URL`), when
/// given, is stored in the `base_url` setting, which the kit's same-origin
/// checks and the Home Assistant recipes read; without one the setting keeps
/// what the General page saved.
pub async fn start(data_dir: &Path, public_url: Option<&str>) -> Result<Puffin, StartError> {
    start_with_clock(data_dir, public_url, Arc::new(SystemClock)).await
}

/// [`start`] with another clock (tests drive a [`clock::ManualClock`]).
pub async fn start_with_clock(
    data_dir: &Path,
    public_url: Option<&str>,
    clock: Arc<dyn Clock>,
) -> Result<Puffin, StartError> {
    install();
    std::fs::create_dir_all(data_dir).map_err(|e| {
        format!(
            "can't create the data directory {}: {e}",
            data_dir.display()
        )
    })?;
    let pool = vole_kit::db::build_pool(&data_dir.join(product::DB_FILE));
    let report = vole_kit::db::migrate(&pool, &data_dir.join("backups")).await?;
    if !report.applied.is_empty() {
        tracing::info!(applied = ?report.applied, "database migrated");
    }
    let http = reqwest::Client::builder()
        .user_agent(product::USER_AGENT)
        .build()?;
    let core = Core::new(
        pool,
        vole_kit::auth::load_or_create_key(data_dir),
        http,
        &product::KIT,
    );
    if let Some(url) = public_url.map(str::to_string) {
        core.with_conn(move |c| settings::set(c, settings::BASE_URL, &url))
            .await?;
    }
    Ok(Puffin {
        core,
        clock,
        hook_budgets: Arc::new(TokenBuckets::new()),
        hook_fail_budgets: Arc::new(TokenBuckets::new()),
        zone_wake: Arc::new(tokio::sync::Notify::new()),
        last_tick: zones::ticker::LastTick::default(),
        fresh_keys: hooks::FreshKeys::default(),
        imports: import::Pending::default(),
        data_dir: data_dir.to_path_buf(),
    })
}

/// The whole app: Puffin's pages, the kit's pages, static files and the
/// health probe, behind the kit's middleware.
pub fn router(puffin: Puffin) -> Router {
    let core = puffin.core.clone();
    // Pages that need a signed-in user: Puffin's own, then the kit's
    // (settings, users, security). Sign-in guards them all.
    let protected = Router::new()
        .route("/settings", get(settings_home))
        .merge(entries::pages::router())
        .merge(absences::router())
        .merge(calendar::router())
        .merge(me::router())
        .merge(projects::router())
        .merge(clients::router())
        .merge(tags::router())
        .merge(review::router())
        .merge(timesheet::pages::router())
        .merge(reports::router())
        .merge(admin::router())
        .merge(org_split::router())
        .merge(privacy::router())
        .merge(scope::router())
        .merge(zones::pages::router())
        .merge(hooks::router())
        .merge(workouts::pages::router())
        .merge(import::pages::router())
        .merge(kit_pages::router())
        // Inside the sign-in check, so the notice can see who is signed in.
        .route_layer(from_fn_with_state(core.clone(), scope::banner))
        .route_layer(from_fn_with_state(core.clone(), guard::require_auth));
    // Programs, not browsers: the machine headers on every answer.
    let machines = machine(hook_routes());
    // Sign-in, first-run setup, logout, health and static files.
    let public = Router::new()
        .route("/healthz", get(vole_kit::http::healthz))
        .route("/healthz/ticker", get(ticker_health))
        .route("/static/{*path}", get(vole_kit::http::assets::static_asset))
        .merge(shell::routes())
        .merge(machines)
        .merge(kit_pages::public_router());
    protected
        .merge(public)
        .fallback(vole_kit::http::error::not_found)
        .layer(Extension(puffin))
        .layer(from_fn(scope::clear_on_logout))
        .layer(from_fn_with_state(core.clone(), guard::csrf_guard))
        .layer(from_fn_with_state(core.clone(), vole_kit::i18n::layer))
        .layer(from_fn(vole_kit::http::error::negotiate))
        .layer(from_fn(headers::security_headers))
        .with_state(core)
}

/// The endpoints for programs (`/api/hooks/*`). The tasks that add the zone
/// and workout inputs append their `.route(...)` calls here, before [`machine`]
/// wraps the router, so that the machine headers cover them.
fn hook_routes() -> Router<Core> {
    Router::new()
        .route("/api/hooks/ha", post(hooks::ha::receive))
        .route("/api/hooks/workout", post(hooks::workout::receive))
}

/// Puts the machine headers (no CSP a browser would use, no caching) on every
/// route of `routes`. Call it once the routes are all added: a route added
/// after this call does not get them.
fn machine<S>(routes: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    routes.layer(map_response(headers::machine))
}

/// The zone ticker's health, for an uptime monitor: `200 ok` while its full
/// ticks keep coming (or no ticker runs), `503` with a short reason once the
/// last one is more than [`zones::ticker::STALE_AFTER`] old, so zones and
/// forgotten timers no longer close. `/healthz` stays liveness only: a
/// reverse proxy that stops routing on a failing health check keeps serving
/// the app while the ticker is down.
async fn ticker_health(Extension(p): Extension<Puffin>) -> Response {
    match zones::ticker::stalled(&p) {
        None => "ok".into_response(),
        Some(age) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "zone ticker stalled: last full tick {} s ago",
                age.as_secs()
            ),
        )
            .into_response(),
    }
}

/// The Settings nav item: the first tab the user may open (General for
/// admins, the person's own settings for everyone else).
async fn settings_home(user: CurrentUser) -> Redirect {
    Redirect::to(if user.is_admin() {
        "/settings/general"
    } else {
        "/settings/me"
    })
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;
    use vole_kit::http::headers::HeaderPolicy;

    use super::*;

    #[tokio::test]
    async fn machine_headers_cover_the_routes_given_to_it() {
        let routes: Router<()> = Router::new().route("/api/hooks/ping", get(|| async { "ok" }));
        let res = machine(routes)
            .oneshot(Request::get("/api/hooks/ping").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            res.extensions().get::<HeaderPolicy>(),
            Some(&HeaderPolicy::Machine)
        );
    }

    #[tokio::test]
    async fn an_empty_hook_router_still_merges_with_the_rest() {
        let merged: Router<()> = Router::new()
            .route("/healthz", get(|| async { "ok" }))
            .merge(machine(Router::new()))
            .fallback(|| async { "missing" });
        let res = merged
            .oneshot(Request::get("/nothing").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::OK);
    }
}
