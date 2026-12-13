//! Absences, the weekly target, the vacation balance and a person's own
//! settings (`/settings/me`).

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use common::{App, HOST, Web};
use jiff::{Timestamp, civil::date};
use punctual_puffin::absences::{self, Absence, AbsenceError, AbsenceInput};
use punctual_puffin::audit::{Actor, Subject, for_subject};
use punctual_puffin::clock::ManualClock;
use punctual_puffin::db::Source;
use punctual_puffin::entries::{self, EntryInput};
use punctual_puffin::org::{self, DEFAULT_ORG_ID as ORG_ID};
use punctual_puffin::period::{self, HolidayCalendar};
use punctual_puffin::projects::{self, ProjectInput};
use punctual_puffin::summary::{self, AbsenceKind};
use rusqlite::Connection;
use tower::ServiceExt as _;

fn at(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Friday 11 December 2026, 10:00 in Oslo.
fn t0() -> Timestamp {
    at("2026-12-11T09:00:00Z")
}

async fn app() -> App {
    App::with_clock(Arc::new(ManualClock::new(t0()))).await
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

/// Sets the weekly target of `user` from early 2025 on.
async fn set_target(app: &App, user: i64, minutes: Option<i64>) {
    db(app, move |c| {
        org::set_weekly_target(c, user, date(2025, 1, 6), minutes)
    })
    .await;
}

/// The weekly target of `user` in effect on `day`.
async fn target_at(app: &App, user: i64, day: jiff::civil::Date) -> Option<i64> {
    db(app, move |c| Ok(org::target_plan(c, user)?.at(day))).await
}

/// The vacation days `user` has set for `year`.
async fn days_set(app: &App, user: i64, year: i16) -> Option<i64> {
    db(app, move |c| org::vacation_days_set(c, user, year)).await
}

async fn project(app: &App, name: &'static str, counts: bool) -> i64 {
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
                counts_toward_target: counts,
            },
        )
        .unwrap())
    })
    .await
}

async fn absences_of(app: &App, user: i64) -> Vec<Absence> {
    db(app, move |c| {
        absences::list_range(c, ORG_ID, user, date(2000, 1, 1), date(2100, 12, 31))
    })
    .await
}

/// Adds an entry for `user` on the local day `day` from `from` to `to`.
async fn work(app: &App, user: i64, project: i64, day: &'static str, from: &str, to: &str) {
    let tz = period::tz_from_name("Europe/Oslo");
    let input = EntryInput {
        project_id: Some(project),
        description: String::new(),
        start: period::parse_local(day, from, &tz).unwrap(),
        end: Some(period::parse_local(day, to, &tz).unwrap()),
        tag_ids: Vec::new(),
    };
    db(app, move |c| {
        Ok(entries::insert(
            c,
            t0(),
            Actor::User(user),
            ORG_ID,
            user,
            &input,
            Source::Manual,
        )
        .unwrap())
    })
    .await;
}

/// The stored totals of `user` for 2026-W50.
async fn week_totals(app: &App, user: i64) -> summary::Totals {
    db(app, move |c| {
        let o = org::org(c, ORG_ID)?;
        summary::load_range(c, &o, user, date(2026, 12, 7), date(2026, 12, 13))
    })
    .await
}

/// The pinned project ids of `user`, in order.
async fn pinned(app: &App, user: i64) -> Vec<i64> {
    db(app, move |c| {
        Ok(projects::pinned(c, ORG_ID, user)?
            .iter()
            .map(|p| p.id)
            .collect())
    })
    .await
}

fn holiday(day: &'static str) -> [(&'static str, &'static str); 3] {
    [("kind", "holiday"), ("day", day), ("full_day", "true")]
}

// ---------------------------------------------------------------------------
// The plan's tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn full_day_uses_weekly_target() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    let res = alice.post("/absences", &holiday("2026-12-07")).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/absences?year=2026");
    let rows = absences_of(&app, alice_id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].day, rows[0].kind, rows[0].minutes, rows[0].full_day),
        (date(2026, 12, 7), AbsenceKind::Holiday, 450, true)
    );
    let log = db(&app, move |c| for_subject(c, Subject::Absence(rows[0].id))).await;
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].action, "create");
    assert_eq!(log[0].actor_user_id, Some(alice_id));
    assert_eq!(log[0].at, t0());
}

