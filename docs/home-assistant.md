# Home Assistant

Puffin gets two things from [Home Assistant](https://www.home-assistant.io/):

- **Zones**: "this person entered or left this zone, at this time". Puffin turns that into time entries.
- **Workouts**: the person's recent workouts from the Garmin Connect integration. Puffin makes each workout into
  one entry on the person's workout project.

Both go over HTTPS to a webhook in Puffin, with a key that belongs to one person. Puffin writes the Home Assistant
configuration for you: a **recipe** with a line for `secrets.yaml` and a
[package](https://www.home-assistant.io/docs/configuration/packages/) file. You paste it in and restart Home
Assistant.

Home Assistant has to reach Puffin's address. Set the public URL (`PUFFIN_PUBLIC_URL`, or Settings → General) to
the address Home Assistant uses; the recipes use it. Without it, a recipe uses the address you opened the page with,
and the page warns you.

## Keys

Each person makes their own keys under **Settings → Keys**:

- A key is either for **Zones** or for **Workouts**. A zone key cannot send workouts, and a workout key cannot send
  zone events.
- The key (`pfh_…`) is shown **once**, together with the line for `secrets.yaml`. Puffin stores only a hash of it.
- The Keys page shows each key's first characters, its label and when it was last used. **Revoke** stops a key at
  once.
- A key acts for its person only. It can only send events for that person's own zones, and a viewer's key is
  refused (`403 read_only`).

The `secrets.yaml` line carries your user name, so several people can share one Home Assistant:

```yaml
puffin_zone_key_alice: "Bearer pfh_…"
```

Keep the word `Bearer` and the space in the value: Home Assistant sends the value as the `Authorization` header.

## Packages: once per Home Assistant

Each recipe is a package file of its own, so recipes never overwrite each other (a second top-level
`rest_command:` in `configuration.yaml` would silently replace the first). Home Assistant reads packages from a
`packages` folder next to `configuration.yaml` once you add these lines to `configuration.yaml`:

```yaml
homeassistant:
  packages: !include_dir_named packages
```

If `configuration.yaml` already has a `homeassistant:` section, add only the `packages:` line under it. Every recipe
repeats these lines at the top; skip them when they are there already.

Home Assistant reads a new package and a new secret only when it starts: **restart Home Assistant** after you add
a recipe (a reload of automations is not enough).

## Zones

### Set up a zone

1. **Zones → Add zone** in Puffin: a name, the project the time goes on, optional tags, and the rules (see below).
   A zone without a project only logs when you came and went, and never logs time.
2. **Settings → Keys → Make a key** for **Zones**, and put the line it shows into `secrets.yaml`. One zone key is
   enough for all your zones.
3. Open the zone and choose **Home Assistant recipe**. Enter the person (or device tracker) and the Home Assistant
   zone, such as `person.alice` and `zone.office`, and choose **Make the recipe**.
4. Put the parts into Home Assistant as the page shows, and restart Home Assistant.

The zone in Home Assistant is where the place is defined (its position and radius). Puffin never knows where the
place is: a zone in Puffin is a name, a project and the rules.

### The zone recipe

This is what Puffin makes for the person `alice`, the Puffin zone "Office" and the Home Assistant zone `zone.office`
(Puffin fills in your own address, names and zone id):

```yaml
# configuration.yaml, once for all recipes (skip it when it is there already;
# under an existing homeassistant: section, add only the packages: line)
homeassistant:
  packages: !include_dir_named packages

# secrets.yaml
puffin_zone_key_alice: "Bearer pfh_…"  # your zone key, shown once when it is made

# packages/punctual_puffin_zone_alice_1.yaml (a new file in the packages folder next to configuration.yaml,
# then restart Home Assistant)
rest_command:
  punctual_puffin_zone_alice_1:
    url: "https://puffin.example.com/api/hooks/ha"
    method: post
    headers:
      authorization: !secret puffin_zone_key_alice
    content_type: "application/json"
    payload: '{"zone":"{{ zone }}","event":"{{ event }}","at":"{{ at }}","event_id":"{{ event_id }}"}'

automation:
  - id: "punctual_puffin_zone_alice_1"
    alias: "Punctual Puffin – Office (alice)"
    mode: queued
    triggers:
      - trigger: zone
        entity_id: person.alice
        zone: zone.office
        event: enter
      - trigger: zone
        entity_id: person.alice
        zone: zone.office
        event: leave
    actions:
      # Up to 5 tries, 30 seconds apart, until Puffin itself answers.
      # No answer, 429, 5xx or a proxy's own error page (while Puffin
      # restarts, for example) means try again; trying again is harmless,
      # as Puffin knows a call it has already taken. A refusal from Puffin
      # ends the run as an error, so the trace shows it.
      - repeat:
          count: 5
          sequence:
            - action: rest_command.punctual_puffin_zone_alice_1
              continue_on_error: true
              response_variable: puffin_answer
              data:
                zone: "pz_0123456789ABCDEF"
                event: "{{ trigger.event }}"
                at: "{{ trigger.to_state.last_updated.isoformat() }}"
                event_id: "{{ trigger.to_state.context.id }}"
            - if:
                - "{{ puffin_answer is defined and puffin_answer.status is defined and puffin_answer.status < 400 }}"
              then:
                - stop: "Puffin answered"
            - if:
                - "{{ puffin_answer is defined and puffin_answer.status is defined and puffin_answer.status < 500 and puffin_answer.status != 429 and puffin_answer.content is mapping }}"
              then:
                - stop: "Puffin refused the call"
                  error: true
            - if:
                - "{{ repeat.index < 5 }}"
              then:
                - delay: 30
      - stop: "Puffin could not be reached"
        error: true
```

- Every name carries the person's user name and the zone's number in Puffin (`_alice_1`), so adding zones or people
  never changes the files you already have.
- `zone` is the zone's id in Puffin (`pz_` and 16 letters and digits). It is shown on the zone's page.
- `at` is the time Home Assistant saw the change, so a webhook that arrives late still records the right time.
- `event_id` lets Puffin recognise the same event when it comes twice.
- **Only these four fields are sent.** No position, no coordinates, no track: Home Assistant decides that the person
  is in the zone, and Puffin only hears "in" or "out" and when.

### How events become entries

- An entry starts when you have been in the zone for **3 minutes**, and it starts at the time you arrived. Driving
  past (out again within 3 minutes) gives no entry.
- An entry ends when you have been out of the zone for **10 minutes**, and it ends at the time you left. Back inside
  within those 10 minutes, it is the same entry (GPS that jumps at the edge of the zone, a walk to the car).
- An entry that is still open after **12 hours**, or at **midnight** (on by default), is closed then and marked
  **needs a look**. This is what happens when a phone dies and no "left" comes. The next arrival starts a new entry.
  A "left" that comes in late moves the end to the real time, and the entry stays marked so you check it. Midnight
  is the organisation's local midnight, daylight saving time included.
- Each zone can change these: wait before starting 0–60 minutes, wait before ending 0–120 minutes, longest entry
  1–24 hours, end at midnight on or off.
- Events that arrive twice, late or in the wrong order give the same entries as if they had come in order. Events
  older than **7 days**, or more than **5 minutes** in the future, are refused.
- If Puffin cannot be reached (a restart, for example), answers "too many requests" or a server error, or a reverse
  proxy answers with its own error page while Puffin restarts, the recipe tries again: at most 5 tries, 30 seconds
  apart. Every event carries its own time and id, so a repeat does no harm. Each failed try shows as an error in the
  Home Assistant log, so an update can leave a few of them. When Puffin itself refuses the event (a revoked key, an
  unknown zone, …), trying again would not help: the run stops at once and the automation's trace marks it as an
  error. A recipe copied before version 0.1.1 sends each event once; copy it again from the zone page to get the
  retries.
- A zone never makes an entry over another entry of yours. If you start a timer by hand while a zone entry runs,
  the timer takes over for as long as it runs; when it stops and you are still in the zone, the zone carries on with
  a new entry. Anything the zone could not record, or closed or changed by itself, is listed under **Needs a look**.
- A zone makes entries only from the moment it was made, switched on or linked to a project. Events from before
  that are logged, but give no entry.
- If you delete an entry a zone made, those hours are never made again.
- Switching a zone off stops it. Deleting a zone that has logged anything switches it off instead, and keeps its
  log and entries.

The entries are normal entries: you can edit them, add breaks or delete them.

## Workouts from Garmin

This needs the [Garmin Connect](https://www.home-assistant.io/integrations/garmin_connect/) integration (or another
one that gives a "last activities" sensor with the same attributes) in Home Assistant.

### Set up

1. **Settings → Me → Project for workouts**: the project workouts are booked on. Until you choose one, Puffin
   refuses the workouts (`409 no_workout_project`).
2. **Settings → Keys → Make a key** for **Workouts**, and put the line it shows into `secrets.yaml`.
3. **Settings → Me → Garmin through Home Assistant**: enter your Garmin "last activities" sensor, such as
   `sensor.alice_garmin_last_activities`, and choose whether to send the workout's name.
4. Put the parts into Home Assistant as the page shows, and restart Home Assistant.

### The Garmin recipe

For the person `alice` and the sensor `sensor.alice_garmin_last_activities`:

```yaml
# configuration.yaml, once for all recipes (skip it when it is there already;
# under an existing homeassistant: section, add only the packages: line)
homeassistant:
  packages: !include_dir_named packages

# secrets.yaml
puffin_workout_key_alice: "Bearer pfh_…"  # your workout key, shown once when it is made

# packages/punctual_puffin_workouts_alice.yaml (a new file in the packages folder next to configuration.yaml,
# then restart Home Assistant)
rest_command:
  punctual_puffin_workouts_alice:
    url: "https://puffin.example.com/api/hooks/workout"
    method: post
    headers:
      authorization: !secret puffin_workout_key_alice
    content_type: "application/json"
    payload: >-
      {% set ns = namespace(items=[]) %}
      {% for a in state_attr('sensor.alice_garmin_last_activities', 'last_activities') or [] %}
      {% set t = a.get('activityType') %}
      {% set t = t.get('typeKey') if t is mapping else t %}
      {% set s = a.get('startTime') %}
      {% set ns.items = ns.items + [{
           "external_id": a.get('activityId') | string,
           "start": (s if s is string else s.isoformat()),
           "duration_s": (a.get('elapsedDuration') or a.get('duration') or 0) | round(0) | int,
           "type": t | string,
           "name": a.get('activityName') or '' }] %}
      {% endfor %}
      {{ {"source": "garmin", "workouts": ns.items} | to_json }}

automation:
  - id: "punctual_puffin_workouts_alice"
    alias: "Punctual Puffin – Garmin workouts (alice)"
    mode: queued
    triggers:
      # A change of the state or of an attribute (a new or changed workout).
      - trigger: state
        entity_id: sensor.alice_garmin_last_activities
    conditions:
      - condition: template
        value_template: "{{ (state_attr('sensor.alice_garmin_last_activities', 'last_activities') or []) | count > 0 }}"
    actions:
      # Up to 5 tries, 30 seconds apart, until Puffin itself answers.
      # No answer, 429, 5xx or a proxy's own error page (while Puffin
      # restarts, for example) means try again; trying again is harmless,
      # as Puffin knows a call it has already taken. A refusal from Puffin
      # ends the run as an error, so the trace shows it.
      - repeat:
          count: 5
          sequence:
            - action: rest_command.punctual_puffin_workouts_alice
              continue_on_error: true
              response_variable: puffin_answer
            - if:
                - "{{ puffin_answer is defined and puffin_answer.status is defined and puffin_answer.status < 400 }}"
              then:
                - stop: "Puffin answered"
            - if:
                - "{{ puffin_answer is defined and puffin_answer.status is defined and puffin_answer.status < 500 and puffin_answer.status != 429 and puffin_answer.content is mapping }}"
              then:
                - stop: "Puffin refused the call"
                  error: true
            - if:
                - "{{ repeat.index < 5 }}"
              then:
                - delay: 30
      - stop: "Puffin could not be reached"
        error: true
```

### Why only five fields are sent

Garmin's list of activities in Home Assistant holds much more than a time sheet needs: start and end positions,
heart rate, distance, speed, whether there is a route, and more. The recipe's template picks **five fields** per
workout and leaves everything else in Home Assistant:

| Field | From Garmin | Why |
|---|---|---|
| `external_id` | `activityId` | So the same workout gives one entry, however often it is sent. |
| `start` | `startTime` | The entry's start. |
| `duration_s` | `elapsedDuration`, else `duration` | The entry's length, in whole seconds. |
| `type` | `activityType` | The description, such as "Running". |
| `name` | `activityName` | Optional. Untick **Send the workout's name** to leave it out: Garmin's names often hold a place ("Oslo Running"). Without it, the entry is described by its type alone. |

Puffin reads only these fields in any case, and ignores and never stores anything else a request carries. Only the
template knows Garmin's field names: if they change, only the recipe has to change.

### How workouts become entries

- Home Assistant sends the **whole list** of recent workouts each time it changes. The same workout gives one entry,
  so the overlap does no harm.
- A workout whose start or length changes in Garmin updates its entry, unless you have changed the entry yourself:
  then the entry is kept as you left it and marked **needs a look** ("Workout changed").
- A workout entry you delete is never brought back.
- A workout that drops out of the list later is kept.
- A new workout that overlaps another workout entry by more than half of the shorter one is kept and marked
  "Possible duplicate" (the same session logged by hand and from Garmin, for example).
- Workouts that started more than **31 days** ago, or that start or end more than 5 minutes in the future, are
  refused one by one.
- The workout recipe retries like the zone recipe: at most 5 tries, 30 seconds apart, when Puffin cannot be
  reached, answers "too many requests" or a server error, or a reverse proxy answers for it; each failed try shows
  as an error in the Home Assistant log. A refusal from Puffin (such as `409 no_workout_project`) stops the run as an
  error in its trace.

To send the list again, run the `rest_command` by hand in Home Assistant (Developer tools → Actions,
`rest_command.punctual_puffin_workouts_alice`).

Without Home Assistant, **Log a workout** on the Today page books a workout by hand.

## The webhooks

You don't need these to use the recipes, but they help when something does not work, and they let other programs
send events. Both take `Authorization: Bearer pfh_…` and `Content-Type: application/json`, and ignore fields they
don't know.

### `POST /api/hooks/ha` (zone events)

Body (at most 4 KiB): `zone` (the zone's `pz_…` id), `event` (`enter` or `leave`), and optionally `at` (an RFC 3339
time with an offset; without it, the time the request arrives) and `event_id` (at most 100 characters).

```bash
curl -sS -X POST https://puffin.example.com/api/hooks/ha \
  -H "Authorization: Bearer pfh_…" -H "Content-Type: application/json" \
  -d '{"zone":"pz_0123456789ABCDEF","event":"enter","at":"2026-12-07T08:01:12+01:00","event_id":"test-1"}'
```

| Answer | When |
|---|---|
| `200 {"status":"recorded"}` | The event is recorded. |
| `200 {"status":"duplicate"}` | The same `event_id` for the zone, or the same zone, event and time, was recorded before. Nothing changes. |
| `400 bad_request` | Not JSON, no `zone` or `event`, an `event` other than `enter`/`leave`, a bad `at`, a too long `event_id`, or a body over 4 KiB. |
| `401 unauthorized` | No key, a wrong or revoked key, or a workout key. |
| `403 read_only` | The key's person is a viewer. |
| `404 unknown_zone` | No such zone for this key: another person's zone, or a zone that is switched off. |
| `409 conflict` | The `event_id` was sent before with another event or time. |
| `415 unsupported_media_type` | The request is not `Content-Type: application/json`. |
| `422 too_old` / `422 in_future` | The event is older than 7 days, or more than 5 minutes ahead. |
| `429 rate_limited` | More than 30 requests a minute with one key, or more than 20 failed keys a minute from one address. `Retry-After` says when to try again. |

Errors have the form `{"error":{"code":"unknown_zone","message":"…"}}`.

### `POST /api/hooks/workout` (workouts)

Body (at most 32 KiB): `{"source": "garmin" | "health" | "other", "workouts": [ … ]}` with at most 50 workouts. A
single workout object without `workouts` is taken too, with `source` `other`. Each workout has `start` (RFC 3339
with an offset), `duration_s` (60 to 86400; a decimal is rounded) or `end`, `type` (1 to 60 characters), and
optionally `external_id` (at most 100 characters) and `name` (at most 200).

```bash
curl -sS -X POST https://puffin.example.com/api/hooks/workout \
  -H "Authorization: Bearer pfh_…" -H "Content-Type: application/json" \
  -d '{"source":"garmin","workouts":[
        {"external_id":"1000000001","start":"2026-12-06T17:30:00+00:00","duration_s":2716.4,"type":"running","name":"Test run"},
        {"external_id":"1000000002","start":"2026-12-07T06:00:00+00:00","duration_s":1800,"type":"cycling","name":""}]}'
```

The answer has one result per workout, in the order sent, so one bad workout does not stop the others:

```json
{"results":[{"entry_id":1,"status":"created"},{"entry_id":2,"status":"created"}]}
```

Sent again, both answer `"unchanged"`. The statuses are `created`, `updated`, `unchanged`, `kept_edited` (you had
changed the entry; it is marked for a look), `dismissed` (you had deleted it), `possible_duplicate`, `too_old`,
`in_future` and `invalid`. Other answers: `409 no_workout_project` (no project for workouts is chosen yet), and
`400`, `401`, `403`, `415` and `429` as for the zone webhook, with 60 requests a minute per key.

## Troubleshooting

Start on the zone's page in Puffin: **Latest events** lists the last 50 arrivals and departures that came in, with
the result and the entry each one is part of. The Keys page shows when each key was last used.

- **Nothing in Latest events, and the key was never used.** Home Assistant did not call Puffin. Check that the
  package is in the `packages` folder, that `configuration.yaml` has the `packages:` line, and that Home Assistant
  was restarted. In Home Assistant, the automation's trace shows whether it ran and what the `rest_command` answered,
  and the log shows failed calls. Check that Home Assistant can reach Puffin's address (`curl` it from the Home
  Assistant host).
- **401 in the Home Assistant log.** The secret is missing, has no `Bearer ` in front, belongs to a revoked key, or
  is a workout key in the zone recipe (or the other way round).
- **404 `unknown_zone`.** The `zone` id in the automation does not match a zone of the key's person, or the zone is
  switched off. Make the recipe again from the zone's page.
- **415.** Something removed `content_type: "application/json"` from the `rest_command`.
- **Events come in as "Too old" or "In the future".** Home Assistant's clock or time zone is off, or events were
  queued for more than 7 days.
- **Events are recorded, but no entry appears.** The zone has no project (it only logs), the wait before starting
  has not passed yet (3 minutes by default), you were in the zone for less than that, or the events are from before
  the zone was made or switched on. An entry appears within a minute after the wait.
- **An entry ends too late or too early.** The entry ends at the departure only once you have been out for the wait
  before ending (10 minutes by default). Without a departure it ends after the longest entry or at midnight, and is
  listed under **Needs a look**: correct the end there, and approve it.
- **Several people in one Home Assistant.** Each person makes their own key and recipes in Puffin; the names carry
  the user name, so the packages and secrets never collide.
- **Garmin workouts don't come.** Check the sensor's entity id on the recipe page, that you have a project for
  workouts, and run the `rest_command` by hand (see above) to see the answer. Statuses `invalid` usually mean a
  workout shorter than a minute.
