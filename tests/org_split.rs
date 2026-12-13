//! "Move to own organisation": the split model (`org_split::plan`, `apply`,
//! `mismatches`) on synthetic data.
//!
//! The fixture is one organisation with two people. Praksis (Kunde A) is
//! used by both, Kurs (Kunde B) only by bob, Trening only by alice, Annet by
//! nobody and Kunde C has no project. The tag `hjemme` is used by both,
//! `kveld` only by bob's zone and `ubrukt` by nobody.

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, add_user};
use jiff::Timestamp;
use punctual_puffin::audit::Actor;
use punctual_puffin::clock::ManualClock;
use punctual_puffin::db::MIGRATIONS;
use punctual_puffin::hooks::keys::{self, HookKind};
use punctual_puffin::import::solidtime::{SClient, SEntry, SMember, SProject, STag};
use punctual_puffin::import::{self, Bundle, ImportError, Mapping};
use punctual_puffin::org;
use punctual_puffin::org_split::{self, Blocker, Named, SplitError, SplitPlan, SplitReport};
use punctual_puffin::workouts::{self, Origin, WorkoutIn};
use punctual_puffin::zones::ticker;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, params};
use vole_kit::db::migrate::{self, MigrationError, MigrationSet, apply_migrations_with};

fn utc(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Thursday 2026-12-10, 12:00 in Oslo.
fn now() -> Timestamp {
    utc("2026-12-10T11:00:00Z")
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

struct Ids {
    alice: i64,
    bob: i64,
}

// Fixed ids of the fixture's rows.
const PRAKSIS: i64 = 1;
const KURS: i64 = 2;
const TRENING: i64 = 3;
const ANNET: i64 = 4;
const KUNDE_A: i64 = 1;
const KUNDE_B: i64 = 2;
const KUNDE_C: i64 = 3;
const HJEMME: i64 = 1;
const KVELD: i64 = 2;
const UBRUKT: i64 = 3;
const BOB_ZONE: i64 = 1;
const ALICE_ZONE: i64 = 2;
const E_ALICE: i64 = 101;
const E_BOB_MEETING: i64 = 201;
const E_BOB_COURSE: i64 = 202;
const E_BOB_ZONE: i64 = 203;
const E_BOB_IMPORT: i64 = 204;
const E_BOB_WORKOUT: i64 = 205;

async fn fixture(app: &App) -> Ids {
    let alice = add_user(app, "alice", "admin").await;
    let bob = add_user(app, "bob", "editor").await;
    app.exec(format!(
        "
        INSERT INTO members (user_id, org_id) VALUES ({alice}, 1), ({bob}, 1);
        INSERT INTO clients (id, org_id, name) VALUES
            (1, 1, 'Kunde A'), (2, 1, 'Kunde B'), (3, 1, 'Kunde C');
        INSERT INTO projects (id, org_id, client_id, name, color, counts_toward_target, archived,
                              billable_default, billable_rate_cents, estimated_s, created_by,
                              created_at)
        VALUES
            (1, 1, 1, 'Praksis', 'green', 1, 0, 1, 50000, 36000, {alice}, '2026-10-01T08:00:00Z'),
            (2, 1, 2, 'Kurs', 'blue', 0, 1, 0, NULL, NULL, {bob}, '2026-10-02T08:00:00Z'),
            (3, 1, NULL, 'Trening', 'red', 0, 0, 0, NULL, NULL, {alice}, '2026-10-03T08:00:00Z'),
            (4, 1, NULL, 'Annet', 'slate', 1, 0, 0, NULL, NULL, NULL, '2026-10-04T08:00:00Z');
        INSERT INTO tasks (id, project_id, name, done) VALUES
            (1, 1, 'Oppgave 1', 0), (2, 1, 'Oppgave 2', 1), (3, 2, 'Oppgave 3', 0);
        INSERT INTO tags (id, org_id, name) VALUES
            (1, 1, 'hjemme'), (2, 1, 'kveld'), (3, 1, 'ubrukt');
        UPDATE members SET workout_project_id = 1 WHERE user_id = {bob};
        UPDATE members SET workout_project_id = 3 WHERE user_id = {alice};
        INSERT INTO pinned_projects (user_id, project_id, position) VALUES
            ({bob}, 1, 2), ({alice}, 3, 0), ({alice}, 1, 1);
        INSERT INTO member_targets (user_id, valid_from, weekly_target_min) VALUES
            ({bob}, '2026-11-02', 2250), ({alice}, '2026-11-02', 1800);
        INSERT INTO member_vacation (user_id, year, days) VALUES ({bob}, 2026, 20);
        INSERT INTO zones (id, org_id, user_id, public_id, name, project_id) VALUES
            (1, 1, {bob}, 'pz_bobwork00000000001', 'Jobb', 1),
            (2, 1, {alice}, 'pz_alicework000000001', 'Kontor', 3);
        INSERT INTO zone_tags (zone_id, tag_id) VALUES (1, 1), (1, 2);

        INSERT INTO time_entries (id, org_id, user_id, project_id, task_id, description, start_at,
                                  end_at, source, status, review_reason, locked)
        VALUES
            (101, 1, {alice}, 1, NULL, 'Alice på Praksis', '2026-12-07T07:00:00Z',
             '2026-12-07T15:00:00Z', 'manual', 'ok', NULL, 0),
            (102, 1, {alice}, 3, NULL, 'Alice trener', '2026-12-08T16:00:00Z',
             '2026-12-08T17:00:00Z', 'manual', 'ok', NULL, 0),
            (201, 1, {bob}, 1, 1, 'Møte', '2026-12-07T07:00:00Z',
             '2026-12-07T11:00:00Z', 'manual', 'ok', NULL, 0),
            (202, 1, {bob}, 2, 3, 'Kurs, dag 1', '2026-12-08T07:00:00Z',
             '2026-12-08T15:30:00Z', 'manual', 'needs_review', 'edited_by_other', 1);
        INSERT INTO time_entries (id, org_id, user_id, project_id, description, start_at, end_at,
                                  source, zone_id, zone_start_at)
        VALUES (203, 1, {bob}, 1, '', '2026-12-09T07:00:00Z', '2026-12-09T15:00:00Z', 'zone', 1,
                '2026-12-09T07:00:00Z');
        INSERT INTO time_entries (id, org_id, user_id, project_id, description, start_at, end_at,
                                  source, external_source, external_id)
        VALUES (204, 1, {bob}, 1, 'Fra solidtime', '2026-12-04T07:00:00Z', '2026-12-04T15:00:00Z',
                'import', 'solidtime', 'e-204');
        INSERT INTO time_entries (id, org_id, user_id, project_id, description, start_at, end_at,
                                  source)
        VALUES (205, 1, {bob}, 1, 'Testløp', '2026-12-03T17:00:00Z', '2026-12-03T17:30:00Z',
                'workout');
        INSERT INTO entry_tags (entry_id, tag_id) VALUES (101, 1), (201, 1), (202, 2);
        INSERT INTO breaks (entry_id, minutes) VALUES (201, 15);
        INSERT INTO breaks (entry_id, start_at, end_at)
        VALUES (202, '2026-12-08T11:00:00Z', '2026-12-08T11:30:00Z');
        INSERT INTO workouts (user_id, origin, dedupe_key, external_id, start_at, duration_s,
                              activity_type, name, entry_id, first_seen_at, last_seen_at)
        VALUES ({bob}, 'garmin', 'garmin:1000000001', '1000000001', '2026-12-03T17:00:00Z', 1800,
                'running', 'Testløp', 205, '2026-12-03T18:00:00Z', '2026-12-03T18:00:00Z');

        INSERT INTO absences (org_id, user_id, day, kind, full_day)
        VALUES (1, {alice}, '2026-12-02', 'holiday', 1), (1, {bob}, '2026-12-01', 'sickness', 1);
        INSERT INTO exports (org_id, subject_user_id, requested_by, kind, format, period_from,
                             period_to, needs_review_count, at)
        VALUES (1, {bob}, {alice}, 'timesheet', 'csv', '2026-12-01', '2026-12-07', 1,
                '2026-12-08T10:00:00Z'),
               (1, {alice}, {alice}, 'report', 'pdf', '2026-12-01', '2026-12-07', 0,
                '2026-12-08T10:00:00Z');
        INSERT INTO hook_keys (user_id, kind, label, key_hash, key_prefix)
        VALUES ({bob}, 'zone', 'Telefon', 'hash-bob-zone', 'pfh_bz'),
               ({alice}, 'zone', 'Telefon', 'hash-alice-zone', 'pfh_az');
        INSERT INTO zone_events (zone_id, user_id, key_id, kind, occurred_at, received_at,
                                 event_id, outcome)
        VALUES (1, {bob}, 1, 'enter', '2026-12-09T07:00:00Z', '2026-12-09T07:00:01Z', 'ev1',
                'recorded');
        INSERT INTO zone_refusals (zone_id, user_id, zone_start_at, created_at, seen_at)
        VALUES (1, {bob}, '2026-12-05T07:00:00Z', '2026-12-05T08:00:00Z', NULL);
        INSERT INTO zone_tombstones (zone_id, user_id, zone_start_at, from_at, zone_end_at,
                                     created_at)
        VALUES (1, {bob}, '2026-12-06T07:00:00Z', '2026-12-06T07:00:00Z', '2026-12-06T09:00:00Z',
                '2026-12-06T10:00:00Z');

        INSERT INTO import_map (org_id, source, kind, external_id, local_id) VALUES
            (1, 'solidtime', 'member', 'm-bob', {bob}),
            (1, 'solidtime', 'member', 'm-alice', {alice}),
            (1, 'solidtime', 'client', 'c-a', 1),
            (1, 'solidtime', 'client', 'c-b', 2),
            (1, 'solidtime', 'project', 'p-praksis', 1),
            (1, 'solidtime', 'project', 'p-kurs', 2),
            (1, 'solidtime', 'project', 'p-trening', 3),
            (1, 'solidtime', 'tag', 'tg-hjemme', 1),
            (1, 'solidtime', 'tag', 'tg-kveld', 2),
            (1, 'solidtime', 'task', 't-1', 1),
            (1, 'solidtime', 'task', 't-3', 3);
        INSERT INTO imports (org_id, kind, started_by, started_at, finished_at, file_sha256, status)
        VALUES (1, 'solidtime', {alice}, '2026-12-05T08:00:00Z', '2026-12-05T08:00:01Z', 'abc',
                'done');
        INSERT INTO import_tombstones (org_id, source, external_id, deleted_at)
        VALUES (1, 'solidtime', 'gone-1', '2026-12-05T00:00:00Z');

        INSERT INTO audit_log (org_id, at, actor_user_id, subject_user_id, subject_kind,
                               subject_id, action)
        VALUES
            (1, '2026-12-07T12:00:00Z', {bob}, {bob}, 'entry', 201, 'create'),
            (1, '2026-12-08T12:00:00Z', {alice}, {bob}, 'entry', 202, 'update'),
            (1, '2026-12-07T12:00:00Z', {alice}, {alice}, 'entry', 101, 'create'),
            (1, '2026-12-01T12:00:00Z', {alice}, NULL, 'project', 1, 'update'),
            (1, '2026-12-01T12:00:00Z', {alice}, NULL, 'project', 2, 'update'),
            (1, '2026-12-01T12:00:00Z', {alice}, NULL, 'client', 1, 'update'),
            (1, '2026-12-01T12:00:00Z', {alice}, NULL, 'client', 2, 'update'),
            (1, '2026-12-01T12:00:00Z', {alice}, NULL, 'tag', 1, 'update'),
            (1, '2026-12-01T12:00:00Z', {alice}, NULL, 'tag', 2, 'update'),
            (1, '2026-12-01T12:00:00Z', {alice}, {bob}, 'member', {bob}, 'update');
        "
    ))
    .await;
    Ids { alice, bob }
}

fn named(v: &[Named]) -> Vec<&str> {
    v.iter().map(|n| n.name.as_str()).collect()
}

async fn plan_of(app: &App, user: i64) -> Option<SplitPlan> {
    db(app, move |c| org_split::plan(c, user)).await
}

async fn split(
    app: &App,
    actor: i64,
    user: i64,
    name: &'static str,
) -> Result<SplitReport, SplitError> {
    db(app, move |c| {
        Ok(org_split::apply(c, now(), Actor::User(actor), user, name))
    })
    .await
}

/// Splits bob off and returns the new organisation's id.
async fn split_bob(app: &App, ids: &Ids) -> i64 {
    split(app, ids.alice, ids.bob, "Bobs org")
        .await
        .unwrap()
        .new_org_id
}

async fn mismatches_of(app: &App) -> Vec<String> {
    db(app, |c| org_split::mismatches(c)).await
}

async fn ints(app: &App, sql: String) -> Vec<i64> {
    db(app, move |c| {
        c.prepare(&sql)?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()
    })
    .await
}

async fn strings(app: &App, sql: String) -> Vec<String> {
    db(app, move |c| {
        c.prepare(&sql)?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()
    })
    .await
}

async fn one(app: &App, sql: String) -> i64 {
    ints(app, sql).await.first().copied().expect("one row")
}

/// The org of every row of `table` called `name`, sorted.
async fn org_of(app: &App, table: &str, name: &str) -> Vec<i64> {
    ints(
        app,
        format!("SELECT org_id FROM {table} WHERE name = '{name}' ORDER BY org_id"),
    )
    .await
}

/// The id of the project `name` in organisation `org`.
async fn project_in(app: &App, name: &str, org: i64) -> i64 {
    one(
        app,
        format!("SELECT id FROM projects WHERE name = '{name}' AND org_id = {org}"),
    )
    .await
}

async fn tag_in(app: &App, name: &str, org: i64) -> i64 {
    one(
        app,
        format!("SELECT id FROM tags WHERE name = '{name}' AND org_id = {org}"),
    )
    .await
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

/// Every row of every table, as text: what a split that changes nothing
/// leaves exactly as it was.
async fn fingerprint(app: &App) -> Vec<String> {
    db(app, |c| {
        let tables: Vec<String> = c
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                  ORDER BY name",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = Vec::new();
        for table in tables {
            let mut stmt = c.prepare(&format!("SELECT * FROM \"{table}\""))?;
            let n = stmt.column_count();
            let mut rows: Vec<String> = stmt
                .query_map([], |r| {
                    Ok((0..n)
                        .map(|i| text(r.get_ref(i).unwrap()))
                        .collect::<Vec<_>>()
                        .join("|"))
                })?
                .collect::<rusqlite::Result<_>>()?;
            rows.sort();
            out.push(format!("{table}: {}", rows.join(" ; ")));
        }
        Ok(out)
    })
    .await
}

/// Everything about the hours that a split must not touch.
async fn times(app: &App) -> Vec<String> {
    strings(
        app,
        "SELECT id || '|' || user_id || '|' || start_at || '|' || IFNULL(end_at, 'NULL') || '|'
                || description || '|' || source || '|' || status || '|'
                || IFNULL(review_reason, 'NULL') || '|' || locked || '|'
                || IFNULL(external_source, '') || '|' || IFNULL(external_id, '') || '|'
                || IFNULL(zone_start_at, '') || '|' || IFNULL(zone_id, 'NULL') || '|'
                || created_at || '|' || updated_at
           FROM time_entries
         UNION ALL
         SELECT 'break ' || id || '|' || entry_id || '|' || IFNULL(start_at, 'NULL') || '|'
                || IFNULL(end_at, 'NULL') || '|' || IFNULL(minutes, 'NULL')
           FROM breaks
         ORDER BY 1"
            .into(),
    )
    .await
}

/// The seconds each person has worked, by user.
async fn seconds(app: &App) -> Vec<(i64, i64)> {
    db(app, |c| {
        c.prepare(
            "SELECT user_id, SUM(strftime('%s', end_at) - strftime('%s', start_at))
               FROM time_entries GROUP BY user_id ORDER BY user_id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
    })
    .await
}

// ---------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_plan_lists_what_moves_what_is_copied_and_what_stays() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let p = plan_of(&app, ids.bob).await.unwrap();
    assert_eq!((p.user_id, p.from_org), (ids.bob, 1));
    assert_eq!(named(&p.projects_moved), ["Kurs"]);
    assert_eq!(named(&p.projects_copied), ["Praksis"]);
    assert_eq!(named(&p.clients_moved), ["Kunde B"]);
    assert_eq!(named(&p.clients_copied), ["Kunde A"]);
    assert_eq!(named(&p.tags_moved), ["kveld"]);
    assert_eq!(named(&p.tags_copied), ["hjemme"]);
    // Trening and Annet, Kunde C, ubrukt.
    assert_eq!((p.projects_left, p.clients_left, p.tags_left), (2, 1, 1));
    assert_eq!((p.entries, p.absences, p.zones, p.exports), (5, 1, 1, 1));
    assert!(p.blockers.is_empty());
    // The ids are the rows'.
    assert_eq!(p.projects_moved[0].id, KURS);
    assert_eq!(p.projects_copied[0].id, PRAKSIS);
    assert_eq!(p.clients_moved[0].id, KUNDE_B);
    assert_eq!(p.tags_copied[0].id, HJEMME);
}

#[tokio::test]
async fn the_plan_of_the_other_person_is_theirs() {
    // alice used Praksis and Trening; bob also used Praksis, so Praksis is
    // copied and Trening moves with alice. Kunde A is copied, and Kunde B
    // (Kurs, bob's) stays.
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let p = plan_of(&app, ids.alice).await.unwrap();
    assert_eq!(named(&p.projects_moved), ["Trening"]);
    assert_eq!(named(&p.projects_copied), ["Praksis"]);
    assert_eq!(named(&p.clients_moved), Vec::<&str>::new());
    assert_eq!(named(&p.clients_copied), ["Kunde A"]);
    assert_eq!(named(&p.tags_moved), Vec::<&str>::new());
    assert_eq!(named(&p.tags_copied), ["hjemme"]);
}

#[tokio::test]
async fn the_plan_changes_nothing_and_is_stable() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let before = fingerprint(&app).await;
    let first = plan_of(&app, ids.bob).await;
    let second = plan_of(&app, ids.bob).await;
    assert_eq!(first, second);
    assert_eq!(before, fingerprint(&app).await);
}

#[tokio::test]
async fn the_plan_of_nobody_is_nothing() {
    let (app, _) = app().await;
    fixture(&app).await;
    assert_eq!(plan_of(&app, 9999).await, None);
    assert!(matches!(
        split(&app, 1, 9999, "Ny").await,
        Err(SplitError::NotFound)
    ));
}

#[tokio::test]
async fn the_plan_previews_exactly_what_the_split_does() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let p = plan_of(&app, ids.bob).await.unwrap();
    let report = split(&app, ids.alice, ids.bob, "Bobs org").await.unwrap();
    assert_eq!(report.plan, p);
}

// ---------------------------------------------------------------------------
// Moving, copying, leaving
// ---------------------------------------------------------------------------

#[tokio::test]
async fn split_moves_what_only_the_person_used() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let new = split_bob(&app, &ids).await;
    assert_ne!(new, 1);
    assert_eq!(org_of(&app, "projects", "Kurs").await, [new]);
    assert_eq!(org_of(&app, "clients", "Kunde B").await, [new]);
    assert_eq!(org_of(&app, "tags", "kveld").await, [new]);
    // Moved, so the same rows (ids), and their tasks went along.
    assert_eq!(project_in(&app, "Kurs", new).await, KURS);
    assert_eq!(
        ints(&app, "SELECT project_id FROM tasks WHERE id = 3".into()).await,
        [KURS]
    );
    assert_eq!(
        one(
            &app,
            format!("SELECT client_id FROM projects WHERE id = {KURS}")
        )
        .await,
        KUNDE_B
    );
    // Moved rows keep every field.
    assert_eq!(
        one(
            &app,
            format!("SELECT archived FROM projects WHERE id = {KURS}")
        )
        .await,
        1
    );
}

