//! What an administrator sees and changes, the approval of changes by
//! another person, the "needs a look" list, read-only viewers and the
//! organisation's settings.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::{App, Web, add_org, add_user, put_in_org};
use jiff::civil::date;
use jiff::{SignedDuration, Timestamp};
use punctual_puffin::absences::{self, AbsenceInput};
use punctual_puffin::audit::{Actor, Subject, for_subject};
use punctual_puffin::clock::ManualClock;
use punctual_puffin::db::{ReviewReason, Source, Status};
use punctual_puffin::entries::breaks::breaks_for;
use punctual_puffin::entries::{self, Entry, EntryInput};
use punctual_puffin::org::{self, DEFAULT_ORG_ID as ORG_ID};
use punctual_puffin::period::{HolidayCalendar, IsoWeek};
use punctual_puffin::review::{self, ReviewError};
use punctual_puffin::summary::AbsenceKind;
use rusqlite::{Connection, OptionalExtension};

fn at(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Sunday 20 December 2026, 13:00 in Oslo: after the week most tests use
/// (week 50, 7 to 13 December).
fn now() -> Timestamp {
    at("2026-12-20T12:00:00Z")
}

async fn clocked() -> (Arc<ManualClock>, App) {
    let clock = Arc::new(ManualClock::new(now()));
    let app = App::with_clock(clock.clone()).await;
    (clock, app)
}

async fn app() -> App {
    clocked().await.1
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
    db(app, move |c| entries::get(c, ORG_ID, id)).await
}

async fn last_entry_id(app: &App) -> i64 {
    app.count("SELECT COALESCE(MAX(id), 0) FROM time_entries")
        .await
}

/// The person adds an entry on 11 December 2026, 08:00 to 16:00 local.
async fn own_entry(web: &mut Web<'_>) -> i64 {
    let res = web
        .post(
            "/entries/new",
            &[("date", "2026-12-11"), ("start", "08:00"), ("end", "16:00")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    last_entry_id(web.app).await
}

/// An entry for `user` made by the model (the system), `start`/`end` in UTC.
async fn model_entry(app: &App, user: i64, start: &str, end: &str) -> i64 {
    let input = EntryInput {
        project_id: None,
        description: String::new(),
        start: at(start),
        end: Some(at(end)),
        tag_ids: Vec::new(),
    };
    db(app, move |c| {
        Ok(entries::insert(
            c,
            now(),
            Actor::System,
            ORG_ID,
            user,
            &input,
            Source::Manual,
        )
        .unwrap())
    })
    .await
}

async fn flag(app: &App, id: i64, reason: &'static str) {
    app.exec(format!(
        "UPDATE time_entries SET status = 'needs_review', review_reason = '{reason}'
          WHERE id = {id}"
    ))
    .await;
}

async fn pending(app: &App, user: i64) -> Vec<review::ReviewItem> {
    db(app, move |c| review::pending(c, ORG_ID, user)).await
}

fn edit_form(start: &str) -> [(&'static str, &str); 4] {
    [
        ("date", "2026-12-11"),
        ("start", start),
        ("end", "16:00"),
        ("description", "changed"),
    ]
}

// ---------------------------------------------------------------------------
// The plan's tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn admin_sees_others_when_allowed() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let id = own_entry(&mut bob).await;
    let b = uid(&app, "bob").await;

    let week = admin.get(&format!("/entries?week=2026-W50&user={b}")).await;
    assert_eq!(week.status, StatusCode::OK, "{}", week.body);
    assert!(
        week.body.contains(&format!("/entries/{id}\"")),
        "{}",
        week.body
    );
    // The picker names bob, and the page says whose time it is.
    assert!(week.body.contains(r#"name="user""#), "{}", week.body);
    assert!(week.body.contains("looking at bob"), "{}", week.body);
    // Links stay on bob's pages.
    let plain = week.body.replace("&#38;", "&").replace("&amp;", "&");
    assert!(
        plain.contains(&format!("week=2026-W51&user={b}")),
        "{plain}"
    );
    assert!(
        plain.contains(&format!("start=2026-12-11&user={b}")),
        "{plain}"
    );
    for path in [
        format!("/?user={b}"),
        format!("/absences?user={b}"),
        format!("/review?user={b}"),
        format!("/entries/{id}"),
        format!("/entries/new?user={b}"),
    ] {
        let res = admin.get(&path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}: {}", res.body);
    }
    // No such person, or not a number: not found, never the admin's own.
    for path in ["/entries?user=99999", "/entries?user=x", "/?user=1e3"] {
        assert_eq!(
            admin.get(path).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    // Not allowed by the organisation: the admin is a member like any other.
    app.exec("UPDATE organisations SET admin_sees_all = 0".into())
        .await;
    for path in [
        format!("/entries?user={b}"),
        format!("/?user={b}"),
        format!("/absences?user={b}"),
        format!("/review?user={b}"),
        format!("/entries/{id}"),
    ] {
        let res = admin.get(&path).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{path}: {}", res.body);
    }
    let res = admin
        .post(&format!("/entries/{id}"), &edit_form("09:00"))
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    // And the picker is gone.
    let own = admin.get("/entries").await;
    assert!(!own.body.contains(r#"name="user""#), "{}", own.body);
}

#[tokio::test]
async fn member_never_sees_others() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let id = own_entry(&mut alice).await;
    alice.post("/timer/start", &[]).await;
    let a = uid(&app, "alice").await;
    for path in [
        format!("/entries?user={a}"),
        format!("/?user={a}"),
        format!("/absences?user={a}"),
        format!("/review?user={a}"),
        format!("/entries/new?user={a}"),
        format!("/entries/{id}"),
    ] {
        let res = bob.get(&path).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{path}: {}", res.body);
    }
    let a_text = a.to_string();
    let mut form = edit_form("09:00").to_vec();
    form.push(("user", &a_text));
    for (path, body) in [
        ("/entries/new".to_string(), form.clone()),
        ("/timer/stop".to_string(), vec![("user", a_text.as_str())]),
        (
            "/absences".to_string(),
            vec![
                ("user", a_text.as_str()),
                ("day", "2026-12-08"),
                ("full_day", "false"),
                ("hours", "2"),
            ],
        ),
        (
            "/review/approve".to_string(),
            vec![("kind", "entry"), ("id", &id.to_string())],
        ),
    ] {
        let res = bob.post(&path, &body).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{path}: {}", res.body);
    }
    // Nothing was made or stopped.
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 2);
    assert_eq!(app.count("SELECT COUNT(*) FROM absences").await, 0);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE end_at IS NULL")
            .await,
        1
    );
    // Bob's own pages have no picker.
    let page = bob.get("/entries").await;
    assert!(!page.body.contains(r#"name="user""#), "{}", page.body);
}

#[tokio::test]
async fn admin_edit_needs_persons_approval() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let id = own_entry(&mut bob).await;
    let (r, b) = (uid(&app, "root").await, uid(&app, "bob").await);
    // The person's own change is no change by another.
    bob.post(&format!("/entries/{id}"), &edit_form("07:30"))
        .await;
    assert_eq!(entry(&app, id).await.unwrap().status, Status::Ok);

    let res = admin
        .post(&format!("/entries/{id}"), &edit_form("09:00"))
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        res.header("location"),
        format!("/entries?week=2026-W50&user={b}")
    );
    let e = entry(&app, id).await.unwrap();
    assert_eq!(e.start, at("2026-12-11T08:00:00Z"));
    assert_eq!(e.status, Status::NeedsReview);
    assert_eq!(e.review_reason, Some(ReviewReason::EditedByOther));
    assert_eq!(e.updated_by, Some(r));
    assert_eq!(e.user_id, b);
    // The change and the mark are in the log, with the time before.
    let log = db(&app, move |c| for_subject(c, Subject::Entry(id))).await;
    let actions: Vec<&str> = log.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, ["create", "update", "update", "flag"]);
    let update = &log[2];
    assert_eq!(update.actor_user_id, Some(r));
    assert_eq!(update.subject_user_id, Some(b));
    assert_eq!(
        update.before.as_ref().unwrap()["start"],
        "2026-12-11T06:30:00Z"
    );
    assert_eq!(
        update.after.as_ref().unwrap()["start"],
        "2026-12-11T08:00:00Z"
    );
    assert_eq!(
        log[3].before.as_ref().unwrap()["start"],
        "2026-12-11T06:30:00Z"
    );

    // Bob's list shows it, with who changed it and what it was.
    let page = bob.get("/review").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Changed by root"), "{}", page.body);
    assert!(
        page.body.contains("Changed by someone else"),
        "{}",
        page.body
    );
    assert!(page.body.contains("Before: "), "{}", page.body);
    assert!(page.body.contains("07:30"), "{}", page.body);
    assert!(page.body.contains("/review/approve"), "{}", page.body);
    let items = pending(&app, b).await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].changed_by.as_deref(), Some("root"));
    // A second change by the admin keeps the first "before".
    admin
        .post(&format!("/entries/{id}"), &edit_form("10:00"))
        .await;
    let items = pending(&app, b).await;
    assert_eq!(
        items[0].before.as_ref().unwrap()["start"],
        "2026-12-11T06:30:00Z"
    );
    assert_eq!(
        items[0].after.as_ref().unwrap()["start"],
        "2026-12-11T09:00:00Z"
    );
    // The admin sees bob's list, without the buttons.
    let theirs = admin.get(&format!("/review?user={b}")).await;
    assert!(theirs.body.contains("Changed by root"), "{}", theirs.body);
    assert!(!theirs.body.contains("/review/approve"), "{}", theirs.body);
    // The admin cannot delete bob's entry (that would leave nothing to approve).
    let res = admin.post(&format!("/entries/{id}/delete"), &[]).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    assert!(entry(&app, id).await.is_some());
    let form = admin.get(&format!("/entries/{id}")).await;
    assert!(
        !form.body.contains(&format!("/entries/{id}/delete")),
        "{}",
        form.body
    );
}

#[tokio::test]
async fn admin_cannot_approve_for_person() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let mut carol = Web::new(&app, "carol", "editor").await;
    let id = own_entry(&mut bob).await;
    admin
        .post(&format!("/entries/{id}"), &edit_form("09:00"))
        .await;
    let id_text = id.to_string();
    let form = [("kind", "entry"), ("id", id_text.as_str())];
    for path in ["/review/approve", "/review/revert"] {
        let res = admin.post(path, &form).await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{path}: {}", res.body);
        // Another member does not even see it.
        let res = carol.post(path, &form).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{path}: {}", res.body);
    }
    // The admin's "approve the week" only ever covers the admin's own.
    admin
        .post("/review/approve-week", &[("week", "2026-W50")])
        .await;
    let e = entry(&app, id).await.unwrap();
    assert_eq!(e.review_reason, Some(ReviewReason::EditedByOther));
    // The model refuses too.
    let r = uid(&app, "root").await;
    let refused = db(&app, move |c| {
        Ok(review::approve(
            c,
            now(),
            Actor::User(r),
            ORG_ID,
            Subject::Entry(id),
        ))
    })
    .await;
    assert!(matches!(refused, Err(ReviewError::Forbidden)));
    let refused = db(&app, move |c| {
        let org = org::org(c, ORG_ID)?;
        Ok(review::approve_week(
            c,
            now(),
            Actor::User(r),
            &org,
            e.user_id,
            IsoWeek::parse("2026-W50").unwrap(),
        ))
    })
    .await;
    assert!(matches!(refused, Err(ReviewError::Forbidden)));
}

#[tokio::test]
async fn person_approves() {
    let (clock, app) = clocked().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let id = own_entry(&mut bob).await;
    admin
        .post(&format!("/entries/{id}"), &edit_form("09:00"))
        .await;
    clock.advance(SignedDuration::from_mins(5));
    let id_text = id.to_string();
    let res = bob
        .post("/review/approve", &[("kind", "entry"), ("id", &id_text)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/review");
    let e = entry(&app, id).await.unwrap();
    assert_eq!(e.status, Status::Ok);
    assert_eq!(e.review_reason, None);
    // The change stays; the approval is the person's and stamps the entry.
    assert_eq!(e.start, at("2026-12-11T08:00:00Z"));
    let b = uid(&app, "bob").await;
    assert_eq!(e.updated_by, Some(b));
    let updated_at: String = db(&app, move |c| {
        c.query_row(
            "SELECT updated_at FROM time_entries WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
    })
    .await;
    assert_eq!(updated_at, "2026-12-20T12:05:00Z");
    let log = db(&app, move |c| for_subject(c, Subject::Entry(id))).await;
    let last = log.last().unwrap();
    assert_eq!(last.action, "approve");
    assert_eq!(last.actor_user_id, Some(b));
    assert_eq!(last.before.as_ref().unwrap()["status"], "needs_review");
    assert_eq!(last.after.as_ref().unwrap()["status"], "ok");
    assert!(pending(&app, b).await.is_empty());
    let page = bob.get("/review").await;
    assert!(page.body.contains("Nothing to check"), "{}", page.body);
    // Approved: nothing left to undo.
    let res = bob
        .post("/review/revert", &[("kind", "entry"), ("id", &id_text)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    assert_eq!(
        entry(&app, id).await.unwrap().start,
        at("2026-12-11T08:00:00Z")
    );
    // A kind or id that is not one is not found.
    for form in [
        [("kind", "zone"), ("id", id_text.as_str())],
        [("kind", "entry"), ("id", "x")],
        [("kind", "entry"), ("id", "999999")],
    ] {
        let res = bob.post("/review/approve", &form).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{form:?}");
    }
}

#[tokio::test]
async fn person_reverts_admin_change() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let id = own_entry(&mut bob).await;
    bob.post(&format!("/entries/{id}/breaks"), &[("minutes", "30")])
        .await;
    let before = entry(&app, id).await.unwrap();
    let breaks_before = db(&app, move |c| breaks_for(c, ORG_ID, id)).await;

    // The admin moves the start, changes the description, adds a break and
    // removes bob's.
    admin
        .post(&format!("/entries/{id}"), &edit_form("09:00"))
        .await;
    let res = admin
        .post(
            &format!("/entries/{id}/breaks"),
            &[("start", "12:00"), ("end", "12:15")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let bid = breaks_before[0].id;
    let res = admin
        .post(&format!("/entries/{id}/breaks/{bid}/delete"), &[])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let flags = app
        .count("SELECT COUNT(*) FROM audit_log WHERE action = 'flag'")
        .await;
    assert_eq!(flags, 1);

    let id_text = id.to_string();
    let res = bob
        .post("/review/revert", &[("kind", "entry"), ("id", &id_text)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let after = entry(&app, id).await.unwrap();
    assert_eq!(after.start, before.start);
    assert_eq!(after.end, before.end);
    assert_eq!(after.description, before.description);
    assert_eq!(after.status, Status::Ok);
    assert_eq!(after.review_reason, None);
    let breaks_after = db(&app, move |c| breaks_for(c, ORG_ID, id)).await;
    assert_eq!(breaks_after.len(), 1);
    assert_eq!(breaks_after[0].minutes, Some(30));
    let log = db(&app, move |c| for_subject(c, Subject::Entry(id))).await;
    let last = log.last().unwrap();
    assert_eq!(last.action, "revert");
    assert_eq!(last.before.as_ref().unwrap()["description"], "changed");
    assert_eq!(last.after.as_ref().unwrap()["description"], "");
}

#[tokio::test]
async fn admin_created_entry_revert_deletes() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let (r, b) = (uid(&app, "root").await, uid(&app, "bob").await);
    let b_text = b.to_string();
    let mut form = edit_form("08:00").to_vec();
    form.push(("user", &b_text));
    let res = admin.post("/entries/new", &form).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        res.header("location"),
        format!("/entries?week=2026-W50&user={b}")
    );
    let id = last_entry_id(&app).await;
    let e = entry(&app, id).await.unwrap();
    assert_eq!(e.user_id, b);
    assert_eq!(e.review_reason, Some(ReviewReason::EditedByOther));
    let created_by: Option<i64> = db(&app, move |c| {
        c.query_row(
            "SELECT created_by FROM time_entries WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
    })
    .await;
    assert_eq!(created_by, Some(r));
    let page = bob.get("/review").await;
    assert!(page.body.contains("Added by root"), "{}", page.body);

    let id_text = id.to_string();
    let res = bob
        .post("/review/revert", &[("kind", "entry"), ("id", &id_text)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(entry(&app, id).await.is_none());
    let log = db(&app, move |c| for_subject(c, Subject::Entry(id))).await;
    let actions: Vec<&str> = log.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, ["create", "flag", "delete", "revert"]);
}

#[tokio::test]
async fn approve_week_clears_auto_closed() {
    let app = app().await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    let mut ids = Vec::new();
    for day in ["07", "08", "09"] {
        let id = model_entry(
            &app,
            b,
            &format!("2026-12-{day}T07:00:00Z"),
            &format!("2026-12-{day}T15:00:00Z"),
        )
        .await;
        flag(&app, id, "auto_closed").await;
        ids.push(id);
    }
    // Another week stays.
    let later = model_entry(&app, b, "2026-12-15T07:00:00Z", "2026-12-15T15:00:00Z").await;
    flag(&app, later, "auto_closed").await;
    assert_eq!(pending(&app, b).await.len(), 4);
    let page = bob.get("/review").await;
    assert!(page.body.contains("Week 50, 2026"), "{}", page.body);
    assert!(page.body.contains(r#"value="2026-W50""#), "{}", page.body);

    let res = bob
        .post("/review/approve-week", &[("week", "2026-W50")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let left = pending(&app, b).await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].subject, Subject::Entry(later));
    for id in ids {
        assert_eq!(entry(&app, id).await.unwrap().status, Status::Ok);
    }
    let res = bob.post("/review/approve-week", &[("week", "x")]).await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_org_page_no_longer_sets_the_time_zone() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let before = db(&app, |c| org::org(c, ORG_ID)).await.timezone;
    // The zone is the instance's (Settings, General): a field sent to the
    // organisation page is not read, whatever it says.
    for zone in ["Mars/Olympus", "America/New_York"] {
        let res = admin.post("/settings/org", &[("timezone", zone)]).await;
        assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    }
    assert_eq!(db(&app, |c| org::org(c, ORG_ID)).await.timezone, before);
    // Nothing changed, so nothing was audited.
    let log = db(&app, |c| for_subject(c, Subject::Org(1))).await;
    assert!(log.is_empty(), "{log:?}");
}

// ---------------------------------------------------------------------------
// More
// ---------------------------------------------------------------------------

#[tokio::test]
async fn org_settings_are_admin_only_and_checked() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    for path in ["/settings/org", "/settings/org/people/1"] {
        assert_eq!(bob.get(path).await.status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(
            bob.post(path, &[("name", "x")]).await.status,
            StatusCode::FORBIDDEN
        );
    }
    let page = admin.get("/settings/org").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(r#"value="none""#), "{}", page.body);
    assert!(page.body.contains("bob"), "{}", page.body);
    let tab = admin.get("/settings/me").await;
    assert!(tab.body.contains(r#"href="/settings/org""#), "{}", tab.body);
    // Editors see the tab (the page asks for an administrator of the
    // organisation); a viewer does not.
    let member_tab = bob.get("/settings/me").await;
    assert!(member_tab.body.contains(r#"href="/settings/org""#));
    let mut vera = Web::new(&app, "vera", "viewer").await;
    let viewer_tab = vera.get("/settings/me").await;
    assert!(!viewer_tab.body.contains(r#"href="/settings/org""#));

    let res = admin
        .post(
            "/settings/org",
            &[
                ("name", "  Lunde  "),
                ("holiday_calendar", "none"),
                ("admin_sees_all", "false"),
                ("max_timer_hours", "8"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let o = db(&app, |c| org::org(c, ORG_ID)).await;
    assert_eq!(o.name, "Lunde");
    assert_eq!(o.holiday_calendar, HolidayCalendar::None);
    assert!(!o.admin_sees_all);
    assert_eq!(o.max_timer_hours, 8);
    // The switch: a hidden false, then true when it is on.
    admin
        .post(
            "/settings/org",
            &[("admin_sees_all", "false"), ("admin_sees_all", "true")],
        )
        .await;
    assert!(db(&app, |c| org::org(c, ORG_ID)).await.admin_sees_all);
    for (field, value) in [
        ("max_timer_hours", "0"),
        ("max_timer_hours", "25"),
        ("max_timer_hours", "x"),
        ("name", " "),
    ] {
        let res = admin.post("/settings/org", &[(field, value)]).await;
        assert_eq!(
            res.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{field}={value}"
        );
    }
    let res = admin
        .post("/settings/org", &[("holiday_calendar", "se")])
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        res.body.contains("Pick a public holiday calendar"),
        "{}",
        res.body
    );
    // Saving what is there writes no audit row.
    let rows = app
        .count("SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'org'")
        .await;
    admin.post("/settings/org", &[("name", "Lunde")]).await;
    let again = app
        .count("SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'org'")
        .await;
    assert_eq!(rows, again);
}

#[tokio::test]
async fn admin_sets_target_and_vacation_days() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let _bob = Web::new(&app, "bob", "editor").await;
    let (r, b) = (uid(&app, "root").await, uid(&app, "bob").await);
    db(&app, move |c| {
        org::set_weekly_target(c, b, date(2025, 1, 6), Some(2250))
    })
    .await;
    let page = admin.get(&format!("/settings/org/people/{b}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(r#"value="37,5""#), "{}", page.body);

    let path = format!("/settings/org/people/{b}");
    let res = admin
        .post(&path, &[("target", "30"), ("vacation_days", "20")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let plan = db(&app, move |c| org::target_plan(c, b)).await;
    // Earlier weeks keep their target; this week (from Monday 14 December)
    // has the new one.
    assert_eq!(plan.at(date(2026, 12, 7)), Some(2250));
    assert_eq!(plan.at(date(2026, 12, 14)), Some(1800));
    let days = db(&app, move |c| org::vacation_days_set(c, b, 2026)).await;
    assert_eq!(days, Some(20));
    assert_eq!(
        db(&app, move |c| org::vacation_days_set(c, b, 2025)).await,
        None
    );
    let log = db(&app, move |c| for_subject(c, Subject::Member(b))).await;
    assert_eq!(log.last().unwrap().actor_user_id, Some(r));

    // A full day later on needs the target: clearing it is refused.
    let member = db(&app, move |c| org::ensure_member(c, b)).await;
    db(&app, move |c| {
        let org = org::org(c, ORG_ID)?;
        Ok(absences::insert(
            c,
            now(),
            Actor::User(b),
            &org,
            b,
            &AbsenceInput {
                day: date(2026, 12, 18),
                kind: AbsenceKind::Holiday,
                minutes: None,
                full_day: true,
                note: String::new(),
            },
            &member,
        )
        .unwrap())
    })
    .await;
    let res = admin.post(&path, &[("target", "")]).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    let plan = db(&app, move |c| org::target_plan(c, b)).await;
    assert_eq!(plan.at(date(2026, 12, 14)), Some(1800));
    for (field, value) in [("target", "37,1"), ("vacation_days", "400")] {
        let res = admin.post(&path, &[(field, value)]).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
    }
    assert_eq!(
        admin.get("/settings/org/people/99999").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn admin_stops_anothers_timer_for_review() {
    let (clock, app) = clocked().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    bob.post("/timer/start", &[]).await;
    let id = last_entry_id(&app).await;
    clock.advance(SignedDuration::from_mins(30));
    let today = admin.get(&format!("/?user={b}")).await;
    assert!(today.body.contains("Stop for bob"), "{}", today.body);
    // No quick start for someone else.
    assert!(!today.body.contains("/timer/start"), "{}", today.body);
    let b_text = b.to_string();
    let res = admin.post("/timer/stop", &[("user", &b_text)]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), format!("/?user={b}"));
    let e = entry(&app, id).await.unwrap();
    assert_eq!(e.end, Some(now() + SignedDuration::from_mins(30)));
    assert_eq!(e.review_reason, Some(ReviewReason::StoppedByOther));
    let items = pending(&app, b).await;
    assert_eq!(items[0].changed_by.as_deref(), Some("root"));
    // The admin's own stop button stops only the admin's own timer.
    admin.post("/timer/start", &[]).await;
    clock.advance(SignedDuration::from_mins(1));
    admin.post("/timer/stop", &[]).await;
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE end_at IS NULL")
            .await,
        0
    );
    let own = last_entry_id(&app).await;
    assert_eq!(entry(&app, own).await.unwrap().status, Status::Ok);
}

#[tokio::test]
async fn viewers_only_read() {
    let app = app().await;
    let mut vera = Web::new(&app, "vera", "viewer").await;
    let v = uid(&app, "vera").await;
    let id = model_entry(&app, v, "2026-12-11T07:00:00Z", "2026-12-11T15:00:00Z").await;
    flag(&app, id, "auto_closed").await;
    let id_text = id.to_string();
    let posts: Vec<(String, Vec<(&str, &str)>)> = vec![
        ("/entries/new".into(), edit_form("08:00").to_vec()),
        (format!("/entries/{id}"), edit_form("08:00").to_vec()),
        (format!("/entries/{id}/delete"), vec![]),
        (format!("/entries/{id}/breaks"), vec![("minutes", "10")]),
        ("/timer/start".into(), vec![]),
        ("/timer/stop".into(), vec![]),
        ("/timer/break".into(), vec![]),
        (
            "/absences".into(),
            vec![("day", "2026-12-08"), ("full_day", "false"), ("hours", "2")],
        ),
        ("/settings/me".into(), vec![("target", "37,5")]),
        ("/settings/projects/new".into(), vec![("name", "Kurs")]),
    ];
    for (path, body) in posts {
        let res = vera.post(&path, &body).await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{path}: {}", res.body);
    }
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 1);
    assert_eq!(app.count("SELECT COUNT(*) FROM projects").await, 0);
    // The pages show, without the buttons that write.
    for path in [
        "/",
        "/entries?week=2026-W50",
        "/absences",
        "/settings/me",
        format!("/entries/{id}").as_str(),
    ] {
        let res = vera.get(path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}: {}", res.body);
        assert!(!res.body.contains("/timer/start"), "{path}");
        assert!(!res.body.contains(r#"action="/absences""#), "{path}");
        assert!(
            !res.body.contains(r#"<span>Save</span>"#),
            "{path}: {}",
            res.body
        );
    }
    // Approving is the viewer's own decision about their own time.
    let res = vera
        .post("/review/approve", &[("kind", "entry"), ("id", &id_text)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(entry(&app, id).await.unwrap().status, Status::Ok);
    let res = vera
        .post("/review/approve-week", &[("week", "2026-W50")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
}

#[tokio::test]
async fn admin_absence_change_is_reviewed() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    db(&app, move |c| {
        org::set_weekly_target(c, b, date(2025, 1, 6), Some(2250))
    })
    .await;
    let res = bob
        .post(
            "/absences",
            &[
                ("day", "2026-12-08"),
                ("full_day", "false"),
                ("hours", "3,75"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let id = app.count("SELECT MAX(id) FROM absences").await;
    let res = admin
        .post(
            &format!("/absences/{id}"),
            &[("day", "2026-12-08"), ("full_day", "false"), ("hours", "2")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        res.header("location"),
        format!("/absences?year=2026&user={b}")
    );
    let a = db(&app, move |c| absences::get(c, ORG_ID, id))
        .await
        .unwrap();
    assert_eq!(a.minutes, 120);
    assert_eq!(a.review_reason, Some(ReviewReason::EditedByOther));
    let page = bob.get("/review").await;
    assert!(page.body.contains("Changed by root"), "{}", page.body);
    let list = bob.get("/absences").await;
    assert!(
        list.body.contains("Changed by someone else"),
        "{}",
        list.body
    );
    // The admin cannot delete it.
    let res = admin.post(&format!("/absences/{id}/delete"), &[]).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    let id_text = id.to_string();
    let res = bob
        .post("/review/revert", &[("kind", "absence"), ("id", &id_text)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let a = db(&app, move |c| absences::get(c, ORG_ID, id))
        .await
        .unwrap();
    assert_eq!(a.minutes, 225);
    assert_eq!(a.status, Status::Ok);

    // An absence the admin adds for bob: bob approves it or undoes it.
    let b_text = b.to_string();
    let res = admin
        .post(
            "/absences",
            &[
                ("user", b_text.as_str()),
                ("day", "2026-12-09"),
                ("kind", "sickness"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let added = app.count("SELECT MAX(id) FROM absences").await;
    let a = db(&app, move |c| absences::get(c, ORG_ID, added))
        .await
        .unwrap();
    assert_eq!(a.user_id, b);
    assert!(a.full_day);
    assert_eq!(a.review_reason, Some(ReviewReason::EditedByOther));
    let added_text = added.to_string();
    let res = bob
        .post(
            "/review/revert",
            &[("kind", "absence"), ("id", &added_text)],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(
        db(&app, move |c| absences::get(c, ORG_ID, added))
            .await
            .is_none()
    );
    // A range the admin adds marks every day.
    let res = admin
        .post(
            "/absences",
            &[
                ("user", b_text.as_str()),
                ("day", "2026-12-14"),
                ("to", "2026-12-16"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(pending(&app, b).await.len(), 3);
}

#[tokio::test]
async fn review_lists_every_reason() {
    let app = app().await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    let reasons = [
        ("auto_closed", "Closed automatically"),
        ("stopped_by_other", "Stopped by another timer or person"),
        ("late_event", "Late event"),
        ("workout_changed", "Workout changed"),
        ("possible_duplicate", "Possible duplicate"),
    ];
    for (i, (reason, _)) in reasons.iter().enumerate() {
        let id = model_entry(
            &app,
            b,
            &format!("2026-12-0{}T07:00:00Z", i + 1),
            &format!("2026-12-0{}T09:00:00Z", i + 1),
        )
        .await;
        flag(&app, id, reason).await;
    }
    let page = bob.get("/review").await;
    assert_eq!(page.status, StatusCode::OK);
    for (_, label) in reasons {
        assert!(page.body.contains(label), "{label}: {}", page.body);
    }
    assert!(page.body.contains("5 to check"), "{}", page.body);
    // Only a change by another person can be undone.
    assert!(!page.body.contains("/review/revert"), "{}", page.body);
    let id = last_entry_id(&app).await;
    let res = bob
        .post(
            "/review/revert",
            &[("kind", "entry"), ("id", &id.to_string())],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    assert_eq!(
        entry(&app, id).await.unwrap().review_reason,
        Some(ReviewReason::PossibleDuplicate)
    );
    // Both languages.
    db(&app, |c| {
        vole_kit::db::settings::set(c, vole_kit::db::settings::LANGUAGE, "nb")
    })
    .await;
    let page = bob.get("/review").await;
    assert!(page.body.contains("Må sjekkes"), "{}", page.body);
    assert!(
        page.body.contains("Mulig dublett") || page.body.contains("dublett"),
        "{}",
        page.body
    );
    assert!(page.body.contains("Godkjenn uka"), "{}", page.body);
}

#[tokio::test]
async fn reverting_into_a_running_conflict_is_refused() {
    let (clock, app) = clocked().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    // Bob's running timer; the admin ends it by giving it an end time.
    bob.post("/timer/start", &[]).await;
    let id = last_entry_id(&app).await;
    clock.advance(SignedDuration::from_mins(60));
    let res = admin
        .post(
            &format!("/entries/{id}"),
            &[("date", "2026-12-20"), ("start", "13:00"), ("end", "13:30")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(entry(&app, id).await.unwrap().end.is_some());
    // Bob starts another timer; going back to "running" would be a second one.
    bob.post("/timer/start", &[]).await;
    let id_text = id.to_string();
    let res = bob
        .post("/review/revert", &[("kind", "entry"), ("id", &id_text)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    let e = entry(&app, id).await.unwrap();
    assert!(e.end.is_some());
    assert_eq!(e.review_reason, Some(ReviewReason::EditedByOther));
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE end_at IS NULL")
            .await,
        1
    );
    let _ = b;
}

// ---------------------------------------------------------------------------
// Fix round 1 (review probes and rulings)
// ---------------------------------------------------------------------------

/// The database as one string, to see that a refused request changed nothing.
async fn fingerprint(app: &App) -> String {
    db(app, |c| {
        let mut out = String::new();
        for sql in [
            "SELECT group_concat(id || status || COALESCE(review_reason,'') || start_at
                    || COALESCE(end_at,'') || description || updated_at, '|') FROM time_entries",
            "SELECT group_concat(id || status || day || COALESCE(minutes, '') || updated_at, '|')
               FROM absences",
            "SELECT group_concat(id || entry_id, '|') FROM breaks",
            "SELECT name || admin_sees_all || max_timer_hours || holiday_calendar
               FROM organisations WHERE id = 1",
            "SELECT group_concat(user_id || valid_from || COALESCE(weekly_target_min,''), '|')
               FROM member_targets",
            "SELECT CAST(COUNT(*) AS TEXT) FROM audit_log",
        ] {
            let v: Option<String> = c.query_row(sql, [], |r| r.get(0))?;
            out.push_str(&v.unwrap_or_default());
            out.push('#');
        }
        Ok(out)
    })
    .await
}

async fn updated_at(app: &App, table: &'static str, id: i64) -> String {
    db(app, move |c| {
        c.query_row(
            &format!("SELECT updated_at FROM {table} WHERE id = ?1"),
            [id],
            |r| r.get(0),
        )
    })
    .await
}

/// Probe p04: an admin's change to a viewer's time can be settled by the
/// viewer.
#[tokio::test]
async fn a_viewer_settles_changes_to_their_own_time() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut vera = Web::new(&app, "vera", "viewer").await;
    let v = uid(&app, "vera").await;
    for _ in 0..2 {
        let id = model_entry(&app, v, "2026-12-11T07:00:00Z", "2026-12-11T15:00:00Z").await;
        let res = admin
            .post(&format!("/entries/{id}"), &edit_form("09:00"))
            .await;
        assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
        assert_eq!(
            entry(&app, id).await.unwrap().review_reason,
            Some(ReviewReason::EditedByOther)
        );
    }
    let page = vera.get("/review").await;
    assert!(page.body.contains("/review/approve"), "{}", page.body);
    assert!(page.body.contains("/review/revert"), "{}", page.body);
    let first = last_entry_id(&app).await - 1;
    let id_text = first.to_string();
    let res = vera
        .post("/review/approve", &[("kind", "entry"), ("id", &id_text)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let second = (first + 1).to_string();
    let res = vera
        .post("/review/revert", &[("kind", "entry"), ("id", &second)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(pending(&app, v).await.is_empty());
    assert_eq!(
        entry(&app, first + 1).await.unwrap().start,
        at("2026-12-11T07:00:00Z")
    );
}

/// An organisation 2 with a person carol, her entry and her absence.
async fn other_org(app: &App) -> (i64, i64, i64) {
    app.exec("INSERT INTO organisations (id, name) VALUES (2, 'Other')".into())
        .await;
    let c = add_user(app, "carol", "editor").await;
    app.exec(format!(
        "INSERT OR REPLACE INTO members (user_id, org_id) VALUES ({c}, 2);
         INSERT INTO time_entries (org_id, user_id, start_at, end_at, source, status, review_reason)
           VALUES (2, {c}, '2026-12-11T07:00:00Z', '2026-12-11T09:00:00Z', 'manual',
                   'needs_review', 'edited_by_other');
         INSERT INTO absences (org_id, user_id, day, kind, minutes)
           VALUES (2, {c}, '2026-12-09', 'sickness', 60);"
    ))
    .await;
    let e = app.count("SELECT MAX(id) FROM time_entries").await;
    let a = app.count("SELECT MAX(id) FROM absences").await;
    (c, e, a)
}

/// Probe p05: an administrator never reaches another organisation's people.
#[tokio::test]
async fn an_admin_never_reaches_another_organisations_people() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let (c, e, a) = other_org(&app).await;
    let before = fingerprint(&app).await;
    for path in [
        format!("/entries?user={c}"),
        format!("/?user={c}"),
        format!("/absences?user={c}"),
        format!("/review?user={c}"),
        format!("/entries/new?user={c}"),
        format!("/entries/{e}"),
        format!("/absences/{a}"),
        format!("/settings/org/people/{c}"),
    ] {
        let res = admin.get(&path).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{path}: {}", res.body);
    }
    let (c_s, e_s, a_s) = (c.to_string(), e.to_string(), a.to_string());
    for (path, form) in [
        (format!("/entries/{e}"), vec![("description", "x")]),
        (format!("/entries/{e}/breaks"), vec![("minutes", "5")]),
        (format!("/absences/{a}"), vec![("note", "x")]),
        ("/timer/stop".to_string(), vec![("user", c_s.as_str())]),
        (
            "/review/approve".to_string(),
            vec![("kind", "entry"), ("id", e_s.as_str())],
        ),
        (
            "/review/revert".to_string(),
            vec![("kind", "absence"), ("id", a_s.as_str())],
        ),
        (format!("/settings/org/people/{c}"), vec![("target", "10")]),
    ] {
        let res = admin.post(&path, &form).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{path}: {}", res.body);
    }
    assert_eq!(before, fingerprint(&app).await);
    let page = admin.get("/entries").await;
    assert!(!page.body.contains(">carol<"), "{}", page.body);
}

/// Probe p06: a kit administrator who is a member of another organisation is
/// no administrator of this one (and sees only the people of his own).
#[tokio::test]
async fn an_admin_of_another_organisation_does_not_see_this_ones_people() {
    let app = app().await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let id = own_entry(&mut bob).await;
    let b = uid(&app, "bob").await;
    app.exec("INSERT INTO organisations (id, name) VALUES (2, 'Other')".into())
        .await;
    let d = add_user(&app, "dave", "admin").await;
    app.exec(format!(
        "INSERT OR REPLACE INTO members (user_id, org_id) VALUES ({d}, 2)"
    ))
    .await;
    let mut dave = Web::anonymous(&app);
    let res = dave
        .post(
            "/login",
            &[("username", "dave"), ("password", common::PASSWORD)],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    for path in [
        format!("/entries?user={b}"),
        format!("/entries/{id}"),
        format!("/review?user={b}"),
    ] {
        let res = dave.get(&path).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{path}");
    }
    let res = dave
        .post(&format!("/entries/{id}"), &edit_form("09:00"))
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    // He administers his own organisation now: the picker is there, and
    // names only the people of that one.
    let page = dave.get("/entries").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(!page.body.contains("bob"), "{}", page.body);
    assert!(page.body.contains(r#"name="user""#), "{}", page.body);
    assert!(page.body.contains("dave"), "{}", page.body);
}

/// Probe p09: an admin who saves unchanged data marks nothing, also after an
/// approval.
#[tokio::test]
async fn saving_unchanged_data_as_admin_marks_nothing() {
    let (clock, app) = clocked().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let id = own_entry(&mut bob).await;
    let same = [
        ("date", "2026-12-11"),
        ("start", "08:00"),
        ("end", "16:00"),
        ("description", ""),
    ];
    let res = admin.post(&format!("/entries/{id}"), &same).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(entry(&app, id).await.unwrap().status, Status::Ok);
    admin
        .post(&format!("/entries/{id}"), &edit_form("08:00"))
        .await;
    clock.advance(SignedDuration::from_mins(1));
    bob.post(
        "/review/approve",
        &[("kind", "entry"), ("id", &id.to_string())],
    )
    .await;
    admin
        .post(&format!("/entries/{id}"), &edit_form("08:00"))
        .await;
    assert_eq!(entry(&app, id).await.unwrap().status, Status::Ok);
    let flags = db(&app, move |c| for_subject(c, Subject::Entry(id)))
        .await
        .iter()
        .filter(|r| r.action == "flag")
        .count();
    assert_eq!(flags, 1);
}

/// Probe p10: "approve the week" follows the organisation's local days.
#[tokio::test]
async fn approve_week_follows_local_days() {
    let (clock, app) = clocked().await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    // Sunday 13 December 23:30 Oslo = 22:30Z (week 50).
    let sun = model_entry(&app, b, "2026-12-13T22:30:00Z", "2026-12-13T22:50:00Z").await;
    // Monday 14 December 00:30 Oslo = Sunday 23:30Z (week 51).
    let mon = model_entry(&app, b, "2026-12-13T23:30:00Z", "2026-12-13T23:50:00Z").await;
    flag(&app, sun, "auto_closed").await;
    flag(&app, mon, "auto_closed").await;
    app.exec(format!(
        "INSERT INTO absences (org_id, user_id, day, kind, minutes, status, review_reason)
           VALUES (1, {b}, '2026-12-13', 'sickness', 60, 'needs_review', 'edited_by_other'),
                  (1, {b}, '2026-12-14', 'sickness', 60, 'needs_review', 'edited_by_other')"
    ))
    .await;
    clock.advance(SignedDuration::from_mins(2));
    let res = bob
        .post("/review/approve-week", &[("week", "2026-W50")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    assert_eq!(entry(&app, sun).await.unwrap().status, Status::Ok);
    assert_eq!(entry(&app, mon).await.unwrap().status, Status::NeedsReview);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM absences WHERE status = 'ok'")
            .await,
        1
    );
    let abs = app
        .count("SELECT id FROM absences WHERE day = '2026-12-13'")
        .await;
    assert_eq!(
        updated_at(&app, "absences", abs).await,
        "2026-12-20T12:02:00Z"
    );
    assert_eq!(
        updated_at(&app, "time_entries", sun).await,
        "2026-12-20T12:02:00Z"
    );
}

/// Probe p12 and M9: an admin's stop in the same second as the person's start
/// never deletes the person's entry, and the admin stays on their page.
#[tokio::test]
async fn an_admins_stop_in_the_same_second_keeps_the_entry() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    bob.post("/timer/start", &[]).await;
    let id = last_entry_id(&app).await;
    let res = admin.post("/timer/stop", &[("user", &b.to_string())]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), format!("/?user={b}"));
    let e = entry(&app, id).await.expect("bob's entry is kept");
    assert!(e.end.is_none());
    assert_eq!(e.status, Status::Ok);
    let page = admin.get(&format!("/?user={b}")).await;
    assert!(
        page.body.contains("started this very second"),
        "{}",
        page.body
    );
}

/// Probe p13: the app's own reason stays visible after an admin's change.
#[tokio::test]
async fn an_admin_change_keeps_the_first_reason_visible() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    let id = model_entry(&app, b, "2026-12-11T07:00:00Z", "2026-12-11T19:00:00Z").await;
    flag(&app, id, "auto_closed").await;
    admin
        .post(
            &format!("/entries/{id}"),
            &[
                ("date", "2026-12-11"),
                ("start", "08:00"),
                ("end", "20:00"),
                ("description", "looked"),
            ],
        )
        .await;
    let items = pending(&app, b).await;
    assert_eq!(items[0].reason, ReviewReason::EditedByOther);
    assert_eq!(items[0].first_reason, Some(ReviewReason::AutoClosed));
    let page = bob.get("/review").await;
    assert!(page.body.contains("Closed automatically"), "{}", page.body);
    assert!(page.body.contains("Changed by root"), "{}", page.body);
    // Undoing brings the app's reason back; approving clears both.
    let id_text = id.to_string();
    bob.post("/review/revert", &[("kind", "entry"), ("id", &id_text)])
        .await;
    assert_eq!(
        entry(&app, id).await.unwrap().review_reason,
        Some(ReviewReason::AutoClosed)
    );
}

/// R2: an undo never undoes the person's own edits; once the person changed
/// the entry (or one of its breaks) after the admin, the undo is refused.
#[tokio::test]
async fn undo_is_refused_after_the_persons_own_edit() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    // The person edits the entry itself.
    let id = own_entry(&mut bob).await;
    admin
        .post(&format!("/entries/{id}"), &edit_form("09:00"))
        .await;
    assert!(pending(&app, b).await[0].revertible);
    bob.post(&format!("/entries/{id}"), &edit_form("10:00"))
        .await;
    let items = pending(&app, b).await;
    assert!(!items[0].revertible);
    let page = bob.get("/review").await;
    assert!(!page.body.contains("/review/revert"), "{}", page.body);
    let id_text = id.to_string();
    let res = bob
        .post("/review/revert", &[("kind", "entry"), ("id", &id_text)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    let e = entry(&app, id).await.unwrap();
    assert_eq!(e.start, at("2026-12-11T09:00:00Z"));
    assert_eq!(e.review_reason, Some(ReviewReason::EditedByOther));
    let after = bob.get("/review").await;
    assert!(after.body.contains("changed it since"), "{}", after.body);
    // Bob approves it; the admin changes it again, and bob adds a break.
    bob.post("/review/approve", &[("kind", "entry"), ("id", &id_text)])
        .await;
    admin
        .post(&format!("/entries/{id}"), &edit_form("11:00"))
        .await;
    bob.post(&format!("/entries/{id}/breaks"), &[("minutes", "15")])
        .await;
    let res = bob
        .post("/review/revert", &[("kind", "entry"), ("id", &id_text)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    assert_eq!(
        entry(&app, id).await.unwrap().start,
        at("2026-12-11T10:00:00Z")
    );
    let refused = db(&app, move |c| {
        let org = org::org(c, ORG_ID)?;
        Ok(review::revert(
            c,
            now(),
            Actor::User(b),
            &org,
            Subject::Entry(id),
        ))
    })
    .await;
    assert!(matches!(refused, Err(ReviewError::EditedSince)));
    // The same for an absence.
    db(&app, move |c| {
        org::set_weekly_target(c, b, date(2025, 1, 6), Some(2250))
    })
    .await;
    bob.post(
        "/absences",
        &[("day", "2026-12-08"), ("full_day", "false"), ("hours", "2")],
    )
    .await;
    let aid = app.count("SELECT MAX(id) FROM absences").await;
    admin
        .post(
            &format!("/absences/{aid}"),
            &[("day", "2026-12-08"), ("full_day", "false"), ("hours", "3")],
        )
        .await;
    bob.post(
        &format!("/absences/{aid}"),
        &[("day", "2026-12-08"), ("full_day", "false"), ("hours", "4")],
    )
    .await;
    let refused = db(&app, move |c| {
        let org = org::org(c, ORG_ID)?;
        Ok(review::revert(
            c,
            now(),
            Actor::User(b),
            &org,
            Subject::Absence(aid),
        ))
    })
    .await;
    assert!(matches!(refused, Err(ReviewError::EditedSince)));
}

/// M5: the admin's person form saves the target and the days only; the
/// person's pins and workout project stay as the person left them.
#[tokio::test]
async fn the_admins_person_form_leaves_the_persons_own_settings() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    admin
        .post("/settings/projects/new", &[("name", "Kurs")])
        .await;
    let p = app.count("SELECT MAX(id) FROM projects").await;
    // The admin opens bob's form, then bob pins a project and picks it for
    // workouts, then the admin saves.
    admin.get(&format!("/settings/org/people/{b}")).await;
    let p_text = p.to_string();
    let res = bob
        .post(
            "/settings/me",
            &[
                ("pins", "1"),
                ("pinned", &p_text),
                ("workout_project_id", &p_text),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let res = admin
        .post(
            &format!("/settings/org/people/{b}"),
            &[("target", "30"), ("vacation_days", "20")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let member = db(&app, move |c| org::ensure_member(c, b)).await;
    assert_eq!(member.workout_project_id, Some(p));
    assert_eq!(app.count("SELECT COUNT(*) FROM pinned_projects").await, 1);
    // M6: bob sees who changed his target and days, and when.
    let me = bob.get("/settings/me").await;
    assert!(me.body.contains("Changed by root on"), "{}", me.body);
    assert!(me.body.contains("From Dec 14, 2026: 30 h"), "{}", me.body);
    assert!(me.body.contains("2026: 20 vacation days"), "{}", me.body);
}

/// R3: the time zone has one source, the kit's setting (which the General
/// page writes); the organisation row has no copy.
#[tokio::test]
async fn the_time_zone_is_the_kits_setting() {
    let app = app().await;
    db(&app, |c| {
        vole_kit::db::settings::set(c, vole_kit::db::settings::TIMEZONE, "America/New_York")
    })
    .await;
    assert_eq!(
        db(&app, |c| org::org(c, ORG_ID)).await.timezone,
        "America/New_York"
    );
    let gone = app
        .puffin
        .core
        .with_conn(|c| {
            c.query_row("SELECT timezone FROM organisations", [], |r| {
                r.get::<_, String>(0)
            })
        })
        .await;
    assert!(gone.is_err());
    // A setting that is no zone falls back to the default.
    db(&app, |c| {
        vole_kit::db::settings::set(c, vole_kit::db::settings::TIMEZONE, "Mars/Olympus")
    })
    .await;
    assert_eq!(
        db(&app, |c| org::org(c, ORG_ID)).await.timezone,
        "Europe/Oslo"
    );
}

// ---------------------------------------------------------------------------
// Follow-ups: refused zone stays, marking in the model, later app changes,
// organisation membership and viewers.
// ---------------------------------------------------------------------------

/// A zone of `user` named "Office" on a new project, and a refused stay of
/// it that began at `start` (UTC). Returns the refusal's id.
async fn refused_stay(app: &App, user: i64, start: &'static str) -> i64 {
    db(app, move |c| {
        let zone_id: i64 = match c
            .query_row("SELECT id FROM zones WHERE user_id = ?1", [user], |r| {
                r.get(0)
            })
            .optional()?
        {
            Some(id) => id,
            None => {
                c.execute(
                    "INSERT INTO projects (org_id, name, color) VALUES (1, 'Praksis', 'teal')",
                    [],
                )?;
                let project = c.last_insert_rowid();
                punctual_puffin::zones::insert(
                    c,
                    at("2026-12-01T08:00:00Z"),
                    Actor::User(user),
                    user,
                    &punctual_puffin::zones::ZoneInput {
                        project_id: Some(project),
                        ..punctual_puffin::zones::ZoneInput::new("Office")
                    },
                )
                .unwrap()
            }
        };
        c.execute(
            "INSERT INTO zone_refusals (zone_id, user_id, zone_start_at, created_at)
             VALUES (?1, ?2, ?3, ?3)",
            rusqlite::params![zone_id, user, start],
        )?;
        Ok(c.last_insert_rowid())
    })
    .await
}

async fn seen_at(app: &App, id: i64) -> Option<String> {
    db(app, move |c| {
        c.query_row(
            "SELECT seen_at FROM zone_refusals WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
    })
    .await
}

#[tokio::test]
async fn a_refused_zone_stay_needs_a_look_until_the_person_has_seen_it() {
    let app = app().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    // Thursday 10 December, 08:00 in Oslo.
    let id = refused_stay(&app, b, "2026-12-10T07:00:00Z").await;
    let items = pending(&app, b).await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].subject, Subject::ZoneRefusal(id));
    assert!(!items[0].revertible);

    let page = bob.get("/review").await;
    assert!(
        page.body.contains("Zone stay not recorded"),
        "{}",
        page.body
    );
    assert!(page.body.contains(">Office<"), "{}", page.body);
    assert!(page.body.contains("from 08:00"), "{}", page.body);
    assert!(page.body.contains("icons.svg#signal"), "{}", page.body);
    assert!(
        page.body.contains(r#"href="/entries?week=2026-W50""#),
        "{}",
        page.body
    );
    assert!(page.body.contains(r#"name="kind" value="refusal""#));
    assert!(!page.body.contains("/review/revert"), "{}", page.body);
    let count = bob.get("/review/count").await;
    assert!(count.body.contains(r#""count":1"#), "{}", count.body);

    // An administrator sees it on bob's list, but only bob settles it.
    let other = admin.get(&format!("/review?user={b}")).await;
    assert!(other.body.contains("Zone stay not recorded"));
    let id_text = id.to_string();
    let form = [("kind", "refusal"), ("id", id_text.as_str())];
    let res = admin.post("/review/approve", &form).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    assert_eq!(seen_at(&app, id).await, None);

    let res = bob.post("/review/approve", &form).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(seen_at(&app, id).await, Some("2026-12-20T12:00:00Z".into()));
    assert!(pending(&app, b).await.is_empty());
    let log = db(&app, move |c| for_subject(c, Subject::ZoneRefusal(id))).await;
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].action, "approve");
    assert_eq!(log[0].actor_user_id, Some(b));

    // Approving the week covers refused stays of that week only.
    let in_week = refused_stay(&app, b, "2026-12-13T20:00:00Z").await;
    let next_week = refused_stay(&app, b, "2026-12-14T07:00:00Z").await;
    let res = bob
        .post("/review/approve-week", &[("week", "2026-W50")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(seen_at(&app, in_week).await.is_some());
    assert_eq!(seen_at(&app, next_week).await, None);
    assert_eq!(pending(&app, b).await.len(), 1);
    // Another person's refusal is not found by bob.
    let c = add_user(&app, "carol", "editor").await;
    let carols = refused_stay(&app, c, "2026-12-10T07:00:00Z").await;
    let carols_text = carols.to_string();
    let res = bob
        .post(
            "/review/approve",
            &[("kind", "refusal"), ("id", carols_text.as_str())],
        )
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(seen_at(&app, carols).await, None);
}

/// Whether entry or absence `subject` is marked as changed by another, with
/// one `flag` row by the administrator `by`.
async fn marked(app: &App, subject: Subject, by: i64) -> bool {
    let log = db(app, move |c| for_subject(c, subject)).await;
    let flags: Vec<_> = log.iter().filter(|r| r.action == "flag").collect();
    let table = match subject {
        Subject::Absence(_) => "absences",
        _ => "time_entries",
    };
    let id = subject.id();
    let reason: Option<String> = db(app, move |c| {
        c.query_row(
            &format!("SELECT review_reason FROM {table} WHERE id = ?1"),
            [id],
            |r| r.get(0),
        )
    })
    .await;
    flags.len() == 1
        && flags[0].actor_user_id == Some(by)
        && reason.as_deref() == Some("edited_by_other")
}

#[tokio::test]
async fn every_model_path_marks_a_change_by_another() {
    let app = app().await;
    let _admin = Web::new(&app, "root", "admin").await;
    let root = uid(&app, "root").await;
    let b = add_user(&app, "bob", "editor").await;
    let admin = Actor::User(root);
    // An entry the administrator adds for bob.
    let input = EntryInput {
        project_id: None,
        description: String::new(),
        start: at("2026-12-10T07:00:00Z"),
        end: Some(at("2026-12-10T15:00:00Z")),
        tag_ids: Vec::new(),
    };
    let added = db(&app, move |c| {
        Ok(entries::insert(c, now(), admin, ORG_ID, b, &input, Source::Manual).unwrap())
    })
    .await;
    assert!(marked(&app, Subject::Entry(added), root).await);
    // Bob's own entries, changed by the administrator through the model.
    let changed = model_entry(&app, b, "2026-12-09T07:00:00Z", "2026-12-09T15:00:00Z").await;
    db(&app, move |c| {
        let input = EntryInput {
            project_id: None,
            description: "fixed".into(),
            start: at("2026-12-09T07:00:00Z"),
            end: Some(at("2026-12-09T15:00:00Z")),
            tag_ids: Vec::new(),
        };
        entries::update(c, now(), admin, ORG_ID, changed, &input).unwrap();
        Ok(())
    })
    .await;
    assert!(marked(&app, Subject::Entry(changed), root).await);
    let with_break = model_entry(&app, b, "2026-12-08T07:00:00Z", "2026-12-08T15:00:00Z").await;
    db(&app, move |c| {
        entries::breaks::add_break(
            c,
            now(),
            admin,
            ORG_ID,
            with_break,
            punctual_puffin::period::BreakSpan::Minutes(30),
        )
        .unwrap();
        Ok(())
    })
    .await;
    assert!(marked(&app, Subject::Entry(with_break), root).await);
    // The person's own change, and the app's, mark nothing.
    let own = model_entry(&app, b, "2026-12-07T07:00:00Z", "2026-12-07T15:00:00Z").await;
    db(&app, move |c| {
        entries::breaks::add_break(
            c,
            now(),
            Actor::User(b),
            ORG_ID,
            own,
            punctual_puffin::period::BreakSpan::Minutes(30),
        )
        .unwrap();
        Ok(())
    })
    .await;
    assert_eq!(entry(&app, own).await.unwrap().status, Status::Ok);
    // An absence the administrator adds.
    let absence = db(&app, move |c| {
        let org = org::org(c, ORG_ID)?;
        let member = org::ensure_member(c, b)?;
        Ok(absences::insert(
            c,
            now(),
            admin,
            &org,
            b,
            &AbsenceInput {
                day: date(2026, 12, 11),
                kind: AbsenceKind::Sickness,
                minutes: Some(60),
                full_day: false,
                note: String::new(),
            },
            &member,
        )
        .unwrap())
    })
    .await;
    assert!(marked(&app, Subject::Absence(absence), root).await);
}

#[tokio::test]
async fn the_model_refuses_a_stop_by_another_in_the_same_second() {
    let app = app().await;
    let _admin = Web::new(&app, "root", "admin").await;
    let root = uid(&app, "root").await;
    let b = add_user(&app, "bob", "editor").await;
    let started = db(&app, move |c| {
        Ok(entries::timer::start_timer(c, now(), Actor::User(b), ORG_ID, b, None, "").unwrap())
    })
    .await;
    let stopped = db(&app, move |c| {
        Ok(entries::timer::stop_timer(
            c,
            now(),
            Actor::User(root),
            ORG_ID,
            b,
            entries::timer::StopReason::Other,
        ))
    })
    .await;
    assert!(matches!(stopped, Err(entries::EntryError::JustStarted)));
    let e = entry(&app, started.entry_id).await.expect("kept");
    assert!(e.end.is_none());
    assert_eq!(e.status, Status::Ok);
    // A second later the stop goes through, for review.
    let later = now() + SignedDuration::from_secs(1);
    db(&app, move |c| {
        entries::timer::stop_timer(
            c,
            later,
            Actor::User(root),
            ORG_ID,
            b,
            entries::timer::StopReason::Other,
        )
        .unwrap();
        Ok(())
    })
    .await;
    let e = entry(&app, started.entry_id).await.unwrap();
    assert_eq!(e.end, Some(later));
    assert_eq!(e.review_reason, Some(ReviewReason::StoppedByOther));
    // The person's own double tap still drops the empty timer.
    let again = db(&app, move |c| {
        Ok(entries::timer::start_timer(c, later, Actor::User(b), ORG_ID, b, None, "").unwrap())
    })
    .await;
    db(&app, move |c| {
        entries::timer::stop_timer(
            c,
            later,
            Actor::User(b),
            ORG_ID,
            b,
            entries::timer::StopReason::Person,
        )
        .unwrap();
        Ok(())
    })
    .await;
    assert!(entry(&app, again.entry_id).await.is_none());
}

#[tokio::test]
async fn undo_is_refused_after_the_app_changed_it() {
    // Probe r09: the administrator edits bob's running timer, the app closes
    // it at the longest timer later; undoing would reopen a timer that has
    // "run" for half a day.
    let (clock, app) = clocked().await;
    let mut admin = Web::new(&app, "root", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    let start = now() - SignedDuration::from_hours(1);
    let id = db(&app, move |c| {
        Ok(
            entries::timer::start_timer(c, start, Actor::User(b), ORG_ID, b, None, "")
                .unwrap()
                .entry_id,
        )
    })
    .await;
    let res = admin
        .post(
            &format!("/entries/{id}"),
            &[
                ("date", "2026-12-20"),
                ("start", "12:00"),
                ("end", ""),
                ("description", "by root"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        entry(&app, id).await.unwrap().review_reason,
        Some(ReviewReason::EditedByOther)
    );
    assert!(pending(&app, b).await[0].revertible);
    let later = now() + SignedDuration::from_hours(13);
    clock.set(later);
    let closed = db(&app, move |c| {
        entries::timer::close_stale(c, later, ORG_ID, 12)
    })
    .await;
    assert_eq!(closed, vec![id]);
    assert!(!pending(&app, b).await[0].revertible);
    let refused = db(&app, move |c| {
        let org = org::org(c, ORG_ID)?;
        Ok(review::revert(
            c,
            later,
            Actor::User(b),
            &org,
            Subject::Entry(id),
        ))
    })
    .await;
    assert!(matches!(refused, Err(ReviewError::ChangedSince)));
    let res = bob
        .post(
            "/review/revert",
            &[("kind", "entry"), ("id", &id.to_string())],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    let page = bob.get("/review").await;
    assert!(
        page.body.contains("The app has changed it since"),
        "{}",
        page.body
    );
    assert!(entry(&app, id).await.unwrap().end.is_some());
}

/// Nit N5: an administrator whose member row is in another organisation
/// works in that organisation (the settings of it are his), and does not
/// reach this organisation's settings or people.
#[tokio::test]
async fn an_admin_of_another_organisation_does_not_reach_these_settings() {
    let app = app().await;
    let _root = Web::new(&app, "root", "admin").await;
    let b = add_user(&app, "bob", "editor").await;
    app.exec("INSERT INTO organisations (id, name) VALUES (2, 'Other')".into())
        .await;
    let d = add_user(&app, "dave", "admin").await;
    app.exec(format!(
        "INSERT OR REPLACE INTO members (user_id, org_id) VALUES ({d}, 2)"
    ))
    .await;
    let mut dave = Web::anonymous(&app);
    let res = dave
        .post(
            "/login",
            &[("username", "dave"), ("password", common::PASSWORD)],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    let first = db(&app, |c| org::org(c, ORG_ID)).await;
    let before = fingerprint(&app).await;
    // The people of the first organisation are not his to see or change.
    let person = format!("/settings/org/people/{b}");
    assert_eq!(dave.get(&person).await.status, StatusCode::NOT_FOUND);
    let res = dave.post(&person, &[("target", "10")]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(before, fingerprint(&app).await);
    // The organisation page is his own organisation's, with its people.
    let page = dave.get("/settings/org").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("dave"), "{}", page.body);
    assert!(!page.body.contains("bob"), "{}", page.body);
    let res = dave
        .post(
            "/settings/org",
            &[
                ("name", "Taken"),
                ("holiday_calendar", "none"),
                ("admin_sees_all", "true"),
                ("max_timer_hours", "8"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // It changed his organisation, not the first one.
    assert_eq!(db(&app, |c| org::org(c, 2)).await.name, "Taken");
    assert_eq!(db(&app, |c| org::org(c, ORG_ID)).await, first);
}

/// Nit N6: a viewer's settings are shown read-only, and their review list
/// has no "Fix" (the page it opens is read-only for them).
#[tokio::test]
async fn a_viewer_sees_read_only_settings_and_no_fix() {
    let app = app().await;
    let mut vera = Web::new(&app, "vera", "viewer").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let v = uid(&app, "vera").await;
    let b = uid(&app, "bob").await;
    for user in [v, b] {
        let id = model_entry(&app, user, "2026-12-11T07:00:00Z", "2026-12-11T15:00:00Z").await;
        flag(&app, id, "auto_closed").await;
    }
    let me = vera.get("/settings/me").await;
    assert!(
        me.body
            .contains(r#"<fieldset class="pf-readonly" disabled>"#),
        "{}",
        me.body
    );
    let review = vera.get("/review").await;
    assert!(review.body.contains("/review/approve"), "{}", review.body);
    assert!(!review.body.contains("<span>Fix</span>"), "{}", review.body);
    // An editor keeps both.
    let me = bob.get("/settings/me").await;
    assert!(!me.body.contains("pf-readonly"), "{}", me.body);
    let review = bob.get("/review").await;
    assert!(review.body.contains("<span>Fix</span>"), "{}", review.body);
}

#[tokio::test]
async fn the_review_count_is_that_of_the_persons_own_org() {
    let app = app().await;
    let alice = add_user(&app, "alice", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = uid(&app, "bob").await;
    let second = add_org(&app, "Andre").await;
    put_in_org(&app, b, second, false).await;
    for (org, user) in [(1, alice), (second, b)] {
        app.exec(format!(
            "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source, status, review_reason)
             VALUES ({org}, {user}, '2026-12-11T07:00:00Z', '2026-12-11T15:00:00Z', 'manual',
                     'needs_review', 'edited_by_other')"
        ))
        .await;
    }
    let count = bob.get("/review/count").await;
    assert!(count.body.contains(r#""count":1"#), "{}", count.body);
}
