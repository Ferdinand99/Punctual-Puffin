//! Organisations: the scope of a request, the instance administrator's
//! switch between organisations, and what a signed cookie can and cannot do.
//!
//! Fixture: alice is an instance administrator in organisation 1, bob an
//! editor and administrator of organisation 2 with an entry there, carol an
//! editor in organisation 1. People, projects and tags are synthetic.

mod common;

use std::sync::Arc;

use axum::http::{StatusCode, header};
use common::{App, Web, add_org, add_user, put_in_org};
use jiff::Timestamp;
use punctual_puffin::clock::ManualClock;
use punctual_puffin::reports::{self, Format};
use rusqlite::Connection;

fn now() -> Timestamp {
    "2026-12-20T12:00:00Z".parse().unwrap()
}

async fn app() -> App {
    App::with_clock(Arc::new(ManualClock::new(now()))).await
}

async fn db<T, F>(app: &App, f: F) -> T
where
    F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    T: Send + 'static,
{
    app.puffin.core.with_conn(f).await.unwrap()
}

async fn uid(app: &App, name: &'static str) -> i64 {
    db(app, move |c| {
        c.query_row("SELECT id FROM users WHERE username = ?1", [name], |r| {
            r.get(0)
        })
    })
    .await
}

/// A time entry made by SQL, for `user` in `org`; its id.
async fn entry_in(app: &App, org: i64, user: i64, day: &str) -> i64 {
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES ({org}, {user}, '{day}T07:00:00Z', '{day}T15:00:00Z', 'manual')"
    ))
    .await;
    app.count("SELECT MAX(id) FROM time_entries").await
}

struct Fx {
    alice: i64,
    bob: i64,
    carol: i64,
    bob_entry: i64,
    alice_entry: i64,
}

/// alice (admin) and carol (editor) in organisation 1; bob (editor, org
/// administrator) in organisation 2. Returns the browsers too.
async fn fixture(app: &App) -> (Fx, Web<'_>, Web<'_>, Web<'_>) {
    let alice = Web::new(app, "alice", "admin").await;
    let bob = Web::new(app, "bob", "editor").await;
    let carol = Web::new(app, "carol", "editor").await;
    let org2 = add_org(app, "Andre").await;
    assert_eq!(org2, 2);
    let (a, b, c) = (
        uid(app, "alice").await,
        uid(app, "bob").await,
        uid(app, "carol").await,
    );
    put_in_org(app, b, 2, true).await;
    let bob_entry = entry_in(app, 2, b, "2026-12-11").await;
    let alice_entry = entry_in(app, 1, a, "2026-12-10").await;
    (
        Fx {
            alice: a,
            bob: b,
            carol: c,
            bob_entry,
            alice_entry,
        },
        alice,
        bob,
        carol,
    )
}

