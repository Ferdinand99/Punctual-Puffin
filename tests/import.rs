//! Import from solidtime: reading the export, the mapping, the import and
//! its rules, and the pages.
//!
//! Every export here is built by the test, in the layout solidtime's
//! `ExportService` writes (export format 1.0): made-up people (alice, bob),
//! made-up ids, no real data.

mod common;

use std::io::Write as _;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, HOST, Web, add_org, add_user, put_in_org};
use jiff::{Timestamp, civil};
use punctual_puffin::audit::Actor;
use punctual_puffin::clock::ManualClock;
use punctual_puffin::db::{MIGRATIONS, ReviewReason, Source, Status};
use punctual_puffin::entries::{self, EntryInput};
use punctual_puffin::import::{self, Bundle, ImportError, ImportReport, Mapping, solidtime};
use punctual_puffin::org::{self, DEFAULT_ORG_ID as ORG_ID};
use punctual_puffin::summary;
use rusqlite::{Connection, params};
use vole_kit::db::migrate::{self, MigrationError, MigrationSet, apply_migrations_with};

// ---------------------------------------------------------------------------
// The export the tests build
// ---------------------------------------------------------------------------

const ORG: &str = "0a000000-0000-4000-8000-000000000001";

/// A made-up UUID: `kind` tells the tables apart, `n` the rows.
fn uid(kind: u32, n: u32) -> String {
    format!("{kind:08x}-0000-4000-8000-{n:012x}")
}

fn member(n: u32) -> String {
    uid(0xb, n)
}
fn user(n: u32) -> String {
    uid(0xc, n)
}
fn client(n: u32) -> String {
    uid(0xd, n)
}
fn project(n: u32) -> String {
    uid(0xe, n)
}
fn task(n: u32) -> String {
    uid(0xf, n)
}
fn tag(n: u32) -> String {
    uid(0x10, n)
}
fn entry(n: u32) -> String {
    uid(0x11, n)
}

/// One CSV file of the export.
#[derive(Clone)]
struct Table {
    name: &'static str,
    header: Vec<String>,
    rows: Vec<Vec<String>>,
}

fn field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

impl Table {
    fn new(name: &'static str, header: &[&str]) -> Table {
        Table {
            name,
            header: header.iter().map(|h| h.to_string()).collect(),
            rows: Vec::new(),
        }
    }

    fn row(&mut self, values: &[&str]) {
        assert_eq!(values.len(), self.header.len(), "{}", self.name);
        self.rows
            .push(values.iter().map(|v| v.to_string()).collect());
    }

    fn col(&self, name: &str) -> usize {
        self.header
            .iter()
            .position(|h| h == name)
            .unwrap_or_else(|| panic!("{} has no {name}", self.name))
    }

    fn set(&mut self, row: usize, col: &str, value: &str) {
        let i = self.col(col);
        self.rows[row][i] = value.to_string();
    }

    fn drop_column(&mut self, col: &str) {
        let i = self.col(col);
        self.header.remove(i);
        for r in &mut self.rows {
            r.remove(i);
        }
    }

    /// The same table with the columns in the opposite order and one more
    /// column solidtime might add some day.
    fn shuffled(&self) -> Table {
        let mut t = self.clone();
        t.header.reverse();
        t.header.insert(1, "added_later".into());
        for r in &mut t.rows {
            r.reverse();
            r.insert(1, "x, \"y\"".into());
        }
        t
    }

    /// The file, as solidtime writes it: LF line ends, quotes only where
    /// needed.
    fn csv(&self) -> String {
        let mut out = String::new();
        for r in std::iter::once(&self.header).chain(&self.rows) {
            let line: Vec<String> = r.iter().map(|v| field(v)).collect();
            out.push_str(&line.join(","));
            out.push('\n');
        }
        out
    }
}

/// An export: its tables and `meta.json`.
#[derive(Clone)]
struct Export {
    tables: Vec<Table>,
    meta: String,
}

const ENTRY_COLS: &[&str] = &[
    "id",
    "description",
    "start",
    "end",
    "billable_rate",
    "billable",
    "type",
    "member_id",
    "user_id",
    "organization_id",
    "client_id",
    "project_id",
    "task_id",
    "tags",
    "is_imported",
    "still_active_email_sent_at",
    "created_at",
    "updated_at",
];

impl Export {
    /// Two members (alice and bob), two clients (one archived), three
    /// projects (one archived), a task, two tags and ten entries of alice's
    /// from Monday 2 November 2026, one a day, 07:00–14:30 UTC, on the
    /// projects in turn. The first has the task, both tags and a billable
    /// rate; the second a description over two lines.
    fn standard() -> Export {
        let stamp = "2026-10-01T08:00:00Z";
        let mut orgs = Table::new(
            "organizations.csv",
            &[
                "id",
                "name",
                "billable_rate",
                "currency",
                "created_at",
                "updated_at",
            ],
        );
        orgs.row(&[ORG, "Testorganisasjon", "", "NOK", stamp, stamp]);
        let mut members = Table::new(
            "members.csv",
            &[
                "id",
                "user_id",
                "name",
                "email",
                "organization_id",
                "billable_rate",
                "role",
                "created_at",
                "updated_at",
            ],
        );
        members.row(&[
            &member(1),
            &user(1),
            "Alice",
            "alice@example.com",
            ORG,
            "",
            "admin",
            stamp,
            stamp,
        ]);
        members.row(&[
            &member(2),
            &user(2),
            "Bob",
            "bob@example.com",
            ORG,
            "",
            "employee",
            stamp,
            stamp,
        ]);
        let mut clients = Table::new(
            "clients.csv",
            &[
                "id",
                "name",
                "organization_id",
                "archived_at",
                "created_at",
                "updated_at",
            ],
        );
        clients.row(&[&client(1), "Kunde A", ORG, "", stamp, stamp]);
        clients.row(&[&client(2), "Kunde B", ORG, stamp, stamp, stamp]);
        let mut projects = Table::new(
            "projects.csv",
            &[
                "id",
                "name",
                "color",
                "billable_rate",
                "is_public",
                "client_id",
                "organization_id",
                "is_billable",
                "archived_at",
                "created_at",
                "updated_at",
            ],
        );
        projects.row(&[
            &project(1),
            "Praksis",
            "#4caf50",
            "1500",
            "false",
            &client(1),
            ORG,
            "true",
            "",
            stamp,
            stamp,
        ]);
        projects.row(&[
            &project(2),
            "Kurs",
            "#2196f3",
            "",
            "false",
            "",
            ORG,
            "false",
            "",
            stamp,
            stamp,
        ]);
        projects.row(&[
            &project(3),
            "Annet",
            "#9e9e9e",
            "",
            "false",
            &client(2),
            ORG,
            "false",
            stamp,
            stamp,
            stamp,
        ]);
        let mut project_members = Table::new(
            "project_members.csv",
            &[
                "id",
                "billable_rate",
                "project_id",
                "user_id",
                "member_id",
                "created_at",
                "updated_at",
            ],
        );
        project_members.row(&[
            &uid(0x12, 1),
            "",
            &project(1),
            &user(1),
            &member(1),
            stamp,
            stamp,
        ]);
        let mut tasks = Table::new(
            "tasks.csv",
            &[
                "id",
                "name",
                "project_id",
                "organization_id",
                "done_at",
                "created_at",
                "updated_at",
            ],
        );
        tasks.row(&[&task(1), "Forberedelse", &project(1), ORG, "", stamp, stamp]);
        let mut tags = Table::new(
            "tags.csv",
            &["id", "name", "organization_id", "created_at", "updated_at"],
        );
        tags.row(&[&tag(1), "Møte", ORG, stamp, stamp]);
        tags.row(&[&tag(2), "Reise", ORG, stamp, stamp]);
        let invitations = Table::new(
            "organization_invitations.csv",
            &[
                "id",
                "email",
                "organization_id",
                "role",
                "created_at",
                "updated_at",
            ],
        );
        let mut entries = Table::new("time_entries.csv", ENTRY_COLS);
        let start = civil::date(2026, 11, 2);
        for i in 0..10u32 {
            let day = start
                .checked_add(jiff::Span::new().days(i64::from(i)))
                .unwrap();
            let (from, to) = (format!("{day}T07:00:00Z"), format!("{day}T14:30:00Z"));
            let project_id = project(i % 3 + 1);
            let first = i == 0;
            let task_id = if first { task(1) } else { String::new() };
            let description = match i {
                0 => "Møte, \"planlegging\"".to_string(),
                1 => "linje 1\nlinje 2".to_string(),
                _ => format!("Dag {i}"),
            };
            let tags_json = if first {
                format!("[\"{}\",\"{}\"]", tag(1), tag(2))
            } else {
                "[]".to_string()
            };
            entries.row(&[
                &entry(i + 1),
                &description,
                &from,
                &to,
                if first { "1500" } else { "" },
                if first { "true" } else { "false" },
                "work",
                &member(1),
                &user(1),
                ORG,
                "",
                &project_id,
                &task_id,
                &tags_json,
                "false",
                "",
                stamp,
                stamp,
            ]);
        }
        Export {
            tables: vec![
                orgs,
                invitations,
                entries,
                clients,
                projects,
                project_members,
                members,
                tasks,
                tags,
            ],
            meta: format!(
                "{{\"id\":\"{}\",\"version\":\"1.0\",\"organizations\":[\"{ORG}\"],\"exported_at\":\"2026-12-01T10:00:00Z\"}}",
                uid(0x13, 1)
            ),
        }
    }

