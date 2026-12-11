//! The timesheet: the model, the page and the Word file.

mod common;

use std::io::Read as _;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use common::{App, HOST, Web, add_user};
use jiff::civil::{Date, date};
use jiff::{Timestamp, ToSpan as _};
use punctual_puffin::absences::{self, AbsenceInput};
use punctual_puffin::audit::Actor;
use punctual_puffin::clock::ManualClock;
use punctual_puffin::db::Source;
use punctual_puffin::entries::{self, EntryInput};
use punctual_puffin::org::{self, ORG_ID};
use punctual_puffin::period::{self, IsoWeek};
use punctual_puffin::projects::{self, ProjectInput};
use punctual_puffin::summary::{self, AbsenceKind};
use punctual_puffin::timesheet::{self, Mark, Options, Row, Timesheet, docx};
use rusqlite::Connection;
use tower::ServiceExt as _;

const H: i64 = 3600;
const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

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

/// Sets the weekly target of `user` from the Monday `from` on.
async fn set_target(app: &App, user: i64, from: Date, minutes: Option<i64>) {
    db(app, move |c| org::set_weekly_target(c, user, from, minutes)).await;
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

/// Adds a finished entry for `user` on the local day `day` from `from` to
/// `to` (the next day when `to` is earlier); its id.
async fn work(
    app: &App,
    user: i64,
    project: Option<i64>,
    day: &'static str,
    from: &str,
    to: &str,
) -> i64 {
    work_with(app, user, project, day, from, to, "").await
}

async fn work_with(
    app: &App,
    user: i64,
    project: Option<i64>,
    day: &'static str,
    from: &str,
    to: &str,
    description: &str,
) -> i64 {
    let tz = period::tz_from_name("Europe/Oslo");
    let start = period::parse_local(day, from, &tz).unwrap();
    let mut end = period::parse_local(day, to, &tz).unwrap();
    if end <= start {
        end = end.checked_add(24.hours()).unwrap();
    }
    let input = EntryInput {
        project_id: project,
        description: description.into(),
        start,
        end: Some(end),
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
    .await
}

/// Adds an absence for `user`: a full day, or `minutes`.
async fn absent(app: &App, user: i64, day: Date, kind: AbsenceKind, minutes: Option<i64>) {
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
                minutes,
                full_day: minutes.is_none(),
                note: String::new(),
            },
            &member,
        )
        .unwrap();
        Ok(())
    })
    .await;
}

/// Marks entry `id` as needing a look for `reason`.
async fn flag(app: &App, id: i64, reason: &str) {
    app.exec(format!(
        "UPDATE time_entries SET status = 'needs_review', review_reason = '{reason}' WHERE id = {id}"
    ))
    .await;
}

async fn sheet(app: &App, user: i64, from: Date, to: Date, opts: Options) -> Timesheet {
    db(app, move |c| {
        let o = org::org(c)?;
        timesheet::build(c, &o, user, from, to, t0(), opts)
    })
    .await
}

/// `word/document.xml` of a Word file.
fn document_xml(bytes: &[u8]) -> String {
    part(bytes, "word/document.xml")
}

fn part(bytes: &[u8], name: &str) -> String {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
    let mut file = zip.by_name(name).unwrap();
    let mut out = String::new();
    file.read_to_string(&mut out).unwrap();
    out
}

/// The text of a Word document, without the markup (runs joined).
fn plain(xml: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in xml.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
}

/// A GET whose answer is kept as bytes.
async fn get_raw(web: &Web<'_>, path: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::get(path).body(Body::empty()).unwrap();
    let h = req.headers_mut();
    h.insert(header::HOST, HeaderValue::from_static(HOST));
    h.insert(
        header::COOKIE,
        HeaderValue::from_str(&web.cookie_header()).unwrap(),
    );
    let peer: SocketAddr = "127.0.0.1:40000".parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(peer));
    let res = web.app.router.clone().oneshot(req).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, headers, body.to_vec())
}

fn day(ts: &Timesheet, d: Date) -> Option<&timesheet::DayBlock> {
    ts.weeks.iter().flat_map(|w| &w.days).find(|b| b.date == d)
}

