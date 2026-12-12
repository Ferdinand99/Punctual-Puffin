//! Webhook keys, the Home Assistant zone webhook, the zone pages and the
//! Home Assistant recipe.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, Res, Web, add_user};
use jiff::{SignedDuration, Timestamp};
use punctual_puffin::audit::Actor;
use punctual_puffin::clock::ManualClock;
use punctual_puffin::hooks::keys::{self, HookKind};
use punctual_puffin::zones::ticker;
use punctual_puffin::zones::{self, Zone, ZoneInput};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

fn utc(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Thursday 2026-12-10, 07:00 in Oslo (06:00Z): before the working day.
fn morning() -> Timestamp {
    utc("2026-12-10T06:00:00Z")
}

async fn app() -> (App, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(morning()));
    (App::with_clock(clock.clone()).await, clock)
}

async fn db<T, F>(app: &App, f: F) -> T
where
    F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    T: Send + 'static,
{
    app.puffin.core.with_conn(f).await.unwrap()
}

async fn project(app: &App, name: &'static str) -> i64 {
    db(app, move |c| {
        c.execute(
            "INSERT INTO projects (org_id, name) VALUES (1, ?1)",
            params![name],
        )?;
        Ok(c.last_insert_rowid())
    })
    .await
}

/// A zone of `user` linked to `project`, made at [`morning`].
async fn zone(app: &App, user: i64, project: Option<i64>) -> Zone {
    db(app, move |c| {
        let input = ZoneInput {
            project_id: project,
            ..ZoneInput::new("Office")
        };
        let id = zones::insert(c, morning(), Actor::User(user), user, &input)
            .expect("the zone is saved");
        Ok(zones::get(c, id)?.unwrap())
    })
    .await
}

/// A key of `kind` for `user`, made in the model.
async fn key(app: &App, user: i64, kind: HookKind) -> String {
    db(app, move |c| {
        Ok(keys::create(
            c,
            morning(),
            Actor::User(user),
            user,
            kind,
            "Home Assistant",
        )?
        .key)
    })
    .await
}

/// Posts `body` to the Home Assistant webhook with `key`.
async fn hook(app: &App, key: &str, body: Value) -> Res {
    hook_raw(app, key, body.to_string()).await
}

async fn hook_raw(app: &App, key: &str, body: String) -> Res {
    app.send(
        Request::post("/api/hooks/ha")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap(),
    )
    .await
}

fn event(zone: &Zone, kind: &str, at: &str, id: Option<&str>) -> Value {
    let mut v = json!({ "zone": zone.public_id, "event": kind, "at": at });
    if let Some(id) = id {
        v["event_id"] = json!(id);
    }
    v
}

