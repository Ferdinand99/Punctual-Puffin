//! Privacy: deleting a person's data (theirs and nobody else's, behind a
//! confirmation), the nightly clean-up and its keeping times, and what the
//! database does when the account itself is deleted.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, HOST, PASSWORD, Web, add_user};
use jiff::{SignedDuration, Timestamp};
use punctual_puffin::clock::ManualClock;
use punctual_puffin::db::{MIGRATIONS, ts};
use punctual_puffin::privacy::{
    self, DELETE_ACTION, DeleteReport, Handling, NOT_A_PERSON, PERSON_COLUMNS, PruneReport,
};
use rusqlite::Connection;
use rusqlite::types::ValueRef;
use vole_kit::db::migrate::{self, MigrationError, MigrationSet, apply_migrations_with};

const NOW: &str = "2026-12-10T12:00:00Z";

fn now() -> Timestamp {
    NOW.parse().unwrap()
}

async fn app() -> App {
    App::with_clock(Arc::new(ManualClock::new(now()))).await
}

/// The shared project and tag the seeded rows use.
const SHARED: &str = "
    INSERT INTO projects (org_id, name) VALUES (1, 'Praksis');
    INSERT INTO tags (org_id, name) VALUES (1, 'office');";

/// A row in every per-person table for person `u`. The text in it is
/// `only-<u>`, so that a search of the whole database finds any copy.
fn seed_sql(u: i64) -> String {
    format!(
        "INSERT OR IGNORE INTO members (user_id, org_id) VALUES ({u}, 1);
         UPDATE members SET workout_project_id = (SELECT id FROM projects WHERE name = 'Praksis')
          WHERE user_id = {u};
         INSERT INTO member_targets (user_id, valid_from, weekly_target_min)
         VALUES ({u}, '2026-11-30', 2250);
         INSERT INTO member_vacation (user_id, year, days) VALUES ({u}, 2026, 25);
         INSERT INTO pinned_projects (user_id, project_id)
         SELECT {u}, id FROM projects WHERE name = 'Praksis';
         INSERT INTO zones (org_id, user_id, public_id, name, project_id)
         SELECT 1, {u}, 'pz_seed{u:09}', 'site only-{u}', id FROM projects WHERE name = 'Praksis';
         INSERT INTO zone_tags (zone_id, tag_id)
         SELECT z.id, t.id FROM zones z, tags t WHERE z.user_id = {u} AND t.name = 'office';
         INSERT INTO hook_keys (user_id, kind, label, key_hash, key_prefix)
         VALUES ({u}, 'zone', 'phone only-{u}', 'hash-only-{u}', 'pfh_ab');
         INSERT INTO zone_events (zone_id, user_id, key_id, kind, occurred_at, received_at, event_id, outcome)
         SELECT z.id, {u}, k.id, 'enter', '2026-12-09T07:00:00Z', '2026-12-09T07:00:01Z',
                'ev-only-{u}', 'recorded'
           FROM zones z, hook_keys k WHERE z.user_id = {u} AND k.user_id = {u};
         INSERT INTO zone_events (zone_id, user_id, kind, occurred_at, received_at, outcome)
         SELECT id, {u}, 'leave', '2026-12-09T15:00:00Z', '2026-12-09T15:00:01Z', 'recorded'
           FROM zones WHERE user_id = {u};
         INSERT INTO time_entries (org_id, user_id, project_id, description, start_at, end_at,
                                   source, zone_id, zone_start_at)
         SELECT 1, {u}, p.id, 'zone only-{u}', '2026-12-09T07:00:00Z', '2026-12-09T15:00:00Z',
                'zone', z.id, '2026-12-09T07:00:00Z'
           FROM projects p, zones z WHERE p.name = 'Praksis' AND z.user_id = {u};
         INSERT INTO time_entries (org_id, user_id, project_id, description, start_at, end_at,
                                   source, created_by, updated_by)
         SELECT 1, {u}, id, 'manual only-{u}', '2026-12-08T17:00:00Z', '2026-12-08T18:00:00Z',
                'manual', {u}, {u}
           FROM projects WHERE name = 'Praksis';
         INSERT INTO entry_tags (entry_id, tag_id)
         SELECT e.id, t.id FROM time_entries e, tags t WHERE e.user_id = {u} AND t.name = 'office';
         INSERT INTO breaks (entry_id, minutes) SELECT id, 30 FROM time_entries
          WHERE user_id = {u} AND source = 'zone';
         INSERT INTO workouts (user_id, origin, dedupe_key, external_id, start_at, duration_s,
                               activity_type, name, entry_id, first_seen_at, last_seen_at)
         SELECT {u}, 'garmin', 'x:garmin:100000000{u}', '100000000{u}', '2026-12-08T17:00:00Z',
                3600, 'running', 'run only-{u}', id, '{NOW}', '{NOW}'
           FROM time_entries WHERE user_id = {u} AND source = 'manual';
         INSERT INTO absences (org_id, user_id, day, kind, minutes, note, created_by, updated_by)
         VALUES (1, {u}, '2026-12-07', 'holiday', 120, 'note only-{u}', {u}, {u});
         INSERT INTO zone_refusals (zone_id, user_id, zone_start_at, created_at)
         SELECT id, {u}, '2026-12-05T07:00:00Z', '{NOW}' FROM zones WHERE user_id = {u};
         INSERT INTO zone_tombstones (zone_id, user_id, zone_start_at, from_at, zone_end_at, created_at)
         SELECT id, {u}, '2026-12-04T07:00:00Z', '2026-12-04T07:00:00Z', '2026-12-04T15:00:00Z',
                '{NOW}'
           FROM zones WHERE user_id = {u};
         INSERT INTO exports (org_id, subject_user_id, requested_by, kind, format, period_from,
                              period_to, needs_review_count, at)
         VALUES (1, {u}, {u}, 'timesheet', 'docx', '2026-12-01', '2026-12-07', 0, '{NOW}');
         INSERT INTO import_map (org_id, source, kind, external_id, local_id)
         VALUES (1, 'solidtime', 'member', 'member-only-{u}', {u});
         INSERT INTO audit_log (org_id, at, actor_user_id, subject_user_id, subject_kind,
                                subject_id, action, after_json)
         SELECT 1, '{NOW}', {u}, {u}, 'entry', id, 'create', '{{\"d\":\"only-{u}\"}}'
           FROM time_entries WHERE user_id = {u};
         INSERT INTO audit_log (org_id, at, actor_user_id, subject_user_id, subject_kind,
                                subject_id, action, before_json)
         SELECT 1, '{NOW}', NULL, NULL, 'entry', id, 'update', '{{\"d\":\"only-{u}\"}}'
           FROM time_entries WHERE user_id = {u} AND source = 'zone';
         INSERT INTO audit_log (org_id, at, actor_user_id, subject_user_id, subject_kind,
                                subject_id, action, after_json)
         VALUES (1, '{NOW}', {u}, {u}, 'member', {u}, 'update', '{{\"t\":\"only-{u}\"}}');"
    )
}