#[tokio::test]
async fn split_copies_what_both_used_and_repoints_the_persons_rows() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let new = split_bob(&app, &ids).await;
    let bob = ids.bob;

    assert_eq!(org_of(&app, "projects", "Praksis").await, [1, new]);
    assert_eq!(org_of(&app, "clients", "Kunde A").await, [1, new]);
    assert_eq!(org_of(&app, "tags", "hjemme").await, [1, new]);
    let praksis = project_in(&app, "Praksis", new).await;
    assert_ne!(praksis, PRAKSIS);
    let hjemme = tag_in(&app, "hjemme", new).await;

    // The copy has every field of the original, and its client is Kunde A
    // of the new organisation.
    assert_eq!(
        strings(
            &app,
            format!(
                "SELECT color || '|' || counts_toward_target || '|' || archived || '|'
                        || billable_default || '|' || billable_rate_cents || '|' || estimated_s
                        || '|' || created_by || '|' || created_at
                   FROM projects WHERE id IN ({PRAKSIS}, {praksis}) ORDER BY id"
            )
        )
        .await,
        {
            let row = format!("green|1|0|1|50000|36000|{}|2026-10-01T08:00:00Z", ids.alice);
            [row.clone(), row]
        }
    );
    assert_eq!(
        strings(
            &app,
            format!(
                "SELECT c.name || '|' || c.org_id FROM projects p JOIN clients c ON c.id = p.client_id
                  WHERE p.id = {praksis}"
            )
        )
        .await,
        [format!("Kunde A|{new}")]
    );
    // The original keeps its own client.
    assert_eq!(
        one(
            &app,
            format!("SELECT client_id FROM projects WHERE id = {PRAKSIS}")
        )
        .await,
        KUNDE_A
    );

    // Bob's entries point at the copy (Kurs entry at Kurs); alice's at the original.
    assert_eq!(
        ints(
            &app,
            format!("SELECT project_id FROM time_entries WHERE user_id = {bob} ORDER BY id")
        )
        .await,
        [praksis, KURS, praksis, praksis, praksis]
    );
    assert_eq!(
        ints(
            &app,
            format!(
                "SELECT project_id FROM time_entries WHERE user_id = {} ORDER BY id",
                ids.alice
            )
        )
        .await,
        [PRAKSIS, TRENING]
    );
    for (entry, project) in [
        (E_BOB_MEETING, praksis),
        (E_BOB_COURSE, KURS),
        (E_BOB_ZONE, praksis),
        (E_BOB_IMPORT, praksis),
        (E_BOB_WORKOUT, praksis),
    ] {
        assert_eq!(
            one(
                &app,
                format!("SELECT project_id FROM time_entries WHERE id = {entry}")
            )
            .await,
            project,
            "entry {entry}"
        );
    }
    // The zone, the workout project and the pin follow.
    assert_eq!(
        one(
            &app,
            format!("SELECT project_id FROM zones WHERE id = {BOB_ZONE}")
        )
        .await,
        praksis
    );
    assert_eq!(
        one(
            &app,
            format!("SELECT workout_project_id FROM members WHERE user_id = {bob}")
        )
        .await,
        praksis
    );
    assert_eq!(
        ints(
            &app,
            format!("SELECT project_id FROM pinned_projects WHERE user_id = {bob}")
        )
        .await,
        [praksis]
    );
    // Alice's pins, zone and workout project stay.
    assert_eq!(
        ints(
            &app,
            format!(
                "SELECT project_id FROM pinned_projects WHERE user_id = {} ORDER BY project_id",
                ids.alice
            )
        )
        .await,
        [PRAKSIS, TRENING]
    );
    assert_eq!(
        one(
            &app,
            format!("SELECT project_id FROM zones WHERE id = {ALICE_ZONE}")
        )
        .await,
        TRENING
    );
    assert_eq!(
        one(
            &app,
            format!(
                "SELECT workout_project_id FROM members WHERE user_id = {}",
                ids.alice
            )
        )
        .await,
        TRENING
    );

    // The tasks of the copy are copies (fields kept), and the entry's task is the copy's.
    assert_eq!(
        strings(
            &app,
            format!(
                "SELECT name || '|' || done FROM tasks WHERE project_id = {praksis} ORDER BY name"
            )
        )
        .await,
        ["Oppgave 1|0", "Oppgave 2|1"]
    );
    assert_eq!(
        strings(
            &app,
            format!(
                "SELECT t.name || '|' || t.project_id FROM time_entries e JOIN tasks t ON t.id = e.task_id
                  WHERE e.id = {E_BOB_MEETING}"
            )
        )
        .await,
        [format!("Oppgave 1|{praksis}")]
    );
    assert_eq!(
        ints(
            &app,
            format!("SELECT COUNT(*) FROM tasks WHERE project_id = {PRAKSIS}")
        )
        .await,
        [2]
    );

    // Tags: the entry's and the zone's point at the copy of hjemme; alice's at the original.
    assert_eq!(
        ints(
            &app,
            format!("SELECT tag_id FROM entry_tags WHERE entry_id = {E_BOB_MEETING}")
        )
        .await,
        [hjemme]
    );
    assert_eq!(
        ints(
            &app,
            format!("SELECT tag_id FROM entry_tags WHERE entry_id = {E_ALICE}")
        )
        .await,
        [HJEMME]
    );
    assert_eq!(
        ints(
            &app,
            format!("SELECT tag_id FROM zone_tags WHERE zone_id = {BOB_ZONE} ORDER BY tag_id")
        )
        .await
        .into_iter()
        .collect::<BTreeSet<_>>(),
        BTreeSet::from([hjemme, KVELD])
    );
}