#[tokio::test]
async fn full_day_without_target_needs_hours() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    let res = alice.post("/absences", &holiday("2026-12-07")).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        res.body.contains("A full day needs a weekly target"),
        "{}",
        res.body
    );
    // The form keeps what was typed.
    assert!(res.body.contains(r#"value="2026-12-07""#), "{}", res.body);
    assert!(absences_of(&app, alice_id).await.is_empty());
    // The model says the same.
    let err = db(&app, move |c| {
        let member = org::ensure_member(c, alice_id)?;
        let o = org::org(c, ORG_ID)?;
        Ok(absences::insert(
            c,
            t0(),
            Actor::User(alice_id),
            &o,
            alice_id,
            &AbsenceInput {
                day: date(2026, 12, 7),
                kind: AbsenceKind::Sickness,
                minutes: None,
                full_day: true,
                note: String::new(),
            },
            &member,
        ))
    })
    .await;
    assert!(matches!(err, Err(AbsenceError::NeedsHours)), "{err:?}");
    // Hours work without a target.
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "sickness"),
                ("day", "2026-12-07"),
                ("full_day", "false"),
                ("hours", "3,5"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let rows = absences_of(&app, alice_id).await;
    assert_eq!((rows[0].minutes, rows[0].full_day), (210, false));
}

#[tokio::test]
async fn holiday_week_range_skips_weekend() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-12-07"),
                ("to", "2026-12-13"),
                ("full_day", "true"),
                ("note", "Winter break"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let rows = absences_of(&app, alice_id).await;
    assert_eq!(rows.len(), 5);
    let days: Vec<_> = rows.iter().map(|a| a.day).collect();
    assert_eq!(
        days,
        (7..=11).map(|d| date(2026, 12, d)).collect::<Vec<_>>()
    );
    assert!(rows.iter().all(|a| a.full_day && a.minutes == 450));
    assert!(rows.iter().all(|a| a.note == "Winter break"));
    // Christmas week: the public holidays are skipped too (25 December).
    alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-12-21"),
                ("to", "2026-12-27"),
                ("full_day", "true"),
            ],
        )
        .await;
    assert_eq!(absences_of(&app, alice_id).await.len(), 9);
    // A weekend alone has no working day.
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2027-01-02"),
                ("to", "2027-01-03"),
                ("full_day", "true"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(res.body.contains("no working day"), "{}", res.body);
    // A range of hours is not a thing.
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2027-01-04"),
                ("to", "2027-01-08"),
                ("full_day", "false"),
                ("hours", "2"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(absences_of(&app, alice_id).await.len(), 9);
}

#[tokio::test]
async fn day_cannot_exceed_24h() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    let form = [
        ("kind", "sickness"),
        ("day", "2026-12-08"),
        ("full_day", "false"),
        ("hours", "13:20"),
    ];
    let res = alice.post("/absences", &form).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let res = alice.post("/absences", &form).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(res.body.contains("more than 24 hours"), "{}", res.body);
    let rows = absences_of(&app, alice_id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].minutes, 800);
    // The model refuses it as DayOverfull.
    let err = db(&app, move |c| {
        let member = org::ensure_member(c, alice_id)?;
        let o = org::org(c, ORG_ID)?;
        Ok(absences::insert(
            c,
            t0(),
            Actor::User(alice_id),
            &o,
            alice_id,
            &AbsenceInput {
                day: date(2026, 12, 8),
                kind: AbsenceKind::Holiday,
                minutes: Some(800),
                full_day: false,
                note: String::new(),
            },
            &member,
        ))
    })
    .await;
    assert!(
        matches!(err, Err(AbsenceError::DayOverfull(d)) if d == date(2026, 12, 8)),
        "{err:?}"
    );
    // Up to 24 hours in all is fine.
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-12-08"),
                ("full_day", "false"),
                ("hours", "10:40"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
}

#[tokio::test]
async fn weekly_target_parses_comma() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    let res = alice.post("/settings/me", &[("target", "37,5")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // From the Monday of this week (7 December); the week before has none.
    assert_eq!(
        target_at(&app, alice_id, date(2026, 12, 7)).await,
        Some(2250)
    );
    assert_eq!(target_at(&app, alice_id, date(2026, 12, 6)).await, None);
    let page = alice.get("/settings/me").await;
    assert!(page.body.contains(r#"value="37,5""#), "{}", page.body);
    // A point and hours with minutes work too.
    alice.post("/settings/me", &[("target", "40.25")]).await;
    assert_eq!(
        target_at(&app, alice_id, date(2026, 12, 11)).await,
        Some(2415)
    );
    // Empty, or 0: no target, on the pages too.
    for none in ["", "0"] {
        alice.post("/settings/me", &[("target", "40")]).await;
        let res = alice.post("/settings/me", &[("target", none)]).await;
        assert_eq!(res.status, StatusCode::SEE_OTHER, "{none:?}");
        assert_eq!(target_at(&app, alice_id, date(2026, 12, 11)).await, None);
        let week = alice.get("/entries").await;
        assert!(!week.body.contains("counts 0,00 of"), "{}", week.body);
        assert!(!week.body.contains(" of 0,00 h"), "{}", week.body);
    }
}

#[tokio::test]
async fn week_summary_shows_deviation() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    let praksis = project(&app, "Praksis", true).await;
    for day in ["2026-12-07", "2026-12-08", "2026-12-09", "2026-12-10"] {
        work(&app, alice_id, praksis, day, "08:00", "15:30").await;
    }
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "sickness"),
                ("day", "2026-12-11"),
                ("full_day", "true"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let week = alice.get("/entries?week=2026-W50").await;
    assert_eq!(week.status, StatusCode::OK);
    assert!(
        week.body.contains("counts 37,50 of 37,50 h"),
        "{}",
        week.body
    );
    assert!(week.body.contains("text-ok\">0,00</span>"), "{}", week.body);
    // The sick day is listed on its day, and the day's total has it.
    assert!(week.body.contains("Sickness"), "{}", week.body);
    assert!(week.body.contains("Full day · 7,50 h"), "{}", week.body);
    // Today shows the same week.
    let today = alice.get("/").await;
    assert!(
        today.body.contains("text-ok\">0,00</span>"),
        "{}",
        today.body
    );
    assert!(today.body.contains("Sickness"), "{}", today.body);
}

#[tokio::test]
async fn home_work_hours_count_toward_target() {
    let app = app().await;
    Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    let home = project(&app, "Hjemmearbeid", true).await;
    let other = project(&app, "Annet", false).await;
    for day in ["2026-12-07", "2026-12-08", "2026-12-09", "2026-12-10"] {
        work(&app, alice_id, home, day, "08:00", "15:30").await;
    }
    work(&app, alice_id, other, "2026-12-11", "08:00", "15:30").await;
    let t = db(&app, move |c| {
        let o = org::org(c, ORG_ID)?;
        summary::load_range(c, &o, alice_id, date(2026, 12, 7), date(2026, 12, 13))
    })
    .await;
    assert_eq!(t.counted_s, 30 * 3600);
    assert_eq!(t.other_s, 7 * 3600 + 1800);
    assert_eq!(t.deviation_s, Some(-(7 * 3600 + 1800)));
    assert_eq!(period::fmt_hours(t.deviation_s.unwrap()), "\u{2212}7,50");
}

#[tokio::test]
async fn absence_is_not_work() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    let praksis = project(&app, "Praksis", true).await;
    work(&app, alice_id, praksis, "2026-12-07", "08:00", "12:00").await;
    let before = week_totals(&app, alice_id).await;
    alice.post("/absences", &holiday("2026-12-08")).await;
    // A running timer is not in the stored totals.
    alice.post("/timer/start", &[]).await;
    let after = week_totals(&app, alice_id).await;
    assert_eq!(after.counted_s, before.counted_s);
    assert_eq!(after.other_s, before.other_s);
    assert_eq!(after.holiday_s, 450 * 60);
    assert_eq!(after.sickness_s, 0);
    assert_eq!(
        after.deviation_s,
        Some(4 * 3600 + 450 * 60 - (37 * 3600 + 1800))
    );
}

#[tokio::test]
async fn vacation_balance_counts_full_and_partial_days() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    for day in ["2026-06-01", "2026-06-02", "2026-06-03"] {
        let res = alice.post("/absences", &holiday(day)).await;
        assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    }
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-06-04"),
                ("full_day", "false"),
                ("hours", "3,75"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // Sickness and other years do not count.
    alice
        .post(
            "/absences",
            &[
                ("kind", "sickness"),
                ("day", "2026-06-05"),
                ("full_day", "true"),
            ],
        )
        .await;
    alice.post("/absences", &holiday("2027-01-04")).await;
    let page = alice.get("/absences?year=2026").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("3,5 of 25 days used"), "{}", page.body);
    assert!(page.body.contains("21,5 days left"), "{}", page.body);
    assert!(page.body.contains("Holiday 26,25 h"), "{}", page.body);
    let today = alice.get("/").await;
    assert!(today.body.contains("3,5 of 25 days used"), "{}", today.body);
    assert!(today.body.contains("Vacation 2026"), "{}", today.body);
    // The person's own number of days.
    alice.post("/settings/me", &[("vacation_days", "30")]).await;
    let page = alice.get("/absences?year=2026").await;
    assert!(page.body.contains("3,5 of 30 days used"), "{}", page.body);
    assert!(page.body.contains("26,5 days left"), "{}", page.body);
    // Another year keeps its own number (the default).
    let next = alice.get("/absences?year=2027").await;
    assert!(next.body.contains("1 of 25 days used"), "{}", next.body);
}

