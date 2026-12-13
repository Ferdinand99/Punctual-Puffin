//! Workouts: "Log a workout", the workout webhook, Garmin through Home
//! Assistant and its recipe.
//!
//! Every workout here is made up: ids from 1000000001, names like
//! "Testløp", and coordinates and heart rates that exist only to show they
//! are dropped.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, Res, Web, add_org, add_user, put_in_org};
use jiff::Timestamp;
use punctual_puffin::audit::Actor;
use punctual_puffin::clock::ManualClock;
use punctual_puffin::db::{ReviewReason, Source, Status};
use punctual_puffin::entries::{self, Entry, EntryInput};
use punctual_puffin::hooks::keys::{self, HookKind};
use punctual_puffin::org::{self, DEFAULT_ORG_ID as ORG_ID};
use punctual_puffin::workouts::{self, types};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use vole_kit::i18n::Lang;

fn utc(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Friday 2026-11-20, 13:00 in Oslo: two days after the newest workout of
/// the fixture.
fn now() -> Timestamp {
    utc("2026-11-20T12:00:00Z")
}

async fn app() -> (App, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(now()));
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

async fn set_workout_project(app: &App, user: i64, project: Option<i64>) {
    db(app, move |c| org::set_workout_project(c, user, project)).await
}

/// A person with a workout project "Trening"; their id and the project's.
async fn person(app: &App, name: &'static str) -> (i64, i64) {
    let user = add_user(app, name, "editor").await;
    let p = project(app, "Trening").await;
    set_workout_project(app, user, Some(p)).await;
    (user, p)
}

async fn key(app: &App, user: i64, kind: HookKind) -> String {
    db(app, move |c| {
        Ok(keys::create(c, now(), Actor::User(user), user, kind, "Home Assistant")?.key)
    })
    .await
}

async fn post(app: &App, key: &str, body: &Value) -> Res {
    post_raw(app, key, body.to_string(), "application/json").await
}

async fn post_raw(app: &App, key: &str, body: String, content_type: &str) -> Res {
    app.send(
        Request::post("/api/hooks/workout")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap(),
    )
    .await
}

fn statuses(res: &Res) -> Vec<String> {
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    res.json()["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{}", res.body))
        .iter()
        .map(|r| r["status"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn code_of(res: &Res) -> String {
    res.json()["error"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// The fixture: what Home Assistant's Garmin sensor holds in
/// `last_activities` (four made-up workouts, a to d).
fn activities() -> Vec<Value> {
    serde_json::from_str(include_str!("fixtures/garmin_last_activities.json")).unwrap()
}

/// What the recipe's template sends for `list`: for each workout only the
/// five fields, the length from `elapsedDuration` or else `duration`,
/// rounded to whole seconds.
fn template_body(list: &[Value]) -> Value {
    let workouts: Vec<Value> = list
        .iter()
        .map(|a| {
            let t = match &a["activityType"] {
                Value::Object(o) => o["typeKey"].clone(),
                other => other.clone(),
            };
            let secs = a["elapsedDuration"]
                .as_f64()
                .filter(|s| *s != 0.0)
                .or_else(|| a["duration"].as_f64())
                .unwrap_or(0.0)
                .round() as i64;
            json!({
                "external_id": a["activityId"].to_string(),
                "start": a["startTime"],
                "duration_s": secs,
                "type": t.as_str().unwrap_or_default(),
                "name": a["activityName"].as_str().unwrap_or_default(),
            })
        })
        .collect();
    json!({ "source": "garmin", "workouts": workouts })
}

/// The fixture's workouts with these indexes (0 = a).
fn pick(list: &[Value], which: &[usize]) -> Vec<Value> {
    which.iter().map(|i| list[*i].clone()).collect()
}

/// The person's entries: (start, end, source, status, description).
async fn entries_of(app: &App, user: i64) -> Vec<(String, String, String, String, String)> {
    db(app, move |c| {
        let mut stmt = c.prepare(
            "SELECT start_at, end_at, source, status, description FROM time_entries
              WHERE user_id = ?1 ORDER BY start_at",
        )?;
        stmt.query_map(params![user], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect()
    })
    .await
}

async fn entry(app: &App, id: i64) -> Entry {
    db(app, move |c| entries::get(c, ORG_ID, id))
        .await
        .expect("the entry")
}

/// The entry made from the Garmin workout with `garmin_id`.
async fn garmin_entry(app: &App, garmin_id: &'static str) -> Option<i64> {
    db(app, move |c| {
        c.query_row(
            "SELECT entry_id FROM workouts WHERE external_id = ?1",
            params![garmin_id],
            |r| r.get(0),
        )
    })
    .await
}

async fn set_language(app: &App, code: &'static str) {
    db(app, move |c| {
        vole_kit::db::settings::set(c, vole_kit::db::settings::LANGUAGE, code)
    })
    .await;
}

// ---------------------------------------------------------------------------
// "Log a workout"
// ---------------------------------------------------------------------------

#[tokio::test]
async fn quick_log_workout_creates_entry() {
    let (app, _) = app().await;
    set_language(&app, "nb").await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let uid = app
        .count("SELECT id FROM users WHERE username = 'alice'")
        .await;
    let p = project(&app, "Trening").await;
    set_workout_project(&app, uid, Some(p)).await;
    // Today has the button.
    let today = alice.get("/").await;
    assert!(today.body.contains("/workouts/quick"), "{}", today.body);
    assert!(today.body.contains("Logg trening"), "{}", today.body);
    let form = alice.get("/workouts/quick").await;
    assert_eq!(form.status, StatusCode::OK, "{}", form.body);
    assert!(form.body.contains("Trening"), "{}", form.body);

    let res = alice
        .post(
            "/workouts/quick",
            &[
                ("type", "running"),
                ("date", "2026-11-19"),
                ("start", "18:00"),
                ("minutes", "45"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let id = app.count("SELECT MAX(id) FROM time_entries").await;
    let e = entry(&app, id).await;
    assert_eq!(e.project_id, Some(p));
    assert_eq!(e.source, Source::Manual);
    assert_eq!(e.description, "Løping");
    // 18:00 in Oslo is 17:00Z.
    assert_eq!(e.start, utc("2026-11-19T17:00:00Z"));
    assert_eq!(e.end, Some(utc("2026-11-19T17:45:00Z")));
    assert_eq!(e.status, Status::Ok);

    // A name follows the type.
    alice
        .post(
            "/workouts/quick",
            &[
                ("type", "walking"),
                ("date", "2026-11-19"),
                ("start", "20:00"),
                ("minutes", "30"),
                ("name", "Kveldstur"),
            ],
        )
        .await;
    let id = app.count("SELECT MAX(id) FROM time_entries").await;
    assert_eq!(entry(&app, id).await.description, "Gåtur – Kveldstur");
}

#[tokio::test]
async fn quick_log_without_project_asks() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let uid = app
        .count("SELECT id FROM users WHERE username = 'alice'")
        .await;
    let p = project(&app, "Trening").await;
    let fields = [
        ("type", "running"),
        ("date", "2026-11-19"),
        ("start", "18:00"),
        ("minutes", "45"),
    ];
    // No workout project: the form asks for one, and nothing is saved.
    let form = alice.get("/workouts/quick").await;
    assert!(form.body.contains(r#"name="project_id""#), "{}", form.body);
    let res = alice.post("/workouts/quick", &fields).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(
        res.body.contains("Choose the project the workout goes on."),
        "{}",
        res.body
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
    // An unknown project is refused too.
    let mut bad = fields.to_vec();
    bad.push(("project_id", "999"));
    let res = alice.post("/workouts/quick", &bad).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);

    // Picked and kept: the entry goes there, and it is the workout project
    // from now on.
    let pid = p.to_string();
    let mut picked = fields.to_vec();
    picked.push(("project_id", &pid));
    picked.push(("remember", "true"));
    let res = alice.post("/workouts/quick", &picked).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let id = app.count("SELECT MAX(id) FROM time_entries").await;
    assert_eq!(entry(&app, id).await.project_id, Some(p));
    let member = db(&app, move |c| org::member(c, uid)).await.unwrap();
    assert_eq!(member.workout_project_id, Some(p));
    // The change of setting is in the audit log.
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'member'")
            .await,
        1
    );
    // The form no longer asks.
    let form = alice.get("/workouts/quick").await;
    assert!(!form.body.contains(r#"name="project_id""#), "{}", form.body);
}

#[tokio::test]
async fn quick_log_checks_the_form() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let uid = app
        .count("SELECT id FROM users WHERE username = 'alice'")
        .await;
    let p = project(&app, "Trening").await;
    set_workout_project(&app, uid, Some(p)).await;
    let long_name = "x".repeat(201);
    for (field, value) in [
        ("minutes", "0"),
        ("minutes", "1441"),
        ("minutes", "45,5"),
        ("start", "25:00"),
        ("date", "2026-13-01"),
        ("type", ""),
        ("name", long_name.as_str()),
        // Ends tomorrow: a person's entry ends today at the latest.
        ("date", "2026-11-21"),
    ] {
        let mut form = vec![
            ("type", "running"),
            ("date", "2026-11-19"),
            ("start", "18:00"),
            ("minutes", "45"),
        ];
        form.retain(|(k, _)| *k != field);
        form.push((field, value));
        let res = alice.post("/workouts/quick", &form).await;
        assert_eq!(
            res.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{field}={value}: {}",
            res.body
        );
    }
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);

    // A viewer logs nothing.
    let mut viewer = Web::new(&app, "vera", "viewer").await;
    let res = viewer
        .post(
            "/workouts/quick",
            &[
                ("type", "running"),
                ("date", "2026-11-19"),
                ("start", "18:00"),
                ("minutes", "45"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
}

#[tokio::test]
async fn workout_project_counts_toward_target() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let uid = app
        .count("SELECT id FROM users WHERE username = 'alice'")
        .await;
    let p = project(&app, "Trening").await;
    set_workout_project(&app, uid, Some(p)).await;
    alice
        .post(
            "/workouts/quick",
            &[
                ("type", "running"),
                ("date", "2026-11-19"),
                ("start", "18:00"),
                ("minutes", "45"),
            ],
        )
        .await;
    let day = jiff::civil::date(2026, 11, 19);
    let totals = db(&app, move |c| {
        let org = org::org(c, ORG_ID)?;
        punctual_puffin::summary::load_range(c, &org, uid, day, day)
    })
    .await;
    assert_eq!(totals.counted_s, 2700);
    assert_eq!(totals.other_s, 0);
}

// ---------------------------------------------------------------------------
// The webhook and Garmin
// ---------------------------------------------------------------------------

#[tokio::test]
async fn garmin_list_creates_entries() {
    let (app, _) = app().await;
    let (alice, p) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let res = post(&app, &k, &template_body(&pick(&activities(), &[0, 1, 2]))).await;
    assert_eq!(statuses(&res), ["created", "created", "created"]);
    let ids: Vec<i64> = res.json()["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["entry_id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids.len(), 3);
    let made = entries_of(&app, alice).await;
    assert_eq!(made.len(), 3);
    assert!(
        made.iter().all(|e| e.2 == "workout" && e.3 == "ok"),
        "{made:?}"
    );
    let a = entry(&app, ids[0]).await;
    assert_eq!(a.project_id, Some(p));
    assert_eq!(a.start, utc("2026-11-18T21:36:06Z"));
    // elapsedDuration 2716.4 is 2716 s.
    assert_eq!(a.end, Some(utc("2026-11-18T22:21:22Z")));
    assert_eq!(a.description, "Running – Testløp");
    assert!(!a.locked);
    // A workout without a name is described by its type.
    assert_eq!(entry(&app, ids[2]).await.description, "Strength training");
    // The workouts are stored with their five fields only.
    let stored: Vec<(String, String, String, i64, String, String)> = db(&app, |c| {
        let mut stmt = c.prepare(
            "SELECT origin, dedupe_key, external_id, duration_s, activity_type, name
               FROM workouts ORDER BY id",
        )?;
        stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect()
    })
    .await;
    assert_eq!(
        stored[0],
        (
            "garmin".into(),
            "x:garmin:1000000001".into(),
            "1000000001".into(),
            2716,
            "running".into(),
            "Testløp".into()
        )
    );
    // The system made them: no person in the audit rows.
    assert_eq!(
        app.count(
            "SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'entry' AND action = 'create'
               AND actor_user_id IS NULL"
        )
        .await,
        3
    );
}

#[tokio::test]
async fn same_list_twice_is_idempotent() {
    let (app, clock) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let body = template_body(&pick(&activities(), &[0, 1, 2]));
    let first = post(&app, &k, &body).await;
    clock.advance(jiff::SignedDuration::from_mins(5));
    let again = post(&app, &k, &body).await;
    assert_eq!(statuses(&again), ["unchanged", "unchanged", "unchanged"]);
    // The same entry ids come back.
    assert_eq!(
        first.json()["results"][0]["entry_id"],
        again.json()["results"][0]["entry_id"]
    );
    assert_eq!(entries_of(&app, alice).await.len(), 3);
    assert_eq!(app.count("SELECT COUNT(*) FROM workouts").await, 3);
    // Seen again: last_seen_at moves, nothing else.
    assert_eq!(
        app.count("SELECT COUNT(*) FROM workouts WHERE last_seen_at = '2026-11-20T12:05:00Z'")
            .await,
        3
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'entry'")
            .await,
        3
    );
}

#[tokio::test]
async fn overlapping_lists_do_not_duplicate() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let list = activities();
    post(&app, &k, &template_body(&pick(&list, &[0, 1, 2]))).await;
    let res = post(&app, &k, &template_body(&pick(&list, &[1, 2, 3]))).await;
    assert_eq!(statuses(&res), ["unchanged", "unchanged", "created"]);
    assert_eq!(entries_of(&app, alice).await.len(), 4);
}

#[tokio::test]
async fn activity_dropped_from_list_is_kept() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let list = activities();
    post(&app, &k, &template_body(&pick(&list, &[0, 1, 2]))).await;
    post(&app, &k, &template_body(&pick(&list, &[1, 2, 3]))).await;
    let res = post(&app, &k, &template_body(&pick(&list, &[2, 3]))).await;
    assert_eq!(statuses(&res), ["unchanged", "unchanged"]);
    assert_eq!(entries_of(&app, alice).await.len(), 4);
    assert!(garmin_entry(&app, "1000000001").await.is_some());
    assert!(garmin_entry(&app, "1000000002").await.is_some());
}

#[tokio::test]
async fn changed_duration_updates() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let mut list = pick(&activities(), &[0]);
    post(&app, &k, &template_body(&list)).await;
    list[0]["elapsedDuration"] = json!(3000.0);
    let res = post(&app, &k, &template_body(&list)).await;
    assert_eq!(statuses(&res), ["updated"]);
    let id = garmin_entry(&app, "1000000001").await.unwrap();
    let e = entry(&app, id).await;
    assert_eq!(e.end.unwrap().as_second() - e.start.as_second(), 3000);
    assert_eq!(e.status, Status::Ok);
    assert!(!e.locked);
    assert_eq!(app.count("SELECT duration_s FROM workouts").await, 3000);
    // A renamed workout: the description made from the name follows.
    list[0]["activityName"] = json!("Testløp to");
    list[0]["elapsedDuration"] = json!(3100.0);
    let res = post(&app, &k, &template_body(&list)).await;
    assert_eq!(statuses(&res), ["updated"]);
    assert_eq!(entry(&app, id).await.description, "Running – Testløp to");
}

#[tokio::test]
async fn changed_after_person_edit_needs_review() {
    let (app, _) = app().await;
    let (alice, p) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let mut list = pick(&activities(), &[0]);
    post(&app, &k, &template_body(&list)).await;
    let id = garmin_entry(&app, "1000000001").await.unwrap();
    // The person moves the end: the entry is theirs now.
    let edited_end = utc("2026-11-18T22:30:00Z");
    db(&app, move |c| {
        let input = EntryInput {
            project_id: Some(p),
            description: "Løping".into(),
            start: utc("2026-11-18T21:36:06Z"),
            end: Some(edited_end),
            tag_ids: Vec::new(),
        };
        entries::update(c, now(), Actor::User(alice), ORG_ID, id, &input)
            .map_err(|e| rusqlite::Error::InvalidParameterName(e.to_string()))
    })
    .await;
    assert!(entry(&app, id).await.locked);

    list[0]["elapsedDuration"] = json!(3000.0);
    let res = post(&app, &k, &template_body(&list)).await;
    assert_eq!(statuses(&res), ["kept_edited"]);
    let e = entry(&app, id).await;
    assert_eq!(e.end, Some(edited_end));
    assert_eq!(e.description, "Løping");
    assert_eq!(e.status, Status::NeedsReview);
    assert_eq!(e.review_reason, Some(ReviewReason::WorkoutChanged));
    // The same list again asks nothing new.
    let res = post(&app, &k, &template_body(&list)).await;
    assert_eq!(statuses(&res), ["unchanged"]);
    assert_eq!(
        app.count(
            "SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'entry' AND action = 'flag'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn deleted_by_person_not_recreated() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let body = template_body(&pick(&activities(), &[0, 1]));
    post(&app, &k, &body).await;
    let id = garmin_entry(&app, "1000000001").await.unwrap();
    db(&app, move |c| {
        entries::delete(c, now(), Actor::User(alice), ORG_ID, id)
            .map_err(|e| rusqlite::Error::InvalidParameterName(e.to_string()))
    })
    .await;
    let res = post(&app, &k, &body).await;
    assert_eq!(statuses(&res), ["dismissed", "unchanged"]);
    assert_eq!(entries_of(&app, alice).await.len(), 1);
    assert_eq!(
        app.count("SELECT dismissed FROM workouts WHERE external_id = '1000000001'")
            .await,
        1
    );
    // A changed copy of it is not made either.
    let mut list = pick(&activities(), &[0]);
    list[0]["elapsedDuration"] = json!(3000.0);
    let res = post(&app, &k, &template_body(&list)).await;
    assert_eq!(statuses(&res), ["dismissed"]);
    assert_eq!(entries_of(&app, alice).await.len(), 1);
}

#[tokio::test]
async fn utc_start_shown_in_oslo() {
    let (app, _) = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = app
        .count("SELECT id FROM users WHERE username = 'alice'")
        .await;
    let p = project(&app, "Trening").await;
    set_workout_project(&app, alice, Some(p)).await;
    let k = key(&app, alice, HookKind::Workout).await;
    let body = json!({ "source": "garmin", "workouts": [{
        "external_id": "1000000001", "start": "2026-11-18T21:36:06+00:00",
        "duration_s": 2716, "type": "running", "name": "Testløp" }] });
    assert_eq!(statuses(&post(&app, &k, &body).await), ["created"]);
    let week = web.get("/entries?week=2026-W47").await;
    assert_eq!(week.status, StatusCode::OK, "{}", week.body);
    assert!(week.body.contains("22:36"), "{}", week.body);
}

#[tokio::test]
async fn elapsed_preferred_duration_fallback() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    // a has both (elapsedDuration 2716.4 wins over duration 2650.1); d has
    // only duration (2400.6).
    let res = post(&app, &k, &template_body(&pick(&activities(), &[0, 3]))).await;
    assert_eq!(statuses(&res), ["created", "created"]);
    assert_eq!(
        app.count("SELECT duration_s FROM workouts WHERE external_id = '1000000001'")
            .await,
        2716
    );
    assert_eq!(
        app.count("SELECT duration_s FROM workouts WHERE external_id = '1000000004'")
            .await,
        2401
    );
    // The server rounds a decimal length itself, too.
    let body = json!({ "source": "other", "workouts": [{
        "start": "2026-11-19T10:00:00Z", "duration_s": 1799.5, "type": "yoga" }] });
    assert_eq!(statuses(&post(&app, &k, &body).await), ["created"]);
    assert_eq!(
        app.count("SELECT duration_s FROM workouts WHERE activity_type = 'yoga'")
            .await,
        1800
    );
}

#[tokio::test]
async fn type_label_maps_and_falls_back() {
    punctual_puffin::install();
    let nb = Lang::from_code("nb").unwrap();
    assert_eq!(types::type_label_in(nb, "running"), "Løping");
    assert_eq!(types::type_label_in(Lang::EN, "running"), "Running");
    assert_eq!(types::type_label_in(nb, "kitesurfing"), "kitesurfing");
    // Garmin's own keys.
    assert_eq!(
        types::type_label_in(nb, "indoor_cardio"),
        "Kondisjon, innendørs"
    );
    assert_eq!(
        types::type_label_in(Lang::EN, "skate_skiing_ws"),
        "Skate skiing"
    );
    assert_eq!(
        types::type_label_in(nb, "lap_swimming"),
        "Svømming, basseng"
    );
    // Through the webhook: the entry is named in the site's language.
    let (app, _) = app().await;
    set_language(&app, "nb").await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let body = json!({ "source": "garmin", "workouts": [
        { "external_id": "1000000001", "start": "2026-11-18T21:36:06Z", "duration_s": 2716,
          "type": "running", "name": "Testløp" },
        { "external_id": "1000000002", "start": "2026-11-17T16:00:00Z", "duration_s": 1800,
          "type": "kitesurfing", "name": "" } ] });
    assert_eq!(
        statuses(&post(&app, &k, &body).await),
        ["created", "created"]
    );
    let made = entries_of(&app, alice).await;
    assert_eq!(made[0].4, "kitesurfing");
    assert_eq!(made[1].4, "Løping – Testløp");
}

#[tokio::test]
async fn garmin_and_health_same_workout_flagged() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let garmin = json!({ "source": "garmin", "workouts": [{ "external_id": "1000000001",
        "start": "2026-11-19T17:00:00Z", "duration_s": 2700, "type": "running" }] });
    assert_eq!(statuses(&post(&app, &k, &garmin).await), ["created"]);
    let health = json!({ "source": "health", "workouts": [{
        "start": "2026-11-19T17:01:00Z", "duration_s": 2640, "type": "running" }] });
    let res = post(&app, &k, &health).await;
    assert_eq!(statuses(&res), ["possible_duplicate"]);
    let id = res.json()["results"][0]["entry_id"].as_i64().unwrap();
    let e = entry(&app, id).await;
    assert_eq!(e.status, Status::NeedsReview);
    assert_eq!(e.review_reason, Some(ReviewReason::PossibleDuplicate));
    // The first one is left alone.
    let first = garmin_entry(&app, "1000000001").await.unwrap();
    assert_eq!(entry(&app, first).await.status, Status::Ok);
    // A workout that touches another by less than half is fine.
    let later = json!({ "source": "health", "workouts": [{
        "start": "2026-11-19T17:40:00Z", "duration_s": 3600, "type": "cycling" }] });
    assert_eq!(statuses(&post(&app, &k, &later).await), ["created"]);
    // A quick-logged entry on the workout project counts as a workout too.
    let (_, p) = (alice, entry(&app, first).await.project_id.unwrap());
    db(&app, move |c| {
        let input = EntryInput {
            project_id: Some(p),
            description: "Yoga".into(),
            start: utc("2026-11-17T06:00:00Z"),
            end: Some(utc("2026-11-17T07:00:00Z")),
            tag_ids: Vec::new(),
        };
        entries::insert(
            c,
            now(),
            Actor::User(alice),
            ORG_ID,
            alice,
            &input,
            Source::Manual,
        )
        .map_err(|e| rusqlite::Error::InvalidParameterName(e.to_string()))
    })
    .await;
    let garmin_yoga = json!({ "source": "garmin", "workouts": [{ "external_id": "1000000005",
        "start": "2026-11-17T06:02:00Z", "duration_s": 3500, "type": "yoga" }] });
    assert_eq!(
        statuses(&post(&app, &k, &garmin_yoga).await),
        ["possible_duplicate"]
    );
}

#[tokio::test]
async fn health_key_by_start_and_type() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let one = json!({ "source": "health", "workouts": [{
        "start": "2026-11-19T17:00:12+01:00", "duration_s": 2700, "type": "running" }] });
    let two = json!({ "source": "health", "workouts": [{
        "start": "2026-11-19T17:00:48+01:00", "duration_s": 2700, "type": "Running" }] });
    assert_eq!(statuses(&post(&app, &k, &one).await), ["created"]);
    let res = post(&app, &k, &two).await;
    assert_eq!(entries_of(&app, alice).await.len(), 1, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM workouts").await, 1);
    assert_eq!(
        db(&app, |c| c.query_row(
            "SELECT dedupe_key FROM workouts",
            [],
            |r| r.get::<_, String>(0)
        ))
        .await,
        "s:2026-11-19T16:00:00Z|running"
    );
    // The same id from two sources is two workouts: the keys differ.
    let a = json!({ "source": "garmin", "workouts": [{ "external_id": "1000000009",
        "start": "2026-11-15T08:00:00Z", "duration_s": 600, "type": "walking" }] });
    let b = json!({ "source": "other", "workouts": [{ "external_id": "1000000009",
        "start": "2026-11-14T08:00:00Z", "duration_s": 600, "type": "walking" }] });
    assert_eq!(statuses(&post(&app, &k, &a).await), ["created"]);
    assert_eq!(statuses(&post(&app, &k, &b).await), ["created"]);
}

#[tokio::test]
async fn end_instead_of_duration() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let body = json!({ "source": "health", "workouts": [{
        "start": "2026-11-19T18:00:00+01:00", "end": "2026-11-19T18:45:30+01:00",
        "type": "hiit", "name": "Testøkt" }] });
    let res = post(&app, &k, &body).await;
    assert_eq!(statuses(&res), ["created"]);
    assert_eq!(app.count("SELECT duration_s FROM workouts").await, 2730);
    let id = res.json()["results"][0]["entry_id"].as_i64().unwrap();
    let e = entry(&app, id).await;
    assert_eq!(e.start, utc("2026-11-19T17:00:00Z"));
    assert_eq!(e.end, Some(utc("2026-11-19T17:45:30Z")));
}

#[tokio::test]
async fn coordinates_and_fitness_never_stored() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    // The raw Garmin fields, sent as they are: the server reads its five
    // fields and drops the rest.
    let mut raw = activities()[0].clone();
    raw["external_id"] = json!("1000000001");
    raw["start"] = raw["startTime"].clone();
    raw["duration_s"] = json!(2716);
    raw["type"] = json!("running");
    raw["name"] = json!("Testløp");
    raw["polyline"] = json!([[12.345678, 98.765432], [12.346789, 98.764321]]);
    let body = json!({ "source": "garmin", "workouts": [raw],
        "latitude": 12.345678, "heartRate": 143.217 });
    assert_eq!(statuses(&post(&app, &k, &body).await), ["created"]);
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
                        rusqlite::types::Value::Integer(n) => n.to_string(),
                        rusqlite::types::Value::Blob(b) => String::from_utf8_lossy(&b).into(),
                        _ => continue,
                    };
                    for marker in [
                        "12.345", "98.765", "143.217", "171.389", "7012.5", "olyline",
                    ] {
                        if text.contains(marker) {
                            found.push(format!("{t}: {text}"));
                        }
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
async fn too_old_rejected_per_item() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let body = json!({ "source": "garmin", "workouts": [
        { "external_id": "1000000001", "start": "2026-10-11T12:00:00Z", "duration_s": 1800,
          "type": "running" },
        { "external_id": "1000000002", "start": "2026-11-19T12:00:00Z", "duration_s": 1800,
          "type": "running" },
        { "external_id": "1000000003", "start": "2026-11-20T12:10:00Z", "duration_s": 1800,
          "type": "running" },
        { "external_id": "1000000004", "start": "2026-11-19T14:00:00Z", "duration_s": 30,
          "type": "running" },
        { "external_id": "1000000005", "start": "not a time", "duration_s": 1800,
          "type": "running" },
        { "external_id": "1000000006", "start": "2026-11-19T15:00:00Z", "type": "running" },
        { "external_id": [1], "start": "2026-11-19T16:00:00Z", "duration_s": 1800,
          "type": "running" },
        "not a workout",
        { "external_id": "1000000007", "start": "2026-11-19T17:00:00Z", "duration_s": 1800,
          "type": "x".repeat(61) } ] });
    let res = post(&app, &k, &body).await;
    assert_eq!(
        statuses(&res),
        [
            "too_old",
            "created",
            "in_future",
            "invalid",
            "invalid",
            "invalid",
            "invalid",
            "invalid",
            "invalid"
        ]
    );
    assert_eq!(entries_of(&app, alice).await.len(), 1);
    assert_eq!(app.count("SELECT COUNT(*) FROM workouts").await, 1);
}

/// A workout that would end after now has not happened yet: it is refused
/// as `in_future`, even when it starts in the past, and makes no entry.
#[tokio::test]
async fn a_workout_ending_in_the_future_is_refused() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let body = json!({ "source": "garmin", "workouts": [
        { "external_id": "1000000001", "start": "2026-11-20T12:00:00Z", "duration_s": 86400,
          "type": "running" },
        { "external_id": "1000000002", "start": "2026-11-20T11:00:00Z", "duration_s": 3901,
          "type": "running" },
        { "external_id": "1000000003", "start": "2026-11-20T11:00:00Z", "duration_s": 3900,
          "type": "running" } ] });
    let res = post(&app, &k, &body).await;
    assert_eq!(statuses(&res), ["in_future", "in_future", "created"]);
    assert_eq!(entries_of(&app, alice).await.len(), 1);
    assert_eq!(app.count("SELECT COUNT(*) FROM workouts").await, 1);
}

#[tokio::test]
async fn zone_key_cannot_post_workouts() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let zone_key = key(&app, alice, HookKind::Zone).await;
    let body = template_body(&pick(&activities(), &[0]));
    let res = post(&app, &zone_key, &body).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{}", res.body);
    assert_eq!(code_of(&res), "unauthorized");
    // And a workout key cannot post zone events.
    let workout_key = key(&app, alice, HookKind::Workout).await;
    let res = app
        .send(
            Request::post("/api/hooks/ha")
                .header(header::AUTHORIZATION, format!("Bearer {workout_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"zone":"pz_x","event":"enter"}"#))
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    // A revoked workout key stops working.
    let id = db(&app, move |c| keys::list(c, alice))
        .await
        .into_iter()
        .find(|k| k.kind == HookKind::Workout)
        .unwrap()
        .id;
    db(&app, move |c| {
        keys::revoke(c, now(), Actor::User(alice), alice, id)
    })
    .await;
    let res = post(&app, &workout_key, &body).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
}

#[tokio::test]
async fn garmin_snippet_matches_fixture() {
    let got = workouts::ha::garmin_snippet(
        "https://puffin.example.com/",
        "alice",
        "sensor.alice_garmin_last_activities",
        true,
    );
    let want = include_str!("fixtures/ha_garmin_snippet.yaml").replace("\r\n", "\n");
    assert_eq!(got.text(), want);
    assert_eq!(got.file, "packages/punctual_puffin_workouts_alice.yaml");
    // The package is valid YAML with its rest_command and automation.
    let package: serde_norway::Value = serde_norway::from_str(&got.package).unwrap();
    let payload = package["rest_command"]["punctual_puffin_workouts_alice"]["payload"]
        .as_str()
        .unwrap();
    assert!(payload.contains("a.get('elapsedDuration')"), "{payload}");
    assert!(
        payload.contains("\"name\": a.get('activityName') or ''"),
        "{payload}"
    );
    // The call is tried again while Puffin cannot be reached (a restart):
    // at most five tries, 30 seconds apart. Resending the list is harmless.
    let actions = &package["automation"][0]["actions"];
    let repeat = &actions[0]["repeat"];
    assert_eq!(repeat["count"].as_u64(), Some(5));
    let call = &repeat["sequence"][0];
    assert_eq!(
        call["action"].as_str(),
        Some("rest_command.punctual_puffin_workouts_alice")
    );
    assert_eq!(call["continue_on_error"].as_bool(), Some(true));
    let answer = call["response_variable"].as_str().unwrap();
    let took = repeat["sequence"][1]["if"][0].as_str().unwrap();
    assert!(took.contains(&format!("{answer}.status < 400")), "{took}");
    let refused = &repeat["sequence"][2];
    let cond = refused["if"][0].as_str().unwrap();
    assert!(
        cond.contains(&format!("{answer}.content is mapping")),
        "{cond}"
    );
    assert_eq!(refused["then"][0]["error"].as_bool(), Some(true));
    assert_eq!(repeat["sequence"][3]["then"][0]["delay"].as_u64(), Some(30));
    assert_eq!(actions[1]["error"].as_bool(), Some(true));
    // Without names, the template sends no name at all.
    let nameless = workouts::ha::garmin_snippet(
        "https://puffin.example.com/",
        "alice",
        "sensor.alice_garmin_last_activities",
        false,
    );
    let package: serde_norway::Value = serde_norway::from_str(&nameless.package).unwrap();
    let payload = package["rest_command"]["punctual_puffin_workouts_alice"]["payload"]
        .as_str()
        .unwrap();
    assert!(
        !payload.contains("\"name\"") && !payload.contains("activityName"),
        "{payload}"
    );
}

// ---------------------------------------------------------------------------
// More on the webhook
// ---------------------------------------------------------------------------

#[tokio::test]
async fn no_workout_project_is_409() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let body = template_body(&pick(&activities(), &[0]));
    let res = post(&app, &k, &body).await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.body);
    assert_eq!(code_of(&res), "no_workout_project");
    // An archived workout project is no project either.
    let p = project(&app, "Trening").await;
    set_workout_project(&app, alice, Some(p)).await;
    app.exec(format!("UPDATE projects SET archived = 1 WHERE id = {p}"))
        .await;
    let res = post(&app, &k, &body).await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM workouts").await, 0);
    app.exec(format!("UPDATE projects SET archived = 0 WHERE id = {p}"))
        .await;
    assert_eq!(statuses(&post(&app, &k, &body).await), ["created"]);
}

#[tokio::test]
async fn one_workout_without_a_list_is_taken() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let body = json!({ "external_id": 1000000001_u64, "start": "2026-11-19T17:00:00Z",
        "duration_s": 1800, "type": "running", "name": null });
    assert_eq!(statuses(&post(&app, &k, &body).await), ["created"]);
    assert_eq!(
        db(&app, |c| c.query_row(
            "SELECT origin || ' ' || dedupe_key FROM workouts",
            [],
            |r| r.get::<_, String>(0)
        ))
        .await,
        "other x:other:1000000001"
    );
    // An empty list is fine and does nothing.
    let res = post(&app, &k, &json!({ "source": "garmin", "workouts": [] })).await;
    assert!(statuses(&res).is_empty());
}

#[tokio::test]
async fn bad_requests_are_refused() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let one = json!({ "start": "2026-11-19T17:00:00Z", "duration_s": 1800, "type": "running" });
    let many: Vec<Value> = (0..51).map(|_| one.clone()).collect();
    for body in [
        "not json".to_string(),
        "[1, 2]".to_string(),
        json!({ "source": "strava", "workouts": [one] }).to_string(),
        json!({ "source": 1, "workouts": [one] }).to_string(),
        json!({ "source": "garmin", "workouts": one }).to_string(),
        json!({ "source": "garmin", "workouts": many }).to_string(),
        json!({ "source": "garmin", "workouts": [one], "pad": "y".repeat(33 * 1024) }).to_string(),
    ] {
        let res = post_raw(&app, &k, body.clone(), "application/json").await;
        assert_eq!(
            res.status,
            StatusCode::BAD_REQUEST,
            "{body:.80}: {}",
            res.body
        );
        assert_eq!(code_of(&res), "bad_request");
    }
    // Not JSON by its type.
    let res = post_raw(&app, &k, one.to_string(), "text/plain").await;
    assert_eq!(res.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    // A charset is fine.
    let res = post_raw(&app, &k, one.to_string(), "application/json; charset=utf-8").await;
    assert_eq!(statuses(&res), ["created"]);
    // No key, a malformed key.
    for auth in ["", "Bearer nope"] {
        let mut req =
            Request::post("/api/hooks/workout").header(header::CONTENT_TYPE, "application/json");
        if !auth.is_empty() {
            req = req.header(header::AUTHORIZATION, auth);
        }
        let res = app
            .send(req.body(Body::from(one.to_string())).unwrap())
            .await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn rate_limited() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    let body = json!({ "source": "garmin", "workouts": [] });
    for i in 0..60 {
        let res = post(&app, &k, &body).await;
        assert_eq!(res.status, StatusCode::OK, "call {i}: {}", res.body);
    }
    let res = post(&app, &k, &body).await;
    assert_eq!(res.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(!res.header("retry-after").is_empty());
}

#[tokio::test]
async fn two_people_keep_their_own_workouts() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let (bob, _) = person(&app, "bob").await;
    let ka = key(&app, alice, HookKind::Workout).await;
    let kb = key(&app, bob, HookKind::Workout).await;
    let body = template_body(&pick(&activities(), &[0]));
    assert_eq!(statuses(&post(&app, &ka, &body).await), ["created"]);
    // The same Garmin id from another person is that person's own workout.
    assert_eq!(statuses(&post(&app, &kb, &body).await), ["created"]);
    assert_eq!(entries_of(&app, alice).await.len(), 1);
    assert_eq!(entries_of(&app, bob).await.len(), 1);
    // Their recipes use their own names in one Home Assistant.
    let a = workouts::ha::garmin_snippet("https://p.example", "alice", "sensor.alice_garmin", true);
    let b = workouts::ha::garmin_snippet("https://p.example", "bob", "sensor.bob_garmin", true);
    let (na, nb) = (ha_names(&a), ha_names(&b));
    assert_eq!(
        na,
        [
            "file packages/punctual_puffin_workouts_alice.yaml",
            "secret puffin_workout_key_alice",
            "rest_command punctual_puffin_workouts_alice",
            "id punctual_puffin_workouts_alice",
        ]
    );
    for n in &na {
        assert!(!nb.contains(n), "{n} is in both recipes");
    }
    assert!(!b.text().contains("alice"), "{}", b.text());
    // Nor do they meet a zone recipe's names in the same Home Assistant.
    let zone = punctual_puffin::zones::Zone {
        id: 1,
        org_id: 1,
        user_id: alice,
        public_id: "pz_AAAAAAAAAAAAAAAA".into(),
        name: "Office".into(),
        project_id: None,
        enter_delay_s: 180,
        leave_grace_s: 600,
        max_open_h: 12,
        close_at_midnight: true,
        active: true,
        active_since: now(),
        tag_ids: Vec::new(),
    };
    let z = punctual_puffin::zones::ha::snippet(
        "https://p.example",
        &zone,
        "alice",
        "person.alice",
        "zone.office",
    );
    for n in ha_names(&z) {
        assert!(!na.contains(&n), "{n} is in a zone and a workout recipe");
    }
}

/// The names a recipe puts into Home Assistant, read from its package as
/// YAML: the file, the secret, each `rest_command` and each automation id.
fn ha_names(r: &punctual_puffin::hooks::recipe::Recipe) -> Vec<String> {
    let package: serde_norway::Value =
        serde_norway::from_str(&r.package).unwrap_or_else(|e| panic!("{e}: {}", r.package));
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
async fn an_unexpected_error_fails_only_its_workout() {
    let (app, _) = app().await;
    let (alice, _) = person(&app, "alice").await;
    let k = key(&app, alice, HookKind::Workout).await;
    // The database refuses one workout.
    app.exec(
        "CREATE TRIGGER t15_refuse BEFORE INSERT ON workouts
          WHEN NEW.external_id = '1000000002'
         BEGIN SELECT RAISE(ABORT, 'refused'); END"
            .into(),
    )
    .await;
    let res = post(&app, &k, &template_body(&pick(&activities(), &[0, 1, 2]))).await;
    assert_eq!(statuses(&res), ["created", "invalid", "created"]);
    // Its entry is undone with it; the others stand.
    assert_eq!(entries_of(&app, alice).await.len(), 2);
    assert_eq!(app.count("SELECT COUNT(*) FROM workouts").await, 2);
}

#[tokio::test]
async fn a_viewers_keys_are_read_only() {
    let (app, _) = app().await;
    let (alice, p) = person(&app, "alice").await;
    let wk = key(&app, alice, HookKind::Workout).await;
    let zk = key(&app, alice, HookKind::Zone).await;
    let zone = db(&app, move |c| {
        let input = punctual_puffin::zones::ZoneInput {
            project_id: Some(p),
            ..punctual_puffin::zones::ZoneInput::new("Office")
        };
        let id = punctual_puffin::zones::insert(c, now(), Actor::User(alice), alice, &input)
            .expect("the zone is saved");
        Ok(punctual_puffin::zones::get(c, id)?.unwrap())
    })
    .await;
    // Alice becomes a viewer: her keys still say who she is, but write
    // nothing.
    app.exec(format!(
        "UPDATE users SET role = 'viewer' WHERE id = {alice}"
    ))
    .await;
    let res = post(&app, &wk, &template_body(&pick(&activities(), &[0]))).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    assert_eq!(code_of(&res), "read_only");
    let event = json!({ "zone": zone.public_id, "event": "enter", "at": "2026-11-20T11:00:00Z" });
    let res = app
        .send(
            Request::post("/api/hooks/ha")
                .header(header::AUTHORIZATION, format!("Bearer {zk}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(event.to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    assert_eq!(code_of(&res), "read_only");
    assert_eq!(app.count("SELECT COUNT(*) FROM workouts").await, 0);
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_events").await, 0);
    // As an editor again, both work.
    app.exec(format!(
        "UPDATE users SET role = 'editor' WHERE id = {alice}"
    ))
    .await;
    let res = post(&app, &wk, &template_body(&pick(&activities(), &[0]))).await;
    assert_eq!(statuses(&res), ["created"]);
}

// ---------------------------------------------------------------------------
// Pages around the recipe
// ---------------------------------------------------------------------------

#[tokio::test]
async fn recipe_page_fills_in_the_sensor() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    // The Me page links to it.
    let me = alice.get("/settings/me").await;
    assert!(me.body.contains("/settings/me/workouts"), "{}", me.body);
    let page = alice.get("/settings/me/workouts").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.body.contains("puffin_workout_key_alice"),
        "{}",
        page.body
    );
    assert!(!page.body.contains("rest_command:"), "{}", page.body);
    let bad = alice.get("/settings/me/workouts?sensor=person.alice").await;
    assert!(!bad.body.contains("rest_command:"), "{}", bad.body);
    assert!(bad.body.contains("is-invalid"), "{}", bad.body);
    let good = alice
        .get("/settings/me/workouts?sensor=sensor.alice_garmin_last_activities")
        .await;
    assert_eq!(good.status, StatusCode::OK);
    assert!(good.body.contains("rest_command:"), "{}", good.body);
    assert!(
        good.body.contains("punctual_puffin_workouts_alice"),
        "{}",
        good.body
    );
    assert!(good.body.contains("/api/hooks/workout"), "{}", good.body);
    assert!(
        good.body
            .contains("packages/punctual_puffin_workouts_alice.yaml"),
        "{}",
        good.body
    );
    assert!(
        good.body.contains("packages: !include_dir_named packages"),
        "{}",
        good.body
    );
    assert!(good.body.contains("activityName"), "{}", good.body);
    // Unticked, the names are left out.
    let nameless = alice
        .get("/settings/me/workouts?sensor=sensor.alice_garmin_last_activities&with_name=0")
        .await;
    assert!(nameless.body.contains("rest_command:"), "{}", nameless.body);
    assert!(!nameless.body.contains("activityName"), "{}", nameless.body);
    let ticked = alice
        .get("/settings/me/workouts?sensor=sensor.alice_garmin_last_activities&with_name=0&with_name=1")
        .await;
    assert!(ticked.body.contains("activityName"), "{}", ticked.body);
    // The Keys page names a workout key's secret line after its kind.
    let res = alice.post("/settings/keys", &[("kind", "workout")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let keys = alice.get("/settings/keys").await;
    assert!(
        keys.body.contains("puffin_workout_key_alice: "),
        "{}",
        keys.body
    );
    // In Norwegian too.
    set_language(&app, "nb").await;
    let nb = alice.get("/settings/me/workouts").await;
    assert!(nb.body.contains("Trening fra Garmin"), "{}", nb.body);
    let quick = alice.get("/workouts/quick").await;
    assert!(quick.body.contains("Løping"), "{}", quick.body);
}

#[tokio::test]
async fn a_garmin_workout_lands_in_the_persons_org() {
    let (app, _) = app().await;
    // alice and her project are in the first organisation, bob and his
    // training project in a second.
    let (alice, _) = person(&app, "alice").await;
    let bob = add_user(&app, "bob", "editor").await;
    let second = add_org(&app, "Andre").await;
    put_in_org(&app, bob, second, false).await;
    let trening = db(&app, move |c| {
        c.execute(
            "INSERT INTO projects (org_id, name) VALUES (?1, 'Trening')",
            params![second],
        )?;
        Ok(c.last_insert_rowid())
    })
    .await;
    set_workout_project(&app, bob, Some(trening)).await;
    let k = key(&app, bob, HookKind::Workout).await;
    let res = post(&app, &k, &template_body(&pick(&activities(), &[0]))).await;
    assert_eq!(statuses(&res), ["created"]);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE source = 'workout'")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT org_id FROM time_entries WHERE source = 'workout'")
            .await,
        second
    );
    assert_eq!(
        app.count("SELECT project_id FROM time_entries WHERE source = 'workout'")
            .await,
        trening
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'entry'")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE org_id <> 1 AND subject_kind = 'entry'")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT org_id FROM audit_log WHERE subject_kind = 'entry'")
            .await,
        second
    );
    // Nothing went to alice's organisation.
    assert!(entries_of(&app, alice).await.is_empty());
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE org_id = 1")
            .await,
        0
    );
}