fn status_of(res: &Res) -> String {
    res.json()["status"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn code_of(res: &Res) -> String {
    res.json()["error"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// The person's entries: (start, end, status).
async fn entries(app: &App, user: i64) -> Vec<(String, Option<String>, String)> {
    db(app, move |c| {
        let mut stmt = c.prepare(
            "SELECT start_at, end_at, status FROM time_entries WHERE user_id = ?1
              ORDER BY start_at",
        )?;
        stmt.query_map(params![user], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    })
    .await
}

/// The zone's logged events: (kind, occurred_at, outcome).
async fn logged(app: &App, zone: i64) -> Vec<(String, String, String)> {
    db(app, move |c| {
        let mut stmt = c.prepare(
            "SELECT kind, occurred_at, outcome FROM zone_events WHERE zone_id = ?1 ORDER BY id",
        )?;
        stmt.query_map(params![zone], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    })
    .await
}

async fn tick(app: &App) {
    ticker::tick(&app.puffin).await.unwrap();
}

/// The key on a page that has just shown one.
fn key_in(body: &str) -> String {
    let start = body.find("pfh_").expect("a key on the page");
    body[start..start + 4 + 43].to_string()
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// Makes a key on the Keys page and returns it from the page the redirect
/// leads to.
async fn make_key(web: &mut Web<'_>, kind: &str) -> String {
    let res = web.post("/settings/keys", &[("kind", kind)]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    key_in(&web.get("/settings/keys").await.body)
}

#[tokio::test]
async fn key_shown_once_and_hashed() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice
        .post(
            "/settings/keys",
            &[("kind", "zone"), ("label", "Home Assistant")],
        )
        .await;
    // Post, redirect, get: the key is in neither the redirect nor a cookie.
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(!res.body.contains("pfh_"));
    assert!(!res.header("location").contains("pfh_"));
    assert!(!res.header("set-cookie").contains("pfh_"));
    let page = alice.get("/settings/keys").await;
    assert_eq!(page.status, StatusCode::OK);
    let key = key_in(&page.body);
    assert!(keys::is_well_formed(&key), "{key}");
    // The secrets.yaml line, with the person's own name, is on the page.
    assert!(
        page.body
            .contains(&format!("puffin_zone_key_alice: &#34;Bearer {key}&#34;"))
            || page
                .body
                .contains(&format!("puffin_zone_key_alice: &quot;Bearer {key}&quot;")),
        "{}",
        page.body
    );
    let (hash, prefix, kind): (String, String, String) = db(&app, |c| {
        c.query_row(
            "SELECT key_hash, key_prefix, kind FROM hook_keys",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    })
    .await;
    assert_ne!(hash, key);
    assert_eq!(hash, vole_kit::auth::tokens::hash(&key));
    assert_eq!(kind, "zone");
    assert!(key.starts_with(&prefix));
    // Never again: a reload shows only the start and makes no second key.
    let page = alice.get("/settings/keys").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains(&key));
    assert!(page.body.contains(&prefix));
    assert_eq!(app.count("SELECT COUNT(*) FROM hook_keys").await, 1);
    // Another person never sees it.
    let mut bob = Web::new(&app, "bob", "editor").await;
    let res = bob.post("/settings/keys", &[("kind", "zone")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    let page = alice.get("/settings/keys").await;
    assert!(!page.body.contains("Bearer pfh_"));
}

#[tokio::test]
async fn revoked_key_is_401() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let key = make_key(&mut alice, "zone").await;
    let uid: i64 = db(&app, |c| {
        c.query_row("SELECT user_id FROM hook_keys", [], |r| r.get(0))
    })
    .await;
    let z = zone(&app, uid, None).await;
    let ok = hook(&app, &key, event(&z, "enter", "2026-12-10T06:00:00Z", None)).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    let id: i64 = db(&app, |c| {
        c.query_row("SELECT id FROM hook_keys", [], |r| r.get(0))
    })
    .await;
    let res = alice
        .post(&format!("/settings/keys/{id}/revoke"), &[])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let res = hook(&app, &key, event(&z, "leave", "2026-12-10T06:00:00Z", None)).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    assert_eq!(code_of(&res), "unauthorized");
    assert_eq!(logged(&app, z.id).await.len(), 1);
}

#[tokio::test]
async fn workout_key_cannot_post_zone_events() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Workout).await;
    let res = hook(&app, &k, event(&z, "enter", "2026-12-10T06:00:00Z", None)).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    assert!(logged(&app, z.id).await.is_empty());
}

#[tokio::test]
async fn missing_and_malformed_keys_are_401() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let body = event(&z, "enter", "2026-12-10T06:00:00Z", None).to_string();
    let none = app
        .send(
            Request::post("/api/hooks/ha")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await;
    assert_eq!(none.status, StatusCode::UNAUTHORIZED);
    let k = key(&app, alice, HookKind::Zone).await;
    // One character changed: well formed, but no such key.
    let mut wrong = k.clone();
    wrong.pop();
    wrong.push(if k.ends_with('a') { 'b' } else { 'a' });
    for bad in [wrong.as_str(), "pfh_short", "pf_nothing", ""] {
        let res = hook_raw(&app, bad, body.clone()).await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{bad}");
    }
    assert!(logged(&app, z.id).await.is_empty());
}

#[tokio::test]
async fn a_switched_off_person_keys_stop_working() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    app.exec(format!("UPDATE users SET active = 0 WHERE id = {alice}"))
        .await;
    let res = hook(&app, &k, event(&z, "enter", "2026-12-10T06:00:00Z", None)).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn keys_of_others_cannot_be_revoked_and_use_is_noted() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    let id: i64 = db(&app, |c| {
        c.query_row("SELECT id FROM hook_keys", [], |r| r.get(0))
    })
    .await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let res = bob.post(&format!("/settings/keys/{id}/revoke"), &[]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let page = bob.get("/settings/keys").await;
    assert!(!page.body.contains("pfh_"), "bob sees no key of alice");
    clock.set(utc("2026-12-10T06:30:00Z"));
    let res = hook(&app, &k, event(&z, "enter", "2026-12-10T06:30:00Z", None)).await;
    assert_eq!(res.status, StatusCode::OK);
    let used: Option<String> = db(&app, |c| {
        c.query_row("SELECT last_used_at FROM hook_keys", [], |r| r.get(0))
    })
    .await;
    assert_eq!(used.as_deref(), Some("2026-12-10T06:30:00Z"));
}

// ---------------------------------------------------------------------------
// The webhook
// ---------------------------------------------------------------------------

#[tokio::test]
async fn enter_and_leave_make_entry() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let z = zone(&app, alice, Some(praksis)).await;
    let k = key(&app, alice, HookKind::Zone).await;
    clock.set(utc("2026-12-10T07:00:05Z"));
    let res = hook(
        &app,
        &k,
        event(&z, "enter", "2026-12-10T08:00:00+01:00", Some("e1")),
    )
    .await;
    assert_eq!(
        (res.status, status_of(&res)),
        (StatusCode::OK, "recorded".into())
    );
    clock.set(utc("2026-12-10T15:00:03Z"));
    let res = hook(
        &app,
        &k,
        event(&z, "leave", "2026-12-10T15:00:00Z", Some("e2")),
    )
    .await;
    assert_eq!(status_of(&res), "recorded");
    clock.set(utc("2026-12-10T15:11:00Z"));
    tick(&app).await;
    assert_eq!(
        entries(&app, alice).await,
        vec![(
            "2026-12-10T07:00:00Z".into(),
            Some("2026-12-10T15:00:00Z".into()),
            "ok".into()
        )]
    );
}

#[tokio::test]
async fn ha_request_starts_after_the_delay_and_ends_after_the_grace() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let z = zone(&app, alice, Some(praksis)).await;
    let k = key(&app, alice, HookKind::Zone).await;
    // Shaped as Home Assistant sends it: fractions of a second, an offset,
    // a context id, and the wake that the ticker listens for.
    clock.set(utc("2026-12-10T07:00:01Z"));
    let woken = app.puffin.zone_wake.notified();
    let res = hook(
        &app,
        &k,
        json!({
            "zone": z.public_id,
            "event": "enter",
            "at": "2026-12-10T07:00:00.482913+00:00",
            "event_id": "01JEXAMPLE0000000000000001",
        }),
    )
    .await;
    assert_eq!(status_of(&res), "recorded", "{}", res.body);
    tokio::time::timeout(std::time::Duration::from_secs(1), woken)
        .await
        .expect("the ticker is woken");
    // Inside the three-minute delay: nothing yet.
    clock.set(utc("2026-12-10T07:02:59Z"));
    tick(&app).await;
    assert!(entries(&app, alice).await.is_empty());
    // After it: an open entry from the time of arrival.
    clock.set(utc("2026-12-10T07:03:00Z"));
    tick(&app).await;
    assert_eq!(
        entries(&app, alice).await,
        vec![("2026-12-10T07:00:00Z".into(), None, "ok".into())]
    );
    // Leaving: still open inside the ten-minute grace, closed at the leave
    // time after it.
    clock.set(utc("2026-12-10T15:00:02Z"));
    let res = hook(
        &app,
        &k,
        json!({
            "zone": z.public_id,
            "event": "leave",
            "at": "2026-12-10T16:00:00.1+01:00",
            "event_id": "01JEXAMPLE0000000000000002",
        }),
    )
    .await;
    assert_eq!(status_of(&res), "recorded");
    clock.set(utc("2026-12-10T15:09:59Z"));
    tick(&app).await;
    assert_eq!(entries(&app, alice).await[0].1, None);
    clock.set(utc("2026-12-10T15:10:00Z"));
    tick(&app).await;
    assert_eq!(
        entries(&app, alice).await,
        vec![(
            "2026-12-10T07:00:00Z".into(),
            Some("2026-12-10T15:00:00Z".into()),
            "ok".into()
        )]
    );
}

#[tokio::test]
async fn missing_at_uses_the_time_it_came_in() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    clock.set(utc("2026-12-10T07:15:30Z"));
    let res = hook(&app, &k, json!({ "zone": z.public_id, "event": "enter" })).await;
    assert_eq!(status_of(&res), "recorded");
    let res = hook(
        &app,
        &k,
        json!({ "zone": z.public_id, "event": "leave", "at": "", "event_id": "" }),
    )
    .await;
    assert_eq!(status_of(&res), "recorded");
    assert_eq!(
        logged(&app, z.id).await,
        vec![
            (
                "enter".into(),
                "2026-12-10T07:15:30Z".into(),
                "recorded".into()
            ),
            (
                "leave".into(),
                "2026-12-10T07:15:30Z".into(),
                "recorded".into()
            ),
        ]
    );
}

#[tokio::test]
async fn same_event_id_twice_records_once() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    let ev = event(&z, "enter", "2026-12-10T05:59:00Z", Some("ctx-1"));
    assert_eq!(status_of(&hook(&app, &k, ev.clone()).await), "recorded");
    let again = hook(&app, &k, ev).await;
    assert_eq!(
        (again.status, status_of(&again)),
        (StatusCode::OK, "duplicate".into())
    );
    let outcomes: Vec<String> = logged(&app, z.id).await.into_iter().map(|e| e.2).collect();
    assert_eq!(outcomes, ["recorded", "duplicate"]);
    // The same id with another time is a conflict, not a second event.
    let other = hook(
        &app,
        &k,
        event(&z, "enter", "2026-12-10T05:58:00Z", Some("ctx-1")),
    )
    .await;
    assert_eq!(
        (other.status, code_of(&other)),
        (StatusCode::CONFLICT, "conflict".into())
    );
}

#[tokio::test]
async fn retry_without_event_id_is_duplicate() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    let ev = event(&z, "leave", "2026-12-10T05:00:00Z", None);
    assert_eq!(status_of(&hook(&app, &k, ev.clone()).await), "recorded");
    assert_eq!(status_of(&hook(&app, &k, ev).await), "duplicate");
}

#[tokio::test]
async fn other_persons_zone_is_unknown() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let bob = add_user(&app, "bob", "editor").await;
    let alices = zone(&app, alice, None).await;
    let bobs_key = key(&app, bob, HookKind::Zone).await;
    let res = hook(
        &app,
        &bobs_key,
        event(&alices, "enter", "2026-12-10T06:00:00Z", None),
    )
    .await;
    assert_eq!(
        (res.status, code_of(&res)),
        (StatusCode::NOT_FOUND, "unknown_zone".into())
    );
    let made_up = json!({ "zone": "pz_0000000000000000", "event": "enter" });
    let res = hook(&app, &bobs_key, made_up).await;
    assert_eq!(code_of(&res), "unknown_zone");
    assert!(logged(&app, alices.id).await.is_empty());
}