fn row_seconds(rows: &[Row]) -> Vec<i64> {
    rows.iter()
        .map(|r| match r {
            Row::Work { seconds, .. } | Row::Absence { seconds, .. } => *seconds,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The model
// ---------------------------------------------------------------------------

#[tokio::test]
async fn build_groups_by_week_and_day() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    set_target(&app, alice, date(2025, 1, 6), Some(2250)).await;
    let praksis = project(&app, "Praksis", true).await;
    let kurs = project(&app, "Kurs", true).await;
    work(&app, alice, Some(praksis), "2026-11-30", "08:00", "15:30").await;
    work(&app, alice, Some(praksis), "2026-12-02", "08:00", "12:00").await;
    work(&app, alice, Some(kurs), "2026-12-08", "09:00", "13:00").await;
    absent(&app, alice, date(2026, 12, 11), AbsenceKind::Holiday, None).await;

    let ts = sheet(
        &app,
        alice,
        date(2026, 11, 30),
        date(2026, 12, 13),
        Options::default(),
    )
    .await;
    assert_eq!(ts.weeks.len(), 2);
    assert_eq!(ts.weeks[0].week, IsoWeek::new(2026, 49).unwrap());
    assert_eq!(ts.weeks[1].week, IsoWeek::new(2026, 50).unwrap());
    assert_eq!(ts.weeks[0].days.len(), 5);
    assert_eq!(ts.weeks[1].days.len(), 5);
    assert_eq!(day(&ts, date(2026, 11, 30)).unwrap().work_s, 7 * H + 1800);
    assert_eq!(day(&ts, date(2026, 12, 2)).unwrap().work_s, 4 * H);
    assert_eq!(day(&ts, date(2026, 12, 8)).unwrap().work_s, 4 * H);
    let friday = day(&ts, date(2026, 12, 11)).unwrap();
    assert_eq!(friday.absence_s, 7 * H + 1800);
    assert_eq!(friday.sum_s(), 7 * H + 1800);
    assert!(matches!(
        friday.rows[0],
        Row::Absence {
            kind: AbsenceKind::Holiday,
            full_day: true,
            ..
        }
    ));
    assert_eq!(ts.weeks[0].totals.counted_s, 11 * H + 1800);
    assert_eq!(ts.weeks[1].totals.sum_s(), 11 * H + 1800);
    assert_eq!(ts.person, "alice");
    assert_eq!(ts.weekly_target_min, Some(2250));
    assert!(!ts.target_varies);
    assert_eq!(ts.needs_review, 0);
}

#[tokio::test]
async fn weekdays_always_present() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis", true).await;
    work(&app, alice, Some(praksis), "2026-11-30", "08:00", "12:00").await;
    work(&app, alice, Some(praksis), "2026-12-05", "10:00", "12:00").await;

    let ts = sheet(
        &app,
        alice,
        date(2026, 11, 30),
        date(2026, 12, 6),
        Options::default(),
    )
    .await;
    let days: Vec<Date> = ts.weeks[0].days.iter().map(|d| d.date).collect();
    // Monday to Friday, and Saturday because it has a row; not Sunday.
    assert_eq!(
        days,
        vec![
            date(2026, 11, 30),
            date(2026, 12, 1),
            date(2026, 12, 2),
            date(2026, 12, 3),
            date(2026, 12, 4),
            date(2026, 12, 5),
        ]
    );
    let wednesday = day(&ts, date(2026, 12, 2)).unwrap();
    assert!(wednesday.rows.is_empty());
    assert_eq!(wednesday.work_s, 0);
    assert_eq!(wednesday.absence_s, 0);
}

#[tokio::test]
async fn totals_match_summary() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    set_target(&app, alice, date(2025, 1, 6), Some(2250)).await;
    let praksis = project(&app, "Praksis", true).await;
    let annet = project(&app, "Annet", false).await;
    work(&app, alice, Some(praksis), "2026-12-07", "08:00", "15:30").await;
    work(&app, alice, Some(annet), "2026-12-08", "08:00", "10:00").await;
    work(&app, alice, None, "2026-12-08", "10:00", "11:15").await;
    work(&app, alice, Some(praksis), "2026-12-09", "22:00", "01:00").await;
    absent(
        &app,
        alice,
        date(2026, 12, 10),
        AbsenceKind::Sickness,
        Some(225),
    )
    .await;
    // A running timer is not in the sums.
    db(&app, move |c| {
        entries::timer::start_timer(c, t0(), Actor::User(alice), ORG_ID, alice, None, "").unwrap();
        Ok(())
    })
    .await;

    let (from, to) = (date(2026, 12, 7), date(2026, 12, 13));
    let ts = sheet(&app, alice, from, to, Options::default()).await;
    let stored = db(&app, move |c| {
        let o = org::org(c)?;
        summary::load_range(c, &o, alice, from, to)
    })
    .await;
    assert_eq!(ts.totals, stored);
    assert_eq!(ts.weeks[0].totals, stored);
    assert_eq!(ts.totals.counted_s, 10 * H + 1800);
    assert_eq!(ts.totals.other_s, 3 * H + 900);
    assert_eq!(ts.running, 1);
    // The days add up to the week.
    let days: i64 = ts.weeks[0].days.iter().map(|d| d.sum_s()).sum();
    assert_eq!(days, stored.sum_s());
}