    fn table(&mut self, name: &str) -> &mut Table {
        self.tables
            .iter_mut()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("no {name}"))
    }

    fn entries(&mut self) -> &mut Table {
        self.table("time_entries.csv")
    }

    /// Adds an entry of `member` from `from` to `to` (empty: running) of
    /// `kind` (`work` or `break`) on the first project.
    fn add_entry(&mut self, n: u32, member_id: &str, from: &str, to: &str, kind: &str) {
        let e = entry(n);
        let p = project(1);
        self.entries().row(&[
            &e, "", from, to, "", "false", kind, member_id, "", ORG, "", &p, "", "[]", "false", "",
            "", "",
        ]);
    }

    fn zip(&self) -> Vec<u8> {
        let mut files: Vec<(String, Vec<u8>)> = self
            .tables
            .iter()
            .map(|t| (t.name.to_string(), t.csv().into_bytes()))
            .collect();
        files.push(("meta.json".into(), self.meta.clone().into_bytes()));
        zip_of(&files)
    }
}

fn zip_of(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in files {
        w.start_file(name.as_str(), options).unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

// ---------------------------------------------------------------------------
// The app
// ---------------------------------------------------------------------------

fn utc(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Saturday 12 December 2026, noon UTC.
fn now() -> Timestamp {
    utc("2026-12-12T12:00:00Z")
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

/// An administrator and alice (whose user name is her solidtime email);
/// their ids.
async fn people(app: &App) -> (i64, i64) {
    let admin = add_user(app, "admin", "admin").await;
    let alice = add_user(app, "alice@example.com", "editor").await;
    (admin, alice)
}

async fn mapping(app: &App, bundle: &Bundle) -> Mapping {
    let b = bundle.clone();
    db(app, move |c| import::default_mapping(c, ORG_ID, &b)).await
}

async fn run_import(app: &App, admin: i64, bundle: &Bundle, mapping: &Mapping) -> ImportReport {
    let (b, m) = (bundle.clone(), mapping.clone());
    db(app, move |c| {
        Ok(import::apply(c, now(), Actor::User(admin), ORG_ID, &b, &m))
    })
    .await
    .map(|(_, report)| report)
    .unwrap()
}

/// Reads `export`, maps it by email and imports it as `admin`.
async fn import_export(app: &App, admin: i64, export: &Export) -> ImportReport {
    let bundle = solidtime::parse(&export.zip()).unwrap();
    let m = mapping(app, &bundle).await;
    run_import(app, admin, &bundle, &m).await
}

async fn entry_id(app: &App, external: String) -> i64 {
    db(app, move |c| {
        c.query_row(
            "SELECT id FROM time_entries WHERE external_source = 'solidtime' AND external_id = ?1",
            params![external],
            |r| r.get(0),
        )
    })
    .await
}

// ---------------------------------------------------------------------------
// Reading the export
// ---------------------------------------------------------------------------

#[test]
fn parses_columns_by_name() {
    let export = Export::standard();
    let mut shuffled = export.clone();
    for t in &mut shuffled.tables {
        *t = t.shuffled();
    }
    let mut a = solidtime::parse(&export.zip()).unwrap();
    let mut b = solidtime::parse(&shuffled.zip()).unwrap();
    assert_ne!(a.file_sha256, b.file_sha256);
    a.file_sha256.clear();
    b.file_sha256.clear();
    assert_eq!(a, b);

    // What was read.
    assert_eq!(a.version, "1.0");
    assert!(a.version_known());
    assert_eq!(a.organizations.len(), 1);
    assert_eq!(a.members.len(), 2);
    assert_eq!(a.members[0].email, "alice@example.com");
    assert_eq!(a.clients.len(), 2);
    assert!(!a.clients[0].archived && a.clients[1].archived);
    assert_eq!(a.projects[0].billable_rate, Some(1500));
    assert!(a.projects[0].is_billable);
    assert!(a.projects[2].archived);
    assert_eq!(a.tasks[0].project_id, Some(project(1)));
    assert_eq!(a.entries.len(), 10);
    let first = &a.entries[0];
    assert_eq!(first.description, "Møte, \"planlegging\"");
    assert_eq!(first.start, utc("2026-11-02T07:00:00Z"));
    assert_eq!(first.end, Some(utc("2026-11-02T14:30:00Z")));
    assert_eq!(first.tags, vec![tag(1), tag(2)]);
    assert_eq!(first.member_id, Some(member(1)));
    assert!(first.billable && !first.is_break);
    assert_eq!(a.entries[1].description, "linje 1\nlinje 2");
}

#[test]
fn missing_required_column_is_error() {
    let mut export = Export::standard();
    export.entries().drop_column("start");
    assert!(matches!(
        solidtime::parse(&export.zip()),
        Err(ImportError::MissingColumn("time_entries.csv", "start"))
    ));

    let mut export = Export::standard();
    export.table("tags.csv").drop_column("id");
    assert!(matches!(
        solidtime::parse(&export.zip()),
        Err(ImportError::MissingColumn("tags.csv", "id"))
    ));

    // Without member_id the member comes from user_id through members.csv.
    let mut export = Export::standard();
    export.entries().drop_column("member_id");
    let bundle = solidtime::parse(&export.zip()).unwrap();
    assert_eq!(bundle.entries[0].member_id, Some(member(1)));
    // Without either, an entry has no person.
    export.entries().drop_column("user_id");
    assert!(matches!(
        solidtime::parse(&export.zip()),
        Err(ImportError::MissingColumn("time_entries.csv", "member_id"))
    ));
}

#[test]
fn bad_values_name_the_file_line_and_column() {
    let mut export = Export::standard();
    export.entries().set(2, "start", "tomorrow");
    match solidtime::parse(&export.zip()) {
        // The header is line 1, the third entry line 5 (the second entry's
        // description takes two lines).
        Err(ImportError::BadValue { file, line, column }) => {
            assert_eq!(
                (file, line, column.as_str()),
                ("time_entries.csv", 5, "start")
            );
        }
        other => panic!("{other:?}"),
    }
    let mut export = Export::standard();
    export.table("projects.csv").set(0, "billable_rate", "-5");
    assert!(matches!(
        solidtime::parse(&export.zip()),
        Err(ImportError::BadValue {
            file: "projects.csv",
            ..
        })
    ));
    let mut export = Export::standard();
    export.entries().set(0, "tags", "not json");
    assert!(matches!(
        solidtime::parse(&export.zip()),
        Err(ImportError::BadValue {
            file: "time_entries.csv",
            ..
        })
    ));
}

#[test]
fn missing_files_and_unknown_versions() {
    let mut export = Export::standard();
    export.tables.retain(|t| t.name != "members.csv");
    assert!(matches!(
        solidtime::parse(&export.zip()),
        Err(ImportError::MissingFile("members.csv"))
    ));
    // Optional files may be missing; an unknown version is read anyway.
    let mut export = Export::standard();
    export
        .tables
        .retain(|t| t.name != "tasks.csv" && t.name != "clients.csv");
    export.meta = "{\"version\":\"2.0\"}".into();
    let bundle = solidtime::parse(&export.zip()).unwrap();
    assert!(bundle.tasks.is_empty() && bundle.clients.is_empty());
    assert_eq!(bundle.version, "2.0");
    assert!(!bundle.version_known());
}

#[test]
fn archives_with_unsafe_names_or_too_much_are_refused() {
    let csv = Export::standard();
    let good: Vec<(String, Vec<u8>)> = csv
        .tables
        .iter()
        .map(|t| (t.name.to_string(), t.csv().into_bytes()))
        .collect();

    let mut evil = good.clone();
    evil.push(("../../etc/cron.d/x".into(), b"x".to_vec()));
    assert!(matches!(
        solidtime::parse(&zip_of(&evil)),
        Err(ImportError::UnsafeName(_))
    ));

    let mut many = good.clone();
    for i in 0..solidtime::MAX_FILES {
        many.push((format!("extra/{i}.txt"), Vec::new()));
    }
    assert!(matches!(
        solidtime::parse(&zip_of(&many)),
        Err(ImportError::TooManyFiles)
    ));

    // A file that unpacks to more than the limit (it packs to very little).
    let mut bomb = good.clone();
    bomb.retain(|(n, _)| n != "tags.csv");
    let mut big = b"id,name\n".to_vec();
    big.resize(solidtime::MAX_FILE_BYTES as usize + 1, b' ');
    bomb.push(("tags.csv".into(), big));
    assert!(matches!(
        solidtime::parse(&zip_of(&bomb)),
        Err(ImportError::TooBig)
    ));

    // The same file twice: at the top and in a folder.
    let mut twice = good.clone();
    twice.push(("export/tags.csv".into(), good[0].1.clone()));
    assert!(matches!(
        solidtime::parse(&zip_of(&twice)),
        Err(ImportError::DuplicateFile("tags.csv"))
    ));

    // In one folder only is fine (an export unpacked and packed again).
    let folder: Vec<(String, Vec<u8>)> = good
        .iter()
        .map(|(n, d)| (format!("export/{n}"), d.clone()))
        .collect();
    assert_eq!(
        solidtime::parse(&zip_of(&folder)).unwrap().entries.len(),
        10
    );
}

#[test]
fn files_of_millions_of_tiny_rows_or_very_wide_rows_are_refused_early() {
    use std::time::{Duration, Instant};
    let entries = format!("{}\n", ENTRY_COLS.join(",")).into_bytes();

    // 2,5 million one-byte rows: a 5 MB file that packs to a few KB.
    let mut members = b"id\n".to_vec();
    for _ in 0..2_500_000 {
        members.extend_from_slice(b"x\n");
    }
    let zip = zip_of(&[
        ("members.csv".into(), members),
        ("time_entries.csv".into(), entries.clone()),
    ]);
    assert!(zip.len() < 64 * 1024);
    let t = Instant::now();
    assert!(matches!(
        solidtime::parse(&zip),
        Err(ImportError::TooManyRows("members.csv"))
    ));
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());

    // One header of 5 million commas.
    let mut members = b"id".to_vec();
    members.resize(5_000_000, b',');
    members.push(b'\n');
    let zip = zip_of(&[
        ("members.csv".into(), members),
        ("time_entries.csv".into(), entries),
    ]);
    let t = Instant::now();
    assert!(matches!(
        solidtime::parse(&zip),
        Err(ImportError::TooManyColumns("members.csv"))
    ));
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
}

#[test]
fn an_entry_with_too_many_tags_is_refused() {
    let mut export = Export::standard();
    let many: Vec<String> = (0..=solidtime::MAX_TAGS as u32)
        .map(|i| format!("\"{}\"", tag(i)))
        .collect();
    export
        .entries()
        .set(2, "tags", &format!("[{}]", many.join(",")));
    assert!(matches!(
        solidtime::parse(&export.zip()),
        Err(ImportError::TooManyTags {
            file: "time_entries.csv",
            line: 5
        })
    ));
    // A huge list is refused before it is read.
    let mut export = Export::standard();
    let huge = format!("[{}]", vec!["\"\""; 1_000_000].join(","));
    export.entries().set(0, "tags", &huge);
    let t = std::time::Instant::now();
    assert!(matches!(
        solidtime::parse(&export.zip()),
        Err(ImportError::TooManyTags { line: 2, .. })
    ));
    assert!(t.elapsed() < std::time::Duration::from_secs(5));
    // 64 tags are fine.
    let mut export = Export::standard();
    let ok: Vec<String> = (0..solidtime::MAX_TAGS as u32)
        .map(|i| format!("\"{}\"", tag(i)))
        .collect();
    export
        .entries()
        .set(2, "tags", &format!("[{}]", ok.join(",")));
    assert_eq!(
        solidtime::parse(&export.zip()).unwrap().entries[2]
            .tags
            .len(),
        64
    );
}

// ---------------------------------------------------------------------------
// The import
// ---------------------------------------------------------------------------

#[tokio::test]
async fn import_creates_everything() {
    let app = app().await;
    let (admin, alice) = people(&app).await;
    let bundle = solidtime::parse(&Export::standard().zip()).unwrap();
    let m = mapping(&app, &bundle).await;
    // alice by her email; bob is not a person here.
    assert_eq!(m.members.get(&member(1)), Some(&Some(alice)));
    assert_eq!(m.members.get(&member(2)), Some(&None));
    assert_eq!(m.organization, ORG);

    let report = run_import(&app, admin, &bundle, &m).await;
    assert_eq!(report.created.clients, 2);
    assert_eq!(report.created.projects, 3);
    assert_eq!(report.created.tasks, 1);
    assert_eq!(report.created.tags, 2);
    assert_eq!(report.created.entries, 10);
    assert_eq!(report.skipped(), 0);

    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE source = 'import'")
            .await,
        10
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM clients WHERE archived = 1")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM projects WHERE archived = 1 AND name = 'Annet'")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM projects WHERE counts_toward_target = 1")
            .await,
        3
    );
    // Colours by hue, the client kept.
    assert_eq!(
        app.count(
            "SELECT COUNT(*) FROM projects p JOIN clients c ON c.id = p.client_id
              WHERE p.name = 'Praksis' AND p.color = 'green' AND c.name = 'Kunde A'"
        )
        .await,
        1
    );
    // Times in UTC as solidtime has them, the description as it was.
    let first = entry_id(&app, entry(1)).await;
    let e = db(&app, move |c| entries::get(c, ORG_ID, first))
        .await
        .unwrap();
    assert_eq!(e.user_id, alice);
    assert_eq!(e.source, Source::Import);
    assert_eq!(e.status, Status::Ok);
    assert!(!e.locked);
    assert_eq!(e.start, utc("2026-11-02T07:00:00Z"));
    assert_eq!(e.end, Some(utc("2026-11-02T14:30:00Z")));
    assert_eq!(e.description, "Møte, \"planlegging\"");
    assert_eq!(db(&app, move |c| entries::tag_ids(c, first)).await.len(), 2);
    // The run is logged with the file's hash and the report; every entry
    // has its audit row with the administrator as the actor.
    let sha = bundle.file_sha256.clone();
    let logged: (String, String, i64) = db(&app, move |c| {
        c.query_row(
            "SELECT status, file_sha256, started_by FROM imports",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    })
    .await;
    assert_eq!(logged, ("done".to_string(), sha, admin));
    assert_eq!(
        app.count(
            "SELECT COUNT(*) FROM audit_log
              WHERE subject_kind = 'entry' AND action = 'import' AND actor_user_id IS NOT NULL"
        )
        .await,
        10
    );
}

#[tokio::test]
async fn billable_rate_and_task_kept() {
    let app = app().await;
    let (admin, _) = people(&app).await;
    import_export(&app, admin, &Export::standard()).await;
    let first = entry_id(&app, entry(1)).await;
    let (billable, rate, task): (bool, Option<i64>, Option<String>) = db(&app, move |c| {
        c.query_row(
            "SELECT e.billable, e.billable_rate_cents, t.name
               FROM time_entries e LEFT JOIN tasks t ON t.id = e.task_id WHERE e.id = ?1",
            params![first],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    })
    .await;
    assert_eq!(
        (billable, rate, task.as_deref()),
        (true, Some(1500), Some("Forberedelse"))
    );
    let project: (bool, Option<i64>) = db(&app, |c| {
        c.query_row(
            "SELECT billable_default, billable_rate_cents FROM projects WHERE name = 'Praksis'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    })
    .await;
    assert_eq!(project, (true, Some(1500)));
}

#[tokio::test]
async fn second_import_makes_no_duplicates() {
    let app = app().await;
    let (admin, _) = people(&app).await;
    let export = Export::standard();
    import_export(&app, admin, &export).await;
    let audit_before = app.count("SELECT COUNT(*) FROM audit_log").await;
    let second = import_export(&app, admin, &export).await;
    assert_eq!(second.created, Default::default());
    assert_eq!(second.updated, Default::default());
    assert_eq!(second.unchanged, 10);
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 10);
    assert_eq!(app.count("SELECT COUNT(*) FROM projects").await, 3);
    assert_eq!(app.count("SELECT COUNT(*) FROM clients").await, 2);
    assert_eq!(app.count("SELECT COUNT(*) FROM tags").await, 2);
    assert_eq!(app.count("SELECT COUNT(*) FROM tasks").await, 1);
    // Nothing changed, so nothing was written to the audit log.
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log").await,
        audit_before
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM imports").await, 2);
}

#[tokio::test]
async fn changed_entry_updates_unless_edited() {
    let app = app().await;
    let (admin, alice) = people(&app).await;
    import_export(&app, admin, &Export::standard()).await;

    // alice changes the description of the third entry here (not its
    // times, so it is not locked), and moves the end of the fourth (which
    // locks it).
    let third = entry_id(&app, entry(3)).await;
    let fourth = entry_id(&app, entry(4)).await;
    for (id, end) in [
        (third, "2026-11-04T14:30:00Z"),
        (fourth, "2026-11-05T15:00:00Z"),
    ] {
        db(&app, move |c| {
            let e = entries::get(c, ORG_ID, id)?.unwrap();
            let input = EntryInput {
                project_id: e.project_id,
                description: "Rettet her".into(),
                start: e.start,
                end: Some(utc(end)),
                tag_ids: entries::tag_ids(c, id)?,
            };
            entries::update(c, now(), Actor::User(alice), ORG_ID, id, &input)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))
        })
        .await;
    }

    // In solidtime the second, third and fourth entries changed since.
    let mut export = Export::standard();
    for row in 1..4 {
        export
            .entries()
            .set(row, "description", "Endret i solidtime");
    }
    export.entries().set(1, "end", "2026-11-03T15:00:00Z");
    let report = import_export(&app, admin, &export).await;
    assert_eq!(report.updated.entries, 1);
    assert_eq!(report.skipped_edited, 2);
    assert_eq!(report.unchanged, 7);

    let second = entry_id(&app, entry(2)).await;
    let e = db(&app, move |c| entries::get(c, ORG_ID, second))
        .await
        .unwrap();
    assert_eq!(e.description, "Endret i solidtime");
    assert_eq!(e.end, Some(utc("2026-11-03T15:00:00Z")));
    assert!(!e.locked, "an import never locks");
    for id in [third, fourth] {
        let e = db(&app, move |c| entries::get(c, ORG_ID, id))
            .await
            .unwrap();
        assert_eq!(e.description, "Rettet her");
    }
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE action = 'import_update'")
            .await,
        1
    );
}

#[tokio::test]
async fn running_and_unmapped_skipped() {
    let app = app().await;
    let (admin, _) = people(&app).await;
    let mut export = Export::standard();
    // alice's running entry, bob's entry (bob is not a person here), a
    // break, an entry that ends tomorrow, one of 25 hours, and one whose
    // end is its start.
    export.add_entry(11, &member(1), "2026-12-12T07:00:00Z", "", "work");
    export.add_entry(
        12,
        &member(2),
        "2026-11-02T07:00:00Z",
        "2026-11-02T09:00:00Z",
        "work",
    );
    export.add_entry(
        13,
        &member(1),
        "2026-11-02T11:00:00Z",
        "2026-11-02T11:30:00Z",
        "break",
    );
    export.add_entry(
        14,
        &member(1),
        "2026-12-13T07:00:00Z",
        "2026-12-13T09:00:00Z",
        "work",
    );
    export.add_entry(
        15,
        &member(1),
        "2026-11-20T07:00:00Z",
        "2026-11-21T08:00:00Z",
        "work",
    );
    export.add_entry(
        16,
        &member(1),
        "2026-11-20T07:00:00Z",
        "2026-11-20T07:00:00.5Z",
        "work",
    );
    let report = import_export(&app, admin, &export).await;
    assert_eq!(report.created.entries, 10);
    assert_eq!(report.skipped_running, 1);
    assert_eq!(report.skipped_unmapped, 1);
    assert_eq!(report.skipped_breaks, 1);
    assert_eq!(report.skipped_future, 1);
    assert_eq!(report.skipped_invalid, 2);
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 10);
}

#[tokio::test]
async fn the_preview_is_the_import_without_keeping_it() {
    let app = app().await;
    let (admin, _) = people(&app).await;
    let bundle = solidtime::parse(&Export::standard().zip()).unwrap();
    let m = mapping(&app, &bundle).await;
    let (b, mm) = (bundle.clone(), m.clone());
    let preview = db(&app, move |c| {
        Ok(import::preview(c, now(), ORG_ID, &b, &mm))
    })
    .await
    .unwrap();
    for table in [
        "SELECT COUNT(*) FROM time_entries",
        "SELECT COUNT(*) FROM projects",
        "SELECT COUNT(*) FROM clients",
        "SELECT COUNT(*) FROM tags",
        "SELECT COUNT(*) FROM tasks",
        "SELECT COUNT(*) FROM import_map",
        "SELECT COUNT(*) FROM imports",
        "SELECT COUNT(*) FROM audit_log",
    ] {
        assert_eq!(app.count(table).await, 0, "{table}");
    }
    let report = run_import(&app, admin, &bundle, &m).await;
    assert_eq!(preview, report);
}

#[tokio::test]
async fn a_deleted_entry_is_not_imported_again() {
    let app = app().await;
    let (admin, alice) = people(&app).await;
    let export = Export::standard();
    import_export(&app, admin, &export).await;
    let first = entry_id(&app, entry(1)).await;
    db(&app, move |c| {
        entries::delete(c, now(), Actor::User(alice), ORG_ID, first)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))
    })
    .await;
    let report = import_export(&app, admin, &export).await;
    assert_eq!(report.skipped_deleted, 1);
    assert_eq!(report.created.entries, 0);
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 9);
}