#[tokio::test]
async fn event_older_than_7_days_rejected() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    let at = morning() - SignedDuration::from_hours(8 * 24);
    let res = hook(&app, &k, event(&z, "enter", &at.to_string(), None)).await;
    assert_eq!(
        (res.status, code_of(&res)),
        (StatusCode::UNPROCESSABLE_ENTITY, "too_old".into())
    );
    assert_eq!(logged(&app, z.id).await[0].2, "too_old");
}

#[tokio::test]
async fn future_event_rejected() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    // Up to five minutes ahead is a clock that is a little off: accepted.
    let soon = morning() + SignedDuration::from_mins(5);
    let res = hook(&app, &k, event(&z, "leave", &soon.to_string(), None)).await;
    assert_eq!(status_of(&res), "recorded");
    let at = morning() + SignedDuration::from_mins(10);
    let res = hook(&app, &k, event(&z, "enter", &at.to_string(), None)).await;
    assert_eq!(
        (res.status, code_of(&res)),
        (StatusCode::UNPROCESSABLE_ENTITY, "in_future".into())
    );
    assert_eq!(logged(&app, z.id).await[1].2, "in_future");
}

#[tokio::test]
async fn late_and_out_of_order_events() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let z = zone(&app, alice, Some(praksis)).await;
    let k = key(&app, alice, HookKind::Zone).await;
    // Home Assistant was offline: the queue comes in at 18:00, leave first.
    clock.set(utc("2026-12-10T17:00:00Z"));
    let leave = hook(
        &app,
        &k,
        event(&z, "leave", "2026-12-10T15:00:00Z", Some("l")),
    )
    .await;
    assert_eq!(status_of(&leave), "recorded");
    let enter = hook(
        &app,
        &k,
        event(&z, "enter", "2026-12-10T07:00:00Z", Some("e")),
    )
    .await;
    assert_eq!(status_of(&enter), "recorded");
    tick(&app).await;
    assert_eq!(
        entries(&app, alice).await,
        vec![(
            "2026-12-10T07:00:00Z".into(),
            Some("2026-12-10T15:00:00Z".into()),
            "ok".into()
        )]
    );
}