#[tokio::test]
async fn partial_week_target_prorated() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    set_target(&app, alice, date(2025, 1, 6), Some(2250)).await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 12, 9),
        date(2026, 12, 11),
        Options::default(),
    )
    .await;
    assert_eq!(ts.weeks.len(), 1);
    assert_eq!(ts.weeks[0].weekdays_in_period, 3);
    assert_eq!(ts.weeks[0].totals.target_s, Some(22 * H + 1800));
    let xml = plain(&document_xml(&docx::render(&ts)));
    assert!(xml.contains("Ukemål (3 av 5 dager)"), "{xml}");
    assert!(xml.contains("Uke 50 (09.12.–11.12.2026)"), "{xml}");
}

#[tokio::test]
async fn projects_per_measure() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis", true).await;
    let trening = project(&app, "Trening", true).await;
    let hjemme = project(&app, "Hjemmearbeid", true).await;
    for d in ["2026-12-07", "2026-12-08", "2026-12-09", "2026-12-10"] {
        work(&app, alice, Some(praksis), d, "08:00", "13:00").await;
    }
    work(&app, alice, Some(trening), "2026-12-08", "14:00", "19:00").await;
    work(&app, alice, Some(hjemme), "2026-12-11", "08:00", "15:30").await;

    let ts = sheet(
        &app,
        alice,
        date(2026, 12, 7),
        date(2026, 12, 13),
        Options::default(),
    )
    .await;
    let got: Vec<(Option<String>, i64)> = ts
        .projects
        .iter()
        .map(|p| (p.name.clone(), p.seconds))
        .collect();
    assert_eq!(
        got,
        vec![
            (Some("Praksis".into()), 20 * H),
            (Some("Hjemmearbeid".into()), 7 * H + 1800),
            (Some("Trening".into()), 5 * H),
        ]
    );
    let xml = plain(&document_xml(&docx::render(&ts)));
    assert!(xml.contains("Timer per tiltak"));
    assert!(xml.contains("Praksis20,00Ja"), "{xml}");
    assert!(xml.contains("Sum32,50"), "{xml}");
}

#[tokio::test]
async fn rounded_rows_add_up_from_seconds() {
    // Three rows of 7 h 20 min are 7,33 each, and 22,00 together.
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis", true).await;
    for d in ["2026-12-07", "2026-12-08", "2026-12-09"] {
        work(&app, alice, Some(praksis), d, "08:00", "15:20").await;
    }
    let ts = sheet(
        &app,
        alice,
        date(2026, 12, 7),
        date(2026, 12, 13),
        Options::default(),
    )
    .await;
    assert_eq!(ts.totals.counted_s, 22 * H);
    let xml = plain(&document_xml(&docx::render(&ts)));
    assert_eq!(xml.matches("7,33").count(), 6, "rows and day sums: {xml}");
    assert!(xml.contains("Arbeid22,00"), "{xml}");
    assert!(xml.contains("Praksis22,00Ja"), "{xml}");
    assert!(!xml.contains("21,99"));
}

#[tokio::test]
async fn dst_week_timesheet() {
    // The night the clocks go back: 01:30 to 03:30 on the clock is three hours.
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis", true).await;
    work(&app, alice, Some(praksis), "2026-10-25", "01:30", "03:30").await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 10, 19),
        date(2026, 10, 25),
        Options::default(),
    )
    .await;
    assert_eq!(ts.weeks[0].week, IsoWeek::new(2026, 43).unwrap());
    let sunday = day(&ts, date(2026, 10, 25)).unwrap();
    assert_eq!(row_seconds(&sunday.rows), vec![3 * H]);
    let xml = plain(&document_xml(&docx::render(&ts)));
    assert!(xml.contains("01:3003:303,00"), "{xml}");
}

