# Installing Punctual Puffin

Puffin is one server: the web pages, the two webhooks for Home Assistant and the SQLite database, in one process.
Run it once per household or team.

Version 0.1.0 is out ([release notes](https://github.com/Ferdinand99/Punctual-Puffin/releases/tag/v0.1.0)). The Docker
image is published for amd64 and arm64 as `ghcr.io/ferdinand99/punctual-puffin`, tagged with the version (`0.1.0`) and
`latest`.

## Docker Compose

You need Docker 23 or later. Save this as `docker-compose.yml` (the one in the repository is the same, with every
setting explained):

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

Then start it and open `http://<host>:3020/setup` to create the first administrator:

```bash
docker compose up -d
```

`latest` follows the newest release. To stay on one version until you choose to move, use the version tag
(`punctual-puffin:0.1.0`) instead.

Until the first administrator exists, `/setup` asks for a setup token, so nobody else on the network can claim the
install. Either set `PUFFIN_SETUP_TOKEN` yourself, or read the one Puffin makes up and logs at the first start
(`docker compose logs punctual-puffin`, a line with `/setup?token=…`). Scripted installs can set
`PUFFIN_SETUP_OPEN=1` instead.

Everything lives in `./data` next to `docker-compose.yml`: the database `puffin.sqlite`, the session key and the
copies of the database that Puffin takes before an upgrade and before an administrator moves a person to an organisation of their own (`backups/`). Back up that folder.

## Plain Docker

```bash
docker run -d --name punctual-puffin --restart unless-stopped \
  -p 3020:3020 -v /opt/punctual-puffin:/data \
  -e PUFFIN_PUBLIC_URL=https://time.example.com \
  ghcr.io/ferdinand99/punctual-puffin:latest
```

## Build from source

To run the code on `main` or your own changes, build the image from a checkout. You need Docker 23 or later (BuildKit)
and git.

```bash
git clone https://github.com/Ferdinand99/Punctual-Puffin.git
cd Punctual-Puffin
docker build --target server -t punctual-puffin .
```

Run `punctual-puffin` instead of the published image in the commands above. With Compose, replace the `image:` line in
`docker-compose.yml` with the `build:` line that is there as a comment, and start with `docker compose up -d --build`.
The first build compiles the server in the image and takes a few minutes; later builds reuse the cache.

## Without Docker

Puffin is one binary. With Rust 1.99 (`rust-toolchain.toml` pins it):

```bash
cargo build --release --locked
./target/release/punctual-puffin --data-dir /var/lib/punctual-puffin
```

`punctual-puffin --help` lists the flags.

## Settings at start

Each flag has an environment variable. Everything else is set in the app.

| Variable | Flag | Default | What |
|---|---|---|---|
| `PUFFIN_DATA_DIR` | `--data-dir` | `./data` (`/data` in the image) | The folder for the database, the session key and the copies taken before an upgrade. |
| `PUFFIN_PORT` | `--port` | `3020` | The port to listen on. |
| `PUFFIN_HOST` | `--host` | `0.0.0.0` | The address to listen on. |
| `PUFFIN_PUBLIC_URL` | `--public-url` | (none) | The address people use, like `https://time.example.com`. It goes into links and into the Home Assistant recipes, and it is stored as the public URL under Settings → General at every start. Without it, Puffin uses the address of each request. |
| `PUFFIN_TRUST_PROXY` | | off | `1` behind a reverse proxy that sets `X-Forwarded-*` (Caddy, Traefik, nginx and the like). |
| `PUFFIN_SETUP_TOKEN` | | (random, logged at the first start) | `/setup` only opens with `?token=<value>` until the first administrator exists. |
| `PUFFIN_SETUP_OPEN` | | off | `1`: `/setup` needs no token (scripted installs). |
| `PUID` / `PGID` | | `1000` / `1000` | The user the app runs as in the container. The data folder is handed to it at start. |
| `TZ` | | UTC | The time zone of log timestamps. The pages use the instance's time zone (Settings → General). |
| `RUST_LOG` | | `info` | Log filter, such as `info,punctual_puffin=debug`. |

## Reaching Puffin

Home Assistant has to reach Puffin to send arrivals, departures and workouts. Keep Puffin on your own network or
behind a VPN when Home Assistant is there too. If it must be reachable from the internet, put it behind HTTPS, set
`PUFFIN_TRUST_PROXY=1` and `PUFFIN_PUBLIC_URL` to the HTTPS address, and give every person a passkey or a strong
password. The webhooks only take requests with a webhook key, and they are rate limited.

### Health checks

- `GET /healthz` answers 200 "ok" while Puffin runs. Point the container health check and a reverse proxy at it.
- `GET /healthz/ticker` answers 503 when the background job that turns zone events into entries has not finished
  a round for more than 5 minutes, and 200 "ok" otherwise. Point an uptime monitor at it, not the reverse proxy:
  the web pages keep working while the job is stopped.

## After the first sign-in

1. **Settings → General**: the site name, the public URL and the time zone (days, weeks and midnight follow it).
2. **Settings → Organisation**: the name, the public holiday calendar (Norway or none), the longest timer, and
   whether administrators see everyone's time.
3. **Settings → Users**: add the other people. Roles are admin, editor and viewer (a viewer can read but not change).
   Then set each person's weekly target and vacation days under **Settings → Organisation → People**, or let each
   person do it under **Settings → Me**.
4. **Settings → Projects**: the projects, each with the switch for whether it counts toward the weekly target.
   Clients and tags are optional (**Settings → Clients**, **Settings → Tags**).
5. **Zones** and **Settings → Keys**: connect Home Assistant, see [Home Assistant](home-assistant.md).
6. Coming from solidtime? See [Import from solidtime](import-solidtime.md).
7. One installation for more than one organisation, or somebody who needs their own projects and clients? See
   [Organisations](organisations.md). Nothing has to be done for a single organisation.

## Upgrading

Pull the new image and start it again (`docker compose pull && docker compose up -d`), or build it from source.
Before a new version changes the database, Puffin copies it into `backups/` in the data folder. Copies older than 30 days are removed at night, apart from the two newest copies from before an upgrade, which are
always kept. To go back to the version before, stop Puffin, put the copy back as `puffin.sqlite` (and remove
`puffin.sqlite-wal` and `puffin.sqlite-shm` next to it), then start the older version.

The same folder holds the copy Puffin writes before an administrator moves a person to an organisation of their own
(`puffin-before-split-<time>.db`). It holds the whole database. It follows the 30 days like the others and is never
one of the two that are always kept, so copy it out of the folder if it should live longer, and delete it once it is
not needed.

Read the release notes before you upgrade.