#[tokio::test]
async fn a_zone_without_a_project_only_logs() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    clock.set(utc("2026-12-10T07:00:00Z"));
    assert_eq!(
        status_of(&hook(&app, &k, event(&z, "enter", "2026-12-10T07:00:00Z", None)).await),
        "recorded"
    );
    clock.set(utc("2026-12-10T12:00:00Z"));
    tick(&app).await;
    assert!(entries(&app, alice).await.is_empty());
    assert_eq!(logged(&app, z.id).await.len(), 1);
}

#[tokio::test]
async fn coordinates_are_never_stored() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    let mut body = event(&z, "enter", "2026-12-10T06:00:00Z", Some("c1"));
    body["latitude"] = json!(12.345678);
    body["longitude"] = json!(98.765432);
    body["gps_accuracy"] = json!(17);
    body["attributes"] = json!({ "latitude": 12.345678, "longitude": 98.765432 });
    let res = hook(&app, &k, body).await;
    assert_eq!(status_of(&res), "recorded", "{}", res.body);
    // No column of any table holds either number.
    let found: Vec<String> = db(&app, |c| {
        let tables: Vec<String> = c
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut found = Vec::new();
        for t in tables {
            let mut stmt = c.prepare(&format!("SELECT * FROM \"{t}\""))?;
            let n = stmt.column_count();
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                for i in 0..n {
                    let v: rusqlite::types::Value = row.get(i)?;
                    let text = match v {
                        rusqlite::types::Value::Text(s) => s,
                        rusqlite::types::Value::Real(f) => f.to_string(),
                        rusqlite::types::Value::Blob(b) => String::from_utf8_lossy(&b).into(),
                        _ => continue,
                    };
                    if text.contains("12.345") || text.contains("98.765") {
                        found.push(format!("{t}: {text}"));
                    }
                }
            }
        }
        Ok(found)
    })
    .await;
    assert!(found.is_empty(), "{found:?}");
}

#[tokio::test]
async fn bad_bodies_are_400() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    let long_id = "x".repeat(101);
    for body in [
        "not json".to_string(),
        json!({ "zone": z.public_id }).to_string(),
        json!({ "zone": z.public_id, "event": "arrive" }).to_string(),
        json!({ "zone": z.public_id, "event": "enter", "at": "08:00" }).to_string(),
        json!({ "zone": z.public_id, "event": "enter", "at": "2026-12-10T06:00:00" }).to_string(),
        json!({ "zone": z.public_id, "event": "enter", "event_id": long_id }).to_string(),
        json!({ "zone": z.public_id, "event": "enter", "pad": "y".repeat(5000) }).to_string(),
    ] {
        let res = hook_raw(&app, &k, body.clone()).await;
        assert_eq!(
            (res.status, code_of(&res)),
            (StatusCode::BAD_REQUEST, "bad_request".into()),
            "{body:.80}"
        );
    }
    assert!(logged(&app, z.id).await.is_empty());
    // An id of exactly 100 characters is fine.
    let ok = json!({ "zone": z.public_id, "event": "enter", "event_id": "x".repeat(100) });
    assert_eq!(status_of(&hook(&app, &k, ok).await), "recorded");
}

#[tokio::test]
async fn rate_limited() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    let ev = event(&z, "enter", "2026-12-10T06:00:00Z", Some("same"));
    for i in 0..30 {
        let res = hook(&app, &k, ev.clone()).await;
        assert_eq!(res.status, StatusCode::OK, "call {i}");
    }
    let res = hook(&app, &k, ev).await;
    assert_eq!(res.status, StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = res.header("retry-after").parse().unwrap();
    assert!(wait >= 1);
    // Another person's key has its own budget.
    let bob = add_user(&app, "bob", "editor").await;
    let bz = zone(&app, bob, None).await;
    let bk = key(&app, bob, HookKind::Zone).await;
    let res = hook(&app, &bk, event(&bz, "enter", "2026-12-10T06:00:00Z", None)).await;
    assert_eq!(res.status, StatusCode::OK);
}