#[tokio::test]
async fn past_weeks_keep_their_target() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    set_target(&app, alice, date(2025, 1, 6), Some(2250)).await;
    set_target(&app, alice, date(2026, 12, 7), Some(1800)).await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 11, 30),
        date(2026, 12, 13),
        Options::default(),
    )
    .await;
    assert_eq!(ts.weeks[0].totals.target_s, Some(37 * H + 1800));
    assert_eq!(ts.weeks[1].totals.target_s, Some(30 * H));
    assert_eq!(ts.weeks[0].weekly_target_min, Some(2250));
    assert_eq!(ts.weeks[1].weekly_target_min, Some(1800));
    assert_eq!(ts.weekly_target_min, None);
    assert!(ts.target_varies);
    let xml = plain(&document_xml(&docx::render(&ts)));
    assert!(xml.contains("Ukemål: endres i perioden"), "{xml}");
    let past = sheet(
        &app,
        alice,
        date(2026, 11, 30),
        date(2026, 12, 6),
        Options::default(),
    )
    .await;
    let xml = plain(&document_xml(&docx::render(&past)));
    assert!(xml.contains("Ukemål: 37,50 t per uke"), "{xml}");
}

#[tokio::test]
async fn public_holidays_lower_the_target_and_show() {
    // 2026-W14: Maundy Thursday and Good Friday.
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    set_target(&app, alice, date(2025, 1, 6), Some(2250)).await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 3, 30),
        date(2026, 4, 5),
        Options::default(),
    )
    .await;
    assert_eq!(ts.weeks[0].totals.target_s, Some(22 * H + 1800));
    assert!(day(&ts, date(2026, 4, 2)).unwrap().holiday);
    let xml = plain(&document_xml(&docx::render(&ts)));
    assert!(xml.contains("Helligdag"), "{xml}");
}

#[tokio::test]
async fn marks_say_where_an_entry_came_from() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let admin = add_user(&app, "admin", "admin").await;
    let praksis = project(&app, "Praksis", true).await;
    let annet = project(&app, "Annet", false).await;
    let zone = work(&app, alice, Some(praksis), "2026-12-07", "08:00", "12:00").await;
    let edited = work_with(
        &app,
        alice,
        Some(praksis),
        "2026-12-08",
        "08:00",
        "12:00",
        "Møte & plan <ny>",
    )
    .await;
    work(&app, alice, Some(annet), "2026-12-09", "08:00", "09:00").await;
    app.exec(format!(
        "UPDATE time_entries SET source = 'zone' WHERE id = {zone};
         UPDATE time_entries SET updated_by = {admin} WHERE id = {edited};"
    ))
    .await;
    flag(&app, edited, "edited_by_other").await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 12, 7),
        date(2026, 12, 13),
        Options::default(),
    )
    .await;
    let marks = |d: Date| match &day(&ts, d).unwrap().rows[0] {
        Row::Work { marks, .. } => marks.clone(),
        Row::Absence { .. } => panic!("not work"),
    };
    assert_eq!(
        marks(date(2026, 12, 7)),
        vec![Mark::Automatic(Source::Zone)]
    );
    assert_eq!(
        marks(date(2026, 12, 8)),
        vec![
            Mark::NeedsReview(Some(punctual_puffin::db::ReviewReason::EditedByOther)),
            Mark::EditedBy("admin".into())
        ]
    );
    assert_eq!(marks(date(2026, 12, 9)), vec![Mark::NotCounted]);
    let xml = document_xml(&docx::render(&ts));
    assert!(xml.contains("Møte &amp; plan &lt;ny&gt;"), "{xml}");
    let text = plain(&xml);
    assert!(text.contains("Automatisk (sone)"));
    assert!(text.contains("Må sjekkes. Endret av admin"), "{text}");
    assert!(text.contains("Teller ikke mot ukemålet"));
    assert!(text.contains("Annet arbeid (teller ikke mot ukemålet)"));
}

