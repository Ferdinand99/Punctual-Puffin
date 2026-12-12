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