#[tokio::test]
async fn bad_key_attempts_limited_per_ip() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let body = event(&z, "enter", "2026-12-10T06:00:00Z", None).to_string();
    let bad = format!("pfh_{}", "A".repeat(43));
    for i in 0..20 {
        let res = hook_raw(&app, &bad, body.clone()).await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "attempt {i}");
    }
    let res = hook_raw(&app, &bad, body).await;
    assert_eq!(res.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(!res.header("retry-after").is_empty());
}

#[tokio::test]
async fn the_webhook_needs_no_session_or_origin() {
    // A program posts without cookies or an Origin header (no CSRF check),
    // and the answer carries the machine headers.
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    let res = hook(&app, &k, event(&z, "enter", "2026-12-10T06:00:00Z", None)).await;
    assert_eq!(res.status, StatusCode::OK);
    assert!(res.header("content-type").starts_with("application/json"));
    assert!(res.header("set-cookie").is_empty());
}

// ---------------------------------------------------------------------------
// The recipe
// ---------------------------------------------------------------------------

#[tokio::test]
async fn snippet_matches_fixture() {
    let zone = Zone {
        id: 1,
        org_id: 1,
        user_id: 1,
        public_id: "pz_0123456789ABCDEF".into(),
        name: "Office".into(),
        project_id: None,
        enter_delay_s: 180,
        leave_grace_s: 600,
        max_open_h: 12,
        close_at_midnight: true,
        active: true,
        active_since: morning(),
        tag_ids: Vec::new(),
    };
    let got = zones::ha::snippet(
        "https://puffin.example.com/",
        &zone,
        "alice",
        "person.alice",
        "zone.office",
    );
    let want = include_str!("fixtures/ha_snippet.yaml").replace("\r\n", "\n");
    assert_eq!(got.text(), want);
    assert_eq!(got.file, "packages/punctual_puffin_zone_alice_1.yaml");
    // A name with quotes cannot break out of its YAML string.
    let odd = Zone {
        name: "A \"quoted\"\nname".into(),
        ..zone
    };
    let got = zones::ha::snippet(
        "https://puffin.example.com",
        &odd,
        "alice",
        "person.alice",
        "zone.office",
    );
    assert!(
        got.package
            .contains("    alias: \"Punctual Puffin – A \\\"quoted\\\"name (alice)\"\n"),
        "{}",
        got.package
    );
    let parsed: serde_norway::Value = serde_norway::from_str(&got.package).unwrap();
    assert_eq!(
        parsed["automation"][0]["alias"].as_str(),
        Some("Punctual Puffin – A \"quoted\"name (alice)")
    );
}

/// The Home Assistant guide shows the recipes exactly as Puffin makes them:
/// its complete recipes (the YAML blocks that start with the configuration
/// lines) are the fixtures, which the fixture tests hold to the generators.
#[test]
fn the_guide_shows_the_recipes_as_puffin_makes_them() {
    let guide = include_str!("../docs/home-assistant.md").replace("\r\n", "\n");
    let recipes: Vec<&str> = guide
        .split("```yaml\n")
        .skip(1)
        .filter_map(|block| block.split_once("```").map(|(body, _)| body))
        .filter(|body| body.starts_with("# configuration.yaml"))
        .collect();
    let fixtures = [
        include_str!("fixtures/ha_snippet.yaml").replace("\r\n", "\n"),
        include_str!("fixtures/ha_garmin_snippet.yaml").replace("\r\n", "\n"),
    ];
    assert_eq!(recipes.len(), fixtures.len(), "{recipes:?}");
    for (shown, fixture) in recipes.iter().zip(&fixtures) {
        assert_eq!(*shown, fixture.as_str());
    }
}

/// The zone recipe tries again while Puffin cannot be reached (a restart):
/// at most five tries, 30 seconds apart, until Puffin itself answers; after
/// the last one, or on a refusal from Puffin, the run ends as an error.
/// Each event carries its time and id, so a repeat is harmless.
#[test]
fn the_zone_recipe_tries_again_while_puffin_is_away() {
    let zone = Zone {
        id: 1,
        org_id: 1,
        user_id: 1,
        public_id: "pz_0123456789ABCDEF".into(),
        name: "Office".into(),
        project_id: None,
        enter_delay_s: 180,
        leave_grace_s: 600,
        max_open_h: 12,
        close_at_midnight: true,
        active: true,
        active_since: morning(),
        tag_ids: Vec::new(),
    };
    let got = zones::ha::snippet(
        "https://puffin.example.com",
        &zone,
        "alice",
        "person.alice",
        "zone.office",
    );
    let package: serde_norway::Value = serde_norway::from_str(&got.package).unwrap();
    let actions = &package["automation"][0]["actions"];
    let repeat = &actions[0]["repeat"];
    assert_eq!(repeat["count"].as_u64(), Some(5));
    let call = &repeat["sequence"][0];
    assert_eq!(
        call["action"].as_str(),
        Some("rest_command.punctual_puffin_zone_alice_1")
    );
    assert_eq!(call["continue_on_error"].as_bool(), Some(true));
    let answer = call["response_variable"].as_str().unwrap();
    assert_eq!(call["data"]["zone"].as_str(), Some("pz_0123456789ABCDEF"));
    for field in ["event", "at", "event_id"] {
        assert!(call["data"][field].as_str().is_some(), "{field}");
    }
    // Below 400, Puffin took it: the run ends cleanly.
    let took = &repeat["sequence"][1];
    let cond = took["if"][0].as_str().unwrap();
    assert!(cond.contains(&format!("{answer}.status < 400")), "{cond}");
    assert!(took["then"][0]["stop"].as_str().is_some());
    assert!(took["then"][0]["error"].is_null(), "{took:?}");
    // A 4xx (not 429) with a JSON body is Puffin's own refusal: the run ends
    // as an error. A 4xx with a text body (a proxy's 404 page while Puffin
    // restarts), 429, 5xx and no answer go on to the next try.
    let refused = &repeat["sequence"][2];
    let cond = refused["if"][0].as_str().unwrap();
    for part in [
        format!("{answer}.status < 500"),
        format!("{answer}.status != 429"),
        format!("{answer}.content is mapping"),
    ] {
        assert!(cond.contains(&part), "{part}: {cond}");
    }
    assert!(refused["then"][0]["stop"].as_str().is_some());
    assert_eq!(refused["then"][0]["error"].as_bool(), Some(true));
    let wait = &repeat["sequence"][3];
    assert!(
        wait["if"][0].as_str().unwrap().contains("repeat.index < 5"),
        "{wait:?}"
    );
    assert_eq!(wait["then"][0]["delay"].as_u64(), Some(30));
    assert_eq!(actions[1]["error"].as_bool(), Some(true));
    assert!(actions[1]["stop"].as_str().is_some());
}

