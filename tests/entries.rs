//! Time entries: manual entries, the timer, breaks, quick start, the Today
//! and week pages, and who may see what.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::{App, Web};
use jiff::{SignedDuration, Timestamp};
use punctual_puffin::audit::{Actor, Subject, for_subject};
use punctual_puffin::clock::{Clock as _, ManualClock};
use punctual_puffin::db::{ReviewReason, Source, Status};
use punctual_puffin::entries::breaks::{
    add_break, breaks_for, delete_break, end_break, start_break,
};
use punctual_puffin::entries::timer::{close_stale, start_timer, stop_timer};
use punctual_puffin::entries::{
    self, Entry, EntryError, EntryInput, get, insert, list_range, running, update,
};
use punctual_puffin::org::{self, ORG_ID};
use punctual_puffin::period::{BreakError, BreakSpan};
use punctual_puffin::projects::{self, ProjectInput};
use rusqlite::Connection;

fn at(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Friday 11 December 2026, 10:00 in Oslo.
fn t0() -> Timestamp {
    at("2026-12-11T09:00:00Z")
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

async fn entry(app: &App, id: i64) -> Option<Entry> {
    db(app, move |c| get(c, ORG_ID, id)).await
}

async fn last_entry(app: &App) -> Entry {
    let id = app
        .count("SELECT COALESCE(MAX(id), 0) FROM time_entries")
        .await;
    entry(app, id).await.expect("an entry")
}

async fn project(app: &App, name: &'static str) -> i64 {
    db(app, move |c| {
        Ok(projects::insert(
            c,
            t0(),
            Actor::System,
            ORG_ID,
            &ProjectInput {
                name: name.into(),
                color: "teal".into(),
                client_id: None,
                counts_toward_target: true,
            },
        )
        .unwrap())
    })
    .await
}

fn manual(start: &str, end: &str) -> EntryInput {
    EntryInput {
        project_id: None,
        description: String::new(),
        start: at(start),
        end: Some(at(end)),
        tag_ids: Vec::new(),
    }
}

async fn clocked() -> (Arc<ManualClock>, App) {
    let clock = Arc::new(ManualClock::new(t0()));
    let app = App::with_clock(clock.clone()).await;
    (clock, app)
}

// ---------------------------------------------------------------------------
// The plan's tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn manual_entry_with_duration() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice
        .post(
            "/entries/new",
            &[
                ("date", "2026-12-11"),
                ("start", "08:00"),
                ("duration", "7:30"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/entries?week=2026-W50");
    let e = last_entry(&app).await;
    assert_eq!(e.start, at("2026-12-11T07:00:00Z"));
    assert_eq!(e.end, Some(at("2026-12-11T14:30:00Z")));
    assert_eq!(e.source, Source::Manual);
    assert_eq!(e.status, Status::Ok);
    assert_eq!(e.user_id, uid(&app, "alice").await);
    // A decimal duration works too.
    alice
        .post(
            "/entries/new",
            &[
                ("date", "2026-12-10"),
                ("start", "08:00"),
                ("duration", "7,5"),
            ],
        )
        .await;
    let e = last_entry(&app).await;
    assert_eq!(e.end, Some(at("2026-12-10T14:30:00Z")));
}

#[tokio::test]
async fn entry_times_are_local() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice
        .post(
            "/entries/new",
            &[("date", "2026-12-11"), ("start", "08:00"), ("end", "16:00")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let stored: (String, String) = db(&app, |c| {
        c.query_row(
            "SELECT start_at, end_at FROM time_entries ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    })
    .await;
    assert_eq!(
        stored,
        (
            "2026-12-11T07:00:00Z".to_string(),
            "2026-12-11T15:00:00Z".to_string()
        )
    );
    // Summer time: two hours ahead of UTC.
    alice
        .post(
            "/entries/new",
            &[("date", "2026-06-15"), ("start", "08:00"), ("end", "09:00")],
        )
        .await;
    assert_eq!(last_entry(&app).await.start, at("2026-06-15T06:00:00Z"));
    // An end on the next day, with the end date.
    let res = alice
        .post(
            "/entries/new",
            &[
                ("date", "2026-12-11"),
                ("start", "22:00"),
                ("end_date", "2026-12-12"),
                ("end", "02:00"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let e = last_entry(&app).await;
    assert_eq!(
        (e.start, e.end),
        (at("2026-12-11T21:00:00Z"), Some(at("2026-12-12T01:00:00Z")))
    );
}

#[tokio::test]
async fn end_before_start_rejected() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    for form in [
        [("date", "2026-12-11"), ("start", "08:00"), ("end", "07:00")],
        // The same minute: no length (ruling M4: a message, never a 500).
        [("date", "2026-12-11"), ("start", "08:00"), ("end", "08:00")],
        [
            ("date", "2026-12-11"),
            ("start", "08:00"),
            ("duration", "0:00"),
        ],
    ] {
        let res = alice.post("/entries/new", &form).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{form:?}");
        assert!(
            res.body.contains("The end must be after the start."),
            "{}",
            res.body
        );
    }
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
    // The form keeps what was typed.
    let res = alice
        .post(
            "/entries/new",
            &[
                ("date", "2026-12-11"),
                ("start", "08:00"),
                ("end", "07:00"),
                ("description", "Rapport"),
            ],
        )
        .await;
    assert!(res.body.contains(r#"value="Rapport""#), "{}", res.body);
    assert!(res.body.contains(r#"value="07:00""#), "{}", res.body);
}

#[tokio::test]
async fn longer_than_24h_rejected() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    for form in [
        vec![
            ("date", "2026-12-11"),
            ("start", "08:00"),
            ("duration", "25:00"),
        ],
        vec![
            ("date", "2026-12-11"),
            ("start", "08:00"),
            ("end_date", "2026-12-12"),
            ("end", "08:01"),
        ],
    ] {
        let res = alice.post("/entries/new", &form).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{form:?}");
        assert!(res.body.contains("at most 24 hours"), "{}", res.body);
    }
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
    // Exactly 24 hours is fine.
    let res = alice
        .post(
            "/entries/new",
            &[
                ("date", "2026-12-11"),
                ("start", "08:00"),
                ("duration", "24:00"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
}

#[tokio::test]
async fn quick_start_pinned_project() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    let home = project(&app, "Hjemmearbeid").await;
    db(&app, move |c| {
        projects::pin(c, ORG_ID, alice_id, home, true).unwrap();
        Ok(())
    })
    .await;
    let page = alice.get("/").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let quick = &page.body[page.body.find(r#"id="quick-start""#).unwrap()..];
    assert!(
        quick.contains(&format!(r#"name="project_id" value="{home}""#)),
        "{}",
        page.body
    );
    assert!(quick.contains("Hjemmearbeid"));
    assert!(page.body.contains("Start without a project"));
    // The buttons are big enough for a thumb.
    assert!(quick.contains("btn-lg"), "{}", page.body);

    let res = alice
        .post("/timer/start", &[("project_id", &home.to_string())])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/");
    let run = db(&app, move |c| running(c, ORG_ID, alice_id))
        .await
        .unwrap();
    assert_eq!(run.project_id, Some(home));
    assert_eq!(run.source, Source::Timer);
    assert_eq!(run.end, None);
    // Today shows it running, with Stop and Pause.
    let page = alice.get("/").await;
    assert!(
        page.body.contains(r#"action="/timer/stop""#),
        "{}",
        page.body
    );
    assert!(page.body.contains(r#"action="/timer/break""#));
    // Without a project.
    let res = alice.post("/timer/start", &[]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    let run = db(&app, move |c| running(c, ORG_ID, alice_id))
        .await
        .unwrap();
    assert_eq!(run.project_id, None);
}

#[tokio::test]
async fn second_timer_stops_first_and_flags() {
    let (clock, app) = clocked().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let a = project(&app, "Praksis").await;
    let b = project(&app, "Kurs").await;
    alice
        .post("/timer/start", &[("project_id", &a.to_string())])
        .await;
    let first = last_entry(&app).await;
    clock.advance(SignedDuration::from_hours(1));
    alice
        .post("/timer/start", &[("project_id", &b.to_string())])
        .await;
    let first = entry(&app, first.id).await.unwrap();
    assert_eq!(first.end, Some(at("2026-12-11T10:00:00Z")));
    assert_eq!(first.status, Status::NeedsReview);
    assert_eq!(first.review_reason, Some(ReviewReason::StoppedByOther));
    assert!(first.locked);
    let second = last_entry(&app).await;
    assert_eq!(second.project_id, Some(b));
    assert_eq!(second.end, None);
    assert_eq!(second.start, at("2026-12-11T10:00:00Z"));
    let log = db(&app, move |c| for_subject(c, Subject::Entry(first.id))).await;
    assert_eq!(
        log.iter().map(|r| r.action.as_str()).collect::<Vec<_>>(),
        ["create", "stop"]
    );
}

#[tokio::test]
async fn stop_timer_closes_open_break() {
    let (clock, app) = clocked().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    alice.post("/timer/start", &[]).await;
    let id = last_entry(&app).await.id;
    clock.advance(SignedDuration::from_hours(1));
    let res = alice.post("/timer/break", &[]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let page = alice.get("/").await;
    assert!(page.body.contains("On a break"), "{}", page.body);
    assert!(page.body.contains("Resume"));
    clock.advance(SignedDuration::from_mins(15));
    let res = alice.post("/timer/stop", &[]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let e = entry(&app, id).await.unwrap();
    assert_eq!(e.end, Some(at("2026-12-11T10:15:00Z")));
    assert_eq!(e.status, Status::Ok);
    let breaks = db(&app, move |c| breaks_for(c, ORG_ID, id)).await;
    assert_eq!(breaks.len(), 1);
    assert_eq!(breaks[0].start, Some(at("2026-12-11T10:00:00Z")));
    assert_eq!(breaks[0].end, e.end);
    // One hour net.
    let views = db(&app, move |c| {
        list_range(
            c,
            ORG_ID,
            e.user_id,
            at("2026-12-11T00:00:00Z"),
            at("2026-12-12T00:00:00Z"),
            t0(),
        )
    })
    .await;
    assert_eq!(views[0].net_s, 3600);
}

#[tokio::test]
async fn forgotten_timer_closed_after_12h() {
    // 08:00 in Oslo.
    let clock = Arc::new(ManualClock::new(at("2026-12-11T07:00:00Z")));
    let app = App::with_clock(clock.clone()).await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    alice.post("/timer/start", &[]).await;
    let id = last_entry(&app).await.id;
    // 21:00 in Oslo: past 12 hours.
    clock.set(at("2026-12-11T20:00:00Z"));
    let now = clock.now();
    let closed = db(&app, move |c| close_stale(c, now, ORG_ID, 12)).await;
    assert_eq!(closed, [id]);
    let e = entry(&app, id).await.unwrap();
    // 20:00 in Oslo.
    assert_eq!(e.end, Some(at("2026-12-11T19:00:00Z")));
    assert_eq!(e.status, Status::NeedsReview);
    assert_eq!(e.review_reason, Some(ReviewReason::AutoClosed));
    assert!(!e.locked);
    let log = db(&app, move |c| for_subject(c, Subject::Entry(id))).await;
    let last = log.last().unwrap();
    assert_eq!(last.action, "auto_close");
    assert_eq!(last.actor_user_id, None);
    assert_eq!(last.at, at("2026-12-11T20:00:00Z"));
    // Running again: nothing more to close.
    assert!(
        db(&app, move |c| close_stale(c, now, ORG_ID, 12))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn break_reduces_net() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    alice
        .post(
            "/entries/new",
            &[("date", "2026-12-07"), ("start", "08:00"), ("end", "16:00")],
        )
        .await;
    let id = last_entry(&app).await.id;
    let res = alice
        .post(&format!("/entries/{id}/breaks"), &[("minutes", "30")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), format!("/entries/{id}"));
    let week = alice.get("/entries?week=2026-W50").await;
    assert_eq!(week.status, StatusCode::OK, "{}", week.body);
    assert!(week.body.contains("7,50"), "{}", week.body);
    assert!(!week.body.contains("8,00"), "{}", week.body);
    // A clock break counts the same.
    alice
        .post(
            "/entries/new",
            &[("date", "2026-12-08"), ("start", "08:00"), ("end", "16:00")],
        )
        .await;
    let id2 = last_entry(&app).await.id;
    let res = alice
        .post(
            &format!("/entries/{id2}/breaks"),
            &[("start", "12:00"), ("end", "12:30")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let edit = alice.get(&format!("/entries/{id2}")).await;
    assert!(edit.body.contains("12:00\u{2013}12:30"), "{}", edit.body);
    assert!(edit.body.contains("7,50"), "{}", edit.body);
    let week = alice.get("/entries?week=2026-W50").await;
    // Two days of 7,50 make 15,00 for the week.
    assert!(week.body.contains("15,00"), "{}", week.body);
}

#[tokio::test]
async fn human_edit_locks_automatic_entry() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES (1, {alice_id}, '2026-12-11T07:00:00Z', '2026-12-11T15:00:00Z', 'zone')"
    ))
    .await;
    let id = last_entry(&app).await.id;
    assert!(!entry(&app, id).await.unwrap().locked);
    let edit = alice.get(&format!("/entries/{id}")).await;
    assert_eq!(edit.status, StatusCode::OK, "{}", edit.body);
    assert!(edit.body.contains("Zone"), "{}", edit.body);
    let res = alice
        .post(
            &format!("/entries/{id}"),
            &[
                ("date", "2026-12-11"),
                ("start", "08:00"),
                ("end_date", "2026-12-11"),
                ("end", "15:30"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let e = entry(&app, id).await.unwrap();
    assert!(e.locked);
    assert_eq!(e.end, Some(at("2026-12-11T14:30:00Z")));
    assert_eq!(e.source, Source::Zone);
    assert_eq!(e.updated_by, Some(alice_id));
    // The system changing an entry does not lock it.
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES (1, {alice_id}, '2026-12-10T07:00:00Z', '2026-12-10T15:00:00Z', 'workout')"
    ))
    .await;
    let other = last_entry(&app).await.id;
    db(&app, move |c| {
        update(
            c,
            t0(),
            Actor::System,
            ORG_ID,
            other,
            &manual("2026-12-10T07:00:00Z", "2026-12-10T16:00:00Z"),
        )
        .unwrap();
        Ok(())
    })
    .await;
    assert!(!entry(&app, other).await.unwrap().locked);
    // Adding a break is a change too.
    let res = alice
        .post(&format!("/entries/{other}/breaks"), &[("minutes", "15")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(entry(&app, other).await.unwrap().locked);
}

#[tokio::test]
async fn cannot_see_or_edit_others() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let mut bob = Web::new(&app, "bob", "admin").await;
    alice
        .post(
            "/entries/new",
            &[("date", "2026-12-11"), ("start", "08:00"), ("end", "16:00")],
        )
        .await;
    let id = last_entry(&app).await.id;
    alice
        .post(&format!("/entries/{id}/breaks"), &[("minutes", "30")])
        .await;
    let bid = app.count("SELECT MAX(id) FROM breaks").await;
    let before = entry(&app, id).await.unwrap();

    assert_eq!(
        bob.get(&format!("/entries/{id}")).await.status,
        StatusCode::NOT_FOUND
    );
    let form = [("date", "2026-12-11"), ("start", "09:00"), ("end", "10:00")];
    for (path, body) in [
        (format!("/entries/{id}"), &form[..]),
        (format!("/entries/{id}/delete"), &[][..]),
        (format!("/entries/{id}/breaks"), &[("minutes", "10")][..]),
        (format!("/entries/{id}/breaks/{bid}/delete"), &[][..]),
    ] {
        let res = bob.post(&path, body).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{path}: {}", res.body);
    }
    assert_eq!(entry(&app, id).await.unwrap(), before);
    assert_eq!(app.count("SELECT COUNT(*) FROM breaks").await, 1);
    // Bob's pages do not show it.
    let week = bob.get("/entries?week=2026-W50").await;
    assert!(
        !week.body.contains(&format!("/entries/{id}\"")),
        "{}",
        week.body
    );
    // Bob's timer buttons never touch Alice's timer.
    alice.post("/timer/start", &[]).await;
    bob.post("/timer/stop", &[]).await;
    let alice_id = uid(&app, "alice").await;
    assert!(
        db(&app, move |c| running(c, ORG_ID, alice_id))
            .await
            .is_some()
    );
    // A missing entry is the same 404.
    assert_eq!(
        alice.get("/entries/999999").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn delete_is_audited() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    alice
        .post(
            "/entries/new",
            &[
                ("date", "2026-12-11"),
                ("start", "08:00"),
                ("end", "16:00"),
                ("description", "Rapport"),
            ],
        )
        .await;
    let id = last_entry(&app).await.id;
    alice
        .post(&format!("/entries/{id}/breaks"), &[("minutes", "30")])
        .await;
    let res = alice.post(&format!("/entries/{id}/delete"), &[]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/entries?week=2026-W50");
    assert!(entry(&app, id).await.is_none());
    assert_eq!(app.count("SELECT COUNT(*) FROM breaks").await, 0);
    let log = db(&app, move |c| for_subject(c, Subject::Entry(id))).await;
    let row = log
        .iter()
        .find(|r| r.action == "delete")
        .expect("a delete row");
    let before = row.before.as_ref().unwrap();
    assert_eq!(before["description"], "Rapport");
    assert_eq!(before["start"], "2026-12-11T07:00:00Z");
    assert_eq!(before["breaks"][0]["minutes"], 30);
    assert_eq!(row.after, None);
    assert_eq!(row.actor_user_id, Some(uid(&app, "alice").await));
    assert_eq!(row.subject_user_id, Some(uid(&app, "alice").await));
}

// ---------------------------------------------------------------------------
// The same second (ruling M4): never a 500, never a zero-length row
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stop_in_the_same_second_drops_the_entry() {
    let (clock, app) = clocked().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    clock.set(at("2026-12-11T09:00:00.200Z"));
    alice.post("/timer/start", &[]).await;
    let id = last_entry(&app).await.id;
    clock.set(at("2026-12-11T09:00:00.900Z"));
    let res = alice.post("/timer/stop", &[]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
    let log = db(&app, move |c| for_subject(c, Subject::Entry(id))).await;
    assert_eq!(log.last().unwrap().action, "discard");
    // A start in the same second as another start: only the new one stays.
    alice.post("/timer/start", &[]).await;
    let first = last_entry(&app).await.id;
    let outcome = db(&app, move |c| {
        let alice = c.query_row("SELECT id FROM users WHERE username = 'alice'", [], |r| {
            r.get(0)
        })?;
        Ok(start_timer(
            c,
            at("2026-12-11T09:00:00.950Z"),
            Actor::User(alice),
            ORG_ID,
            alice,
            None,
            "",
        )
        .unwrap())
    })
    .await;
    assert_eq!(outcome.stopped, None);
    // The first one is gone (SQLite may give the new one the same id).
    let log = db(&app, move |c| for_subject(c, Subject::Entry(first))).await;
    assert!(log.iter().any(|r| r.action == "discard"), "{log:?}");
    let left = entry(&app, outcome.entry_id).await.unwrap();
    assert_eq!((left.start, left.end), (at("2026-12-11T09:00:00Z"), None));
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 1);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE end_at IS NULL")
            .await,
        1
    );
}

#[tokio::test]
async fn a_break_ended_in_the_same_second_is_dropped() {
    let (clock, app) = clocked().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    alice.post("/timer/start", &[]).await;
    let id = last_entry(&app).await.id;
    clock.advance(SignedDuration::from_mins(30));
    alice.post("/timer/break", &[]).await;
    let res = alice.post("/timer/break", &[]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM breaks").await, 0);
    // A break started the same second the timer stops is dropped too.
    alice.post("/timer/break", &[]).await;
    alice.post("/timer/stop", &[]).await;
    assert_eq!(app.count("SELECT COUNT(*) FROM breaks").await, 0);
    assert_eq!(
        entry(&app, id).await.unwrap().end,
        Some(at("2026-12-11T09:30:00Z"))
    );
}

#[tokio::test]
async fn the_model_refuses_entries_without_length() {
    let app = App::new().await;
    Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let (zero, update_zero) = db(&app, move |c| {
        let zero = insert(
            c,
            t0(),
            Actor::User(alice),
            ORG_ID,
            alice,
            &manual("2026-12-11T07:00:00Z", "2026-12-11T07:00:00.500Z"),
            Source::Manual,
        );
        let id = insert(
            c,
            t0(),
            Actor::User(alice),
            ORG_ID,
            alice,
            &manual("2026-12-11T07:00:00Z", "2026-12-11T08:00:00Z"),
            Source::Manual,
        )
        .unwrap();
        let update_zero = update(
            c,
            t0(),
            Actor::User(alice),
            ORG_ID,
            id,
            &manual("2026-12-11T08:00:00Z", "2026-12-11T08:00:00Z"),
        );
        Ok((zero, update_zero))
    })
    .await;
    assert!(matches!(zero, Err(EntryError::EndBeforeStart)), "{zero:?}");
    assert!(
        matches!(update_zero, Err(EntryError::EndBeforeStart)),
        "{update_zero:?}"
    );
}

// ---------------------------------------------------------------------------
// More
// ---------------------------------------------------------------------------

#[tokio::test]
async fn another_organisations_entry_is_not_found() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    app.exec(format!(
        "INSERT INTO organisations (id, name) VALUES (2, 'Other');
         INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES (2, {alice_id}, '2026-12-11T07:00:00Z', '2026-12-11T15:00:00Z', 'manual')"
    ))
    .await;
    let id = app.count("SELECT MAX(id) FROM time_entries").await;
    assert!(entry(&app, id).await.is_none());
    assert_eq!(
        alice.get(&format!("/entries/{id}")).await.status,
        StatusCode::NOT_FOUND
    );
    let (upd, del, brk, listed, run) = db(&app, move |c| {
        let upd = update(
            c,
            t0(),
            Actor::User(alice_id),
            ORG_ID,
            id,
            &manual("2026-12-11T07:00:00Z", "2026-12-11T08:00:00Z"),
        );
        let del = entries::delete(c, t0(), Actor::User(alice_id), ORG_ID, id);
        let brk = add_break(
            c,
            t0(),
            Actor::User(alice_id),
            ORG_ID,
            id,
            BreakSpan::Minutes(10),
        );
        let listed = list_range(
            c,
            ORG_ID,
            alice_id,
            at("2026-12-01T00:00:00Z"),
            at("2026-12-31T00:00:00Z"),
            t0(),
        )?;
        let run = breaks_for(c, ORG_ID, id)?;
        Ok((upd, del, brk, listed, run))
    })
    .await;
    assert!(matches!(upd, Err(EntryError::NotFound)));
    assert!(matches!(del, Err(EntryError::NotFound)));
    assert!(matches!(brk, Err(EntryError::NotFound)));
    assert!(listed.is_empty());
    assert!(run.is_empty());
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE org_id = 2")
            .await,
        1
    );
}

#[tokio::test]
async fn breaks_must_fit_the_entry() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    alice
        .post(
            "/entries/new",
            &[("date", "2026-12-11"), ("start", "08:00"), ("end", "16:00")],
        )
        .await;
    let id = last_entry(&app).await.id;
    let path = format!("/entries/{id}/breaks");
    alice
        .post(&path, &[("start", "12:00"), ("end", "12:30")])
        .await;
    for (form, message) in [
        (
            vec![("start", "12:15"), ("end", "12:45")],
            "overlaps another break",
        ),
        (
            vec![("start", "07:00"), ("end", "08:30")],
            "inside the entry",
        ),
        (vec![("minutes", "600")], "longer than the entry"),
        (
            vec![("start", "13:00"), ("end", "13:00")],
            "end after it starts",
        ),
        (vec![("minutes", "0")], "whole number above zero"),
        (vec![("minutes", "x")], "whole number above zero"),
        (vec![], "times or its minutes"),
    ] {
        let res = alice.post(&path, &form).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{form:?}");
        assert!(res.body.contains(message), "{form:?}: {}", res.body);
    }
    assert_eq!(app.count("SELECT COUNT(*) FROM breaks").await, 1);
    // Moving the entry so that the break falls outside is refused too.
    let res = alice
        .post(
            &format!("/entries/{id}"),
            &[("date", "2026-12-11"), ("start", "13:00"), ("end", "16:00")],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(res.body.contains("inside the entry"), "{}", res.body);
    // Deleting the break.
    let bid = app.count("SELECT MAX(id) FROM breaks").await;
    let res = alice
        .post(&format!("/entries/{id}/breaks/{bid}/delete"), &[])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM breaks").await, 0);
    // A break id of another entry is not found.
    alice
        .post(
            "/entries/new",
            &[("date", "2026-12-10"), ("start", "08:00"), ("end", "16:00")],
        )
        .await;
    let other = last_entry(&app).await.id;
    alice
        .post(&format!("/entries/{other}/breaks"), &[("minutes", "5")])
        .await;
    let other_break = app.count("SELECT MAX(id) FROM breaks").await;
    let res = alice
        .post(&format!("/entries/{id}/breaks/{other_break}/delete"), &[])
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(app.count("SELECT COUNT(*) FROM breaks").await, 1);
}

#[tokio::test]
async fn break_model_start_end_and_delete() {
    let app = App::new().await;
    Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let actor = Actor::User(alice);
    let results = db(&app, move |c| {
        let done = insert(
            c,
            t0(),
            actor,
            ORG_ID,
            alice,
            &manual("2026-12-11T07:00:00Z", "2026-12-11T15:00:00Z"),
            Source::Manual,
        )
        .unwrap();
        let not_running = start_break(c, t0(), actor, ORG_ID, done);
        let run = start_timer(c, t0(), actor, ORG_ID, alice, None, "")
            .unwrap()
            .entry_id;
        let later = t0().checked_add(SignedDuration::from_mins(10)).unwrap();
        let b = start_break(c, later, actor, ORG_ID, run).unwrap();
        let twice = start_break(c, later, actor, ORG_ID, run);
        let end = end_break(
            c,
            later.checked_add(SignedDuration::from_mins(5)).unwrap(),
            actor,
            ORG_ID,
            run,
        )
        .unwrap();
        let none_open = end_break(c, later, actor, ORG_ID, run).unwrap();
        let deleted = delete_break(c, later, actor, ORG_ID, run, b);
        let gone = delete_break(c, later, actor, ORG_ID, run, b);
        let stopped = stop_timer(
            c,
            later.checked_add(SignedDuration::from_mins(20)).unwrap(),
            actor,
            ORG_ID,
            alice,
        )
        .unwrap();
        Ok((
            not_running,
            b,
            twice,
            end,
            none_open,
            deleted,
            gone,
            stopped,
            run,
        ))
    })
    .await;
    let (not_running, b, twice, end, none_open, deleted, gone, stopped, run) = results;
    assert!(matches!(not_running, Err(EntryError::NotRunning)));
    assert!(matches!(twice, Err(EntryError::Break(BreakError::Overlap))));
    assert_eq!(end, Some(b));
    assert_eq!(none_open, None);
    assert!(deleted.is_ok());
    assert!(matches!(gone, Err(EntryError::NotFound)));
    assert_eq!(stopped, Some(run));
    let log = db(&app, move |c| for_subject(c, Subject::Break(b))).await;
    assert_eq!(
        log.iter().map(|r| r.action.as_str()).collect::<Vec<_>>(),
        ["start", "end", "delete"]
    );
    assert_eq!(log[0].subject_user_id, Some(alice));
}

#[tokio::test]
async fn deleting_a_workout_entry_dismisses_the_workout() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES (1, {alice_id}, '2026-12-11T07:00:00Z', '2026-12-11T08:00:00Z', 'workout');
         INSERT INTO workouts (user_id, origin, dedupe_key, start_at, duration_s, activity_type,
                               entry_id, first_seen_at, last_seen_at)
         VALUES ({alice_id}, 'garmin', 'x:garmin:1000000001', '2026-12-11T07:00:00Z', 3600,
                 'running', (SELECT MAX(id) FROM time_entries),
                 '2026-12-11T09:00:00Z', '2026-12-11T09:00:00Z')"
    ))
    .await;
    let id = last_entry(&app).await.id;
    let res = alice.post(&format!("/entries/{id}/delete"), &[]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        app.count("SELECT dismissed FROM workouts WHERE dedupe_key = 'x:garmin:1000000001'")
            .await,
        1
    );
}

#[tokio::test]
async fn the_week_page_sums_days_and_the_target() {
    let (_clock, app) = clocked().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    let counts = project(&app, "Praksis").await;
    db(&app, move |c| {
        org::set_weekly_target(c, alice_id, Some(2250))
    })
    .await;
    for (date, start, end) in [
        ("2026-12-07", "08:00", "15:30"),
        ("2026-12-08", "08:00", "12:00"),
        ("2026-12-08", "13:00", "16:30"),
    ] {
        alice
            .post(
                "/entries/new",
                &[
                    ("date", date),
                    ("start", start),
                    ("end", end),
                    ("project_id", &counts.to_string()),
                ],
            )
            .await;
    }
    // Work without a project is other work.
    alice
        .post(
            "/entries/new",
            &[("date", "2026-12-09"), ("start", "08:00"), ("end", "09:00")],
        )
        .await;
    let week = alice.get("/entries").await;
    assert_eq!(week.status, StatusCode::OK, "{}", week.body);
    assert!(week.body.contains("Week 50"), "{}", week.body);
    // Monday 7,50; Tuesday 4,00 + 3,50 = 7,50; the week 15,00 of 37,50.
    assert!(week.body.contains("15,00 of 37,50 h"), "{}", week.body);
    assert!(week.body.contains("\u{2212}22,50"), "{}", week.body);
    assert!(week.body.contains("Other work: 1,00 h"), "{}", week.body);
    assert!(week.body.contains("No project"), "{}", week.body);
    assert!(week.body.contains("/entries?week=2026-W49"));
    assert!(week.body.contains("/entries?week=2026-W51"));
    // Today shows the week strip too.
    let today = alice.get("/").await;
    assert!(today.body.contains("15,00 of 37,50 h"), "{}", today.body);
    // A week with a public holiday: Christmas, 2026-W52.
    let christmas = alice.get("/entries?week=2026-W52").await;
    assert!(
        christmas.body.contains("Public holiday"),
        "{}",
        christmas.body
    );
    assert!(
        christmas.body.contains("0,00 of 30,00 h"),
        "{}",
        christmas.body
    );
    // A bad week falls back to this one.
    let bad = alice.get("/entries?week=2026-W99").await;
    assert!(bad.body.contains("Week 50"), "{}", bad.body);
}

#[tokio::test]
async fn archived_projects_leave_new_entries_but_stay_on_old_ones() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let old = project(&app, "Kurs").await;
    alice
        .post(
            "/entries/new",
            &[
                ("date", "2026-12-11"),
                ("start", "08:00"),
                ("end", "09:00"),
                ("project_id", &old.to_string()),
            ],
        )
        .await;
    let id = last_entry(&app).await.id;
    db(&app, move |c| {
        projects::set_archived(c, t0(), Actor::System, ORG_ID, old, true).unwrap();
        Ok(())
    })
    .await;
    let res = alice
        .post(
            "/entries/new",
            &[
                ("date", "2026-12-11"),
                ("start", "10:00"),
                ("end", "11:00"),
                ("project_id", &old.to_string()),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(res.body.contains("does not exist or is archived"));
    for bad in ["999", "x"] {
        let res = alice
            .post(
                "/entries/new",
                &[
                    ("date", "2026-12-11"),
                    ("start", "10:00"),
                    ("end", "11:00"),
                    ("project_id", bad),
                ],
            )
            .await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    // The old entry keeps it and can still be saved with it.
    let edit = alice.get(&format!("/entries/{id}")).await;
    assert!(edit.body.contains("Kurs"), "{}", edit.body);
    let res = alice
        .post(
            &format!("/entries/{id}"),
            &[
                ("date", "2026-12-11"),
                ("start", "08:00"),
                ("end", "09:30"),
                ("project_id", &old.to_string()),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // The timer refuses it and changes nothing.
    alice.post("/timer/start", &[]).await;
    let running_id = last_entry(&app).await.id;
    let res = alice
        .post("/timer/start", &[("project_id", &old.to_string())])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    let still = entry(&app, running_id).await.unwrap();
    assert_eq!(still.end, None);
    assert_eq!(still.status, Status::Ok);
}

#[tokio::test]
async fn saving_without_changes_writes_no_audit_row() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    alice
        .post(
            "/entries/new",
            &[("date", "2026-12-11"), ("start", "08:00"), ("end", "16:00")],
        )
        .await;
    let id = last_entry(&app).await.id;
    let form = [
        ("date", "2026-12-11"),
        ("start", "08:00"),
        ("end_date", "2026-12-11"),
        ("end", "16:00"),
        ("project_id", ""),
        ("description", ""),
    ];
    let res = alice.post(&format!("/entries/{id}"), &form).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let log = db(&app, move |c| for_subject(c, Subject::Entry(id))).await;
    assert_eq!(log.len(), 1, "{log:?}");
    // A finished entry needs an end.
    let res = alice
        .post(
            &format!("/entries/{id}"),
            &[("date", "2026-12-11"), ("start", "08:00")],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(res.body.contains("Enter an end time or a duration."));
}

#[tokio::test]
async fn an_untouched_time_in_the_repeated_autumn_hour_is_kept() {
    // 25 October 2026: 02:00 to 03:00 happens twice in Oslo. The entry ends
    // at the second 02:30 (01:30 UTC); the form shows only "02:30".
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES (1, {alice_id}, '2026-10-24T23:00:00Z', '2026-10-25T01:30:00Z', 'manual')"
    ))
    .await;
    let id = last_entry(&app).await.id;
    let form = [
        ("date", "2026-10-25"),
        ("start", "01:00"),
        ("end_date", "2026-10-25"),
        ("end", "02:30"),
        ("description", "Natt"),
    ];
    let edit = alice.get(&format!("/entries/{id}")).await;
    assert!(edit.body.contains(r#"value="02:30""#), "{}", edit.body);
    let res = alice.post(&format!("/entries/{id}"), &form).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let e = entry(&app, id).await.unwrap();
    assert_eq!(e.description, "Natt");
    assert_eq!(e.end, Some(at("2026-10-25T01:30:00Z")));
    // Two and a half hours of real time across the change.
    let views = db(&app, move |c| {
        list_range(
            c,
            ORG_ID,
            alice_id,
            at("2026-10-24T00:00:00Z"),
            at("2026-10-26T00:00:00Z"),
            t0(),
        )
    })
    .await;
    assert_eq!(views[0].net_s, 9000);
}

#[tokio::test]
async fn a_timer_running_past_a_day_ends_after_24_hours() {
    let (clock, app) = clocked().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    alice.post("/timer/start", &[]).await;
    let id = last_entry(&app).await.id;
    clock.advance(SignedDuration::from_hours(30));
    alice.post("/timer/stop", &[]).await;
    let e = entry(&app, id).await.unwrap();
    assert_eq!(e.end, Some(at("2026-12-12T09:00:00Z")));
    assert_eq!(e.review_reason, Some(ReviewReason::AutoClosed));
}

#[tokio::test]
async fn pages_render_in_both_languages() {
    let (_clock, app) = clocked().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    alice
        .post(
            "/entries/new",
            &[("date", "2026-12-11"), ("start", "08:00"), ("end", "16:00")],
        )
        .await;
    let id = last_entry(&app).await.id;
    alice.post("/timer/start", &[]).await;
    for path in [
        "/".to_string(),
        "/entries".to_string(),
        "/entries/new".to_string(),
        "/entries/new?start=2026-12-07T08:30".to_string(),
        format!("/entries/{id}"),
    ] {
        let res = alice.get(&path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}: {}", res.body);
        assert!(res.body.contains("/static/puffin.css"), "{path}");
    }
    let new = alice.get("/entries/new?start=2026-12-07T08:30").await;
    assert!(new.body.contains(r#"value="2026-12-07""#), "{}", new.body);
    assert!(new.body.contains(r#"value="08:30""#), "{}", new.body);
    // The menu has the week list.
    assert!(new.body.contains(r#"href="/entries""#), "{}", new.body);

    db(&app, |c| {
        vole_kit::db::settings::set(c, vole_kit::db::settings::LANGUAGE, "nb")
    })
    .await;
    let today = alice.get("/").await;
    assert!(today.body.contains("I dag"), "{}", today.body);
    assert!(today.body.contains("Hurtigstart"), "{}", today.body);
    assert!(today.body.contains("Stopp"), "{}", today.body);
    let week = alice.get("/entries").await;
    assert!(week.body.contains("Uke 50"), "{}", week.body);
    assert!(week.body.contains("8,00"), "{}", week.body);
    let res = alice
        .post(
            "/entries/new",
            &[("date", "2026-12-11"), ("start", "08:00"), ("end", "07:00")],
        )
        .await;
    assert!(
        res.body.contains("Slutten må være etter starten."),
        "{}",
        res.body
    );
}

#[tokio::test]
async fn signed_out_people_go_to_login() {
    let app = App::new().await;
    Web::new(&app, "alice", "editor").await;
    let mut anon = Web::anonymous(&app);
    for path in ["/", "/entries", "/entries/new", "/entries/1"] {
        let res = anon.get(path).await;
        assert_eq!(res.status, StatusCode::SEE_OTHER, "{path}");
        assert!(res.header("location").starts_with("/login"), "{path}");
    }
    let res = anon.post("/timer/start", &[]).await;
    assert_ne!(res.status, StatusCode::OK);
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
}