#[tokio::test]
async fn split_leaves_what_the_person_did_not_use() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    split_bob(&app, &ids).await;
    assert_eq!(org_of(&app, "projects", "Annet").await, [1]);
    assert_eq!(org_of(&app, "projects", "Trening").await, [1]);
    assert_eq!(org_of(&app, "clients", "Kunde C").await, [1]);
    assert_eq!(org_of(&app, "tags", "ubrukt").await, [1]);
    // They are the same rows as before.
    assert_eq!(
        one(
            &app,
            format!(
                "SELECT COUNT(*) FROM projects WHERE id IN ({TRENING}, {ANNET}) AND org_id = 1"
            )
        )
        .await,
        2
    );
    assert_eq!(
        one(
            &app,
            format!("SELECT COUNT(*) FROM clients WHERE id = {KUNDE_C} AND org_id = 1")
        )
        .await,
        1
    );
    assert_eq!(
        one(
            &app,
            format!("SELECT COUNT(*) FROM tags WHERE id = {UBRUKT} AND org_id = 1")
        )
        .await,
        1
    );
}

#[tokio::test]
async fn clients_follow_the_projects() {
    // Kunde B is needed in the new organisation (Kurs moves) and in the old
    // one (Annet, which stays, has Kunde B too): it is copied, and Kurs gets
    // the copy.
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    app.exec("UPDATE projects SET client_id = 2 WHERE name = 'Annet'".into())
        .await;
    let p = plan_of(&app, ids.bob).await.unwrap();
    assert_eq!(named(&p.clients_moved), Vec::<&str>::new());
    assert_eq!(named(&p.clients_copied), ["Kunde A", "Kunde B"]);
    assert_eq!((p.projects_left, p.clients_left), (2, 1));
    let new = split_bob(&app, &ids).await;
    assert_eq!(org_of(&app, "clients", "Kunde B").await, [1, new]);
    let kurs_client_org = one(
        &app,
        format!("SELECT c.org_id FROM projects p JOIN clients c ON c.id = p.client_id WHERE p.id = {KURS}"),
    )
    .await;
    assert_eq!(kurs_client_org, new);
    // Annet keeps the original.
    assert_eq!(
        one(
            &app,
            "SELECT client_id FROM projects WHERE name = 'Annet'".into()
        )
        .await,
        KUNDE_B
    );
    assert!(mismatches_of(&app).await.is_empty());
}

#[tokio::test]
async fn a_client_only_a_staying_project_needs_stays() {
    // Trening (alice's) has Kunde C; bob does not use Trening.
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    app.exec("UPDATE projects SET client_id = 3 WHERE name = 'Trening'".into())
        .await;
    let new = split_bob(&app, &ids).await;
    assert_eq!(org_of(&app, "clients", "Kunde C").await, [1]);
    assert_ne!(new, 1);
}

#[tokio::test]
async fn names_keep_their_keys_and_never_collide() {
    // `Straße` and `ørn`: the key of a name is not its lower case, so a copy
    // must carry the key of the original (the trigger's default would be
    // wrong), and the unique indexes must hold in both organisations.
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    app.exec(format!(
        "INSERT INTO tags (id, org_id, name, name_key) VALUES (4, 1, 'Straße', 'strasse');
         INSERT INTO clients (id, org_id, name, name_key) VALUES (4, 1, 'Ørsta', 'ørsta');
         INSERT INTO projects (id, org_id, client_id, name) VALUES (5, 1, 4, 'Ørsta-prosjekt');
         INSERT INTO entry_tags (entry_id, tag_id) VALUES (101, 4), (201, 4);
         INSERT INTO time_entries (id, org_id, user_id, project_id, start_at, end_at, source)
         VALUES (110, 1, {a}, 5, '2026-12-01T07:00:00Z', '2026-12-01T08:00:00Z', 'manual'),
                (210, 1, {b}, 5, '2026-12-01T07:00:00Z', '2026-12-01T08:00:00Z', 'manual');",
        a = ids.alice,
        b = ids.bob
    ))
    .await;
    let new = split_bob(&app, &ids).await;
    assert_eq!(
        strings(
            &app,
            "SELECT org_id || ':' || name_key FROM tags WHERE name = 'Straße' ORDER BY org_id"
                .into()
        )
        .await,
        ["1:strasse".to_string(), format!("{new}:strasse")]
    );
    assert_eq!(
        strings(
            &app,
            "SELECT org_id || ':' || name_key FROM clients WHERE name = 'Ørsta' ORDER BY org_id"
                .into()
        )
        .await,
        ["1:ørsta".to_string(), format!("{new}:ørsta")]
    );
    // Within each organisation every key is unique.
    for table in ["clients", "tags"] {
        assert_eq!(
            one(
                &app,
                format!(
                    "SELECT COUNT(*) FROM (SELECT org_id, name_key FROM {table}
                                            GROUP BY org_id, name_key HAVING COUNT(*) > 1)"
                )
            )
            .await,
            0
        );
    }
    // The copy of the name is taken in the new organisation: a second one
    // with the same key is refused by the index.
    let refused = db(&app, move |c| {
        Ok(c.execute(
            "INSERT INTO tags (org_id, name, name_key) VALUES (?1, 'STRASSE', 'strasse')",
            params![new],
        )
        .is_err())
    })
    .await;
    assert!(refused);
    assert!(mismatches_of(&app).await.is_empty());
}

#[tokio::test]
async fn a_project_is_used_through_a_pin_the_workout_project_a_zone_or_a_task() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let bob = ids.bob;
    // Four projects only bob touches, each in one way.
    app.exec(format!(
        "INSERT INTO projects (id, org_id, name) VALUES
            (6, 1, 'Fastsatt'), (7, 1, 'Garmin'), (8, 1, 'Sone'), (9, 1, 'Oppgaven');
         INSERT INTO tasks (id, project_id, name) VALUES (4, 9, 'Bare oppgaven');
         INSERT INTO pinned_projects (user_id, project_id, position) VALUES ({bob}, 6, 5);
         UPDATE members SET workout_project_id = 7 WHERE user_id = {bob};
         INSERT INTO zones (id, org_id, user_id, public_id, name, project_id)
         VALUES (3, 1, {bob}, 'pz_bobhome0000000003', 'Hjemme', 8);
         UPDATE time_entries SET task_id = 4 WHERE id = {E_BOB_COURSE};"
    ))
    .await;
    let p = plan_of(&app, bob).await.unwrap();
    assert_eq!(
        named(&p.projects_moved),
        ["Fastsatt", "Garmin", "Kurs", "Oppgaven", "Sone"]
    );
    assert_eq!(named(&p.projects_copied), ["Praksis"]);
    let new = split_bob(&app, &ids).await;
    assert_eq!(
        one(
            &app,
            format!("SELECT COUNT(*) FROM projects WHERE id BETWEEN 6 AND 9 AND org_id = {new}")
        )
        .await,
        4
    );
    // The entry's task is of a project that moved with it.
    assert_eq!(
        one(
            &app,
            "SELECT project_id FROM tasks WHERE id = 4".to_string()
        )
        .await,
        9
    );
    assert!(mismatches_of(&app).await.is_empty());
}

#[tokio::test]
async fn a_person_without_a_member_row_is_planned_without_writing_and_split_with_one() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    app.exec(format!("DELETE FROM members WHERE user_id = {}", ids.bob))
        .await;
    let before = fingerprint(&app).await;
    let p = plan_of(&app, ids.bob).await.unwrap();
    assert_eq!(p.from_org, 1);
    assert_eq!(before, fingerprint(&app).await);
    let new = split_bob(&app, &ids).await;
    assert_eq!(
        strings(
            &app,
            format!(
                "SELECT org_id || '|' || org_admin FROM members WHERE user_id = {}",
                ids.bob
            )
        )
        .await,
        [format!("{new}|1")]
    );
    assert!(mismatches_of(&app).await.is_empty());
}

#[tokio::test]
async fn split_changes_no_times() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let (before, secs_before) = (times(&app).await, seconds(&app).await);
    assert_eq!(before.len(), 7 + 2); // 7 entries and 2 breaks
    split_bob(&app, &ids).await;
    assert_eq!(times(&app).await, before);
    assert_eq!(seconds(&app).await, secs_before);
    // Bob's time is the same: 4 + 8.5 + 8 + 8 + 0.5 hours.
    assert_eq!(
        seconds(&app)
            .await
            .iter()
            .find(|(u, _)| *u == ids.bob)
            .unwrap()
            .1,
        (4 * 3600) + (8 * 3600 + 1800) + (8 * 3600) + (8 * 3600) + 1800
    );
    // No entry was deleted, so no tombstone appeared on the way.
    assert_eq!(
        one(&app, "SELECT COUNT(*) FROM time_entries".into()).await,
        7
    );
    assert_eq!(
        one(
            &app,
            "SELECT COUNT(*) FROM import_tombstones WHERE external_id <> 'gone-1'".into()
        )
        .await,
        0
    );
    assert_eq!(one(&app, "SELECT dismissed FROM workouts".into()).await, 0);
}

#[tokio::test]
async fn split_leaves_no_cross_org_references() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    assert!(mismatches_of(&app).await.is_empty());
    split_bob(&app, &ids).await;
    assert!(mismatches_of(&app).await.is_empty());
}

#[tokio::test]
async fn split_makes_the_person_admin_of_the_new_org_with_the_old_settings() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    app.exec(
        "UPDATE organisations SET admin_sees_all = 0, max_timer_hours = 9, holiday_calendar = 'none'
          WHERE id = 1"
            .into(),
    )
    .await;
    let new = split_bob(&app, &ids).await;
    assert_eq!(
        strings(
            &app,
            format!(
                "SELECT name || '|' || admin_sees_all || '|' || max_timer_hours || '|' || holiday_calendar
                   FROM organisations WHERE id = {new}"
            )
        )
        .await,
        ["Bobs org|0|9|none"]
    );
    assert_eq!(
        strings(
            &app,
            format!(
                "SELECT org_id || '|' || org_admin FROM members WHERE user_id = {}",
                ids.bob
            )
        )
        .await,
        [format!("{new}|1")]
    );
    // Alice is unchanged, and the old organisation too.
    assert_eq!(
        strings(
            &app,
            format!(
                "SELECT org_id || '|' || org_admin FROM members WHERE user_id = {}",
                ids.alice
            )
        )
        .await,
        ["1|0"]
    );
    assert_eq!(
        strings(
            &app,
            "SELECT name || '|' || max_timer_hours FROM organisations WHERE id = 1".into()
        )
        .await,
        ["Punctual Puffin|9"]
    );
    // Bob's own settings (target, vacation) are by person and stay.
    assert_eq!(
        one(
            &app,
            format!(
                "SELECT COUNT(*) FROM member_targets WHERE user_id = {}",
                ids.bob
            )
        )
        .await,
        1
    );
    assert_eq!(
        one(
            &app,
            format!(
                "SELECT COUNT(*) FROM member_vacation WHERE user_id = {}",
                ids.bob
            )
        )
        .await,
        1
    );
}

#[tokio::test]
async fn split_moves_the_persons_rows_and_what_hangs_on_them() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let bob = ids.bob;
    let new = split_bob(&app, &ids).await;
    for (table, col) in [
        ("time_entries", "user_id"),
        ("absences", "user_id"),
        ("zones", "user_id"),
        ("exports", "subject_user_id"),
    ] {
        assert_eq!(
            one(
                &app,
                format!("SELECT COUNT(*) FROM {table} WHERE {col} = {bob} AND org_id <> {new}")
            )
            .await,
            0,
            "{table}"
        );
        assert_eq!(
            one(
                &app,
                format!("SELECT COUNT(*) FROM {table} WHERE {col} <> {bob} AND org_id = {new}")
            )
            .await,
            0,
            "{table}"
        );
    }
    // Person-only tables are untouched.
    assert_eq!(
        one(
            &app,
            format!("SELECT COUNT(*) FROM hook_keys WHERE user_id = {bob}")
        )
        .await,
        1
    );
    assert_eq!(
        one(
            &app,
            format!("SELECT COUNT(*) FROM zone_events WHERE user_id = {bob}")
        )
        .await,
        1
    );
    assert_eq!(
        one(
            &app,
            format!("SELECT COUNT(*) FROM zone_refusals WHERE user_id = {bob}")
        )
        .await,
        1
    );
    assert_eq!(
        one(
            &app,
            format!("SELECT COUNT(*) FROM zone_tombstones WHERE user_id = {bob}")
        )
        .await,
        1
    );
    assert_eq!(
        one(
            &app,
            format!("SELECT COUNT(*) FROM workouts WHERE user_id = {bob}")
        )
        .await,
        1
    );
    // Alice's rows are where they were.
    assert_eq!(
        one(
            &app,
            format!(
                "SELECT COUNT(*) FROM time_entries WHERE user_id = {} AND org_id = 1",
                ids.alice
            )
        )
        .await,
        2
    );
}