/// The names a recipe puts into Home Assistant, read from its package as
/// YAML (so the package must be valid YAML): the package (its file), the
/// secret, each `rest_command` and each automation id.
fn ha_names(r: &punctual_puffin::hooks::recipe::Recipe) -> Vec<String> {
    let package: serde_norway::Value =
        serde_norway::from_str(&r.package).unwrap_or_else(|e| panic!("{e}: {}", r.package));
    let top: Vec<&str> = package
        .as_mapping()
        .unwrap()
        .keys()
        .map(|k| k.as_str().unwrap())
        .collect();
    assert_eq!(top, ["rest_command", "automation"], "{}", r.package);
    let mut names = vec![
        format!("file {}", r.file),
        format!("secret {}", r.secret.split(':').next().unwrap()),
    ];
    for name in package["rest_command"].as_mapping().unwrap().keys() {
        names.push(format!("rest_command {}", name.as_str().unwrap()));
    }
    for a in package["automation"].as_sequence().unwrap() {
        names.push(format!("id {}", a["id"].as_str().unwrap()));
    }
    names
}

#[tokio::test]
async fn two_people_in_one_home_assistant_never_collide() {
    let zone = |user_id: i64, public_id: &str| Zone {
        id: user_id,
        org_id: 1,
        user_id,
        public_id: public_id.into(),
        name: "Office".into(),
        project_id: None,
        enter_delay_s: 180,
        leave_grace_s: 600,
        max_open_h: 12,
        close_at_midnight: true,
        active: true,
        active_since: morning(),
        tag_ids: Vec::new(),
    };
    let a_slug = zones::ha::person_slug("alice", 1);
    let b_slug = zones::ha::person_slug("bob", 2);
    let a = zones::ha::snippet(
        "https://p.example",
        &zone(1, "pz_AAAAAAAAAAAAAAAA"),
        &a_slug,
        "person.alice",
        "zone.office",
    );
    let b = zones::ha::snippet(
        "https://p.example",
        &zone(2, "pz_BBBBBBBBBBBBBBBB"),
        &b_slug,
        "person.bob",
        "zone.office",
    );
    let (na, nb) = (ha_names(&a), ha_names(&b));
    assert_eq!(na.len(), 4, "{na:?}");
    assert_eq!(nb.len(), 4, "{nb:?}");
    for n in &na {
        assert!(!nb.contains(n), "{n} is in both recipes");
    }
    // Each recipe uses its own secret and its own rest_command.
    assert!(
        a.package
            .contains("authorization: !secret puffin_zone_key_alice\n")
    );
    assert!(
        a.package
            .contains("action: rest_command.punctual_puffin_zone_alice_1\n")
    );
    assert!(
        b.package
            .contains("authorization: !secret puffin_zone_key_bob\n")
    );
    assert!(
        b.package
            .contains("action: rest_command.punctual_puffin_zone_bob_2\n")
    );
    assert!(!b.text().contains("alice"));
    // Two zones of one person are two packages with their own names, and
    // none of them is the earlier recipe's `punctual_puffin_zone_alice`.
    let a2 = zones::ha::snippet(
        "https://p.example",
        &zone(3, "pz_CCCCCCCCCCCCCCCC"),
        &a_slug,
        "person.alice",
        "zone.gym",
    );
    let n2 = ha_names(&a2);
    for n in &n2 {
        if !n.starts_with("secret ") {
            assert!(!na.contains(n), "{n} is in both of alice's recipes");
        }
        assert_ne!(n, "rest_command punctual_puffin_zone_alice");
    }
    // The configuration lines are valid YAML that reads the packages folder.
    let config: serde_norway::Value = serde_norway::from_str(a.configuration()).unwrap();
    assert!(
        matches!(
            &config["homeassistant"]["packages"],
            serde_norway::Value::Tagged(t) if t.tag == "!include_dir_named"
        ),
        "{config:?}"
    );
    // The whole text, as the fixture holds it, is valid YAML too.
    serde_norway::from_str::<serde_norway::Value>(&a.text()).unwrap();
}

