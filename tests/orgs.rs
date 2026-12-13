//! Organisations: the scope of a request, the instance administrator's
//! switch between organisations, and what a signed cookie can and cannot do.
//!
//! Fixture: alice is an instance administrator in organisation 1, bob an
//! editor and administrator of organisation 2 with an entry there, carol an
//! editor in organisation 1. People, projects and tags are synthetic.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, HOST, Web, add_org, add_user, put_in_org};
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

// ---------------------------------------------------------------------------
// Task 4: settings, projects, clients, tags, import and the person's own
// pages per organisation
// ---------------------------------------------------------------------------

/// A row of `table` (projects, clients or tags) in `org`; its id.
async fn row_in(app: &App, table: &'static str, org: i64, name: &'static str) -> i64 {
    db(app, move |c| {
        c.execute(
            &format!("INSERT INTO {table} (org_id, name) VALUES (?1, ?2)"),
            rusqlite::params![org, name],
        )?;
        Ok(c.last_insert_rowid())
    })
    .await
}

async fn org_name(app: &App, org: i64) -> String {
    db(app, move |c| {
        c.query_row("SELECT name FROM organisations WHERE id = ?1", [org], |r| {
            r.get(0)
        })
    })
    .await
}

async fn set_language(app: &App, code: &'static str) {
    db(app, move |c| {
        vole_kit::db::settings::set(c, vole_kit::db::settings::LANGUAGE, code)
    })
    .await;
}

