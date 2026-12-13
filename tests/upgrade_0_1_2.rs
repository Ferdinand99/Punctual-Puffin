//! An instance of 0.1.2 that is upgraded to this version.
//!
//! The database is made with the real migrations 0001 to 0006 (what 0.1.2
//! runs) and then filled with what a lived-in instance holds: two people,
//! shared and personal projects, zones with tags, a Garmin workout, absences,
//! an earlier import with tombstones, pins and a timer that is running. The
//! current version is started on it, like the program does, and must find
//! everything in the first organisation and work; then the second person is
//! moved to an organisation of their own, and the first person's data does
//! not change.
//!
//! The people are synthetic: alice (instance administrator) and bob.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, PASSWORD, Web};
use jiff::Timestamp;
use punctual_puffin::audit::Actor;
use punctual_puffin::clock::ManualClock;
use punctual_puffin::db::MIGRATIONS;
use punctual_puffin::hooks::keys::{self as pkeys, HookKind};
use punctual_puffin::org_split;
use punctual_puffin::product::DB_FILE;
use punctual_puffin::zones::ticker;
use rusqlite::Connection;
use rusqlite::types::ValueRef;
use vole_kit::db::migrate::{self, MigrationError, MigrationSet, apply_migrations_with};

const BOB: i64 = 2;

fn now() -> Timestamp {
    "2026-12-20T12:00:00Z".parse().unwrap()
}

/// Every migration up to and including 0006: what 0.1.2 installs run.
fn up_to_the_sixth() -> Vec<(String, String)> {
    (MIGRATIONS.migrations)()
        .into_iter()
        .filter(|(name, _)| name.as_str() <= "0006_import.sql")
        .collect()
}

fn nothing_after(_: &mut Connection) -> Result<(), MigrationError> {
    Ok(())
}

static SIXTH: MigrationSet = MigrationSet {
    core: migrate::CORE,
    adopt_core: None,
    migrations: up_to_the_sixth,
    fk_off_marker: "-- pf:foreign_keys=off",
    baseline: None,
    after: nothing_after,
};