#[tokio::test]
async fn a_body_that_is_not_json_is_415() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let k = key(&app, alice, HookKind::Zone).await;
    let body = event(&z, "enter", "2026-12-10T06:00:00Z", None).to_string();
    for ct in [
        None,
        Some("text/plain"),
        Some("application/x-www-form-urlencoded"),
    ] {
        let mut req =
            Request::post("/api/hooks/ha").header(header::AUTHORIZATION, format!("Bearer {k}"));
        if let Some(ct) = ct {
            req = req.header(header::CONTENT_TYPE, ct);
        }
        let res = app.send(req.body(Body::from(body.clone())).unwrap()).await;
        assert_eq!(
            (res.status, code_of(&res)),
            (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_media_type".into()
            ),
            "{ct:?}"
        );
    }
    assert!(logged(&app, z.id).await.is_empty());
    // A charset parameter is fine.
    let res = app
        .send(
            Request::post("/api/hooks/ha")
                .header(header::AUTHORIZATION, format!("Bearer {k}"))
                .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
    assert_eq!(status_of(&res), "recorded");
}

// ---------------------------------------------------------------------------
// The zone pages
// ---------------------------------------------------------------------------

async fn user_id(app: &App, name: &'static str) -> i64 {
    db(app, move |c| {
        c.query_row("SELECT id FROM users WHERE username = ?1", [name], |r| {
            r.get(0)
        })
    })
    .await
}

