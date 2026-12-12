//! The calendar: the week grid and the month, as a model and as pages.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::{App, Web, add_user};
use jiff::Timestamp;
use jiff::civil::{Date, date};
use jiff::tz::TimeZone;
use punctual_puffin::absences::{self, Absence, AbsenceInput};
use punctual_puffin::audit::Actor;
use punctual_puffin::calendar::{self, Block, MonthDay};
use punctual_puffin::clock::ManualClock;
use punctual_puffin::db::{ReviewReason, Source, Status};
use punctual_puffin::entries::{self, Entry, EntryInput, EntryView};
use punctual_puffin::org::{self, ORG_ID};
use punctual_puffin::period::{self, HolidayCalendar, IsoWeek};
use punctual_puffin::projects::{self, Project, ProjectInput};
use punctual_puffin::summary::AbsenceKind;
use rusqlite::Connection;

fn oslo() -> TimeZone {
    period::tz_from_name("Europe/Oslo")
}

fn at(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Friday 11 December 2026, 10:00 in Oslo.
fn t0() -> Timestamp {
    at("2026-12-11T09:00:00Z")
}

/// An entry from local `from` to local `to` (`YYYY-MM-DD HH:MM`), without a
/// project.
fn view(id: i64, from: (&str, &str), to: Option<(&str, &str)>) -> EntryView {
    let tz = oslo();
    EntryView {
        entry: Entry {
            id,
            org_id: ORG_ID,
            user_id: 1,
            project_id: None,
            task_id: None,
            description: String::new(),
            start: period::parse_local(from.0, from.1, &tz).unwrap(),
            end: to.map(|(d, t)| period::parse_local(d, t, &tz).unwrap()),
            source: Source::Manual,
            status: Status::Ok,
            review_reason: None,
            zone_id: None,
            locked: false,
            updated_by: None,
        },
        breaks: Vec::new(),
        net_s: 0,
        project: None,
    }
}

fn week_of(d: Date) -> IsoWeek {
    period::iso_week(d)
}

fn blocks(views: &[EntryView], week: IsoWeek) -> Vec<Block> {
    calendar::week_blocks(views, week, &oslo(), t0())
}

fn one(b: Vec<Block>) -> Block {
    assert_eq!(b.len(), 1, "{} blocks", b.len());
    b.into_iter().next().unwrap()
}

// ---------------------------------------------------------------------------
// The grid
// ---------------------------------------------------------------------------

#[test]
fn block_slots_from_local_time() {
    // Monday 7 December 2026, 08:00 to 09:30: slots of 15 minutes from
    // midnight.
    let v = view(7, ("2026-12-07", "08:00"), Some(("2026-12-07", "09:30")));
    let b = one(blocks(&[v], week_of(date(2026, 12, 7))));
    assert_eq!((b.entry_id, b.day), (7, 0));
    assert_eq!((b.start_slot, b.end_slot), (32, 38));
    assert!(!b.clipped && !b.review);
}

#[test]
fn block_rounds_out_to_whole_slots_and_keeps_one_slot() {
    // 08:07 to 08:08 is inside one slot; 08:07 to 09:01 covers 08:00-09:15.
    let short = view(1, ("2026-12-09", "08:07"), Some(("2026-12-09", "08:08")));
    let long = view(2, ("2026-12-10", "08:07"), Some(("2026-12-10", "09:01")));
    let b = blocks(&[short, long], week_of(date(2026, 12, 7)));
    assert_eq!((b[0].day, b[0].start_slot, b[0].end_slot), (2, 32, 33));
    assert_eq!((b[1].day, b[1].start_slot, b[1].end_slot), (3, 32, 37));
}

#[test]
fn block_on_dst_day_uses_local_slots() {
    // Sunday 29 March 2026: the clock goes from 02:00 to 03:00. 03:00 to 04:00
    // local is 12..16 on the grid, though only 2 hours of the day have passed
    // since 01:00.
    let v = view(1, ("2026-03-29", "03:00"), Some(("2026-03-29", "04:00")));
    let b = one(blocks(&[v], week_of(date(2026, 3, 29))));
    assert_eq!((b.day, b.start_slot, b.end_slot), (6, 12, 16));
    // An entry across the missing hour (01:30 to 03:30 on the clock, one hour
    // long) sits at the wall clock times.
    let across = view(2, ("2026-03-29", "01:30"), Some(("2026-03-29", "03:30")));
    let b = one(blocks(&[across], week_of(date(2026, 3, 29))));
    assert_eq!((b.start_slot, b.end_slot), (6, 14));
}

#[test]
fn block_on_the_autumn_dst_day_uses_local_slots() {
    // Sunday 25 October 2026: the clock goes from 03:00 back to 02:00, so the
    // day has 25 hours; 02:00 to 03:00 happens twice. 03:00 to 04:00 (winter
    // time) is still 12..16.
    let after = view(1, ("2026-10-25", "03:00"), Some(("2026-10-25", "04:00")));
    let b = one(blocks(&[after], week_of(date(2026, 10, 25))));
    assert_eq!((b.day, b.start_slot, b.end_slot), (6, 12, 16));
    // 02:30 summer time to 02:30 winter time: one hour long, the same minute
    // on the wall clock. It still gets one slot, never a backwards block.
    let tz = oslo();
    let mut twice = view(2, ("2026-10-25", "02:30"), None);
    twice.entry.end = Some(twice.entry.start + jiff::SignedDuration::from_hours(1));
    assert_eq!(
        twice
            .entry
            .end
            .unwrap()
            .to_zoned(tz)
            .strftime("%H:%M")
            .to_string(),
        "02:30"
    );
    let b = one(blocks(&[twice], week_of(date(2026, 10, 25))));
    assert_eq!((b.start_slot, b.end_slot), (10, 11));
    // The very late hours of a 25-hour day: 23:00 to midnight is 92..96.
    let late = view(3, ("2026-10-25", "23:00"), Some(("2026-10-26", "00:00")));
    let b = one(blocks(&[late], week_of(date(2026, 10, 25))));
    assert_eq!((b.start_slot, b.end_slot, b.clipped), (92, 96, false));
}

#[test]
fn overnight_entry_clipped() {
    // 22:00 to 01:00 the next day stops at the end of its own day.
    let v = view(1, ("2026-12-08", "22:00"), Some(("2026-12-09", "01:00")));
    let b = one(blocks(&[v], week_of(date(2026, 12, 8))));
    assert_eq!((b.day, b.start_slot, b.end_slot), (1, 88, 96));
    assert!(b.clipped);
    // Ending exactly at midnight is not "over" midnight.
    let v = view(2, ("2026-12-08", "22:00"), Some(("2026-12-09", "00:00")));
    let b = one(blocks(&[v], week_of(date(2026, 12, 8))));
    assert_eq!((b.end_slot, b.clipped), (96, false));
}

#[test]
fn entries_of_other_weeks_are_left_out() {
    let before = view(1, ("2026-12-06", "08:00"), Some(("2026-12-06", "09:00")));
    let after = view(2, ("2026-12-14", "08:00"), Some(("2026-12-14", "09:00")));
    let inside = view(3, ("2026-12-13", "08:00"), Some(("2026-12-13", "09:00")));
    let b = blocks(&[before, after, inside], week_of(date(2026, 12, 9)));
    assert_eq!(b.len(), 1);
    assert_eq!((b[0].entry_id, b[0].day), (3, 6));
}

#[test]
fn running_entry_runs_up_to_now() {
    // Now is Friday 10:00; the entry started 08:30 and has no end.
    let v = view(1, ("2026-12-11", "08:30"), None);
    let b = one(blocks(&[v], week_of(date(2026, 12, 11))));
    assert_eq!((b.start_slot, b.end_slot), (34, 40));
    assert!(b.running && !b.clipped);
}

#[test]
fn marks_review_and_who_edited() {
    let mut v = view(1, ("2026-12-07", "08:00"), Some(("2026-12-07", "09:00")));
    v.entry.status = Status::NeedsReview;
    v.entry.review_reason = Some(ReviewReason::EditedByOther);
    let b = one(blocks(&[v], week_of(date(2026, 12, 7))));
    assert!(b.review);
    assert_eq!(b.reason, Some(ReviewReason::EditedByOther));
}

#[test]
fn overlapping_blocks_get_lanes() {
    let a = view(1, ("2026-12-07", "08:00"), Some(("2026-12-07", "10:00")));
    let b = view(2, ("2026-12-07", "09:00"), Some(("2026-12-07", "11:00")));
    let c = view(3, ("2026-12-07", "12:00"), Some(("2026-12-07", "13:00")));
    let d = view(4, ("2026-12-08", "09:00"), Some(("2026-12-08", "10:00")));
    let out = blocks(&[a, b, c, d], week_of(date(2026, 12, 7)));
    let lane = |id: i64| {
        let b = out.iter().find(|b| b.entry_id == id).unwrap();
        (b.lane, b.lanes)
    };
    assert_eq!(lane(1), (0, 2));
    assert_eq!(lane(2), (1, 2));
    assert_eq!(lane(3), (0, 1));
    assert_eq!(lane(4), (0, 1));
}

#[test]
fn visible_hours_default_and_extended_by_content() {
    let day = view(1, ("2026-12-07", "08:00"), Some(("2026-12-07", "09:00")));
    let b = blocks(&[day], week_of(date(2026, 12, 7)));
    assert_eq!(calendar::visible_hours(&b), (6, 22));
    let early = view(1, ("2026-12-07", "04:45"), Some(("2026-12-07", "09:00")));
    let late = view(2, ("2026-12-08", "20:00"), Some(("2026-12-08", "23:10")));
    let b = blocks(&[early, late], week_of(date(2026, 12, 7)));
    assert_eq!(calendar::visible_hours(&b), (4, 24));
    // Past midnight, the block ends at 24.
    let night = view(1, ("2026-12-07", "22:00"), Some(("2026-12-08", "03:00")));
    let b = blocks(&[night], week_of(date(2026, 12, 7)));
    assert_eq!(calendar::visible_hours(&b), (6, 24));
    assert_eq!(calendar::visible_hours(&[]), (6, 22));
}

// ---------------------------------------------------------------------------
// The month
// ---------------------------------------------------------------------------

fn absence(day: Date, kind: AbsenceKind, minutes: i64, status: Status) -> Absence {
    Absence {
        id: 1,
        org_id: ORG_ID,
        user_id: 1,
        day,
        kind,
        minutes,
        full_day: false,
        note: String::new(),
        status,
        review_reason: (status == Status::NeedsReview).then_some(ReviewReason::EditedByOther),
    }
}

fn day_of(days: &[MonthDay], d: Date) -> &MonthDay {
    days.iter().find(|m| m.date == d).unwrap()
}

#[test]
fn month_marks_absence_and_review() {
    let mut project = Project {
        id: 1,
        org_id: ORG_ID,
        client_id: None,
        name: "Praksis".into(),
        color: "teal".into(),
        counts_toward_target: true,
        archived: false,
    };
    let mut worked = view(1, ("2026-12-07", "08:00"), Some(("2026-12-07", "12:00")));
    worked.net_s = 4 * 3600;
    worked.project = Some(project.clone());
    project.id = 2;
    let mut flagged = view(2, ("2026-12-08", "08:00"), Some(("2026-12-08", "09:00")));
    flagged.net_s = 3600;
    flagged.entry.status = Status::NeedsReview;
    flagged.entry.review_reason = Some(ReviewReason::AutoClosed);
    flagged.project = Some(project);
    let sick = absence(date(2026, 12, 9), AbsenceKind::Sickness, 450, Status::Ok);
    let away = absence(
        date(2026, 12, 10),
        AbsenceKind::Holiday,
        450,
        Status::NeedsReview,
    );
    let days = calendar::month_days(
        &[worked, flagged],
        &[sick, away],
        date(2026, 12, 1),
        date(2026, 12, 31),
        &oslo(),
        HolidayCalendar::Norway,
    );
    assert_eq!(days.len(), 31);
    let d7 = day_of(&days, date(2026, 12, 7));
    assert_eq!((d7.work_s, d7.absence, d7.review), (4 * 3600, None, false));
    let d8 = day_of(&days, date(2026, 12, 8));
    assert_eq!((d8.work_s, d8.review), (3600, true));
    let d9 = day_of(&days, date(2026, 12, 9));
    assert_eq!(
        (d9.absence, d9.review, d9.work_s),
        (Some(AbsenceKind::Sickness), false, 0)
    );
    let d10 = day_of(&days, date(2026, 12, 10));
    assert_eq!(
        (d10.absence, d10.review),
        (Some(AbsenceKind::Holiday), true)
    );
    // A day with nothing is plain; Christmas Day is a public holiday.
    let d11 = day_of(&days, date(2026, 12, 11));
    assert_eq!(
        (d11.work_s, d11.absence, d11.review, d11.holiday),
        (0, None, false, false)
    );
    assert!(day_of(&days, date(2026, 12, 25)).holiday);
}

#[test]
fn month_gives_an_entry_to_the_day_it_starts_on() {
    let mut night = view(1, ("2026-12-08", "22:00"), Some(("2026-12-09", "01:00")));
    night.net_s = 3 * 3600;
    let days = calendar::month_days(
        &[night],
        &[],
        date(2026, 12, 7),
        date(2026, 12, 10),
        &oslo(),
        HolidayCalendar::Norway,
    );
    assert_eq!(days.len(), 4);
    assert_eq!(day_of(&days, date(2026, 12, 8)).work_s, 3 * 3600);
    assert_eq!(day_of(&days, date(2026, 12, 9)).work_s, 0);
}

// ---------------------------------------------------------------------------
// The pages
// ---------------------------------------------------------------------------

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

/// Adds a finished entry for `user` on `day` from `from` to `to` (local).
async fn work(app: &App, user: i64, project: Option<i64>, day: &str, from: &str, to: &str) -> i64 {
    let tz = oslo();
    let start = period::parse_local(day, from, &tz).unwrap();
    let mut end = period::parse_local(day, to, &tz).unwrap();
    if end <= start {
        end += jiff::SignedDuration::from_hours(24);
    }
    let input = EntryInput {
        project_id: project,
        description: "Skrivebordet".into(),
        start,
        end: Some(end),
        tag_ids: Vec::new(),
    };
    db(app, move |c| {
        Ok(entries::insert(c, t0(), Actor::System, ORG_ID, user, &input, Source::Manual).unwrap())
    })
    .await
}

async fn full_day(app: &App, user: i64, day: Date, kind: AbsenceKind) {
    db(app, move |c| {
        let o = org::org(c)?;
        let member = org::ensure_member(c, user)?;
        absences::insert(
            c,
            t0(),
            Actor::User(user),
            &o,
            user,
            &AbsenceInput {
                day,
                kind,
                minutes: Some(450),
                full_day: false,
                note: String::new(),
            },
            &member,
        )
        .unwrap();
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn calendar_page_renders_week() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let praksis = project(&app, "Praksis").await;
    let id = work(&app, alice, Some(praksis), "2026-12-09", "08:00", "09:30").await;

    let page = web.get("/calendar?week=2026-W50").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.body.contains(&format!("data-entry=\"{id}\"")),
        "{}",
        page.body
    );
    assert!(page.body.contains("Praksis"));
    assert!(page.body.contains("Week 50, 2026"), "{}", page.body);
    // The block is placed by the grid's custom properties (the CSP allows
    // inline `style` attributes: see `the_csp_allows_the_inline_style`).
    assert!(
        page.body.contains("--start: 32; --end: 38"),
        "{}",
        page.body
    );
    // The default week is this one (Friday 11 December is in week 50).
    let now = web.get("/calendar").await;
    assert_eq!(now.status, StatusCode::OK);
    assert!(now.body.contains("Week 50, 2026"));
    // The side menu lists the calendar and marks it as the current page.
    assert!(now.body.contains(r#"href="/calendar""#));
}

#[tokio::test]
async fn the_csp_allows_the_inline_style() {
    // The grid places its blocks with `style="--start: N; --end: M"`; if the
    // kit ever stops allowing inline styles, this test says so before the
    // calendar silently collapses.
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let res = web.get("/calendar").await;
    let csp = res.header("content-security-policy");
    let style = csp
        .split(';')
        .map(str::trim)
        .find(|d| d.starts_with("style-src"))
        .unwrap_or_else(|| panic!("no style-src in {csp:?}"));
    assert!(style.contains("'unsafe-inline'"), "{csp}");
}

#[tokio::test]
async fn empty_slots_link_to_a_new_entry_at_that_time() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let page = web.get("/calendar?week=2026-W50").await;
    assert!(
        page.body
            .contains(r#"href="/entries/new?start=2026-12-08T10:15""#),
        "{}",
        page.body
    );
    assert!(
        page.body
            .contains(r#"href="/entries/new?start=2026-12-13T21:45""#)
    );
    // Nothing before the visible hours (06:00) or after them (22:00).
    assert!(!page.body.contains("start=2026-12-08T05:45"));
    assert!(!page.body.contains("start=2026-12-08T22:00"));
    // The link opens the form with the time filled in.
    let form = web.get("/entries/new?start=2026-12-08T10:15").await;
    assert_eq!(form.status, StatusCode::OK);
    assert!(form.body.contains(r#"value="10:15""#), "{}", form.body);
}

#[tokio::test]
async fn hours_with_content_extend_the_grid() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    work(&app, alice, None, "2026-12-08", "04:30", "05:30").await;
    work(&app, alice, None, "2026-12-09", "21:00", "23:30").await;
    let page = web.get("/calendar?week=2026-W50").await;
    assert!(
        page.body.contains("start=2026-12-08T04:00"),
        "{}",
        page.body
    );
    assert!(page.body.contains("start=2026-12-09T23:45"));
    assert!(!page.body.contains("start=2026-12-09T03:45"));
}

#[tokio::test]
async fn viewer_reads_and_has_no_new_entry_links() {
    let app = app().await;
    let mut web = Web::new(&app, "vera", "viewer").await;
    let vera = uid(&app, "vera").await;
    let id = work(&app, vera, None, "2026-12-09", "08:00", "09:00").await;
    let page = web.get("/calendar?week=2026-W50").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(&format!("data-entry=\"{id}\"")));
    assert!(!page.body.contains("/entries/new"), "{}", page.body);
    let month = web.get("/calendar?month=2026-12").await;
    assert_eq!(month.status, StatusCode::OK);
    assert!(!month.body.contains("/entries/new"));
}

#[tokio::test]
async fn needs_review_and_edited_by_other_show_a_marker() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let auto = work(&app, alice, None, "2026-12-08", "08:00", "09:00").await;
    let edited = work(&app, alice, None, "2026-12-09", "08:00", "09:00").await;
    app.exec(format!(
        "UPDATE time_entries SET status = 'needs_review', review_reason = 'auto_closed' WHERE id = {auto}"
    ))
    .await;
    app.exec(format!(
        "UPDATE time_entries SET status = 'needs_review', review_reason = 'edited_by_other' WHERE id = {edited}"
    ))
    .await;
    let page = web.get("/calendar?week=2026-W50").await;
    assert!(
        page.body.matches("data-review").count() >= 2,
        "{}",
        page.body
    );
    assert!(page.body.contains("data-reason=\"edited_by_other\""));
    assert!(page.body.contains("data-reason=\"auto_closed\""));
}

#[tokio::test]
async fn absence_is_a_band_on_its_day() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    full_day(&app, alice, date(2026, 12, 10), AbsenceKind::Holiday).await;
    let page = web.get("/calendar?week=2026-W50").await;
    assert!(page.body.contains("cal-absence"), "{}", page.body);
    assert!(page.body.contains("/absences/"));
}

#[tokio::test]
async fn month_page_renders() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    work(&app, alice, None, "2026-12-07", "08:00", "12:00").await;
    full_day(&app, alice, date(2026, 12, 9), AbsenceKind::Sickness).await;
    let page = web.get("/calendar?month=2026-12").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    // Every day links to its week; the worked day shows its hours.
    assert!(
        page.body.contains("/calendar?week=2026-W50"),
        "{}",
        page.body
    );
    assert!(page.body.contains("4,00"), "{}", page.body);
    assert!(page.body.contains("December 2026"), "{}", page.body);
    assert!(page.body.contains("data-day=\"2026-12-09\""));
    // The 24th, 25th and 26th: Christmas Day is marked as a public holiday.
    assert!(page.body.contains("data-holiday"), "{}", page.body);
    // Bad values fall back to this month, like the week list does.
    let bad = web.get("/calendar?month=banana").await;
    assert_eq!(bad.status, StatusCode::OK);
    assert!(bad.body.contains("December 2026"));
}

#[tokio::test]
async fn another_persons_calendar_follows_the_access_rules() {
    let app = app().await;
    let mut admin = Web::new(&app, "admin", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let alice = add_user(&app, "alice", "editor").await;
    let id = work(&app, alice, None, "2026-12-09", "08:00", "09:00").await;

    // An administrator sees alice's week and month, and new entries made
    // from it are for alice.
    let page = admin
        .get(&format!("/calendar?week=2026-W50&user={alice}"))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(&format!("data-entry=\"{id}\"")));
    assert!(
        page.body.contains(&format!(
            "/entries/new?start=2026-12-08T10:15&#38;user={alice}"
        )),
        "{}",
        page.body
    );
    let month = admin
        .get(&format!("/calendar?month=2026-12&user={alice}"))
        .await;
    assert_eq!(month.status, StatusCode::OK);
    // Their own calendar does not show alice's entry.
    let own = admin.get("/calendar?week=2026-W50").await;
    assert!(!own.body.contains(&format!("data-entry=\"{id}\"")));

    // Anyone else's calendar is not found, as is a person who is not there
    // or a value that is no number.
    for q in [
        format!("week=2026-W50&user={alice}"),
        format!("month=2026-12&user={alice}"),
        "week=2026-W50&user=999".to_string(),
        "week=2026-W50&user=nobody".to_string(),
    ] {
        let res = bob.get(&format!("/calendar?{q}")).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{q}");
    }
    // Without "admin sees all", an administrator is a member like any other.
    app.exec("UPDATE organisations SET admin_sees_all = 0".into())
        .await;
    assert_eq!(
        admin
            .get(&format!("/calendar?week=2026-W50&user={alice}"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_calendar_needs_a_signed_in_user() {
    let app = app().await;
    let mut anon = Web::anonymous(&app);
    let res = anon.get("/calendar").await;
    assert_ne!(res.status, StatusCode::OK);
}

#[tokio::test]
async fn the_grid_follows_the_organisations_time_zone() {
    // 08:00 in Oslo is 07:00Z; in another zone the same instant lands in
    // another slot.
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let id = work(&app, alice, None, "2026-12-09", "08:00", "09:30").await;
    db(&app, |c| {
        vole_kit::db::settings::set(c, vole_kit::db::settings::TIMEZONE, "Asia/Tokyo")
    })
    .await;
    let page = web.get("/calendar?week=2026-W50").await;
    assert!(page.body.contains(&format!("data-entry=\"{id}\"")));
    // 07:00Z is 16:00 in Tokyo: slots 64..70.
    assert!(
        page.body.contains("--start: 64; --end: 70"),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn dst_week_pages_render() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let spring = work(&app, alice, None, "2026-03-29", "03:00", "04:00").await;
    let autumn = work(&app, alice, None, "2026-10-25", "03:00", "04:00").await;
    let page = web.get("/calendar?week=2026-W13").await;
    assert!(page.body.contains(&format!("data-entry=\"{spring}\"")));
    assert!(
        page.body.contains("--start: 12; --end: 16"),
        "{}",
        page.body
    );
    let page = web.get("/calendar?week=2026-W43").await;
    assert!(page.body.contains(&format!("data-entry=\"{autumn}\"")));
    assert!(
        page.body.contains("--start: 12; --end: 16"),
        "{}",
        page.body
    );
}