/// What 0.1.2 left in the database: everything is in organisation 1.
fn lived_in(hash: &str) -> String {
    format!(
        "
INSERT INTO users (id, username, password_hash, role)
  VALUES (1, 'alice', '{hash}', 'admin'), (2, 'bob', '{hash}', 'editor');
INSERT INTO members (user_id, org_id, workout_project_id, joined_at)
  VALUES (1, 1, NULL, '2026-06-01T08:00:00Z'), (2, 1, NULL, '2026-06-02T08:00:00Z');
INSERT INTO member_targets (user_id, valid_from, weekly_target_min)
  VALUES (1, '2026-06-01', 2250), (2, '2026-06-01', 2250);
INSERT INTO member_vacation (user_id, year, days) VALUES (1, 2026, 25), (2, 2026, 25);

INSERT INTO clients (id, org_id, name) VALUES (1, 1, 'Kunde A'), (2, 1, 'Kunde B'), (3, 1, 'Kunde C');
INSERT INTO projects (id, org_id, client_id, name, color, created_by)
  VALUES (1, 1, 1, 'Praksis', 'blue', 1), (2, 1, 2, 'Kurs', 'green', 1),
         (3, 1, NULL, 'Trening', 'orange', 1), (4, 1, NULL, 'Annet', 'slate', 1);
UPDATE members SET workout_project_id = 1 WHERE user_id = 2;
INSERT INTO tasks (id, project_id, name) VALUES (1, 1, 'Rapport');
INSERT INTO tags (id, org_id, name) VALUES (1, 1, 'hjemme'), (2, 1, 'kveld'), (3, 1, 'ubrukt');
INSERT INTO pinned_projects (user_id, project_id, position)
  VALUES (1, 3, 0), (1, 1, 1), (2, 1, 0);

INSERT INTO zones (id, org_id, user_id, public_id, name, project_id, created_at)
  VALUES (1, 1, 1, 'pz_aaaaaaaaaaaaaaa1', 'Kontor', 1, '2026-06-03T08:00:00Z'),
         (2, 1, 2, 'pz_aaaaaaaaaaaaaaa2', 'Jobb', 1, '2026-06-04T08:00:00Z');
INSERT INTO zone_tags (zone_id, tag_id) VALUES (1, 1), (2, 1), (2, 2);
INSERT INTO hook_keys (id, user_id, kind, label, key_hash, key_prefix, created_at)
  VALUES (1, 1, 'zone', 'telefon', 'hash-a-zone', 'pfa', '2026-06-03T09:00:00Z'),
         (2, 2, 'zone', 'telefon', 'hash-b-zone', 'pfb', '2026-06-04T09:00:00Z'),
         (3, 2, 'workout', 'klokke', 'hash-b-workout', 'pfc', '2026-06-04T09:05:00Z');

-- alice: two closed entries, one of them from the zone, and a timer that runs
INSERT INTO time_entries (id, org_id, user_id, project_id, description, start_at, end_at, source,
                          zone_id, zone_start_at, created_by)
  VALUES (101, 1, 1, 1, 'Moter', '2026-12-14T07:00:00Z', '2026-12-14T15:00:00Z', 'manual', NULL, NULL, 1),
         (102, 1, 1, 1, '', '2026-12-15T07:02:00Z', '2026-12-15T15:10:00Z', 'zone', 1, '2026-12-15T07:02:00Z', NULL);
INSERT INTO time_entries (id, org_id, user_id, project_id, description, start_at, end_at, source, created_by)
  VALUES (103, 1, 1, 3, 'Okt', '2026-12-20T08:00:00Z', NULL, 'timer', 1);
-- bob: manual, zone, workout, imported and one that waits for approval
INSERT INTO time_entries (id, org_id, user_id, project_id, task_id, description, start_at, end_at, source,
                          zone_id, zone_start_at, created_by)
  VALUES (201, 1, 2, 1, 1, 'Rapport', '2026-12-14T07:00:00Z', '2026-12-14T15:00:00Z', 'manual', NULL, NULL, 2),
         (202, 1, 2, 1, NULL, '', '2026-12-15T07:05:00Z', '2026-12-15T15:00:00Z', 'zone', 2, '2026-12-15T07:05:00Z', NULL),
         (203, 1, 2, 1, NULL, 'Lopetur', '2026-12-16T16:00:00Z', '2026-12-16T16:45:00Z', 'workout', NULL, NULL, NULL);
INSERT INTO time_entries (id, org_id, user_id, project_id, description, start_at, end_at, source,
                          external_source, external_id, created_by)
  VALUES (204, 1, 2, 2, 'Fra fil', '2026-12-10T07:00:00Z', '2026-12-10T15:00:00Z', 'import', 'solidtime', 'e-1', 1),
         (205, 1, 2, 2, 'Fra fil', '2026-12-11T07:00:00Z', '2026-12-11T15:00:00Z', 'import', 'solidtime', 'e-2', 1);
INSERT INTO time_entries (id, org_id, user_id, project_id, description, start_at, end_at, source,
                          status, review_reason, updated_by, created_by)
  VALUES (206, 1, 2, 1, 'Rettet', '2026-12-17T07:00:00Z', '2026-12-17T15:00:00Z', 'manual',
          'needs_review', 'edited_by_other', 1, 2);
INSERT INTO entry_tags (entry_id, tag_id) VALUES (201, 1), (202, 1), (202, 2), (101, 1);
INSERT INTO breaks (entry_id, minutes) VALUES (101, 30), (201, 30), (202, 30);

INSERT INTO workouts (id, user_id, origin, dedupe_key, external_id, start_at, duration_s, activity_type,
                      name, entry_id, first_seen_at, last_seen_at)
  VALUES (1, 2, 'garmin', 'garmin:run-1', 'run-1', '2026-12-16T16:00:00Z', 2700, 'running', 'Morgenlop',
          203, '2026-12-16T17:00:00Z', '2026-12-16T17:00:00Z');
INSERT INTO zone_events (zone_id, user_id, key_id, kind, occurred_at, received_at, event_id, outcome)
  VALUES (1, 1, 1, 'enter', '2026-12-15T07:02:00Z', '2026-12-15T07:02:05Z', 'ev-1', 'recorded'),
         (2, 2, 2, 'enter', '2026-12-15T07:05:00Z', '2026-12-15T07:05:05Z', 'ev-2', 'recorded'),
         (2, 2, 2, 'leave', '2026-12-15T15:00:00Z', '2026-12-15T15:00:05Z', 'ev-3', 'recorded');

INSERT INTO absences (id, org_id, user_id, day, kind, minutes, full_day, note, created_by)
  VALUES (1, 1, 1, '2026-12-18', 'holiday', NULL, 1, 'Fri', 1),
         (2, 1, 2, '2026-12-11', 'sickness', 120, 0, '', 2);

-- an earlier import, with what was deleted from it afterwards
INSERT INTO imports (id, org_id, kind, started_by, started_at, finished_at, file_sha256, status)
  VALUES (1, 1, 'solidtime', 1, '2026-12-12T10:00:00Z', '2026-12-12T10:00:05Z', '{sha}', 'done');
INSERT INTO import_map (org_id, source, kind, external_id, local_id)
  VALUES (1, 'solidtime', 'member', 'm-bob', 2), (1, 'solidtime', 'project', 'p-kurs', 2),
         (1, 'solidtime', 'client', 'c-b', 2), (1, 'solidtime', 'tag', 'tg-kveld', 2);
INSERT INTO import_tombstones (org_id, source, external_id, deleted_at)
  VALUES (1, 'solidtime', 'e-0', '2026-12-13T09:00:00Z'), (1, 'solidtime', 'e-9', '2026-12-13T09:01:00Z');

INSERT INTO audit_log (org_id, at, actor_user_id, subject_user_id, subject_kind, subject_id, action, after_json)
  VALUES (1, '2026-12-17T09:00:00Z', 1, 2, 'entry', 206, 'update', '{{}}'),
         (1, '2026-12-14T15:00:00Z', 2, 2, 'entry', 201, 'create', '{{}}'),
         (1, '2026-12-14T16:00:00Z', 1, 1, 'entry', 101, 'create', '{{}}'),
         (1, '2026-12-05T09:00:00Z', 1, NULL, 'project', 2, 'create', '{{}}');
INSERT INTO exports (org_id, subject_user_id, requested_by, kind, format, period_from, period_to,
                     needs_review_count, at)
  VALUES (1, 2, 1, 'timesheet', 'pdf', '2026-12-07', '2026-12-13', 0, '2026-12-14T10:00:00Z');
",
        sha = "a".repeat(64)
    )
}