#[tokio::test]
async fn the_vacation_balance_is_on_the_sheet() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    set_target(&app, alice, date(2025, 1, 6), Some(2250)).await;
    absent(&app, alice, date(2026, 12, 7), AbsenceKind::Holiday, None).await;
    absent(&app, alice, date(2026, 6, 1), AbsenceKind::Holiday, None).await;
    absent(
        &app,
        alice,
        date(2026, 6, 2),
        AbsenceKind::Holiday,
        Some(225),
    )
    .await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 12, 7),
        date(2026, 12, 13),
        Options::default(),
    )
    .await;
    assert_eq!(ts.vacation.len(), 1);
    let xml = plain(&document_xml(&docx::render(&ts)));
    assert!(
        xml.contains("Ferie 2026: brukt 2,5 av 25 dager, igjen 22,5."),
        "{xml}"
    );
}

// ---------------------------------------------------------------------------
// The Word file
// ---------------------------------------------------------------------------

#[tokio::test]
async fn docx_contains_norwegian_layout() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    set_target(&app, alice, date(2025, 1, 6), Some(2250)).await;
    let praksis = project(&app, "Praksis", true).await;
    work(&app, alice, Some(praksis), "2026-12-07", "08:00", "16:00").await;
    db(&app, move |c| {
        let id: i64 = c.query_row("SELECT max(id) FROM time_entries", [], |r| r.get(0))?;
        entries::breaks::add_break(
            c,
            t0(),
            Actor::User(alice),
            ORG_ID,
            id,
            period::BreakSpan::Minutes(30),
        )
        .unwrap();
        Ok(())
    })
    .await;
    // The page is in English for this browser; the file is Norwegian anyway.
    let page = web.get("/timesheet").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Timesheet"));

    let (status, headers, bytes) =
        get_raw(&web, "/timesheet.docx?from=2026-12-07&to=2026-12-13").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], DOCX);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"timeliste-alice-2026-12-07-2026-12-13.docx\""
    );
    let xml = plain(&document_xml(&bytes));
    for want in [
        "Timeliste",
        "Navn: alice",
        "Periode: 07.12.2026–13.12.2026",
        "Ukemål: 37,50 t per uke",
        "Laget: 11.12.2026 kl. 10:00",
        "Uke 50 (07.12.–13.12.2026)",
        "Dato",
        "Aktivitet",
        "Fra",
        "Til",
        "Pause",
        "Timer",
        "Merknad",
        "ma 07.12Praksis08:0016:0030 min7,50",
        "Sum dag7,50",
        "ti 08.12–0,00",
        "Sum for perioden",
        "Mål for perioden37,50",
        "Avvik−30,00",
        "Timer per tiltak",
    ] {
        assert!(xml.contains(want), "{want} in {xml}");
    }
    assert!(!xml.contains("lø 12.12"), "no empty weekend days");
    assert!(!xml.contains("Utkast"));
    // The other parts are there and name the page fields.
    let footer = part(&bytes, "word/footer1.xml");
    assert!(footer.contains("PAGE") && footer.contains("NUMPAGES"));
    assert!(plain(&footer).contains("Side "));
    assert!(part(&bytes, "[Content_Types].xml").contains("wordprocessingml.document.main+xml"));
    let styles = part(&bytes, "word/styles.xml");
    assert!(styles.contains("Calibri") && styles.contains("w:val=\"20\""));
    let doc = document_xml(&bytes);
    assert!(doc.contains("<w:pgSz w:w=\"11906\" w:h=\"16838\"/>"));
    assert!(doc.contains("w:left=\"1134\""));
}

#[tokio::test]
async fn docx_has_no_signature_by_default() {
    let app = app().await;
    let web = Web::new(&app, "alice", "editor").await;
    let (_, _, bytes) = get_raw(&web, "/timesheet.docx").await;
    assert!(!plain(&document_xml(&bytes)).contains("Underskrift"));
    let (_, _, bytes) = get_raw(&web, "/timesheet.docx?signature=true").await;
    assert!(plain(&document_xml(&bytes)).contains("Dato: ____________   Underskrift:"));
}

#[tokio::test]
async fn docx_warns_on_unchecked() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis", true).await;
    let first = work(&app, alice, Some(praksis), "2026-12-07", "08:00", "12:00").await;
    let second = work(&app, alice, Some(praksis), "2026-12-08", "08:00", "12:00").await;
    let (from, to) = (date(2026, 12, 7), date(2026, 12, 13));

    let ts = sheet(&app, alice, from, to, Options::default()).await;
    assert!(!plain(&document_xml(&docx::render(&ts))).contains("Utkast"));

    flag(&app, first, "late_event").await;
    let ts = sheet(&app, alice, from, to, Options::default()).await;
    assert_eq!(ts.needs_review, 1);
    let doc = document_xml(&docx::render(&ts));
    assert!(plain(&doc).contains("Utkast: 1 oppføring er ikke sjekket ennå."));
    assert!(doc.contains("w:color w:val=\"C00000\""));

    flag(&app, second, "possible_duplicate").await;
    let ts = sheet(&app, alice, from, to, Options::default()).await;
    assert!(
        plain(&document_xml(&docx::render(&ts)))
            .contains("Utkast: 2 oppføringer er ikke sjekket ennå.")
    );
}

