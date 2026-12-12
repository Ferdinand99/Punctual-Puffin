//! The Home Assistant recipe for Garmin workouts: a `rest_command` that
//! posts the person's recent Garmin workouts to `/api/hooks/workout`, and an
//! automation that calls it whenever the Garmin sensor changes.
//!
//! Only the template here knows Garmin's field names (`activityId`,
//! `startTime`, `elapsedDuration`, …); if Garmin renames them, only the
//! recipe changes. It picks five fields per workout: the id, the start, the
//! length, the type and the name. Coordinates, heart rate, the route and
//! everything else stay in Home Assistant.
//!
//! The JSON is built in the `rest_command`'s payload, which Home Assistant
//! renders as text. Built in the automation's `data:` instead, it would be
//! turned back into a dictionary on the way and posted as Python text, not
//! JSON.
//!
//! As with zones, the secret, the `rest_command` and the automation carry
//! the person's slug (`zones::ha::person_slug`), so several people can share
//! one Home Assistant.

use crate::zones::ha::quoted;

/// The start of the secret's name; the person's slug follows.
pub const SECRET_PREFIX: &str = "puffin_workout_key_";
/// The start of the `rest_command`'s name; the person's slug follows.
pub const REST_COMMAND_PREFIX: &str = "punctual_puffin_workouts_";

/// The name of the person's workout secret in `secrets.yaml`.
pub fn secret_name(slug: &str) -> String {
    format!("{SECRET_PREFIX}{slug}")
}

/// The `secrets.yaml` line for a workout `key` (shown once, on the Keys
/// page).
pub fn secret_line(slug: &str, key: &str) -> String {
    format!("{}: \"Bearer {key}\"", secret_name(slug))
}

/// Whether `entity` can be the Garmin sensor: a `sensor` entity id.
pub fn is_sensor(entity: &str) -> bool {
    crate::zones::ha::is_entity(entity, "sensor")
}

/// The recipe at `base_url` (Puffin's public address) for the person with
/// `slug` and their Garmin "last activities" sensor `sensor_entity`. The
/// caller checks the sensor id ([`is_sensor`]).
pub fn garmin_snippet(base_url: &str, slug: &str, sensor_entity: &str) -> String {
    let url = format!("{}/api/hooks/workout", base_url.trim_end_matches('/'));
    let secret = secret_name(slug);
    let command = format!("{REST_COMMAND_PREFIX}{slug}");
    let id = format!("punctual_puffin_{slug}_garmin_workouts");
    let alias = format!("Punctual Puffin – Garmin workouts ({slug})");
    let list = format!("state_attr('{sensor_entity}', 'last_activities')");
    format!(
        "# secrets.yaml
{secret}: \"Bearer pfh_…\"  # your workout key, shown once when it is made

# configuration.yaml (then restart Home Assistant)
rest_command:
  {command}:
    url: {url}
    method: post
    headers:
      authorization: !secret {secret}
    content_type: \"application/json\"
    payload: >-
      {{% set ns = namespace(items=[]) %}}
      {{% for a in {list} or [] %}}
      {{% set t = a.activityType.typeKey if a.activityType is mapping else a.activityType %}}
      {{% set ns.items = ns.items + [{{
           \"external_id\": a.activityId | string,
           \"start\": (a.startTime if a.startTime is string else a.startTime.isoformat()),
           \"duration_s\": (a.elapsedDuration or a.duration or 0) | round(0) | int,
           \"type\": t | string,
           \"name\": a.activityName | default('', true) }}] %}}
      {{% endfor %}}
      {{{{ {{\"source\": \"garmin\", \"workouts\": ns.items}} | to_json }}}}

# automations.yaml
- id: {id}
  alias: {alias}
  mode: queued
  triggers:
    # A change of the state or of an attribute (a new or changed workout).
    - trigger: state
      entity_id: {sensor_entity}
  conditions:
    - condition: template
      value_template: \"{{{{ ({list} or []) | count > 0 }}}}\"
  actions:
    - action: rest_command.{command}
",
        url = quoted(&url),
        id = quoted(&id),
        alias = quoted(&alias),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensors_are_checked() {
        assert!(is_sensor("sensor.alice_garmin_last_activities"));
        assert!(!is_sensor("sensor."));
        assert!(!is_sensor("person.alice"));
        assert!(!is_sensor("sensor.alice' or 1"));
        assert!(!is_sensor("sensor.Alice"));
    }

    #[test]
    fn the_secret_line_carries_the_slug() {
        assert_eq!(
            secret_line("alice", "pfh_k"),
            "puffin_workout_key_alice: \"Bearer pfh_k\""
        );
    }
}