/// What `actor` did to `other`'s data and to shared data: it belongs to
/// `other` and the organisation.
fn cross_sql(actor: i64, other: i64) -> String {
    format!(
        "UPDATE time_entries SET updated_by = {actor} WHERE user_id = {other} AND source = 'manual';
         INSERT INTO audit_log (org_id, at, actor_user_id, subject_user_id, subject_kind,
                                subject_id, action)
         SELECT 1, '{NOW}', {actor}, {other}, 'entry', id, 'update'
           FROM time_entries WHERE user_id = {other} AND source = 'manual';
         INSERT INTO exports (org_id, subject_user_id, requested_by, kind, format, period_from,
                              period_to, needs_review_count, at)
         VALUES (1, {other}, {actor}, 'timesheet', 'pdf', '2026-11-01', '2026-11-30', 0, '{NOW}');
         UPDATE projects SET created_by = {actor};
         INSERT INTO imports (org_id, kind, started_by, started_at, file_sha256, status)
         VALUES (1, 'solidtime', {actor}, '{NOW}', 'abc', 'done');"
    )
}

async fn seed(app: &App, people: &[i64]) {
    let mut sql = SHARED.to_string();
    for u in people {
        sql.push_str(&seed_sql(*u));
    }
    app.exec(sql).await;
}

async fn report_of(app: &App, uid: i64) -> DeleteReport {
    app.puffin
        .core
        .with_conn(move |c| privacy::count_person_data(c, uid))
        .await
        .unwrap()
}

fn tables(c: &Connection) -> Vec<String> {
    c.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
          ORDER BY name",
    )
    .unwrap()
    .query_map([], |r| r.get(0))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn text(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => "NULL".into(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => format!("'{}'", String::from_utf8_lossy(t)),
        ValueRef::Blob(b) => format!("x{}", b.len()),
    }
}

/// The rows of `table` matching `filter`, as text, sorted.
fn rows(c: &Connection, table: &str, filter: &str) -> Vec<String> {
    let mut stmt = c
        .prepare(&format!("SELECT * FROM \"{table}\" WHERE {filter}"))
        .unwrap();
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

/// The tables and columns whose rows are a person's own (deleted with
/// their data, or their membership and the audit rows about them).
fn own_columns(table: &str) -> Vec<&'static str> {
    PERSON_COLUMNS
        .iter()
        .filter(|(t, _, how)| *t == table && *how != Handling::Actor)
        .map(|(_, c, _)| *c)
        .collect()
}