#[tokio::test]
async fn a_running_entry_makes_a_draft_and_stays_out_of_the_sums() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis", true).await;
    db(&app, move |c| {
        entries::timer::start_timer(
            c,
            at("2026-12-11T07:00:00Z"),
            Actor::User(alice),
            ORG_ID,
            alice,
            Some(praksis),
            "",
        )
        .unwrap();
        Ok(())
    })
    .await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 12, 7),
        date(2026, 12, 13),
        Options::default(),
    )
    .await;
    assert_eq!(ts.running, 1);
    assert_eq!(ts.totals.counted_s, 0);
    assert!(ts.needs_confirm());
    let xml = plain(&document_xml(&docx::render(&ts)));
    assert!(
        xml.contains("Utkast: 1 oppføring går fortsatt og er ikke med i summene."),
        "{xml}"
    );
    assert!(xml.contains("fr 11.12Praksis08:00–Går fortsatt"), "{xml}");
}

#[tokio::test]
async fn export_asks_before_unchecked() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let praksis = project(&app, "Praksis", true).await;
    let reasons = [
        ("2026-12-07", "possible_duplicate"),
        ("2026-12-08", "late_event"),
        ("2026-12-09", "stopped_by_other"),
        ("2026-12-10", "auto_closed"),
        ("2026-12-11", "edited_by_other"),
    ];
    for (d, reason) in reasons {
        let id = work(&app, alice, Some(praksis), d, "08:00", "09:00").await;
        flag(&app, id, reason).await;
    }
    let q = "from=2026-12-07&to=2026-12-13";
    let ask = web.get(&format!("/timesheet.docx?{q}")).await;
    assert_eq!(ask.status, StatusCode::OK);
    assert!(ask.header("content-type").starts_with("text/html"));
    assert!(ask.body.contains("5 entries need a look"), "{}", ask.body);
    for label in [
        "Possible duplicate",
        "late",
        "another timer or person",
        "closed",
        "Changed by someone else",
    ] {
        assert!(
            ask.body.to_lowercase().contains(&label.to_lowercase()),
            "{label}: {}",
            ask.body
        );
    }
    assert!(
        ask.body
            .contains("/timesheet.docx?from=2026-12-07&#38;to=2026-12-13&#38;confirm=1")
    );
    assert!(ask.body.contains("href=\"/review\""));
    assert_eq!(app.count("SELECT count(*) FROM exports").await, 0);

    let (status, headers, bytes) = get_raw(&web, &format!("/timesheet.docx?{q}&confirm=1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], DOCX);
    assert!(plain(&document_xml(&bytes)).contains("Utkast: 5 oppføringer er ikke sjekket ennå."));

    // The page warns too, with a way to the list.
    let page = web.get(&format!("/timesheet?{q}")).await;
    assert!(page.body.contains("5 entries in this period need a look."));
}

#[tokio::test]
async fn a_full_day_off_with_work_is_marked_and_asked_about() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    set_target(&app, alice, date(2025, 1, 6), Some(2250)).await;
    let trening = project(&app, "Trening", true).await;
    absent(&app, alice, date(2026, 12, 8), AbsenceKind::Sickness, None).await;
    work(&app, alice, Some(trening), "2026-12-08", "18:00", "19:00").await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 12, 7),
        date(2026, 12, 13),
        Options::default(),
    )
    .await;
    assert_eq!(ts.conflict_days, vec![date(2026, 12, 8)]);
    assert!(day(&ts, date(2026, 12, 8)).unwrap().conflict);
    assert!(!ts.is_draft());
    let xml = plain(&document_xml(&docx::render(&ts)));
    assert!(xml.contains("Sykdom – hel dag"), "{xml}");
    assert!(
        xml.contains("Sum dag8,50Hel fraværsdag og ført arbeid"),
        "{xml}"
    );

    let page = web.get("/timesheet?from=2026-12-07&to=2026-12-13").await;
    assert!(page.body.contains("Absence and work"), "{}", page.body);
    let ask = web
        .get("/timesheet.docx?from=2026-12-07&to=2026-12-13")
        .await;
    assert!(ask.header("content-type").starts_with("text/html"));
    assert!(ask.body.contains("full day of absence and logged work"));
    let (_, headers, _) = get_raw(
        &web,
        "/timesheet.docx?from=2026-12-07&to=2026-12-13&confirm=1",
    )
    .await;
    assert_eq!(headers[header::CONTENT_TYPE], DOCX);
}

