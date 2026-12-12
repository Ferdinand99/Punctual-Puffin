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

> **Pre-release, not ready for general use.** Punctual Puffin is being built in the open and there is no release yet: no
> published image and no version to install. The core already works on `main`: timer and entries, absence, the weekly
> target, zones fed by Home Assistant, workouts from Garmin and the Word timesheet. You can build it from source and run
> it (see [Build and run it from source](#build-and-run-it-from-source)). Parts of the plan are still missing; they are
> marked as coming below. Progress and the full pitch are on the [website](https://hedgerow.tools/Punctual-Puffin/).

Punctual Puffin ("Puffin") is a time tracker that does what a tool like Toggl or solidtime does (timer, manual entries,
projects) and adds location-based tracking as a built-in part, not an add-on. [Home Assistant](https://www.home-assistant.io/)
tells Puffin when you arrive at a place and when you leave, and Puffin starts and stops the entry for you. At the end of
the week you get a timesheet you can read through, correct and hand in yourself. It is self-hosted, so your working
hours stay on your own server. Nothing is ever sent anywhere automatically.

## What works today

This is what is on `main` now.

- **Timer and entries.** Start and stop a timer from the "Today" page, or add an entry by hand with a project, a start
  and an end or a duration, and a description. Edit and delete entries. A forgotten timer is closed after a number of
  hours the administrator sets, and marked for a look.
- **Quick start.** Pin the projects you use most and one tap on "Today" starts the timer on one of them.
- **Breaks.** An entry can have breaks (from and to, or a number of minutes) that are taken off its hours, and the timer
  has a break button.
- **Today and week pages.** Today shows the running timer, quick start and the day's entries. The week page lists the
  week by day with the sums.
- **Projects.** Each project has a switch for whether it counts toward the weekly target, so home working, courses or
  training can count while other projects do not. Projects can be archived.
- **Absence.** Holiday and sickness, for whole days (a date range skips weekends and public holidays) or a number of
  hours, with a note.
- **Weekly target and vacation.** Each person has a weekly target in hours that is effective from a date, so earlier
  weeks keep the target they had, and a number of vacation days per year. Puffin shows the vacation balance. Absence
  counts toward the target. A built-in Norwegian public-holiday calendar lowers the target on public holidays; it can
  be switched off.
- **Zones and location tracking.** See [How location tracking works](#how-location-tracking-works).
- **Workouts.** From a Garmin watch through Home Assistant, plus a "Log a workout" form. See [Workouts](#workouts).
- **Timesheet and Word export.** A timesheet page per person and period, and a Word (.docx) file. See
  [Timesheets](#timesheets).
- **People and roles.** Several people share one organisation, each with their own time. Roles are admin, editor and
  viewer (a viewer can read but not change). Sign-in with passkeys or a password comes from the Hedgerow kit.
- **Admin access and approval.** An administrator can see and correct everyone's time, if the organisation allows it
  (a setting). A change made by someone else is marked, and the person has to approve it or undo it.
- **"Needs a look".** Anything Puffin closed, stopped or changed by itself, and any change made by someone else, is
  listed until you approve it. Puffin never guesses in silence.
- **English and Norwegian Bokmål** in the interface, in the Hedgerow sidebar layout.

### Coming before the first release

Not on `main` yet, so not something you can use today:

- Clients and tags for projects, and a calendar view.
- Reports per person, project and period, and PDF and CSV exports of the timesheet.
- Import from solidtime, repeatable without creating duplicates.
- A privacy page and deleting a person's data, with the nightly clean-up of old raw events.
- The first release (0.1.0) with a published Docker image.

### How location tracking works

1. In Puffin you make a **zone**: a name, a project and a few settings. Zones belong to one person.
2. Each person creates a **webhook key** in Puffin. It is shown once, stored only as a hash, and can be revoked.
   Puffin shows a ready-made Home Assistant recipe (a package file with an automation and a `rest_command`) to paste in.
3. Home Assistant tells Puffin that a person **entered** or **left** a zone, with the time, over HTTPS and with the key.
   Puffin only accepts zones that belong to the person the key belongs to.
4. Puffin turns the events into entries:
   - A person has to be in the zone for **3 minutes** (the default) before an entry starts, which ignores driving past.
     The entry starts at the time the person arrived, not when the 3 minutes ran out.
   - A person has to be out for **10 minutes** (the default) before the entry ends, which ignores GPS that jumps. The
     entry ends at the time the person left. If they come back within that time, it is the same entry.
   - An entry that is still open after 12 hours, or at midnight if the zone is set to close then, is closed and marked
     **needs a look**.
   - A timer you start by hand and a zone entry cannot run at the same time; the one that starts last ends the other
     and marks it.
   - Events that arrive twice, late or in the wrong order give the same result as if they had come in order.
   - The two delays can be changed per zone.

**Only the enter and leave times are stored. Never coordinates, never a track.** Puffin does not receive a position at
all, only "person X entered zone Y at this time", and it ignores any other field in the message. The raw events are kept
in a log for troubleshooting and corrections. (The nightly clean-up that removes old events is part of the privacy work
that is still coming, so for now they are kept.)

Tracking straight from a phone, without Home Assistant, is planned for later.

### Workouts

Workouts count toward the weekly target when you choose a project for them in your own settings. Garmin workouts come in
through the Garmin integration in Home Assistant, with a recipe Puffin makes for you. The "Log a workout" form adds one
by hand. The workout webhook takes this and nothing else:

- an id from the source, the start, the length and the type of the workout, and optionally a name. **Nothing else.** No
  GPS track, no map, no heart rate. Puffin ignores unknown fields and never stores them.
- Sending the same workout twice gives one entry; a changed length updates it, unless you have changed the entry
  yourself, and then it is marked for a look instead. A workout you have deleted is never brought back.
- The entries are marked as automatic and can be edited.

An iPhone Shortcut that reads workouts from Apple Health is not built; the webhook is ready for other senders.

### Timesheets

- A timesheet page per person and period (up to a year), and a **Word (.docx)** file with the same data. The Word
  timesheet is in Norwegian. PDF and CSV are coming.
- The timesheet has a table per week with date, project, from, to, break, hours and a note, absence with hours and a
  note, a sum per day and per week, the weekly target and the deviation, the hours per project, the vacation balance and
  a sum for the period.
- A date and signature line is optional and off by default.
- If entries still **need a look**, you get a clear warning before the export.
- Puffin only makes a file for you to download. **It never sends a timesheet to anyone.**

### Privacy

- For location, only enter and leave times are stored. For a workout, only its id, start, length, type and an optional
  name: never routes, coordinates, heart rate or other health measurements.
- Each person sees their own time. Whether an administrator can see everyone's is a setting, and what an administrator
  changes in someone's time has to be approved by that person.
- Passkeys, CSRF protection and rate limits on sign-in come from the Hedgerow kit. Webhook keys are rate limited and
  stored as hashes.
- Everything is on your own server. All times are stored in UTC; the organisation's time zone (Europe/Oslo by default)
  decides how they are shown and where the days and weeks begin, daylight saving time included.
- Coming: a privacy page, deleting a person's data, and the nightly clean-up of old raw events.

## Roadmap

Planned for after the first release:

- Location tracking directly from the phone (for example through the Hedgerow app on iOS).
- Several organisations, invitations and a fuller role setup in the interface (the data model has the organisation
  from the start).
- Billable time, rates and amounts.
- Public sign-up and documentation for other people.

## Built with

One Rust server ([axum](https://github.com/tokio-rs/axum), [askama](https://github.com/askama-rs/askama) templates
rendered on the server), SQLite through [rusqlite](https://github.com/rusqlite/rusqlite), and the Hedgerow kit (`vole-kit`)
for sign-in, passkeys, users, settings, the design system and translations. The same foundation as the other Hedgerow
apps. The Dockerfile builds a static musl binary on Alpine for amd64 and arm64; images will be published with the first release.

## Build and run it from source

There is no published image yet, so you build it yourself. You need Rust 1.99 (`rust-toolchain.toml` pins it), or Docker for the image.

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