/// Everything in the database that is not person `u`'s: their rows, the
/// rows inside them (breaks, tags of entries and zones) and the audit rows
/// about them are left out. The account row stays in.
fn everything_but(c: &Connection, u: i64) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for table in tables(c) {
        let mut not_theirs: Vec<String> = own_columns(&table)
            .iter()
            .map(|col| format!("{col} IS NOT {u}"))
            .collect();
        // Rows inside a row of theirs.
        let mut fks = c
            .prepare(&format!("PRAGMA foreign_key_list(\"{table}\")"))
            .unwrap();
        let parents: Vec<(String, String)> = fks
            .query_map([], |r| Ok((r.get::<_, String>(2)?, r.get::<_, String>(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for (parent, from) in parents {
            for col in own_columns(&parent) {
                not_theirs.push(format!(
                    "{from} IS NULL OR {from} NOT IN (SELECT id FROM \"{parent}\" WHERE {col} = {u})"
                ));
            }
        }
        if table == "audit_log" {
            not_theirs.push(format!(
                "NOT (subject_kind = 'entry'
                      AND subject_id IN (SELECT id FROM time_entries WHERE user_id = {u}))"
            ));
        }
        if table == "import_map" {
            not_theirs.push(format!("NOT (kind = 'member' AND local_id = {u})"));
        }
        let filter = if not_theirs.is_empty() {
            "1".to_string()
        } else {
            not_theirs
                .iter()
                .map(|p| format!("({p})"))
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        out.insert(table.clone(), rows(c, &table, &filter));
    }
    out
}

async fn others(app: &App, u: i64) -> BTreeMap<String, Vec<String>> {
    app.puffin
        .core
        .with_conn(move |c| Ok(everything_but(c, u)))
        .await
        .unwrap()
}

/// Every row of the database whose text holds `needle`, as `table: row`.
async fn rows_holding(app: &App, needle: String) -> Vec<String> {
    app.puffin
        .core
        .with_conn(move |c| {
            let mut found = Vec::new();
            for table in tables(c) {
                for row in rows(c, &table, "1") {
                    if row.contains(&needle) {
                        found.push(format!("{table}: {row}"));
                    }
                }
            }
            Ok(found)
        })
        .await
        .unwrap()
}

/// Rows of `u` left in each person column (actor columns aside).
async fn left_of(app: &App, u: i64) -> BTreeMap<String, i64> {
    app.puffin
        .core
        .with_conn(move |c| {
            let mut out = BTreeMap::new();
            for (table, col, how) in PERSON_COLUMNS {
                if *how == Handling::Actor {
                    continue;
                }
                let n: i64 = c.query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE {col} = ?1"),
                    [u],
                    |r| r.get(0),
                )?;
                out.insert(format!("{table}.{col}"), n);
            }
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM import_map WHERE kind = 'member' AND local_id = ?1",
                [u],
                |r| r.get(0),
            )?;
            out.insert("import_map.local_id".into(), n);
            Ok(out)
        })
        .await
        .unwrap()
}

/// What is left of `u` after their data was deleted: the membership and
/// the record of the deletion, nothing else.
fn only_membership_and_record() -> BTreeMap<String, i64> {
    let mut want = BTreeMap::new();
    for (table, col, how) in PERSON_COLUMNS {
        let n = match how {
            Handling::Actor => continue,
            Handling::Member | Handling::Audit => 1,
            Handling::Delete => 0,
        };
        want.insert(format!("{table}.{col}"), n);
    }
    want.insert("import_map.local_id".into(), 0);
    want
}

async fn deletion_records(app: &App, u: i64) -> Vec<(Option<i64>, String)> {
    app.puffin
        .core
        .with_conn(move |c| {
            c.prepare(
                "SELECT actor_user_id, after_json FROM audit_log
                  WHERE subject_kind = 'member' AND subject_id = ?1 AND action = ?2 ORDER BY id",
            )?
            .query_map(rusqlite::params![u, DELETE_ACTION], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect()
        })
        .await
        .unwrap()
}

fn full_report() -> DeleteReport {
    DeleteReport {
        entries: 2,
        breaks: 1,
        absences: 1,
        zones: 1,
        events: 2,
        keys: 1,
        workouts: 1,
        settings: 3,
        exports: 1,
        // Two rows about the entries, one about the settings, one about the
        // zone entry without the subject person.
        audit: 4,
        // The refused stay, the deleted hours and the import link.
        other: 3,
    }
}

// ---------------------------------------------------------------------------
// Deleting one's own data
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_page_says_what_is_stored_and_what_will_be_deleted() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    seed(&app, &[1]).await;
    let res = alice.get("/settings/me/delete").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    // The keeping times, from the code.
    assert!(res.body.contains("90 days"), "{}", res.body);
    assert!(res.body.contains("730 days"), "{}", res.body);
    // Copies taken before an upgrade or a move to an own organisation, on the
    // list and on the warning.
    assert!(
        res.body
            .contains("30 days; the 2 newest copies from before an upgrade are always kept"),
        "{}",
        res.body
    );
    assert!(
        res.body
            .contains("before an administrator moves a person to an organisation of their own"),
        "{}",
        res.body
    );
    assert!(
        res.body.contains(
            "after 30 days, apart from the 2 newest upgrade copies, which are always kept"
        ),
        "{}",
        res.body
    );
    assert!(
        res.body
            .contains("before a person was moved to an organisation of their own"),
        "{}",
        res.body
    );
    assert!(
        res.body.contains("never stores coordinates"),
        "{}",
        res.body
    );
    // What will go, and the name to type.
    assert!(res.body.contains("id=\"counts\""));
    assert!(res.body.contains("Type the user name alice to confirm"));
    assert!(res.body.contains("action=\"/settings/me/delete\""));
    // The Me page links to it.
    let me = alice.get("/settings/me").await;
    assert!(
        me.body.contains("href=\"/settings/me/delete\""),
        "{}",
        me.body
    );

    // And in Norwegian.
    let res = alice
        .send(
            Request::get("/settings/me/delete")
                .header(header::ACCEPT_LANGUAGE, "nb")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert!(res.body.contains("90 dager"), "{}", res.body);
    assert!(
        res.body.contains("flyttet til en egen organisasjon"),
        "{}",
        res.body
    );
    assert!(
        res.body
            .contains("de 2 nyeste kopiene fra før en oppgradering beholdes alltid"),
        "{}",
        res.body
    );
    assert!(
        res.body.contains("lagrer aldri koordinater"),
        "{}",
        res.body
    );
}

#[tokio::test]
async fn delete_my_data_needs_the_name_and_the_password() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    seed(&app, &[1]).await;
    let before = others(&app, 0).await;
    for form in [
        // Nothing typed.
        vec![],
        // The name, no password.
        vec![("confirm", "alice")],
        // The name, a wrong password.
        vec![("confirm", "alice"), ("password", "not-the-password")],
        // The right password, the name not exactly.
        vec![("confirm", "Alice"), ("password", PASSWORD)],
        vec![("confirm", "bob"), ("password", PASSWORD)],
    ] {
        let res = alice.post("/settings/me/delete", &form).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{form:?}");
        assert!(res.body.contains("field-error"), "{form:?}: {}", res.body);
    }
    // Nothing changed anywhere.
    assert_eq!(others(&app, 0).await, before);
    assert_eq!(report_of(&app, 1).await, full_report());
}

#[tokio::test]
async fn delete_my_data_removes_everything_and_nothing_of_anyone_else() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let bob = add_user(&app, "bob", "editor").await;
    seed(&app, &[1, bob]).await;
    app.exec(cross_sql(1, bob)).await;
    assert_eq!(report_of(&app, 1).await, full_report());
    let bobs_before = report_of(&app, bob).await;
    let rest_before = others(&app, 1).await;

    let res = alice
        .post(
            "/settings/me/delete",
            &[("confirm", "alice"), ("password", PASSWORD)],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/settings/me");

    // Nothing of alice's is left: no row in a table of hers, and no copy of
    // her text anywhere in the database.
    assert_eq!(left_of(&app, 1).await, only_membership_and_record());
    assert_eq!(report_of(&app, 1).await, DeleteReport::default());
    assert_eq!(
        rows_holding(&app, "only-1".into()).await,
        Vec::<String>::new()
    );
    let workout_project: Option<i64> = app
        .puffin
        .core
        .with_conn(|c| {
            c.query_row(
                "SELECT workout_project_id FROM members WHERE user_id = 1",
                [],
                |r| r.get(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(workout_project, None);

    // Everything else is as it was, bob's data and what alice did to it
    // included; her account too.
    assert_eq!(others(&app, 1).await, rest_before);
    assert_eq!(report_of(&app, bob).await, bobs_before);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE updated_by = 1")
            .await,
        1
    );

    // One record of the deletion: who and how many, not what.
    let records = deletion_records(&app, 1).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, Some(1));
    let counts: serde_json::Value = serde_json::from_str(&records[0].1).unwrap();
    assert_eq!(counts["entries"], 2);
    assert_eq!(counts["events"], 2);
    assert_eq!(counts["audit"], 4);

    // She can still sign in and use the app.
    assert_eq!(alice.get("/").await.status, StatusCode::OK);
    let page = alice.get("/settings/me/delete").await;
    assert!(
        page.body.contains("There is no data to delete."),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn a_viewer_can_delete_their_own_data() {
    let app = app().await;
    let mut vera = Web::new(&app, "vera", "viewer").await;
    seed(&app, &[1]).await;
    let res = vera
        .post(
            "/settings/me/delete",
            &[("confirm", "vera"), ("password", PASSWORD)],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(left_of(&app, 1).await, only_membership_and_record());
}

#[tokio::test]
async fn deleting_again_keeps_the_earlier_records() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    seed(&app, &[1]).await;
    let form = [("confirm", "alice"), ("password", PASSWORD)];
    assert_eq!(
        alice.post("/settings/me/delete", &form).await.status,
        StatusCode::SEE_OTHER
    );
    app.exec(
        "INSERT INTO absences (org_id, user_id, day, kind, minutes) VALUES (1, 1, '2026-12-08', 'sickness', 60);"
            .into(),
    )
    .await;
    assert_eq!(
        alice.post("/settings/me/delete", &form).await.status,
        StatusCode::SEE_OTHER
    );
    let records = deletion_records(&app, 1).await;
    assert_eq!(records.len(), 2);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM absences WHERE user_id = 1")
            .await,
        0
    );
}

#[tokio::test]
async fn a_cross_site_post_deletes_nothing() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    seed(&app, &[1]).await;
    let body = "confirm=alice&password=Puffin-Test-Pass-2026%21";
    let req = Request::post("/settings/me/delete")
        .header(header::ORIGIN, "https://elsewhere.example")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let res = alice.send(req).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    assert_eq!(report_of(&app, 1).await, full_report());
    // The same post from the app's own page goes through.
    let req = Request::post("/settings/me/delete")
        .header(header::ORIGIN, format!("http://{HOST}"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    assert_eq!(alice.send(req).await.status, StatusCode::SEE_OTHER);
}

/// Every file under `dir` whose bytes hold `needle`.
fn files_holding(dir: &std::path::Path, needle: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_holding(&path, needle));
        } else if let Ok(bytes) = std::fs::read(&path)
            && bytes.windows(needle.len()).any(|w| w == needle)
        {
            found.push(path.display().to_string());
        }
    }
    found
}

#[tokio::test]
async fn deleted_data_leaves_no_copy_in_the_files() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    seed(&app, &[1]).await;
    // Many rows with the marker, written through to the database file.
    let mut sql = String::new();
    for i in 0..40 {
        sql.push_str(&format!(
            "INSERT INTO time_entries (org_id, user_id, description, start_at, end_at, source)
             VALUES (1, 1, 'zq-marker-only-1 {i}', '2026-11-{d:02}T08:00:00Z',
                     '2026-11-{d:02}T09:00:00Z', 'manual');",
            d = i % 28 + 1
        ));
    }
    sql.push_str("PRAGMA wal_checkpoint(TRUNCATE);");
    app.exec(sql).await;
    let marker = b"zq-marker-only-1";
    assert!(!files_holding(&app.dir, marker).is_empty());

    let res = alice
        .post(
            "/settings/me/delete",
            &[("confirm", "alice"), ("password", PASSWORD)],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // Neither the database file nor its log holds a byte of it.
    assert_eq!(files_holding(&app.dir, marker), Vec::<String>::new());
}

#[tokio::test]
async fn a_key_made_just_before_is_not_shown_after() {
    let app = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice.post("/settings/keys", &[("kind", "zone")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    // Deleted before the Keys page showed it.
    let res = alice
        .post(
            "/settings/me/delete",
            &[("confirm", "alice"), ("password", PASSWORD)],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let page = alice.get("/settings/keys").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("pfh_"), "{}", page.body);
}

// ---------------------------------------------------------------------------
// An administrator, and others
// ---------------------------------------------------------------------------

#[tokio::test]
async fn admin_can_delete_member_data() {
    let app = app().await;
    let mut admin = Web::new(&app, "ada", "admin").await;
    let alice = add_user(&app, "alice", "editor").await;
    seed(&app, &[1, alice]).await;
    let rest_before = others(&app, alice).await;

    // The person page links to it; the page names her and what will go.
    let person = admin.get(&format!("/settings/org/people/{alice}")).await;
    let link = format!("href=\"/settings/org/people/{alice}/delete-data\"");
    assert!(person.body.contains(&link), "{}", person.body);
    let page = admin
        .get(&format!("/settings/org/people/{alice}/delete-data"))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Type the user name alice to confirm"));

    // The administrator's own password, the person's name.
    let path = format!("/settings/org/people/{alice}/delete-data");
    let wrong = admin
        .post(&path, &[("confirm", "ada"), ("password", PASSWORD)])
        .await;
    assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(report_of(&app, alice).await, full_report());
    let res = admin
        .post(&path, &[("confirm", "alice"), ("password", PASSWORD)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/settings/org");

    assert_eq!(left_of(&app, alice).await, only_membership_and_record());
    assert_eq!(others(&app, alice).await, rest_before);
    let records = deletion_records(&app, alice).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, Some(1), "the administrator deleted it");
}

#[tokio::test]
async fn member_cannot_delete_others() {
    let app = app().await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let alice = add_user(&app, "alice", "admin").await;
    seed(&app, &[alice]).await;
    let path = format!("/settings/org/people/{alice}/delete-data");
    assert_eq!(bob.get(&path).await.status, StatusCode::FORBIDDEN);
    let res = bob
        .post(&path, &[("confirm", "alice"), ("password", PASSWORD)])
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    // Their own page only ever deletes their own data.
    let res = bob
        .post(
            "/settings/me/delete",
            &[
                ("confirm", "alice"),
                ("password", PASSWORD),
                ("user", "2"),
                ("id", "2"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(report_of(&app, alice).await, full_report());
    // An unknown person.
    let mut ada = Web::new(&app, "ada", "admin").await;
    assert_eq!(
        ada.get("/settings/org/people/999/delete-data").await.status,
        StatusCode::NOT_FOUND
    );
}

// ---------------------------------------------------------------------------
// Deleting the account
// ---------------------------------------------------------------------------

#[tokio::test]
async fn deleting_kit_user_cascades() {
    let app = app().await;
    let mut admin = Web::new(&app, "ada", "admin").await;
    let alice = add_user(&app, "alice", "editor").await;
    seed(&app, &[1, alice]).await;
    app.exec(cross_sql(alice, 1)).await;
    // The app names the person in every audit row about their data (the
    // seed's row without one tests the data deletion's second net); the
    // account's foreign keys go by that name.
    app.exec(
        "DELETE FROM audit_log WHERE subject_user_id IS NULL AND subject_kind = 'entry';".into(),
    )
    .await;
    let admins_before = report_of(&app, 1).await;

    let res = admin
        .post(&format!("/settings/users/{alice}/delete"), &[])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM users WHERE username = 'alice'")
            .await,
        0
    );

    // No column anywhere refers to her any more, and her import link is gone.
    let refs = app
        .puffin
        .core
        .with_conn(move |c| {
            let mut found = Vec::new();
            for table in tables(c) {
                let cols: Vec<String> = c
                    .prepare(&format!("PRAGMA foreign_key_list(\"{table}\")"))?
                    .query_map([], |r| Ok((r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
                    .into_iter()
                    .filter(|(parent, _)| parent == "users")
                    .map(|(_, col)| col)
                    .collect();
                for col in cols {
                    let n: i64 = c.query_row(
                        &format!("SELECT COUNT(*) FROM \"{table}\" WHERE {col} = ?1"),
                        [alice],
                        |r| r.get(0),
                    )?;
                    if n > 0 {
                        found.push(format!("{table}.{col}: {n}"));
                    }
                }
            }
            Ok(found)
        })
        .await
        .unwrap();
    assert_eq!(refs, Vec::<String>::new());
    assert_eq!(
        app.count("SELECT COUNT(*) FROM import_map WHERE kind = 'member'")
            .await,
        1
    );
    assert_eq!(
        rows_holding(&app, format!("only-{alice}")).await,
        Vec::<String>::new()
    );
    // The administrator's own data is all there.
    assert_eq!(report_of(&app, 1).await, admins_before);
}

// ---------------------------------------------------------------------------
// The clean-up
// ---------------------------------------------------------------------------

fn ago(days: i64) -> String {
    ts(now() - SignedDuration::from_hours(days * 24))
}

async fn prune(app: &App) -> PruneReport {
    app.puffin
        .core
        .with_conn(|c| privacy::prune(c, now()))
        .await
        .unwrap()
}

#[tokio::test]
async fn prune_drops_old_zone_events() {
    let app = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let mut sql = format!(
        "INSERT INTO members (user_id, org_id) VALUES ({alice}, 1);
         INSERT INTO zones (org_id, user_id, public_id, name)
         VALUES (1, {alice}, 'pz_prune000000001', 'Site');"
    );
    // 91 days: gone. 89 days, ten days (just past the reconciler's
    // look-back) and an hour: kept.
    for (i, days) in [91, 89, 10, 0].into_iter().enumerate() {
        sql.push_str(&format!(
            "INSERT INTO zone_events (zone_id, user_id, kind, occurred_at, received_at, outcome)
             VALUES (1, {alice}, 'enter', '{at}', '{at}', 'recorded');
             INSERT INTO zone_events (zone_id, user_id, kind, occurred_at, received_at, event_id,
                                      outcome)
             VALUES (1, {alice}, 'leave', '{at}', '{at}', 'x{i}', 'too_old');",
            at = ago(days),
        ));
    }
    // Refused stays and deleted hours: the latest of their times decides.
    sql.push_str(&format!(
        "INSERT INTO zone_refusals (zone_id, user_id, zone_start_at, created_at)
         VALUES (1, {alice}, '{a91}', '{a91}'), (1, {alice}, '{a92}', '{a89}');
         INSERT INTO zone_tombstones (zone_id, user_id, zone_start_at, from_at, zone_end_at, created_at)
         VALUES (1, {alice}, '{a92}', '{a92}', '{a91}', '{a91}'),
                (1, {alice}, '{a92}', '{a92}', '{a91}', '{a89}'),
                (1, {alice}, '{a92}', '{a92}', NULL, '{a91}');
         INSERT INTO exports (org_id, subject_user_id, kind, format, period_from, period_to,
                              needs_review_count, at)
         VALUES (1, {alice}, 'timesheet', 'docx', '2024-01-01', '2024-01-31', 0, '{a731}'),
                (1, {alice}, 'timesheet', 'docx', '2025-01-01', '2025-01-31', 0, '{a729}');",
        a92 = ago(92),
        a91 = ago(91),
        a89 = ago(89),
        a731 = ago(731),
        a729 = ago(729),
    ));
    app.exec(sql).await;

    assert_eq!(
        prune(&app).await,
        PruneReport {
            zone_events: 2,
            zone_refusals: 1,
            zone_tombstones: 2,
            exports: 1,
            backups: 0,
        }
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM zone_events").await,
        6,
        "89 days, 10 days and today stay"
    );
    let oldest: String = app
        .puffin
        .core
        .with_conn(|c| c.query_row("SELECT MIN(occurred_at) FROM zone_events", [], |r| r.get(0)))
        .await
        .unwrap();
    assert_eq!(oldest, ago(89));
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_refusals").await, 1);
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_tombstones").await, 1);
    assert_eq!(app.count("SELECT COUNT(*) FROM exports").await, 1);
    // Nothing more the second time.
    assert_eq!(prune(&app).await, PruneReport::default());
}

#[test]
fn keeping_times_leave_the_reconciler_its_events() {
    use punctual_puffin::zones::machine::LOOKBACK;
    assert!(privacy::ZONE_EVENTS_KEPT > LOOKBACK);
    assert!(privacy::ZONE_NOTES_KEPT > LOOKBACK);
    assert_eq!(privacy::zone_event_days(), 90);
    assert_eq!(privacy::export_days(), 730);
    assert_eq!(privacy::backup_days(), 30);
}

#[tokio::test]
async fn nightly_clean_up_drops_old_copies_but_keeps_the_two_newest() {
    let app = app().await;
    let dir = app.dir.join("backups");
    std::fs::create_dir_all(&dir).unwrap();
    let stamp = |days: i64| (now() - SignedDuration::from_hours(days * 24)).as_second();
    let names = [
        // The two newest stay even when old.
        format!("puffin-before-0005_privacy-{}.db", stamp(40)),
        format!("puffin-before-0004_clients_tags-{}-2.db", stamp(45)),
        // Younger than 30 days would stay; these are older and go.
        format!("puffin-before-0003_followups-{}.db", stamp(50)),
        format!("puffin-before-kit-0004_sealed_secrets-{}.db", stamp(60)),
    ];
    for name in &names {
        std::fs::write(dir.join(name), b"copy").unwrap();
    }
    std::fs::write(dir.join(format!("{}.plaintext-secrets", names[3])), b"note").unwrap();
    // Not the kit's copies: left alone, whatever their names.
    let others = [
        "puffin-before-.db",
        "puffin-before-0001-abc.db",
        "manual.sqlite",
        "other-before-0001_x-1000.db",
    ];
    for name in others {
        std::fs::write(dir.join(name), b"x").unwrap();
    }

    let data_dir = app.dir.clone();
    let report = app
        .puffin
        .core
        .with_conn(move |c| privacy::nightly(c, &data_dir, now()))
        .await
        .unwrap();
    assert_eq!(report.backups, 2);
    let mut left: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().into_string().unwrap())
        .collect();
    left.sort();
    let mut want: Vec<String> = names[..2].to_vec();
    want.extend(others.iter().map(|s| s.to_string()));
    want.sort();
    assert_eq!(left, want);

    // A newer copy: the oldest of the three is no longer among the two
    // newest, and goes.
    std::fs::write(
        dir.join(format!(
            "puffin-before-0002_zone_reconcile-{}.db",
            stamp(29)
        )),
        b"copy",
    )
    .unwrap();
    assert_eq!(privacy::prune_backups(&dir, "puffin-before-", now()), 1);
    assert!(!dir.join(&names[1]).exists());
    assert!(dir.join(&names[0]).exists());
}

#[tokio::test]
async fn a_split_copy_is_not_one_of_the_copies_that_are_always_kept() {
    let app = app().await;
    let dir = app.dir.join("backups");
    std::fs::create_dir_all(&dir).unwrap();
    let stamp = |days: i64| (now() - SignedDuration::from_hours(days * 24)).as_second();
    let upgrades = [
        // The two newest upgrade copies stay even when old.
        format!("puffin-before-0007_orgs-{}.db", stamp(40)),
        format!("puffin-before-0006_x-{}.db", stamp(45)),
        // The third goes.
        format!("puffin-before-0005_privacy-{}.db", stamp(50)),
    ];
    let young_split = format!("puffin-before-split-{}.db", stamp(10));
    let old_split = format!("puffin-before-split-{}-2.db", stamp(35));
    for name in upgrades.iter().chain([&young_split, &old_split]) {
        std::fs::write(dir.join(name), b"copy").unwrap();
    }
    std::fs::write(dir.join(format!("{old_split}.plaintext-secrets")), b"note").unwrap();

    // The young split copy is newer than every upgrade copy, but takes none of
    // their places; the old one follows the 30 days.
    assert_eq!(privacy::prune_backups(&dir, "puffin-before-", now()), 2);
    for name in [&upgrades[0], &upgrades[1], &young_split] {
        assert!(dir.join(name).exists(), "{name}");
    }
    for name in [&upgrades[2], &old_split] {
        assert!(!dir.join(name).exists(), "{name}");
    }
    assert!(!dir.join(format!("{old_split}.plaintext-secrets")).exists());
}

// ---------------------------------------------------------------------------
// The schema
// ---------------------------------------------------------------------------

fn no_fixups(_: &mut Connection) -> Result<(), MigrationError> {
    Ok(())
}

fn none() -> Vec<(String, String)> {
    Vec::new()
}

fn all_but_this_one() -> Vec<(String, String)> {
    (MIGRATIONS.migrations)()
        .into_iter()
        .filter(|(name, _)| name != "0005_privacy.sql")
        .collect()
}

static KIT_ONLY: MigrationSet = MigrationSet {
    core: migrate::CORE,
    adopt_core: None,
    migrations: none,
    fk_off_marker: "-- pf:foreign_keys=off",
    baseline: None,
    after: no_fixups,
};

static BEFORE_PRIVACY: MigrationSet = MigrationSet {
    core: migrate::CORE,
    adopt_core: None,
    migrations: all_but_this_one,
    fk_off_marker: "-- pf:foreign_keys=off",
    baseline: None,
    after: no_fixups,
};

fn open() -> Connection {
    let c = Connection::open_in_memory().unwrap();
    c.pragma_update(None, "foreign_keys", true).unwrap();
    c
}

fn schema(c: &Connection) -> Vec<(String, String, Option<String>)> {
    c.prepare(
        "SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'
          ORDER BY type, name",
    )
    .unwrap()
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// Every column of Puffin's own tables that holds a user id, or is named
/// like one, is decided on in `privacy::PERSON_COLUMNS` (or recorded as
/// something else in `privacy::NOT_A_PERSON`), so a new one cannot escape
/// deletion unnoticed.
#[test]
fn every_column_with_a_person_is_decided() {
    let mut kit = open();
    apply_migrations_with(&mut kit, &KIT_ONLY).unwrap();
    let kit_tables: BTreeSet<String> = tables(&kit).into_iter().collect();
    let mut db = open();
    apply_migrations_with(&mut db, &MIGRATIONS).unwrap();

    let mut found = BTreeSet::new();
    for table in tables(&db) {
        if kit_tables.contains(&table) {
            continue;
        }
        let fks: Vec<(String, String)> = db
            .prepare(&format!("PRAGMA foreign_key_list(\"{table}\")"))
            .unwrap()
            .query_map([], |r| Ok((r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for (parent, col) in fks {
            if parent == "users" {
                found.insert((table.clone(), col));
            }
        }
        // A user id without a foreign key would be missed above: every name
        // that could hold one counts.
        let cols: Vec<String> = db
            .prepare(&format!("PRAGMA table_info(\"{table}\")"))
            .unwrap()
            .query_map([], |r| r.get(1))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for col in cols {
            let lower = col.to_ascii_lowercase();
            let named = lower.ends_with("_by")
                || ["user", "person", "member", "owner"]
                    .iter()
                    .any(|w| lower.contains(w));
            if named {
                found.insert((table.clone(), col));
            }
        }
    }
    let listed: BTreeSet<(String, String)> = PERSON_COLUMNS
        .iter()
        .map(|(t, c, _)| ((*t).to_string(), (*c).to_string()))
        .chain(
            NOT_A_PERSON
                .iter()
                .map(|(t, c, _)| ((*t).to_string(), (*c).to_string())),
        )
        .collect();
    assert_eq!(
        found, listed,
        "decide on each new column with a user id in privacy::PERSON_COLUMNS \
         (or record it in privacy::NOT_A_PERSON)"
    );
}

#[test]
fn upgrading_adds_the_import_link_clean_up() {
    let mut old = open();
    apply_migrations_with(&mut old, &BEFORE_PRIVACY).unwrap();
    old.execute_batch(
        "INSERT INTO users (username, password_hash, role) VALUES ('alice', 'x', 'editor');
         INSERT INTO users (username, password_hash, role) VALUES ('bob', 'x', 'editor');
         INSERT INTO import_map (org_id, source, kind, external_id, local_id)
         VALUES (1, 'solidtime', 'member', 'm-a', 1), (1, 'solidtime', 'member', 'm-b', 2),
                (1, 'solidtime', 'project', 'p-1', 1);",
    )
    .unwrap();
    let applied = apply_migrations_with(&mut old, &MIGRATIONS).unwrap();
    assert_eq!(applied, vec!["0005_privacy.sql".to_string()]);
    let mut fresh = open();
    apply_migrations_with(&mut fresh, &MIGRATIONS).unwrap();
    assert_eq!(schema(&old), schema(&fresh));

    old.execute("DELETE FROM users WHERE id = 1", []).unwrap();
    let left: Vec<String> = old
        .prepare("SELECT external_id FROM import_map ORDER BY external_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    // Alice's member link went with her; bob's, and a project that happens
    // to have her id, stay.
    assert_eq!(left, vec!["m-b".to_string(), "p-1".to_string()]);
}

/// A later kit migration that rebuilds `users` drops its triggers; every
/// start puts the import-link trigger back.
#[test]
fn a_start_puts_back_a_dropped_import_link_trigger() {
    let mut db = open();
    apply_migrations_with(&mut db, &MIGRATIONS).unwrap();
    db.execute_batch("DROP TRIGGER users_delete_import_links;")
        .unwrap();
    assert!(
        apply_migrations_with(&mut db, &MIGRATIONS)
            .unwrap()
            .is_empty()
    );
    let triggers: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
              WHERE type = 'trigger' AND name = 'users_delete_import_links'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(triggers, 1);
    db.execute_batch(
        "INSERT INTO users (username, password_hash, role) VALUES ('alice', 'x', 'editor');
         INSERT INTO import_map (org_id, source, kind, external_id, local_id)
         VALUES (1, 'solidtime', 'member', 'm-a', 1);
         DELETE FROM users WHERE id = 1;",
    )
    .unwrap();
    let links: i64 = db
        .query_row("SELECT COUNT(*) FROM import_map", [], |r| r.get(0))
        .unwrap();
    assert_eq!(links, 0);
}
