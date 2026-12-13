# Development

Punctual Puffin is one Rust crate, `punctual-puffin` (library `punctual_puffin`, binary `punctual-puffin`), built on
[vole-kit](https://github.com/Ferdinand99/Vigilant-Vole/blob/main/docs/vole-kit.md), the shared Hedgerow kit in the
Vigilant Vole repository (git tag `vole-kit-v0.11.0`). The kit brings sign-in with passkeys and passwords, setup,
users and roles, General settings, sessions and the same-origin checks, request budgets, the database plumbing and
migrations, i18n, and the design system with its page layouts. Puffin adds the time model, zones, workouts, the
timesheet and reports.

## Layout

```
Cargo.toml            # vole-kit by git tag
build.rs              # copies the kit's templates into templates/kit/ (git-ignored)
rust-toolchain.toml   # Rust 1.99
src/
  main.rs, config.rs  # flags and PUFFIN_* environment variables
  lib.rs, server.rs   # start() (config, database, state), router(), the listener and shutdown
  product.rs          # KitConfig: names, cookie, token prefixes, menu, settings tabs, locales
  db.rs               # the migration set, time stamps, Source/Status/ReviewReason
  clock.rs            # the app's clock (a manual clock in tests)
  period.rs           # local days, ISO weeks, daylight saving time, public holidays
  summary.rs          # sums: counted work, other work, holiday, sickness, target, deviation
  org.rs, me.rs, admin.rs, access.rs, audit.rs
  scope.rs            # OrgScope: the organisation a request works in, /org/current and the instance administrator's switch
  org_split.rs        # "Move to own organisation": the plan, the move with its checks, and the page
  projects.rs, clients.rs, tags.rs, names.rs
  entries/            # entries, timer, breaks and their pages
  absences.rs, review.rs, calendar.rs, reports.rs
  zones/              # machine.rs (pure: events → entries), reconcile.rs, ticker.rs, ha.rs (recipe), pages.rs
  hooks/              # webhook keys and the two webhooks (ha.rs, workout.rs), recipe.rs (packages)
  workouts.rs, workouts/  # intake, type names, the Garmin recipe, "Log a workout"
  timesheet/          # the timesheet model, Word, PDF and CSV
  privacy.rs          # deleting a person's data, the nightly clean-up, the privacy page
migrations/           # 0001_puffin.sql and one numbered file per later change
templates/, static/, locales/ (en, nb), assets/fonts/ (Noto Sans for the PDF files)
tests/                # in-process app tests, one file per area, with tests/common
```

All times are stored in UTC as `YYYY-MM-DDTHH:MM:SSZ`. The instance's time zone (Settings → General, Europe/Oslo by default) is used
only for showing them, for where days and weeks begin, and for midnight.

## Build and test

You need Rust 1.99 (`rust-toolchain.toml` pins it, with clippy and rustfmt).

```bash
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked                  # unit tests and the in-process app tests in tests/
cargo test --locked --test zones     # one area
cargo run -- --data-dir ./data       # http://localhost:3020; the setup link is printed in the log
```

CI runs the same three checks on every pull request, the notices check (below), and Docker builds for amd64 and
arm64. Changes that touch only Markdown, `docs/`, `site/` or `LICENSE` skip CI.

The image:

```bash
docker build --target server -t punctual-puffin:dev .
```

## Working on the kit at the same time

Puffin takes vole-kit from its git tag. To build against a local checkout of the Vigilant Vole repository, create
`.cargo/config.toml` (git-ignored):

```toml
[patch."https://github.com/Ferdinand99/Vigilant-Vole"]
vole-kit = { path = "../Vigilant-Vole/kit" }
vole-kit-build = { path = "../Vigilant-Vole/kit/kit-build" }
```

CI and releases always use the tag in `Cargo.toml`.

## Migrations

`migrations/0001_puffin.sql` is frozen, and so is every file that has been released. Every schema change is a new
numbered file (`0008_…`), with a test that a database upgraded from the files before it ends up with the same schema as
a fresh one (see `tests/migrations.rs`).
Number a new file by merge order: take the next free number right before merging.

## Tests and test data

The repository is public, so tests, fixtures, examples and screenshots use made-up data only: people `alice` and
`bob`, made-up projects, `person.alice`, `sensor.alice_garmin_last_activities`, ids like `1000000001`. Never real
names, places, coordinates, workout names or Home Assistant entity names.

The Home Assistant recipes are compared byte for byte with `tests/fixtures/ha_snippet.yaml` and
`tests/fixtures/ha_garmin_snippet.yaml`. Change the fixture together with the recipe, and try a changed recipe in a
real Home Assistant before merging.

## Third-party notices

`THIRD-PARTY-NOTICES` holds the licence texts of the crates in the binary, of the Rust standard library and musl,
and of the Noto Sans fonts. After changing a dependency, run `scripts/notices.sh` (needs cargo-about 0.9.3) and
commit the result. CI fails when the file is out of date or a crate has a licence that is not on the allowlist in
`about.toml`; `scripts/notices.sh --check` runs the same check locally. On Windows, check with a checkout that has
LF line endings, or the check reports the whole file as changed.

## Commits and releases

Use [conventional commits](https://www.conventionalcommits.org/) (`feat:`, `fix:`, `docs:`, `chore:` …).
release-please opens the release pull request from them and writes `CHANGELOG.md`. A release publishes the image
for amd64 and arm64 to `ghcr.io/ferdinand99/punctual-puffin`.