#[tokio::test]
async fn zone_pages_add_change_and_delete() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let page = alice.get("/zones").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("/zones/new"));
    let p = praksis.to_string();
    let res = alice
        .post(
            "/zones/new",
            &[
                ("name", "Workplace"),
                ("project_id", &p),
                ("enter_delay_min", "3"),
                ("leave_grace_min", "10"),
                ("max_open_h", "12"),
                ("close_at_midnight", "false"),
                ("close_at_midnight", "true"),
                ("active", "false"),
                ("active", "true"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let me = user_id(&app, "alice").await;
    let zone = db(&app, move |c| zones::list_for_user(c, me))
        .await
        .remove(0);
    assert_eq!(res.header("location"), format!("/zones/{}/ha", zone.id));
    assert_eq!(zone.name, "Workplace");
    assert_eq!(zone.project_id, Some(praksis));
    assert_eq!(
        (zone.enter_delay_s, zone.leave_grace_s, zone.max_open_h),
        (180, 600, 12)
    );
    assert!(zone.close_at_midnight && zone.active);
    // The list shows the zone id to copy.
    let page = alice.get("/zones").await;
    assert!(page.body.contains(&zone.public_id), "{}", page.body);
    // Change it: other rules, no midnight rule.
    let res = alice
        .post(
            &format!("/zones/{}", zone.id),
            &[
                ("name", "Workplace"),
                ("project_id", &p),
                ("enter_delay_min", "5"),
                ("leave_grace_min", "15"),
                ("max_open_h", "10"),
                ("close_at_midnight", "false"),
                ("active", "false"),
                ("active", "true"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let id = zone.id;
    let saved = db(&app, move |c| zones::get(c, id)).await.unwrap();
    assert_eq!(
        (saved.enter_delay_s, saved.leave_grace_s, saved.max_open_h),
        (300, 900, 10)
    );
    assert!(!saved.close_at_midnight);
    assert_eq!(saved.public_id, zone.public_id);
    // Mistakes stay on the form.
    for (field, value) in [
        ("enter_delay_min", "61"),
        ("max_open_h", "0"),
        ("leave_grace_min", "x"),
    ] {
        let mut form = vec![
            ("name", "Workplace"),
            ("enter_delay_min", "3"),
            ("leave_grace_min", "10"),
            ("max_open_h", "12"),
        ];
        form.retain(|(k, _)| *k != field);
        form.push((field, value));
        let res = alice.post(&format!("/zones/{id}"), &form).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
    }
    let res = alice.post("/zones/new", &[("name", " ")]).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    // Unused: deleting removes it.
    let res = alice.post(&format!("/zones/{id}/delete"), &[]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    assert!(db(&app, move |c| zones::get(c, id)).await.is_none());
}

#[tokio::test]
async fn a_used_zone_is_switched_off_and_shows_its_events() {
    let (app, clock) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let me = user_id(&app, "alice").await;
    let praksis = project(&app, "Praksis").await;
    let z = zone(&app, me, Some(praksis)).await;
    let k = key(&app, me, HookKind::Zone).await;
    clock.set(utc("2026-12-10T07:00:00Z"));
    hook(&app, &k, event(&z, "enter", "2026-12-10T07:00:00Z", None)).await;
    clock.set(utc("2026-12-10T07:10:00Z"));
    tick(&app).await;
    let page = alice.get(&format!("/zones/{}", z.id)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("10.12.2026 08:00:00"), "{}", page.body);
    let entry: i64 = db(&app, |c| {
        c.query_row("SELECT id FROM time_entries", [], |r| r.get(0))
    })
    .await;
    assert!(
        page.body.contains(&format!("/entries/{entry}")),
        "{}",
        page.body
    );
    let res = alice.post(&format!("/zones/{}/delete", z.id), &[]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    let id = z.id;
    let off = db(&app, move |c| zones::get(c, id)).await.unwrap();
    assert!(!off.active);
    // A zone that is off takes no events.
    let res = hook(&app, &k, event(&z, "leave", "2026-12-10T07:10:00Z", None)).await;
    assert_eq!(code_of(&res), "unknown_zone");
}

#[tokio::test]
async fn other_persons_zone_pages_are_not_found() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let z = zone(&app, alice, None).await;
    let mut bob = Web::new(&app, "bob", "admin").await;
    for path in [format!("/zones/{}", z.id), format!("/zones/{}/ha", z.id)] {
        assert_eq!(bob.get(&path).await.status, StatusCode::NOT_FOUND, "{path}");
    }
    let res = bob
        .post(&format!("/zones/{}", z.id), &[("name", "Mine")])
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = bob.post(&format!("/zones/{}/delete", z.id), &[]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let list = bob.get("/zones").await;
    assert!(!list.body.contains(&z.public_id));
    let id = z.id;
    assert_eq!(
        db(&app, move |c| zones::get(c, id)).await.unwrap().name,
        "Office"
    );
}

#[tokio::test]
async fn viewers_change_no_zones_or_keys() {
    let (app, _) = app().await;
    let mut viewer = Web::new(&app, "carol", "viewer").await;
    assert_eq!(viewer.get("/zones").await.status, StatusCode::OK);
    assert_eq!(viewer.get("/settings/keys").await.status, StatusCode::OK);
    assert_eq!(viewer.get("/zones/new").await.status, StatusCode::FORBIDDEN);
    let res = viewer.post("/zones/new", &[("name", "Somewhere")]).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    let res = viewer.post("/settings/keys", &[("kind", "zone")]).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    assert_eq!(app.count("SELECT COUNT(*) FROM hook_keys").await, 0);
    assert_eq!(app.count("SELECT COUNT(*) FROM zones").await, 0);
}

#[tokio::test]
async fn recipe_page_fills_in_the_entities() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let me = user_id(&app, "alice").await;
    let z = zone(&app, me, None).await;
    app.exec("INSERT OR REPLACE INTO settings (key, value) VALUES ('base_url', 'https://puffin.example.com')".into())
        .await;
    let page = alice.get(&format!("/zones/{}/ha", z.id)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("rest_command:"));
    let page = alice
        .get(&format!(
            "/zones/{}/ha?person=person.alice&ha_zone=zone.office",
            z.id
        ))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    for part in [
        "rest_command:",
        "punctual_puffin_zone_alice",
        "!secret puffin_zone_key_alice",
        "packages: !include_dir_named packages",
        "entity_id: person.alice",
        "zone: zone.office",
        "https://puffin.example.com/api/hooks/ha",
        z.public_id.as_str(),
        "!secret puffin_zone_key",
        // The recipe tries again, and the page says that an older one does
        // not and can be replaced.
        "count: 5",
        "replace its package file with this one to get the retries",
    ] {
        assert!(page.body.contains(part), "{part}: {}", page.body);
    }
    for part in [
        format!("id: &#34;punctual_puffin_zone_alice_{}&#34;", z.id),
        format!("packages/punctual_puffin_zone_alice_{}.yaml", z.id),
    ] {
        assert!(page.body.contains(&part), "{part}: {}", page.body);
    }
    let bad = alice
        .get(&format!(
            "/zones/{}/ha?person=alice&ha_zone=zone.office%0Ax",
            z.id
        ))
        .await;
    assert_eq!(bad.status, StatusCode::OK);
    assert!(!bad.body.contains("rest_command:"));
}

#[tokio::test]
async fn the_side_menu_lists_zones_and_keys() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let page = alice.get("/").await;
    assert!(page.body.contains("href=\"/zones\""), "{}", page.body);
    assert!(page.body.contains("href=\"/settings/keys\""));
}

#[tokio::test]
async fn a_viewer_revokes_their_own_key() {
    // A person made a viewer after making a key: the key still
    // authenticates (the hook answers read_only), and they can take it away
    // themselves (revoking only removes access).
    let (app, _) = app().await;
    let mut viewer = Web::new(&app, "carol", "viewer").await;
    let carol = user_id(&app, "carol").await;
    let z = zone(&app, carol, None).await;
    let k = key(&app, carol, HookKind::Zone).await;
    let res = hook(&app, &k, event(&z, "enter", "2026-12-10T06:00:00Z", None)).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    assert_eq!(code_of(&res), "read_only");
    let id: i64 = db(&app, |c| {
        c.query_row("SELECT id FROM hook_keys", [], |r| r.get(0))
    })
    .await;
    let page = viewer.get("/settings/keys").await;
    assert!(
        page.body
            .contains(&format!(r#"action="/settings/keys/{id}/revoke""#)),
        "{}",
        page.body
    );
    let res = viewer
        .post(&format!("/settings/keys/{id}/revoke"), &[])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let res = hook(&app, &k, event(&z, "leave", "2026-12-10T06:00:00Z", None)).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    // Another person's key is still not theirs to revoke.
    let alice = add_user(&app, "alice", "editor").await;
    let other = key(&app, alice, HookKind::Zone).await;
    let other_id: i64 = db(&app, |c| {
        c.query_row("SELECT MAX(id) FROM hook_keys", [], |r| r.get(0))
    })
    .await;
    let res = viewer
        .post(&format!("/settings/keys/{other_id}/revoke"), &[])
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let za = zone(&app, alice, None).await;
    let res = hook(
        &app,
        &other,
        event(&za, "enter", "2026-12-10T06:00:00Z", None),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
}