#[tokio::test]
async fn export_is_logged() {
    let app = app().await;
    let web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let praksis = project(&app, "Praksis", true).await;
    let id = work(&app, alice, Some(praksis), "2026-12-07", "08:00", "12:00").await;
    flag(&app, id, "auto_closed").await;
    let (status, _, _) = get_raw(
        &web,
        "/timesheet.docx?from=2026-12-07&to=2026-12-13&confirm=1&signature=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let row: (i64, i64, String, String, String, String, i64, String) = db(&app, |c| {
        c.query_row(
            "SELECT subject_user_id, requested_by, kind, format, period_from, period_to,
                    needs_review_count, at FROM exports",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            },
        )
    })
    .await;
    assert_eq!(
        row,
        (
            alice,
            alice,
            "timesheet".into(),
            "docx".into(),
            "2026-12-07".into(),
            "2026-12-13".into(),
            1,
            "2026-12-11T09:00:00Z".into()
        )
    );
    let audit: (String, String, i64, String) = db(&app, |c| {
        c.query_row(
            "SELECT subject_kind, action, subject_user_id, at FROM audit_log
              WHERE subject_kind = 'export'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
    })
    .await;
    assert_eq!(
        audit,
        (
            "export".into(),
            "export".into(),
            alice,
            "2026-12-11T09:00:00Z".into()
        )
    );
}

#[tokio::test]
async fn admin_exports_other_person() {
    let app = app().await;
    let mut admin = Web::new(&app, "admin", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let alice = add_user(&app, "alice", "editor").await;
    let admin_id = uid(&app, "admin").await;
    let praksis = project(&app, "Praksis", true).await;
    work(&app, alice, Some(praksis), "2026-12-07", "08:00", "12:00").await;

    let path = format!("/timesheet.docx?from=2026-12-07&to=2026-12-13&user={alice}");
    let (status, headers, bytes) = get_raw(&admin, &path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], DOCX);
    assert!(plain(&document_xml(&bytes)).contains("Navn: alice"));
    let requested: (i64, i64) = db(&app, |c| {
        c.query_row(
            "SELECT subject_user_id, requested_by FROM exports",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    })
    .await;
    assert_eq!(requested, (alice, admin_id));
    let page = admin.get(&format!("/timesheet?user={alice}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("alice"));

    // Someone else's sheet is not found, as a page and as a file.
    assert_eq!(bob.get(&path).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        bob.get(&format!("/timesheet?user={alice}")).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        bob.get("/timesheet?user=nobody").await.status,
        StatusCode::NOT_FOUND
    );
    // Without "admin sees all", an administrator is a member like any other.
    app.exec("UPDATE organisations SET admin_sees_all = 0".into())
        .await;
    assert_eq!(admin.get(&path).await.status, StatusCode::NOT_FOUND);
    assert_eq!(app.count("SELECT count(*) FROM exports").await, 1);
}

#[tokio::test]
async fn a_viewer_downloads_their_own_sheet() {
    let app = app().await;
    let web = Web::new(&app, "vera", "viewer").await;
    let (status, headers, _) = get_raw(&web, "/timesheet.docx").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], DOCX);
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_page_shows_weeks_sums_and_projects() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    set_target(&app, alice, date(2025, 1, 6), Some(2250)).await;
    let praksis = project(&app, "Praksis", true).await;
    work(&app, alice, Some(praksis), "2026-12-07", "08:00", "15:30").await;
    absent(&app, alice, date(2026, 12, 8), AbsenceKind::Holiday, None).await;

    let page = web.get("/timesheet").await;
    assert_eq!(page.status, StatusCode::OK);
    for want in [
        "Week 50 (07.12.–13.12.2026)",
        "Praksis",
        "7,50",
        "Holiday – full day",
        "Total for the period",
        "Hours per project",
        "Download Word",
        "name=\"signature\"",
        "action=\"/timesheet.docx\"",
        "Holiday 2026: 1 of 25 days used, 24 left.",
        "Weekly target: 37,50 h per week",
        "/timesheet?from=2026-11-30&#38;to=2026-12-06",
        "/timesheet?from=2026-12-01&#38;to=2026-12-31",
        "/static/timesheet.css",
    ] {
        assert!(page.body.contains(want), "{want}: {}", page.body);
    }
    // The nav has the timesheet.
    assert!(page.body.contains("href=\"/timesheet\""));
    // The stylesheet is served.
    assert_eq!(
        web.get("/static/timesheet.css").await.status,
        StatusCode::OK
    );

    let month = web.get("/timesheet?preset=month").await;
    assert!(month.body.contains("Week 49 (01.12.–06.12.2026)"));
    assert!(month.body.contains("Week 53 (28.12.–31.12.2026)"));

    let nb = web
        .send(
            Request::get("/timesheet")
                .header(header::ACCEPT_LANGUAGE, "nb")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert!(nb.body.contains("Timeliste"), "{}", nb.body);
}

#[tokio::test]
async fn a_bad_period_is_explained() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let page = web.get("/timesheet?from=2026-12-11&to=2026-12-01").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("before its start"), "{}", page.body);
    assert!(page.body.contains("Week 50 (07.12.–13.12.2026)"));
    let page = web.get("/timesheet?from=2020-01-01&to=2026-12-01").await;
    assert!(page.body.contains("at most 366 days"));
    let file = web.get("/timesheet.docx?from=nonsense&to=2026-12-01").await;
    assert_eq!(file.status, StatusCode::BAD_REQUEST);
    assert_eq!(app.count("SELECT count(*) FROM exports").await, 0);
}

