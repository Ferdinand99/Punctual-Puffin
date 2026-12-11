<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/puffin-logo-dark.svg">
    <img src="assets/brand/puffin-logo-light.svg" alt="Punctual Puffin" width="420">
  </picture>
</p>

<p align="center"><strong>A self-hosted time tracker with location-based entries.</strong></p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-blue.svg" alt="License: AGPL-3.0"></a>
</p>

> **Status: under construction, not released yet.**

Punctual Puffin is a Hedgerow app: one Rust server with server-rendered pages and SQLite, built on the shared Hedgerow kit for sign-in, passkeys, users and settings. It runs in a container; everything it stores is in one data directory.

## Run it

```sh
docker compose up -d
```

The server listens on port 3020 and keeps its data in `./data`. The first start prints a one-time setup address in the log. See `docker-compose.yml` for the environment variables (`PUFFIN_DATA_DIR`, `PUFFIN_PORT`, `PUFFIN_PUBLIC_URL`).

## License

GNU Affero General Public License, version 3 (see `LICENSE`). The notices for third-party software in the container image are in `THIRD-PARTY-NOTICES`.