// ---------------------------------------------------------------------------
// Rulings from the review of the time logic (M1, M2, M3)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn targets_must_split_into_whole_minute_days() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    alice.post("/settings/me", &[("target", "37,5")]).await;
    for bad in ["37,1", "37:31", "120,25", "200", "x"] {
        let res = alice.post("/settings/me", &[("target", bad)]).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert!(res.body.contains("aria-invalid"), "{bad}: {}", res.body);
        assert!(res.body.contains(&format!(r#"value="{bad}""#)), "{bad}");
    }
    assert_eq!(
        target_at(&app, alice_id, date(2026, 12, 11)).await,
        Some(2250)
    );
    // Over 120 hours says so.
    let res = alice.post("/settings/me", &[("target", "121")]).await;
    assert!(res.body.contains("at most 120 hours"), "{}", res.body);
    // The schema holds the line too.
    let refused = db(&app, move |c| {
        Ok(org::set_weekly_target(c, alice_id, date(2026, 12, 7), Some(2251)).is_err())
    })
    .await;
    assert!(refused);
}

#[tokio::test]
async fn a_full_week_of_holiday_has_no_deviation() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    // 37,25 h: a day is 447 minutes, exactly.
    alice.post("/settings/me", &[("target", "37,25")]).await;
    alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-12-07"),
                ("to", "2026-12-11"),
                ("full_day", "true"),
            ],
        )
        .await;
    assert!(
        absences_of(&app, alice_id)
            .await
            .iter()
            .all(|a| a.minutes == 447)
    );
    let week = alice.get("/entries?week=2026-W50").await;
    assert!(
        week.body.contains("counts 37,25 of 37,25 h"),
        "{}",
        week.body
    );
    assert!(week.body.contains("text-ok\">0,00</span>"), "{}", week.body);
}

#[tokio::test]
async fn without_a_target_the_balance_asks_for_one() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    for path in ["/", "/absences"] {
        let page = alice.get(path).await;
        assert!(
            page.body
                .contains("Set a weekly target to see your vacation days."),
            "{path}: {}",
            page.body
        );
        assert!(!page.body.contains("days used"), "{path}");
        assert!(page.body.contains("/settings/me"), "{path}");
    }
}