#[tokio::test]
async fn existing_names_are_linked_not_duplicated() {
    let app = app().await;
    let (admin, _) = people(&app).await;
    // Here already: the client and the tag in another case, and the project.
    db(&app, |c| {
        c.execute_batch(
            "INSERT INTO clients (org_id, name, name_key, created_at)
             VALUES (1, 'KUNDE A', 'kunde a', '2026-12-01T00:00:00Z');
             INSERT INTO tags (org_id, name, name_key) VALUES (1, 'møte', 'møte');
             INSERT INTO projects (org_id, name, client_id) VALUES (1, 'praksis', 1);",
        )
    })
    .await;
    let report = import_export(&app, admin, &Export::standard()).await;
    assert_eq!(report.matched.clients, 1);
    assert_eq!(report.created.clients, 1);
    assert_eq!(report.matched.tags, 1);
    assert_eq!(report.created.tags, 1);
    assert_eq!(report.matched.projects, 1);
    assert_eq!(report.created.projects, 2);
    // What was here keeps its name.
    assert_eq!(
        app.count("SELECT COUNT(*) FROM clients WHERE name = 'KUNDE A'")
            .await,
        1
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM projects").await, 3);
}

#[tokio::test]
async fn imported_entries_count_toward_targets_only_if_their_project_counts() {
    let app = app().await;
    let (admin, alice) = people(&app).await;
    // "Kurs" is here already and does not count.
    db(&app, |c| {
        c.execute(
            "INSERT INTO projects (org_id, name, counts_toward_target) VALUES (1, 'Kurs', 0)",
            [],
        )
    })
    .await;
    import_export(&app, admin, &Export::standard()).await;
    let totals = db(&app, move |c| {
        let o = org::org(c, ORG_ID)?;
        summary::load_range(
            c,
            &o,
            alice,
            civil::date(2026, 11, 1),
            civil::date(2026, 11, 30),
        )
    })
    .await;
    // Ten entries of 7,5 h: four on Praksis and three on Annet count, three
    // on Kurs do not.
    assert_eq!(totals.counted_s, 7 * 27_000);
    assert_eq!(totals.other_s, 3 * 27_000);
}

#[tokio::test]
async fn an_entry_over_the_persons_own_is_marked_as_a_possible_duplicate() {
    let app = app().await;
    let (admin, alice) = people(&app).await;
    // alice logged part of 2 November here too.
    db(&app, move |c| {
        c.execute(
            "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
             VALUES (1, ?1, '2026-11-02T13:00:00Z', '2026-11-02T16:00:00Z', 'manual')",
            params![alice],
        )
    })
    .await;
    let report = import_export(&app, admin, &Export::standard()).await;
    assert_eq!(report.flagged_overlap, 1);
    let first = entry_id(&app, entry(1)).await;
    let e = db(&app, move |c| entries::get(c, ORG_ID, first))
        .await
        .unwrap();
    assert_eq!(e.status, Status::NeedsReview);
    assert_eq!(e.review_reason, Some(ReviewReason::PossibleDuplicate));
}

#[tokio::test]
async fn a_member_keeps_the_person_of_the_last_import() {
    let app = app().await;
    let (admin, alice) = people(&app).await;
    let bob = add_user(&app, "bob-here", "editor").await;
    let bundle = solidtime::parse(&Export::standard().zip()).unwrap();
    let mut m = mapping(&app, &bundle).await;
    m.members.insert(member(2), Some(bob));
    run_import(&app, admin, &bundle, &m).await;
    // The next time bob is linked already, alice still by her email.
    let again = mapping(&app, &bundle).await;
    assert_eq!(again.members.get(&member(1)), Some(&Some(alice)));
    assert_eq!(again.members.get(&member(2)), Some(&Some(bob)));

    // Linking alice's member to bob later leaves her imported entries hers.
    let mut moved = again.clone();
    moved.members.insert(member(1), Some(bob));
    let report = run_import(&app, admin, &bundle, &moved).await;
    assert_eq!(report.skipped_other_person, 10);

    // A person who is not active here cannot be chosen.
    let mut wrong = again;
    wrong.members.insert(member(2), Some(9999));
    let (b, w) = (bundle.clone(), wrong);
    let result = db(&app, move |c| {
        Ok(import::apply(c, now(), Actor::User(admin), ORG_ID, &b, &w).map(|_| ()))
    })
    .await;
    assert!(matches!(result, Err(ImportError::UnknownPerson(9999))));
}

#[tokio::test]
async fn same_project_names_under_other_clients_stay_apart() {
    let app = app().await;
    let (admin, _) = people(&app).await;
    // "Annet" (client B) is called "Praksis" too, like the project of
    // client A; and "Praksis" without a client is here already.
    db(&app, |c| {
        c.execute(
            "INSERT INTO projects (org_id, name) VALUES (1, 'Praksis')",
            [],
        )
    })
    .await;
    let mut export = Export::standard();
    export.table("projects.csv").set(2, "name", "Praksis");
    let report = import_export(&app, admin, &export).await;
    assert_eq!(report.created.projects, 3);
    assert_eq!(report.matched.projects, 0);
    assert_eq!(app.count("SELECT COUNT(*) FROM projects").await, 4);
    let on = |client: &'static str| {
        format!(
            "SELECT COUNT(*) FROM time_entries e JOIN projects p ON p.id = e.project_id
               JOIN clients c ON c.id = p.client_id WHERE c.name = '{client}'"
        )
    };
    assert_eq!(count(&app, on("Kunde A")).await, 4);
    assert_eq!(count(&app, on("Kunde B")).await, 3);
    // The project here without a client got none of them.
    assert_eq!(
        app.count(
            "SELECT COUNT(*) FROM time_entries e JOIN projects p ON p.id = e.project_id
              WHERE p.client_id IS NULL AND p.name = 'Praksis'"
        )
        .await,
        0
    );
}

