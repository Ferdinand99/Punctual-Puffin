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
  <img src="https://img.shields.io/badge/status-in%20development-orange.svg" alt="Status: in development">
  <a href="https://hedgerow.tools/Punctual-Puffin/"><img src="https://img.shields.io/badge/website-hedgerow.tools%2FPunctual--Puffin-black.svg" alt="Website"></a>
</p>

> **In development, not released yet.** Punctual Puffin is being built in the open. At this commit the repository holds the
> foundation only: the server skeleton, sign-in, an empty "Today" page, a Dockerfile and CI. Everything under
> [What v1 will do](#what-v1-will-do) is the plan, not something you can run today; it is written in the present tense
> to describe how v1 is meant to work. There are no releases or images to download yet. Progress and the full pitch are on
> the [website](https://hedgerow.tools/Punctual-Puffin/).

Punctual Puffin ("Puffin") is a time tracker that does what a tool like Toggl or solidtime does (timer, manual entries,
projects, reports) and adds location-based tracking as a built-in part, not an add-on. [Home Assistant](https://www.home-assistant.io/)
tells Puffin when you arrive at a place and when you leave, and Puffin starts and stops the entry for you. At the end of
the week you get a timesheet you can read through, correct and hand in yourself. It is self-hosted, so your working
hours stay on your own server. Nothing is ever sent anywhere automatically.

## What v1 will do

- **Timer and manual entries.** Start and stop a timer, or add an entry by date, from and to, or a duration. Edit and
  delete entries, with a description. The "Today" page is built for a phone: one tap on a pinned project starts the
  timer.
- **Projects, clients and tags.** Each project can count towards your weekly target or not.
- **Day and week lists, a calendar and reports** per person, project and period.
- **Breaks.** An entry can have breaks (from and to, or a number of minutes) that are taken off its hours.
- **Absence.** Record holiday and sickness for a whole day or a number of hours, with a note. Puffin shows the holiday
  balance per calendar year.
- **Weekly target.** Give each person a weekly target in hours. Views and timesheets show the hours that count, the
  absence and the deviation from the target. Home working and training can be projects that count too.
- **Location-based entries.** See [How location tracking will work](#how-location-tracking-will-work).
- **Workouts from Garmin.** See [Workouts](#workouts).
- **Timesheets and exports** to Word, PDF and CSV. See [Timesheets](#timesheets).
- **Import from solidtime**, repeatable without creating duplicates, so you can run both side by side for a while.
- **Several people in one organisation,** each with their own time, signed in with passkeys or a password. An admin can
  see and correct everyone's time; a change made by someone else is shown clearly and has to be approved by the person.
- **English and Norwegian Bokmål** in the interface.
- **Everything is editable.** Puffin never guesses in silence: anything it ended, corrected or created
  itself is marked "needs review" until you have approved it.

### How location tracking will work

1. In Puffin you make a **zone**: a name, a project and a few settings. Zones belong to one person.
2. Each person creates a **webhook key** in Puffin. It is shown once, stored only as a hash, and can be revoked.
   Puffin shows a ready-made Home Assistant recipe (an automation and a `rest_command`) to paste in.
3. Home Assistant tells Puffin that a person **entered** or **left** a zone, with the time, over HTTPS and with the key.
   Puffin only accepts zones that belong to that person.
4. Puffin turns the events into entries:
   - A person has to be in the zone for **3 minutes** before an entry starts, which ignores driving past. The entry
     starts at the time the person arrived, not when the 3 minutes ran out.
   - A person has to be out for **10 minutes** before the entry ends, which ignores GPS that jumps. The entry ends at
     the time the person left. If they come back within that time, it is the same entry.
   - An entry that is still open after 12 hours, or at midnight, is closed and marked **needs review**.
   - A timer you start by hand and a zone entry cannot run at the same time; the one that starts last ends the other
     and marks it.
   - Events that arrive twice, late or in the wrong order give the same result as if they had come in order.
   - The delays and the limits can be changed per zone.

**Only the enter and leave times are stored. Never coordinates, never a track.** Puffin does not receive a position at
all, only "person X entered zone Y at this time". The raw events are kept in a log for a limited time, for
troubleshooting and corrections.

Tracking straight from a phone, without Home Assistant, is planned for later.

### Workouts

Workouts can count towards the weekly target as their own project. The main source is the Garmin integration in Home
Assistant; an iPhone Shortcut that reads workouts from Apple Health is the fallback. Both send the same small message to a
separate webhook key:

- an id from the source, the name, the type, the start and the duration of the workout. **Nothing else.** No GPS track,
  no map, no heart rate. The Home Assistant recipe filters everything else out before it sends anything, and Puffin
  ignores unknown fields as well.
- Sending the same workout twice gives one entry; a changed duration updates it. A workout you have corrected or deleted
  is never overwritten or brought back.
- The entries are marked as automatic and can be edited.

A "log workout" button for manual entries is always there.

### Timesheets

- One file per person and period (a week, a month or any from and to), as **Word (.docx)**, with the same data as **PDF**
  and **CSV**. The Word and PDF timesheets are in Norwegian.
- The timesheet has the name and period, a table with date, project, from, to, break, hours and a note, absence with hours
  and a note, a sum per day and week, the weekly target and the deviation, and a sum for the period split into work,
  holiday and sickness. The hours per project are shown as well as the total.
- A signature line is optional and off by default.
- If entries still **need review**, you get a clear warning before the export.
- Puffin only makes a file for you to download. **It never sends a timesheet to anyone.**

### Privacy

- Only enter and leave times are stored for location, and for a workout only its id, name, type, start and duration, never routes, coordinates, heart rate or other health measurements.
- Each person sees their own time. Whether an admin can see everyone's is a setting.
- Passkeys, CSRF protection and rate limits on sign-in come from the Hedgerow kit; webhook keys are rate limited and
  stored as hashes.
- Deleting a person's data is possible, and old raw events are cleaned up.
- Everything is on your own server. All times are stored in UTC; the organisation's time zone (Europe/Oslo by default)
  decides how they are shown and where the days and weeks begin, daylight saving time included.

## Roadmap

Planned for after v1:

- Location tracking directly from the phone (for example through the Hedgerow app on iOS).
- Several organisations, invitations and roles in the interface (the data model has the organisation from the start).
- Billable time, rates, amounts and targets.
- Public sign-up and documentation for other people.

## Built with

One Rust server ([axum](https://github.com/tokio-rs/axum), [askama](https://github.com/askama-rs/askama) templates
rendered on the server), SQLite through [rusqlite](https://github.com/rusqlite/rusqlite), and the Hedgerow kit (`vole-kit`)
for sign-in, passkeys, users, settings, the design system and translations. The same foundation as the other Hedgerow
apps. The Dockerfile builds a static musl binary on Alpine for amd64 and arm64; images will be published with the first release.

## Build and run it (for developers)

You need Rust 1.99 (`rust-toolchain.toml` pins it) and, for the image, Docker.

```sh
cargo test --locked                       # unit tests and the in-process app tests
cargo run -- --data-dir ./data            # http://localhost:3020 (the setup link is printed in the log)
docker build --target server -t punctual-puffin .
```

(`docker compose up -d` builds the same image from a checkout and runs it with the data in `./data`.)

The server reads these settings, as flags or environment variables: `PUFFIN_DATA_DIR` (default `./data`; the database,
the session key and backups), `PUFFIN_HOST`, `PUFFIN_PORT` (default 3020) and `PUFFIN_PUBLIC_URL`. `docker-compose.yml`
shows the container setup (`./data` is mounted at `/data`).

`vole-kit` is a git dependency pinned to a tag. To work on both at once, point it at a local checkout of the
[Vigilant Vole](https://github.com/Ferdinand99/Vigilant-Vole) repository with a `[patch]` in an untracked
`.cargo/config.toml`.

## Contributing

Issues and pull requests are welcome, but note that the project is young and the plan is still moving. Use
[conventional commits](https://www.conventionalcommits.org/) (`feat:`, `fix:`, `chore:` ...), and make sure
`cargo fmt --all --check`, `cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked` pass. The
repository is public, so tests and examples use made-up people and data only (`alice`, `bob`). After changing a
dependency, run `scripts/notices.sh` (needs cargo-about 0.9.3) and commit the result: CI fails when
`THIRD-PARTY-NOTICES` is out of date or a dependency has a licence that is not on the allowlist in `about.toml`.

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
