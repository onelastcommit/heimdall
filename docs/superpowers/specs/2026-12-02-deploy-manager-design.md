# Deploy manager: design

Named `heimdall`. Written 2026-12-02.

## Why

Every app on the iMac deploys with `docker compose up`, which stops the old container before the new
one answers. A deploy therefore drops requests for as long as the new container takes to start, a
broken release goes live before anyone sees it fail, and a container that is running but unhealthy
stays that way until someone notices. Kubernetes would fix this, but it is built for many machines and
there is one.

`heimdall` is a single Rust binary that switches an app to a new release with no gap, refuses a release
that never becomes healthy, keeps old releases for a fast rollback, and restarts containers that stop
answering.

## Scope

In:

- `heimdall deploy`: start the new release beside the old one, migrate, wait for health, switch
  traffic, stop the old one.
- `heimdall rollback`: the same switch, to a release that is still on disk, without migrating.
- `heimdall status`: what is live for each app, and what is kept.
- `heimdall watch`: a daemon that restarts unhealthy containers and alerts when restarting does not help.
- One shared Caddy in front of every app.

Out:

- Building images. The app's workflow builds them, as today.
- More than one live copy of a service, and scaling the number of copies up and down. A later
  feature; it helps most once there is a second machine.
- A web dashboard. `status` covers it.
- Secrets. Env files stay on the iMac where they are.

## Pieces

```text
Cloudflare tunnel ──► heimdall-caddy:8080 (shared, on imac-tunnel)
                        ├─ getcursus.app      ──► cursus-production-web-<release>
                        └─ atomicstreaks.co   ──► atomic-streaks-production-web-<release>
other containers ───► heimdall-caddy:9101 ──► cursus-production-api-<release>   (internal)

heimdall deploy / rollback / status ──► docker CLI
                                 └─► Caddy admin API (Unix socket)
heimdall watch (systemd user service) ──► same two
```

- **Docker** through the `docker` CLI, so it always speaks the engine's own version.
- **Caddy** through its admin API on a Unix socket in a host directory, never a TCP port, so no
  container on `imac-tunnel` can rewrite routes. Caddy runs as the iMac user with `--resume`, so the
  routes `heimdall` sets survive a restart. Its compose file lives in this repository.
- **No database.** Each container carries labels: `heimdall.app`, `heimdall.env`, `heimdall.service`,
  `heimdall.release`. Caddy's config says which release is live. `status`, `rollback` and the watcher
  read state from those two and nothing else.

## Per-app config

`deploy/heimdall.toml`, in the app's repository, reviewed in the app's pull requests:

```toml
app = "atomic-streaks"

[env.production]
env_file = "~/.config/atomic-streaks/production.env"

[env.production.services.web]
hosts = ["atomicstreaks.co"]
volumes = ["atomic-streaks_waitlist-data:/data"]

[env.staging]
env_file = "~/.config/atomic-streaks/staging.env"

[env.staging.services.web]
hosts = ["staging.atomicstreaks.co"]
volumes = ["atomic-streaks-staging_waitlist-data:/data"]

[[service]]
name = "web"
image = "atomic-streaks-web"
port = 3000
health = "/api/app-config"
release_env = "SENTRY_RELEASE"
memory = "1g"
pids = 256
read_only = true
tmpfs = ["/tmp", "/app/apps/web/.next/cache:uid=1000,gid=1000"]
```

An app that migrates on deploy adds:

```toml
[migrate]
service = "api"
command = ["pnpm", "db:migrate:deploy"]
```

- An app has one or more environments. The app name plus the environment name is the unit `heimdall`
  deploys and locks, so production and staging never block each other.
- `[env.<env>.services.<service>]` overrides `hosts`, `volumes`, `env_file` and `internal_port` for
  one environment.
- `hosts` makes a service public. A service with `internal_port` instead is internal: other
  containers reach it at `http://heimdall-caddy:<internal_port>`, a Caddy listener of its own, so it
  gets the same switch as a public service. Docker cannot add a network alias to a running
  container, which rules out reaching it by name. Ports must be unique across every app.