async fn count(app: &App, sql: String) -> i64 {
    db(app, move |c| c.query_row(&sql, [], |r| r.get(0))).await
}

#[tokio::test]
async fn imported_lines_are_not_marked_as_changed_by_the_administrator() {
    let app = app().await;
    let (admin, alice) = people(&app).await;
    import_export(&app, admin, &Export::standard()).await;
    // A later import that updates an entry does not mark it either.
    let mut export = Export::standard();
    export.entries().set(1, "description", "Endret i solidtime");
    assert_eq!(import_export(&app, admin, &export).await.updated.entries, 1);
    let sheet = db(&app, move |c| {
        let o = org::org(c, ORG_ID)?;
        punctual_puffin::timesheet::build(
            c,
            &o,
            alice,
            civil::date(2026, 11, 2),
            civil::date(2026, 11, 15),
            now(),
            punctual_puffin::timesheet::Options::default(),
        )
    })
    .await;
    let shown = format!("{sheet:?}");
    assert_eq!(shown.matches("EditedBy(").count(), 0);
    assert!(shown.contains("Automatic(Import)"));
    // The administrator made them (and is the actor in the audit log).
    assert_eq!(
        count(
            &app,
            format!(
                "SELECT COUNT(*) FROM time_entries WHERE created_by = {admin} AND updated_by IS NULL"
            )
        )
        .await,
        10
    );
}