/// Writes a Word file from synthetic data to the path in `PUFFIN_SAMPLE_DOCX`,
/// to look at the layout in a word processor. Not run by default:
/// `PUFFIN_SAMPLE_DOCX=/tmp/sample.docx cargo test --test timesheet -- --ignored`.
#[tokio::test]
#[ignore]
async fn write_sample_docx() {
    let Ok(path) = std::env::var("PUFFIN_SAMPLE_DOCX") else {
        return;
    };
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    set_target(&app, alice, date(2025, 1, 6), Some(2250)).await;
    let praksis = project(&app, "Praksis", true).await;
    let kurs = project(&app, "Kurs", true).await;
    let hjemme = project(&app, "Hjemmearbeid", true).await;
    let trening = project(&app, "Trening", true).await;
    let annet = project(&app, "Annet", false).await;
    for d in ["2026-11-30", "2026-12-01", "2026-12-03"] {
        let id = work(&app, alice, Some(praksis), d, "08:00", "16:00").await;
        db(&app, move |c| {
            entries::breaks::add_break(
                c,
                t0(),
                Actor::User(alice),
                ORG_ID,
                id,
                period::BreakSpan::Minutes(30),
            )
            .unwrap();
            Ok(())
        })
        .await;
    }
    work_with(
        &app,
        alice,
        Some(kurs),
        "2026-12-02",
        "09:00",
        "14:00",
        "Kurs i bokføring",
    )
    .await;
    work(&app, alice, Some(trening), "2026-12-02", "17:00", "18:15").await;
    absent(
        &app,
        alice,
        date(2026, 12, 4),
        AbsenceKind::Sickness,
        Some(240),
    )
    .await;
    let zone = work(&app, alice, Some(praksis), "2026-12-07", "07:58", "15:41").await;
    app.exec(format!(
        "UPDATE time_entries SET source = 'zone' WHERE id = {zone}"
    ))
    .await;
    work(&app, alice, Some(hjemme), "2026-12-08", "08:30", "12:00").await;
    work(&app, alice, Some(annet), "2026-12-08", "12:30", "13:00").await;
    let late = work(&app, alice, Some(praksis), "2026-12-09", "08:00", "15:20").await;
    flag(&app, late, "late_event").await;
    absent(&app, alice, date(2026, 12, 10), AbsenceKind::Holiday, None).await;
    work(&app, alice, Some(trening), "2026-12-05", "10:00", "11:00").await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 11, 30),
        date(2026, 12, 13),
        Options { signature: true },
    )
    .await;
    std::fs::write(path, docx::render(&ts)).unwrap();
}