#[tokio::test]
async fn split_moves_audit_exports_and_import_links_and_records_itself() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let (alice, bob) = (ids.alice, ids.bob);
    let new = split_bob(&app, &ids).await;

    // The history of bob's rows, and of the projects, the client and the tag
    // that moved, follows; the history of what was copied or left stays.
    assert_eq!(
        one(
            &app,
            format!(
                "SELECT COUNT(*) FROM audit_log WHERE subject_user_id = {bob} AND org_id <> {new}
                    AND action NOT IN ('split_in', 'split_out')"
            )
        )
        .await,
        0
    );
    assert_eq!(
        strings(
            &app,
            "SELECT subject_kind || ':' || subject_id || ':' || org_id FROM audit_log
                  WHERE subject_kind IN ('project', 'client', 'tag') ORDER BY subject_kind, subject_id".to_string()
        )
        .await,
        [
            "client:1:1".to_string(),
            format!("client:2:{new}"),
            "project:1:1".to_string(),
            format!("project:2:{new}"),
            "tag:1:1".to_string(),
            format!("tag:2:{new}"),
        ]
    );
    assert_eq!(
        one(
            &app,
            format!(
                "SELECT COUNT(*) FROM audit_log WHERE subject_user_id = {alice} AND org_id = 1"
            )
        )
        .await,
        1
    );

    // The split writes itself: one row in each organisation.
    let rows = strings(
        &app,
        "SELECT org_id || '|' || action || '|' || subject_id || '|' || actor_user_id || '|'
                || subject_user_id || '|' || at || '|' || after_json
           FROM audit_log WHERE subject_kind = 'org' AND action IN ('split_in', 'split_out')
          ORDER BY action"
            .into(),
    )
    .await;
    assert_eq!(rows.len(), 2);
    assert!(
        rows[0].starts_with(&format!(
            "{new}|split_in|{new}|{alice}|{bob}|2026-12-10T11:00:00Z|"
        )),
        "{rows:?}"
    );
    assert!(
        rows[1].starts_with(&format!(
            "1|split_out|1|{alice}|{bob}|2026-12-10T11:00:00Z|"
        )),
        "{rows:?}"
    );
    let after: serde_json::Value =
        serde_json::from_str(rows[0].rsplit('|').next().unwrap()).unwrap();
    assert_eq!(after["user_id"], bob);
    assert_eq!(after["from_org"], 1);
    assert_eq!(after["to_org"], new);
    assert_eq!(after["name"], "Bobs org");
    assert_eq!(after["entries"], 5);
    assert_eq!(after["projects_moved"], 1);
    assert_eq!(after["projects_copied"], 1);

    // Exports.
    assert_eq!(
        ints(
            &app,
            format!("SELECT org_id FROM exports WHERE subject_user_id = {bob}")
        )
        .await,
        [new]
    );
    assert_eq!(
        ints(
            &app,
            format!("SELECT org_id FROM exports WHERE subject_user_id = {alice}")
        )
        .await,
        [1]
    );

    // Import links: the person, and the moved and copied catalogue.
    let links = |kind: &'static str| {
        format!(
            "SELECT org_id || ':' || external_id || ':' || local_id FROM import_map
              WHERE kind = '{kind}' ORDER BY external_id, org_id"
        )
    };
    let praksis = project_in(&app, "Praksis", new).await;
    assert_eq!(
        strings(&app, links("member")).await,
        [format!("1:m-alice:{alice}"), format!("{new}:m-bob:{bob}")]
    );
    assert_eq!(
        strings(&app, links("project")).await,
        [
            format!("{new}:p-kurs:{KURS}"),
            format!("1:p-praksis:{PRAKSIS}"),
            format!("{new}:p-praksis:{praksis}"),
            format!("1:p-trening:{TRENING}"),
        ]
    );
    let hjemme = tag_in(&app, "hjemme", new).await;
    assert_eq!(
        strings(&app, links("tag")).await,
        [
            format!("1:tg-hjemme:{HJEMME}"),
            format!("{new}:tg-hjemme:{hjemme}"),
            format!("{new}:tg-kveld:{KVELD}"),
        ]
    );
    let copy_a = one(
        &app,
        format!("SELECT id FROM clients WHERE name = 'Kunde A' AND org_id = {new}"),
    )
    .await;
    assert_eq!(
        strings(&app, links("client")).await,
        [
            format!("1:c-a:{KUNDE_A}"),
            format!("{new}:c-a:{copy_a}"),
            format!("{new}:c-b:{KUNDE_B}"),
        ]
    );
    let copy_task = one(
        &app,
        format!("SELECT id FROM tasks WHERE project_id = {praksis} AND name = 'Oppgave 1'"),
    )
    .await;
    assert_eq!(
        strings(&app, links("task")).await,
        [
            "1:t-1:1".to_string(),
            format!("{new}:t-1:{copy_task}"),
            format!("{new}:t-3:3")
        ]
    );
    // The tombstones are in both organisations; the run log stays in the old one.
    assert_eq!(
        strings(
            &app,
            "SELECT org_id || ':' || external_id FROM import_tombstones ORDER BY org_id".into()
        )
        .await,
        ["1:gone-1".to_string(), format!("{new}:gone-1")]
    );
    assert_eq!(ints(&app, "SELECT org_id FROM imports".into()).await, [1]);
}

#[tokio::test]
async fn the_person_alone_in_their_own_org_has_nothing_to_do() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let new = split_bob(&app, &ids).await;
    let before = fingerprint(&app).await;
    let p = plan_of(&app, ids.bob).await.unwrap();
    assert_eq!(p.from_org, new);
    assert_eq!(p.blockers, [Blocker::AloneInOrg]);
    assert!(matches!(
        split(&app, ids.alice, ids.bob, "Igjen").await,
        Err(SplitError::Blocked(Blocker::AloneInOrg))
    ));
    assert_eq!(before, fingerprint(&app).await);
    assert_eq!(
        one(&app, "SELECT COUNT(*) FROM organisations".into()).await,
        2
    );
}

#[tokio::test]
async fn a_person_is_alone_when_the_others_are_inactive() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    // An inactive alice is not company; a second active person is.
    app.exec(format!(
        "UPDATE users SET active = 0 WHERE id = {}",
        ids.alice
    ))
    .await;
    assert_eq!(
        plan_of(&app, ids.bob).await.unwrap().blockers,
        [Blocker::AloneInOrg]
    );
    app.exec(format!(
        "UPDATE users SET active = 1 WHERE id = {}",
        ids.alice
    ))
    .await;
    assert!(plan_of(&app, ids.bob).await.unwrap().blockers.is_empty());
    // A person who has not signed in yet (no member row) counts, in the first organisation.
    app.exec(format!(
        "UPDATE users SET active = 0 WHERE id = {}",
        ids.alice
    ))
    .await;
    add_user(&app, "carol", "editor").await;
    assert!(plan_of(&app, ids.bob).await.unwrap().blockers.is_empty());
}

#[tokio::test]
async fn split_is_refused_while_the_person_has_an_open_entry() {
    for (extra, label) in [
        (
            "INSERT INTO time_entries (org_id, user_id, project_id, start_at, source)
             VALUES (1, {bob}, 1, '2026-12-10T09:00:00Z', 'timer')",
            "timer",
        ),
        (
            "INSERT INTO time_entries (org_id, user_id, project_id, start_at, source, zone_id)
             VALUES (1, {bob}, 1, '2026-12-10T08:00:00Z', 'zone', 1)",
            "zone",
        ),
    ] {
        let (app, _) = app().await;
        let ids = fixture(&app).await;
        app.exec(extra.replace("{bob}", &ids.bob.to_string())).await;
        let before = fingerprint(&app).await;
        assert_eq!(
            plan_of(&app, ids.bob).await.unwrap().blockers,
            [Blocker::OpenEntry],
            "{label}"
        );
        assert!(
            matches!(
                split(&app, ids.alice, ids.bob, "Bobs org").await,
                Err(SplitError::Blocked(Blocker::OpenEntry))
            ),
            "{label}"
        );
        assert_eq!(before, fingerprint(&app).await, "{label}");
    }
}