#[tokio::test]
async fn without_a_choice_the_admin_stays_in_the_home_org() {
    let app = app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    let res = alice.get(&format!("/entries/{}", fx.bob_entry)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = alice.get(&format!("/entries?user={}", fx.bob)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = alice.get(&format!("/entries/{}", fx.alice_entry)).await;
    assert_eq!(res.status, StatusCode::OK);
}

#[tokio::test]
async fn the_admin_switches_and_sees_the_other_org() {
    let app = app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    let res = alice.post("/org/switch", &[("org", "2")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/");
    // The default is the first member of the organisation: bob.
    let res = alice.get("/entries?week=2026-W50").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert!(res.body.contains("looking at bob"), "{}", res.body);
    assert!(
        res.body.contains(&format!("/entries/{}\"", fx.bob_entry)),
        "{}",
        res.body
    );
    let res = alice.get(&format!("/entries/{}", fx.bob_entry)).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    // The admin's own person is not in this organisation.
    let res = alice.get(&format!("/entries?user={}", fx.alice)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = alice.get(&format!("/entries/{}", fx.alice_entry)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    // Carol is in organisation 1.
    let res = alice.get(&format!("/entries?user={}", fx.carol)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    // The other time pages work in the other organisation too.
    for path in [
        "/".to_string(),
        "/absences".to_string(),
        "/calendar".to_string(),
        "/review".to_string(),
        "/timesheet".to_string(),
        "/reports".to_string(),
        format!("/entries/new?user={}", fx.bob),
    ] {
        let res = alice.get(&path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}: {}", res.body);
    }
}

#[tokio::test]
async fn the_reports_of_the_admin_in_the_other_org_name_its_people() {
    let app = app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    alice.post("/org/switch", &[("org", "2")]).await;
    let q = "from=2026-12-07&to=2026-12-13&group=project";
    // The viewer is not a member of the organisation: the default is everyone.
    let res = alice.get(&format!("/reports?{q}")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    let res = alice.get(&format!("/reports.csv?{q}&user=all")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    let res = alice.get(&format!("/reports.csv?{q}")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    let res = alice
        .get(&format!("/reports.csv?{q}&user={}", fx.bob))
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    // Never a person of the organisation she came from.
    let res = alice
        .get(&format!("/reports.csv?{q}&user={}", fx.carol))
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{}", res.body);
    let res = alice
        .get(&format!("/reports.csv?{q}&user={}", fx.alice))
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{}", res.body);
    // The exports are filed under the organisation they are about.
    assert_eq!(
        app.count("SELECT COUNT(*) FROM exports WHERE org_id <> 2")
            .await,
        0
    );
    assert!(app.count("SELECT COUNT(*) FROM exports").await >= 1);
}

#[tokio::test]
async fn an_admins_change_in_the_other_org_asks_the_person_to_approve() {
    let app = app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    alice.post("/org/switch", &[("org", "2")]).await;
    let res = alice
        .post(
            &format!("/entries/{}", fx.bob_entry),
            &[
                ("date", "2026-12-11"),
                ("start", "09:00"),
                ("end", "16:00"),
                ("description", "changed"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let id = fx.bob_entry;
    let marked = db(&app, move |c| {
        c.query_row(
            "SELECT COUNT(*) FROM time_entries WHERE id = ?1
                AND review_reason = 'edited_by_other' AND status = 'needs_review'",
            [id],
            |r| r.get::<_, i64>(0),
        )
    })
    .await;
    assert_eq!(marked, 1);
    let (a, id) = (fx.alice, fx.bob_entry);
    // The edit and the mark for review: two rows, in organisation 2.
    let own_org = db(&app, move |c| {
        c.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'entry' AND subject_id = ?1
                AND actor_user_id = ?2 AND org_id = 2",
            [id, a],
            |r| r.get::<_, i64>(0),
        )
    })
    .await;
    assert_eq!(own_org, 2);
    let elsewhere = db(&app, move |c| {
        c.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'entry' AND subject_id = ?1
                AND org_id <> 2",
            [id],
            |r| r.get::<_, i64>(0),
        )
    })
    .await;
    assert_eq!(elsewhere, 0);
    // The entry stays in organisation 2 and is still bob's.
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE org_id = 2 AND user_id = (SELECT id FROM users WHERE username = 'bob')")
            .await,
        1
    );
}

#[tokio::test]
async fn switching_back_home_clears_the_choice() {
    let app = app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    alice.post("/org/switch", &[("org", "2")]).await;
    assert!(alice.cookies.contains_key("pf_org"));
    let res = alice.post("/org/switch", &[("org", "1")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    assert!(!alice.cookies.contains_key("pf_org"));
    let res = alice.get(&format!("/entries/{}", fx.bob_entry)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn only_an_instance_admin_may_switch() {
    let app = app().await;
    let (_fx, mut alice, mut bob, mut carol) = fixture(&app).await;
    for who in [&mut bob, &mut carol] {
        for org in ["1", "2"] {
            let res = who.post("/org/switch", &[("org", org)]).await;
            assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
            assert!(!who.cookies.contains_key("pf_org"));
        }
    }
    let res = alice.post("/org/switch", &[("org", "99")]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert!(!alice.cookies.contains_key("pf_org"));
    // A viewer is no administrator either.
    let mut viewer = Web::new(&app, "viewer", "viewer").await;
    let res = viewer.post("/org/switch", &[("org", "2")]).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_switch_needs_a_same_site_post() {
    let app = app().await;
    let (_fx, mut alice, _bob, _carol) = fixture(&app).await;
    // A GET is not a switch, and a post from another site is refused.
    let res = alice.get("/org/switch").await;
    assert_ne!(res.status, StatusCode::SEE_OTHER);
    assert!(!alice.cookies.contains_key("pf_org"));
    let req = axum::http::Request::post("/org/switch")
        .header(header::ORIGIN, "http://elsewhere.test")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, alice.cookie_header())
        .body(axum::body::Body::from("org=2"))
        .unwrap();
    let res = app.send(req).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
}

#[tokio::test]
async fn the_choice_cookie_is_signed_http_only_and_lasts_the_session() {
    let app = app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    let res = alice.post("/org/switch", &[("org", "2")]).await;
    let set = res
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .find(|v| v.starts_with("pf_org="))
        .expect("the choice is a cookie");
    assert!(set.contains("HttpOnly"), "{set}");
    assert!(set.contains("SameSite=Lax"), "{set}");
    assert!(set.contains("Path=/"), "{set}");
    assert!(
        !set.contains("Max-Age") && !set.contains("Expires"),
        "{set}"
    );
    // Not secure on a plain-http public URL.
    assert!(!set.contains("Secure"), "{set}");
    // The value is signed: the MAC comes before "<user>:2".
    let value = set
        .split(';')
        .next()
        .unwrap()
        .trim_start_matches("pf_org=")
        .replace("%3A", ":");
    let plain = format!("{}:2", fx.alice);
    assert!(value.ends_with(&plain), "{value}");
    // At least the MAC (some 44 characters, here percent-encoded) in front.
    assert!(value.len() >= 44 + plain.len(), "{value}");
}

#[tokio::test]
async fn a_stale_or_foreign_choice_falls_back_to_the_home_org() {
    // (a) the chosen organisation is gone
    let app = app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    alice.post("/org/switch", &[("org", "2")]).await;
    app.exec(
        "PRAGMA foreign_keys = OFF;
         DELETE FROM time_entries WHERE org_id = 2;
         DELETE FROM members WHERE org_id = 2;
         DELETE FROM organisations WHERE id = 2;
         PRAGMA foreign_keys = ON;"
            .into(),
    )
    .await;
    let res = alice.get("/entries?week=2026-W50").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert!(!res.body.contains("looking at"), "{}", res.body);
    let res = alice.get(&format!("/entries/{}", fx.alice_entry)).await;
    assert_eq!(res.status, StatusCode::OK);

    // (b) the person lost the administrator role
    let app = self::app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    alice.post("/org/switch", &[("org", "2")]).await;
    app.exec("UPDATE users SET role = 'editor' WHERE username = 'alice'".into())
        .await;
    let res = alice.get(&format!("/entries/{}", fx.bob_entry)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = alice.get("/entries").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert!(!res.body.contains("looking at"), "{}", res.body);

    // (c) the cookie belongs to somebody else in the same browser
    let app = self::app().await;
    let (fx, mut alice, _bob, mut carol) = fixture(&app).await;
    add_user(&app, "dave", "admin").await;
    alice.post("/org/switch", &[("org", "2")]).await;
    let cookie = alice.cookies["pf_org"].clone();
    // Carol is an editor: the cookie changes nothing for her.
    carol.cookies.insert("pf_org".into(), cookie.clone());
    let res = carol.get(&format!("/entries/{}", fx.bob_entry)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    // An administrator who signs in with alice's cookie is not sent to
    // organisation 2 either.
    let mut dave = Web::anonymous(&app);
    dave.post(
        "/login",
        &[("username", "dave"), ("password", common::PASSWORD)],
    )
    .await;
    dave.cookies.insert("pf_org".into(), cookie);
    let res = dave.get(&format!("/entries/{}", fx.bob_entry)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = dave.get("/entries").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert!(!res.body.contains("looking at"), "{}", res.body);

    // (d) a cookie that was not signed by the app, or was changed
    let app = self::app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    alice
        .cookies
        .insert("pf_org".into(), format!("{}:2", fx.alice));
    let res = alice.get(&format!("/entries/{}", fx.bob_entry)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    alice.post("/org/switch", &[("org", "2")]).await;
    let signed = alice.cookies["pf_org"].clone();
    let mut changed = signed.clone();
    changed.replace_range(0..1, if signed.starts_with('A') { "B" } else { "A" });
    alice.cookies.insert("pf_org".into(), changed);
    let res = alice.get(&format!("/entries/{}", fx.bob_entry)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn org_current_lists_choices_only_for_an_admin_with_several_orgs() {
    let app = app().await;
    let (_fx, mut alice, mut bob, mut carol) = fixture(&app).await;
    let res = alice.get("/org/current").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert_eq!(res.header("cache-control"), "no-store");
    let json = res.json();
    assert_eq!(json["foreign"], false);
    assert_eq!(json["name"], "Punctual Puffin");
    let choices = json["choices"].as_array().unwrap();
    assert_eq!(choices.len(), 2);
    assert_eq!(choices[0]["id"], 1);
    assert_eq!(choices[0]["selected"], true);
    assert_eq!(choices[1]["id"], 2);
    assert_eq!(choices[1]["name"], "Andre");
    assert_eq!(choices[1]["selected"], false);
    assert!(
        bob.get("/org/current").await.json()["choices"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        carol.get("/org/current").await.json()["choices"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // After a switch the other one is selected and the request is foreign.
    alice.post("/org/switch", &[("org", "2")]).await;
    let json = alice.get("/org/current").await.json();
    assert_eq!(json["foreign"], true);
    assert_eq!(json["name"], "Andre");
    assert_eq!(json["choices"][1]["selected"], true);
    assert_eq!(json["choices"][0]["selected"], false);
    // An instance with one organisation has nothing to choose.
    let app = self::app().await;
    let mut alice = Web::new(&app, "alice", "admin").await;
    let json = alice.get("/org/current").await.json();
    assert!(json["choices"].as_array().unwrap().is_empty());
    assert_eq!(json["foreign"], false);
    // Signed out: no answer.
    let mut anon = Web::anonymous(&app);
    assert_ne!(anon.get("/org/current").await.status, StatusCode::OK);
}

#[tokio::test]
async fn an_org_admin_sees_others_only_when_the_org_allows_it() {
    let app = app().await;
    let (fx, _alice, mut bob, _carol) = fixture(&app).await;
    // Dora is an editor in organisation 2.
    let dora = Web::new(&app, "dora", "editor").await;
    let d = uid(&app, "dora").await;
    put_in_org(&app, d, 2, false).await;
    let dora_entry = entry_in(&app, 2, d, "2026-12-09").await;
    drop(dora);
    // Bob, an editor with the organisation flag, sees her.
    let res = bob.get(&format!("/entries?user={d}")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    let res = bob.get(&format!("/entries/{dora_entry}")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    // But never the people of organisation 1.
    let res = bob.get(&format!("/entries?user={}", fx.alice)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = bob.get(&format!("/entries?user={}", fx.carol)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    // The organisation can turn it off.
    app.exec("UPDATE organisations SET admin_sees_all = 0 WHERE id = 2".into())
        .await;
    let res = bob.get(&format!("/entries?user={d}")).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{}", res.body);
    let res = bob.get(&format!("/entries/{dora_entry}")).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    // A foreign instance administrator sees them whatever it says.
    let mut alice = Web::anonymous(&app);
    alice
        .post(
            "/login",
            &[("username", "alice"), ("password", common::PASSWORD)],
        )
        .await;
    alice.post("/org/switch", &[("org", "2")]).await;
    let res = alice.get(&format!("/entries?user={d}")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
}

#[tokio::test]
async fn the_org_admin_flag_makes_an_editor_an_administrator_of_the_org_only() {
    // An editor with no flag is a plain member of organisation 1.
    let app = app().await;
    let (fx, _alice, _bob, mut carol) = fixture(&app).await;
    let res = carol.get(&format!("/entries?user={}", fx.alice)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    // The flag makes an editor an administrator of the organisation.
    put_in_org(&app, fx.carol, 1, true).await;
    let res = carol.get(&format!("/entries?user={}", fx.alice)).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    let res = carol.get(&format!("/entries?user={}", fx.bob)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    // The flag is no right to switch.
    let res = carol.post("/org/switch", &[("org", "2")]).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_export_is_only_logged_for_a_member_of_the_organisation() {
    let app = app().await;
    let (fx, _alice, _bob, _carol) = fixture(&app).await;
    let (a, b) = (fx.alice, fx.bob);
    let period = (
        jiff::civil::date(2026, 12, 7),
        jiff::civil::date(2026, 12, 13),
    );
    let (wrong, right) = db(&app, move |c| {
        let wrong = reports::log_export(
            c,
            now(),
            a,
            1,
            Some(b),
            "report",
            Format::Csv,
            period,
            0,
            serde_json::json!({}),
        );
        let right = reports::log_export(
            c,
            now(),
            a,
            2,
            Some(b),
            "report",
            Format::Csv,
            period,
            0,
            serde_json::json!({}),
        );
        Ok((wrong.is_err(), right.is_ok()))
    })
    .await;
    assert!(wrong, "bob is not in organisation 1");
    assert!(right);
    assert_eq!(app.count("SELECT COUNT(*) FROM exports").await, 1);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM exports WHERE org_id = 2")
            .await,
        1
    );
}

// ---------------------------------------------------------------------------
// Writes in another organisation never default to "the first member"
// ---------------------------------------------------------------------------

async fn open_timers(app: &App, user: i64) -> i64 {
    db(app, move |c| {
        c.query_row(
            "SELECT COUNT(*) FROM time_entries WHERE user_id = ?1 AND end_at IS NULL",
            [user],
            |r| r.get(0),
        )
    })
    .await
}

#[tokio::test]
async fn the_admins_own_stop_after_a_switch_stops_only_the_admins_own_timer() {
    let app = app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES (2, {}, '2026-12-20T08:00:00Z', NULL, 'manual')",
        fx.bob
    ))
    .await;
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES (1, {}, '2026-12-20T09:00:00Z', NULL, 'manual')",
        fx.alice
    ))
    .await;
    alice.post("/org/switch", &[("org", "2")]).await;
    // Her own Stop form names nobody.
    let res = alice.post("/timer/stop", &[]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/");
    assert_eq!(open_timers(&app, fx.alice).await, 0);
    assert_eq!(open_timers(&app, fx.bob).await, 1);
    // Naming bob stops bob's (a stop by another, so he is asked to look).
    let b = fx.bob.to_string();
    let res = alice.post("/timer/stop", &[("user", &b)]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(open_timers(&app, fx.bob).await, 0);
    // Naming a person of the organisation she came from is not found.
    let c = fx.carol.to_string();
    let res = alice.post("/timer/stop", &[("user", &c)]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn creating_an_entry_or_absence_in_another_org_needs_the_person_named() {
    let app = app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    alice.post("/org/switch", &[("org", "2")]).await;
    let entry = [
        ("date", "2026-12-18"),
        ("start", "09:00"),
        ("end", "10:00"),
        ("description", "mine"),
    ];
    let absence = [
        ("kind", "sickness"),
        ("day", "2026-12-18"),
        ("full_day", "false"),
        ("hours", "3,5"),
    ];
    let before = (
        app.count("SELECT COUNT(*) FROM time_entries").await,
        app.count("SELECT COUNT(*) FROM absences").await,
        app.count("SELECT COUNT(*) FROM audit_log").await,
    );
    assert_eq!(
        alice.post("/entries/new", &entry).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        alice.post("/absences", &absence).await.status,
        StatusCode::NOT_FOUND
    );
    let after = (
        app.count("SELECT COUNT(*) FROM time_entries").await,
        app.count("SELECT COUNT(*) FROM absences").await,
        app.count("SELECT COUNT(*) FROM audit_log").await,
    );
    assert_eq!(before, after);
    // With the person named, both work, in that person's organisation.
    let b = fx.bob.to_string();
    let mut with_user = entry.to_vec();
    with_user.push(("user", &b));
    let res = alice.post("/entries/new", &with_user).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let mut with_user = absence.to_vec();
    with_user.push(("user", &b));
    let res = alice.post("/absences", &with_user).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE description = 'mine' AND org_id = 2")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM absences WHERE org_id = 2")
            .await,
        1
    );
    // The same forms work at home without a name.
    alice.post("/org/switch", &[("org", "1")]).await;
    let res = alice.post("/entries/new", &entry).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
}

#[tokio::test]
async fn the_review_count_and_approve_week_follow_the_scope() {
    let app = app().await;
    let (fx, mut alice, mut bob, _carol) = fixture(&app).await;
    app.exec(format!(
        "UPDATE time_entries SET status = 'needs_review', review_reason = 'edited_by_other'
          WHERE id = {}",
        fx.bob_entry
    ))
    .await;
    // At home alice has nothing to look at; bob has one.
    assert_eq!(alice.get("/review/count").await.json()["count"], 0);
    assert_eq!(bob.get("/review/count").await.json()["count"], 1);
    // In bob's organisation the count is that of the page: bob's list.
    alice.post("/org/switch", &[("org", "2")]).await;
    assert_eq!(alice.get("/review/count").await.json()["count"], 1);
    let page = alice.get("/review").await;
    assert!(page.body.contains("bob’s list"), "{}", page.body);
    // Approving the week is the person's own and works in the scope: not
    // for an administrator who is nobody there.
    let res = alice
        .post("/review/approve-week", &[("week", "2026-W50")])
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{}", res.body);
    let res = bob
        .post("/review/approve-week", &[("week", "2026-W50")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(bob.get("/review/count").await.json()["count"], 0);
}

#[tokio::test]
async fn signing_out_ends_the_choice() {
    let app = app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    alice.post("/org/switch", &[("org", "2")]).await;
    assert!(alice.cookies.contains_key("pf_org"));
    let res = alice.post("/logout", &[]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(!alice.cookies.contains_key("pf_org"));
    // Signing in again starts at home.
    alice
        .post(
            "/login",
            &[("username", "alice"), ("password", common::PASSWORD)],
        )
        .await;
    let res = alice.get(&format!("/entries/{}", fx.bob_entry)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_user_who_does_not_exist_is_a_member_of_nothing() {
    let app = app().await;
    let (fx, _alice, _bob, _carol) = fixture(&app).await;
    let c = fx.carol;
    let (nobody, nobody2, carol_home, carol_other, bob_home) = db(&app, move |c0| {
        // carol has no member row yet: she counts for the first organisation.
        c0.execute("DELETE FROM members WHERE user_id = ?1", [c])?;
        Ok((
            punctual_puffin::org::is_member_of(c0, 99_999, 1)?,
            punctual_puffin::org::is_member_of(c0, 99_999, 2)?,
            punctual_puffin::org::is_member_of(c0, c, 1)?,
            punctual_puffin::org::is_member_of(c0, c, 2)?,
            punctual_puffin::org::is_member_of(c0, fx.bob, 1)?,
        ))
    })
    .await;
    assert!(!nobody && !nobody2);
    assert!(carol_home && !carol_other);
    assert!(!bob_home);
}

#[tokio::test]
async fn a_person_whose_organisation_is_gone_works_in_the_first_one() {
    let app = app().await;
    let (fx, _alice, _bob, mut carol) = fixture(&app).await;
    let c = uid(&app, "carol").await;
    let org3 = add_org(&app, "Tredje").await;
    // She administered the organisation that is gone.
    put_in_org(&app, c, org3, true).await;
    app.exec(format!(
        "PRAGMA foreign_keys = OFF;
         DELETE FROM organisations WHERE id = {org3};
         PRAGMA foreign_keys = ON;"
    ))
    .await;
    let res = carol.get("/entries?week=2026-W50").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    let json = carol.get("/org/current").await.json();
    assert_eq!(json["foreign"], false);
    // The flag of the gone organisation makes her no administrator of the
    // first one: its people stay out of reach.
    let res = carol.get(&format!("/entries?user={}", fx.alice)).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{}", res.body);
}