#[tokio::test]
async fn a_deleted_tag_is_not_made_again() {
    let app = app().await;
    let (admin, _) = people(&app).await;
    import_export(&app, admin, &Export::standard()).await;
    let tag_id: i64 = db(&app, |c| {
        c.query_row("SELECT id FROM tags WHERE name = 'Reise'", [], |r| r.get(0))
    })
    .await;
    db(&app, move |c| {
        punctual_puffin::tags::delete(c, now(), Actor::User(admin), ORG_ID, tag_id)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))
    })
    .await;
    let report = import_export(&app, admin, &Export::standard()).await;
    assert_eq!(report.skipped_deleted_items, 1);
    assert_eq!(report.created.tags, 0);
    assert_eq!(report.unchanged, 10);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM tags WHERE name = 'Reise'")
            .await,
        0
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM entry_tags").await, 1);
}

#[tokio::test]
async fn an_update_over_the_persons_own_entry_is_marked() {
    let app = app().await;
    let (admin, alice) = people(&app).await;
    import_export(&app, admin, &Export::standard()).await;
    // alice logs the afternoon of 3 November here; solidtime then moves the
    // end of that day's entry into it.
    db(&app, move |c| {
        c.execute(
            "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
             VALUES (1, ?1, '2026-11-03T15:00:00Z', '2026-11-03T16:00:00Z', 'manual')",
            params![alice],
        )
    })
    .await;
    let mut export = Export::standard();
    export.entries().set(1, "end", "2026-11-03T15:30:00Z");
    let report = import_export(&app, admin, &export).await;
    assert_eq!(report.updated.entries, 1);
    assert_eq!(report.flagged_overlap, 1);
    let second = entry_id(&app, entry(2)).await;
    let e = db(&app, move |c| entries::get(c, ORG_ID, second))
        .await
        .unwrap();
    assert_eq!(e.status, Status::NeedsReview);
    assert_eq!(e.review_reason, Some(ReviewReason::PossibleDuplicate));
}