#[tokio::test]
async fn a_target_change_leaves_past_weeks_alone() {
    // 37,5 hours from March; 30 hours from June.
    let clock = Arc::new(ManualClock::new(at("2026-03-04T09:00:00Z")));
    let app = App::with_clock(clock.clone()).await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    let praksis = project(&app, "Praksis", true).await;
    alice.post("/settings/me", &[("target", "37,5")]).await;
    // 2026-W10: four days of work and a full day of holiday on Friday.
    for day in ["2026-03-02", "2026-03-03", "2026-03-04", "2026-03-05"] {
        work(&app, alice_id, praksis, day, "08:00", "15:30").await;
    }
    alice.post("/absences", &holiday("2026-03-06")).await;
    // Half a day of holiday at 37,5 h a week: 3,75 h.
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-03-10"),
                ("full_day", "false"),
                ("hours", "3,75"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let w10 = |body: &str| {
        assert!(body.contains("counts 37,50 of 37,50 h"), "{body}");
        assert!(body.contains("text-ok\">0,00</span>"), "{body}");
        assert!(body.contains("Full day · 7,50 h"), "{body}");
    };
    w10(&alice.get("/entries?week=2026-W10").await.body);
    // In June the target becomes 30 hours, from that week on.
    clock.set(at("2026-06-10T09:00:00Z"));
    let res = alice.post("/settings/me", &[("target", "30")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        target_at(&app, alice_id, date(2026, 6, 7)).await,
        Some(2250)
    );
    assert_eq!(
        target_at(&app, alice_id, date(2026, 6, 8)).await,
        Some(1800)
    );
    // The past week and its full day are unchanged.
    w10(&alice.get("/entries?week=2026-W10").await.body);
    let t = db(&app, move |c| {
        let o = org::org(c, ORG_ID)?;
        summary::load_range(c, &o, alice_id, date(2026, 3, 2), date(2026, 3, 8))
    })
    .await;
    assert_eq!((t.target_s, t.deviation_s), (Some(2250 * 60), Some(0)));
    let june = alice.get("/entries?week=2026-W24").await;
    assert!(june.body.contains("0,00 of 30,00 h"), "{}", june.body);
    // A full day now is 6 hours; half a day is 3 hours.
    alice.post("/absences", &holiday("2026-06-12")).await;
    alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-06-11"),
                ("full_day", "false"),
                ("hours", "3"),
            ],
        )
        .await;
    let rows = absences_of(&app, alice_id).await;
    let june_full = rows.iter().find(|a| a.day == date(2026, 6, 12)).unwrap();
    assert_eq!((june_full.minutes, june_full.full_day), (360, true));
    // Each part of a day is measured by its own day: 1 + 0,5 + 1 + 0,5.
    let page = alice.get("/absences?year=2026").await;
    assert!(page.body.contains("3 of 25 days used"), "{}", page.body);
    // Editing the note of the March full day keeps its 7,50 hours.
    let march = rows.iter().find(|a| a.day == date(2026, 3, 6)).unwrap().id;
    let res = alice
        .post(
            &format!("/absences/{march}"),
            &[
                ("kind", "holiday"),
                ("day", "2026-03-06"),
                ("full_day", "true"),
                ("note", "Winter"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let a = absences_of(&app, alice_id)
        .await
        .into_iter()
        .find(|a| a.id == march)
        .unwrap();
    assert_eq!((a.minutes, a.note.as_str()), (450, "Winter"));
    w10(&alice.get("/entries?week=2026-W10").await.body);
    // Moving it into June makes it a day of the target there.
    alice
        .post(
            &format!("/absences/{march}"),
            &[
                ("kind", "holiday"),
                ("day", "2026-06-15"),
                ("full_day", "true"),
                ("note", "Winter"),
            ],
        )
        .await;
    let a = absences_of(&app, alice_id)
        .await
        .into_iter()
        .find(|a| a.id == march)
        .unwrap();
    assert_eq!((a.day, a.minutes), (date(2026, 6, 15), 360));
}

#[tokio::test]
async fn vacation_days_belong_to_their_year() {
    let clock = Arc::new(ManualClock::new(at("2026-06-10T09:00:00Z")));
    let app = App::with_clock(clock.clone()).await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    alice.post("/settings/me", &[("vacation_days", "30")]).await;
    alice.post("/absences", &holiday("2026-06-11")).await;
    alice.post("/absences", &holiday("2027-06-10")).await;
    assert_eq!(days_set(&app, alice_id, 2026).await, Some(30));
    // A new year: the form shows that year's days, and the old year keeps 30.
    clock.set(at("2027-01-06T09:00:00Z"));
    let me = alice.get("/settings/me").await;
    assert!(me.body.contains("Vacation days in 2027"), "{}", me.body);
    assert!(
        me.body
            .contains(r#"name="vacation_days" type="text" value="""#),
        "{}",
        me.body
    );
    alice.post("/settings/me", &[("vacation_days", "20")]).await;
    assert_eq!(days_set(&app, alice_id, 2026).await, Some(30));
    assert_eq!(days_set(&app, alice_id, 2027).await, Some(20));
    let y26 = alice.get("/absences?year=2026").await;
    assert!(y26.body.contains("1 of 30 days used"), "{}", y26.body);
    let y27 = alice.get("/absences?year=2027").await;
    assert!(y27.body.contains("1 of 20 days used"), "{}", y27.body);
    let y28 = alice.get("/absences?year=2028").await;
    assert!(y28.body.contains("0 of 25 days used"), "{}", y28.body);
}

// ---------------------------------------------------------------------------
// The holiday calendar setting
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_holiday_calendar_is_the_organisations() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    let o = db(&app, |c| org::org(c, ORG_ID)).await;
    assert_eq!(o.holiday_calendar, HolidayCalendar::Norway);
    // Christmas Day is no working day in Norway.
    let res = alice.post("/absences", &holiday("2026-12-25")).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(res.body.contains("must be a working day"), "{}", res.body);
    let week = alice.get("/entries?week=2026-W52").await;
    assert!(week.body.contains("0,00 of 30,00 h"), "{}", week.body);
    // Hours on a public holiday are fine.
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-12-26"),
                ("full_day", "false"),
                ("hours", "2"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // Without a calendar every weekday counts.
    db(&app, |c| {
        let mut o = org::org(c, ORG_ID)?;
        o.holiday_calendar = HolidayCalendar::None;
        org::update_org(c, &o)
    })
    .await;
    assert_eq!(
        db(&app, |c| org::org(c, ORG_ID)).await.holiday_calendar,
        HolidayCalendar::None
    );
    let week = alice.get("/entries?week=2026-W52").await;
    assert!(week.body.contains("of 37,50 h"), "{}", week.body);
    assert!(!week.body.contains("Public holiday"), "{}", week.body);
    let res = alice.post("/absences", &holiday("2026-12-25")).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // The schema takes only the known calendars.
    let bad = app
        .puffin
        .core
        .with_conn(|c| c.execute("UPDATE organisations SET holiday_calendar = 'se'", []))
        .await;
    assert!(bad.is_err());
}

// ---------------------------------------------------------------------------
// Editing, deleting and who may see what
// ---------------------------------------------------------------------------

#[tokio::test]
async fn edit_and_delete_are_audited() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    alice.post("/absences", &holiday("2026-12-07")).await;
    let id = absences_of(&app, alice_id).await[0].id;
    let edit = alice.get(&format!("/absences/{id}")).await;
    assert_eq!(edit.status, StatusCode::OK, "{}", edit.body);
    assert!(edit.body.contains(r#"value="2026-12-07""#), "{}", edit.body);
    let res = alice
        .post(
            &format!("/absences/{id}"),
            &[
                ("kind", "sickness"),
                ("day", "2026-12-07"),
                ("full_day", "false"),
                ("hours", "2,5"),
                ("note", "Dentist"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let a = &absences_of(&app, alice_id).await[0];
    assert_eq!(
        (a.kind, a.minutes, a.full_day, a.note.as_str()),
        (AbsenceKind::Sickness, 150, false, "Dentist")
    );
    // Saving it unchanged writes nothing.
    alice
        .post(
            &format!("/absences/{id}"),
            &[
                ("kind", "sickness"),
                ("day", "2026-12-07"),
                ("full_day", "false"),
                ("hours", "2,50"),
                ("note", "Dentist"),
            ],
        )
        .await;
    let log = db(&app, move |c| for_subject(c, Subject::Absence(id))).await;
    assert_eq!(
        log.iter().map(|r| r.action.as_str()).collect::<Vec<_>>(),
        ["create", "update"]
    );
    assert_eq!(log[1].before.as_ref().unwrap()["kind"], "holiday");
    assert_eq!(log[1].after.as_ref().unwrap()["minutes"], 150);
    // A bad edit keeps the absence and says why.
    let res = alice
        .post(
            &format!("/absences/{id}"),
            &[
                ("kind", "sickness"),
                ("day", "2026-12-07"),
                ("full_day", "false"),
                ("hours", "25"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(res.body.contains("at most 24 hours"), "{}", res.body);
    let res = alice.post(&format!("/absences/{id}/delete"), &[]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(absences_of(&app, alice_id).await.is_empty());
    let log = db(&app, move |c| for_subject(c, Subject::Absence(id))).await;
    assert_eq!(log.last().unwrap().action, "delete");
    assert_eq!(
        log.last().unwrap().before.as_ref().unwrap()["note"],
        "Dentist"
    );
    assert_eq!(
        alice.get(&format!("/absences/{id}")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn others_absences_are_not_found() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let bob_id = uid(&app, "bob").await;
    let res = bob
        .post(
            "/absences",
            &[
                ("kind", "sickness"),
                ("day", "2026-12-07"),
                ("full_day", "false"),
                ("hours", "2"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let id = absences_of(&app, bob_id).await[0].id;
    assert_eq!(
        alice.get(&format!("/absences/{id}")).await.status,
        StatusCode::NOT_FOUND
    );
    let res = alice
        .post(
            &format!("/absences/{id}"),
            &[("kind", "holiday"), ("day", "2026-12-08"), ("hours", "1")],
        )
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = alice.post(&format!("/absences/{id}/delete"), &[]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let rows = absences_of(&app, bob_id).await;
    assert_eq!((rows.len(), rows[0].minutes), (1, 120));
    // Alice's list does not show it.
    let list = alice.get("/absences?year=2026").await;
    assert!(
        !list.body.contains(&format!("/absences/{id}\"")),
        "{}",
        list.body
    );
    // An absence of another organisation is not found either, even for its
    // own person.
    let alice_id = uid(&app, "alice").await;
    app.exec(format!(
        "INSERT INTO organisations (id, name) VALUES (2, 'Other');
         INSERT INTO absences (org_id, user_id, day, kind, minutes)
         VALUES (2, {alice_id}, '2026-12-09', 'holiday', 60);"
    ))
    .await;
    let other = app.count("SELECT MAX(id) FROM absences").await;
    assert_eq!(
        alice.get(&format!("/absences/{other}")).await.status,
        StatusCode::NOT_FOUND
    );
    let res = alice.post(&format!("/absences/{other}/delete"), &[]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(app.count("SELECT COUNT(*) FROM absences").await, 2);
}

#[tokio::test]
async fn a_range_over_a_full_day_adds_nothing() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    alice.post("/absences", &holiday("2026-12-09")).await;
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "sickness"),
                ("day", "2026-12-07"),
                ("to", "2026-12-11"),
                ("full_day", "true"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    // The refusal names the day that blocks the range.
    assert!(
        res.body.contains("Dec 9, 2026 already has absence"),
        "{}",
        res.body
    );
    assert_eq!(absences_of(&app, alice_id).await.len(), 1);
    // A range back in time, or over a year, is refused.
    for (from, to) in [("2026-12-11", "2026-12-07"), ("2026-01-01", "2027-01-05")] {
        let res = alice
            .post(
                "/absences",
                &[
                    ("kind", "holiday"),
                    ("day", from),
                    ("to", to),
                    ("full_day", "true"),
                ],
            )
            .await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{from}..{to}");
    }
    assert_eq!(absences_of(&app, alice_id).await.len(), 1);
}

// ---------------------------------------------------------------------------
// The person's own settings
// ---------------------------------------------------------------------------

#[tokio::test]
async fn me_settings_pins_vacation_days_and_workout_project() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    let a = project(&app, "Praksis", true).await;
    let b = project(&app, "Trening", true).await;
    let (sa, sb) = (a.to_string(), b.to_string());
    let page = alice.get("/settings/me").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Praksis"), "{}", page.body);
    let res = alice
        .post(
            "/settings/me",
            &[
                ("target", "37,5"),
                ("vacation_days", "27"),
                ("workout_project_id", &sb),
                ("pins", "1"),
                ("pinned", &sb),
                ("pinned", &sa),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(pinned(&app, alice_id).await, [b, a]);
    let m = db(&app, move |c| org::member(c, alice_id)).await.unwrap();
    assert_eq!(m.workout_project_id, Some(b));
    assert_eq!(
        target_at(&app, alice_id, date(2026, 12, 7)).await,
        Some(2250)
    );
    assert_eq!(days_set(&app, alice_id, 2026).await, Some(27));
    // A form without the pin list leaves the pins alone; an empty list with
    // the marker unpins.
    alice.post("/settings/me", &[("target", "37,5")]).await;
    assert_eq!(pinned(&app, alice_id).await, [b, a]);
    alice
        .post("/settings/me", &[("pins", "1"), ("pinned", &sa)])
        .await;
    assert_eq!(pinned(&app, alice_id).await, [a]);
    alice.post("/settings/me", &[("pins", "1")]).await;
    assert!(pinned(&app, alice_id).await.is_empty());
    // Unknown projects and bad numbers are refused, nothing changes.
    for form in [
        vec![("workout_project_id", "999")],
        vec![("workout_project_id", "x")],
        vec![("pins", "1"), ("pinned", "999")],
        vec![("vacation_days", "400")],
        vec![("vacation_days", "-1")],
    ] {
        let res = alice.post("/settings/me", &form).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{form:?}");
    }
    let m = db(&app, move |c| org::member(c, alice_id)).await.unwrap();
    assert_eq!(m.workout_project_id, Some(b));
    assert_eq!(days_set(&app, alice_id, 2026).await, Some(27));
    // Empty clears back to the defaults.
    alice
        .post(
            "/settings/me",
            &[("vacation_days", ""), ("workout_project_id", "")],
        )
        .await;
    let m = db(&app, move |c| org::member(c, alice_id)).await.unwrap();
    assert_eq!(m.workout_project_id, None);
    assert_eq!(days_set(&app, alice_id, 2026).await, None);
    assert_eq!(
        db(&app, move |c| org::vacation_days(c, alice_id, 2026)).await,
        25
    );
    // Every change is in the log; saving the same writes nothing.
    let before = db(&app, move |c| for_subject(c, Subject::Member(alice_id)))
        .await
        .len();
    alice.post("/settings/me", &[("target", "37,5")]).await;
    let log = db(&app, move |c| for_subject(c, Subject::Member(alice_id))).await;
    assert_eq!(log.len(), before);
    assert_eq!(log[0].action, "update");
    assert_eq!(log[0].after.as_ref().unwrap()["weekly_target_min"], 2250);
}

#[tokio::test]
async fn settings_lead_members_to_their_own_page() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice.get("/settings").await;
    assert_eq!(res.header("location"), "/settings/me");
    let mut admin = Web::new(&app, "root", "admin").await;
    let res = admin.get("/settings").await;
    assert_eq!(res.header("location"), "/settings/general");
    // The tab is there for both.
    for web in [&mut alice, &mut admin] {
        let page = web.get("/settings/projects").await;
        assert!(
            page.body.contains(r#"href="/settings/me""#),
            "{}",
            page.body
        );
    }
}

#[tokio::test]
async fn pages_render_in_both_languages() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    alice.post("/absences", &holiday("2026-12-07")).await;
    let id = absences_of(&app, alice_id).await[0].id;
    for path in [
        "/absences".to_string(),
        "/absences?year=1899".to_string(),
        "/absences?year=x".to_string(),
        format!("/absences/{id}"),
        "/settings/me".to_string(),
    ] {
        let res = alice.get(&path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}: {}", res.body);
        assert!(res.body.contains("/static/puffin.css"), "{path}");
    }
    // The menu has the absence page.
    let today = alice.get("/").await;
    assert!(today.body.contains(r#"href="/absences""#), "{}", today.body);
    db(&app, |c| {
        vole_kit::db::settings::set(c, vole_kit::db::settings::LANGUAGE, "nb")
    })
    .await;
    let list = alice.get("/absences").await;
    assert!(list.body.contains("Fravær"), "{}", list.body);
    assert!(list.body.contains("Hel dag · 7,50 t"), "{}", list.body);
    assert!(list.body.contains("1 av 25 dager brukt"), "{}", list.body);
    let me = alice.get("/settings/me").await;
    assert!(me.body.contains("Ukemål (timer)"), "{}", me.body);
    let res = alice.post("/absences", &holiday("2026-12-25")).await;
    assert!(res.body.contains("må være en arbeidsdag"), "{}", res.body);
}

/// A form post with `cookie` from `origin` (none: no Origin header).
async fn raw_post(app: &App, cookie: &str, path: &str, origin: Option<&str>) -> StatusCode {
    let mut req = Request::post(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::HOST, HOST)
        .header(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
    if let Some(o) = origin {
        req = req.header(header::ORIGIN, o);
    }
    let mut req = req.body(Body::from("target=1")).unwrap();
    let peer: SocketAddr = "127.0.0.1:40000".parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(peer));
    let res = app.router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let _ = to_bytes(res.into_body(), usize::MAX).await;
    status
}

#[tokio::test]
async fn absence_routes_refuse_cross_site_posts() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-12-07"),
                ("hours", "1"),
                ("full_day", "false"),
            ],
        )
        .await;
    let cookie = alice.cookie_header();
    for path in [
        "/absences",
        "/absences/1",
        "/absences/1/delete",
        "/settings/me",
    ] {
        let cross = raw_post(&app, &cookie, path, Some("https://evil.example")).await;
        let none = raw_post(&app, &cookie, path, None).await;
        assert_eq!(cross, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(none, StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(absences_of(&app, alice_id).await.len(), 1);
    assert_eq!(target_at(&app, alice_id, date(2026, 12, 11)).await, None);
}

#[tokio::test]
async fn signed_out_people_go_to_login() {
    let app = app().await;
    Web::new(&app, "alice", "editor").await;
    let mut anon = Web::anonymous(&app);
    for path in ["/absences", "/absences/1", "/settings/me"] {
        let res = anon.get(path).await;
        assert_eq!(res.status, StatusCode::SEE_OTHER, "{path}");
        assert!(res.header("location").starts_with("/login"), "{path}");
    }
}

// ---------------------------------------------------------------------------
// Fix round 1: a full day has its day to itself, the year boundary, the kind
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_full_day_refuses_other_absence_on_its_day() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    alice.post("/absences", &holiday("2026-12-07")).await;
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "sickness"),
                ("day", "2026-12-07"),
                ("full_day", "false"),
                ("hours", "2"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        res.body.contains("Dec 7, 2026 already has absence"),
        "{}",
        res.body
    );
    assert_eq!(absences_of(&app, alice_id).await.len(), 1);
}

#[tokio::test]
async fn a_full_day_is_refused_on_a_day_with_hours() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "sickness"),
                ("day", "2026-12-08"),
                ("full_day", "false"),
                ("hours", "2"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let res = alice.post("/absences", &holiday("2026-12-08")).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(res.body.contains("already has absence"), "{}", res.body);
    // Another part of a day is fine, and so is making the one there a full
    // day (it does not count against itself).
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-12-09"),
                ("full_day", "false"),
                ("hours", "1"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let id = absences_of(&app, alice_id).await[1].id;
    let res = alice
        .post(
            &format!("/absences/{id}"),
            &[
                ("kind", "holiday"),
                ("day", "2026-12-09"),
                ("full_day", "true"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // And back into hours.
    let res = alice
        .post(
            &format!("/absences/{id}"),
            &[
                ("kind", "holiday"),
                ("day", "2026-12-09"),
                ("full_day", "false"),
                ("hours", "4"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // Moving a part of a day onto the day of hours is fine; onto a full day
    // it is not.
    alice.post("/absences", &holiday("2026-12-10")).await;
    let res = alice
        .post(
            &format!("/absences/{id}"),
            &[
                ("kind", "holiday"),
                ("day", "2026-12-10"),
                ("full_day", "false"),
                ("hours", "4"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_range_over_a_day_with_hours_adds_nothing() {
    // The review's probe P01: 2 hours sick on Monday, then a week of holiday.
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "sickness"),
                ("day", "2026-12-14"),
                ("full_day", "false"),
                ("hours", "2"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-12-14"),
                ("to", "2026-12-18"),
                ("full_day", "true"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        res.body.contains("Dec 14, 2026 already has absence"),
        "{}",
        res.body
    );
    assert_eq!(absences_of(&app, alice_id).await.len(), 1);
    let t = week_totals_of(&app, alice_id, date(2026, 12, 14)).await;
    assert_eq!((t.holiday_s, t.sickness_s), (0, 2 * 3600));
}

/// The stored totals of `user` for the week that starts on `monday`.
async fn week_totals_of(app: &App, user: i64, monday: jiff::civil::Date) -> summary::Totals {
    db(app, move |c| {
        let o = org::org(c, ORG_ID)?;
        let sunday = monday.checked_add(jiff::Span::new().days(6)).unwrap();
        summary::load_range(c, &o, user, monday, sunday)
    })
    .await
}

#[tokio::test]
async fn a_range_across_new_year_splits_the_balance() {
    // The review's probe P03.
    let app = App::with_clock(Arc::new(ManualClock::new(at("2026-12-20T09:00:00Z")))).await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    alice.post("/settings/me", &[("target", "37,5")]).await;
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-12-28"),
                ("to", "2027-01-05"),
                ("full_day", "true"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/absences?year=2026");
    // 1 January and the weekend are skipped.
    let days: Vec<_> = absences_of(&app, alice_id)
        .await
        .iter()
        .map(|a| a.day)
        .collect();
    assert_eq!(
        days,
        [
            date(2026, 12, 28),
            date(2026, 12, 29),
            date(2026, 12, 30),
            date(2026, 12, 31),
            date(2027, 1, 4),
            date(2027, 1, 5),
        ]
    );
    let y26 = alice.get("/absences?year=2026").await;
    assert!(y26.body.contains("4 of 25 days used"), "{}", y26.body);
    let y27 = alice.get("/absences?year=2027").await;
    assert!(y27.body.contains("2 of 25 days used"), "{}", y27.body);
    // 2026-W53 has New Year's Day: the target is four days, all holiday.
    let t = week_totals_of(&app, alice_id, date(2026, 12, 28)).await;
    assert_eq!(t.deviation_s, Some(0));
    let w53 = alice.get("/entries?week=2026-W53").await;
    assert!(w53.body.contains("counts 30,00 of 30,00 h"), "{}", w53.body);
}

#[tokio::test]
async fn an_unknown_kind_is_refused() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "party"),
                ("day", "2026-12-07"),
                ("full_day", "false"),
                ("hours", "2"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        res.body.contains("Pick holiday or sickness."),
        "{}",
        res.body
    );
    assert!(absences_of(&app, alice_id).await.is_empty());
    // On an edit too.
    alice
        .post(
            "/absences",
            &[
                ("kind", "sickness"),
                ("day", "2026-12-07"),
                ("full_day", "false"),
                ("hours", "2"),
            ],
        )
        .await;
    let id = absences_of(&app, alice_id).await[0].id;
    let res = alice
        .post(&format!("/absences/{id}"), &[("kind", "")])
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        absences_of(&app, alice_id).await[0].kind,
        AbsenceKind::Sickness
    );
}

// ---------------------------------------------------------------------------
// Fix round 2: a full day follows the target in effect on its day
// ---------------------------------------------------------------------------

#[tokio::test]
async fn holiday_booked_ahead_follows_a_later_target_change() {
    // The re-review's probe Q1: a July holiday week booked in May at 37,5 h,
    // then 30 h from June.
    let clock = Arc::new(ManualClock::new(at("2026-05-06T09:00:00Z")));
    let app = App::with_clock(clock.clone()).await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    alice.post("/settings/me", &[("target", "37,5")]).await;
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-07-06"),
                ("to", "2026-07-10"),
                ("full_day", "true"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(
        absences_of(&app, alice_id)
            .await
            .iter()
            .all(|a| a.minutes == 450)
    );
    clock.set(at("2026-06-10T09:00:00Z"));
    let res = alice.post("/settings/me", &[("target", "30")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // The full days are now 6 hours: the week is exactly its target.
    assert!(
        absences_of(&app, alice_id)
            .await
            .iter()
            .all(|a| a.full_day && a.minutes == 360)
    );
    let t = week_totals_of(&app, alice_id, date(2026, 7, 6)).await;
    assert_eq!((t.holiday_s, t.target_s), (1800 * 60, Some(1800 * 60)));
    assert_eq!(t.deviation_s, Some(0));
    let page = alice.get("/entries?week=2026-W28").await;
    assert!(
        page.body.contains("counts 30,00 of 30,00 h"),
        "{}",
        page.body
    );
    assert!(page.body.contains("Full day · 6,00 h"), "{}", page.body);
    // Nothing is stored for a full day: there is one source.
    assert_eq!(
        app.count("SELECT COUNT(*) FROM absences WHERE minutes IS NOT NULL")
            .await,
        0
    );
    // A note edit changes nothing else.
    let id = absences_of(&app, alice_id).await[0].id;
    let res = alice
        .post(
            &format!("/absences/{id}"),
            &[
                ("kind", "holiday"),
                ("day", "2026-07-06"),
                ("full_day", "true"),
                ("note", "Summer"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(absences_of(&app, alice_id).await[0].minutes, 360);
    let t = week_totals_of(&app, alice_id, date(2026, 7, 6)).await;
    assert_eq!(t.deviation_s, Some(0));
}

#[tokio::test]
async fn a_change_mid_week_covers_the_full_days_of_that_week() {
    // The re-review's probe Q2: Monday is a full day at 37,5 h, Tuesday to
    // Friday 6 hours of work, and 30 h is saved on Wednesday.
    let clock = Arc::new(ManualClock::new(at("2026-03-04T09:00:00Z")));
    let app = App::with_clock(clock.clone()).await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    let praksis = project(&app, "Praksis", true).await;
    alice.post("/settings/me", &[("target", "37,5")]).await;
    clock.set(at("2026-06-08T07:00:00Z"));
    alice.post("/absences", &holiday("2026-06-08")).await;
    for day in ["2026-06-09", "2026-06-10", "2026-06-11", "2026-06-12"] {
        work(&app, alice_id, praksis, day, "08:00", "14:00").await;
    }
    let before = week_totals_of(&app, alice_id, date(2026, 6, 8)).await;
    assert_eq!(before.deviation_s, Some(-6 * 3600));
    clock.set(at("2026-06-10T09:00:00Z"));
    alice.post("/settings/me", &[("target", "30")]).await;
    let after = week_totals_of(&app, alice_id, date(2026, 6, 8)).await;
    assert_eq!(after.deviation_s, Some(0));
    for path in ["/", "/entries?week=2026-W24"] {
        let page = alice.get(path).await;
        assert!(
            page.body.contains("counts 30,00 of 30,00 h"),
            "{path}: {}",
            page.body
        );
        assert!(
            page.body.contains("text-ok\">0,00</span>"),
            "{path}: {}",
            page.body
        );
    }
    // The week before keeps 37,5 h.
    let w23 = alice.get("/entries?week=2026-W23").await;
    assert!(w23.body.contains("of 37,50 h"), "{}", w23.body);
}

#[tokio::test]
async fn a_range_across_a_target_step_gets_each_days_length() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    db(&app, move |c| {
        org::set_weekly_target(c, alice_id, date(2026, 6, 8), Some(1800))
    })
    .await;
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-06-01"),
                ("to", "2026-06-12"),
                ("full_day", "true"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let minutes: Vec<i64> = absences_of(&app, alice_id)
        .await
        .iter()
        .map(|a| a.minutes)
        .collect();
    assert_eq!(minutes, [450, 450, 450, 450, 450, 360, 360, 360, 360, 360]);
    for monday in [date(2026, 6, 1), date(2026, 6, 8)] {
        let t = week_totals_of(&app, alice_id, monday).await;
        assert_eq!(t.deviation_s, Some(0), "{monday}");
    }
    let page = alice.get("/absences?year=2026").await;
    assert!(page.body.contains("10 of 25 days used"), "{}", page.body);
}

#[tokio::test]
async fn clearing_the_target_is_refused_while_full_days_need_it() {
    let clock = Arc::new(ManualClock::new(at("2026-06-10T09:00:00Z")));
    let app = App::with_clock(clock.clone()).await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    alice.post("/absences", &holiday("2026-07-06")).await;
    for none in ["", "0"] {
        let res = alice.post("/settings/me", &[("target", none)]).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{none:?}");
        assert!(
            res.body.contains("full day of absence on Jul 6, 2026"),
            "{}",
            res.body
        );
        assert_eq!(
            target_at(&app, alice_id, date(2026, 7, 6)).await,
            Some(2250)
        );
    }
    assert_eq!(app.count("SELECT COUNT(*) FROM member_targets").await, 1);
    // A full day before this week does not stop it.
    db(&app, move |c| {
        c.execute("DELETE FROM absences", [])?;
        Ok(())
    })
    .await;
    alice.post("/absences", &holiday("2026-06-01")).await;
    let res = alice.post("/settings/me", &[("target", "")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(target_at(&app, alice_id, date(2026, 6, 8)).await, None);
    assert_eq!(
        target_at(&app, alice_id, date(2026, 6, 1)).await,
        Some(2250)
    );
    assert_eq!(absences_of(&app, alice_id).await[0].minutes, 450);
}

#[tokio::test]
async fn a_part_day_after_the_target_was_cleared_keeps_the_balance() {
    // Targets all year, cleared in October, then 3,75 h holiday in November:
    // measured by the last target before it.
    let clock = Arc::new(ManualClock::new(at("2026-10-07T09:00:00Z")));
    let app = App::with_clock(clock.clone()).await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    set_target(&app, alice_id, Some(2250)).await;
    for day in ["2026-06-01", "2026-06-02", "2026-06-03", "2026-06-04"] {
        alice.post("/absences", &holiday(day)).await;
    }
    let res = alice.post("/settings/me", &[("target", "")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let res = alice
        .post(
            "/absences",
            &[
                ("kind", "holiday"),
                ("day", "2026-11-02"),
                ("full_day", "false"),
                ("hours", "3,75"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let page = alice.get("/absences?year=2026").await;
    assert!(page.body.contains("4,5 of 25 days used"), "{}", page.body);
    assert!(!page.body.contains("Set a weekly target"), "{}", page.body);
}

#[tokio::test]
async fn target_steps_must_be_real_mondays() {
    let app = app().await;
    Web::new(&app, "alice", "editor").await;
    let alice_id = uid(&app, "alice").await;
    for bad in ["2026-6-8", "2026-06-08 00:00", "2026-06-09", "x"] {
        let res = app
            .puffin
            .core
            .with_conn(move |c| {
                c.execute(
                    "INSERT INTO member_targets (user_id, valid_from, weekly_target_min)
                     VALUES (?1, ?2, 2250)",
                    rusqlite::params![alice_id, bad],
                )
            })
            .await;
        assert!(res.is_err(), "{bad}");
    }
    // A full day with stored minutes, or a part of a day without, is refused.
    for (full, minutes) in [("1", "450"), ("0", "NULL")] {
        let sql = format!(
            "INSERT INTO absences (org_id, user_id, day, kind, minutes, full_day)
             VALUES (1, {alice_id}, '2026-06-08', 'holiday', {minutes}, {full})"
        );
        let res = app
            .puffin
            .core
            .with_conn(move |c| c.execute_batch(&sql))
            .await;
        assert!(res.is_err(), "{full} {minutes}");
    }
}