#[tokio::test]
async fn an_open_entry_of_someone_else_does_not_block() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, project_id, start_at, source)
         VALUES (1, {}, 1, '2026-12-10T09:00:00Z', 'timer')",
        ids.alice
    ))
    .await;
    assert!(plan_of(&app, ids.bob).await.unwrap().blockers.is_empty());
    split_bob(&app, &ids).await;
    // Alice's timer still runs, in the first organisation.
    assert_eq!(
        one(
            &app,
            format!(
                "SELECT org_id FROM time_entries WHERE user_id = {} AND end_at IS NULL",
                ids.alice
            )
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_bad_name_is_refused_and_a_good_one_is_trimmed() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let (alice, bob) = (ids.alice, ids.bob);
    let before = fingerprint(&app).await;
    for bad in ["", "   ", &"x".repeat(101)] {
        let bad = bad.to_string();
        let r = db(&app, move |c| {
            Ok(org_split::apply(c, now(), Actor::User(alice), bob, &bad))
        })
        .await;
        assert!(matches!(r, Err(SplitError::Name)), "{r:?}");
    }
    assert_eq!(before, fingerprint(&app).await);
    let hundred = "x".repeat(100);
    let h = hundred.clone();
    let r = db(&app, move |c| {
        Ok(org_split::apply(
            c,
            now(),
            Actor::User(alice),
            bob,
            &format!("  {h}  "),
        ))
    })
    .await
    .unwrap();
    assert_eq!(
        strings(
            &app,
            format!("SELECT name FROM organisations WHERE id = {}", r.new_org_id)
        )
        .await,
        [hundred]
    );
}

// ---------------------------------------------------------------------------
// All or nothing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_mismatch_after_the_split_rolls_everything_back() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    // A trigger that puts bob's absence back in the old organisation when
    // the split moves it: a cross-organisation reference that `mismatches`
    // must find, after everything else was done.
    app.exec(
        "CREATE TRIGGER split_probe AFTER UPDATE OF org_id ON absences
         BEGIN UPDATE absences SET org_id = 1 WHERE id = NEW.id; END;"
            .into(),
    )
    .await;
    let before = fingerprint(&app).await;
    let r = split(&app, ids.alice, ids.bob, "Bobs org").await;
    match r {
        Err(SplitError::Integrity(list)) => {
            assert!(list.iter().any(|m| m.contains("absence")), "{list:?}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(before, fingerprint(&app).await);
    assert_eq!(
        one(&app, "SELECT COUNT(*) FROM organisations".into()).await,
        1
    );
    assert_eq!(one(&app, "SELECT COUNT(*) FROM projects".into()).await, 4);
    // The connection is usable afterwards, and a split that is fine works.
    app.exec("DROP TRIGGER split_probe".into()).await;
    split_bob(&app, &ids).await;
}

#[tokio::test]
async fn a_reference_across_organisations_that_was_there_before_blocks_the_split() {
    // Alice's entry points at a project of another organisation: the split
    // refuses (and changes nothing) rather than move people in a database
    // that is not in order.
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    app.exec(
        "INSERT INTO organisations (id, name) VALUES (9, 'Annen');
         INSERT INTO projects (id, org_id, name) VALUES (90, 9, 'Fremmed');
         UPDATE time_entries SET project_id = 90 WHERE id = 101;"
            .into(),
    )
    .await;
    let before = fingerprint(&app).await;
    assert!(matches!(
        split(&app, ids.alice, ids.bob, "Bobs org").await,
        Err(SplitError::Integrity(_))
    ));
    assert_eq!(before, fingerprint(&app).await);
}

#[tokio::test]
async fn mismatches_finds_every_kind_of_reference_across_organisations() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let bob = ids.bob;
    let new = split_bob(&app, &ids).await;
    assert_eq!(mismatches_of(&app).await, Vec::<String>::new());
    let praksis = project_in(&app, "Praksis", new).await;
    let cases: Vec<(String, &str)> = vec![
        (
            format!("UPDATE time_entries SET org_id = 1 WHERE id = {E_BOB_MEETING}"),
            "time_entries 201 (org_id)",
        ),
        (
            format!("UPDATE time_entries SET project_id = {PRAKSIS} WHERE id = {E_BOB_MEETING}"),
            "time_entries 201 (project_id)",
        ),
        (
            format!("UPDATE time_entries SET task_id = 2 WHERE id = {E_BOB_MEETING}"),
            "time_entries 201 (task_id)",
        ),
        (
            format!("INSERT INTO entry_tags (entry_id, tag_id) VALUES ({E_BOB_MEETING}, {UBRUKT})"),
            "entry_tags",
        ),
        (
            format!("UPDATE time_entries SET zone_id = {ALICE_ZONE} WHERE id = {E_BOB_ZONE}"),
            "time_entries 203 (zone_id)",
        ),
        (
            format!("UPDATE time_entries SET taken_over_by = {E_ALICE} WHERE id = {E_BOB_MEETING}"),
            "time_entries 201 (taken_over_by)",
        ),
        (
            format!("UPDATE zones SET org_id = 1 WHERE id = {BOB_ZONE}"),
            "zones 1 (org_id)",
        ),
        (
            format!("UPDATE zones SET project_id = {TRENING} WHERE id = {BOB_ZONE}"),
            "zones 1 (project_id)",
        ),
        (
            format!("INSERT INTO zone_tags (zone_id, tag_id) VALUES ({BOB_ZONE}, {UBRUKT})"),
            "zone_tags",
        ),
        (
            format!("UPDATE projects SET client_id = {KUNDE_C} WHERE id = {praksis}"),
            "projects",
        ),
        (
            format!("UPDATE members SET workout_project_id = {TRENING} WHERE user_id = {bob}"),
            "members",
        ),
        (
            format!("INSERT INTO pinned_projects (user_id, project_id) VALUES ({bob}, {TRENING})"),
            "pinned_projects",
        ),
        (
            format!("UPDATE absences SET org_id = 1 WHERE user_id = {bob}"),
            "absences",
        ),
        (
            format!("UPDATE exports SET org_id = 1 WHERE subject_user_id = {bob}"),
            "exports",
        ),
        (
            format!("UPDATE workouts SET entry_id = {E_ALICE} WHERE user_id = {bob}"),
            "workouts",
        ),
        (
            format!(
                "UPDATE import_map SET local_id = {TRENING} WHERE kind = 'project' AND external_id = 'p-kurs'"
            ),
            "import_map",
        ),
        (
            format!("UPDATE import_map SET org_id = 1 WHERE kind = 'member' AND local_id = {bob}"),
            "import_map",
        ),
        (
            format!(
                "UPDATE import_map SET local_id = {UBRUKT} WHERE kind = 'tag' AND external_id = 'tg-kveld'"
            ),
            "import_map",
        ),
        (
            format!(
                "UPDATE import_map SET local_id = {KUNDE_C} WHERE kind = 'client' AND external_id = 'c-b'"
            ),
            "import_map",
        ),
        (
            "UPDATE import_map SET local_id = 2 WHERE kind = 'task' AND external_id = 't-3'".into(),
            "import_map",
        ),
    ];
    for (sql, needle) in cases {
        let (sql2, needle2) = (sql.clone(), needle.to_string());
        let found = db(&app, move |c| {
            c.execute_batch("BEGIN")?;
            let run = c.execute_batch(&sql2);
            let found = org_split::mismatches(c);
            c.execute_batch("ROLLBACK")?;
            run?;
            let found = found?;
            assert!(
                found.iter().any(|m| m.contains(&needle2)),
                "{sql2}: {found:?}"
            );
            Ok(found)
        })
        .await;
        assert!(!found.is_empty(), "{sql}");
    }
    assert_eq!(mismatches_of(&app).await, Vec::<String>::new());
}

#[tokio::test]
async fn a_changed_hour_is_found_even_when_the_totals_are_the_same() {
    // A trigger that rewrites a description while the split moves the
    // person's entries: no start, end or count changes, so only a check per
    // row sees it.
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    app.exec(
        "CREATE TRIGGER split_probe AFTER UPDATE OF org_id ON time_entries
         BEGIN UPDATE time_entries SET description = description || '!' WHERE id = NEW.id; END;"
            .into(),
    )
    .await;
    let before = fingerprint(&app).await;
    match split(&app, ids.alice, ids.bob, "Bobs org").await {
        Err(SplitError::Integrity(list)) => {
            assert!(
                list.iter().any(|m| m.contains("differs in description")),
                "{list:?}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(before, fingerprint(&app).await);
    // Two entries that trade their times are found too.
    app.exec("DROP TRIGGER split_probe".into()).await;
    assert_eq!(
        app.count(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name = 'split_probe'"
        )
        .await,
        0
    );
    app.exec(format!(
        "CREATE TRIGGER split_probe_swap AFTER UPDATE OF org_id ON time_entries WHEN NEW.id = {E_BOB_MEETING}
         BEGIN
            UPDATE time_entries SET start_at = '2026-12-08T07:00:00Z', end_at = '2026-12-08T15:30:00Z'
             WHERE id = {E_BOB_MEETING};
            UPDATE time_entries SET start_at = '2026-12-07T07:00:00Z', end_at = '2026-12-07T11:00:00Z'
             WHERE id = {E_BOB_COURSE};
         END;"
    ))
    .await;
    assert!(matches!(
        split(&app, ids.alice, ids.bob, "Bobs org").await,
        Err(SplitError::Integrity(_))
    ));
    assert_eq!(before, fingerprint(&app).await);
}

#[tokio::test]
async fn the_split_row_records_which_copy_belongs_to_which_original() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let new = split_bob(&app, &ids).await;
    let praksis = project_in(&app, "Praksis", new).await;
    let hjemme = tag_in(&app, "hjemme", new).await;
    let kunde_a = one(
        &app,
        format!("SELECT id FROM clients WHERE name = 'Kunde A' AND org_id = {new}"),
    )
    .await;
    let task_1 = one(
        &app,
        format!("SELECT id FROM tasks WHERE project_id = {praksis} AND name = 'Oppgave 1'"),
    )
    .await;
    let task_2 = one(
        &app,
        format!("SELECT id FROM tasks WHERE project_id = {praksis} AND name = 'Oppgave 2'"),
    )
    .await;
    let rows = strings(
        &app,
        "SELECT after_json FROM audit_log WHERE action IN ('split_in', 'split_out') ORDER BY action"
            .into(),
    )
    .await;
    assert_eq!(rows.len(), 2);
    for row in rows {
        let after: serde_json::Value = serde_json::from_str(&row).unwrap();
        assert_eq!(
            after["copied"],
            serde_json::json!({
                "clients": { "1": kunde_a },
                "projects": { "1": praksis },
                "tasks": { "1": task_1, "2": task_2 },
                "tags": { "1": hjemme },
            })
        );
        assert_eq!(
            after["moved"],
            serde_json::json!({ "clients": [2], "projects": [2], "tags": [2] })
        );
    }
}

#[tokio::test]
async fn the_preview_is_one_read_and_leaves_the_connection_as_it_was() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let bob = ids.bob;
    let (outside, inside) = db(&app, move |c| {
        let outside = (org_split::plan(c, bob)?, c.is_autocommit());
        // Inside a caller's own transaction it joins it and leaves it open.
        c.execute_batch("BEGIN")?;
        let inside = (org_split::plan(c, bob)?, c.is_autocommit());
        c.execute_batch("ROLLBACK")?;
        Ok((outside, inside))
    })
    .await;
    assert!(outside.1);
    assert!(!inside.1);
    assert_eq!(outside.0, inside.0);
}

#[tokio::test]
async fn a_workout_taken_in_with_a_member_read_before_the_split_lands_in_the_new_org() {
    // The workout hook reads the member, then writes. A split that commits
    // in between must not make the workout fail: the write reads the person
    // again.
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let bob = ids.bob;
    let stale = db(&app, move |c| org::member(c, bob)).await.unwrap();
    assert_eq!(stale.org_id, 1);
    let new = split_bob(&app, &ids).await;
    let praksis = project_in(&app, "Praksis", new).await;
    let w = WorkoutIn {
        external_id: Some("1000000042".into()),
        start: utc("2026-12-10T05:00:00Z"),
        duration_s: 1800,
        activity_type: "running".into(),
        name: "Testløp".into(),
    };
    let result = db(&app, move |c| {
        Ok(workouts::intake(c, bob, &stale, Origin::Garmin, &w, now()).unwrap())
    })
    .await;
    assert_eq!(result.0, workouts::IntakeStatus::Created);
    assert_eq!(
        strings(
            &app,
            format!(
                "SELECT org_id || '|' || project_id FROM time_entries WHERE id = {}",
                result.1.unwrap()
            )
        )
        .await,
        [format!("{new}|{praksis}")]
    );
    assert_eq!(
        one(
            &app,
            "SELECT COUNT(*) FROM time_entries WHERE source = 'workout' AND org_id = 1".into()
        )
        .await,
        0
    );
}

// ---------------------------------------------------------------------------
// After the split
// ---------------------------------------------------------------------------

async fn key_for(app: &App, user: i64, kind: HookKind) -> String {
    db(app, move |c| {
        Ok(keys::create(
            c,
            utc("2026-12-01T00:00:00Z"),
            Actor::User(user),
            user,
            kind,
            "Home Assistant",
        )?
        .key)
    })
    .await
}

#[tokio::test]
async fn after_a_split_zone_events_and_workouts_land_in_the_new_org() {
    let (app, clock) = app().await;
    let ids = fixture(&app).await;
    let bob = ids.bob;
    let zone_key = key_for(&app, bob, HookKind::Zone).await;
    let workout_key = key_for(&app, bob, HookKind::Workout).await;
    let new = split_bob(&app, &ids).await;
    let praksis = project_in(&app, "Praksis", new).await;
    let before_in_first = one(
        &app,
        "SELECT COUNT(*) FROM time_entries WHERE org_id = 1".into(),
    )
    .await;

    // A zone event with the same key and the same zone id as before.
    clock.set(utc("2026-12-10T07:00:01Z"));
    let body = serde_json::json!({
        "zone": "pz_bobwork00000000001", "event": "enter", "at": "2026-12-10T08:00:00+01:00"
    })
    .to_string();
    let res = app
        .send(
            Request::post("/api/hooks/ha")
                .header(header::AUTHORIZATION, format!("Bearer {zone_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    clock.set(utc("2026-12-10T07:04:00Z"));
    ticker::tick(&app.puffin).await.unwrap();
    assert_eq!(
        strings(
            &app,
            "SELECT org_id || '|' || project_id FROM time_entries
                  WHERE source = 'zone' AND start_at = '2026-12-10T07:00:00Z'"
                .to_string()
        )
        .await,
        [format!("{new}|{praksis}")]
    );

    // A Garmin workout of the same person.
    clock.set(utc("2026-12-10T11:00:00Z"));
    let body = serde_json::json!({
        "source": "garmin",
        "workouts": [{
            "external_id": "1000000009", "start": "2026-12-10T05:00:00+00:00",
            "duration_s": 1800, "type": "running", "name": "Testløp"
        }]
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
        strings(
            &app,
            "SELECT org_id || '|' || project_id FROM time_entries
              WHERE source = 'workout' AND start_at = '2026-12-10T05:00:00Z'"
                .into()
        )
        .await,
        [format!("{new}|{praksis}")]
    );
    // Nothing new in the first organisation.
    assert_eq!(
        one(
            &app,
            "SELECT COUNT(*) FROM time_entries WHERE org_id = 1".into()
        )
        .await,
        before_in_first
    );
    assert!(mismatches_of(&app).await.is_empty());
}

fn export_of(member: &str, user_email: &str) -> Bundle {
    let at = |s: &str| utc(s);
    let entry = |n: u32, from: &str, to: &str| SEntry {
        id: format!("e-{n}"),
        description: format!("Fra fil {n}"),
        start: at(from),
        end: Some(at(to)),
        billable: false,
        billable_rate: None,
        member_id: Some(member.to_string()),
        organization_id: Some("org-s".into()),
        project_id: Some("p-1".into()),
        task_id: None,
        tags: vec!["tg-1".into()],
        is_break: false,
    };
    Bundle {
        organizations: vec![],
        members: vec![SMember {
            id: member.to_string(),
            user_id: None,
            name: "Bob".into(),
            email: user_email.to_string(),
            role: "employee".into(),
        }],
        clients: vec![SClient {
            id: "c-1".into(),
            name: "Kunde A".into(),
            archived: false,
        }],
        projects: vec![SProject {
            id: "p-1".into(),
            name: "Praksis".into(),
            color: "#ef5350".into(),
            client_id: Some("c-1".into()),
            billable_rate: None,
            is_billable: false,
            archived: false,
            estimated_time: None,
        }],
        tasks: vec![],
        tags: vec![STag {
            id: "tg-1".into(),
            name: "hjemme".into(),
        }],
        entries: vec![
            entry(1, "2026-12-01T07:00:00Z", "2026-12-01T15:00:00Z"),
            entry(2, "2026-12-02T07:00:00Z", "2026-12-02T15:00:00Z"),
        ],
        version: "1.0".into(),
        file_sha256: "f".repeat(64),
    }
}

#[tokio::test]
async fn reimporting_after_a_split_makes_no_duplicates() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "admin").await;
    let bob = add_user(&app, "bob@example.com", "editor").await;
    app.exec(format!(
        "INSERT INTO members (user_id, org_id) VALUES ({alice}, 1), ({bob}, 1)"
    ))
    .await;
    // Bob has another project and entries, so that he is somebody apart from the file.
    app.exec(format!(
        "INSERT INTO projects (id, org_id, name) VALUES (80, 1, 'Eget');
         INSERT INTO time_entries (org_id, user_id, project_id, start_at, end_at, source)
         VALUES (1, {bob}, 80, '2026-12-03T07:00:00Z', '2026-12-03T08:00:00Z', 'manual'),
                (1, {alice}, 80, '2026-12-03T07:00:00Z', '2026-12-03T08:00:00Z', 'manual');"
    ))
    .await;
    let bundle = export_of("m-bob", "bob@example.com");
    let mapping = Mapping {
        organization: "org-s".into(),
        members: [("m-bob".to_string(), Some(bob))].into_iter().collect(),
    };
    let (b, m) = (bundle.clone(), mapping.clone());
    let first = db(&app, move |c| {
        Ok(import::apply(c, now(), Actor::User(alice), 1, &b, &m))
    })
    .await
    .unwrap()
    .1;
    assert_eq!(first.created.entries, 2);

    let ids = Ids { alice, bob };
    let new = split_bob(&app, &ids).await;
    let entries_before = one(&app, "SELECT COUNT(*) FROM time_entries".into()).await;

    // The old organisation: bob is not its person any more.
    let (b, m) = (bundle.clone(), mapping.clone());
    let r = db(&app, move |c| {
        Ok(import::apply(c, now(), Actor::User(alice), 1, &b, &m))
    })
    .await;
    assert!(
        matches!(r, Err(ImportError::UnknownPerson(id)) if id == bob),
        "{r:?}"
    );

    // The new organisation: the person is linked as before (the link moved),
    // and the file's entries are known there.
    let b = bundle.clone();
    let m = db(&app, move |c| import::default_mapping(c, new, &b)).await;
    assert_eq!(m.members.get("m-bob"), Some(&Some(bob)));
    let (b, m2) = (bundle.clone(), m.clone());
    let again = db(&app, move |c| {
        Ok(import::apply(c, now(), Actor::User(bob), new, &b, &m2))
    })
    .await
    .unwrap()
    .1;
    assert_eq!(again.created.entries, 0);
    assert_eq!(again.created.projects, 0);
    assert_eq!(again.created.clients, 0);
    assert_eq!(again.created.tags, 0);
    assert_eq!(again.unchanged, 2);
    assert_eq!(
        one(&app, "SELECT COUNT(*) FROM time_entries".into()).await,
        entries_before
    );
    assert_eq!(
        one(
            &app,
            "SELECT COUNT(*) FROM time_entries WHERE source = 'import'".into()
        )
        .await,
        2
    );
    assert!(mismatches_of(&app).await.is_empty());
}

#[tokio::test]
async fn a_deleted_imported_entry_stays_deleted_in_the_new_org() {
    // The tombstone of an entry bob deleted before the split is copied.
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let new = split_bob(&app, &ids).await;
    assert_eq!(
        one(
            &app,
            format!("SELECT COUNT(*) FROM import_tombstones WHERE org_id = {new} AND external_id = 'gone-1'")
        )
        .await,
        1
    );
}

// ---------------------------------------------------------------------------
// The schema: every table is decided on
// ---------------------------------------------------------------------------

fn no_fixups(_: &mut Connection) -> Result<(), MigrationError> {
    Ok(())
}

fn none() -> Vec<(String, String)> {
    Vec::new()
}

static KIT_ONLY: MigrationSet = MigrationSet {
    core: migrate::CORE,
    adopt_core: None,
    migrations: none,
    fk_off_marker: "-- pf:foreign_keys=off",
    baseline: None,
    after: no_fixups,
};

fn table_names(c: &Connection) -> BTreeSet<String> {
    c.prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// Every table of Puffin's is decided on in `org_split::TABLES`, so a new
/// table cannot be forgotten by the split. (The kit's tables hold no
/// organisation: users, sessions and settings are the instance's.)
#[test]
fn every_table_is_decided_on() {
    let mut kit = Connection::open_in_memory().unwrap();
    apply_migrations_with(&mut kit, &KIT_ONLY).unwrap();
    let kit_tables = table_names(&kit);
    let mut full = Connection::open_in_memory().unwrap();
    apply_migrations_with(&mut full, &MIGRATIONS).unwrap();
    let ours: BTreeSet<String> = table_names(&full)
        .difference(&kit_tables)
        .cloned()
        .collect();
    let decided: BTreeSet<String> = org_split::TABLES
        .iter()
        .map(|(t, _)| (*t).to_string())
        .collect();
    assert_eq!(ours, decided);
    assert_eq!(
        decided.len(),
        org_split::TABLES.len(),
        "a table is listed twice"
    );
    // No table of the kit mentions an organisation.
    for table in &kit_tables {
        let cols: Vec<String> = kit
            .prepare(&format!("PRAGMA table_info(\"{table}\")"))
            .unwrap()
            .query_map([], |r| r.get(1))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(!cols.iter().any(|c| c.contains("org")), "{table}: {cols:?}");
    }
}

/// Every column that holds an organisation, or points at a row that belongs
/// to one, is decided on in `org_split::ORG_COLUMNS` (and so checked by
/// `mismatches`, or recorded as needing no check), so a column added to a
/// table later cannot slip past the split unnoticed.
#[test]
fn every_org_column_is_decided_on() {
    let mut kit = Connection::open_in_memory().unwrap();
    apply_migrations_with(&mut kit, &KIT_ONLY).unwrap();
    let kit_tables = table_names(&kit);
    let mut full = Connection::open_in_memory().unwrap();
    apply_migrations_with(&mut full, &MIGRATIONS).unwrap();

    // What belongs to an organisation (or is one).
    let scoped = [
        "organisations",
        "clients",
        "projects",
        "tasks",
        "tags",
        "zones",
        "time_entries",
    ];
    let mut found = BTreeSet::new();
    for table in table_names(&full).difference(&kit_tables) {
        let columns: Vec<String> = full
            .prepare(&format!("PRAGMA table_info(\"{table}\")"))
            .unwrap()
            .query_map([], |r| r.get(1))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for column in &columns {
            if column == "org_id" {
                found.insert((table.clone(), column.clone()));
            }
        }
        let fks: Vec<(String, String)> = full
            .prepare(&format!("PRAGMA foreign_key_list(\"{table}\")"))
            .unwrap()
            .query_map([], |r| Ok((r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for (target, from) in fks {
            if scoped.contains(&target.as_str()) {
                found.insert((table.clone(), from));
            }
        }
    }
    let listed: BTreeSet<(String, String)> = org_split::ORG_COLUMNS
        .iter()
        .map(|(t, c, _)| ((*t).to_string(), (*c).to_string()))
        .collect();
    assert_eq!(
        listed.len(),
        org_split::ORG_COLUMNS.len(),
        "a column is listed twice"
    );
    let missing: Vec<_> = found.difference(&listed).collect();
    assert!(
        missing.is_empty(),
        "decide on these in org_split::ORG_COLUMNS: {missing:?}"
    );
    // Everything listed is a real column; what the schema does not tell
    // (no foreign key) is exactly these.
    for (table, column) in &listed {
        let has: bool = full
            .query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info(?1) WHERE name = ?2",
                [table, column],
                |r| r.get(0),
            )
            .unwrap();
        assert!(has, "{table}.{column} is not a column");
    }
    let beyond: BTreeSet<_> = listed.difference(&found).cloned().collect();
    assert_eq!(
        beyond,
        BTreeSet::from([
            ("audit_log".to_string(), "subject_id".to_string()),
            ("import_map".to_string(), "local_id".to_string()),
            ("time_entries".to_string(), "taken_over_by".to_string()),
        ])
    );
}

// ---------------------------------------------------------------------------
// The split page: preview, password, backup first
// ---------------------------------------------------------------------------

/// The data of Puffin's tables as text (`fingerprint` without the kit's
/// tables, which a sign-in or a page view writes to).
async fn puffin_data(app: &App) -> Vec<String> {
    fingerprint(app)
        .await
        .into_iter()
        .filter(|line| {
            org_split::TABLES
                .iter()
                .any(|(table, _)| line.starts_with(&format!("{table}: ")))
        })
        .collect()
}

/// A browser signed in as a fixture user.
async fn signed_in<'a>(app: &'a App, name: &'static str) -> common::Web<'a> {
    let mut web = common::Web::anonymous(app);
    let res = web
        .post(
            "/login",
            &[("username", name), ("password", common::PASSWORD)],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    web
}

fn split_url(person: i64) -> String {
    format!("/settings/org/people/{person}/split")
}

/// The digest the confirm form of a page carries, if it has a form.
fn digest_in(body: &str) -> Option<String> {
    let rest = body.split("name=\"digest\" value=\"").nth(1)?;
    Some(rest.split('"').next()?.to_string())
}

/// The confirmed form as a browser sends it: the page is read first, and the
/// digest of the plan it shows goes back with the fields.
async fn post_split(
    web: &mut common::Web<'_>,
    person: i64,
    fields: &[(&str, &str)],
) -> common::Res {
    let page = web.get(&split_url(person)).await;
    let digest = digest_in(&page.body).unwrap_or_default();
    let mut form = fields.to_vec();
    if !digest.is_empty() {
        form.push(("digest", digest.as_str()));
    }
    web.post(&split_url(person), &form).await
}

/// The files in the backup folder whose name says they were made by a split.
fn split_backups(app: &App) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(app.dir.join("backups"))
        .map(|dir| {
            dir.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.contains("split") && n.ends_with(".db"))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn the_preview_shows_the_plan_and_changes_nothing() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let before = puffin_data(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    let res = alice.get(&split_url(ids.bob)).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    // What moves, what is copied and what stays, by name.
    for name in ["Kurs", "Praksis", "Kunde A", "Kunde B", "kveld", "hjemme"] {
        assert!(res.body.contains(name), "{name}: {}", res.body);
    }
    // The ones that stay are only counted, never named.
    for name in ["Trening", "Annet", "Kunde C", "ubrukt"] {
        assert!(!res.body.contains(name), "{name}: {}", res.body);
    }
    // The name field holds the person's name, the password field is empty,
    // and the form posts back to the same address.
    assert!(res.body.contains("name=\"name\""), "{}", res.body);
    assert!(res.body.contains("name=\"password\""), "{}", res.body);
    assert!(
        res.body
            .contains(&format!("action=\"{}\"", split_url(ids.bob))),
        "{}",
        res.body
    );
    // The counts of the plan: 5 entries, 1 absence, 1 zone, 1 export.
    let plan = plan_of(&app, ids.bob).await.unwrap();
    assert_eq!(
        (plan.entries, plan.absences, plan.zones, plan.exports),
        (5, 1, 1, 1)
    );
    assert!(res.body.contains("id=\"plan-counts\""), "{}", res.body);
    assert_eq!(before, puffin_data(&app).await);
    assert!(split_backups(&app).is_empty());
}

#[tokio::test]
async fn the_preview_is_in_norwegian_too() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    let res = alice
        .send(
            Request::get(split_url(ids.bob))
                .header(header::ACCEPT_LANGUAGE, "nb")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert!(
        res.body.contains("Flytt til egen organisasjon"),
        "{}",
        res.body
    );
}

#[tokio::test]
async fn only_an_instance_admin_may_split() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    // Bob is an editor and an administrator of the organisation, which is not
    // enough: moving a person out is for the instance administrator.
    common::put_in_org(&app, ids.bob, 1, true).await;
    let before = puffin_data(&app).await;
    let mut bob = signed_in(&app, "bob").await;
    assert_eq!(
        bob.get(&split_url(ids.alice)).await.status,
        StatusCode::FORBIDDEN
    );
    let res = post_split(
        &mut bob,
        ids.alice,
        &[("name", "Ny"), ("password", common::PASSWORD)],
    )
    .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    assert_eq!(before, puffin_data(&app).await);
    assert!(split_backups(&app).is_empty());
}

#[tokio::test]
async fn a_person_of_another_organisation_or_nobody_is_not_found() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let carol = add_user(&app, "carol", "editor").await;
    let other = common::add_org(&app, "Andre").await;
    common::put_in_org(&app, carol, other, false).await;
    let before = puffin_data(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    // Without switching, the other organisation does not exist for alice.
    for person in [carol, 99_999] {
        assert_eq!(
            alice.get(&split_url(person)).await.status,
            StatusCode::NOT_FOUND
        );
        let res = post_split(
            &mut alice,
            person,
            &[("name", "Ny"), ("password", common::PASSWORD)],
        )
        .await;
        assert_eq!(res.status, StatusCode::NOT_FOUND);
    }
    assert_eq!(before, puffin_data(&app).await);
    assert!(split_backups(&app).is_empty());
    let _ = ids;
}

#[tokio::test]
async fn a_post_without_the_csrf_headers_is_refused() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let before = puffin_data(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    let body = format!("name=Ny&password={}", "Puffin-Test-Pass-2026%21");
    let res = alice
        .send(
            Request::post(split_url(ids.bob))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::ORIGIN, "http://evil.example")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    assert_eq!(before, puffin_data(&app).await);
    assert!(split_backups(&app).is_empty());
}

#[tokio::test]
async fn a_wrong_password_splits_nothing_and_makes_no_backup() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let before = puffin_data(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    for password in ["feil", ""] {
        let res = post_split(
            &mut alice,
            ids.bob,
            &[("name", "Bobs org"), ("password", password)],
        )
        .await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{password}");
        // What was typed stays in the form, the password does not.
        assert!(res.body.contains("Bobs org"));
        assert!(!res.body.contains("value=\"feil\""));
    }
    assert_eq!(before, puffin_data(&app).await);
    assert!(split_backups(&app).is_empty());
}

#[tokio::test]
async fn the_password_check_is_throttled_like_the_other_dangerous_actions() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let before = puffin_data(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    for _ in 0..8 {
        let res = post_split(
            &mut alice,
            ids.bob,
            &[("name", "Bobs org"), ("password", "feil")],
        )
        .await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    // Even the right password waits now.
    let res = post_split(
        &mut alice,
        ids.bob,
        &[("name", "Bobs org"), ("password", common::PASSWORD)],
    )
    .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(res.body.contains("Too many attempts"), "{}", res.body);
    assert_eq!(before, puffin_data(&app).await);
    assert!(split_backups(&app).is_empty());
}

#[tokio::test]
async fn a_bad_name_is_refused_before_anything_is_done() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let before = puffin_data(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    let long = "x".repeat(101);
    for name in ["", "   ", long.as_str()] {
        let res = post_split(
            &mut alice,
            ids.bob,
            &[("name", name), ("password", common::PASSWORD)],
        )
        .await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{name:?}");
    }
    assert_eq!(before, puffin_data(&app).await);
    assert!(split_backups(&app).is_empty());
}

#[tokio::test]
async fn a_confirmed_split_backs_up_first_moves_and_redirects() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    let res = post_split(
        &mut alice,
        ids.bob,
        &[("name", "  Bobs org  "), ("password", common::PASSWORD)],
    )
    .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/settings/org");

    // The copy of the database was made before anything moved.
    let backups = split_backups(&app);
    assert_eq!(backups.len(), 1, "{backups:?}");
    let copy = Connection::open(&backups[0]).unwrap();
    let in_copy = |sql: &str| -> i64 { copy.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(in_copy("SELECT COUNT(*) FROM organisations"), 1);
    assert_eq!(
        in_copy(&format!(
            "SELECT org_id FROM members WHERE user_id = {}",
            ids.bob
        )),
        1
    );
    assert_eq!(in_copy("SELECT COUNT(*) FROM projects"), 4);

    // The move happened, and bob has the new organisation.
    let new = one(
        &app,
        "SELECT id FROM organisations WHERE name = 'Bobs org'".into(),
    )
    .await;
    assert_eq!(new, 2);
    assert_eq!(
        one(
            &app,
            format!("SELECT org_id FROM members WHERE user_id = {}", ids.bob)
        )
        .await,
        new
    );
    assert!(mismatches_of(&app).await.is_empty());
    // Alice stays in her own.
    assert_eq!(
        one(
            &app,
            format!("SELECT org_id FROM members WHERE user_id = {}", ids.alice)
        )
        .await,
        1
    );

    // The next page says what was done and where the copy is.
    let page = alice.get("/settings/org").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Bobs org"), "{}", page.body);
    let file = backups[0].file_name().unwrap().to_str().unwrap();
    assert!(page.body.contains(file), "{}", page.body);
}

#[tokio::test]
async fn a_split_forgets_the_waiting_upload_of_the_person() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let id = app
        .puffin
        .imports
        .put(
            ids.bob,
            1,
            now(),
            "export.json",
            export_of("m-1", "bob@example.test"),
        )
        .unwrap();
    assert!(app.puffin.imports.get(&id, ids.bob, now()).is_some());
    let mut alice = signed_in(&app, "alice").await;
    let res = post_split(
        &mut alice,
        ids.bob,
        &[("name", "Bobs org"), ("password", common::PASSWORD)],
    )
    .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(app.puffin.imports.get(&id, ids.bob, now()).is_none());
}

#[tokio::test]
async fn a_failed_backup_stops_the_split() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    // The backup folder cannot be made: a file stands where it should be.
    let dir = app.dir.join("backups");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::write(&dir, b"not a folder").unwrap();
    let before = puffin_data(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    let res = post_split(
        &mut alice,
        ids.bob,
        &[("name", "Bobs org"), ("password", common::PASSWORD)],
    )
    .await;
    assert_eq!(
        res.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        res.body
    );
    assert!(res.body.contains("backup"), "{}", res.body);
    assert_eq!(before, puffin_data(&app).await);
}

#[tokio::test]
async fn a_running_timer_or_zone_stay_is_shown_and_refuses_the_split() {
    for (extra, hint) in [
        (
            "INSERT INTO time_entries (org_id, user_id, project_id, start_at, source)
             VALUES (1, {bob}, 1, '2026-12-10T09:00:00Z', 'timer')",
            "Stop the timer first",
        ),
        (
            "INSERT INTO time_entries (org_id, user_id, project_id, start_at, source, zone_id)
             VALUES (1, {bob}, 1, '2026-12-10T08:00:00Z', 'zone', 1)",
            "Wait until the person has left the zone",
        ),
    ] {
        let (app, _) = app().await;
        let ids = fixture(&app).await;
        app.exec(extra.replace("{bob}", &ids.bob.to_string())).await;
        let before = puffin_data(&app).await;
        let mut alice = signed_in(&app, "alice").await;
        let page = alice.get(&split_url(ids.bob)).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains(hint), "{hint}: {}", page.body);
        let res = post_split(
            &mut alice,
            ids.bob,
            &[("name", "Bobs org"), ("password", common::PASSWORD)],
        )
        .await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{hint}");
        assert!(res.body.contains(hint), "{hint}: {}", res.body);
        assert_eq!(before, puffin_data(&app).await, "{hint}");
        assert!(split_backups(&app).is_empty(), "{hint}");
    }
}

#[tokio::test]
async fn the_preview_warns_about_an_instance_admin_and_an_inactive_person() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let carol = add_user(&app, "carol", "admin").await;
    app.exec(format!(
        "INSERT INTO members (user_id, org_id) VALUES ({carol}, 1);
         UPDATE users SET active = 0 WHERE id = {};",
        ids.bob
    ))
    .await;
    let mut alice = signed_in(&app, "alice").await;
    let admin = alice.get(&split_url(carol)).await;
    assert_eq!(admin.status, StatusCode::OK);
    assert!(
        admin.body.contains("is an instance administrator"),
        "{}",
        admin.body
    );
    assert!(!admin.body.contains("is not active"));
    let inactive = alice.get(&split_url(ids.bob)).await;
    assert_eq!(inactive.status, StatusCode::OK);
    assert!(inactive.body.contains("is not active"), "{}", inactive.body);
    assert!(!inactive.body.contains("is an instance administrator"));
    // Not forbidden: a warning is not a block.
    assert!(inactive.body.contains("name=\"password\""));
}

#[tokio::test]
async fn a_person_already_alone_has_nothing_to_do_and_a_second_run_changes_nothing() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    let res = post_split(
        &mut alice,
        ids.bob,
        &[("name", "Bobs org"), ("password", common::PASSWORD)],
    )
    .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(split_backups(&app).len(), 1);

    // Bob is in an organisation of his own now; alice reaches it by
    // switching, and sees that there is nothing to do.
    let switch = alice.post("/org/switch", &[("org", "2")]).await;
    assert_eq!(switch.status, StatusCode::SEE_OTHER);
    let after = puffin_data(&app).await;
    let page = alice.get(&split_url(ids.bob)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("No change"), "{}", page.body);
    assert!(!page.body.contains("name=\"password\""), "{}", page.body);
    let again = post_split(
        &mut alice,
        ids.bob,
        &[("name", "Bobs org"), ("password", common::PASSWORD)],
    )
    .await;
    assert_eq!(
        again.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        again.body
    );
    assert!(again.body.contains("No change"), "{}", again.body);
    assert_eq!(after, puffin_data(&app).await);
    // No second copy and no second organisation.
    assert_eq!(split_backups(&app).len(), 1);
    assert_eq!(
        one(&app, "SELECT COUNT(*) FROM organisations".into()).await,
        2
    );
}

#[tokio::test]
async fn the_list_of_a_refused_split_is_capped_and_holds_no_personal_text() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    // More entries than one check may list, each with text of its own.
    let mut sql = String::new();
    for n in 0..70 {
        sql.push_str(&format!(
            "INSERT INTO time_entries (org_id, user_id, project_id, description, start_at, end_at,
                                       source)
             VALUES (1, {}, 1, 'Privat beskrivelse {n}', '2026-11-{:02}T07:00:00Z',
                     '2026-11-{:02}T08:00:00Z', 'manual');",
            ids.bob,
            n % 28 + 1,
            n % 28 + 1
        ));
    }
    // A fault that rewrites every description while the entries move.
    sql.push_str(
        "CREATE TRIGGER split_probe AFTER UPDATE OF org_id ON time_entries
         BEGIN UPDATE time_entries SET description = 'Hemmelig tekst' WHERE id = NEW.id; END;",
    );
    app.exec(sql).await;
    let before = puffin_data(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    let res = post_split(
        &mut alice,
        ids.bob,
        &[("name", "Bobs org"), ("password", common::PASSWORD)],
    )
    .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(res.body.contains("id=\"integrity\""), "{}", res.body);
    // Named by id and column, never by what was written.
    assert!(res.body.contains("description"), "{}", res.body);
    for secret in [
        "Hemmelig tekst",
        "Privat beskrivelse",
        "Møte",
        "Fra solidtime",
    ] {
        assert!(!res.body.contains(secret), "{secret}: {}", res.body);
    }
    let list = res.body.split("id=\"integrity\"").nth(1).unwrap();
    let list = list.split("</ul>").next().unwrap();
    let lines = list.matches("<li").count();
    assert!(
        (1..=org_split::MAX_PER_CHECK + 1).contains(&lines),
        "{lines} lines"
    );
    assert_eq!(before, puffin_data(&app).await);
}

#[tokio::test]
async fn the_list_of_a_refused_split_is_capped_in_the_model_too() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let mut sql = String::new();
    for n in 0..70 {
        sql.push_str(&format!(
            "INSERT INTO time_entries (org_id, user_id, project_id, description, start_at, end_at,
                                       source)
             VALUES (1, {}, 1, 'Privat beskrivelse {n}', '2026-11-{:02}T07:00:00Z',
                     '2026-11-{:02}T08:00:00Z', 'manual');",
            ids.bob,
            n % 28 + 1,
            n % 28 + 1
        ));
    }
    sql.push_str(
        "CREATE TRIGGER split_probe AFTER UPDATE OF org_id ON time_entries
         BEGIN UPDATE time_entries SET description = 'Hemmelig tekst' WHERE id = NEW.id; END;",
    );
    app.exec(sql).await;
    match split(&app, ids.alice, ids.bob, "Bobs org").await {
        Err(SplitError::Integrity(list)) => {
            assert!(!list.is_empty());
            assert!(list.len() <= org_split::MAX_PER_CHECK + 1, "{}", list.len());
            for line in list.iter().filter(|l| *l != "and more of the same kind") {
                assert!(line.starts_with("entry "), "{line}");
                assert!(line.contains("description"), "{line}");
                assert!(
                    !line.contains("Hemmelig") && !line.contains("Privat"),
                    "{line}"
                );
            }
        }
        other => panic!("{other:?}"),
    }
    // The same for a check of references: at most MAX_PER_CHECK lines, and no
    // text of the rows.
    app.exec("DROP TRIGGER split_probe".into()).await;
    let new = split_bob(&app, &ids).await;
    app.exec(format!(
        "UPDATE time_entries SET org_id = 1 WHERE user_id = {}",
        ids.bob
    ))
    .await;
    let found = mismatches_of(&app).await;
    let of_org: Vec<_> = found
        .iter()
        .filter(|m| m.contains("(org_id)") && m.starts_with("time_entries"))
        .collect();
    assert!(of_org.len() > 1 && of_org.len() <= org_split::MAX_PER_CHECK + 1);
    assert!(found.iter().all(|m| !m.contains("Privat")), "{found:?}");
    let _ = new;
}

#[tokio::test]
async fn a_changed_break_is_named_by_id_and_column() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    app.exec(
        "CREATE TRIGGER split_probe AFTER UPDATE OF org_id ON time_entries WHEN NEW.id = 201
         BEGIN UPDATE breaks SET minutes = 99 WHERE entry_id = 201; END;"
            .into(),
    )
    .await;
    match split(&app, ids.alice, ids.bob, "Bobs org").await {
        Err(SplitError::Integrity(list)) => {
            assert!(
                list.iter()
                    .any(|m| m.starts_with("break ") && m.contains("minutes")),
                "{list:?}"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn the_person_page_links_to_the_split_for_an_instance_admin_only() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let carol = add_user(&app, "carol", "editor").await;
    app.exec(format!(
        "INSERT INTO members (user_id, org_id) VALUES ({carol}, 1)"
    ))
    .await;
    common::put_in_org(&app, ids.bob, 1, true).await;
    let mut alice = signed_in(&app, "alice").await;
    let page = alice
        .get(&format!("/settings/org/people/{}", ids.bob))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body
            .contains(&format!("href=\"{}\"", split_url(ids.bob))),
        "{}",
        page.body
    );
    let mut bob = signed_in(&app, "bob").await;
    let page = bob.get(&format!("/settings/org/people/{carol}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("/split"), "{}", page.body);
}

/// Starts the failure that undoes every split after the move: a description
/// is rewritten, so the check afterwards finds it.
const BREAK_THE_MOVE: &str = "CREATE TRIGGER split_probe AFTER UPDATE OF org_id ON time_entries
     BEGIN UPDATE time_entries SET description = 'Hemmelig tekst' WHERE id = NEW.id; END;";

#[tokio::test]
async fn two_confirmed_posts_at_once_split_once() {
    // A double click, or two tabs: both requests carry a valid form. Repeated,
    // because the order they meet in varies.
    for round in 0..8 {
        let (app, _) = app().await;
        let ids = fixture(&app).await;
        let mut first = signed_in(&app, "alice").await;
        let mut second = signed_in(&app, "alice").await;
        let digest_a = digest_in(&first.get(&split_url(ids.bob)).await.body).unwrap();
        let digest_b = digest_in(&second.get(&split_url(ids.bob)).await.body).unwrap();
        let fa = [
            ("name", "Bobs org"),
            ("password", common::PASSWORD),
            ("digest", digest_a.as_str()),
        ];
        let fb = [
            ("name", "Bobs org"),
            ("password", common::PASSWORD),
            ("digest", digest_b.as_str()),
        ];
        let url = split_url(ids.bob);
        let (a, b) = tokio::join!(first.post(&url, &fa), second.post(&url, &fb));
        assert_eq!(a.status, StatusCode::SEE_OTHER, "{round}: {}", a.body);
        assert_eq!(b.status, StatusCode::SEE_OTHER, "{round}: {}", b.body);
        assert_eq!(a.header("location"), "/settings/org");
        assert_eq!(b.header("location"), "/settings/org");

        // One copy, one split.
        assert_eq!(split_backups(&app).len(), 1, "{round}");
        assert_eq!(
            one(&app, "SELECT COUNT(*) FROM organisations".into()).await,
            2,
            "{round}"
        );
        assert_eq!(
            one(
                &app,
                format!("SELECT org_id FROM members WHERE user_id = {}", ids.bob)
            )
            .await,
            2,
            "{round}"
        );
        assert!(mismatches_of(&app).await.is_empty(), "{round}");

        // One of them is told it was done, the other that it already was.
        let pages = [
            first.get("/settings/org").await.body,
            second.get("/settings/org").await.body,
        ];
        let done = pages
            .iter()
            .filter(|p| p.contains("now has an organisation of their own"))
            .count();
        let already = pages
            .iter()
            .filter(|p| p.contains("already been moved"))
            .count();
        assert_eq!((done, already), (1, 1), "{round}");
        for page in &pages {
            assert!(!page.contains("could not be written"), "{round}");
        }
    }
}

#[tokio::test]
async fn a_late_second_post_after_the_split_is_told_it_was_done() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    let digest = digest_in(&alice.get(&split_url(ids.bob)).await.body).unwrap();
    let fields = [
        ("name", "Bobs org"),
        ("password", common::PASSWORD),
        ("digest", digest.as_str()),
    ];
    let first = alice.post(&split_url(ids.bob), &fields).await;
    assert_eq!(first.status, StatusCode::SEE_OTHER, "{}", first.body);
    // The same form again, after the first went through: not a 404 and not
    // a second copy.
    let again = alice.post(&split_url(ids.bob), &fields).await;
    assert_eq!(again.status, StatusCode::SEE_OTHER, "{}", again.body);
    assert_eq!(again.header("location"), "/settings/org");
    let page = alice.get("/settings/org").await;
    assert!(page.body.contains("already been moved"), "{}", page.body);
    assert_eq!(split_backups(&app).len(), 1);
    assert_eq!(
        one(&app, "SELECT COUNT(*) FROM organisations".into()).await,
        2
    );
    // A person who never was in the organisation is still not found.
    assert_eq!(
        alice.post(&split_url(99_999), &fields).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_plan_that_changed_since_the_page_was_drawn_is_shown_again_first() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    let old = digest_in(&alice.get(&split_url(ids.bob)).await.body).unwrap();
    // Bob logs more time while the form is open.
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, project_id, description, start_at, end_at,
                                   source)
         VALUES (1, {}, 1, 'Mer', '2026-12-10T07:00:00Z', '2026-12-10T08:00:00Z', 'manual')",
        ids.bob
    ))
    .await;
    let before = puffin_data(&app).await;
    let res = alice
        .post(
            &split_url(ids.bob),
            &[
                ("name", "Bobs org"),
                ("password", common::PASSWORD),
                ("digest", old.as_str()),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(res.body.contains("The plan changed"), "{}", res.body);
    // Nothing was done and no copy was made. What was typed stays, and the
    // form carries the new plan.
    assert_eq!(before, puffin_data(&app).await);
    assert!(split_backups(&app).is_empty());
    assert!(res.body.contains("Bobs org"));
    let fresh = digest_in(&res.body).unwrap();
    assert_ne!(fresh, old);
    // The password was not counted as an attempt, and the new form goes
    // through.
    let ok = alice
        .post(
            &split_url(ids.bob),
            &[
                ("name", "Bobs org"),
                ("password", common::PASSWORD),
                ("digest", fresh.as_str()),
            ],
        )
        .await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER, "{}", ok.body);
    assert_eq!(split_backups(&app).len(), 1);
}

#[tokio::test]
async fn a_form_without_a_digest_is_shown_the_plan_again() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    let res = alice
        .post(
            &split_url(ids.bob),
            &[("name", "Bobs org"), ("password", common::PASSWORD)],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(res.body.contains("The plan changed"), "{}", res.body);
    assert!(split_backups(&app).is_empty());
}

#[tokio::test]
async fn a_move_refused_after_the_copy_says_so_and_a_retry_does_not_pile_up_copies() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    app.exec(BREAK_THE_MOVE.into()).await;
    let before = puffin_data(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    for round in 0..2 {
        let res = post_split(
            &mut alice,
            ids.bob,
            &[("name", "Bobs org"), ("password", common::PASSWORD)],
        )
        .await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
        // The page says a copy was written, and where.
        let copies = split_backups(&app);
        assert_eq!(copies.len(), 1, "round {round}: {copies:?}");
        let file = copies[0].file_name().unwrap().to_str().unwrap();
        assert!(res.body.contains(file), "{file}: {}", res.body);
        assert!(
            res.body.contains("Nothing was moved"),
            "round {round}: {}",
            res.body
        );
        assert_eq!(before, puffin_data(&app).await);
    }
    // The fault goes away: the retry moves, and the folder holds the one
    // copy of that run.
    app.exec("DROP TRIGGER split_probe".into()).await;
    let res = post_split(
        &mut alice,
        ids.bob,
        &[("name", "Bobs org"), ("password", common::PASSWORD)],
    )
    .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(split_backups(&app).len(), 1);
    // A refusal before the copy still leaves no file (the person is alone
    // now), and the copy of the finished split stays.
    alice.post("/org/switch", &[("org", "2")]).await;
    let alone = post_split(
        &mut alice,
        ids.bob,
        &[("name", "Igjen"), ("password", common::PASSWORD)],
    )
    .await;
    assert_eq!(alone.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(split_backups(&app).len(), 1);
}

#[tokio::test]
async fn a_viewer_is_refused_on_both_the_page_and_the_post() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let vera = add_user(&app, "vera", "viewer").await;
    common::put_in_org(&app, vera, 1, false).await;
    let before = puffin_data(&app).await;
    let mut web = signed_in(&app, "vera").await;
    assert_eq!(
        web.get(&split_url(ids.bob)).await.status,
        StatusCode::FORBIDDEN
    );
    let res = web
        .post(
            &split_url(ids.bob),
            &[("name", "Ny"), ("password", common::PASSWORD)],
        )
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    assert_eq!(before, puffin_data(&app).await);
    assert!(split_backups(&app).is_empty());
    assert_eq!(
        one(&app, "SELECT COUNT(*) FROM organisations".into()).await,
        1
    );
}

#[tokio::test]
async fn a_switched_instance_admin_reaches_the_people_of_the_organisation_they_work_in() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let other = common::add_org(&app, "Andre").await;
    let carol = add_user(&app, "carol", "editor").await;
    let dave = add_user(&app, "dave", "editor").await;
    common::put_in_org(&app, carol, other, true).await;
    common::put_in_org(&app, dave, other, false).await;
    let mut alice = signed_in(&app, "alice").await;
    let switch = alice
        .post("/org/switch", &[("org", &other.to_string())])
        .await;
    assert_eq!(switch.status, StatusCode::SEE_OTHER);
    let before = puffin_data(&app).await;

    // Bob belongs to the organisation alice came from: not found while she
    // works in the other one, and nothing happens to him.
    assert_eq!(
        alice.get(&split_url(ids.bob)).await.status,
        StatusCode::NOT_FOUND
    );
    let res = alice
        .post(
            &split_url(ids.bob),
            &[("name", "Ny"), ("password", common::PASSWORD)],
        )
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{}", res.body);
    assert_eq!(before, puffin_data(&app).await);
    assert!(split_backups(&app).is_empty());

    // Dave belongs to the organisation she works in: the page opens, and the
    // split takes him out of that one.
    let page = alice.get(&split_url(dave)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let res = post_split(
        &mut alice,
        dave,
        &[("name", "Daves org"), ("password", common::PASSWORD)],
    )
    .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let org_of_user = |user: i64| format!("SELECT org_id FROM members WHERE user_id = {user}");
    let new = one(&app, org_of_user(dave)).await;
    assert!(new != other && new != 1, "{new}");
    assert_eq!(one(&app, org_of_user(carol)).await, other);
    assert_eq!(one(&app, org_of_user(ids.bob)).await, 1);
    assert_eq!(one(&app, org_of_user(ids.alice)).await, 1);
    assert_eq!(split_backups(&app).len(), 1);
    assert!(mismatches_of(&app).await.is_empty());
}

#[tokio::test]
async fn fields_beyond_the_name_and_password_are_ignored() {
    let (app, _) = app().await;
    let ids = fixture(&app).await;
    let mut alice = signed_in(&app, "alice").await;
    let res = post_split(
        &mut alice,
        ids.bob,
        &[
            ("name", "Bobs org"),
            ("password", common::PASSWORD),
            // Nothing of this decides who is moved, or where.
            ("id", &ids.alice.to_string()),
            ("user_id", &ids.alice.to_string()),
            ("person", &ids.alice.to_string()),
            ("org_id", "1"),
            ("entries", "999"),
            ("actor", &ids.bob.to_string()),
        ],
    )
    .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let org_of_user = |user: i64| format!("SELECT org_id FROM members WHERE user_id = {user}");
    assert_eq!(one(&app, org_of_user(ids.bob)).await, 2);
    assert_eq!(one(&app, org_of_user(ids.alice)).await, 1);
    assert_eq!(
        one(&app, "SELECT COUNT(*) FROM organisations".into()).await,
        2
    );
    assert!(mismatches_of(&app).await.is_empty());
}
