//! Upgrading a database made before client and tag names had a key
//! (migration 0004): the result must be the schema a fresh database gets,
//! with every existing name keyed, and the new index must hold.

use punctual_puffin::db::MIGRATIONS;
use rusqlite::Connection;
use vole_kit::db::migrate::{self, MigrationError, MigrationSet, apply_migrations_with};

/// The schema main had before 0004: migrations 0001 and 0002.
fn before_the_keys() -> Vec<(String, String)> {
    (MIGRATIONS.migrations)()
        .into_iter()
        .filter(|(name, _)| name == "0001_puffin.sql" || name == "0002_zone_reconcile.sql")
        .collect()
}

fn nothing_after(_: &mut Connection) -> Result<(), MigrationError> {
    Ok(())
}

static OLD: MigrationSet = MigrationSet {
    core: migrate::CORE,
    adopt_core: None,
    migrations: before_the_keys,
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
fn a_database_from_before_the_keys_upgrades_to_the_fresh_one() {
    let mut old = open();
    apply_migrations_with(&mut old, &OLD).unwrap();
    // Names as the first schema allowed them: unique ignoring ASCII case
    // only, so "Øl" and "øl" could both exist (no page made any, but SQL
    // could).
    old.execute_batch(
        "INSERT INTO clients (org_id, name) VALUES (1, 'Kommune'), (1, 'ØL'), (1, 'øl');
         INSERT INTO tags (org_id, name) VALUES (1, 'OnSite'), (1, 'morning');
         INSERT INTO organisations (id, name) VALUES (2, 'Andre');
         INSERT INTO tags (org_id, name) VALUES (2, 'onsite');",
    )
    .unwrap();
    let applied = apply_migrations_with(&mut old, &MIGRATIONS).unwrap();
    assert!(
        applied.contains(&"0004_clients_tags.sql".to_string()),
        "{applied:?}"
    );

    let mut fresh = open();
    apply_migrations_with(&mut fresh, &MIGRATIONS).unwrap();
    assert_eq!(schema(&old), schema(&fresh));

    // Every existing name has the key SQLite can make: its ASCII-lowered
    // name, which is what the old uniqueness compared (the Ø stays).
    let keys = |sql: &str| -> Vec<(String, String)> {
        old.prepare(sql)
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(
        keys("SELECT name, name_key FROM clients ORDER BY id"),
        [
            ("Kommune".to_string(), "kommune".to_string()),
            ("ØL".to_string(), "Øl".to_string()),
            ("øl".to_string(), "øl".to_string()),
        ]
    );
    assert_eq!(
        keys("SELECT name, name_key FROM tags ORDER BY id"),
        [
            ("OnSite".to_string(), "onsite".to_string()),
            ("morning".to_string(), "morning".to_string()),
            ("onsite".to_string(), "onsite".to_string()),
        ]
    );
    // Running it again changes nothing.
    assert!(
        apply_migrations_with(&mut old, &MIGRATIONS)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn the_key_index_is_per_organisation() {
    let mut c = open();
    apply_migrations_with(&mut c, &MIGRATIONS).unwrap();
    c.execute_batch(
        "INSERT INTO organisations (id, name) VALUES (2, 'Andre');
         INSERT INTO tags (org_id, name, name_key) VALUES (1, 'Øl', 'øl'), (2, 'Øl', 'øl');",
    )
    .unwrap();
    let err = c
        .execute(
            "INSERT INTO tags (org_id, name, name_key) VALUES (1, 'øl', 'øl')",
            [],
        )
        .unwrap_err();
    assert!(err.to_string().contains("UNIQUE"), "{err}");
}