- Every container gets `cap_drop: ALL` and `no-new-privileges`, the hardening every compose file
  already sets. `memory`, `pids`, `read_only`, `tmpfs` and `volumes` are optional.
- `after = ["api"]` orders services that depend on each other.
- `release_env` names a variable that receives the release, for Sentry.
- `[migrate]` is optional. atomic-streaks has nothing to migrate, and Cursus migrates in CI, so both
  leave it out.

## `heimdall deploy <config> --env <env> --release <sha>`

1. Parse and validate the config, and check every image `<image>:<release>` exists. Nothing has
   started yet, so a mistake here costs nothing.
2. Take the lock for app plus environment, a file lock in `~/.local/state/heimdall/`. A second deploy
   of the same pair waits for it.
3. If there is a `[migrate]`, run its command once in a throwaway container from the new image, with
   the service's env file. A non-zero exit stops the deploy with nothing changed.
4. For each service, in `after` order, start `<app>-<env>-<service>-<release:8>` on `imac-tunnel`
   with an ephemeral loopback port and `--restart unless-stopped`, so Docker itself restarts a crash
   and brings it back after a reboot, and poll `health` through that port until it answers 2xx. Each
   service gets 60 seconds, configurable per service. If one never answers, remove every container
   this deploy started and exit non-zero. The old release keeps serving throughout.
5. Point each service's Caddy route at its new container, in one config change for the whole app, so
   the app's services switch together. A host-wide lock guards this read-modify-write, so two apps
   deploying at once cannot overwrite each other's routes. Caddy lets requests already in flight on the old upstream
   finish.
6. Wait ten seconds, then stop the old release's containers. Keep the last three releases' stopped
   containers and images, and remove anything older.

A volume is shared by both releases while they overlap. That is fine for the waitlist's SQLite
file, which locks across processes on one disk, and it is why a migration must work with the old
code as well as the new one.

`rollback <config> --env <env> [--to <release>]` starts the kept release and runs steps 4 to 6. It
never runs a migration.

## `heimdall watch`

A systemd user service.

- Every 15 seconds, probe the health path of every live container `heimdall` manages.
- Three failures in a row: restart that container.
- Three restarts of one service in ten minutes: stop restarting it and send a Telegram message
  through the existing bot, with the app, environment, service and last log lines. One message per
  incident, and another when it recovers.
- On start, and so after a reboot, compare Caddy's routes with the live containers, and alert on a
  route that points at a container that is missing or stopped.
- It never deploys and never changes which release is live.

## Errors

- Every failure leaves the previous release serving, except a failure after step 5, where the new
  release is already live and healthy and only cleanup is left. Cleanup failures are reported and
  retried by the next deploy.
- Every command prints what it did in plain lines a workflow log can show, and exits non-zero on
  failure so the workflow fails.
- If Caddy's admin API is unreachable, `deploy` stops before step 5 and removes the new containers.

## Testing

- Unit tests for config parsing and for the deploy and rollback sequence, against fake Docker and
  Caddy clients behind traits, including each failure point above.
- An integration test in CI on a GitHub Linux runner with real Docker and Caddy: deploy a tiny HTTP
  image, keep requests running through Caddy during a second deploy and a rollback, and assert none
  of them failed.

## Rollout

1. Put the shared Caddy on the iMac, with no routes. Nothing changes.
2. atomic-streaks staging: add `deploy/heimdall.toml`, replace the workflow's compose steps with
   `heimdall deploy`, and point the tunnel route for `staging.atomicstreaks.co` at Caddy. Check a deploy
   and a rollback with requests running.
3. atomic-streaks production, then its API, then the other apps one at a time. Cursus's web needs
   `API_ORIGIN=http://cursus-production-api`. Walkthrough's own Caddy becomes one service behind the
   shared one.
4. Once an app is moved, its `deploy/compose.yml` is deleted.

The binary is released on GitHub for `x86_64-unknown-linux-gnu`, and the iMac installs it into
`~/.local/bin`.