#[tokio::test]
async fn deleting_the_person_leaves_tombstones() {
    let app = app().await;
    let (admin, alice) = people(&app).await;
    import_export(&app, admin, &Export::standard()).await;
    app.exec(format!("DELETE FROM users WHERE id = {alice}"))
        .await;
    assert_eq!(
        app.count("SELECT COUNT(*) FROM import_tombstones").await,
        10
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
    // Imported again for someone else: none of them comes back.
    let carol = add_user(&app, "carol", "editor").await;
    let bundle = solidtime::parse(&Export::standard().zip()).unwrap();
    let mut m = mapping(&app, &bundle).await;
    m.members.insert(member(1), Some(carol));
    let report = run_import(&app, admin, &bundle, &m).await;
    assert_eq!(report.skipped_deleted, 10);
    assert_eq!(report.created.entries, 0);
}

/// An export of alice's with `n` entries of 15 minutes, 27 a day from
/// 1 November 2024.
fn big_export(n: u32) -> Export {
    let mut export = Export::standard();
    export.entries().rows.clear();
    let start = civil::date(2024, 11, 1);
    for i in 0..n {
        let day = start
            .checked_add(jiff::Span::new().days(i64::from(i / 27)))
            .unwrap();
        let minute = i64::from(i % 27) * 20;
        let from = day
            .at((minute / 60) as i8, (minute % 60) as i8, 0, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .unwrap()
            .timestamp();
        let to = Timestamp::from_second(from.as_second() + 15 * 60).unwrap();
        export.add_entry(
            100 + i,
            &member(1),
            &from.to_string(),
            &to.to_string(),
            "work",
        );
    }
    export
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_import_lets_other_writes_through() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let app = app().await;
    let (admin, _) = people(&app).await;
    let bob = add_user(&app, "bob", "editor").await;
    // 20 000 entries in a release build (`cargo test --release`), where the
    // time is checked too; 5 000 in a debug build (still many chunks).
    let n: u32 = if cfg!(debug_assertions) {
        5_000
    } else {
        20_000
    };
    let bundle = Arc::new(solidtime::parse(&big_export(n).zip()).unwrap());
    let m = Arc::new(mapping(&app, &bundle).await);

    let (b, mm) = (bundle.clone(), m.clone());
    let t = Instant::now();
    let preview = db(&app, move |c| {
        Ok(import::preview(c, now(), ORG_ID, &b, &mm))
    })
    .await
    .unwrap();
    let preview_time = t.elapsed();
    assert_eq!(preview.created.entries, n as usize);

    let done = Arc::new(AtomicBool::new(false));
    let core = app.puffin.core.clone();
    let (b, mm, d) = (bundle.clone(), m.clone(), done.clone());
    let import = tokio::spawn(async move {
        core.with_conn(move |c| {
            let t = Instant::now();
            let result = import::apply(c, now(), Actor::User(admin), ORG_ID, &b, &mm);
            d.store(true, Ordering::SeqCst);
            Ok((result.map(|(_, r)| r), t.elapsed()))
        })
        .await
        .unwrap()
    });
    // Once the import has written its first chunk, bob starts and stops a
    // timer: both writes go through while the import goes on.
    while app.count("SELECT COUNT(*) FROM time_entries").await == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let t = Instant::now();
    let running = db(&app, move |c| {
        let input = EntryInput {
            project_id: None,
            description: "Timer".into(),
            start: utc("2026-12-12T11:00:00Z"),
            end: None,
            tag_ids: Vec::new(),
        };
        Ok(entries::insert(
            c,
            now(),
            Actor::User(bob),
            ORG_ID,
            bob,
            &input,
            Source::Timer,
        )
        .map_err(|e| e.to_string()))
    })
    .await;
    let timer_wait = t.elapsed();
    let during = !done.load(Ordering::SeqCst);
    let (report, apply_time) = import.await.unwrap();
    let report = report.unwrap();
    println!(
        "{n} entries: preview {preview_time:?}, import {apply_time:?}; \
         a timer start waited {timer_wait:?} (during the import: {during})"
    );
    let running =
        running.unwrap_or_else(|e| panic!("the timer start failed: {e} (after {timer_wait:?})"));
    assert!(running > 0);
    assert!(during, "the timer was started after the import ended");
    assert!(timer_wait < Duration::from_secs(4), "{timer_wait:?}");
    assert_eq!(report.created.entries, n as usize);
    if !cfg!(debug_assertions) {
        assert!(preview_time < Duration::from_secs(5), "{preview_time:?}");
        assert!(apply_time < Duration::from_secs(10), "{apply_time:?}");
    }
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE source = 'import'")
            .await,
        i64::from(n)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_persons_data_during_an_import_keeps_their_time_out() {
    use std::time::Duration;
    let app = app().await;
    let (admin, alice) = people(&app).await;
    // More than one chunk.
    let n = (import::CHUNK as u32) * 2 + 1_000;
    let bundle = Arc::new(solidtime::parse(&big_export(n).zip()).unwrap());
    let m = Arc::new(mapping(&app, &bundle).await);
    let core = app.puffin.core.clone();
    let (b, mm) = (bundle.clone(), m.clone());
    let import = tokio::spawn(async move {
        core.with_conn(move |c| {
            Ok(import::apply(c, now(), Actor::User(admin), ORG_ID, &b, &mm)
                .map(|(_, r)| r)
                .map_err(|e| e.to_string()))
        })
        .await
        .unwrap()
    });
    // After the first chunk, alice's data is deleted.
    while app
        .count("SELECT COUNT(*) FROM time_entries WHERE source = 'import'")
        .await
        == 0
    {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let deleted = db(&app, move |c| {
        Ok(
            punctual_puffin::privacy::delete_person_data(c, now(), Actor::User(admin), alice)?
                .entries,
        )
    })
    .await;
    app.puffin.imports.forget_user(alice);
    let report = import.await.unwrap().unwrap();
    println!(
        "deleted {deleted} mid-import; created {}, skipped as unlinked {}",
        report.created.entries, report.skipped_unmapped
    );
    assert!(deleted > 0);
    // None of her time came back, and her member link stays gone.
    assert_eq!(
        count(
            &app,
            format!("SELECT COUNT(*) FROM time_entries WHERE user_id = {alice}")
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &app,
            format!("SELECT COUNT(*) FROM import_map WHERE kind = 'member' AND local_id = {alice}")
        )
        .await,
        0
    );
}

// ---------------------------------------------------------------------------
// The pages
// ---------------------------------------------------------------------------

const BOUNDARY: &str = "puffin-test-boundary-7d1e";

fn multipart(zip: &[u8], origin: bool) -> Request<Body> {
    let mut body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"export.zip\"\r\nContent-Type: application/zip\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(zip);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    let mut req = Request::post("/settings/import").header(
        header::CONTENT_TYPE,
        format!("multipart/form-data; boundary={BOUNDARY}"),
    );
    if origin {
        req = req.header(header::ORIGIN, format!("http://{HOST}"));
    }
    req.body(Body::from(body)).unwrap()
}

#[tokio::test]
async fn only_admin_can_import() {
    let app = app().await;
    add_user(&app, "alice@example.com", "editor").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    assert_eq!(
        bob.get("/settings/import").await.status,
        StatusCode::FORBIDDEN
    );
    let res = bob.send(multipart(&Export::standard().zip(), true)).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    assert_eq!(
        bob.get("/settings/import/run/1").await.status,
        StatusCode::FORBIDDEN
    );
    // Signed out: to the sign-in page.
    let mut nobody = Web::anonymous(&app);
    let res = nobody.get("/settings/import").await;
    assert_ne!(res.status, StatusCode::OK);
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
}

#[tokio::test]
async fn upload_check_and_import_through_the_pages() {
    let app = app().await;
    let alice = add_user(&app, "alice@example.com", "editor").await;
    let mut admin = Web::new(&app, "admin", "admin").await;
    let page = admin.get("/settings/import").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("enctype=\"multipart/form-data\""));

    // A cross-site upload is refused.
    let res = admin
        .send(multipart(&Export::standard().zip(), false))
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);

    let res = admin.send(multipart(&Export::standard().zip(), true)).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let map_url = res.header("location").to_string();
    assert!(map_url.starts_with("/settings/import/"));

    // The members with their entries and days, alice chosen by her email.
    let page = admin.get(&map_url).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("alice@example.com"));
    assert!(
        page.body.contains("2026-11-02 – 2026-11-11"),
        "{}",
        page.body
    );
    assert!(
        page.body
            .contains(&format!("<option value=\"{alice}\" selected>"))
    );
    assert!(
        !page.body.contains("/apply\""),
        "no import before the check"
    );

    let alice_field = format!("m-{}", member(1));
    let bob_field = format!("m-{}", member(2));
    let alice_value = alice.to_string();
    let form = [
        (alice_field.as_str(), alice_value.as_str()),
        (bob_field.as_str(), ""),
    ];

    // Importing before the check shows the summary instead.
    let res = admin.post(&format!("{map_url}/apply"), &form).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert!(res.body.contains("id=\"preview\""));
    assert!(res.body.contains("id=\"import-notice\""));
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);

    // The check: the summary and nothing saved; the import button is in
    // the same form as the people.
    let res = admin.post(&map_url, &form).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert!(res.body.contains("id=\"preview\""));
    assert!(!res.body.contains("id=\"import-notice\""));
    assert!(
        res.body
            .contains(&format!("formaction=\"{map_url}/apply\""))
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);

    // The people changed after the summary: the summary again, no import.
    let res = admin
        .post(
            &format!("{map_url}/apply"),
            &[(alice_field.as_str(), ""), (bob_field.as_str(), "")],
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert!(res.body.contains("id=\"import-notice\""));
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);

    // Someone who is not a person here cannot be chosen.
    let res = admin
        .post(&map_url, &[(alice_field.as_str(), "9999")])
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);

    // The check again, then the import with the same people.
    admin.post(&map_url, &form).await;
    let res = admin.post(&format!("{map_url}/apply"), &form).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let report_url = res.header("location").to_string();
    assert!(report_url.starts_with("/settings/import/run/"));
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE source = 'import'")
            .await,
        10
    );
    let page = admin.get(&report_url).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("id=\"report\""));

    // The upload is used up: a second click imports nothing.
    let res = admin.post(&format!("{map_url}/apply"), &form).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    assert_eq!(res.header("location"), "/settings/import");
    assert_eq!(app.count("SELECT COUNT(*) FROM imports").await, 1);
    // The import page lists it.
    let page = admin.get("/settings/import").await;
    assert!(page.body.contains(&report_url));
}