#[tokio::test]
async fn an_org_admin_who_is_an_editor_manages_their_own_org() {
    let app = app().await;
    let (_fx, _alice, mut bob, _carol) = fixture(&app).await;
    let first = org_name(&app, 1).await;
    assert_eq!(bob.get("/settings/org").await.status, StatusCode::OK);
    let res = bob
        .post(
            "/settings/org",
            &[
                ("name", "Andre AS"),
                ("max_timer_hours", "10"),
                ("holiday_calendar", "no"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(org_name(&app, 2).await, "Andre AS");
    assert_eq!(org_name(&app, 1).await, first);
    // The change is audited in the organisation it was made in.
    assert_eq!(
        app.count(
            "SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'org' AND subject_id = 2
                AND org_id = 2"
        )
        .await,
        1
    );
    // The instance pages stay the instance administrator's.
    assert_eq!(
        bob.get("/settings/users").await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        bob.get("/settings/general").await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn the_org_page_has_no_time_zone_field() {
    let app = app().await;
    let (_fx, mut alice, mut bob, _carol) = fixture(&app).await;
    for who in [&mut alice, &mut bob] {
        let page = who.get("/settings/org").await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert!(!page.body.contains("name=\"timezone\""), "{}", page.body);
    }
    // A time zone sent anyway changes nothing: it is the instance's.
    let before = db(&app, |c| punctual_puffin::org::timezone(c)).await;
    let res = alice
        .post("/settings/org", &[("timezone", "America/New_York")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        db(&app, |c| punctual_puffin::org::timezone(c)).await,
        before
    );
}

#[tokio::test]
async fn an_editor_without_org_admin_cannot_open_org_settings() {
    let app = app().await;
    let (fx, _alice, _bob, mut carol) = fixture(&app).await;
    assert_eq!(
        carol.get("/settings/org").await.status,
        StatusCode::FORBIDDEN
    );
    let res = carol.post("/settings/org", &[("name", "Mine")]).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    let res = carol
        .get(&format!("/settings/org/people/{}", fx.carol))
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    assert_eq!(
        carol.get("/settings/import").await.status,
        StatusCode::FORBIDDEN
    );
    assert_ne!(org_name(&app, 1).await, "Mine");
}

#[tokio::test]
async fn an_org_admin_with_the_viewer_role_cannot_change_anything() {
    let app = app().await;
    let (_fx, _alice, _bob, _carol) = fixture(&app).await;
    let mut vera = Web::new(&app, "vera", "viewer").await;
    let id = uid(&app, "vera").await;
    put_in_org(&app, id, 2, true).await;
    assert_eq!(vera.get("/settings/org").await.status, StatusCode::OK);
    let res = vera.post("/settings/org", &[("name", "Mine")]).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    let res = vera
        .post(&format!("/settings/org/people/{id}"), &[("target", "30")])
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    assert_eq!(org_name(&app, 2).await, "Andre");
}

#[tokio::test]
async fn the_people_list_tells_org_admins_from_the_instance_administrator() {
    let app = app().await;
    let (_fx, mut alice, mut bob, _carol) = fixture(&app).await;
    // The first organisation: alice is the instance administrator; carol is
    // nothing special.
    let page = alice.get("/settings/org").await;
    assert!(page.body.contains(">Admin<"), "{}", page.body);
    assert!(!page.body.contains("Organisation admin"), "{}", page.body);
    // The second: bob administers it only.
    let page = bob.get("/settings/org").await;
    assert!(page.body.contains("Organisation admin"), "{}", page.body);
    assert!(!page.body.contains(">Admin<"), "{}", page.body);
    // Both languages.
    set_language(&app, "nb").await;
    let page = bob.get("/settings/org").await;
    assert!(
        page.body.contains("Admin for organisasjonen"),
        "{}",
        page.body
    );
    let page = alice.get("/settings/org").await;
    assert!(page.body.contains(">Administrator<"), "{}", page.body);
}

#[tokio::test]
async fn the_people_pages_only_know_the_scopes_people() {
    let app = app().await;
    let (fx, mut alice, mut bob, _carol) = fixture(&app).await;
    // The admin page of a person of another organisation: not found, to read
    // or to save (the target and vacation days stay as they were).
    for path in [
        format!("/settings/org/people/{}", fx.alice),
        format!("/settings/org/people/{}", fx.carol),
    ] {
        assert_eq!(bob.get(&path).await.status, StatusCode::NOT_FOUND, "{path}");
        let res = bob.post(&path, &[("target", "30")]).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(
        alice
            .get(&format!("/settings/org/people/{}", fx.bob))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM member_targets").await, 0);
    // Their own organisation's person works.
    let own = format!("/settings/org/people/{}", fx.bob);
    assert_eq!(bob.get(&own).await.status, StatusCode::OK);
    let res = bob.post(&own, &[("target", "30")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM member_targets").await, 1);
    // The instance administrator after the switch.
    alice.post("/org/switch", &[("org", "2")]).await;
    assert_eq!(alice.get(&own).await.status, StatusCode::OK);
    assert_eq!(
        alice
            .get(&format!("/settings/org/people/{}", fx.carol))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn lists_show_only_the_scopes_projects_clients_and_tags() {
    let app = app().await;
    let (_fx, mut alice, mut bob, _carol) = fixture(&app).await;
    row_in(&app, "projects", 1, "Praksis").await;
    row_in(&app, "projects", 2, "Kurs").await;
    row_in(&app, "clients", 1, "Kunde A").await;
    row_in(&app, "clients", 2, "Kunde B").await;
    row_in(&app, "tags", 1, "hjemme").await;
    row_in(&app, "tags", 2, "kveld").await;
    for (path, mine, other) in [
        ("/settings/projects", "Kurs", "Praksis"),
        ("/settings/clients", "Kunde B", "Kunde A"),
        ("/settings/tags", "kveld", "hjemme"),
    ] {
        let body = bob.get(path).await.body;
        assert!(body.contains(mine) && !body.contains(other), "{path}");
        let body = alice.get(path).await.body;
        assert!(body.contains(other) && !body.contains(mine), "{path}");
    }
    // After the switch the administrator sees the other organisation's.
    alice.post("/org/switch", &[("org", "2")]).await;
    for (path, mine, other) in [
        ("/settings/projects", "Kurs", "Praksis"),
        ("/settings/clients", "Kunde B", "Kunde A"),
        ("/settings/tags", "kveld", "hjemme"),
    ] {
        let body = alice.get(path).await.body;
        assert!(body.contains(mine) && !body.contains(other), "{path}");
    }
}

#[tokio::test]
async fn new_projects_clients_and_tags_belong_to_the_scope() {
    let app = app().await;
    let (_fx, mut alice, mut bob, _carol) = fixture(&app).await;
    let res = bob.post("/settings/clients", &[("name", "Kunde B")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let res = bob.post("/settings/tags", &[("name", "kveld")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let res = bob
        .post("/settings/projects/new", &[("name", "Kurs")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    for table in ["projects", "clients", "tags"] {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE org_id = 2");
        let n = db(&app, move |c| c.query_row(&sql, [], |r| r.get::<_, i64>(0))).await;
        assert_eq!(n, 1, "{table}");
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE org_id = 1");
        let n = db(&app, move |c| c.query_row(&sql, [], |r| r.get::<_, i64>(0))).await;
        assert_eq!(n, 0, "{table}");
    }
    // The administrator in the other organisation adds to that one.
    alice.post("/org/switch", &[("org", "2")]).await;
    let res = alice
        .post("/settings/projects/new", &[("name", "Annet")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM projects WHERE org_id = 2 AND name = 'Annet'")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'project' AND org_id = 2")
            .await,
        2
    );
}

#[tokio::test]
async fn another_orgs_projects_clients_and_tags_are_not_found() {
    let app = app().await;
    let (_fx, _alice, mut bob, _carol) = fixture(&app).await;
    let p = row_in(&app, "projects", 1, "Praksis").await;
    let k = row_in(&app, "clients", 1, "Kunde A").await;
    let t = row_in(&app, "tags", 1, "hjemme").await;
    for path in [
        format!("/settings/projects/{p}"),
        format!("/settings/projects/{p}/archive"),
        format!("/settings/clients/{k}"),
        format!("/settings/clients/{k}/archive"),
        format!("/settings/tags/{t}"),
        format!("/settings/tags/{t}/delete"),
    ] {
        let res = bob.post(&path, &[("name", "x")]).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(
        bob.get(&format!("/settings/projects/{p}")).await.status,
        StatusCode::NOT_FOUND
    );
    // A client of the other organisation is no client for a new project.
    let ks = k.to_string();
    let res = bob
        .post(
            "/settings/projects/new",
            &[("name", "Kurs"), ("client_id", &ks)],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM projects WHERE org_id = 2")
            .await,
        0
    );
}

#[tokio::test]
async fn pins_are_the_persons_own_in_their_own_organisation() {
    let app = app().await;
    let (fx, mut alice, mut bob, _carol) = fixture(&app).await;
    let first = row_in(&app, "projects", 1, "Praksis").await;
    let second = row_in(&app, "projects", 2, "Kurs").await;
    // Bob pins his organisation's project; the first organisation's is not
    // found.
    let res = bob
        .post(&format!("/projects/{second}/pin"), &[("pinned", "true")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let res = bob
        .post(&format!("/projects/{first}/pin"), &[("pinned", "true")])
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{}", res.body);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM pinned_projects WHERE project_id = 2")
            .await,
        1
    );
    // Alice, switched to the second organisation, cannot pin its project: a
    // pin is hers, in hers. Her own organisation's still works.
    alice.post("/org/switch", &[("org", "2")]).await;
    let res = alice
        .post(&format!("/projects/{second}/pin"), &[("pinned", "true")])
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{}", res.body);
    let res = alice
        .post(&format!("/projects/{first}/pin"), &[("pinned", "true")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let page = alice.get("/settings/projects").await;
    assert!(
        !page.body.contains("/pin\""),
        "no pin button in another organisation: {}",
        page.body
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM pinned_projects").await, 2);
    let alice_id = fx.alice;
    let hers = db(&app, move |c| {
        c.query_row(
            "SELECT COUNT(*) FROM pinned_projects WHERE user_id = ?1",
            [alice_id],
            |r| r.get::<_, i64>(0),
        )
    })
    .await;
    assert_eq!(hers, 1, "alice's pin");
}

#[tokio::test]
async fn own_pages_stay_in_the_home_org_after_a_switch() {
    let app = app().await;
    let (fx, mut alice, mut bob, _carol) = fixture(&app).await;
    let trening = row_in(&app, "projects", 1, "Trening").await;
    row_in(&app, "projects", 2, "Kurs").await;
    row_in(&app, "tags", 1, "hjemme").await;
    row_in(&app, "tags", 2, "kveld").await;
    // Alice's zone in organisation 1, bob's in 2, made through the pages.
    let res = alice.post("/zones/new", &[("name", "Alices sone")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let res = bob.post("/zones/new", &[("name", "Bobs sone")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        app.count("SELECT org_id FROM zones WHERE name = 'Bobs sone'")
            .await,
        2
    );
    alice.post("/org/switch", &[("org", "2")]).await;
    let page = alice.get("/zones").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Alices sone"), "{}", page.body);
    assert!(!page.body.contains("Bobs sone"), "{}", page.body);
    // The zone form offers the home organisation's projects and tags.
    let page = alice.get("/zones/new").await;
    assert!(page.body.contains("hjemme"), "{}", page.body);
    assert!(!page.body.contains("kveld"), "{}", page.body);
    let id = app
        .count("SELECT id FROM zones WHERE name = 'Alices sone'")
        .await;
    assert_eq!(
        alice.get(&format!("/zones/{id}")).await.status,
        StatusCode::OK
    );
    // The person's own settings: the home organisation's projects.
    let page = alice.get("/settings/me").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Trening"), "{}", page.body);
    assert!(!page.body.contains("Kurs"), "{}", page.body);
    let res = alice
        .post(
            "/settings/me",
            &[
                ("workout_project_id", &trening.to_string()),
                ("target", "37.5"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // Her settings are audited in her organisation, not the one she looks at.
    let alice_id = fx.alice;
    let (home, all) = db(&app, move |c| {
        Ok((
            c.query_row(
                "SELECT COUNT(*) FROM audit_log WHERE subject_user_id = ?1 AND org_id = 1",
                [alice_id],
                |r| r.get::<_, i64>(0),
            )?,
            c.query_row(
                "SELECT COUNT(*) FROM audit_log WHERE subject_user_id = ?1",
                [alice_id],
                |r| r.get::<_, i64>(0),
            )?,
        ))
    })
    .await;
    assert!(home >= 1);
    assert_eq!(home, all);
    // The quick log for a workout is hers too.
    let page = alice.get("/workouts/quick").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Trening"), "{}", page.body);
    assert!(!page.body.contains("Kurs"), "{}", page.body);
}

#[tokio::test]
async fn a_person_in_another_org_has_working_own_pages() {
    let app = app().await;
    let (fx, _alice, mut bob, _carol) = fixture(&app).await;
    let first = row_in(&app, "projects", 1, "Praksis").await;
    let kurs = row_in(&app, "projects", 2, "Kurs").await;
    // The settings page and saving it (these were 404 for anyone outside the
    // first organisation).
    let page = bob.get("/settings/me").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Kurs") && !page.body.contains("Praksis"));
    let res = bob
        .post("/settings/me", &[("target", "30"), ("vacation_days", "20")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM member_targets").await, 1);
    assert!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE org_id = 2 AND subject_kind = 'member'")
            .await
            >= 1
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE org_id = 1 AND subject_kind = 'member'")
            .await,
        0
    );
    // A project of another organisation is no choice.
    let res = bob
        .post(
            "/settings/me",
            &[("workout_project_id", &first.to_string())],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    // The quick log: an entry in the person's organisation, on its project.
    let fields = [
        ("type", "running"),
        ("date", "2026-12-14"),
        ("start", "18:00"),
        ("minutes", "45"),
    ];
    let mut with_project = fields.to_vec();
    let kurs_id = kurs.to_string();
    with_project.push(("project_id", &kurs_id));
    let res = bob.post("/workouts/quick", &with_project).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE org_id = 2 AND source = 'manual' AND start_at LIKE '2026-12-14%'")
            .await,
        1
    );
    // A project of another organisation: a fixable mistake, not an error.
    let mut other = fields.to_vec();
    let first_id = first.to_string();
    other.push(("project_id", &first_id));
    let res = bob.post("/workouts/quick", &other).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    // The privacy page of the person is theirs, wherever they are.
    let res = bob.get("/settings/me/delete").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    let _ = fx;
}

#[tokio::test]
async fn the_privacy_page_of_another_person_follows_the_scope() {
    let app = app().await;
    let (fx, mut alice, mut bob, _carol) = fixture(&app).await;
    let bobs = format!("/settings/org/people/{}/delete-data", fx.bob);
    let carols = format!("/settings/org/people/{}/delete-data", fx.carol);
    // Not found across organisations, whoever asks (an editor with the org
    // flag is no instance administrator).
    assert_eq!(alice.get(&bobs).await.status, StatusCode::NOT_FOUND);
    assert_eq!(alice.post(&bobs, &[]).await.status, StatusCode::NOT_FOUND);
    assert_eq!(bob.get(&bobs).await.status, StatusCode::FORBIDDEN);
    assert_eq!(alice.get(&carols).await.status, StatusCode::OK);
    alice.post("/org/switch", &[("org", "2")]).await;
    assert_eq!(alice.get(&bobs).await.status, StatusCode::OK);
    assert_eq!(alice.get(&carols).await.status, StatusCode::NOT_FOUND);
    // Nothing was deleted by any of it.
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries").await,
        2,
        "the entries are all still there"
    );
}

#[tokio::test]
async fn the_person_page_offers_only_what_the_viewer_may_do() {
    let app = app().await;
    let (fx, mut alice, mut bob, _carol) = fixture(&app).await;
    let mut vera = Web::new(&app, "vera", "viewer").await;
    let v = uid(&app, "vera").await;
    put_in_org(&app, v, 2, true).await;
    // The instance administrator: save and the privacy page.
    let page = alice
        .get(&format!("/settings/org/people/{}", fx.carol))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("delete-data"), "{}", page.body);
    assert!(page.body.contains(">Save<"), "{}", page.body);
    // An organisation administrator who is an editor: save, no privacy page
    // (it answers 403).
    let page = bob.get(&format!("/settings/org/people/{}", fx.bob)).await;
    assert!(!page.body.contains("delete-data"), "{}", page.body);
    assert!(page.body.contains(">Save<"), "{}", page.body);
    // A viewer who administers: read only.
    let page = vera.get(&format!("/settings/org/people/{v}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(!page.body.contains("delete-data"), "{}", page.body);
    assert!(!page.body.contains(">Save<"), "{}", page.body);
}

async fn n(app: &App, sql: String) -> i64 {
    db(app, move |c| c.query_row(&sql, [], |r| r.get::<_, i64>(0))).await
}

const BOUNDARY: &str = "puffin-test-boundary-5c2a";

/// A multipart upload with a file that is no export (it never gets read when
/// the request is refused).
fn multipart() -> Request<Body> {
    let mut body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"export.zip\"\r\nContent-Type: application/zip\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(b"PK\x03\x04notreally");
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    Request::post("/settings/import")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header(header::ORIGIN, format!("http://{HOST}"))
        .body(Body::from(body))
        .unwrap()
}

// ---------------------------------------------------------------------------
// Review probes of task 4
// ---------------------------------------------------------------------------

/// P1: an editor without the flag gets 403 on every org-admin write.
#[tokio::test]
async fn review_p1_editor_without_flag_is_refused_on_every_write() {
    let app = app().await;
    let (fx, _alice, _bob, mut carol) = fixture(&app).await;
    let person = format!("/settings/org/people/{}", fx.carol);
    let res = carol.post(&person, &[("target", "30")]).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "person POST");
    let res = carol.send(multipart()).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "upload: {}", res.body);
    for path in [
        "/settings/import/0123456789abcdef0123456789abcdef",
        "/settings/import/0123456789abcdef0123456789abcdef/apply",
    ] {
        let res = carol.post(path, &[]).await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{path}");
    }
    for path in [
        "/settings/import/0123456789abcdef0123456789abcdef",
        "/settings/import/run/1",
    ] {
        assert_eq!(
            carol.get(path).await.status,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    assert_eq!(
        n(&app, "SELECT COUNT(*) FROM member_targets".into()).await,
        0
    );
}

/// P2: an org admin with the viewer role cannot upload, check or apply.
#[tokio::test]
async fn review_p2_viewer_org_admin_cannot_import() {
    let app = app().await;
    let _fx = fixture(&app).await;
    let mut vera = Web::new(&app, "vera", "viewer").await;
    let v = uid(&app, "vera").await;
    put_in_org(&app, v, 2, true).await;
    assert_eq!(vera.get("/settings/import").await.status, StatusCode::OK);
    let res = vera.send(multipart()).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "upload: {}", res.body);
    for path in [
        "/settings/import/0123456789abcdef0123456789abcdef",
        "/settings/import/0123456789abcdef0123456789abcdef/apply",
    ] {
        assert_eq!(
            vera.post(path, &[]).await.status,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    // Privacy page of another person: instance admins only.
    let res = vera
        .post(&format!("/settings/org/people/{v}/delete-data"), &[])
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
}

/// P3: the instance admin switched to org 2 edits org 2, not org 1.
#[tokio::test]
async fn review_p3_switched_admin_edits_org_two_only() {
    let app = app().await;
    let (fx, mut alice, _bob, _carol) = fixture(&app).await;
    let before1 = n(
        &app,
        "SELECT COUNT(*) FROM audit_log WHERE org_id = 1".into(),
    )
    .await;
    let name1: String = db(&app, |c| {
        c.query_row("SELECT name FROM organisations WHERE id = 1", [], |r| {
            r.get(0)
        })
    })
    .await;
    alice.post("/org/switch", &[("org", "2")]).await;
    let res = alice
        .post(
            "/settings/org",
            &[
                ("name", "Kurs AS"),
                ("max_timer_hours", "9"),
                ("holiday_calendar", "none"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let (n1, n2, h2): (String, String, i64) = db(&app, |c| {
        Ok((
            c.query_row("SELECT name FROM organisations WHERE id = 1", [], |r| {
                r.get(0)
            })?,
            c.query_row("SELECT name FROM organisations WHERE id = 2", [], |r| {
                r.get(0)
            })?,
            c.query_row(
                "SELECT max_timer_hours FROM organisations WHERE id = 2",
                [],
                |r| r.get(0),
            )?,
        ))
    })
    .await;
    assert_eq!(n1, name1);
    assert_eq!(n2, "Kurs AS");
    assert_eq!(h2, 9);
    assert_eq!(
        n(
            &app,
            "SELECT COUNT(*) FROM audit_log WHERE org_id = 1".into()
        )
        .await,
        before1,
        "nothing audited in org 1"
    );
    assert_eq!(
        n(
            &app,
            format!(
                "SELECT COUNT(*) FROM audit_log WHERE org_id = 2 AND subject_kind = 'org' AND actor_user_id = {}",
                fx.alice
            )
        )
        .await,
        1
    );
    // The org-1 person is not found while switched (read and write).
    let carols = format!("/settings/org/people/{}", fx.carol);
    assert_eq!(alice.get(&carols).await.status, StatusCode::NOT_FOUND);
    let res = alice.post(&carols, &[("target", "10")]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    // bob's settings in org 2 can be saved by the switched admin.
    let bobs = format!("/settings/org/people/{}", fx.bob);
    let res = alice.post(&bobs, &[("target", "20")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        n(
            &app,
            format!(
                "SELECT COUNT(*) FROM audit_log WHERE subject_user_id = {} AND org_id = 1",
                fx.bob
            )
        )
        .await,
        0
    );
    // An unknown person id.
    assert_eq!(
        alice.get("/settings/org/people/9999").await.status,
        StatusCode::NOT_FOUND
    );
}

/// P4: an import run of org 1 is not found for the org-2 admin.
#[tokio::test]
async fn review_p4_foreign_run_is_not_found() {
    let app = app().await;
    let (fx, mut alice, mut bob, _carol) = fixture(&app).await;
    app.exec(format!(
        "INSERT INTO imports (org_id, kind, started_by, started_at, finished_at, file_sha256, status)
         VALUES (1, 'solidtime', {}, '2026-12-01T10:00:00Z', '2026-12-01T10:00:00Z', 'abc', 'done')",
        fx.alice
    ))
    .await;
    let run = app.count("SELECT MAX(id) FROM imports").await;
    assert_eq!(
        bob.get(&format!("/settings/import/run/{run}")).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        alice
            .get(&format!("/settings/import/run/{run}"))
            .await
            .status,
        StatusCode::OK
    );
    let page = bob.get("/settings/import").await;
    assert!(!page.body.contains(&format!("/settings/import/run/{run}")));
}

/// P5: zones are the person's own; another person's zone is 404, also for the
/// switched admin; a foreign project or tag is refused on a zone.
#[tokio::test]
async fn review_p5_zones_stay_personal() {
    let app = app().await;
    let (_fx, mut alice, mut bob, _carol) = fixture(&app).await;
    let p1 = row_in(&app, "projects", 1, "Praksis").await;
    let p2 = row_in(&app, "projects", 2, "Kurs").await;
    let t2 = row_in(&app, "tags", 2, "kveld").await;
    let res = alice.post("/zones/new", &[("name", "Alices sone")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    let res = bob.post("/zones/new", &[("name", "Bobs sone")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    let az = app
        .count("SELECT id FROM zones WHERE name = 'Alices sone'")
        .await;
    let bz = app
        .count("SELECT id FROM zones WHERE name = 'Bobs sone'")
        .await;
    for path in [format!("/zones/{az}"), format!("/zones/{az}/ha")] {
        assert_eq!(bob.get(&path).await.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(
        bob.post(&format!("/zones/{az}"), &[("name", "x")])
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        bob.post(&format!("/zones/{az}/delete"), &[]).await.status,
        StatusCode::NOT_FOUND
    );
    alice.post("/org/switch", &[("org", "2")]).await;
    for path in [format!("/zones/{bz}"), format!("/zones/{bz}/ha")] {
        assert_eq!(
            alice.get(&path).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    assert_eq!(
        alice.post(&format!("/zones/{bz}/delete"), &[]).await.status,
        StatusCode::NOT_FOUND
    );
    // Switched, alice gives her own zone the other organisation's project
    // and tag: refused, nothing stored.
    let p2s = p2.to_string();
    let t2s = t2.to_string();
    let res = alice
        .post(
            &format!("/zones/{az}"),
            &[
                ("name", "Alices sone"),
                ("project_id", &p2s),
                ("tags", "1"),
                ("tag_id", &t2s),
            ],
        )
        .await;
    assert_ne!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM zones WHERE project_id IS NOT NULL")
            .await,
        0
    );
    // Bob gives his zone an org-1 project: refused.
    let p1s = p1.to_string();
    let res = bob
        .post(
            &format!("/zones/{bz}"),
            &[("name", "Bobs sone"), ("project_id", &p1s)],
        )
        .await;
    assert_ne!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM zones WHERE project_id IS NOT NULL")
            .await,
        0
    );
    let _ = (p1, bz);
}

#[tokio::test]
async fn org_current_tells_the_menu_who_administers_the_organisation() {
    let app = app().await;
    let (_fx, mut alice, mut bob, mut carol) = fixture(&app).await;
    // The menu hides "Organisation", "Import" and the "Manage" heading from
    // everyone who is not an administrator of the organisation they work in.
    assert_eq!(alice.get("/org/current").await.json()["org_admin"], true);
    assert_eq!(bob.get("/org/current").await.json()["org_admin"], true);
    assert_eq!(carol.get("/org/current").await.json()["org_admin"], false);
    let mut vera = Web::new(&app, "vera", "viewer").await;
    assert_eq!(vera.get("/org/current").await.json()["org_admin"], false);
    // In another organisation the instance administrator is its administrator.
    alice.post("/org/switch", &[("org", "2")]).await;
    assert_eq!(alice.get("/org/current").await.json()["org_admin"], true);
}

#[tokio::test]
async fn org_current_carries_the_texts_of_the_picker_and_the_banner() {
    let app = app().await;
    let (_fx, mut alice, mut bob, _carol) = fixture(&app).await;
    let json = alice.get("/org/current").await.json();
    assert_eq!(json["label"], "Organisation");
    assert_eq!(json["switch"], "Switch organisation");
    assert_eq!(json["home_id"], 1);
    // At home there is no banner.
    assert!(json["banner"].is_null(), "{json}");
    assert!(json["back"].is_null(), "{json}");
    assert!(bob.get("/org/current").await.json()["banner"].is_null());

    alice.post("/org/switch", &[("org", "2")]).await;
    let json = alice.get("/org/current").await.json();
    let banner = json["banner"].as_str().unwrap();
    // Whose organisation it is, and what the numbers beside the menu are.
    assert!(banner.contains("Andre"), "{banner}");
    assert!(banner.contains("Needs a look"), "{banner}");
    assert!(banner.contains("not your own"), "{banner}");
    assert_eq!(json["back"], "Back to Punctual Puffin");
    assert_eq!(json["home_id"], 1);

    // And in Norwegian.
    let res = alice
        .send(
            Request::get("/org/current")
                .header(header::ACCEPT_LANGUAGE, "nb")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    let json = res.json();
    assert_eq!(json["label"], "Organisasjon");
    let banner = json["banner"].as_str().unwrap();
    assert!(banner.contains("Andre"), "{banner}");
    assert!(banner.contains("Må sjekkes"), "{banner}");
    assert!(banner.contains("ikke din egen"), "{banner}");
    assert_eq!(json["back"], "Tilbake til Punctual Puffin");
}

#[tokio::test]
async fn the_org_page_has_a_plain_form_switch_for_the_admin() {
    let app = app().await;
    let (_fx, mut alice, mut bob, _carol) = fixture(&app).await;
    let body = alice.get("/settings/org").await.body;
    assert!(body.contains("action=\"/org/switch\""), "{body}");
    assert!(body.contains("<label"), "the picker has a label");
    assert!(body.contains(">Andre</option>"), "{body}");
    // The organisation the page works in is the chosen one.
    assert!(!body.contains("value=\"2\" selected"), "{body}");
    alice.post("/org/switch", &[("org", "2")]).await;
    let body = alice.get("/settings/org").await.body;
    assert!(body.contains("value=\"2\" selected"), "{body}");
    // An organisation's own administrator has nothing to switch to.
    assert!(!bob.get("/settings/org").await.body.contains("/org/switch"));
    // Nor has an instance with one organisation.
    let app = self::app().await;
    let mut alice = Web::new(&app, "alice", "admin").await;
    assert!(
        !alice
            .get("/settings/org")
            .await
            .body
            .contains("/org/switch")
    );
}

#[tokio::test]
async fn org_current_names_the_user_it_answers_for() {
    let app = app().await;
    let (fx, mut alice, mut bob, _carol) = fixture(&app).await;
    assert_eq!(alice.get("/org/current").await.json()["user_id"], fx.alice);
    assert_eq!(bob.get("/org/current").await.json()["user_id"], fx.bob);
}

#[tokio::test]
async fn the_banner_is_in_the_page_without_javascript() {
    let app = app().await;
    let (_fx, mut alice, mut bob, _carol) = fixture(&app).await;
    // At home: none.
    let home = alice.get("/").await.body;
    assert!(!home.contains("data-pf-org-banner"), "{home}");
    alice.post("/org/switch", &[("org", "2")]).await;
    for path in [
        "/",
        "/entries",
        "/settings/projects",
        "/settings/org",
        "/settings/general",
    ] {
        let res = alice.get(path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}");
        let body = res.body;
        assert_eq!(
            body.matches("data-pf-org-banner").count(),
            1,
            "{path}: one banner"
        );
        // Inside the page's main area, naming the organisation and the way
        // home.
        let main = body.find("<main id=\"main\"").expect(path);
        let banner = body.find("data-pf-org-banner").unwrap();
        assert!(main < banner, "{path}: the banner is inside main");
        assert!(
            body.contains("the organisation Andre, not your own"),
            "{path}"
        );
        assert!(body.contains("Back to Punctual Puffin"), "{path}");
        assert!(body.contains("action=\"/org/switch\""), "{path}");
        // Told what is and is not this organisation's.
        assert!(body.contains("your own zones, keys"), "{path}");
    }
    // Other people and a JSON answer get none.
    assert!(!bob.get("/").await.body.contains("data-pf-org-banner"));
    assert!(
        !alice
            .get("/org/current")
            .await
            .body
            .contains("data-pf-org-banner")
    );
    // In Norwegian, and the name is escaped.
    let res = alice
        .send(
            Request::get("/")
                .header(header::ACCEPT_LANGUAGE, "nb")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert!(
        res.body.contains("Du ser på organisasjonen Andre"),
        "{}",
        res.body
    );
    assert!(res.body.contains("Tilbake til Punctual Puffin"));
    assert!(res.body.contains("Dine egne soner, nøkler"));
    // Back home removes it.
    alice.post("/org/switch", &[("org", "1")]).await;
    assert!(!alice.get("/").await.body.contains("data-pf-org-banner"));
}

#[tokio::test]
async fn an_organisation_name_is_escaped_in_the_banner() {
    let app = app().await;
    let (_fx, mut alice, _bob, _carol) = fixture(&app).await;
    app.exec("UPDATE organisations SET name = 'A <b>&\"x\"' WHERE id = 2".to_string())
        .await;
    alice.post("/org/switch", &[("org", "2")]).await;
    let body = alice.get("/").await.body;
    let at = body.find("data-pf-org-banner").unwrap();
    let banner = &body[at..at + 900];
    assert!(banner.contains("A &lt;b&gt;&amp;&quot;x&quot;"), "{banner}");
    assert!(!banner.contains("<b>"), "{banner}");
}
