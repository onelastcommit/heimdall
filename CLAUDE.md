# Heimdall

Read `README.md` first: it documents the commands, the server setup and every config key. Update it
in the same PR when any of those change.

## Config format

- App configs are YAML (`deploy/heimdall.yml`). Write examples, fixtures and docs in YAML.
- TOML is only kept so that older `heimdall.toml` files still load. A new key must work in both.

## Checks

CI runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`,
`cargo build --release` and `tests/integration.sh`.

The integration test needs Linux. On a Mac it stops at "could not reach Caddy's admin socket", so
rely on CI for it and say that it was not run locally.

## Releasing

- A feature or fix PR bumps `version` in `Cargo.toml`, and `Cargo.lock` with it.
- Pushing a `v*` tag builds the Linux binary and publishes the GitHub release.
- Apps deploy with the binary installed on the iMac at `~/.local/bin/heimdall`. Install the new
  release there before any app's config uses something it added, or that app's next deploy fails.
