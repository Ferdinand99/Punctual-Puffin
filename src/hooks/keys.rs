//! Webhook keys: what Home Assistant (and later the workout input) sends in
//! `Authorization: Bearer pfh_…`.
//!
//! A key belongs to one person and one input ([`HookKind`]): a zone key can
//! only report zone events, a workout key only workouts. The key is shown
//! once when it is made; only its SHA-256 is stored (it is a random secret of
//! about 256 bits, so no slow hash is needed, and it can be looked up by its
//! hash). A key can be revoked; a revoked key, or a key of a person who is
//! switched off, no longer works.

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::json;
use vole_kit::auth::tokens;

use crate::audit::{self, Actor, Subject};
use crate::db::{parse_ts_at, ts};
use crate::org;
use crate::product::{HOOK_KEY_PREFIX, TOKEN_PREFIX};

/// The longest label, in characters.
pub const LABEL_MAX_CHARS: usize = 100;
/// Characters kept after the prefix for the list (`pfh_AbC123`).
const DISPLAY_BODY_LEN: usize = 6;

/// Which input a key is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    /// Zone events (`POST /api/hooks/ha`).
    Zone,
    /// Workouts.
    Workout,
}

impl HookKind {
    /// The text stored in `hook_keys.kind`.
    pub fn as_str(&self) -> &'static str {
        match self {
            HookKind::Zone => "zone",
            HookKind::Workout => "workout",
        }
    }

    /// The kind stored as `s`, or `None` for anything else.
    pub fn parse(s: &str) -> Option<HookKind> {
        match s {
            "zone" => Some(HookKind::Zone),
            "workout" => Some(HookKind::Workout),
            _ => None,
        }
    }
}

/// A key just made: `key` is shown once and never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewKey {
    pub id: i64,
    pub key: String,
    pub prefix: String,
}

/// A key as the list shows it (never the key itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookKey {
    pub id: i64,
    pub user_id: i64,
    pub kind: HookKind,
    pub label: String,
    /// The start of the key (`pfh_AbC123`), to tell keys apart.
    pub prefix: String,
    pub created_at: Timestamp,
    pub last_used_at: Option<Timestamp>,
    pub revoked_at: Option<Timestamp>,
}

impl HookKey {
    /// Whether the key still works.
    pub fn is_active(&self) -> bool {
        self.revoked_at.is_none()
    }
}

/// A new random key: `pfh_` and 43 base62 characters from the kit's token
/// generator (OS-seeded, about 256 bits).
fn generate() -> String {
    let api = tokens::generate();
    let body = api.strip_prefix(TOKEN_PREFIX).unwrap_or(&api);
    format!("{HOOK_KEY_PREFIX}{body}")
}

/// Cheap shape check before touching the database.
pub fn is_well_formed(key: &str) -> bool {
    key.strip_prefix(HOOK_KEY_PREFIX).is_some_and(|body| {
        body.len() == tokens::TOKEN_BODY_LEN && body.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// Compares two byte strings in time that depends only on their lengths.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Makes a key of `kind` for `user_id` with `label` (trimmed, cut to
/// [`LABEL_MAX_CHARS`]) and returns it; only its hash is stored. `at` is the
/// app's clock.
pub fn create(
    conn: &Connection,
    at: Timestamp,
    actor: Actor,
    user_id: i64,
    kind: HookKind,
    label: &str,
) -> rusqlite::Result<NewKey> {
    let label: String = label.trim().chars().take(LABEL_MAX_CHARS).collect();
    let key = generate();
    let prefix: String = key
        .chars()
        .take(HOOK_KEY_PREFIX.len() + DISPLAY_BODY_LEN)
        .collect();
    crate::db::write(conn, || {
        conn.execute(
            "INSERT INTO hook_keys (user_id, kind, label, key_hash, key_prefix, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                user_id,
                kind.as_str(),
                label,
                tokens::hash(&key),
                prefix,
                ts(at)
            ],
        )?;
        let id = conn.last_insert_rowid();
        audit::record_at(
            conn,
            org::member_org(conn, user_id)?,
            at,
            actor,
            Some(user_id),
            Subject::HookKey(id),
            "create",
            None,
            Some(&json!({ "kind": kind.as_str(), "label": label, "prefix": prefix })),
        )?;
        Ok(NewKey {
            id,
            key: key.clone(),
            prefix: prefix.clone(),
        })
    })
}

/// Revokes key `id` of `user_id`. `false` when the person has no such key
/// (another person's key is not found either); revoking twice keeps the
/// first time.
pub fn revoke(
    conn: &Connection,
    at: Timestamp,
    actor: Actor,
    user_id: i64,
    id: i64,
) -> rusqlite::Result<bool> {
    crate::db::write(conn, || {
        let Some(key) = get(conn, user_id, id)? else {
            return Ok(false);
        };
        if key.revoked_at.is_some() {
            return Ok(true);
        }
        conn.execute(
            "UPDATE hook_keys SET revoked_at = ?2 WHERE id = ?1",
            params![id, ts(at)],
        )?;
        audit::record_at(
            conn,
            org::member_org(conn, user_id)?,
            at,
            actor,
            Some(user_id),
            Subject::HookKey(id),
            "revoke",
            Some(&json!({ "kind": key.kind.as_str(), "label": key.label, "prefix": key.prefix })),
            None,
        )?;
        Ok(true)
    })
}

const SELECT: &str = "SELECT id, user_id, kind, label, key_prefix, created_at, last_used_at,
        revoked_at FROM hook_keys";

fn key_row(r: &Row<'_>) -> rusqlite::Result<HookKey> {
    let kind: String = r.get(2)?;
    let opt_ts = |i: usize| -> rusqlite::Result<Option<Timestamp>> {
        r.get::<_, Option<String>>(i)?
            .map(|s| parse_ts_at(&s, i))
            .transpose()
    };
    Ok(HookKey {
        id: r.get(0)?,
        user_id: r.get(1)?,
        kind: HookKind::parse(&kind).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                format!("not a hook key kind ({kind:?})").into(),
            )
        })?,
        label: r.get(3)?,
        prefix: r.get(4)?,
        created_at: parse_ts_at(&r.get::<_, String>(5)?, 5)?,
        last_used_at: opt_ts(6)?,
        revoked_at: opt_ts(7)?,
    })
}

