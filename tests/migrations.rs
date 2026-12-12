//! Upgrading a database made by an earlier schema: the result must be the
//! schema a fresh database gets, with the new columns filled in.

use punctual_puffin::db::MIGRATIONS;
use rusqlite::Connection;
use vole_kit::db::migrate::{self, MigrationError, MigrationSet, apply_migrations_with};

/// Only the first migration: the schema the first test installs run.
fn only_the_first() -> Vec<(String, String)> {
    (MIGRATIONS.migrations)()
        .into_iter()
        .filter(|(name, _)| name == "0001_puffin.sql")
        .collect()
}

/// The first two migrations: the schema with zone reconciliation.
fn up_to_the_second() -> Vec<(String, String)> {
    (MIGRATIONS.migrations)()
        .into_iter()
        .filter(|(name, _)| name == "0001_puffin.sql" || name == "0002_zone_reconcile.sql")
        .collect()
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

static FIRST: MigrationSet = MigrationSet {
    core: migrate::CORE,
    adopt_core: None,
    migrations: only_the_first,
    fk_off_marker: "-- pf:foreign_keys=off",
    baseline: None,
    after: nothing_after,
};

static SECOND: MigrationSet = MigrationSet {
    core: migrate::CORE,
    adopt_core: None,
    migrations: up_to_the_second,
    fk_off_marker: "-- pf:foreign_keys=off",
    baseline: None,
    after: nothing_after,
};

static SIXTH: MigrationSet = MigrationSet {
    core: migrate::CORE,
    adopt_core: None,
    migrations: up_to_the_sixth,
    fk_off_marker: "-- pf:foreign_keys=off",
    baseline: None,
    after: nothing_after,
};

type SchemaRow = (String, String, String, Option<String>);

fn schema(c: &Connection) -> Vec<SchemaRow> {
    let mut stmt = c
        .prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_master
              WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
        )
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn open() -> Connection {
    let c = Connection::open_in_memory().unwrap();
    c.pragma_update(None, "foreign_keys", true).unwrap();
    c
}

#[test]
fn a_database_from_the_first_schema_upgrades_to_the_fresh_one() {
    let mut old = open();
    apply_migrations_with(&mut old, &FIRST).unwrap();
    // A zone and a zone entry made before the upgrade.
    old.execute_batch(
        "INSERT INTO users (username, password_hash, role) VALUES ('alice', 'x', 'editor');
         INSERT INTO zones (org_id, user_id, public_id, name, created_at)
         VALUES (1, 1, 'pz_aaaaaaaaaaaaaaaa', 'Site', '2026-12-01T08:00:00Z');
         INSERT INTO time_entries (org_id, user_id, start_at, end_at, source, zone_id)
         VALUES (1, 1, '2026-12-02T07:00:00Z', '2026-12-02T15:00:00Z', 'zone', 1);
         INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES (1, 1, '2026-12-03T07:00:00Z', '2026-12-03T15:00:00Z', 'manual');",
    )
    .unwrap();
    let before = jiff::Timestamp::now().as_second();
    let applied = apply_migrations_with(&mut old, &MIGRATIONS).unwrap();
    let after = jiff::Timestamp::now().as_second();
    // Every migration after the first, in order.
    let later: Vec<String> = (MIGRATIONS.migrations)()
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| name != "0001_puffin.sql")
        .collect();
    assert_eq!(applied, later);

    let mut fresh = open();
    apply_migrations_with(&mut fresh, &MIGRATIONS).unwrap();
    assert_eq!(schema(&old), schema(&fresh));

    // Existing zones make entries from the upgrade on (an earlier version
    // may have linked, switched or archived them since they were made);
    // existing zone entries belong to the stay that starts where they start.
    let since: String = old
        .query_row("SELECT active_since FROM zones WHERE id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    let since: jiff::Timestamp = since.parse().unwrap();
    assert!(
        (before..=after).contains(&since.as_second()),
        "{since} is not the time of the upgrade"
    );
    let starts: Vec<Option<String>> = old
        .prepare("SELECT zone_start_at FROM time_entries ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(starts, vec![Some("2026-12-02T07:00:00Z".to_string()), None]);
    // Running it again changes nothing.
    assert!(
        apply_migrations_with(&mut old, &MIGRATIONS)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_database_with_zone_reconciliation_upgrades_to_the_fresh_one() {
    let mut old = open();
    apply_migrations_with(&mut old, &SECOND).unwrap();
    // Refused stays and deleted hours from before the upgrade (the second
    // tombstone is gone again before it).
    old.execute_batch(
        "INSERT INTO users (username, password_hash, role) VALUES ('alice', 'x', 'editor');
         INSERT INTO zones (org_id, user_id, public_id, name, created_at)
         VALUES (1, 1, 'pz_aaaaaaaaaaaaaaaa', 'Site', '2026-12-01T08:00:00Z');
         INSERT INTO zone_refusals (zone_id, user_id, zone_start_at, created_at)
         VALUES (1, 1, '2026-12-02T07:00:00Z', '2026-12-02T08:00:00Z'),
                (1, 1, '2026-12-01T07:00:00Z', '2026-12-01T08:00:00Z');
         INSERT INTO zone_tombstones (id, zone_id, user_id, zone_start_at, from_at,
                                      zone_end_at, created_at)
         VALUES (1, 1, 1, '2026-12-02T07:00:00Z', '2026-12-02T07:00:00Z',
                 '2026-12-02T09:00:00Z', '2026-12-02T10:00:00Z'),
                (2, 1, 1, '2026-12-03T07:00:00Z', '2026-12-03T07:00:00Z',
                 NULL, '2026-12-03T10:00:00Z');
         DELETE FROM zone_tombstones WHERE id = 2;",
    )
    .unwrap();
    let before = jiff::Timestamp::now().as_second();
    let applied = apply_migrations_with(&mut old, &MIGRATIONS).unwrap();
    let after = jiff::Timestamp::now().as_second();
    // Every migration after the second, in order.
    let later: Vec<String> = (MIGRATIONS.migrations)()
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| name.as_str() > "0002_zone_reconcile.sql")
        .collect();
    assert_eq!(applied, later);

    let mut fresh = open();
    apply_migrations_with(&mut fresh, &MIGRATIONS).unwrap();
    assert_eq!(schema(&old), schema(&fresh));

    // Every refusal is kept, with an id (oldest first), and counts as seen
    // at the upgrade (earlier versions also recorded stays only the zone's
    // own entries covered).
    let refusals: Vec<(i64, String, Option<String>)> = old
        .prepare("SELECT id, zone_start_at, seen_at FROM zone_refusals ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let ids: Vec<(i64, &str)> = refusals.iter().map(|r| (r.0, r.1.as_str())).collect();
    assert_eq!(
        ids,
        vec![(1, "2026-12-01T07:00:00Z"), (2, "2026-12-02T07:00:00Z")]
    );
    for (_, _, seen) in &refusals {
        let seen: jiff::Timestamp = seen.as_deref().expect("seen").parse().unwrap();
        assert!(
            (before..=after).contains(&seen.as_second()),
            "{seen} is not the time of the upgrade"
        );
    }
    // A refused stay is still refused once.
    assert_eq!(
        old.execute(
            "INSERT OR IGNORE INTO zone_refusals (zone_id, user_id, zone_start_at, created_at)
             VALUES (1, 1, '2026-12-02T07:00:00Z', '2026-12-04T08:00:00Z')",
            [],
        )
        .unwrap(),
        0
    );
    // Tombstones keep their ids and rows, and from the upgrade on an id is
    // never taken twice.
    let kept: Vec<(i64, Option<String>)> = old
        .prepare("SELECT id, zone_end_at FROM zone_tombstones ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(kept, vec![(1, Some("2026-12-02T09:00:00Z".to_string()))]);
    old.execute_batch(
        "INSERT INTO zone_tombstones (zone_id, user_id, zone_start_at, from_at, created_at)
         VALUES (1, 1, '2026-12-05T07:00:00Z', '2026-12-05T07:00:00Z', '2026-12-05T10:00:00Z');
         DELETE FROM zone_tombstones WHERE id = 2;
         INSERT INTO zone_tombstones (zone_id, user_id, zone_start_at, from_at, created_at)
         VALUES (1, 1, '2026-12-06T07:00:00Z', '2026-12-06T07:00:00Z', '2026-12-06T10:00:00Z');",
    )
    .unwrap();
    let ids: Vec<i64> = old
        .prepare("SELECT id FROM zone_tombstones ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(ids, vec![1, 3]);
    // Running it again changes nothing.
    assert!(
        apply_migrations_with(&mut old, &MIGRATIONS)
            .unwrap()
            .is_empty()
    );
}

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn a_database_from_0006_upgrades_to_the_fresh_one() {
    let mut old = open();
    apply_migrations_with(&mut old, &SIXTH).unwrap();
    // Two members of the one organisation, made before the upgrade.
    old.execute_batch(
        "INSERT INTO users (username, password_hash, role) VALUES ('alice', 'x', 'admin');
         INSERT INTO users (username, password_hash, role) VALUES ('bob', 'x', 'editor');
         INSERT INTO members (user_id, org_id) VALUES (1, 1), (2, 1);",
    )
    .unwrap();
    let applied = apply_migrations_with(&mut old, &MIGRATIONS).unwrap();
    assert_eq!(applied, vec!["0007_orgs.sql".to_string()]);

    let mut fresh = open();
    apply_migrations_with(&mut fresh, &MIGRATIONS).unwrap();
    assert_eq!(schema(&old), schema(&fresh));

    // The upgrade changes the schema only: nobody becomes an organisation
    // administrator and nothing moves.
    assert_eq!(
        count(&old, "SELECT COUNT(*) FROM members WHERE org_admin = 0"),
        2
    );
    assert_eq!(
        count(&old, "SELECT COUNT(*) FROM members WHERE org_id = 1"),
        2
    );
    assert_eq!(count(&old, "SELECT COUNT(*) FROM organisations"), 1);
    // The flag is a boolean, and the new index exists.
    assert!(
        old.execute("UPDATE members SET org_admin = 2 WHERE user_id = 1", [])
            .is_err()
    );
    assert_eq!(
        count(
            &old,
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'members_org'"
        ),
        1
    );
    // Running it again changes nothing.
    assert!(
        apply_migrations_with(&mut old, &MIGRATIONS)
            .unwrap()
            .is_empty()
    );
}

/// Every trigger in the database, as `(name, table, sql)`.
fn triggers(c: &Connection) -> Vec<(String, String, String)> {
    c.prepare("SELECT name, tbl_name, sql FROM sqlite_master WHERE type = 'trigger' ORDER BY name")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// SQLite drops a table's triggers when a migration rebuilds the table, and
/// nothing would notice: deleted workouts and imported entries would come
/// back. Every start puts each of Puffin's triggers back, exactly as the
/// migrations made them.
#[test]
fn a_start_puts_back_every_dropped_trigger() {
    let mut db = open();
    apply_migrations_with(&mut db, &MIGRATIONS).unwrap();
    let fresh = triggers(&db);
    let names: Vec<&str> = fresh.iter().map(|(name, _, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "clients_name_key_default",
            "entries_dismiss_workout",
            "entries_import_tombstone",
            "tags_name_key_default",
            "users_delete_import_links",
        ]
    );
    for name in &names {
        db.execute_batch(&format!("DROP TRIGGER {name};")).unwrap();
    }
    assert!(triggers(&db).is_empty());
    // A restart applies nothing and puts them all back.
    assert!(
        apply_migrations_with(&mut db, &MIGRATIONS)
            .unwrap()
            .is_empty()
    );
    assert_eq!(triggers(&db), fresh);
    let mut other = open();
    apply_migrations_with(&mut other, &MIGRATIONS).unwrap();
    assert_eq!(schema(&db), schema(&other));

    // And they work again.
    db.execute_batch(
        "INSERT INTO users (username, password_hash, role) VALUES ('alice', 'x', 'editor');
         INSERT INTO clients (org_id, name) VALUES (1, 'Acme');
         INSERT INTO tags (org_id, name) VALUES (1, 'Travel');",
    )
    .unwrap();
    let keys: (String, String) = db
        .query_row(
            "SELECT (SELECT name_key FROM clients), (SELECT name_key FROM tags)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(keys, ("acme".to_string(), "travel".to_string()));
    db.execute_batch(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES (1, 1, '2026-12-02T07:00:00Z', '2026-12-02T08:00:00Z', 'workout');
         INSERT INTO workouts (user_id, dedupe_key, origin, start_at, duration_s,
                               activity_type, entry_id, first_seen_at, last_seen_at)
         VALUES (1, 'x:garmin:1', 'garmin', '2026-12-02T07:00:00Z', 3600, 'running',
                 1, '2026-12-02T09:00:00Z', '2026-12-02T09:00:00Z');
         INSERT INTO time_entries (org_id, user_id, start_at, end_at, source,
                                   external_source, external_id)
         VALUES (1, 1, '2026-12-03T07:00:00Z', '2026-12-03T08:00:00Z', 'import',
                 'solidtime', 'e-1');
         DELETE FROM time_entries;",
    )
    .unwrap();
    let dismissed: bool = db
        .query_row("SELECT dismissed FROM workouts", [], |r| r.get(0))
        .unwrap();
    assert!(
        dismissed,
        "the deleted workout entry did not dismiss its workout"
    );
    let tombstones: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM import_tombstones WHERE external_id = 'e-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tombstones, 1);
}
