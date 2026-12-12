# mpd-wui

A single-binary web UI for [MPD](https://www.musicpd.org/): now playing with album art, transport controls, seek, volume and playback modes; a persistent mini-player; a queue with drag-to-reorder, shuffle and play-from-here; a library with debounced search, folder browsing and collections (artists, album artists, albums, genres, years); database settings; and live status over a WebSocket. Every view is a shareable URL, and the UI installs as a PWA.

This repository's container image runs **mpd-wui and nothing else**: a [`FROM scratch`](https://scratch.build) image with one statically linked binary. No libc, no shell, no package manager — the whole image is a single ~4 MB executable.

## Highlights

- **Scratch image, ~4 MB** — no base OS layer at all; the image is one static musl binary, running as a non-root numeric identity.
- **No runtime internet content** — no CDNs, web fonts, or external art lookups. Music metadata and album art come from your MPD server, never from the open web.
- **Frontend embedded** — the HTML/CSS/JS (vanilla, no build step, no dependencies) is baked into the binary at compile time; there are no asset files to mount.
- **Live status** — a WebSocket stream pushes player state and database changes; the UI interpolates progress locally between events.
- **Search without a database** — library search runs in-process over a snapshot of your whole collection; nothing to configure, nothing to migrate.
- **Multi-arch** — one tag for `linux/amd64`, `linux/arm64` and `linux/arm/v7`.
- **No volumes, no state** — caches live in memory and drop automatically when MPD reports a database change.
- **Built-in health check** — `docker ps` and `docker compose ps` report container health out of the box: the binary probes its own `/api/health` endpoint (a scratch image has no shell or curl to probe with). The probe covers the web server, not MPD — an MPD outage self-heals via automatic reconnect.

## Quick start

```sh
docker run -d --name mpd-wui \
  -p 8080:8080 \
  -e MPD_HOST=host.docker.internal \
  --add-host=host.docker.internal:host-gateway \
  cthelight/mpd-wui:latest
```

Then open <http://localhost:8080>.

`MPD_HOST` must point at your MPD server — the example assumes MPD runs on the Docker host's standard port 6600. Set `MPD_PASSWORD` if your server requires one. On Docker Desktop, `host.docker.internal` resolves out of the box; the `--add-host` line is what provides it on Linux.

### docker compose

```yaml
services:
  mpd-wui:
    image: cthelight/mpd-wui:latest
    ports:
      - "8080:8080"
    environment:
      MPD_HOST: host.docker.internal
      MPD_PORT: "6600"
      # MPD_PASSWORD: secret
    extra_hosts:
      - "host.docker.internal:host-gateway"
    restart: unless-stopped
```

## Configuration

| Variable | Default | Description |
| --- | --- | --- |
| `MPD_HOST` | `127.0.0.1` | Hostname or IP of the MPD server. |
| `MPD_PORT` | `6600` | MPD port. |
| `MPD_PASSWORD` | _(empty)_ | Optional MPD password. |
| `BIND_ADDR` | `0.0.0.0` | Address the web server binds. The image keeps `0.0.0.0` so the published port works. |
| `PORT` | `8080` | Web server port. |
| `CACHE_TTL` | `300` | Library snapshot TTL in seconds; a stale snapshot is served immediately and refreshed in the background. |
| `APP_TITLE` | `MPD: <host>` | Display name: wordmark and tab title. |
| `RUST_LOG` | `info` | Log filter (tracing-subscriber syntax). |

## Security notes

- **mpd-wui has no authentication by design.** Anyone who can reach the port can control playback and the queue — it is meant to run on a trusted network or behind your own reverse proxy with auth.
- The image binds `0.0.0.0` inside the container so the published port works; control what you publish (`-p 127.0.0.1:8080:8080` for local-only).
- The MPD bridge itself can require a password (`MPD_PASSWORD`).
- The container runs as a non-root numeric identity in a scratch image — there is no shell inside.

## Building from source

`make` prints help; `make doctor` checks prerequisites and prints instructions
for anything missing (it never changes the host itself).

```sh
make build    # multi-arch (amd64, arm64, armv7) -> dist/*.tar (OCI layout)
make push     # same, pushed to the registry (run `make login` first)
make dev      # build for this machine only and load into docker (fast iteration)
make check    # verify locally: fmt, clippy, tests, release check
```

The image name defaults to `cthelight/mpd-wui` and the version is derived from
git: an exact `vA.B.C` tag produces that tag (plus `:latest`); otherwise the
most recent `vX.Y.Z` plus the current sha. Both are overridable:

```sh
make IMAGE=ghcr.io/me/mpd-wui VERSION=1.2.3 push
```

Cross-arch builds need no QEMU or binfmt handlers: the image build
cross-compiles every target natively on the build machine (the official rust
image has no arm/v7 variant, so emulation from that base isn't possible
anyway). The arm cross-linkers come from musl.cc and are pinned by sha256 in
the Dockerfile; if upstream rotates a toolchain the build fails loudly and
the `*_TOOLCHAIN_SHA256` build args need refreshing. Cross-builds are only
supported from an x86_64 build host — `make doctor` checks this. The Makefile
makes no host changes at all: it only builds Docker objects and writes
artifacts under `dist/`.

The build itself is multi-stage: `rust:1-alpine` (running on the build
machine's own architecture) compiles mpd-wui statically against musl for each
target (with a dependency-cache stage so source-only edits rebuild in
seconds), and the final stage is `FROM scratch` — one statically linked
executable and nothing else.

## How it works

One binary, three faces: the embedded frontend (static assets plus a PWA
shell), a JSON/REST + WebSocket API (axum), and an MPD client that holds a
serialized command connection, an idle connection for player events, and
ephemeral connections for binary album-art reads. Library search runs
in-process over a snapshot of the whole database, rebuilt when `CACHE_TTL`
expires or MPD reports a change; album art is proxied through the UI and
cached for an hour. Both caches drop automatically on database changes and
can be cleared from the Settings view.

```
┌──────────────────────────── scratch image ────────────────────────────┐
│                                                                       │
│  /mpd-wui ────────── static Rust binary (musl)                        │
│    ├── embedded UI: HTML/CSS/JS, no build step, no CDN                │
│    ├── JSON API + WebSocket status stream (axum)                      │
│    ├── in-process fuzzy search over a library snapshot                │
│    └── album-art proxy + one-hour cache                               │
│                                                                       │
└───────────────────────────────┬───────────────────────────────────────┘
                                │  MPD protocol over TCP (default 6600)
                                ▼
                        your MPD server → music library
```