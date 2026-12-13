<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/puffin-logo-dark.svg">
    <img src="assets/brand/puffin-logo-light.svg" alt="Punctual Puffin" width="420">
  </picture>
</p>

<p align="center"><strong>Self-hosted time tracking that starts and stops itself when you arrive and leave.</strong></p>

<p align="center">
  <a href="https://github.com/Ferdinand99/Punctual-Puffin/actions/workflows/ci.yml"><img src="https://github.com/Ferdinand99/Punctual-Puffin/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-blue.svg" alt="License: AGPL-3.0"></a>
  <a href="https://github.com/Ferdinand99/Punctual-Puffin/releases/latest"><img src="https://img.shields.io/github/v/release/Ferdinand99/Punctual-Puffin?label=release" alt="Latest release"></a>
  <a href="https://hedgerow.tools/Punctual-Puffin/"><img src="https://img.shields.io/badge/website-hedgerow.tools%2FPunctual--Puffin-black.svg" alt="Website"></a>
</p>

> **Version 0.1.0 is out.** The first release is [on GitHub](https://github.com/Ferdinand99/Punctual-Puffin/releases/tag/v0.1.0),
> and the Docker image is published for amd64 and arm64 as `ghcr.io/ferdinand99/punctual-puffin`. See
> [Get started](#get-started). The project is young: expect rough edges, read the release notes before you upgrade, and
> see the [website](https://hedgerow.tools/Punctual-Puffin/) for the full pitch.

Punctual Puffin ("Puffin") is a time tracker that does what a tool like Toggl or solidtime does (timer, manual entries,
projects, clients, tags, reports) and adds location-based tracking as a built-in part, not an add-on.
[Home Assistant](https://www.home-assistant.io/) tells Puffin when you arrive at a place and when you leave, and Puffin
starts and stops the entry for you. At the end of the week you get a timesheet you can read through, correct and hand
in yourself. It is self-hosted, so your working hours stay on your own server. Nothing is ever sent anywhere
automatically.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/calendar-dark.png">
    <img src="assets/screenshots/calendar-light.png" alt="The week calendar with entries per project, and the week's hours against the weekly target" width="800">
  </picture>
</p>

<table>
  <tr>
    <td width="50%"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/timesheet-dark.png"><img src="assets/screenshots/timesheet-light.png" alt="The timesheet page with Word, PDF and CSV downloads and the week's rows"></picture></td>
    <td width="50%"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/entries-dark.png"><img src="assets/screenshots/entries-light.png" alt="The week's entries by day, with a workout from Garmin marked as automatic"></picture></td>
  </tr>
</table>

The screenshots show made-up data.

## What it does

- **Timer and entries.** Start and stop a timer from the "Today" page, or add an entry by hand with a project, a start
  and an end or a duration, a description and tags. A forgotten timer is closed after a number of hours the
  administrator sets, and marked for a look.
- **Quick start.** Pin the projects you use most and one tap on "Today" starts the timer on one of them.
- **Breaks.** An entry can have breaks (from and to, or a number of minutes) that are taken off its hours, and the timer
  has a break button.
- **Week and calendar.** The week page lists the week by day with the sums; the calendar shows a week as blocks on a
  time grid, or a month with the hours per day.
- **Projects, clients and tags.** Each project has a switch for whether it counts toward the weekly target, so home
  working, courses or training can count while other projects do not. Projects can belong to a client and be
  archived. Filter the entries by project, client or tag.
- **Absence.** Holiday and sickness, for whole days (a date range skips weekends and public holidays) or a number of
  hours, with a note.
- **Weekly target and vacation.** Each person has a weekly target in hours that is effective from a date, so earlier
  weeks keep the target they had, and a number of vacation days per year. Puffin shows the vacation balance. Absence
  counts toward the target. A built-in Norwegian public-holiday calendar lowers the target on public holidays; it can
  be switched off.
- **Zones and location tracking**, fed by Home Assistant. See [How location tracking works](#how-location-tracking-works).
- **Workouts** from a Garmin watch through Home Assistant, plus a "Log a workout" form. See [Workouts](#workouts).
- **Timesheets** as a page, a Word (.docx) file, a PDF and a CSV. See [Timesheets and reports](#timesheets-and-reports).
- **Reports** per project, client, tag, person, day or week, as a table, CSV, PDF or Word.
- **People and roles.** Several people share one organisation, each with their own time. Roles are admin, editor and
  viewer (a viewer can read but not change). Sign-in with passkeys or a password comes from the Hedgerow kit.
- **Organisations.** One installation can hold several organisations, each with its own projects, clients, tags and
  settings. A person can be moved into an organisation of their own (with a preview, your password and a copy of the
  database first), and an instance administrator switches between organisations with a picker in the side menu, with
  a notice at the top of the page whenever they work in another one. See [docs/organisations.md](docs/organisations.md).
- **Admin access and approval.** An administrator can see and correct everyone's time, if the organisation allows it
  (a setting). A change made by someone else is marked, and the person has to approve it or undo it.
- **"Needs a look".** Anything Puffin closed, stopped or changed by itself, and any change made by someone else, is
  listed until you approve it. Puffin never guesses in silence.
- **Privacy built in.** A privacy page per person that says what is stored and for how long, deleting a person's data,
  and a nightly clean-up of old raw events. See [Privacy](#privacy).
- **Import from solidtime.** An administrator uploads solidtime's export, links its members to people, sees what the
  import will do, and imports clients, projects, tasks, tags and entries. It can be repeated without creating
  duplicates, and changes made in Puffin are never overwritten. See [docs/import-solidtime.md](docs/import-solidtime.md).
- **English and Norwegian Bokmål** in the interface, in the Hedgerow sidebar layout.

### How location tracking works

1. In Puffin you make a **zone**: a name, a project and a few settings. Zones belong to one person.
2. Each person makes a **webhook key** in Puffin. It is shown once, stored only as a hash, and can be revoked. Puffin
   shows a ready-made Home Assistant recipe (a package file with an automation and a `rest_command`) to paste in.
3. Home Assistant tells Puffin that a person **entered** or **left** a zone, with the time, over HTTPS and with the key.
   Puffin only accepts zones that belong to the person the key belongs to.
4. Puffin turns the events into entries:
   - A person has to be in the zone for **3 minutes** before an entry starts, which ignores driving past. The entry
     starts at the time the person arrived, not when the 3 minutes ran out.
   - A person has to be out for **10 minutes** before the entry ends, which ignores GPS that jumps. The entry ends at
     the time the person left. If they come back within that time, it is the same entry.
   - An entry that is still open after **12 hours**, or at **midnight**, is closed and marked **needs a look** (a phone
     that died and never said "left").
   - A zone never makes an entry over another entry of the person. A timer started by hand takes over from a zone
     entry while it runs.
   - Events that arrive twice, late or in the wrong order give the same result as if they had come in order.
   - The delays, the longest entry and the midnight rule can be changed per zone.

**Only the enter and leave times are stored. Never coordinates, never a track.** Puffin does not receive a position at
all, only "person X entered zone Y at this time", and it ignores any other field in the message. The raw events are kept
for 90 days for troubleshooting and corrections, then removed by the nightly clean-up.

The full guide, with the recipes, the webhook contracts and troubleshooting, is in
[docs/home-assistant.md](docs/home-assistant.md). Tracking straight from a phone, without Home Assistant, is planned for
later.

### Workouts

Workouts are booked on the project you choose for them in your own settings, and count toward the weekly target when
that workout project counts toward the weekly target. Garmin workouts come in through the Garmin integration in Home Assistant, with a recipe Puffin makes for you. The "Log a workout" form adds one
by hand.

- A workout sends five fields and nothing else: an id from the source, the start, the length, the type and an optional
  name (which you can leave out). No GPS track, no map, no heart rate. Puffin ignores unknown fields and never stores
  them.
- Sending the same workout twice gives one entry; a changed length updates it, unless you have changed the entry
  yourself, and then it is marked for a look instead. A workout you have deleted is never brought back.
- The entries are marked as automatic and can be edited.

An iPhone Shortcut that reads workouts from Apple Health is postponed (see [docs/shortcuts.md](docs/shortcuts.md)); the
workout webhook is ready for other senders.

### Timesheets and reports

- A timesheet page per person and period (up to a year), and the same timesheet as **Word (.docx)**, **PDF** and
  **CSV**. The Word and PDF timesheets are in Norwegian. The CSV follows the language of whoever downloads it (in
  Norwegian with semicolons and a decimal comma, in English with commas and a decimal point).
- The timesheet has a table per week with date, project, from, to, break, hours and a note, absence with hours and a
  note, a sum per day and per week, the weekly target and the deviation, the hours per project, the vacation balance and
  a sum for the period.
- A date and signature line is optional and off by default.
- If entries still **need a look** or are running, you get a clear warning before the export.
- Puffin only makes a file for you to download. **It never sends a timesheet to anyone.**

### Privacy

- For location, only enter and leave times are stored. For a workout, only its id, start, length, type and an optional
  name: never routes, coordinates, heart rate or other health measurements.
- Each person sees their own time. Whether an administrator can see everyone's is a setting, and what an administrator
  changes in someone's time has to be approved by that person.
- Raw zone events are kept for 90 days and the export log for two years; the rest is kept until it is deleted. Each
  person can delete their own data in the app (an administrator can too), with no soft delete and no undo.
- Passkeys, same-origin checks and rate limits on sign-in come from the Hedgerow kit. Webhook keys are rate limited and
  stored as hashes.
- Everything is on your own server. All times are stored in UTC; the instance's time zone (Settings → General, Europe/Oslo by default)
  decides how they are shown and where the days and weeks begin, daylight saving time included.

The full list of what is stored and for how long is in [docs/privacy.md](docs/privacy.md), and on the privacy page in
the app.

## Get started

You need Docker 23 or later. Images for amd64 and arm64 are published to
`ghcr.io/ferdinand99/punctual-puffin` (`0.1.0`, or `latest` for the newest release). Save this as `docker-compose.yml`:

```yaml
services:
  punctual-puffin:
    image: ghcr.io/ferdinand99/punctual-puffin:latest
    container_name: punctual-puffin
    restart: unless-stopped
    ports:
      - "3020:3020"
    volumes:
      - ./data:/data
    environment:
      - PUFFIN_DATA_DIR=/data
```

Then start it:

```bash
docker compose up -d
```

The `docker-compose.yml` in this repository is the same thing with every setting explained. Open
`http://<host>:3020/setup` and create the first administrator. Until the first administrator exists, `/setup` asks for
a setup token: set `PUFFIN_SETUP_TOKEN`, or read the one Puffin makes up and logs at the first start
(`docker compose logs punctual-puffin`, a line with `/setup?token=…`). Everything lives in `./data`.

### Build from source

To run the code on `main` or your own changes, build the image from a checkout instead. In `docker-compose.yml`, swap
the `image:` line for the `build:` line that is there as a comment, then:

```bash
git clone https://github.com/Ferdinand99/Punctual-Puffin.git
cd Punctual-Puffin
docker compose up -d --build
```

The server reads these settings, as flags or environment variables:

| Variable | Default | What |
|---|---|---|
| `PUFFIN_DATA_DIR` | `./data` (`/data` in the image) | The database, the session key and the copies taken before an upgrade. |
| `PUFFIN_PORT` | `3020` | The port to listen on. |
| `PUFFIN_HOST` | `0.0.0.0` | The address to listen on. |
| `PUFFIN_PUBLIC_URL` | (none) | The address people and Home Assistant use, like `https://time.example.com`. |
| `PUFFIN_TRUST_PROXY` | off | `1` behind a reverse proxy that sets `X-Forwarded-*`. |
| `PUFFIN_SETUP_TOKEN` | (random, logged) | The token `/setup` asks for until the first administrator exists. |
| `PUFFIN_SETUP_OPEN` | off | `1`: `/setup` needs no token (scripted installs). |

The guides:

- [Installing](docs/install.md): Docker Compose, plain Docker, without Docker, all settings, upgrading
- [Home Assistant](docs/home-assistant.md): keys, the zone and Garmin recipes, the webhooks, troubleshooting
- [iPhone Shortcuts](docs/shortcuts.md): postponed, and what to use instead
- [Organisations](docs/organisations.md): who is in which, the switcher, moving a person to an organisation of their own
- [Import from solidtime](docs/import-solidtime.md)
- [Privacy and your data](docs/privacy.md)
- [Development](docs/development.md): layout, tests, working on the kit, notices

## What is next

- An iPhone Shortcut that reads workouts from Apple Health (postponed, see [docs/shortcuts.md](docs/shortcuts.md)).
- Nested zones.
- Fixes and changes that come out of real use.

## Built with

One Rust server ([axum](https://github.com/tokio-rs/axum), [askama](https://github.com/askama-rs/askama) templates
rendered on the server), SQLite through [rusqlite](https://github.com/rusqlite/rusqlite), and the Hedgerow kit (`vole-kit`)
for sign-in, passkeys, users, settings, the design system and translations. The same foundation as the other Hedgerow
apps. The Dockerfile builds a static musl binary on Alpine for amd64 and arm64.

## Contributing

Issues and pull requests are welcome, but note that the project is young and the plan is still moving. Use
[conventional commits](https://www.conventionalcommits.org/) (`feat:`, `fix:`, `chore:` ...), and make sure
`cargo fmt --all --check`, `cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked` pass. The
repository is public, so tests and examples use made-up people and data only (`alice`, `bob`). After changing a
dependency, run `scripts/notices.sh` (needs cargo-about 0.9.3) and commit the result: CI fails when
`THIRD-PARTY-NOTICES` is out of date or a dependency has a licence that is not on the allowlist in `about.toml`. More in
[docs/development.md](docs/development.md).

## Part of Hedgerow

Punctual Puffin is part of [Hedgerow](https://hedgerow.tools/), a family of small self-hosted apps built on one shared
kit: [Vigilant Vole](https://hedgerow.tools/Vigilant-Vole/) (uptime monitoring),
[Wise Wren](https://hedgerow.tools/Wise-Wren/) (Docker updates), [Nimble Newt](https://hedgerow.tools/Nimble-Newt/)
(a text editor) and [Keen Kestrel](https://hedgerow.tools/Keen-Kestrel/) (errors and analytics).

## Support

Hedgerow is built in spare time and is free to use. If you find it useful, you can support it through [GitHub Sponsors](https://github.com/sponsors/Ferdinand99) or [Ko-fi](https://ko-fi.com/ferdinand99). Thank you.

## License

[GNU AGPL-3.0-only](LICENSE)

The licence texts of the Rust crates inside the image are in [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES). The image carries the file, with the AGPL text, in `/usr/share/doc/punctual-puffin/`. `scripts/notices.sh` makes the file (cargo-about, pinned).
