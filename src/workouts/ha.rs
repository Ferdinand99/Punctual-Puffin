//! The Home Assistant recipe for Garmin workouts: a package file
//! ([`crate::hooks::recipe`]) with a `rest_command` that posts the person's
//! recent Garmin workouts to `/api/hooks/workout`, and an automation that
//! calls it whenever the Garmin sensor changes.
//!
//! Only the template here knows Garmin's field names (`activityId`,
//! `startTime`, `elapsedDuration`, …); if Garmin renames them, only the
//! recipe changes. It picks at most five fields per workout: the id, the
//! start, the length, the type and (unless the person leaves it out) the
//! name. Coordinates, heart rate, the route and everything else stay in
//! Home Assistant. Fields are read with `.get(…)`, so a workout without one
//! of them logs no template warning.
//!
//! The JSON is built in the `rest_command`'s payload, which Home Assistant
//! renders as text, and the `rest_command` can also be run by hand to send
//! the list again.
//!
//! As with zones, the secret, the package, the `rest_command` and the
//! automation carry the person's slug (`zones::ha::person_slug`), so several
//! people can share one Home Assistant.

use crate::hooks::recipe::{Recipe, retried_call};
use crate::zones::ha::quoted;

/// The start of the secret's name; the person's slug follows.
pub const SECRET_PREFIX: &str = "puffin_workout_key_";
/// The start of the package's, the `rest_command`'s and the automation's
/// name; the person's slug follows.
pub const NAME_PREFIX: &str = "punctual_puffin_workouts_";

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
/// `slug` and their Garmin "last activities" sensor `sensor_entity`; with
/// `with_name` false the workouts' names are not sent. The caller checks
/// the sensor id ([`is_sensor`]).
pub fn garmin_snippet(base_url: &str, slug: &str, sensor_entity: &str, with_name: bool) -> Recipe {
    let url = format!("{}/api/hooks/workout", base_url.trim_end_matches('/'));
    let secret = secret_name(slug);
    let name = format!("{NAME_PREFIX}{slug}");
    let alias = format!("Punctual Puffin – Garmin workouts ({slug})");
    let list = format!("state_attr('{sensor_entity}', 'last_activities')");
    let fields = if with_name {
        "\"type\": t | string,
           \"name\": a.get('activityName') or '' }] %}"
    } else {
        "\"type\": t | string }] %}"
    };
    let package = format!(
        "rest_command:
  {name}:
    url: {url}
    method: post
    headers:
      authorization: !secret {secret}
    content_type: \"application/json\"
    payload: >-
      {{% set ns = namespace(items=[]) %}}
      {{% for a in {list} or [] %}}
      {{% set t = a.get('activityType') %}}
      {{% set t = t.get('typeKey') if t is mapping else t %}}
      {{% set s = a.get('startTime') %}}
      {{% set ns.items = ns.items + [{{
           \"external_id\": a.get('activityId') | string,
           \"start\": (s if s is string else s.isoformat()),
           \"duration_s\": (a.get('elapsedDuration') or a.get('duration') or 0) | round(0) | int,
           {fields}
      {{% endfor %}}
      {{{{ {{\"source\": \"garmin\", \"workouts\": ns.items}} | to_json }}}}

automation:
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
{actions}",
        url = quoted(&url),
        id = quoted(&name),
        alias = quoted(&alias),
        actions = retried_call(&format!("rest_command.{name}"), &[]),
    );
    Recipe {
        secret: format!(
            "{secret}: \"Bearer pfh_…\"  # your workout key, shown once when it is made"
        ),
        file: format!("packages/{name}.yaml"),
        package,
    }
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

    #[test]
    fn the_name_can_be_left_out() {
        let with = garmin_snippet("https://p.example", "alice", "sensor.alice_garmin", true);
        let without = garmin_snippet("https://p.example", "alice", "sensor.alice_garmin", false);
        assert!(with.package.contains("activityName"));
        assert!(!without.package.contains("activityName"));
        assert!(!without.package.contains("\"name\""));
        assert!(without.package.contains("\"type\": t | string }] %}"));
    }
}
