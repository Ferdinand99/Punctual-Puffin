//! The Home Assistant recipe for a zone: a `rest_command` that posts to
//! `/api/hooks/ha` and an automation that calls it when the person enters or
//! leaves the Home Assistant zone.
//!
//! The recipe sends only the zone's public id, enter or leave, the time and
//! the id of the state change, never coordinates. The key is not in it: it
//! goes into Home Assistant's `secrets.yaml`, and the recipe refers to it.

use super::Zone;

/// The name of the secret the recipe refers to.
pub const SECRET_NAME: &str = "puffin_zone_key";
/// The name of the `rest_command` the recipe adds.
pub const REST_COMMAND: &str = "punctual_puffin_zone";

/// A YAML double-quoted string: backslashes and quotes escaped, control
/// characters left out.
fn quoted(s: &str) -> String {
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
/// tracked entity `person_entity` and the Home Assistant zone
/// `ha_zone_entity`. The caller checks the two entity ids
/// ([`is_tracked_entity`], [`is_entity`]).
pub fn snippet(base_url: &str, zone: &Zone, person_entity: &str, ha_zone_entity: &str) -> String {
    let url = format!("{}/api/hooks/ha", base_url.trim_end_matches('/'));
    let alias = format!("Punctual Puffin – {}", zone.name);
    let triggers: String = ["enter", "leave"]
        .iter()
        .map(|event| {
            format!(
                "    - trigger: zone\n      entity_id: {person_entity}\n      zone: {ha_zone_entity}\n      event: {event}\n"
            )
        })
        .collect();
    format!(
        "# secrets.yaml
{SECRET_NAME}: \"Bearer pfh_…\"  # the zone key, shown once when it is made

# configuration.yaml
rest_command:
  {REST_COMMAND}:
    url: {url}
    method: post
    headers:
      authorization: !secret {SECRET_NAME}
    content_type: \"application/json\"
    payload: '{{\"zone\":\"{{{{ zone }}}}\",\"event\":\"{{{{ event }}}}\",\"at\":\"{{{{ at }}}}\",\"event_id\":\"{{{{ event_id }}}}\"}}'

# automations.yaml
- alias: {alias}
  mode: queued
  triggers:
{triggers}  actions:
    - action: rest_command.{REST_COMMAND}
      data:
        zone: {public_id}
        event: \"{{{{ trigger.event }}}}\"
        at: \"{{{{ trigger.to_state.last_updated.isoformat() }}}}\"
        event_id: \"{{{{ trigger.to_state.context.id }}}}\"
",
        url = quoted(&url),
        alias = quoted(&alias),
        public_id = quoted(&zone.public_id),
    )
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
    fn quoting_escapes_what_yaml_needs() {
        assert_eq!(quoted("a \"b\" \\ c\nd"), "\"a \\\"b\\\" \\\\ cd\"");
    }
}
