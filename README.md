# Heimdall

Lightweight container orchestration for a single machine: zero-downtime deploys, instant rollbacks and self-healing for Docker apps.

Heimdall starts a new release beside the one that is live, waits until it answers its health
check, points a shared Caddy at it, and only then stops the old one. Visitors never see a gap. A
release that never becomes healthy is removed and the old one carries on serving. The last three
releases stay on disk, so a rollback takes seconds.

It is one binary with no database: Docker labels, Caddy's own config and its upstream files are the state.

## Commands

```sh
heimdall deploy deploy/heimdall.yml --env staging --release "$GITHUB_SHA" [--version api-v1.3.0]
heimdall rollback deploy/heimdall.yml --env staging [--to <commit | version | sha256:digest>]
heimdall status deploy/heimdall.yml --env staging
heimdall watch
```

Build the images first; Heimdall never builds. A deploy:

1. checks every `<image>:<release>` exists and pins the image ID (`sha256:…`) it points at;
2. waits for any other deploy of the same app and environment to finish;
3. runs the migration, if there is one, in a throwaway container, and stops if it fails;
4. starts each service, in `after` order, and waits for its health path to answer 2xx;
5. points Caddy at the new containers, letting requests in flight finish;
6. stops the old release ten seconds later and removes anything older than the last three.

Containers and the migration run from that image ID, not the tag, so rebuilding a tag never
changes what a release runs, and a rollback restarts exactly the bytes that ran before. Each
container carries the commit, the optional `--version` and the image ID as labels; `status`
shows all three (`web  live 6587e3a0 web-v1.3.0 sha256:0123456789ab`), watcher alerts name
them, and `rollback --to` accepts any of them.

Caddy can drop a new connection while it reloads its config, so a switch does not reload it. Each
route reads its container's address from a file in `$HEIMDALL_STATE/caddy/upstreams`, and a switch
replaces that file. Only a change to the routes themselves, such as a new service or host, reloads.

If anything fails before step 5, what the deploy started is removed and the live release is
untouched. A rollback runs steps 4 to 6 against a kept release, and never migrates.

Deploying the release that is already live restarts nothing: it reapplies the routes, so a change
to `hosts` takes effect at once. Any other change to a service needs a new release. A hostname no
app claims gets a 404.

## Watching

`heimdall watch` checks the health path of every live container every 15 seconds. After three
failures in a row it restarts the container. If three restarts in ten minutes do not help, it
stops restarting and sends one Telegram message with the last log lines, then another when the
container recovers. A route that points at a missing container also gets one message.

Set `HEIMDALL_TELEGRAM_TOKEN` and `HEIMDALL_TELEGRAM_CHAT_ID` to send messages; without them,
alerts only go to the log. `deploy/systemd/heimdall-watch.service` runs it as a user service,
reading both from `~/.config/heimdall/watch.env`:

```sh
cp deploy/systemd/heimdall-watch.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now heimdall-watch
loginctl enable-linger "$USER"
```

Containers deployed before 0.2.0 carry no health labels, so the watcher only checks that they
are running until their next deploy.

## Secrets

Env files can live in [Bitwarden Secrets Manager](https://bitwarden.com/products/secrets-manager/)
instead of on disk. Name each secret after the file it belongs to, as its path under `~/.config`
plus the variable: `shop/production.env/DATABASE_URL`. `deploy/secrets/heimdall-secrets` reads
them all with `bws`, writes each file to `$XDG_RUNTIME_DIR/heimdall-secrets` (RAM, so gone on
reboot) and points `~/.config/<path>` at it, so `env_file` paths keep working. It runs at boot
and every five minutes; a change in Bitwarden reaches the next deploy, not running containers.

```sh
cp deploy/secrets/heimdall-secrets ~/.local/bin/
cp deploy/systemd/heimdall-secrets.* ~/.config/systemd/user/
# ~/.config/bitwarden/bws.env (mode 600): BWS_ACCESS_TOKEN=..., and BWS_SERVER_URL for the EU cloud
systemctl --user daemon-reload
systemctl --user enable --now heimdall-secrets.service heimdall-secrets.timer
```

It refuses to replace a real file, so move the old one away first. If Bitwarden cannot be reached
at boot, running containers keep their environment but deploys fail until it can. Set
`HEIMDALL_SECRETS_IGNORE` to comma-separated key prefixes the iMac should skip.

## Config

Each app keeps `deploy/heimdall.yml` next to its code:

```yaml
app: shop

env:
  production:
    env_file: ~/.config/shop/production.env
    services:
      web:
        hosts: [shop.example]
        volumes: ["shop_data:/data"]
  staging:
    env_file: ~/.config/shop/staging.env
    services:
      web:
        hosts: [staging.shop.example]

services:
  - name: web
    image: shop-web
    port: 3000
    health: /
    after: [api]
    release_env: SENTRY_RELEASE
    env:
      TRUST_PROXY: "true"
    read_only: true
    tmpfs: [/tmp]
    memory: 1g
    pids: 256
  - name: api
    image: shop-api
    port: 3001
    health: /health/live
    internal_port: 9101

migrate:
  service: api
  command: [node, dist/migrate]
```

Heimdall also still reads `heimdall.toml`, with the same keys and `[[service]]` for each service.

| Key | Meaning |
| --- | --- |
| `port` | The port the container listens on. |
| `health` | A path that answers 2xx without doing anything expensive. |
| `health_timeout_secs` | How long a new container gets to become healthy. Default 60. |
| `hosts` | Public hostnames Caddy routes to this service. |
| `internal_port` | Makes the service internal: other containers reach it at `http://heimdall-caddy:<port>`. Unique across every app. |
| `after` | Services that must be healthy before this one starts. |
| `release_env` | A variable that receives the release for error tracking: the `--version` when one is given, otherwise the commit. |
| `env` | Fixed variables, such as `TRUST_PROXY: "true"`. Secrets belong in `env_file`. |
| `env_file`, `volumes`, `memory`, `pids`, `read_only`, `tmpfs` | Passed to `docker run`. |

Every service needs `hosts` or an `internal_port`. Anything under `env.<env>.services.<name>`
overrides `hosts`, `volumes`, `env_file` and `internal_port` for that environment.

Every container runs with `--restart unless-stopped`, `--cap-drop ALL` and
`no-new-privileges`, and is published only on a random loopback port for health checks.

Old and new releases run side by side for a few seconds, so a migration must work with both: add
a column in one deploy, and stop using then drop the old one in the next.

## Install

1. Run the shared Caddy:

   ```sh
   export HEIMDALL_STATE=~/.local/state/heimdall
   mkdir -p "$HEIMDALL_STATE/caddy" "$HEIMDALL_STATE/caddy-state"
   docker network create imac-tunnel
   docker compose -f deploy/caddy/compose.yml up -d
   ```

   Caddy's admin API listens only on a Unix socket in `$HEIMDALL_STATE/caddy`, so no container
   can change its routes.

2. Download `heimdall-x86_64-linux` from the latest release to `~/.local/bin/heimdall`.

3. Point your tunnel or reverse proxy at `heimdall-caddy:8080` on that network. For a Cloudflare
   tunnel, `deploy/cloudflared/compose.yml` runs the connector beside Caddy: put
   `TUNNEL_TOKEN=...` in a file readable only by you and start it with
   `HEIMDALL_TUNNEL_ENV=<that file> docker compose -f deploy/cloudflared/compose.yml up -d`.
   It uses HTTP/2 rather than QUIC, which survives a flaky home connection better.

`HEIMDALL_NETWORK` and `HEIMDALL_STATE` override the network and state directory.

## Licence

MIT