/// Key `id` if it is one of `user_id`'s.
pub fn get(conn: &Connection, user_id: i64, id: i64) -> rusqlite::Result<Option<HookKey>> {
    conn.query_row(
        &format!("{SELECT} WHERE id = ?1 AND user_id = ?2"),
        params![id, user_id],
        key_row,
    )
    .optional()
}

/// The keys of `user_id`, working ones first, newest first.
pub fn list(conn: &Connection, user_id: i64) -> rusqlite::Result<Vec<HookKey>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE user_id = ?1 ORDER BY revoked_at IS NOT NULL, id DESC"
    ))?;
    stmt.query_map(params![user_id], key_row)?.collect()
}

/// The key id and person for `key` when it is a working key of `kind` of an
/// active person; `None` otherwise (wrong shape, unknown, revoked, another
/// kind, or the person is switched off). Notes the use at `at`.
pub fn authenticate(
    conn: &Connection,
    at: Timestamp,
    key: &str,
    kind: HookKind,
) -> rusqlite::Result<Option<(i64, i64)>> {
    if !is_well_formed(key) {
        return Ok(None);
    }
    let hash = tokens::hash(key);
    let found: Option<(i64, i64, String, String)> = conn
        .query_row(
            "SELECT k.id, k.user_id, k.kind, k.key_hash
               FROM hook_keys k JOIN users u ON u.id = k.user_id
              WHERE k.key_hash = ?1 AND k.revoked_at IS NULL AND u.active = 1",
            params![hash],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((id, user_id, found_kind, stored)) = found else {
        return Ok(None);
    };
    if !constant_time_eq(stored.as_bytes(), hash.as_bytes()) || found_kind != kind.as_str() {
        return Ok(None);
    }
    conn.execute(
        "UPDATE hook_keys SET last_used_at = ?2 WHERE id = ?1",
        params![id, ts(at)],
    )?;
    Ok(Some((id, user_id)))
}

/// Whether `user_id` may write time: an editor or an administrator. A
/// viewer's keys still authenticate, but the hooks answer `403 read_only`:
/// a person who may not change their time may not have it changed by Home
/// Assistant either.
pub fn can_write(conn: &Connection, user_id: i64) -> rusqlite::Result<bool> {
    let role: Option<String> = conn
        .query_row(
            "SELECT role FROM users WHERE id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(role
        .as_deref()
        .and_then(vole_kit::db::role::Role::parse)
        .is_some_and(|r| r.can_edit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_keys_are_well_formed() {
        crate::install();
        let k = generate();
        assert!(k.starts_with("pfh_"), "{k}");
        assert_eq!(k.len(), 4 + 43);
        assert!(is_well_formed(&k));
        assert_ne!(generate(), k);
    }

    #[test]
    fn other_shapes_are_refused() {
        crate::install();
        let k = generate();
        let short = &k[..k.len() - 1];
        let bad = format!("{}!", &k[..k.len() - 1]);
        let api = k.replacen("pfh_", "pf_", 1);
        for t in [short, bad.as_str(), api.as_str(), "", "pfh_"] {
            assert!(!is_well_formed(t), "{t}");
        }
    }

    #[test]
    fn constant_time_eq_compares() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn kind_text_round_trips() {
        for k in [HookKind::Zone, HookKind::Workout] {
            assert_eq!(HookKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(HookKind::parse("api"), None);
    }
}
