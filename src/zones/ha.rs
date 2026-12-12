//! The Home Assistant recipe for a zone: a package file
//! ([`crate::hooks::recipe`]) with a `rest_command` that posts to
//! `/api/hooks/ha` and an automation that calls it when the person enters or
//! leaves the Home Assistant zone.
//!
//! The recipe sends only the zone's public id, enter or leave, the time and
//! the id of the state change, never coordinates. The key is not in it: it
//! goes into Home Assistant's `secrets.yaml`, and the recipe refers to it.
//!
//! Several Puffin people can share one Home Assistant, so the secret, the
//! `rest_command` and the automation carry the person's slug
//! ([`person_slug`]): each person's events go out with their own key. The
//! package, its `rest_command` and its automation also carry the zone's id,
//! so every zone has its own file and nothing is defined twice.
//!
//! The automation tries the call again while Puffin cannot be reached
//! ([`retried_call`]), so an event sent during an update is not lost.
//!
//! An earlier recipe put `rest_command: punctual_puffin_zone_<slug>` straight
//! into `configuration.yaml`. That keeps working; the package's names differ
//! from it, so the two can live side by side.

use super::Zone;
use crate::hooks::recipe::{Recipe, retried_call};

/// The start of the secret's name; the person's slug follows.
pub const SECRET_PREFIX: &str = "puffin_zone_key_";
/// The start of the package's, the `rest_command`'s and the automation's
/// name; the person's slug and the zone's id follow.
pub const NAME_PREFIX: &str = "punctual_puffin_zone_";

/// The person's part of the names in Home Assistant: the Puffin username in
/// lowercase `a`-`z`, `0`-`9` and `_` (anything else becomes `_`, runs of
/// it one), or `user<id>` when nothing is left.
pub fn person_slug(username: &str, user_id: i64) -> String {
    let mut slug = String::with_capacity(username.len());
    for ch in username.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
        } else if !slug.is_empty() && !slug.ends_with('_') {
            slug.push('_');
        }
    }
    let slug = slug.trim_end_matches('_').to_string();
    if slug.is_empty() {
        format!("user{user_id}")
    } else {
        slug
    }
}

/// The name of the person's secret in `secrets.yaml`.
pub fn secret_name(slug: &str) -> String {
    format!("{SECRET_PREFIX}{slug}")
}

/// The `secrets.yaml` line for `key` (shown once, on the Keys page).
pub fn secret_line(slug: &str, key: &str) -> String {
    format!("{}: \"Bearer {key}\"", secret_name(slug))
}

/// A YAML double-quoted string: backslashes and quotes escaped, control
/// characters left out.
pub(crate) fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Whether `entity` is a Home Assistant entity id in `domain`
/// (`person.alice`, `zone.office`): the domain, a dot, then lowercase
/// letters, digits and underscores.
pub fn is_entity(entity: &str, domain: &str) -> bool {
    entity
        .strip_prefix(domain)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// Whether `entity` can be the tracked person: a `person` or a
/// `device_tracker` entity.
pub fn is_tracked_entity(entity: &str) -> bool {
    is_entity(entity, "person") || is_entity(entity, "device_tracker")
}

/// The recipe for `zone` at `base_url` (Puffin's public address), for the
/// person with `slug` ([`person_slug`]), their tracked entity
/// `person_entity` and the Home Assistant zone `ha_zone_entity`. The caller
/// checks the two entity ids ([`is_tracked_entity`], [`is_entity`]).
pub fn snippet(
    base_url: &str,
    zone: &Zone,
    slug: &str,
    person_entity: &str,
    ha_zone_entity: &str,
) -> Recipe {
    let url = format!("{}/api/hooks/ha", base_url.trim_end_matches('/'));
    let secret = secret_name(slug);
    let name = format!("{NAME_PREFIX}{slug}_{}", zone.id);
    let alias = format!("Punctual Puffin – {} ({slug})", zone.name);
    let triggers: String = ["enter", "leave"]
        .iter()
        .map(|event| {
            format!(
                "      - trigger: zone\n        entity_id: {person_entity}\n        zone: {ha_zone_entity}\n        event: {event}\n"
            )
        })
        .collect();
    let package = format!(
        "rest_command:
  {name}:
    url: {url}
    method: post
    headers:
      authorization: !secret {secret}
    content_type: \"application/json\"
    payload: '{{\"zone\":\"{{{{ zone }}}}\",\"event\":\"{{{{ event }}}}\",\"at\":\"{{{{ at }}}}\",\"event_id\":\"{{{{ event_id }}}}\"}}'

automation:
  - id: {id}
    alias: {alias}
    mode: queued
    triggers:
{triggers}    actions:
{actions}",
        url = quoted(&url),
        id = quoted(&name),
        alias = quoted(&alias),
        actions = retried_call(
            &format!("rest_command.{name}"),
            &[
                ("zone", quoted(&zone.public_id)),
                ("event", "\"{{ trigger.event }}\"".to_string()),
                (
                    "at",
                    "\"{{ trigger.to_state.last_updated.isoformat() }}\"".to_string()
                ),
                (
                    "event_id",
                    "\"{{ trigger.to_state.context.id }}\"".to_string()
                ),
            ],
        ),
    );
    Recipe {
        secret: format!("{secret}: \"Bearer pfh_…\"  # your zone key, shown once when it is made"),
        file: format!("packages/{name}.yaml"),
        package,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_ids_are_checked() {
        assert!(is_entity("zone.office", "zone"));
        assert!(is_entity("zone.home_2", "zone"));
        assert!(!is_entity("zone.", "zone"));
        assert!(!is_entity("zone.Office", "zone"));
        assert!(!is_entity("zone.office\nx: 1", "zone"));
        assert!(!is_entity("zoneoffice", "zone"));
        assert!(!is_entity("person.alice", "zone"));
        assert!(is_tracked_entity("person.alice"));
        assert!(is_tracked_entity("device_tracker.alice_phone"));
        assert!(!is_tracked_entity("sensor.alice"));
    }

    #[test]
    fn slugs_are_safe_names() {
        assert_eq!(person_slug("alice", 1), "alice");
        assert_eq!(person_slug("Bob.Smith", 2), "bob_smith");
        assert_eq!(person_slug("  x--y  ", 3), "x_y");
        assert_eq!(person_slug("ØØ", 4), "user4");
        assert_eq!(
            secret_line("alice", "pfh_k"),
            "puffin_zone_key_alice: \"Bearer pfh_k\""
        );
    }

    #[test]
    fn quoting_escapes_what_yaml_needs() {
        assert_eq!(quoted("a \"b\" \\ c\nd"), "\"a \\\"b\\\" \\\\ cd\"");
    }
}