fn text(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => "NULL".into(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Blob(b) => format!("x{}", b.len()),
    }
}

/// The rows of `sql` as text, sorted.
fn rows(c: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = c.prepare(sql).unwrap();
    let n = stmt.column_count();
    let mut out: Vec<String> = stmt
        .query_map([], |r| {
            Ok((0..n)
                .map(|i| text(r.get_ref(i).unwrap()))
                .collect::<Vec<_>>()
                .join("|"))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    out.sort();
    out
}

/// Every table of Puffin's, with all its rows. `members` is left out: the
/// upgrade adds a column to it (see [`members_of`]).
fn tables(c: &Connection) -> BTreeMap<String, Vec<String>> {
    org_split::TABLES
        .iter()
        .map(|(t, _)| *t)
        .filter(|t| *t != "members")
        .map(|t| (t.to_string(), rows(c, &format!("SELECT * FROM \"{t}\""))))
        .collect()
}

/// The columns of `members` that 0.1.2 has.
fn members_of(c: &Connection) -> Vec<String> {
    rows(
        c,
        "SELECT user_id, org_id, workout_project_id, joined_at FROM members",
    )
}

/// The directory of a database made by 0.1.2 with the data above, not yet
/// opened by this version. Returns the directory, what the tables held and
/// the members.
fn old_instance() -> (
    std::path::PathBuf,
    BTreeMap<String, Vec<String>>,
    Vec<String>,
) {
    let dir = App::new_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let mut c = Connection::open(dir.join(DB_FILE)).unwrap();
    c.pragma_update(None, "foreign_keys", true).unwrap();
    let applied = apply_migrations_with(&mut c, &SIXTH).unwrap();
    assert_eq!(applied.last().map(String::as_str), Some("0006_import.sql"));
    // No migration 0007 yet: this is the schema 0.1.2 has.
    assert!(
        c.prepare("SELECT org_admin FROM members").is_err(),
        "the database already has 0007"
    );
    let hash = vole_kit::auth::hash_password(PASSWORD);
    c.execute_batch(&lived_in(&hash)).unwrap();
    let before = tables(&c);
    let members = members_of(&c);
    drop(c);
    (dir, before, members)
}

async fn upgraded() -> (App, BTreeMap<String, Vec<String>>, Vec<String>) {
    let (dir, before, members) = old_instance();
    let app = App::on_dir(dir, Arc::new(ManualClock::new(now()))).await;
    (app, before, members)
}

async fn signed_in<'a>(app: &'a App, name: &str) -> Web<'a> {
    let mut web = Web::anonymous(app);
    let res = web
        .post("/login", &[("username", name), ("password", PASSWORD)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    web
}

async fn dump(app: &App) -> BTreeMap<String, Vec<String>> {
    app.puffin
        .core
        .with_conn(|c: &mut Connection| Ok(tables(c)))
        .await
        .unwrap()
}

async fn members_now(app: &App) -> Vec<String> {
    app.puffin
        .core
        .with_conn(|c: &mut Connection| Ok(members_of(c)))
        .await
        .unwrap()
}

async fn q(app: &App, sql: &str) -> Vec<String> {
    let sql = sql.to_string();
    app.puffin
        .core
        .with_conn(move |c: &mut Connection| Ok(rows(c, &sql)))
        .await
        .unwrap()
}

#[tokio::test]
async fn an_instance_from_0_1_2_keeps_working_after_the_upgrade() {
    let (app, before, members_before) = upgraded().await;

    // The migration changed the schema and nothing else: every row of every
    // table is as it was, and the people are in the first organisation, none
    // of them an administrator of it.
    let after = dump(&app).await;
    for (table, old) in &before {
        assert_eq!(&after[table], old, "table {table} changed in the upgrade");
    }
    assert_eq!(members_now(&app).await, members_before);
    assert_eq!(
        q(&app, "SELECT user_id, org_id, org_admin FROM members").await,
        vec!["1|1|0".to_string(), "2|1|0".to_string()]
    );
    assert_eq!(q(&app, "SELECT COUNT(*) FROM organisations").await, ["1"]);
    for table in [
        "clients",
        "projects",
        "tags",
        "zones",
        "time_entries",
        "absences",
        "imports",
        "import_map",
        "import_tombstones",
        "audit_log",
        "exports",
    ] {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE org_id <> 1");
        assert_eq!(
            q(&app, &sql).await,
            ["0"],
            "{table} has rows outside organisation 1"
        );
    }
    // The kit took its own copy of the old database before it changed it.
    let backups = std::fs::read_dir(app.dir.join("backups"))
        .map(|d| d.filter_map(Result::ok).count())
        .unwrap_or(0);
    assert!(backups >= 1, "no copy of the old database was made");
    // Nothing refers across organisations.
    let bad = app
        .puffin
        .core
        .with_conn(|c: &mut Connection| org_split::mismatches(c))
        .await
        .unwrap();
    assert!(bad.is_empty(), "{bad:?}");

    // The instance administrator: the pages work, and bob is in the first
    // organisation with them.
    let mut alice = signed_in(&app, "alice").await;
    for path in [
        "/",
        "/entries",
        "/entries?user=2",
        "/entries/201",
        "/entries/new?user=2",
        "/calendar?user=2",
        "/absences",
        "/absences?user=2",
        "/absences/2",
        "/review",
        "/timesheet?user=2",
        "/timesheet.csv?user=2",
        "/reports?user=all",
        "/reports.csv?user=all",
        "/zones",
        "/zones/1",
        "/settings/keys",
        "/settings/me",
        "/settings/projects",
        "/settings/projects/2",
        "/settings/clients",
        "/settings/tags",
        "/settings/import",
        "/settings/import/run/1",
        "/settings/org",
        "/settings/org/people/2",
        "/settings/org/people/2/delete-data",
        "/settings/org/people/2/split",
    ] {
        let res = alice.get(path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}: {}", res.body);
    }
    // The people of the organisation: both are on the page.
    let page = alice.get("/settings/org").await;
    assert!(page.body.contains("alice") && page.body.contains("bob"));
    // The week of the other person, with the hours that were there.
    let week = alice.get("/entries?user=2").await;
    assert!(week.body.contains("Rapport"), "{}", week.body);
    // No organisation to choose between.
    let current = alice.get("/org/current").await.json();
    assert_eq!(current["foreign"], false);
    assert!(current["choices"].as_array().unwrap().is_empty());

    // The other person: their own pages, and nothing of alice's.
    let mut bob = signed_in(&app, "bob").await;
    for path in [
        "/",
        "/entries",
        "/zones",
        "/zones/2",
        "/settings/me",
        "/settings/projects",
    ] {
        let res = bob.get(path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}: {}", res.body);
    }
    assert_eq!(bob.get("/entries/101").await.status, StatusCode::NOT_FOUND);
    assert_eq!(bob.get("/zones/1").await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        bob.get("/entries?user=1").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(bob.get("/settings/org").await.status, StatusCode::FORBIDDEN);

    // Bob enters an hour, and it lands in the first organisation.
    let res = bob
        .post(
            "/entries/new",
            &[
                ("date", "2026-12-18"),
                ("start", "09:00"),
                ("end", "10:00"),
                ("description", "Etter oppgraderingen"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        q(
            &app,
            "SELECT org_id || '|' || user_id FROM time_entries WHERE description = 'Etter oppgraderingen'"
        )
        .await,
        ["1|2"]
    );
    // So does what the instance administrator enters for bob.
    let res = alice
        .post(
            "/entries/new",
            &[
                ("user", "2"),
                ("date", "2026-12-18"),
                ("start", "11:00"),
                ("end", "12:00"),
                ("description", "Fra alice"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        q(
            &app,
            "SELECT org_id || '|' || user_id FROM time_entries WHERE description = 'Fra alice'"
        )
        .await,
        ["1|2"]
    );
    // Still nothing across organisations.
    let bad = app
        .puffin
        .core
        .with_conn(|c: &mut Connection| org_split::mismatches(c))
        .await
        .unwrap();
    assert!(bad.is_empty(), "{bad:?}");
}

/// Everything alice owns, as text: her hours, absences, zone, keys, pins,
/// the audit rows about her, and what the projects and clients of the first
/// organisation that are not bob's look like.
async fn alice_owns(app: &App) -> Vec<Vec<String>> {
    let sqls: [&str; 12] = [
        "SELECT * FROM time_entries WHERE user_id = 1",
        "SELECT * FROM breaks WHERE entry_id IN (SELECT id FROM time_entries WHERE user_id = 1)",
        "SELECT * FROM entry_tags WHERE entry_id IN (SELECT id FROM time_entries WHERE user_id = 1)",
        "SELECT * FROM absences WHERE user_id = 1",
        "SELECT * FROM zones WHERE user_id = 1",
        "SELECT * FROM zone_tags WHERE zone_id IN (SELECT id FROM zones WHERE user_id = 1)",
        "SELECT * FROM zone_events WHERE user_id = 1",
        "SELECT * FROM hook_keys WHERE user_id = 1",
        "SELECT * FROM pinned_projects WHERE user_id = 1",
        "SELECT * FROM audit_log WHERE subject_user_id = 1",
        "SELECT user_id, org_id, org_admin, workout_project_id, joined_at FROM members WHERE user_id = 1",
        // What alice's projects look like (Praksis stays, shared; Trening and
        // Annet are not bob's), and the clients and tags she uses.
        "SELECT * FROM projects WHERE org_id = 1 AND name IN ('Praksis', 'Trening', 'Annet')",
    ];
    let mut out = Vec::new();
    for sql in sqls {
        out.push(q(app, sql).await);
    }
    out
}

#[tokio::test]
async fn bob_can_be_moved_out_of_an_upgraded_instance_without_touching_alice() {
    let (app, _, _) = upgraded().await;
    let mut alice = signed_in(&app, "alice").await;
    let owned_before = alice_owns(&app).await;
    let entries_before = q(
        &app,
        "SELECT start_at || '|' || IFNULL(end_at, 'NULL') || '|' || description || '|' || source
           FROM time_entries WHERE user_id = 2",
    )
    .await;
    let seconds_before = q(
        &app,
        "SELECT SUM(strftime('%s', end_at) - strftime('%s', start_at)) FROM time_entries WHERE user_id = 2",
    )
    .await;
    assert!(!seconds_before[0].is_empty() && seconds_before[0] != "NULL");

    // The preview names what moves, what is copied and what stays.
    let url = format!("/settings/org/people/{BOB}/split");
    let page = alice.get(&url).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    for name in ["Kurs", "Praksis", "Kunde A", "Kunde B", "hjemme", "kveld"] {
        assert!(page.body.contains(name), "the preview lacks {name}");
    }
    let digest = page
        .body
        .split("name=\"digest\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the preview has a form")
        .to_string();

    // The timer that alice has running does not stop bob from moving.
    let res = alice
        .post(
            &url,
            &[
                ("name", "Bobs organisation"),
                ("password", PASSWORD),
                ("digest", &digest),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);

    // Alice's data is as it was: the same rows, the timer still running.
    assert_eq!(alice_owns(&app).await, owned_before);
    assert_eq!(
        q(
            &app,
            "SELECT COUNT(*) FROM time_entries WHERE user_id = 1 AND end_at IS NULL"
        )
        .await,
        ["1"]
    );
    assert_eq!(
        q(&app, "SELECT id FROM organisations ORDER BY id").await,
        ["1", "2"]
    );

    // Bob is in the new organisation and an administrator of it, with the
    // hours he had, unchanged.
    assert_eq!(
        q(
            &app,
            "SELECT org_id || '|' || org_admin FROM members WHERE user_id = 2"
        )
        .await,
        ["2|1"]
    );
    assert_eq!(
        q(
            &app,
            "SELECT start_at || '|' || IFNULL(end_at, 'NULL') || '|' || description || '|' || source
               FROM time_entries WHERE user_id = 2"
        )
        .await,
        entries_before
    );
    assert_eq!(
        q(
            &app,
            "SELECT SUM(strftime('%s', end_at) - strftime('%s', start_at)) FROM time_entries WHERE user_id = 2"
        )
        .await,
        seconds_before
    );
    assert_eq!(
        q(
            &app,
            "SELECT COUNT(*) FROM time_entries WHERE user_id = 2 AND org_id <> 2"
        )
        .await,
        ["0"]
    );
    // What was shared is copied, what was only his moved, what was only
    // alice's stayed.
    assert_eq!(
        q(
            &app,
            "SELECT name || '|' || org_id FROM projects ORDER BY name, org_id"
        )
        .await,
        ["Annet|1", "Kurs|2", "Praksis|1", "Praksis|2", "Trening|1"]
    );
    // The Garmin project is the copy, in his organisation.
    assert_eq!(
        q(
            &app,
            "SELECT p.name || '|' || p.org_id FROM members m JOIN projects p ON p.id = m.workout_project_id
              WHERE m.user_id = 2"
        )
        .await,
        ["Praksis|2"]
    );
    // His zone follows him, with its project and tags.
    assert_eq!(
        q(
            &app,
            "SELECT z.org_id || '|' || p.org_id || '|' || p.name FROM zones z JOIN projects p ON p.id = z.project_id
              WHERE z.user_id = 2"
        )
        .await,
        ["2|2|Praksis"]
    );
    // The earlier import: the tombstones are in both, the links went with him.
    assert_eq!(
        q(
            &app,
            "SELECT org_id FROM import_tombstones ORDER BY org_id, external_id"
        )
        .await,
        ["1", "1", "2", "2"]
    );
    // Nothing refers across organisations.
    let bad = app
        .puffin
        .core
        .with_conn(|c: &mut Connection| org_split::mismatches(c))
        .await
        .unwrap();
    assert!(bad.is_empty(), "{bad:?}");

    // The pages, for both of them.
    for path in [
        "/",
        "/entries",
        "/zones",
        "/settings/projects",
        "/settings/clients",
        "/settings/tags",
    ] {
        assert_eq!(alice.get(path).await.status, StatusCode::OK, "{path}");
    }
    // Bob is no longer a person of alice's organisation.
    assert_eq!(
        alice.get("/entries?user=2").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        alice.get("/settings/org/people/2").await.status,
        StatusCode::NOT_FOUND
    );
    // With the picker, she sees him again.
    let current = alice.get("/org/current").await.json();
    assert_eq!(current["choices"].as_array().unwrap().len(), 2);
    let res = alice.post("/org/switch", &[("org", "2")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    let week = alice.get("/entries?user=2").await;
    assert_eq!(week.status, StatusCode::OK, "{}", week.body);
    assert!(week.body.contains("Rapport"));
    // Bob works in his own organisation and sees nothing of the first.
    let mut bob = signed_in(&app, "bob").await;
    for path in [
        "/",
        "/entries",
        "/zones",
        "/settings/org",
        "/settings/projects",
    ] {
        assert_eq!(bob.get(path).await.status, StatusCode::OK, "{path}");
    }
    assert_eq!(bob.get("/entries/101").await.status, StatusCode::NOT_FOUND);
    let res = bob
        .post(
            "/entries/new",
            &[
                ("date", "2026-12-18"),
                ("start", "09:00"),
                ("end", "10:00"),
                ("description", "Etter delingen"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        q(
            &app,
            "SELECT org_id FROM time_entries WHERE description = 'Etter delingen'"
        )
        .await,
        ["2"]
    );
}

async fn hook_key(app: &App, user: i64, kind: HookKind) -> String {
    app.puffin
        .core
        .with_conn(move |c: &mut Connection| {
            Ok(pkeys::create(c, now(), Actor::User(user), user, kind, "Home Assistant")?.key)
        })
        .await
        .unwrap()
}

async fn zone_event(app: &App, key: &str, kind: &str, at: &str) -> (StatusCode, String) {
    let body =
        serde_json::json!({"zone": "pz_aaaaaaaaaaaaaaa2", "event": kind, "at": at}).to_string();
    let res = app
        .send(
            Request::post("/api/hooks/ha")
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
    (res.status, res.body)
}

async fn split_bob_http(alice: &mut Web<'_>) -> (StatusCode, String) {
    let url = format!("/settings/org/people/{BOB}/split");
    let page = alice.get(&url).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let digest = page
        .body
        .split("name=\"digest\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("form")
        .to_string();
    let res = alice
        .post(
            &url,
            &[
                ("name", "Bobs organisation"),
                ("password", PASSWORD),
                ("digest", &digest),
            ],
        )
        .await;
    (res.status, res.body)
}

/// Zone events and a Garmin workout around the split, on the realistic 0.1.2
/// fixture: real keys, a stay that the ticker has not turned into an entry yet.
#[tokio::test]
async fn zone_and_garmin_work_right_after_the_split_on_an_upgraded_instance() {
    let (dir, _, _) = old_instance();
    let clock = Arc::new(ManualClock::new(now()));
    let app = App::on_dir(dir, clock.clone()).await;
    let zone_key = hook_key(&app, BOB, HookKind::Zone).await;
    let workout_key = hook_key(&app, BOB, HookKind::Workout).await;
    let mut alice = signed_in(&app, "alice").await;

    // Bob walks into his zone a moment before the split; the ticker has not
    // run yet.
    clock.set("2026-12-20T12:00:30Z".parse().unwrap());
    let (st, body) = zone_event(&app, &zone_key, "enter", "2026-12-20T12:00:00Z").await;
    assert_eq!(st, StatusCode::OK, "{body}");
    // The split is allowed: the stay has no entry yet, so it becomes one in
    // the new organisation once the ticker has run.
    let (st, body) = split_bob_http(&mut alice).await;
    assert_eq!(st, StatusCode::SEE_OTHER, "{body}");
    let first_before = q(&app, "SELECT COUNT(*) FROM time_entries WHERE org_id = 1").await;
    let praksis2 = q(
        &app,
        "SELECT id FROM projects WHERE name = 'Praksis' AND org_id = 2",
    )
    .await;
    assert_eq!(praksis2.len(), 1);

    // The ticker runs after the split: the stay becomes an entry in org 2.
    clock.set("2026-12-20T12:45:00Z".parse().unwrap());
    ticker::tick(&app.puffin).await.unwrap();
    // A new stay after the split.
    clock.set("2026-12-20T13:00:30Z".parse().unwrap());
    let (st, body) = zone_event(&app, &zone_key, "enter", "2026-12-20T13:00:00Z").await;
    assert_eq!(st, StatusCode::OK, "{body}");
    clock.set("2026-12-20T13:05:00Z".parse().unwrap());
    ticker::tick(&app.puffin).await.unwrap();
    clock.set("2026-12-20T14:00:30Z".parse().unwrap());
    let (st, body) = zone_event(&app, &zone_key, "leave", "2026-12-20T14:00:00Z").await;
    assert_eq!(st, StatusCode::OK, "{body}");
    clock.set("2026-12-20T14:10:00Z".parse().unwrap());
    ticker::tick(&app.puffin).await.unwrap();

    let zone_rows = q(
        &app,
        "SELECT t.org_id || '|' || p.name || '|' || p.org_id || '|' || t.start_at || '|' || IFNULL(t.end_at,'open')
           FROM time_entries t JOIN projects p ON p.id = t.project_id
          WHERE t.user_id = 2 AND t.source = 'zone' AND t.start_at >= '2026-12-20'",
    )
    .await;
    assert!(!zone_rows.is_empty(), "no zone entry was made");
    for r in &zone_rows {
        assert!(
            r.starts_with("2|Praksis|2|"),
            "zone entry not in org 2 on the copy: {r}"
        );
    }
    let tag_rows = q(
        &app,
        "SELECT g.name || '|' || g.org_id FROM entry_tags et JOIN tags g ON g.id = et.tag_id
           JOIN time_entries t ON t.id = et.entry_id
          WHERE t.user_id = 2 AND t.source = 'zone' AND t.start_at >= '2026-12-20'",
    )
    .await;
    for r in &tag_rows {
        assert!(r.ends_with("|2"), "tag of another org: {r}");
    }

    // A Garmin workout after the split.
    clock.set("2026-12-20T16:00:00Z".parse().unwrap());
    let body = serde_json::json!({
        "source": "garmin",
        "workouts": [{"external_id": "1000000077", "start": "2026-12-20T15:00:00+00:00",
                      "duration_s": 1800, "type": "running", "name": "Testlop"}]
    })
    .to_string();
    let res = app
        .send(
            Request::post("/api/hooks/workout")
                .header(header::AUTHORIZATION, format!("Bearer {workout_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert_eq!(
        q(
            &app,
            "SELECT t.org_id || '|' || p.name || '|' || p.org_id FROM time_entries t JOIN projects p ON p.id = t.project_id
              WHERE t.source = 'workout' AND t.start_at = '2026-12-20T15:00:00Z'"
        )
        .await,
        ["2|Praksis|2"]
    );
    // Nothing new in org 1 after the split; alice's timer still runs.
    assert_eq!(
        q(&app, "SELECT COUNT(*) FROM time_entries WHERE org_id = 1").await,
        first_before
    );
    assert_eq!(
        q(
            &app,
            "SELECT COUNT(*) FROM time_entries WHERE user_id = 1 AND end_at IS NULL"
        )
        .await,
        ["1"]
    );
    let bad = app
        .puffin
        .core
        .with_conn(|c: &mut Connection| org_split::mismatches(c))
        .await
        .unwrap();
    assert!(bad.is_empty(), "{bad:?}");
    // Bob's week in his own organisation, alice switched: same hours.
    let mut bob = signed_in(&app, "bob").await;
    assert_eq!(bob.get("/entries").await.status, StatusCode::OK);
    assert_eq!(bob.get("/review").await.status, StatusCode::OK);
    assert_eq!(bob.get("/settings/import").await.status, StatusCode::OK);
    assert_eq!(
        bob.get("/settings/import/run/1").await.status,
        StatusCode::NOT_FOUND
    );
}