#[tokio::test]
async fn a_file_that_is_not_an_export_is_explained() {
    let app = app().await;
    let mut admin = Web::new(&app, "admin", "admin").await;
    let res = admin.send(multipart(b"just some text", true)).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(res.body.contains("id=\"import-error\""));
    let mut export = Export::standard();
    export.entries().drop_column("start");
    let res = admin.send(multipart(&export.zip(), true)).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(res.body.contains("time_entries.csv"), "{}", res.body);
    // Another person's upload id is not found.
    let res = admin
        .get("/settings/import/0123456789abcdef0123456789abcdef")
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
}

// ---------------------------------------------------------------------------
// The migration
// ---------------------------------------------------------------------------

/// Every migration before this task's.
fn before_import() -> Vec<(String, String)> {
    (MIGRATIONS.migrations)()
        .into_iter()
        .filter(|(name, _)| name.as_str() < "0006_import.sql")
        .collect()
}

fn nothing_after(_: &mut Connection) -> Result<(), MigrationError> {
    Ok(())
}

static BEFORE: MigrationSet = MigrationSet {
    core: migrate::CORE,
    adopt_core: None,
    migrations: before_import,
    fk_off_marker: "-- pf:foreign_keys=off",
    baseline: None,
    after: nothing_after,
};

fn schema(c: &Connection) -> Vec<(String, String, Option<String>)> {
    c.prepare(
        "SELECT type, name, sql FROM sqlite_master
          WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
    )
    .unwrap()
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

#[test]
fn a_database_from_before_the_import_upgrades_to_the_fresh_one() {
    let open = || {
        let c = Connection::open_in_memory().unwrap();
        c.pragma_update(None, "foreign_keys", true).unwrap();
        c
    };
    let mut old = open();
    apply_migrations_with(&mut old, &BEFORE).unwrap();
    old.execute_batch(
        "INSERT INTO users (username, password_hash, role) VALUES ('alice', 'x', 'editor');
         INSERT INTO time_entries (org_id, user_id, start_at, end_at, source,
                                   external_source, external_id)
         VALUES (1, 1, '2026-11-02T07:00:00Z', '2026-11-02T15:00:00Z', 'import',
                 'solidtime', 'e-1'),
                (1, 1, '2026-11-03T07:00:00Z', '2026-11-03T15:00:00Z', 'manual', NULL, NULL);",
    )
    .unwrap();
    let applied = apply_migrations_with(&mut old, &MIGRATIONS).unwrap();
    assert_eq!(
        applied,
        vec!["0006_import.sql".to_string(), "0007_orgs.sql".to_string()]
    );
    let mut fresh = open();
    apply_migrations_with(&mut fresh, &MIGRATIONS).unwrap();
    assert_eq!(schema(&old), schema(&fresh));

    // Deleting an imported entry leaves its id; a manual one leaves nothing,
    // and deleting the person's user does it for the rest.
    old.execute_batch("DELETE FROM time_entries WHERE external_id = 'e-1'; DELETE FROM users;")
        .unwrap();
    let ids: Vec<String> = old
        .prepare("SELECT external_id FROM import_tombstones")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(ids, vec!["e-1".to_string()]);
}

#[tokio::test]
async fn an_import_cannot_link_a_person_of_another_org() {
    let app = app().await;
    let (admin, alice) = people(&app).await;
    let bob = add_user(&app, "bob-there", "editor").await;
    let second = add_org(&app, "Andre").await;
    put_in_org(&app, bob, second, false).await;
    let bundle = solidtime::parse(&Export::standard().zip()).unwrap();
    // The suggestion leaves out a person of another organisation, even one
    // an earlier import had linked.
    let mut m = mapping(&app, &bundle).await;
    assert_eq!(m.members.get(&member(1)), Some(&Some(alice)));
    m.members.insert(member(2), Some(bob));
    let (b, w) = (bundle.clone(), m.clone());
    let result = db(&app, move |c| {
        Ok(import::apply(c, now(), Actor::User(admin), ORG_ID, &b, &w).map(|_| ()))
    })
    .await;
    assert!(
        matches!(result, Err(ImportError::UnknownPerson(id)) if id == bob),
        "{result:?}"
    );
    let (b, w) = (bundle.clone(), m.clone());
    let preview = db(&app, move |c| {
        Ok(import::preview(c, now(), ORG_ID, &b, &w).map(|_| ()))
    })
    .await;
    assert!(matches!(preview, Err(ImportError::UnknownPerson(id)) if id == bob));
    // Nothing was stored, in either organisation.
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
    // In bob's own organisation he is the one that can be linked ...
    let (b, w) = (bundle.clone(), m.clone());
    let own = db(&app, move |c| {
        Ok(import::preview(c, now(), second, &b, &w).map(|_| ()))
    })
    .await;
    assert!(
        !matches!(own, Err(ImportError::UnknownPerson(id)) if id == bob),
        "{own:?}"
    );
    // ... and alice (of the first organisation) is not.
    let mut other = m;
    other.members.insert(member(2), None);
    other.members.insert(member(1), Some(alice));
    let preview = db(&app, move |c| {
        Ok(import::preview(c, now(), second, &bundle, &other).map(|_| ()))
    })
    .await;
    assert!(matches!(preview, Err(ImportError::UnknownPerson(id)) if id == alice));
}

#[tokio::test]
async fn the_suggested_links_only_name_people_of_the_org() {
    let app = app().await;
    let (_, alice) = people(&app).await;
    let second = add_org(&app, "Andre").await;
    put_in_org(&app, alice, second, false).await;
    let bundle = solidtime::parse(&Export::standard().zip()).unwrap();
    // alice's user name is her email, but she is not in the first
    // organisation any more.
    let m = mapping(&app, &bundle).await;
    assert_eq!(m.members.get(&member(1)), Some(&None));
}

#[tokio::test]
async fn an_import_audits_in_the_org_it_runs_in() {
    let app = app().await;
    let (admin, _) = people(&app).await;
    let second = add_org(&app, "Andre").await;
    let bundle = solidtime::parse(&Export::standard().zip()).unwrap();
    // Nobody is linked: only the projects and clients are made.
    let mut m = mapping(&app, &bundle).await;
    for person in m.members.values_mut() {
        *person = None;
    }
    let (b, w) = (bundle, m);
    db(&app, move |c| {
        Ok(import::apply(c, now(), Actor::User(admin), second, &b, &w).unwrap())
    })
    .await;
    let (all, in_second) = db(&app, move |c| {
        c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(org_id = ?1), 0) FROM audit_log
              WHERE subject_kind = 'project'",
            [second],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
    })
    .await;
    assert!(all > 0);
    assert_eq!(
        all, in_second,
        "every project row is in the importing organisation"
    );
}

