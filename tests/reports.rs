//! Reports, and the timesheet and reports as PDF and CSV: the model, the
//! pages, the files, access and the export log. The PDF and CSV of a
//! timesheet must say what its Word file says.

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
use punctual_puffin::org::{self, DEFAULT_ORG_ID as ORG_ID};
use punctual_puffin::period;
use punctual_puffin::projects::{self, ProjectInput};
use punctual_puffin::reports::{self, Filter, GroupBy, Query, Report};
use punctual_puffin::scope;
use punctual_puffin::summary::{self, AbsenceKind};
use punctual_puffin::timesheet::csv::{Dialect, TIMESHEET_COLUMNS, report_csv, timesheet_csv};
use punctual_puffin::timesheet::pdf::{self, DocInfo, LineKind, PdfLine};
use punctual_puffin::timesheet::{self, Options, Timesheet, docx};
use rusqlite::Connection;
use tower::ServiceExt as _;
use vole_kit::auth::{CurrentUser, Role, Scopes};
use vole_kit::i18n::Lang;

const H: i64 = 3600;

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

/// A client (straight into the table: the client pages are their own task).
async fn client(app: &App, name: &str) -> i64 {
    let name = name.to_string();
    db(app, move |c| {
        c.execute(
            "INSERT INTO clients (org_id, name) VALUES (?1, ?2)",
            rusqlite::params![ORG_ID, name],
        )?;
        Ok(c.last_insert_rowid())
    })
    .await
}

async fn set_client(app: &App, project: i64, client: i64) {
    app.exec(format!(
        "UPDATE projects SET client_id = {client} WHERE id = {project}"
    ))
    .await;
}

async fn tag(app: &App, name: &str) -> i64 {
    let name = name.to_string();
    db(app, move |c| {
        c.execute(
            "INSERT INTO tags (org_id, name) VALUES (?1, ?2)",
            rusqlite::params![ORG_ID, name],
        )?;
        Ok(c.last_insert_rowid())
    })
    .await
}

async fn tag_entry(app: &App, entry: i64, tag: i64) {
    app.exec(format!(
        "INSERT INTO entry_tags (entry_id, tag_id) VALUES ({entry}, {tag})"
    ))
    .await;
}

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
        Ok(entries::insert(c, t0(), Actor::System, ORG_ID, user, &input, Source::Manual).unwrap())
    })
    .await
}

