//! The app as a whole: health, sign-in redirect, the first page, the
//! translations and the process configuration.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use clap::Parser as _;
use common::{App, Web};
use punctual_puffin::config::Config;
use vole_kit::i18n::{Lang, catalog};

#[tokio::test]
async fn healthz_answers_ok() {
    let app = App::new().await;
    let res = app
        .send(Request::get("/healthz").body(Body::empty()).unwrap())
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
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
    let c = Config::try_parse_from(["punctual-puffin"]).unwrap();
    assert_eq!(c.port, 3020);
    assert_eq!(c.data_dir, std::path::PathBuf::from("./data"));
    assert_eq!(c.public_url, None);
}