// ---------------------------------------------------------------------------
// The pages in more than one organisation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_upload_is_not_used_in_another_org() {
    let app = app().await;
    let alice = add_user(&app, "alice@example.com", "editor").await;
    let mut admin = Web::new(&app, "admin", "admin").await;
    let second = add_org(&app, "Andre").await;
    // The upload is made in the first organisation.
    let res = admin.send(multipart(&Export::standard().zip(), true)).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let map_url = res.header("location").to_string();
    assert_eq!(admin.get(&map_url).await.status, StatusCode::OK);
    // The administrator switches to the second organisation: the upload is
    // not found there, to read, to check or to use.
    let res = admin
        .post("/org/switch", &[("org", &second.to_string())])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    let alice_field = format!("m-{}", member(1));
    let value = alice.to_string();
    let form = [(alice_field.as_str(), value.as_str())];
    assert_eq!(admin.get(&map_url).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        admin.post(&map_url, &form).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        admin.post(&format!("{map_url}/apply"), &form).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
    // Back home it is still there, and it can be used.
    admin.post("/org/switch", &[("org", "1")]).await;
    assert_eq!(admin.get(&map_url).await.status, StatusCode::OK);
    let res = admin.post(&map_url, &form).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
}

#[tokio::test]
async fn an_import_report_is_not_found_in_another_org() {
    let app = app().await;
    let alice = add_user(&app, "alice@example.com", "editor").await;
    let mut admin = Web::new(&app, "admin", "admin").await;
    let second = add_org(&app, "Andre").await;
    let res = admin.send(multipart(&Export::standard().zip(), true)).await;
    let map_url = res.header("location").to_string();
    let alice_field = format!("m-{}", member(1));
    let bob_field = format!("m-{}", member(2));
    let value = alice.to_string();
    let form = [
        (alice_field.as_str(), value.as_str()),
        (bob_field.as_str(), ""),
    ];
    admin.post(&map_url, &form).await;
    let res = admin.post(&format!("{map_url}/apply"), &form).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let report_url = res.header("location").to_string();
    assert_eq!(admin.get(&report_url).await.status, StatusCode::OK);
    // The runs of the first organisation are not listed in, or reachable
    // from, the second.
    admin
        .post("/org/switch", &[("org", &second.to_string())])
        .await;
    assert_eq!(admin.get(&report_url).await.status, StatusCode::NOT_FOUND);
    let page = admin.get("/settings/import").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(!page.body.contains(&report_url), "{}", page.body);
}

#[tokio::test]
async fn an_org_admin_who_is_an_editor_imports_into_their_own_org() {
    let app = app().await;
    let mut admin = Web::new(&app, "admin", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let (a, b) = (
        app.count("SELECT id FROM users WHERE username = 'admin'")
            .await,
        app.count("SELECT id FROM users WHERE username = 'bob'")
            .await,
    );
    let second = add_org(&app, "Andre").await;
    put_in_org(&app, b, second, true).await;
    assert_eq!(bob.get("/settings/import").await.status, StatusCode::OK);
    let res = bob.send(multipart(&Export::standard().zip(), true)).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let map_url = res.header("location").to_string();
    let page = bob.get(&map_url).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    // Only the organisation's own people can be linked.
    let alice_field = format!("m-{}", member(1));
    let own = b.to_string();
    let res = bob
        .post(&map_url, &[(alice_field.as_str(), own.as_str())])
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    let other = a.to_string();
    let res = bob
        .post(&map_url, &[(alice_field.as_str(), other.as_str())])
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    // Nobody else's upload is bob's: the administrator cannot open it.
    assert_eq!(admin.get(&map_url).await.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn an_org_admin_imports_for_colleagues_only_when_admins_see_all() {
    let app = app().await;
    let mut admin = Web::new(&app, "admin", "admin").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let b = app
        .count("SELECT id FROM users WHERE username = 'bob'")
        .await;
    let kim = add_user(&app, "kim", "editor").await;
    let second = add_org(&app, "Andre").await;
    put_in_org(&app, b, second, true).await;
    put_in_org(&app, kim, second, false).await;
    app.exec(format!(
        "UPDATE organisations SET admin_sees_all = 0 WHERE id = {second}"
    ))
    .await;
    let res = bob.send(multipart(&Export::standard().zip(), true)).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let map_url = res.header("location").to_string();
    let (f1, f2) = (format!("m-{}", member(1)), format!("m-{}", member(2)));
    // Only bob himself is on offer, and nobody else is suggested.
    let page = bob.get(&map_url).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.body.contains(&format!("<option value=\"{b}\"")),
        "{}",
        page.body
    );
    assert!(
        !page.body.contains(&format!("<option value=\"{kim}\"")),
        "{}",
        page.body
    );
    // Linking a colleague is refused with a clear message, nothing imported.
    let (kim_s, b_s) = (kim.to_string(), b.to_string());
    let res = bob
        .post(
            &map_url,
            &[(f1.as_str(), kim_s.as_str()), (f2.as_str(), "")],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(res.body.contains("Only you can be linked"), "{}", res.body);
    let res = bob
        .post(
            &format!("{map_url}/apply"),
            &[(f1.as_str(), kim_s.as_str()), (f2.as_str(), "")],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
    // Himself is fine.
    let res = bob
        .post(&map_url, &[(f1.as_str(), b_s.as_str()), (f2.as_str(), "")])
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    // With "administrators see all" on, colleagues can be linked.
    app.exec(format!(
        "UPDATE organisations SET admin_sees_all = 1 WHERE id = {second}"
    ))
    .await;
    let res = bob
        .post(
            &map_url,
            &[(f1.as_str(), kim_s.as_str()), (f2.as_str(), "")],
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    // The instance administrator may always, also with it off.
    app.exec(format!(
        "UPDATE organisations SET admin_sees_all = 0 WHERE id = {second}"
    ))
    .await;
    admin
        .post("/org/switch", &[("org", &second.to_string())])
        .await;
    let res = admin.send(multipart(&Export::standard().zip(), true)).await;
    let url = res.header("location").to_string();
    let res = admin
        .post(&url, &[(f1.as_str(), kim_s.as_str()), (f2.as_str(), "")])
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
}