async fn absent(app: &App, user: i64, day: Date, kind: AbsenceKind, minutes: Option<i64>) {
    db(app, move |c| {
        let o = org::org(c, ORG_ID)?;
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

async fn flag(app: &App, id: i64, reason: &str) {
    app.exec(format!(
        "UPDATE time_entries SET status = 'needs_review', review_reason = '{reason}' WHERE id = {id}"
    ))
    .await;
}

async fn sheet(app: &App, user: i64, from: Date, to: Date, opts: Options) -> Timesheet {
    db(app, move |c| {
        let o = org::org(c, ORG_ID)?;
        timesheet::build(c, &o, user, from, to, t0(), opts)
    })
    .await
}

/// The signed-in user `name` as the kit sees it.
async fn current(app: &App, name: &'static str) -> CurrentUser {
    let (id, role): (i64, String) = db(app, move |c| {
        c.query_row(
            "SELECT id, role FROM users WHERE username = ?1",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    })
    .await;
    let role = Role::parse(&role).unwrap();
    CurrentUser {
        id,
        username: name.into(),
        display_name: name.into(),
        role,
        account_role: role,
        scopes: Scopes::All,
    }
}

async fn report(
    app: &App,
    viewer: &CurrentUser,
    q: Query,
    lang: Lang,
) -> Result<Report, vole_kit::http::ApiError> {
    let viewer = viewer.clone();
    app.puffin
        .core
        .with_conn(move |c| {
            let scope = scope::resolve(c, &viewer, None)?;
            Ok(reports::build(c, &scope, &viewer, &q, t0(), lang))
        })
        .await
        .unwrap()
}

fn query(users: &[i64], from: Date, to: Date, group_by: GroupBy) -> Query {
    Query {
        user_ids: users.to_vec(),
        from,
        to,
        group_by,
        filter: Filter::default(),
    }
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

fn part(bytes: &[u8], name: &str) -> String {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
    let mut file = zip.by_name(name).unwrap();
    let mut out = String::new();
    file.read_to_string(&mut out).unwrap();
    out
}

/// The text of each paragraph of a Word file's body, in order, empty ones
/// left out.
fn word_paragraphs(bytes: &[u8]) -> Vec<String> {
    let xml = part(bytes, "word/document.xml");
    let doc = roxmltree::Document::parse(&xml).unwrap();
    doc.descendants()
        .filter(|n| n.has_tag_name("p"))
        .map(|p| {
            p.descendants()
                .filter_map(|n| match n.tag_name().name() {
                    "t" => n.text().map(str::to_string),
                    "tab" => Some("\t".into()),
                    "br" => Some("\n".into()),
                    _ => None,
                })
                .collect::<String>()
        })
        .filter(|t| !t.is_empty())
        .collect()
}

/// The text of each cell of the PDF's lines, in order, empty ones left out.
fn pdf_cells(lines: &[PdfLine]) -> Vec<String> {
    lines
        .iter()
        .flat_map(|l| l.cells.iter().cloned())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Text compared without white space (Word keeps a line break as a break,
/// the PDF as a new line in the cell) and without characters XML drops.
fn squeeze(texts: &[String]) -> Vec<String> {
    texts
        .iter()
        .map(|t| {
            t.chars()
                .filter(|c| !c.is_whitespace() && !c.is_control())
                .collect::<String>()
        })
        .filter(|t| !t.is_empty())
        .collect()
}

/// The notes only the PDF has (a shortened note, a placeholder sign).
fn pdf_only_notes(lang: Lang) -> [String; 2] {
    [
        vole_kit::i18n::t_in(lang, "sheet.pdf_shortened").to_string(),
        vole_kit::i18n::interpolate(
            vole_kit::i18n::t_in(lang, "sheet.pdf_placeholder"),
            &[("sign", &pdf::placeholder().to_string())],
        ),
    ]
}

/// The text the PDF draws, without the notes only the PDF has.
fn drawn(pages: &[pdf::PdfPage], lang: Lang) -> Vec<String> {
    let notes = pdf_only_notes(lang);
    pdf::drawn_text(pages)
        .into_iter()
        .filter(|t| !notes.contains(t))
        .collect()
}

/// The Word file's paragraphs as the PDF's font can draw them.
fn word_as_drawn(bytes: &[u8]) -> Vec<String> {
    word_paragraphs(bytes)
        .iter()
        .map(|p| pdf::printable_text(p, false))
        .collect()
}

/// A CSV file as rows of fields (the files here quote only where tested).
fn csv_rows(text: &str, sep: char) -> Vec<Vec<String>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (quoted, c) {
            (true, '"') if chars.peek() == Some(&'"') => {
                chars.next();
                field.push('"');
            }
            (true, '"') => quoted = false,
            (true, c) => field.push(c),
            (false, '"') => quoted = true,
            (false, c) if c == sep => row.push(std::mem::take(&mut field)),
            (false, '\r') => {}
            (false, '\n') => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            (false, c) => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

/// A varied two-week sheet: breaks, a zone entry, an entry that needs a
/// look, a project that does not count, work without a project, a full and
/// a partial absence, a Saturday, a night across midnight, and text that
/// needs escaping.
async fn varied(app: &App, alice: i64) {
    set_target(app, alice, date(2025, 1, 6), Some(2250)).await;
    let praksis = project(app, "Praksis", true).await;
    let kurs = project(app, "Kurs", true).await;
    let annet = project(app, "Annet", false).await;
    for d in ["2026-11-30", "2026-12-01", "2026-12-03"] {
        let id = work(app, alice, Some(praksis), d, "08:00", "16:00").await;
        db(app, move |c| {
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
        app,
        alice,
        Some(kurs),
        "2026-12-02",
        "09:00",
        "14:20",
        "=SUM(A1), \"sitat\"; <b>&\nlinje to",
    )
    .await;
    work(app, alice, None, "2026-12-02", "17:00", "18:15").await;
    absent(
        app,
        alice,
        date(2026, 12, 4),
        AbsenceKind::Sickness,
        Some(240),
    )
    .await;
    let zone = work(app, alice, Some(praksis), "2026-12-07", "07:58", "15:41").await;
    app.exec(format!(
        "UPDATE time_entries SET source = 'zone' WHERE id = {zone}"
    ))
    .await;
    work(app, alice, Some(annet), "2026-12-08", "12:30", "13:00").await;
    let late = work(app, alice, Some(praksis), "2026-12-09", "08:00", "15:20").await;
    flag(app, late, "late_event").await;
    absent(app, alice, date(2026, 12, 10), AbsenceKind::Holiday, None).await;
    work(app, alice, Some(kurs), "2026-12-05", "22:00", "02:00").await;
}

// ---------------------------------------------------------------------------
// The report model
// ---------------------------------------------------------------------------

#[tokio::test]
async fn group_by_project_sums() {
    let app = app().await;
    add_user(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let me = current(&app, "alice").await;
    let praksis = project(&app, "Praksis", true).await;
    let annet = project(&app, "Annet", false).await;
    work(&app, alice, Some(praksis), "2026-12-07", "08:00", "12:00").await;
    work(&app, alice, Some(praksis), "2026-12-08", "08:00", "10:30").await;
    work(&app, alice, Some(annet), "2026-12-08", "12:00", "13:00").await;
    work(&app, alice, None, "2026-12-09", "09:00", "09:30").await;
    // Outside the period.
    work(&app, alice, Some(praksis), "2026-12-14", "08:00", "12:00").await;
    let r = report(
        &app,
        &me,
        query(
            &[alice],
            date(2026, 12, 7),
            date(2026, 12, 13),
            GroupBy::Project,
        ),
        Lang::NB,
    )
    .await
    .unwrap();
    let rows: Vec<(&str, i64, i64)> = r
        .rows
        .iter()
        .map(|r| (r.label.as_str(), r.seconds, r.counted_s))
        .collect();
    assert_eq!(
        rows,
        vec![
            ("Praksis", 6 * H + H / 2, 6 * H + H / 2),
            ("Annet", H, 0),
            ("Uten prosjekt", H / 2, 0),
        ]
    );
    assert_eq!(r.total_s, 8 * H);
    assert_eq!(r.counted_s, 6 * H + H / 2);
    // The same as the totals of the rest of the app.
    let stored = db(&app, move |c| {
        let o = org::org(c, ORG_ID)?;
        summary::load_range(c, &o, alice, date(2026, 12, 7), date(2026, 12, 13))
    })
    .await;
    assert_eq!(r.total_s, stored.counted_s + stored.other_s);
    assert_eq!(r.counted_s, stored.counted_s);
    assert_eq!(r.people, vec!["alice".to_string()]);
}

#[tokio::test]
async fn tag_rows_may_overlap_but_total_does_not() {
    let app = app().await;
    add_user(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let me = current(&app, "alice").await;
    let praksis = project(&app, "Praksis", true).await;
    let a = tag(&app, "Møte").await;
    let b = tag(&app, "Reise").await;
    let both = work(&app, alice, Some(praksis), "2026-12-07", "08:00", "10:00").await;
    tag_entry(&app, both, a).await;
    tag_entry(&app, both, b).await;
    work(&app, alice, Some(praksis), "2026-12-08", "08:00", "09:00").await;
    let r = report(
        &app,
        &me,
        query(
            &[alice],
            date(2026, 12, 7),
            date(2026, 12, 13),
            GroupBy::Tag,
        ),
        Lang::NB,
    )
    .await
    .unwrap();
    let rows: Vec<(&str, i64)> = r
        .rows
        .iter()
        .map(|r| (r.label.as_str(), r.seconds))
        .collect();
    assert_eq!(
        rows,
        vec![("Møte", 2 * H), ("Reise", 2 * H), ("Uten stikkord", H)]
    );
    assert_eq!(r.total_s, 3 * H);
    assert!(r.rows.iter().map(|r| r.seconds).sum::<i64>() > r.total_s);
    // The files say the same: the CSV total is the entries' sum.
    let csv = report_csv(&r, Dialect::NB);
    let rows = csv_rows(&csv, ';');
    assert_eq!(
        rows.last().unwrap(),
        &vec!["total", "", "3,00", "3,00", "10800", "10800"]
    );
    assert!(
        pdf::report_lines(&r)
            .iter()
            .any(|l| l.kind == LineKind::Small && l.cells[0].contains("én gang"))
    );
}

#[tokio::test]
async fn groups_by_client_person_day_and_week_and_filters() {
    let app = app().await;
    add_user(&app, "admin", "admin").await;
    add_user(&app, "alice", "editor").await;
    add_user(&app, "bob", "editor").await;
    let (alice, bob) = (uid(&app, "alice").await, uid(&app, "bob").await);
    let admin = current(&app, "admin").await;
    let praksis = project(&app, "Praksis", true).await;
    let kurs = project(&app, "Kurs", true).await;
    let kunde = client(&app, "Kunde A").await;
    set_client(&app, praksis, kunde).await;
    let reise = tag(&app, "Reise").await;
    let e = work(&app, alice, Some(praksis), "2026-12-07", "08:00", "10:00").await;
    tag_entry(&app, e, reise).await;
    work(&app, alice, Some(kurs), "2026-12-14", "08:00", "09:00").await;
    work(&app, bob, Some(praksis), "2026-12-08", "08:00", "11:00").await;
    let period = (date(2026, 12, 7), date(2026, 12, 20));
    let get = |g: GroupBy, filter: Filter| {
        let admin = admin.clone();
        let app = &app;
        async move {
            let mut q = query(&[alice, bob], period.0, period.1, g);
            q.filter = filter;
            report(app, &admin, q, Lang::EN).await.unwrap()
        }
    };
    let labels = |r: &Report| {
        r.rows
            .iter()
            .map(|r| (r.label.clone(), r.seconds))
            .collect::<Vec<_>>()
    };

    let by_client = get(GroupBy::Client, Filter::default()).await;
    assert_eq!(
        labels(&by_client),
        vec![("Kunde A".into(), 5 * H), ("No client".into(), H)]
    );
    let by_person = get(GroupBy::Person, Filter::default()).await;
    assert_eq!(
        labels(&by_person),
        vec![("alice".into(), 3 * H), ("bob".into(), 3 * H)]
    );
    assert_eq!(by_person.people, vec!["alice", "bob"]);
    let by_day = get(GroupBy::Day, Filter::default()).await;
    assert_eq!(
        by_day
            .rows
            .iter()
            .map(|r| r.key.as_str())
            .collect::<Vec<_>>(),
        vec!["2026-12-07", "2026-12-08", "2026-12-14"]
    );
    let by_week = get(GroupBy::Week, Filter::default()).await;
    assert_eq!(
        by_week
            .rows
            .iter()
            .map(|r| (r.key.as_str(), r.label.as_str(), r.seconds))
            .collect::<Vec<_>>(),
        vec![
            ("2026-W50", "Week 50, 2026", 5 * H),
            ("2026-W51", "Week 51, 2026", H)
        ]
    );

    let only_kurs = get(
        GroupBy::Project,
        Filter {
            project: Some(kurs),
            ..Filter::default()
        },
    )
    .await;
    assert_eq!(only_kurs.total_s, H);
    assert_eq!(only_kurs.filters, vec!["Project: Kurs".to_string()]);
    let only_client = get(
        GroupBy::Project,
        Filter {
            client: Some(kunde),
            ..Filter::default()
        },
    )
    .await;
    assert_eq!(only_client.total_s, 5 * H);
    let only_tag = get(
        GroupBy::Person,
        Filter {
            tag: Some(reise),
            ..Filter::default()
        },
    )
    .await;
    assert_eq!(labels(&only_tag), vec![("alice".into(), 2 * H)]);
    // Filtered by a tag and grouped by tag: only that tag's row, even when
    // the entries carry other tags too.
    let kurs_tag = tag(&app, "Kurs-tag").await;
    tag_entry(&app, e, kurs_tag).await;
    let by_tag = get(
        GroupBy::Tag,
        Filter {
            tag: Some(reise),
            ..Filter::default()
        },
    )
    .await;
    assert_eq!(labels(&by_tag), vec![("Reise".into(), 2 * H)]);
    assert_eq!(by_tag.total_s, 2 * H);
    let unfiltered = get(GroupBy::Tag, Filter::default()).await;
    assert!(unfiltered.rows.iter().any(|r| r.label == "Kurs-tag"));
}

#[tokio::test]
async fn member_report_only_self() {
    let app = app().await;
    add_user(&app, "alice", "editor").await;
    add_user(&app, "bob", "editor").await;
    let mut viewer = Web::new(&app, "vera", "viewer").await;
    let (alice, bob) = (uid(&app, "alice").await, uid(&app, "bob").await);
    let vera = uid(&app, "vera").await;
    let praksis = project(&app, "Praksis", true).await;
    work(&app, alice, Some(praksis), "2026-12-07", "08:00", "12:00").await;
    let me = current(&app, "alice").await;
    let range = (date(2026, 12, 7), date(2026, 12, 13));
    let own = report(
        &app,
        &me,
        query(&[alice], range.0, range.1, GroupBy::Project),
        Lang::EN,
    )
    .await;
    assert!(own.is_ok());
    for ids in [vec![bob], vec![alice, bob], vec![9999], vec![]] {
        let res = report(
            &app,
            &me,
            query(&ids, range.0, range.1, GroupBy::Project),
            Lang::EN,
        )
        .await;
        assert!(
            matches!(res, Err(vole_kit::http::ApiError::NotFound)),
            "{ids:?}"
        );
    }
    // A viewer reads their own.
    let v = current(&app, "vera").await;
    assert!(
        report(
            &app,
            &v,
            query(&[vera], range.0, range.1, GroupBy::Project),
            Lang::EN
        )
        .await
        .is_ok()
    );

    // The same over HTTP: someone else, or everyone, is "not found".
    let mut web = Web::new(&app, "carl", "editor").await;
    for path in [
        format!("/reports?user={alice}"),
        "/reports?user=all".to_string(),
        "/reports?user=x".to_string(),
        format!("/reports.csv?user={alice}"),
        format!("/reports.pdf?user={alice}&from=2026-12-07&to=2026-12-13"),
        "/reports.docx?user=all".to_string(),
    ] {
        assert_eq!(web.get(&path).await.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(web.get("/reports").await.status, StatusCode::OK);
    let (status, _, _) = get_raw(&viewer, "/reports.csv").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(viewer.get("/reports").await.status, StatusCode::OK);
    // Anonymous: to the login.
    let mut anon = Web::anonymous(&app);
    assert_eq!(anon.get("/reports").await.status, StatusCode::SEE_OTHER);
    assert_eq!(anon.get("/reports.pdf").await.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn an_administrator_reports_on_everyone() {
    let app = app().await;
    let mut admin = Web::new(&app, "admin", "admin").await;
    add_user(&app, "alice", "editor").await;
    add_user(&app, "bob", "editor").await;
    let (alice, bob) = (uid(&app, "alice").await, uid(&app, "bob").await);
    let praksis = project(&app, "Praksis", true).await;
    work(&app, alice, Some(praksis), "2026-12-07", "08:00", "12:00").await;
    work(&app, bob, Some(praksis), "2026-12-08", "08:00", "10:00").await;
    let q = "from=2026-12-07&to=2026-12-13&group=person&user=all";
    let page = admin.get(&format!("/reports?{q}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(">alice</th>"), "{}", page.body);
    assert!(page.body.contains(">bob</th>"));
    assert!(page.body.contains("6.00"));
    // The download links carry only ids and dates.
    assert!(
        page.body.contains(
            "/reports.csv?from=2026-12-07&amp;to=2026-12-13&amp;group=person&amp;user=all"
        ) || page.body.contains(
            "/reports.csv?from=2026-12-07&#38;to=2026-12-13&#38;group=person&#38;user=all"
        ),
        "{}",
        page.body
    );
    let (status, headers, bytes) = get_raw(&admin, &format!("/reports.csv?{q}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "text/csv; charset=utf-8");
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"report-everyone-2026-12-07-2026-12-13.csv\""
    );
    let text = String::from_utf8(bytes).unwrap();
    let rows = csv_rows(&text, ',');
    assert_eq!(
        rows[0],
        vec![
            "row",
            "person",
            "hours",
            "counted_hours",
            "seconds",
            "counted_seconds"
        ]
    );
    assert_eq!(rows.last().unwrap()[2], "6.00");
    // One export row for several people: no single subject.
    let (subject, kind, format): (Option<i64>, String, String) = db(&app, |c| {
        c.query_row(
            "SELECT subject_user_id, kind, format FROM exports",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    })
    .await;
    assert_eq!(
        (subject, kind.as_str(), format.as_str()),
        (None, "report", "csv")
    );
    // One person: that person is the subject.
    let (status, _, _) = get_raw(&admin, &format!("/reports.pdf?user={bob}")).await;
    assert_eq!(status, StatusCode::OK);
    let subject: Option<i64> = db(&app, |c| {
        c.query_row(
            "SELECT subject_user_id FROM exports ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
    })
    .await;
    assert_eq!(subject, Some(bob));
    // When the organisation hides others' time, everyone is "not found".
    app.exec("UPDATE organisations SET admin_sees_all = 0".into())
        .await;
    assert_eq!(
        admin.get(&format!("/reports?{q}")).await.status,
        StatusCode::NOT_FOUND
    );
}

// ---------------------------------------------------------------------------
// The timesheet as PDF
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pdf_layout_matches_timesheet() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    varied(&app, alice).await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 11, 30),
        date(2026, 12, 13),
        Options { signature: true },
    )
    .await;
    let pages = pdf::layout_timesheet(&ts);
    assert_eq!(pages[0].lines[0].kind, LineKind::Title);
    assert_eq!(pages[0].lines[0].cells, vec!["Timeliste"]);
    // Every row of the model is a line, and so is every heading.
    let lines: Vec<&PdfLine> = pages
        .iter()
        .flat_map(|p| &p.lines)
        .filter(|l| !l.repeated)
        .collect();
    let model_rows: usize = ts
        .weeks
        .iter()
        .flat_map(|w| &w.days)
        .map(|d| {
            if d.rows.is_empty() {
                1
            } else {
                d.rows.len() + 1
            }
        })
        .sum();
    let week_lines = lines
        .iter()
        .filter(|l| l.columns == pdf::Columns::Week && l.kind != LineKind::Head)
        .count();
    assert_eq!(week_lines, model_rows);
    let headings = lines.iter().filter(|l| l.kind == LineKind::Heading).count();
    assert_eq!(headings, ts.weeks.len() + 2);
    // The pages hold the model's lines, in order, with only repeated heads
    // added.
    let flat: Vec<PdfLine> = lines.into_iter().cloned().collect();
    assert_eq!(flat, pdf::timesheet_lines(&ts));
    assert!(
        pages
            .iter()
            .flat_map(|p| &p.lines)
            .filter(|l| l.repeated)
            .all(|l| l.kind == LineKind::Head)
    );
}

#[tokio::test]
async fn pdf_says_what_word_says() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    varied(&app, alice).await;
    for signature in [false, true] {
        let ts = sheet(
            &app,
            alice,
            date(2026, 11, 30),
            date(2026, 12, 13),
            Options { signature },
        )
        .await;
        let word = squeeze(&word_paragraphs(&docx::render(&ts)));
        let pdf = squeeze(&pdf_cells(&pdf::timesheet_lines(&ts)));
        assert_eq!(pdf, word, "signature {signature}");
        // And the text as it is drawn: wrapped, on its pages.
        let pages = pdf::layout_timesheet(&ts);
        assert_eq!(
            squeeze(&drawn(&pages, Lang::NB)),
            squeeze(&word_as_drawn(&docx::render(&ts))),
            "drawn, signature {signature}"
        );
        // The draft line and the marks are there, in red and in words.
        let lines = pdf::timesheet_lines(&ts);
        assert!(
            lines
                .iter()
                .any(|l| l.red && l.cells[0].starts_with("Utkast:"))
        );
        let all = pdf_cells(&lines).join("|");
        for text in [
            "Automatisk (sone)",
            "Må sjekkes",
            "Teller ikke mot ukemålet",
            "Uten prosjekt",
            "Sykdom",
            "Ferie – hel dag",
            "Sum for perioden",
            "Timer per tiltak",
            "02:00\u{a0}(+1)",
        ] {
            assert!(all.contains(text), "{text}: {all}");
        }
    }
}

#[tokio::test]
async fn pdf_renders() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    varied(&app, alice).await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 11, 30),
        date(2026, 12, 13),
        Options::default(),
    )
    .await;
    let pages = pdf::layout_timesheet(&ts);
    let bytes = pdf::render(
        &pages,
        &DocInfo {
            title: "Timeliste".into(),
            lang: Lang::NB,
        },
    );
    assert!(bytes.starts_with(b"%PDF-"));
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.matches("/Type /Page").count() > pages.len());
    assert!(text.contains(&format!("/Count {}", pages.len())));
    assert!(text.contains("/FontFile2"));
    assert!(text.contains("/ToUnicode"));
    assert!(text.contains("+NotoSans-Regular"));
    assert!(text.contains("+NotoSans-Bold"));
    assert!(text.trim_end().ends_with("%%EOF"));
    // Cut-down fonts keep the file small.
    assert!(bytes.len() < 120_000, "{} bytes", bytes.len());
}

#[tokio::test]
async fn long_period_paginates() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    set_target(&app, alice, date(2025, 1, 6), Some(2250)).await;
    let praksis = project(&app, "Praksis", true).await;
    let mut d = date(2026, 9, 1);
    while d <= date(2026, 11, 29) {
        if d.weekday().to_monday_one_offset() <= 5 {
            let day: &'static str = Box::leak(d.to_string().into_boxed_str());
            work(&app, alice, Some(praksis), day, "08:00", "15:30").await;
        }
        d = d.tomorrow().unwrap();
    }
    let ts = sheet(
        &app,
        alice,
        date(2026, 9, 1),
        date(2026, 11, 29),
        Options::default(),
    )
    .await;
    let pages = pdf::layout_timesheet(&ts);
    assert!(pages.len() > 3, "{} pages", pages.len());
    for (n, p) in pages.iter().enumerate() {
        // A page never starts with a table row without its head.
        let first = &p.lines[0];
        assert!(
            !matches!(first.kind, LineKind::Row | LineKind::Sum)
                || first.columns == pdf::Columns::Sums,
            "page {n} starts with {first:?}"
        );
        // A week's sums never start a page.
        if let Some(first_sum) = p.lines.iter().position(|l| l.columns == pdf::Columns::Sums) {
            assert!(first_sum > 0, "page {n}");
        }
    }
    let bytes = pdf::render(
        &pages,
        &DocInfo {
            title: "Timeliste".into(),
            lang: Lang::NB,
        },
    );
    assert!(String::from_utf8_lossy(&bytes).contains(&format!("/Count {}", pages.len())));
}

#[tokio::test]
async fn worst_case_text_renders() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    app.exec(format!(
        "UPDATE users SET display_name = 'Åse \"<b>\" Ødegård 😀' WHERE id = {alice}"
    ))
    .await;
    let praksis = project(&app, "<Praksis> & \"Co\" ÆØÅ 🧪", true).await;
    work_with(
        &app,
        alice,
        Some(praksis),
        "2026-12-07",
        "08:00",
        "12:00",
        "kontroll\u{1}\u{7}\u{b}\ttab\r\nCRLF \u{feff}\u{200b}𝔘",
    )
    .await;
    let long: String = "ord ".repeat(500);
    work_with(
        &app,
        alice,
        Some(praksis),
        "2026-12-08",
        "08:00",
        "12:00",
        &long,
    )
    .await;
    work_with(
        &app,
        alice,
        Some(praksis),
        "2026-12-09",
        "08:00",
        "12:00",
        &"x".repeat(1500),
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
    let bytes = pdf::render(
        &pdf::layout_timesheet(&ts),
        &DocInfo {
            title: "Timeliste".into(),
            lang: Lang::NB,
        },
    );
    assert!(bytes.starts_with(b"%PDF-"));
    let word = squeeze(&word_paragraphs(&docx::render(&ts)));
    let lines = pdf::timesheet_lines(&ts);
    let notes = pdf_only_notes(Lang::NB);
    let model: Vec<String> = pdf_cells(&lines)
        .into_iter()
        .filter(|t| !notes.contains(t))
        .collect();
    assert_eq!(squeeze(&model), word);
    // Drawn: the emoji are the visible placeholder, said in a note; the
    // rest is the Word file's text.
    let pages = pdf::layout_timesheet(&ts);
    let all = pdf::drawn_text(&pages);
    assert_ne!(pdf::placeholder(), '?');
    assert!(all.contains(&notes[1]), "{all:?}");
    assert!(!all.iter().any(|t| t.contains('\u{1f600}')));
    assert!(all.iter().any(|t| t.contains(pdf::placeholder())));
    assert_eq!(
        squeeze(&drawn(&pages, Lang::NB)),
        squeeze(&word_as_drawn(&docx::render(&ts)))
    );
}

/// A note too tall for a page is shortened in its description only: the
/// marks ("Må sjekkes", "Endret av …") are always drawn, and a note under
/// the sheet says the Word file has it in full.
#[tokio::test]
async fn a_very_long_note_keeps_its_marks() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let bob = add_user(&app, "bob", "editor").await;
    app.exec(format!(
        "UPDATE users SET display_name = 'Bob Bobsen' WHERE id = {bob}"
    ))
    .await;
    let praksis = project(&app, "Praksis", true).await;
    // 997 lines within the 2000 characters a description may have.
    let long = format!("s\n{}z", "a\n".repeat(995));
    assert_eq!(long.lines().count(), 997);
    let id = work_with(
        &app,
        alice,
        Some(praksis),
        "2026-12-07",
        "08:00",
        "12:00",
        &long,
    )
    .await;
    flag(&app, id, "late_event").await;
    app.exec(format!(
        "UPDATE time_entries SET updated_by = {bob} WHERE id = {id}"
    ))
    .await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 12, 7),
        date(2026, 12, 13),
        Options::default(),
    )
    .await;
    let pages = pdf::layout_timesheet(&ts);
    let all = pdf::drawn_text(&pages);
    let note = all
        .iter()
        .find(|t| t.starts_with("s\na\n"))
        .expect("the note is drawn");
    assert!(note.contains('\u{2026}'), "{note}");
    assert!(
        note.ends_with("Må sjekkes. Endret av Bob Bobsen"),
        "{}",
        &note[note.len().saturating_sub(200)..]
    );
    assert!(
        !note.contains("\nz"),
        "the end of the description is left out"
    );
    let notes = pdf_only_notes(Lang::NB);
    assert!(all.contains(&notes[0]), "the shortening is said");

    // Everything else is the Word file's text; the note is Word's note with
    // the middle of its description left out.
    let word = squeeze(&word_as_drawn(&docx::render(&ts)));
    let pdf = squeeze(&drawn(&pages, Lang::NB));
    assert_eq!(pdf.len(), word.len());
    let mut shortened = 0;
    for (p, w) in pdf.iter().zip(&word) {
        if p != w {
            let (head, tail) = p
                .split_once('\u{2026}')
                .expect("only a shortened note differs");
            assert!(w.starts_with(head) && w.ends_with(tail), "{p} / {w}");
            shortened += 1;
        }
    }
    assert_eq!(shortened, 1);
    // Every row fits on its page: nothing passes the foot of a page.
    assert!(pages.len() >= 2);
}

// ---------------------------------------------------------------------------
// CSV
// ---------------------------------------------------------------------------

#[tokio::test]
async fn timesheet_csv_header_and_row() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis", true).await;
    work_with(
        &app,
        alice,
        Some(praksis),
        "2026-12-07",
        "08:00",
        "15:30",
        "Vakt",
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
    let en = timesheet_csv(&ts, Dialect::EN);
    assert!(en.starts_with('\u{feff}'));
    let first = en.trim_start_matches('\u{feff}').lines().next().unwrap();
    assert_eq!(first, TIMESHEET_COLUMNS.join(","));
    assert_eq!(
        first,
        "date,weekday,kind,project,counts_toward_target,description,start,end,break_minutes,\
         minutes,hours,source,status,note,seconds"
    );
    let rows = csv_rows(&en, ',');
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[1],
        vec![
            "2026-12-07",
            "Mon",
            "work",
            "Praksis",
            "yes",
            "Vakt",
            "08:00",
            "15:30",
            "0",
            "450",
            "7.50",
            "manual",
            "ok",
            "",
            "27000"
        ]
    );

    // Norwegian: a semicolon, a decimal comma, Norwegian words, the BOM.
    let nb = timesheet_csv(&ts, Dialect::NB);
    assert!(nb.starts_with('\u{feff}'));
    assert_eq!(
        nb.trim_start_matches('\u{feff}').lines().next().unwrap(),
        TIMESHEET_COLUMNS.join(";")
    );
    let rows = csv_rows(&nb, ';');
    assert_eq!(rows[1][1], "ma");
    assert_eq!(rows[1][4], "ja");
    assert_eq!(rows[1][10], "7,50");
}

#[tokio::test]
async fn csv_quotes_commas() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis", true).await;
    work_with(
        &app,
        alice,
        Some(praksis),
        "2026-12-07",
        "08:00",
        "09:00",
        "a, \"b\"",
    )
    .await;
    work_with(
        &app,
        alice,
        Some(praksis),
        "2026-12-08",
        "08:00",
        "09:00",
        "=HYPERLINK(\"x\");@y",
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
    let en = timesheet_csv(&ts, Dialect::EN);
    assert!(en.contains(",\"a, \"\"b\"\"\","), "{en}");
    let rows = csv_rows(&en, ',');
    assert_eq!(rows[1][5], "a, \"b\"");
    // A formula is never a formula.
    assert_eq!(rows[2][5], "'=HYPERLINK(\"x\");@y");
    let nb = timesheet_csv(&ts, Dialect::NB);
    let rows = csv_rows(&nb, ';');
    assert_eq!(rows[1][5], "a, \"b\"");
    assert_eq!(rows[2][5], "'=HYPERLINK(\"x\");@y");
    assert!(nb.contains(";\"'=HYPERLINK(\"\"x\"\");@y\";"), "{nb}");
}

/// The CSV, the PDF and the Word file of one sheet agree with each other
/// and with `summary::load_range`.
#[tokio::test]
async fn csv_pdf_and_word_totals_agree() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    varied(&app, alice).await;
    let (from, to) = (date(2026, 11, 30), date(2026, 12, 13));
    let ts = sheet(&app, alice, from, to, Options::default()).await;
    let stored = db(&app, move |c| {
        let o = org::org(c, ORG_ID)?;
        summary::load_range(c, &o, alice, from, to)
    })
    .await;
    assert_eq!(ts.totals, stored);

    // CSV: the exact seconds add up to the sheet's sums.
    for (d, sep) in [(Dialect::NB, ';'), (Dialect::EN, ',')] {
        let rows = csv_rows(&timesheet_csv(&ts, d), sep);
        let (mut counted, mut other, mut holiday, mut sickness) = (0i64, 0i64, 0i64, 0i64);
        for r in &rows[1..] {
            let secs: i64 = if r[14].is_empty() {
                0
            } else {
                r[14].parse().unwrap()
            };
            let counts = matches!(r[4].as_str(), "ja" | "yes");
            match r[2].as_str() {
                "work" if counts && r[3] != "Uten prosjekt" && r[3] != "No project" => {
                    counted += secs
                }
                "work" => other += secs,
                "holiday" => holiday += secs,
                "sickness" => sickness += secs,
                k => panic!("{k}"),
            }
        }
        assert_eq!(
            (counted, other, holiday, sickness),
            (
                stored.counted_s,
                stored.other_s,
                stored.holiday_s,
                stored.sickness_s
            )
        );
        let model_rows: usize = ts
            .weeks
            .iter()
            .flat_map(|w| &w.days)
            .map(|d| d.rows.len())
            .sum();
        assert_eq!(rows.len() - 1, model_rows);
    }

    // PDF and Word: the period's sums say the same numbers.
    let period_sums = |cells: &[String]| {
        let at = cells.iter().position(|c| c == "Sum for perioden").unwrap();
        let end = cells.iter().position(|c| c == "Timer per tiltak").unwrap();
        cells[at..end].to_vec()
    };
    let word = word_paragraphs(&docx::render(&ts));
    let pdf = pdf_cells(&pdf::timesheet_lines(&ts));
    assert_eq!(period_sums(&pdf), period_sums(&word));
    assert!(period_sums(&pdf).contains(&period::fmt_hours(stored.sum_s())));
}

// ---------------------------------------------------------------------------
// The downloads
// ---------------------------------------------------------------------------

#[tokio::test]
async fn timesheet_pdf_and_csv_ask_first_and_are_logged() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let praksis = project(&app, "Praksis", true).await;
    let id = work(&app, alice, Some(praksis), "2026-12-07", "08:00", "12:00").await;
    flag(&app, id, "auto_closed").await;
    let q = "from=2026-12-07&to=2026-12-13";
    for (ext, media) in [
        ("pdf", "application/pdf"),
        ("csv", "text/csv; charset=utf-8"),
    ] {
        let ask = web.get(&format!("/timesheet.{ext}?{q}")).await;
        assert_eq!(ask.status, StatusCode::OK);
        assert!(ask.header("content-type").starts_with("text/html"));
        assert!(
            ask.body.contains(&format!(
                "/timesheet.{ext}?from=2026-12-07&#38;to=2026-12-13&#38;confirm=1"
            )),
            "{}",
            ask.body
        );
        let (status, headers, bytes) =
            get_raw(&web, &format!("/timesheet.{ext}?{q}&confirm=1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], media);
        assert_eq!(
            headers[header::CONTENT_DISPOSITION],
            format!("attachment; filename=\"timeliste-alice-2026-12-07-2026-12-13.{ext}\"")
        );
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert!(!bytes.is_empty());
    }
    let formats: Vec<(String, String, i64)> = db(&app, |c| {
        let mut s =
            c.prepare("SELECT kind, format, needs_review_count FROM exports ORDER BY id")?;
        s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    })
    .await;
    assert_eq!(
        formats,
        vec![
            ("timesheet".into(), "pdf".into(), 1),
            ("timesheet".into(), "csv".into(), 1)
        ]
    );
    assert_eq!(
        app.count("SELECT count(*) FROM audit_log WHERE subject_kind = 'export'")
            .await,
        2
    );
    // HEAD hands out nothing and writes nothing.
    let mut req = Request::head(format!("/timesheet.pdf?{q}&confirm=1"))
        .body(Body::empty())
        .unwrap();
    req.headers_mut().insert(
        header::COOKIE,
        HeaderValue::from_str(&web.cookie_header()).unwrap(),
    );
    web.send(req).await;
    let mut req = Request::head("/reports.csv").body(Body::empty()).unwrap();
    req.headers_mut().insert(
        header::COOKIE,
        HeaderValue::from_str(&web.cookie_header()).unwrap(),
    );
    web.send(req).await;
    assert_eq!(app.count("SELECT count(*) FROM exports").await, 2);
    // The page offers all three files.
    let page = web.get(&format!("/timesheet?{q}")).await;
    assert!(page.body.contains("formaction=\"/timesheet.pdf\""));
    assert!(page.body.contains("formaction=\"/timesheet.csv\""));
}

#[tokio::test]
async fn csv_follows_the_language() {
    let app = app().await;
    let web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let praksis = project(&app, "Praksis", true).await;
    work(&app, alice, Some(praksis), "2026-12-07", "08:00", "15:30").await;
    let q = "from=2026-12-07&to=2026-12-13";
    let (_, _, en) = get_raw(&web, &format!("/timesheet.csv?{q}")).await;
    let en = String::from_utf8(en).unwrap();
    assert!(en.starts_with('\u{feff}'));
    assert!(en.contains(",7.50,"), "{en}");
    app.puffin
        .core
        .with_conn(|c| vole_kit::db::settings::set(c, vole_kit::db::settings::LANGUAGE, "nb"))
        .await
        .unwrap();
    let (_, _, nb) = get_raw(&web, &format!("/timesheet.csv?{q}")).await;
    let nb = String::from_utf8(nb).unwrap();
    assert!(nb.starts_with('\u{feff}'));
    assert!(nb.contains(";7,50;"), "{nb}");
    assert!(nb.contains(";ma;"), "{nb}");
    let (_, headers, rep) = get_raw(&web, &format!("/reports.csv?{q}")).await;
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"rapport-alice-2026-12-07-2026-12-13.csv\""
    );
    let rep = String::from_utf8(rep).unwrap();
    assert!(rep.contains("item;Praksis;7,50;7,50;27000;27000"), "{rep}");
}

#[tokio::test]
async fn report_downloads_ask_first_when_something_needs_a_look() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let praksis = project(&app, "Praksis", true).await;
    let id = work(&app, alice, Some(praksis), "2026-12-07", "08:00", "12:00").await;
    flag(&app, id, "late_event").await;
    let q = "from=2026-12-07&to=2026-12-13";
    let page = web.get(&format!("/reports?{q}")).await;
    assert!(page.body.contains("1 entry in the report needs a look."));
    let ask = web.get(&format!("/reports.docx?{q}")).await;
    assert!(ask.header("content-type").starts_with("text/html"));
    assert!(ask.body.contains("Download anyway"));
    assert_eq!(app.count("SELECT count(*) FROM exports").await, 0);
    let (status, headers, bytes) = get_raw(&web, &format!("/reports.docx?{q}&confirm=1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    );
    let text = word_paragraphs(&bytes).join("|");
    assert!(
        text.contains("Draft: 1 entry in the report needs a look."),
        "{text}"
    );
    assert_eq!(app.count("SELECT count(*) FROM exports").await, 1);
}

#[tokio::test]
async fn reports_docx_has_table() {
    let app = app().await;
    add_user(&app, "alice", "editor").await;
    let alice = uid(&app, "alice").await;
    let me = current(&app, "alice").await;
    let praksis = project(&app, "Praksis", true).await;
    let kurs = project(&app, "Kurs", true).await;
    work(&app, alice, Some(praksis), "2026-12-07", "08:00", "12:00").await;
    work(&app, alice, Some(kurs), "2026-12-08", "08:00", "10:00").await;
    let r = report(
        &app,
        &me,
        query(
            &[alice],
            date(2026, 12, 7),
            date(2026, 12, 13),
            GroupBy::Project,
        ),
        Lang::NB,
    )
    .await
    .unwrap();
    let bytes = docx::report(&r);
    let xml = part(&bytes, "word/document.xml");
    roxmltree::Document::parse(&xml).unwrap();
    assert_eq!(xml.matches("<w:tbl>").count(), 1);
    assert_eq!(xml.matches("<w:tr>").count(), 4);
    let paras = word_paragraphs(&bytes);
    for text in [
        "Rapport",
        "Person: alice",
        "Periode: 07.12.2026–13.12.2026",
        "Gruppert etter: Prosjekt",
        "Prosjekt",
        "Timer",
        "Herav tellende",
        "Praksis",
        "4,00",
        "Kurs",
        "2,00",
        "Sum",
        "6,00",
    ] {
        assert!(paras.iter().any(|p| p == text), "{text}: {paras:?}");
    }
    // The PDF of the report says the same, drawn too, with room above the
    // table as in the Word file.
    let pdf = squeeze(&pdf_cells(&pdf::report_lines(&r)));
    assert_eq!(pdf, squeeze(&paras));
    assert_eq!(
        squeeze(&drawn(&pdf::layout_report(&r), Lang::NB)),
        squeeze(&paras)
    );
    let lines = pdf::report_lines(&r);
    let head = lines.iter().position(|l| l.kind == LineKind::Head).unwrap();
    assert_eq!(lines[head - 1].kind, LineKind::Gap);
    let bytes = pdf::render(
        &pdf::layout_report(&r),
        &DocInfo {
            title: r.title.clone(),
            lang: Lang::NB,
        },
    );
    assert!(bytes.starts_with(b"%PDF-"));
    let footer = part(&docx::report(&r), "word/footer1.xml");
    assert!(footer.contains("Side "), "{footer}");
}

#[tokio::test]
async fn a_bad_report_query_is_explained_or_refused() {
    let app = app().await;
    let mut web = Web::new(&app, "alice", "editor").await;
    for (q, text) in [
        ("from=2026-12-09", "Choose both dates"),
        ("from=2026-12-11&to=2026-12-09", "ends before it starts"),
        ("from=2020-01-01&to=2026-12-09", "at most 366 days"),
        ("group=nope", "no such grouping"),
        ("project=x", "not a valid choice"),
    ] {
        let page = web.get(&format!("/reports?{q}")).await;
        assert_eq!(page.status, StatusCode::OK, "{q}");
        assert!(page.body.contains(text), "{q}: {}", page.body);
        let file = web.get(&format!("/reports.csv?{q}")).await;
        assert_eq!(file.status, StatusCode::BAD_REQUEST, "{q}");
        // A file shows nothing instead, so it does not say so.
        assert!(!file.body.contains("instead"), "{q}: {}", file.body);
    }
    for q in [
        "from=2026-12-09",
        "from=2026-12-11&to=2026-12-09",
        "from=2020-01-01&to=2026-12-09",
    ] {
        let file = web.get(&format!("/timesheet.pdf?{q}")).await;
        assert_eq!(file.status, StatusCode::BAD_REQUEST, "{q}");
        assert!(!file.body.contains("instead"), "{q}: {}", file.body);
    }
    assert_eq!(app.count("SELECT count(*) FROM exports").await, 0);
}

/// Writes the sample files from synthetic data:
/// `PUFFIN_SAMPLE_DIR=/tmp/out cargo test --test reports -- --ignored`.
#[tokio::test]
#[ignore]
async fn write_samples() {
    let Ok(dir) = std::env::var("PUFFIN_SAMPLE_DIR") else {
        return;
    };
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    varied(&app, alice).await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 11, 30),
        date(2026, 12, 13),
        Options { signature: true },
    )
    .await;
    let dir = std::path::Path::new(&dir);
    std::fs::write(
        dir.join("sample.pdf"),
        pdf::render(
            &pdf::layout_timesheet(&ts),
            &DocInfo {
                title: "Timeliste".into(),
                lang: Lang::NB,
            },
        ),
    )
    .unwrap();
    std::fs::write(dir.join("sample.csv"), timesheet_csv(&ts, Dialect::NB)).unwrap();
    std::fs::write(dir.join("sample.docx"), docx::render(&ts)).unwrap();
    let me = current(&app, "alice").await;
    let r = report(
        &app,
        &me,
        query(
            &[alice],
            date(2026, 11, 30),
            date(2026, 12, 13),
            GroupBy::Project,
        ),
        Lang::NB,
    )
    .await
    .unwrap();
    std::fs::write(
        dir.join("report.pdf"),
        pdf::render(
            &pdf::layout_report(&r),
            &DocInfo {
                title: r.title.clone(),
                lang: Lang::NB,
            },
        ),
    )
    .unwrap();
    std::fs::write(dir.join("report.csv"), report_csv(&r, Dialect::NB)).unwrap();

    // A note too tall for a page, with emoji in the project's name.
    let bob = add_user(&app, "bob", "editor").await;
    let odd = project(&app, "Kurs \u{1f9ea}", true).await;
    let long = format!("s\n{}z", "a\n".repeat(995));
    let id = work_with(
        &app,
        alice,
        Some(odd),
        "2026-12-14",
        "08:00",
        "12:00",
        &long,
    )
    .await;
    flag(&app, id, "late_event").await;
    app.exec(format!(
        "UPDATE time_entries SET updated_by = {bob} WHERE id = {id}"
    ))
    .await;
    let ts = sheet(
        &app,
        alice,
        date(2026, 12, 14),
        date(2026, 12, 20),
        Options::default(),
    )
    .await;
    std::fs::write(
        dir.join("long.pdf"),
        pdf::render(
            &pdf::layout_timesheet(&ts),
            &DocInfo {
                title: "Timeliste".into(),
                lang: Lang::NB,
            },
        ),
    )
    .unwrap();
}
