//! The app as a whole: health, sign-in redirect, the first page, the
//! translations and the process configuration.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{App, Web};
use jiff::{SignedDuration, Timestamp};
use punctual_puffin::clock::ManualClock;
use punctual_puffin::config::Config;
use punctual_puffin::zones::ticker;
use vole_kit::i18n::{Lang, catalog};

#[tokio::test]
async fn healthz_answers_ok() {
    let app = App::new().await;
    let res = app
        .send(Request::get("/healthz").body(Body::empty()).unwrap())
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
}

/// GETs `path` as a program would.
async fn get(app: &App, path: &str) -> common::Res {
    app.send(Request::get(path).body(Body::empty()).unwrap())
        .await
}

/// Waits (up to 5 s) until `/healthz/ticker` answers `status`.
async fn ticker_health_becomes(app: &App, status: StatusCode) -> common::Res {
    for _ in 0..100 {
        let res = get(app, "/healthz/ticker").await;
        if res.status == status {
            return res;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("/healthz/ticker never answered {status}");
}

/// Without a ticker in the process (as in tests) the ticker check is ok.
#[tokio::test]
async fn ticker_health_is_ok_without_a_ticker() {
    let app = App::new().await;
    let res = get(&app, "/healthz/ticker").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert_eq!(res.body, "ok");
}

/// `/healthz/ticker` follows the zone ticker: ok while its full ticks keep
/// coming (by the app clock), 503 with a short reason once the last one is
/// more than five minutes old, ok again when a ticker runs. `/healthz`
/// stays liveness only and answers 200 all along, so a reverse proxy keeps
/// routing to the app while the ticker is down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ticker_health_reports_a_stalled_zone_ticker() {
    let clock = Arc::new(ManualClock::new(
        "2026-12-10T12:00:00Z".parse::<Timestamp>().unwrap(),
    ));
    let app = App::with_clock(clock.clone()).await;
    let handle = ticker::spawn_every(app.puffin.clone(), Duration::from_millis(50));
    let res = ticker_health_becomes(&app, StatusCode::OK).await;
    assert_eq!(res.body, "ok");

    // The ticker dies; within five minutes of its last tick all is still well.
    handle.abort();
    let _ = handle.await;
    clock.advance(SignedDuration::from_mins(5));
    let res = get(&app, "/healthz/ticker").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);

    clock.advance(SignedDuration::from_secs(1));
    let res = get(&app, "/healthz/ticker").await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE, "{}", res.body);
    assert!(
        res.body.starts_with("zone ticker stalled: last full tick "),
        "{}",
        res.body
    );

    // The liveness probe does not follow the ticker.
    let res = get(&app, "/healthz").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert_eq!(res.body, "ok");

    let handle = ticker::spawn_every(app.puffin.clone(), Duration::from_millis(50));
    ticker_health_becomes(&app, StatusCode::OK).await;
    handle.abort();
}

#[tokio::test]
async fn signed_out_root_goes_to_login() {
    let app = App::new().await;
    let res = app
        .send(Request::get("/").body(Body::empty()).unwrap())
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // With no users yet the kit sends people to the first-run setup instead.
    let location = res.header("location");
    assert!(
        location.starts_with("/login") || location.starts_with("/setup"),
        "{location}"
    );

    app.exec(
        "INSERT INTO users (username, password_hash, role) VALUES ('alice', 'x', 'admin')".into(),
    )
    .await;
    let res = app
        .send(Request::get("/").body(Body::empty()).unwrap())
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(res.header("location").starts_with("/login"));
}

#[tokio::test]
async fn signed_in_sees_today() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "admin").await;
    let res = alice.get("/").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    // The title in the page's language: English unless the site says otherwise.
    assert!(res.body.contains("Today"), "{}", res.body);
}

#[test]
fn nb_catalog_is_complete() {
    punctual_puffin::install();
    let coverage = catalog::coverage(Lang::NB);
    assert!(coverage.is_complete(), "{coverage:?}");
}

#[test]
fn config_defaults() {
    let c = Config::try_parse_from_ignoring_env(["punctual-puffin"]).unwrap();
    assert_eq!(c.port, 3020);
    assert_eq!(c.data_dir, std::path::PathBuf::from("./data"));
    assert_eq!(c.public_url, None);
}
