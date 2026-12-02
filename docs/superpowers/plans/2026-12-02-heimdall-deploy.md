# Heimdall deploy, rollback and status: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A `heimdall` binary that deploys, rolls back and reports a Docker app behind a shared Caddy with no dropped requests, proven by an integration test in CI.

**Architecture:** A synchronous Rust CLI. Three narrow traits (`Docker`, `Caddy`, `Probe`) wrap the outside world, so the deploy sequence in `deploy.rs` is tested against fakes. `CliDocker` shells out to `docker`; `SocketCaddy` speaks HTTP/1.0 to Caddy's admin API on a Unix socket; `TcpProbe` does a plain HTTP GET. Route changes to Caddy are pure functions over its `servers` JSON in `routes.rs`.

**Tech Stack:** Rust 2024 edition (1.89 or newer, for `std::fs::File::lock`), clap 4 (derive), serde 1, toml 1, serde_json 1, anyhow 1. Caddy `2.10.2` in Docker. No HTTP or Docker client crates.

This plan covers `deploy`, `rollback`, `status`, the shared Caddy and the CI proof. The watcher and the atomic-streaks rollout get their own plans afterwards.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-12-02-deploy-manager-design.md`.
- British English in prose, README and messages. No code comments.
- Container names: `<app>-<env>-<service>-<release:8>`. Route ids: `<app>-<env>-<service>`.
- Labels on every container: `heimdall.app`, `heimdall.env`, `heimdall.key` (`<app>-<env>`), `heimdall.service`, `heimdall.release`.
- Every container: `--restart unless-stopped`, `--cap-drop ALL`, `--security-opt no-new-privileges:true`, `-p 127.0.0.1::<port>`.
- Caddy public listener `:8080` inside the container, published on `127.0.0.1:${HEIMDALL_HTTP_PORT:-8099}`. Admin API only on `unix//run/heimdall/admin.sock`.
- Defaults: network `imac-tunnel` (`HEIMDALL_NETWORK`), state dir `~/.local/state/heimdall` (`HEIMDALL_STATE`), health timeout 60 s per service, drain 10 s, keep 3 releases.
- Every failure before the Caddy switch leaves the previous release serving and removes what the deploy started.
- Commit messages: one sentence about the product, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Files

```text
Cargo.toml
src/main.rs        CLI parsing and wiring
src/config.rs      heimdall.toml parsing, validation, per-env resolution, naming
src/http.rs        HTTP/1.0 over any Read + Write stream
src/docker.rs      Docker trait, RunSpec, ContainerInfo, CliDocker
src/caddy.rs       Caddy trait, SocketCaddy
src/routes.rs      pure edits of Caddy's servers JSON
src/probe.rs       Probe trait, TcpProbe
src/lock.rs        file locks in the state dir
src/deploy.rs      deploy, rollback, status, plus fakes in its tests
deploy/caddy/compose.yml
deploy/caddy/caddy.json
tests/fixture/Dockerfile
tests/fixture/heimdall.toml
tests/integration.sh
.github/workflows/ci.yml
.github/workflows/release.yml
README.md
```

---

### Task 1: Toolchain, crate and config parsing

**Files:**
- Create: `Cargo.toml`, `src/main.rs`, `src/config.rs`, `.gitignore`

**Interfaces:**
- Produces:
  - `config::load(path: &Path, env: &str, home: &Path) -> anyhow::Result<Deployment>`
  - `config::parse(text: &str, env: &str, home: &Path) -> anyhow::Result<Deployment>`
  - `pub struct Deployment { pub app: String, pub env: String, pub services: Vec<Service>, pub migrate: Option<Migrate> }` with `fn key(&self) -> String` (`"<app>-<env>"`), `fn service(&self, name: &str) -> anyhow::Result<&Service>`, `fn container_name(&self, service: &str, release: &str) -> String`, `fn route_id(&self, service: &str) -> String`
  - `pub struct Service { pub name: String, pub image: String, pub port: u16, pub health: String, pub health_timeout_secs: u64, pub env_file: Option<PathBuf>, pub release_env: Option<String>, pub memory: Option<String>, pub pids: Option<u32>, pub read_only: bool, pub tmpfs: Vec<String>, pub volumes: Vec<String>, pub hosts: Vec<String>, pub internal_port: Option<u16>, pub after: Vec<String> }`
  - `pub struct Migrate { pub service: String, pub command: Vec<String> }`
  - `Deployment.services` is already in `after` order.

- [ ] **Step 1: Install Rust if missing**

Run: `command -v cargo || brew install rustup && rustup-init -y --profile minimal && . "$HOME/.cargo/env"`
Then: `rustup component add clippy rustfmt && cargo --version`
Expected: cargo 1.89 or newer.

- [ ] **Step 2: Create the crate**

`Cargo.toml`:

```toml
[package]
name = "heimdall"
version = "0.1.0"
edition = "2024"
rust-version = "1.89"
description = "A lightweight container orchestrator for a single machine: zero-downtime deploys, instant rollbacks and self-healing for Docker apps"
license = "MIT"
repository = "https://github.com/onelastcommit/heimdall"

[dependencies]
anyhow = "1.0.105"
clap = { version = "4.6.10", features = ["derive", "env"] }
serde = { version = "1.0.229", features = ["derive"] }
serde_json = "1.0"
toml = "1.2.3"

[profile.release]
strip = true
lto = true
```

`.gitignore`:

```text
/target
```

`src/main.rs`:

```rust
mod config;

fn main() {}
```

- [ ] **Step 3: Write the failing tests**

`src/config.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const APP: &str = r#"
app = "shop"

[env.production]
env_file = "~/.config/shop/production.env"

[env.production.services.web]
hosts = ["shop.example"]
volumes = ["shop_data:/data"]

[env.staging]
env_file = "~/.config/shop/staging.env"

[env.staging.services.web]
hosts = ["staging.shop.example"]

[env.staging.services.api]
env_file = "/etc/shop/api.env"

[[service]]
name = "web"
image = "shop-web"
port = 3000
health = "/"
after = ["api"]
release_env = "SENTRY_RELEASE"
read_only = true
tmpfs = ["/tmp"]

[[service]]
name = "api"
image = "shop-api"
port = 3001
health = "/health/live"
internal_port = 9101
health_timeout_secs = 90
memory = "512m"
pids = 256

[migrate]
service = "api"
command = ["node", "dist/migrate"]
"#;

    fn home() -> &'static Path {
        Path::new("/home/me")
    }

    #[test]
    fn resolves_an_environment_in_dependency_order() {
        let d = parse(APP, "production", home()).unwrap();
        assert_eq!(d.key(), "shop-production");
        let names: Vec<_> = d.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["api", "web"]);
        let web = d.service("web").unwrap();
        assert_eq!(web.hosts, ["shop.example"]);
        assert_eq!(web.volumes, ["shop_data:/data"]);
        assert_eq!(web.env_file.as_deref(), Some(Path::new("/home/me/.config/shop/production.env")));
        assert_eq!(web.health_timeout_secs, 60);
        assert!(web.read_only);
        let api = d.service("api").unwrap();
        assert_eq!(api.internal_port, Some(9101));
        assert_eq!(api.health_timeout_secs, 90);
        assert_eq!(d.migrate.as_ref().unwrap().command, ["node", "dist/migrate"]);
    }

    #[test]
    fn per_service_overrides_win_over_the_environment() {
        let d = parse(APP, "staging", home()).unwrap();
        assert_eq!(d.service("api").unwrap().env_file.as_deref(), Some(Path::new("/etc/shop/api.env")));
        assert_eq!(d.service("web").unwrap().hosts, ["staging.shop.example"]);
        assert!(d.service("web").unwrap().volumes.is_empty());
    }

    #[test]
    fn names_containers_and_routes() {
        let d = parse(APP, "production", home()).unwrap();
        assert_eq!(d.container_name("web", "0123456789abcdef"), "shop-production-web-01234567");
        assert_eq!(d.container_name("web", "abc"), "shop-production-web-abc");
        assert_eq!(d.route_id("web"), "shop-production-web");
    }

    #[test]
    fn rejects_an_unknown_environment() {
        let err = parse(APP, "qa", home()).unwrap_err().to_string();
        assert!(err.contains("no environment \"qa\""), "{err}");
    }

    #[test]
    fn rejects_a_service_that_is_neither_public_nor_internal_nor_depended_on() {
        let text = APP.replace("internal_port = 9101\n", "");
        let text = text.replace("after = [\"api\"]\n", "");
        let err = parse(&text, "production", home()).unwrap_err().to_string();
        assert!(err.contains("api"), "{err}");
    }

    #[test]
    fn rejects_a_cycle_in_after() {
        let text = APP.replace("internal_port = 9101\n", "internal_port = 9101\nafter = [\"web\"]\n");
        let err = parse(&text, "production", home()).unwrap_err().to_string();
        assert!(err.contains("cycle"), "{err}");
    }

    #[test]
    fn rejects_an_unknown_key() {
        let text = APP.replace("port = 3000", "port = 3000\nprot = 1");
        assert!(parse(&text, "production", home()).is_err());
    }

    #[test]
    fn rejects_migrate_for_an_unknown_service() {
        let text = APP.replace("service = \"api\"\ncommand", "service = \"db\"\ncommand");
        assert!(parse(&text, "production", home()).is_err());
    }
}
```

Add `#[cfg(test)]` module above to the end of `src/config.rs` after the implementation stub `pub fn parse(_: &str, _: &str, _: &std::path::Path) -> anyhow::Result<()> { todo!() }` so it compiles to a failure.

- [ ] **Step 4: Run the tests to see them fail**

Run: `cargo test config`
Expected: compile errors for the missing `Deployment` methods, or panics at `todo!()`.

- [ ] **Step 5: Implement `src/config.rs`**

Replace the stub with:

```rust
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    app: String,
    env: BTreeMap<String, EnvFile>,
    service: Vec<ServiceFile>,
    migrate: Option<Migrate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvFile {
    env_file: Option<String>,
    #[serde(default)]
    services: BTreeMap<String, Override>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Override {
    hosts: Option<Vec<String>>,
    volumes: Option<Vec<String>>,
    env_file: Option<String>,
    internal_port: Option<u16>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceFile {
    name: String,
    image: String,
    port: u16,
    health: String,
    #[serde(default = "default_timeout")]
    health_timeout_secs: u64,
    env_file: Option<String>,
    release_env: Option<String>,
    memory: Option<String>,
    pids: Option<u32>,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    tmpfs: Vec<String>,
    #[serde(default)]
    volumes: Vec<String>,
    #[serde(default)]
    hosts: Vec<String>,
    internal_port: Option<u16>,
    #[serde(default)]
    after: Vec<String>,
}

fn default_timeout() -> u64 {
    60
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Migrate {
    pub service: String,
    pub command: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Service {
    pub name: String,
    pub image: String,
    pub port: u16,
    pub health: String,
    pub health_timeout_secs: u64,
    pub env_file: Option<PathBuf>,
    pub release_env: Option<String>,
    pub memory: Option<String>,
    pub pids: Option<u32>,
    pub read_only: bool,
    pub tmpfs: Vec<String>,
    pub volumes: Vec<String>,
    pub hosts: Vec<String>,
    pub internal_port: Option<u16>,
    pub after: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Deployment {
    pub app: String,
    pub env: String,
    pub services: Vec<Service>,
    pub migrate: Option<Migrate>,
}

impl Deployment {
    pub fn key(&self) -> String {
        format!("{}-{}", self.app, self.env)
    }

    pub fn service(&self, name: &str) -> Result<&Service> {
        self.services
            .iter()
            .find(|s| s.name == name)
            .with_context(|| format!("no service \"{name}\" in {}", self.key()))
    }

    pub fn container_name(&self, service: &str, release: &str) -> String {
        let short: String = release.chars().take(8).collect();
        format!("{}-{service}-{short}", self.key())
    }

    pub fn route_id(&self, service: &str) -> String {
        format!("{}-{service}", self.key())
    }
}

pub fn load(path: &Path, env: &str, home: &Path) -> Result<Deployment> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse(&text, env, home).with_context(|| format!("in {}", path.display()))
}

pub fn parse(text: &str, env: &str, home: &Path) -> Result<Deployment> {
    let file: File = toml::from_str(text)?;
    let Some(env_file) = file.env.get(env) else {
        bail!("no environment \"{env}\"; the file has {:?}", file.env.keys().collect::<Vec<_>>());
    };
    for name in env_file.services.keys() {
        if !file.service.iter().any(|s| &s.name == name) {
            bail!("env.{env}.services.{name} names a service that does not exist");
        }
    }
    let expand = |p: &str| -> PathBuf {
        match p.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => PathBuf::from(p),
        }
    };
    let mut services = Vec::new();
    for s in file.service {
        let o = env_file.services.get(&s.name);
        let o = o.map(|o| (o.hosts.clone(), o.volumes.clone(), o.env_file.clone(), o.internal_port));
        let (hosts, volumes, env_override, port_override) = o.unwrap_or_default();
        let env_path = env_override.or(s.env_file).or_else(|| env_file.env_file.clone());
        services.push(Service {
            hosts: hosts.unwrap_or(s.hosts),
            volumes: volumes.unwrap_or(s.volumes),
            env_file: env_path.as_deref().map(expand),
            internal_port: port_override.or(s.internal_port),
            name: s.name,
            image: s.image,
            port: s.port,
            health: s.health,
            health_timeout_secs: s.health_timeout_secs,
            release_env: s.release_env,
            memory: s.memory,
            pids: s.pids,
            read_only: s.read_only,
            tmpfs: s.tmpfs,
            after: s.after,
        });
    }
    let services = order(services)?;
    for s in &services {
        let depended_on = services.iter().any(|o| o.after.contains(&s.name));
        if s.hosts.is_empty() && s.internal_port.is_none() && !depended_on {
            bail!("service \"{}\" has no hosts, no internal_port and nothing after it, so nothing can reach it", s.name);
        }
        if !s.health.starts_with('/') {
            bail!("service \"{}\": health must start with /", s.name);
        }
    }
    let d = Deployment { app: file.app, env: env.to_string(), services, migrate: file.migrate };
    if let Some(m) = &d.migrate {
        d.service(&m.service)?;
        if m.command.is_empty() {
            bail!("migrate.command is empty");
        }
    }
    Ok(d)
}

fn order(mut pending: Vec<Service>) -> Result<Vec<Service>> {
    for s in &pending {
        for a in &s.after {
            if !pending.iter().any(|o| &o.name == a) {
                bail!("service \"{}\" comes after \"{a}\", which does not exist", s.name);
            }
        }
    }
    let mut done: Vec<Service> = Vec::new();
    while !pending.is_empty() {
        let ready = pending
            .iter()
            .position(|s| s.after.iter().all(|a| done.iter().any(|d| &d.name == a)));
        match ready {
            Some(i) => done.push(pending.remove(i)),
            None => bail!("the after lists form a cycle between {:?}", pending.iter().map(|s| &s.name).collect::<Vec<_>>()),
        }
    }
    Ok(done)
}
```

Note: the test `rejects_a_service_that_is_neither_public_nor_internal_nor_depended_on` removes `internal_port` from `api`, but `web` has `after = ["api"]`, so `api` is depended on and passes. Change that test's replacement so nothing depends on `api` either:

```rust
let text = APP.replace("internal_port = 9101\n", "").replace("after = [\"api\"]\n", "");
```

- [ ] **Step 6: Run the tests**

Run: `cargo test config && cargo clippy -- -D warnings && cargo fmt --check`
Expected: 8 passed, no warnings. `dead_code` warnings from `main.rs` not using the module yet are fine until Task 7; if clippy fails on them, add `#![allow(dead_code)]` to the top of `src/main.rs` and remove it in Task 7.

- [ ] **Step 7: Commit**

```bash
git add -A
git commit -m "Read an app's heimdall.toml for one environment

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: HTTP/1.0 over a stream, and the health probe

**Files:**
- Create: `src/http.rs`, `src/probe.rs`
- Modify: `src/main.rs` (add `mod http; mod probe;`)

**Interfaces:**
- Produces:
  - `http::request<S: Read + Write>(stream: S, method: &str, host: &str, path: &str, body: Option<&str>) -> anyhow::Result<(u16, String)>`
  - `pub trait Probe { fn healthy(&self, port: u16, path: &str) -> bool; }`
  - `pub struct TcpProbe;` implementing it against `127.0.0.1:<port>` with a 5 s timeout.

- [ ] **Step 1: Write the failing tests**

`src/http.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct Duplex {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for Duplex {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for Duplex {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.output.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn sends_a_request_and_reads_status_and_body() {
        let mut d = Duplex {
            input: Cursor::new(b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}".to_vec()),
            output: Vec::new(),
        };
        let (status, body) = request(&mut d, "PATCH", "localhost", "/config/x", Some("{}")).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "{\"a\":1}");
        let sent = String::from_utf8(d.output).unwrap();
        assert!(sent.starts_with("PATCH /config/x HTTP/1.0\r\n"), "{sent}");
        assert!(sent.contains("Host: localhost\r\n"));
        assert!(sent.contains("Content-Length: 2\r\n"));
        assert!(sent.ends_with("\r\n\r\n{}"));
    }

    #[test]
    fn fails_on_a_malformed_status_line() {
        let mut d = Duplex { input: Cursor::new(b"garbage".to_vec()), output: Vec::new() };
        assert!(request(&mut d, "GET", "h", "/", None).is_err());
    }
}
```

Put a stub above it: `use std::io::{Read, Write}; pub fn request<S: Read + Write>(_: S, _: &str, _: &str, _: &str, _: Option<&str>) -> anyhow::Result<(u16, String)> { todo!() }`.

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test http`
Expected: panics at `todo!()`.

- [ ] **Step 3: Implement**

`src/http.rs` (above the tests):

```rust
use anyhow::{Context, Result};
use std::io::{Read, Write};

pub fn request<S: Read + Write>(mut stream: S, method: &str, host: &str, path: &str, body: Option<&str>) -> Result<(u16, String)> {
    let body = body.unwrap_or("");
    let head = format!(
        "{method} {path} HTTP/1.0\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .context("the response had no status line")?;
    Ok((status, body.to_string()))
}
```

`src/probe.rs`:

```rust
use crate::http;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

pub trait Probe {
    fn healthy(&self, port: u16, path: &str) -> bool;
}

pub struct TcpProbe;

impl Probe for TcpProbe {
    fn healthy(&self, port: u16, path: &str) -> bool {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let timeout = Duration::from_secs(5);
        let Ok(stream) = TcpStream::connect_timeout(&addr, timeout) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        matches!(http::request(stream, "GET", "127.0.0.1", path, None), Ok((200..=299, _)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn serve(status: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(format!("HTTP/1.0 {status}\r\n\r\nok").as_bytes());
        });
        port
    }

    #[test]
    fn a_2xx_is_healthy() {
        assert!(TcpProbe.healthy(serve("204 No Content"), "/health"));
    }

    #[test]
    fn a_5xx_is_not() {
        assert!(!TcpProbe.healthy(serve("503 Service Unavailable"), "/health"));
    }

    #[test]
    fn nothing_listening_is_not() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(!TcpProbe.healthy(port, "/health"));
    }
}
```

`src/main.rs`: add `mod http;` and `mod probe;`.

- [ ] **Step 4: Run the tests**

Run: `cargo test http probe && cargo clippy -- -D warnings`
Expected: 5 passed.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "Probe a container's health path over plain HTTP

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 3: Docker through its CLI

**Files:**
- Create: `src/docker.rs`
- Modify: `src/main.rs` (add `mod docker;`)

**Interfaces:**
- Consumes: `config::{Deployment, Service}`.
- Produces:
  - `pub struct RunSpec { pub name: String, pub image: String, pub labels: Vec<(String, String)>, pub env_file: Option<PathBuf>, pub env: Vec<(String, String)>, pub network: String, pub port: u16, pub memory: Option<String>, pub pids: Option<u32>, pub read_only: bool, pub tmpfs: Vec<String>, pub volumes: Vec<String> }`
  - `pub fn run_spec(d: &Deployment, s: &Service, release: &str, network: &str) -> RunSpec` (name is `d.container_name(&s.name, release)`, image is `"<image>:<release>"`)
  - `pub fn run_args(spec: &RunSpec) -> Vec<String>` (arguments after `docker`, detached, restart policy, hardening)
  - `pub fn once_args(spec: &RunSpec, command: &[String]) -> Vec<String>` (`run --rm`, no restart, no port, name suffixed `-migrate`)
  - `pub struct ContainerInfo { pub name: String, pub service: String, pub release: String, pub running: bool, pub created: String }`
  - `pub trait Docker { fn image_exists(&self, image: &str) -> Result<bool>; fn run(&self, spec: &RunSpec) -> Result<()>; fn run_once(&self, spec: &RunSpec, command: &[String]) -> Result<i32>; fn host_port(&self, container: &str, port: u16) -> Result<u16>; fn start(&self, container: &str) -> Result<()>; fn stop(&self, container: &str) -> Result<()>; fn remove(&self, container: &str) -> Result<()>; fn remove_image(&self, image: &str) -> Result<()>; fn list(&self, key: &str) -> Result<Vec<ContainerInfo>>; }`
  - `pub struct CliDocker;`
  - `pub fn parse_list(output: &str) -> Result<Vec<ContainerInfo>>` and `pub fn parse_port(output: &str) -> Result<u16>`

- [ ] **Step 1: Write the failing tests**

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;
    use std::path::Path;

    const APP: &str = r#"
app = "shop"
[env.staging]
env_file = "/etc/shop.env"
[env.staging.services.web]
hosts = ["s.example"]
volumes = ["shop_data:/data"]
[[service]]
name = "web"
image = "shop-web"
port = 3000
health = "/"
release_env = "SENTRY_RELEASE"
memory = "1g"
pids = 256
read_only = true
tmpfs = ["/tmp"]
"#;

    fn spec() -> RunSpec {
        let d = parse(APP, "staging", Path::new("/h")).unwrap();
        run_spec(&d, d.service("web").unwrap(), "0123456789", "imac-tunnel")
    }

    #[test]
    fn builds_a_hardened_detached_run() {
        let args = run_args(&spec()).join(" ");
        for part in [
            "run --detach --name shop-staging-web-01234567",
            "--restart unless-stopped",
            "--cap-drop ALL",
            "--security-opt no-new-privileges:true",
            "--network imac-tunnel",
            "-p 127.0.0.1::3000",
            "--env-file /etc/shop.env",
            "-e SENTRY_RELEASE=0123456789",
            "--label heimdall.key=shop-staging",
            "--label heimdall.service=web",
            "--label heimdall.release=0123456789",
            "--memory 1g",
            "--pids-limit 256",
            "--read-only",
            "--tmpfs /tmp",
            "-v shop_data:/data",
        ] {
            assert!(args.contains(part), "missing {part:?} in {args}");
        }
        assert!(args.ends_with("shop-web:0123456789"), "{args}");
    }

    #[test]
    fn builds_a_one_off_run_for_migrations() {
        let args = once_args(&spec(), &["node".into(), "migrate.js".into()]).join(" ");
        assert!(args.starts_with("run --rm --name shop-staging-web-01234567-migrate"), "{args}");
        assert!(!args.contains("--restart"));
        assert!(!args.contains("-p "));
        assert!(args.ends_with("shop-web:0123456789 node migrate.js"), "{args}");
    }

    #[test]
    fn parses_docker_ps_json_lines() {
        let out = r#"{"Names":"shop-staging-web-01234567","State":"running","CreatedAt":"2026-12-02 10:00:00 +0000 UTC","Labels":"heimdall.app=shop,heimdall.service=web,heimdall.release=0123456789"}
{"Names":"shop-staging-web-aaaaaaaa","State":"exited","CreatedAt":"2026-12-01 10:00:00 +0000 UTC","Labels":"heimdall.service=web,heimdall.release=aaaaaaaa11"}
"#;
        let list = parse_list(out).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].service, "web");
        assert_eq!(list[0].release, "0123456789");
        assert!(list[0].running);
        assert!(!list[1].running);
        assert_eq!(list[1].created, "2026-12-01 10:00:00 +0000 UTC");
    }

    #[test]
    fn parses_docker_port() {
        assert_eq!(parse_port("127.0.0.1:49153\n").unwrap(), 49153);
        assert!(parse_port("").is_err());
    }
}
```

Stub everything above it with `todo!()` bodies so it compiles.

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test docker`
Expected: panics at `todo!()`.

- [ ] **Step 3: Implement**

```rust
use crate::config::{Deployment, Service};
use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub struct RunSpec {
    pub name: String,
    pub image: String,
    pub labels: Vec<(String, String)>,
    pub env_file: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub network: String,
    pub port: u16,
    pub memory: Option<String>,
    pub pids: Option<u32>,
    pub read_only: bool,
    pub tmpfs: Vec<String>,
    pub volumes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContainerInfo {
    pub name: String,
    pub service: String,
    pub release: String,
    pub running: bool,
    pub created: String,
}

pub trait Docker {
    fn image_exists(&self, image: &str) -> Result<bool>;
    fn run(&self, spec: &RunSpec) -> Result<()>;
    fn run_once(&self, spec: &RunSpec, command: &[String]) -> Result<i32>;
    fn host_port(&self, container: &str, port: u16) -> Result<u16>;
    fn start(&self, container: &str) -> Result<()>;
    fn stop(&self, container: &str) -> Result<()>;
    fn remove(&self, container: &str) -> Result<()>;
    fn remove_image(&self, image: &str) -> Result<()>;
    fn list(&self, key: &str) -> Result<Vec<ContainerInfo>>;
}

pub fn run_spec(d: &Deployment, s: &Service, release: &str, network: &str) -> RunSpec {
    let labels = [
        ("heimdall.app", d.app.clone()),
        ("heimdall.env", d.env.clone()),
        ("heimdall.key", d.key()),
        ("heimdall.service", s.name.clone()),
        ("heimdall.release", release.to_string()),
    ];
    RunSpec {
        name: d.container_name(&s.name, release),
        image: format!("{}:{release}", s.image),
        labels: labels.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        env_file: s.env_file.clone(),
        env: s.release_env.iter().map(|k| (k.clone(), release.to_string())).collect(),
        network: network.to_string(),
        port: s.port,
        memory: s.memory.clone(),
        pids: s.pids,
        read_only: s.read_only,
        tmpfs: s.tmpfs.clone(),
        volumes: s.volumes.clone(),
    }
}

fn shared_args(spec: &RunSpec, args: &mut Vec<String>) {
    let mut push = |a: &str, b: String| {
        args.push(a.to_string());
        args.push(b);
    };
    push("--cap-drop", "ALL".into());
    push("--security-opt", "no-new-privileges:true".into());
    push("--network", spec.network.clone());
    if let Some(f) = &spec.env_file {
        push("--env-file", f.display().to_string());
    }
    for (k, v) in &spec.env {
        push("-e", format!("{k}={v}"));
    }
    for (k, v) in &spec.labels {
        push("--label", format!("{k}={v}"));
    }
    if let Some(m) = &spec.memory {
        push("--memory", m.clone());
    }
    if let Some(p) = spec.pids {
        push("--pids-limit", p.to_string());
    }
    for t in &spec.tmpfs {
        push("--tmpfs", t.clone());
    }
    for v in &spec.volumes {
        push("-v", v.clone());
    }
    if spec.read_only {
        args.push("--read-only".into());
    }
}

pub fn run_args(spec: &RunSpec) -> Vec<String> {
    let mut args: Vec<String> = ["run", "--detach", "--name", &spec.name, "--restart", "unless-stopped", "-p"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    args.push(format!("127.0.0.1::{}", spec.port));
    shared_args(spec, &mut args);
    args.push(spec.image.clone());
    args
}

pub fn once_args(spec: &RunSpec, command: &[String]) -> Vec<String> {
    let mut args: Vec<String> = vec!["run".into(), "--rm".into(), "--name".into(), format!("{}-migrate", spec.name)];
    let mut once = spec.clone();
    once.labels.retain(|(k, _)| k != "heimdall.key");
    shared_args(&once, &mut args);
    args.push(spec.image.clone());
    args.extend(command.iter().cloned());
    args
}

pub fn parse_list(output: &str) -> Result<Vec<ContainerInfo>> {
    let mut out = Vec::new();
    for line in output.lines().filter(|l| !l.trim().is_empty()) {
        let v: serde_json::Value = serde_json::from_str(line).context("docker ps printed something that is not JSON")?;
        let field = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let labels = field("Labels");
        let label = |k: &str| {
            labels
                .split(',')
                .filter_map(|kv| kv.split_once('='))
                .find(|(lk, _)| *lk == k)
                .map(|(_, v)| v.to_string())
                .unwrap_or_default()
        };
        out.push(ContainerInfo {
            name: field("Names"),
            service: label("heimdall.service"),
            release: label("heimdall.release"),
            running: field("State") == "running",
            created: field("CreatedAt"),
        });
    }
    Ok(out)
}

pub fn parse_port(output: &str) -> Result<u16> {
    output
        .lines()
        .next()
        .and_then(|l| l.trim().rsplit(':').next())
        .and_then(|p| p.parse().ok())
        .context("docker port printed no port")
}

pub struct CliDocker;

fn docker(args: &[String]) -> Result<std::process::Output> {
    Command::new("docker").args(args).output().context("could not run docker")
}

fn checked(args: Vec<String>) -> Result<String> {
    let out = docker(&args)?;
    if !out.status.success() {
        bail!("docker {} failed: {}", args.first().map(String::as_str).unwrap_or(""), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn strings(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

impl Docker for CliDocker {
    fn image_exists(&self, image: &str) -> Result<bool> {
        Ok(docker(&strings(&["image", "inspect", image]))?.status.success())
    }

    fn run(&self, spec: &RunSpec) -> Result<()> {
        checked(run_args(spec)).map(|_| ())
    }

    fn run_once(&self, spec: &RunSpec, command: &[String]) -> Result<i32> {
        let status = Command::new("docker").args(once_args(spec, command)).status().context("could not run docker")?;
        Ok(status.code().unwrap_or(-1))
    }

    fn host_port(&self, container: &str, port: u16) -> Result<u16> {
        parse_port(&checked(strings(&["port", container, &format!("{port}/tcp")]))?)
    }

    fn start(&self, container: &str) -> Result<()> {
        checked(strings(&["start", container])).map(|_| ())
    }

    fn stop(&self, container: &str) -> Result<()> {
        checked(strings(&["stop", container])).map(|_| ())
    }

    fn remove(&self, container: &str) -> Result<()> {
        checked(strings(&["rm", "--force", container])).map(|_| ())
    }

    fn remove_image(&self, image: &str) -> Result<()> {
        checked(strings(&["image", "rm", image])).map(|_| ())
    }

    fn list(&self, key: &str) -> Result<Vec<ContainerInfo>> {
        let filter = format!("label=heimdall.key={key}");
        parse_list(&checked(strings(&["ps", "--all", "--no-trunc", "--filter", &filter, "--format", "{{json .}}"]))?)
    }
}
```

`run_once` inherits stdout and stderr on purpose, so the migration's output lands in the workflow log. It drops the `heimdall.key` label so `list` never sees the throwaway container.

`src/main.rs`: add `mod docker;`.

- [ ] **Step 4: Run the tests**

Run: `cargo test docker && cargo clippy -- -D warnings`
Expected: 4 passed.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "Start, stop and list app containers through the docker CLI

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: Caddy routes as pure functions, and the socket client

**Files:**
- Create: `src/routes.rs`, `src/caddy.rs`
- Modify: `src/main.rs` (add `mod routes; mod caddy;`)

**Interfaces:**
- Consumes: `config::Deployment`, `http::request`.
- Produces:
  - `routes::point(servers: &mut serde_json::Value, d: &Deployment, upstreams: &[(String, String)]) -> anyhow::Result<()>` where each pair is `(service name, dial "container:port")`. Public services (non-empty `hosts`) get a route with `@id` = `d.route_id(service)` in `servers.public.routes`, replaced in place if present, appended if not. Internal services get a server named `d.route_id(service)` listening on `:<internal_port>` with one route. It fails if another server already listens on that port.
  - `routes::live(servers: &serde_json::Value, d: &Deployment, service: &str) -> Option<String>`: the container name the route currently dials, without the port.
  - `pub trait Caddy { fn servers(&self) -> Result<serde_json::Value>; fn set_servers(&self, servers: &serde_json::Value) -> Result<()>; }`
  - `pub struct SocketCaddy { pub socket: PathBuf }` speaking to `GET /config/apps/http/servers` and `PATCH /config/apps/http/servers`.

- [ ] **Step 1: Write the failing tests**

`src/routes.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;
    use serde_json::json;
    use std::path::Path;

    const APP: &str = r#"
app = "shop"
[env.production]
[env.production.services.web]
hosts = ["shop.example", "www.shop.example"]
[[service]]
name = "web"
image = "shop-web"
port = 3000
health = "/"
after = ["api"]
[[service]]
name = "api"
image = "shop-api"
port = 3001
health = "/"
internal_port = 9101
"#;

    fn empty() -> serde_json::Value {
        json!({ "public": { "listen": [":8080"], "automatic_https": { "disable": true }, "routes": [] } })
    }

    fn ups(tag: &str) -> Vec<(String, String)> {
        vec![
            ("api".into(), format!("shop-production-api-{tag}:3001")),
            ("web".into(), format!("shop-production-web-{tag}:3000")),
        ]
    }

    #[test]
    fn adds_public_and_internal_routes() {
        let d = parse(APP, "production", Path::new("/")).unwrap();
        let mut s = empty();
        point(&mut s, &d, &ups("aaaaaaaa")).unwrap();
        let route = &s["public"]["routes"][0];
        assert_eq!(route["@id"], "shop-production-web");
        assert_eq!(route["match"][0]["host"], json!(["shop.example", "www.shop.example"]));
        assert_eq!(route["handle"][0]["upstreams"][0]["dial"], "shop-production-web-aaaaaaaa:3000");
        assert_eq!(s["shop-production-api"]["listen"], json!([":9101"]));
        assert_eq!(live(&s, &d, "web").as_deref(), Some("shop-production-web-aaaaaaaa"));
        assert_eq!(live(&s, &d, "api").as_deref(), Some("shop-production-api-aaaaaaaa"));
    }

    #[test]
    fn replaces_routes_in_place_and_leaves_other_apps_alone() {
        let d = parse(APP, "production", Path::new("/")).unwrap();
        let mut s = empty();
        s["public"]["routes"] = json!([{ "@id": "other-production-web", "handle": [] }]);
        point(&mut s, &d, &ups("aaaaaaaa")).unwrap();
        point(&mut s, &d, &ups("bbbbbbbb")).unwrap();
        let routes = s["public"]["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0]["@id"], "other-production-web");
        assert_eq!(live(&s, &d, "web").as_deref(), Some("shop-production-web-bbbbbbbb"));
    }

    #[test]
    fn refuses_an_internal_port_another_server_holds() {
        let d = parse(APP, "production", Path::new("/")).unwrap();
        let mut s = empty();
        s["other-production-api"] = json!({ "listen": [":9101"], "routes": [] });
        let err = point(&mut s, &d, &ups("aaaaaaaa")).unwrap_err().to_string();
        assert!(err.contains("9101"), "{err}");
    }

    #[test]
    fn knows_nothing_is_live_before_the_first_deploy() {
        let d = parse(APP, "production", Path::new("/")).unwrap();
        assert_eq!(live(&empty(), &d, "web"), None);
    }
}
```

Stub `point` and `live` with `todo!()`.

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test routes`
Expected: panics at `todo!()`.

- [ ] **Step 3: Implement `src/routes.rs`**

```rust
use crate::config::Deployment;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

fn route(id: &str, hosts: Option<&[String]>, dial: &str) -> Value {
    let mut r = json!({
        "@id": id,
        "handle": [{ "handler": "reverse_proxy", "upstreams": [{ "dial": dial }] }],
        "terminal": true
    });
    if let Some(h) = hosts {
        r["match"] = json!([{ "host": h }]);
    }
    r
}

pub fn point(servers: &mut Value, d: &Deployment, upstreams: &[(String, String)]) -> Result<()> {
    for (service, dial) in upstreams {
        let s = d.service(service)?;
        let id = d.route_id(service);
        if !s.hosts.is_empty() {
            let routes = servers
                .pointer_mut("/public/routes")
                .and_then(Value::as_array_mut)
                .context("Caddy has no public server; is deploy/caddy/caddy.json loaded?")?;
            let new = route(&id, Some(&s.hosts), dial);
            match routes.iter_mut().find(|r| r["@id"] == id) {
                Some(existing) => *existing = new,
                None => routes.push(new),
            }
        }
        if let Some(port) = s.internal_port {
            let listen = format!(":{port}");
            let taken = servers
                .as_object()
                .context("Caddy's servers are not an object")?
                .iter()
                .any(|(name, srv)| name != &id && srv["listen"].as_array().is_some_and(|l| l.iter().any(|x| x == &listen)));
            if taken {
                bail!("internal_port {port} for {id} is already used by another server in Caddy");
            }
            servers[id.as_str()] = json!({
                "listen": [listen],
                "automatic_https": { "disable": true },
                "routes": [route(&id, None, dial)]
            });
        }
    }
    Ok(())
}

fn container_of(r: &Value) -> Option<String> {
    let dial = r.pointer("/handle/0/upstreams/0/dial")?.as_str()?;
    Some(dial.rsplit_once(':').map(|(h, _)| h).unwrap_or(dial).to_string())
}

pub fn live(servers: &Value, d: &Deployment, service: &str) -> Option<String> {
    let id = d.route_id(service);
    if let Some(r) = servers.pointer("/public/routes")?.as_array()?.iter().find(|r| r["@id"] == id) {
        return container_of(r);
    }
    container_of(servers.get(&id)?.pointer("/routes/0")?)
}
```

Note `live` returns `None` from the first `?` when there is no public server at all; that is fine because `point` reports the missing server.

- [ ] **Step 4: Implement `src/caddy.rs`**

```rust
use crate::http;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

pub trait Caddy {
    fn servers(&self) -> Result<Value>;
    fn set_servers(&self, servers: &Value) -> Result<()>;
}

pub struct SocketCaddy {
    pub socket: PathBuf,
}

impl SocketCaddy {
    fn call(&self, method: &str, body: Option<&str>) -> Result<String> {
        let stream = UnixStream::connect(&self.socket)
            .with_context(|| format!("could not reach Caddy's admin socket at {}", self.socket.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(15)))?;
        let (status, text) = http::request(stream, method, "localhost", "/config/apps/http/servers", body)?;
        if !(200..300).contains(&status) {
            bail!("Caddy answered {status} to {method}: {}", text.trim());
        }
        Ok(text)
    }
}

impl Caddy for SocketCaddy {
    fn servers(&self) -> Result<Value> {
        let text = self.call("GET", None)?;
        serde_json::from_str(&text).context("Caddy's servers config is not JSON")
    }

    fn set_servers(&self, servers: &Value) -> Result<()> {
        self.call("PATCH", Some(&servers.to_string())).map(|_| ())
    }
}
```

`SocketCaddy` is covered by the integration test in Task 8, not by unit tests.

`src/main.rs`: add `mod routes;` and `mod caddy;`.

- [ ] **Step 5: Run the tests**

Run: `cargo test routes && cargo clippy -- -D warnings`
Expected: 4 passed.

- [ ] **Step 6: Commit**

```bash
git add -A
git commit -m "Point Caddy routes at a release's containers

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 5: Locks

**Files:**
- Create: `src/lock.rs`
- Modify: `src/main.rs` (add `mod lock;`)

**Interfaces:**
- Produces: `lock::hold(state_dir: &Path, name: &str) -> anyhow::Result<std::fs::File>`. It creates `<state_dir>/locks/<name>.lock` and blocks until it holds an exclusive lock. The lock is released when the returned `File` is dropped.

- [ ] **Step 1: Write the failing test**

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn a_second_holder_waits_for_the_first() {
        let dir = std::env::temp_dir().join(format!("heimdall-lock-{}", std::process::id()));
        let first = hold(&dir, "shop-staging").unwrap();
        let (tx, rx) = mpsc::channel();
        let d2 = dir.clone();
        thread::spawn(move || {
            let _second = hold(&d2, "shop-staging").unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        drop(first);
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }
}
```

Stub: `pub fn hold(_: &std::path::Path, _: &str) -> anyhow::Result<std::fs::File> { todo!() }`.

- [ ] **Step 2: Run it to see it fail**

Run: `cargo test lock`
Expected: panics at `todo!()`.

- [ ] **Step 3: Implement**

```rust
use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::path::Path;

pub fn hold(state_dir: &Path, name: &str) -> Result<File> {
    let dir = state_dir.join("locks");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("{name}.lock"));
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    file.lock().with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}
```

- [ ] **Step 4: Run the test**

Run: `cargo test lock && cargo clippy -- -D warnings`
Expected: 1 passed.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "Let one deploy of an app run at a time

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: Deploy, rollback and status

**Files:**
- Create: `src/deploy.rs`
- Modify: `src/main.rs` (add `mod deploy;`)

**Interfaces:**
- Consumes: everything above.
- Produces:
  - `pub struct Tools<'a> { pub docker: &'a dyn Docker, pub caddy: &'a dyn Caddy, pub probe: &'a dyn Probe, pub sleep: &'a dyn Fn(Duration), pub state_dir: PathBuf, pub network: String, pub drain: Duration, pub keep: usize }`
  - `pub fn deploy(t: &Tools, d: &Deployment, release: &str) -> Result<()>`
  - `pub fn rollback(t: &Tools, d: &Deployment, to: Option<&str>) -> Result<String>` (returns the release it went live with)
  - `pub fn status(t: &Tools, d: &Deployment) -> Result<String>` (a printable report)

Sequence for `deploy`, from the spec:
1. Every `<image>:<release>` exists, else fail before touching anything.
2. Hold the `<app>-<env>` lock.
3. Run `[migrate]` once; non-zero exit fails.
4. For each service in order: `run`, then poll `host_port` plus `probe.healthy` once per second (via `t.sleep`) for `health_timeout_secs` attempts. On failure, `remove` every container this deploy started and fail.
5. Hold the `caddy` lock, read servers, note the live container per service, `routes::point` at the new ones, `set_servers`. If that fails, remove the new containers and fail.
6. `sleep(drain)`, `stop` each previous live container that differs from the new one, then prune: keep the newest `keep` releases by `created`, remove other containers and their images. Errors in step 6 are printed, not returned.

`rollback` is the same from step 4, using `start` instead of `run` (the containers exist, stopped), and on failure `stop` instead of `remove`. `to` defaults to the newest kept release that is not live.

- [ ] **Step 1: Write the failing tests, with fakes**

Append to `src/deploy.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;
    use crate::docker::{ContainerInfo, RunSpec};
    use serde_json::{Value, json};
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    #[derive(Default)]
    struct FakeDocker {
        images: RefCell<BTreeSet<String>>,
        containers: RefCell<BTreeMap<String, (ContainerInfo, u16)>>,
        log: RefCell<Vec<String>>,
        migrate_exit: i32,
        clock: RefCell<u32>,
    }

    impl FakeDocker {
        fn with_images(images: &[&str]) -> Self {
            let d = FakeDocker::default();
            d.images.borrow_mut().extend(images.iter().map(|s| s.to_string()));
            d
        }
        fn running(&self) -> Vec<String> {
            self.containers.borrow().values().filter(|(c, _)| c.running).map(|(c, _)| c.name.clone()).collect()
        }
        fn names(&self) -> Vec<String> {
            self.containers.borrow().keys().cloned().collect()
        }
    }

    impl Docker for FakeDocker {
        fn image_exists(&self, image: &str) -> Result<bool> {
            Ok(self.images.borrow().contains(image))
        }
        fn run(&self, spec: &RunSpec) -> Result<()> {
            self.log.borrow_mut().push(format!("run {}", spec.name));
            let label = |k: &str| spec.labels.iter().find(|(lk, _)| lk == k).unwrap().1.clone();
            let mut clock = self.clock.borrow_mut();
            *clock += 1;
            let port = 40000 + *clock as u16;
            let info = ContainerInfo {
                name: spec.name.clone(),
                service: label("heimdall.service"),
                release: label("heimdall.release"),
                running: true,
                created: format!("2026-12-02 10:{:02}:00", *clock),
            };
            self.containers.borrow_mut().insert(spec.name.clone(), (info, port));
            Ok(())
        }
        fn run_once(&self, spec: &RunSpec, _: &[String]) -> Result<i32> {
            self.log.borrow_mut().push(format!("migrate {}", spec.image));
            Ok(self.migrate_exit)
        }
        fn host_port(&self, container: &str, _: u16) -> Result<u16> {
            self.containers.borrow().get(container).map(|(_, p)| *p).context("no such container")
        }
        fn start(&self, container: &str) -> Result<()> {
            self.log.borrow_mut().push(format!("start {container}"));
            self.containers.borrow_mut().get_mut(container).context("no such container")?.0.running = true;
            Ok(())
        }
        fn stop(&self, container: &str) -> Result<()> {
            self.log.borrow_mut().push(format!("stop {container}"));
            if let Some(c) = self.containers.borrow_mut().get_mut(container) {
                c.0.running = false;
            }
            Ok(())
        }
        fn remove(&self, container: &str) -> Result<()> {
            self.log.borrow_mut().push(format!("remove {container}"));
            self.containers.borrow_mut().remove(container);
            Ok(())
        }
        fn remove_image(&self, image: &str) -> Result<()> {
            self.log.borrow_mut().push(format!("rmi {image}"));
            self.images.borrow_mut().remove(image);
            Ok(())
        }
        fn list(&self, _: &str) -> Result<Vec<ContainerInfo>> {
            Ok(self.containers.borrow().values().map(|(c, _)| c.clone()).collect())
        }
    }

    struct FakeCaddy {
        servers: RefCell<Value>,
        fail: bool,
    }

    impl FakeCaddy {
        fn new() -> Self {
            FakeCaddy { servers: RefCell::new(json!({ "public": { "listen": [":8080"], "routes": [] } })), fail: false }
        }
    }

    impl Caddy for FakeCaddy {
        fn servers(&self) -> Result<Value> {
            Ok(self.servers.borrow().clone())
        }
        fn set_servers(&self, s: &Value) -> Result<()> {
            if self.fail {
                anyhow::bail!("Caddy is down");
            }
            *self.servers.borrow_mut() = s.clone();
            Ok(())
        }
    }

    struct FakeProbe {
        unhealthy_release: Option<String>,
        docker: *const FakeDocker,
    }

    impl Probe for FakeProbe {
        fn healthy(&self, port: u16, _: &str) -> bool {
            let docker = unsafe { &*self.docker };
            let containers = docker.containers.borrow();
            let Some((c, _)) = containers.values().find(|(_, p)| *p == port) else { return false };
            c.running && Some(&c.release) != self.unhealthy_release.as_ref()
        }
    }

    const APP: &str = r#"
app = "shop"
[env.staging]
[env.staging.services.web]
hosts = ["s.example"]
[[service]]
name = "web"
image = "shop-web"
port = 3000
health = "/"
health_timeout_secs = 3
after = ["api"]
[[service]]
name = "api"
image = "shop-api"
port = 3001
health = "/"
health_timeout_secs = 3
"#;

    fn app() -> Deployment {
        parse(APP, "staging", Path::new("/")).unwrap()
    }

    fn images(releases: &[&str]) -> Vec<String> {
        releases.iter().flat_map(|r| [format!("shop-web:{r}"), format!("shop-api:{r}")]).collect()
    }

    fn run<T>(docker: &FakeDocker, caddy: &FakeCaddy, unhealthy: Option<&str>, f: impl FnOnce(&Tools) -> T) -> T {
        let probe = FakeProbe { unhealthy_release: unhealthy.map(String::from), docker };
        let sleep = |_: Duration| {};
        let t = Tools {
            docker,
            caddy,
            probe: &probe,
            sleep: &sleep,
            state_dir: std::env::temp_dir().join(format!("heimdall-test-{}", std::process::id())),
            network: "net".into(),
            drain: Duration::from_secs(10),
            keep: 3,
        };
        f(&t)
    }

    fn live_web(caddy: &FakeCaddy) -> Option<String> {
        routes::live(&caddy.servers.borrow(), &app(), "web")
    }

    #[test]
    fn first_deploy_starts_in_order_and_routes() {
        let rel = ["r1111111"];
        let docker = FakeDocker::with_images(&images(&rel).iter().map(String::as_str).collect::<Vec<_>>());
        let caddy = FakeCaddy::new();
        run(&docker, &caddy, None, |t| deploy(t, &app(), "r1111111")).unwrap();
        assert_eq!(docker.log.borrow()[..2], ["run shop-staging-api-r1111111", "run shop-staging-web-r1111111"]);
        assert_eq!(live_web(&caddy).as_deref(), Some("shop-staging-web-r1111111"));
    }

    #[test]
    fn second_deploy_switches_then_stops_the_old_release() {
        let docker = FakeDocker::with_images(&images(&["r1111111", "r2222222"]).iter().map(String::as_str).collect::<Vec<_>>());
        let caddy = FakeCaddy::new();
        run(&docker, &caddy, None, |t| deploy(t, &app(), "r1111111")).unwrap();
        run(&docker, &caddy, None, |t| deploy(t, &app(), "r2222222")).unwrap();
        assert_eq!(live_web(&caddy).as_deref(), Some("shop-staging-web-r2222222"));
        let mut running = docker.running();
        running.sort();
        assert_eq!(running, ["shop-staging-api-r2222222", "shop-staging-web-r2222222"]);
        assert!(docker.names().contains(&"shop-staging-web-r1111111".to_string()));
    }

    #[test]
    fn a_missing_image_fails_before_anything_starts() {
        let docker = FakeDocker::with_images(&["shop-web:r1111111"]);
        let caddy = FakeCaddy::new();
        let err = run(&docker, &caddy, None, |t| deploy(t, &app(), "r1111111")).unwrap_err();
        assert!(format!("{err:#}").contains("shop-api:r1111111"), "{err}");
        assert!(docker.log.borrow().is_empty());
    }

    #[test]
    fn a_failed_migration_changes_nothing() {
        let mut docker = FakeDocker::with_images(&images(&["r1111111"]).iter().map(String::as_str).collect::<Vec<_>>());
        docker.migrate_exit = 1;
        let caddy = FakeCaddy::new();
        let mut d = app();
        d.migrate = Some(crate::config::Migrate { service: "api".into(), command: vec!["m".into()] });
        assert!(run(&docker, &caddy, None, |t| deploy(t, &d, "r1111111")).is_err());
        assert_eq!(*docker.log.borrow(), ["migrate shop-api:r1111111"]);
    }

    #[test]
    fn an_unhealthy_release_is_removed_and_the_old_one_keeps_serving() {
        let docker = FakeDocker::with_images(&images(&["r1111111", "r2222222"]).iter().map(String::as_str).collect::<Vec<_>>());
        let caddy = FakeCaddy::new();
        run(&docker, &caddy, None, |t| deploy(t, &app(), "r1111111")).unwrap();
        let err = run(&docker, &caddy, Some("r2222222"), |t| deploy(t, &app(), "r2222222")).unwrap_err();
        assert!(format!("{err:#}").contains("healthy"), "{err}");
        assert_eq!(live_web(&caddy).as_deref(), Some("shop-staging-web-r1111111"));
        assert!(!docker.names().iter().any(|n| n.ends_with("r2222222")));
        assert_eq!(docker.running().len(), 2);
    }

    #[test]
    fn a_caddy_failure_removes_the_new_release() {
        let docker = FakeDocker::with_images(&images(&["r1111111"]).iter().map(String::as_str).collect::<Vec<_>>());
        let mut caddy = FakeCaddy::new();
        caddy.fail = true;
        assert!(run(&docker, &caddy, None, |t| deploy(t, &app(), "r1111111")).is_err());
        assert!(docker.names().is_empty());
    }

    #[test]
    fn keeps_three_releases_and_removes_older_images() {
        let rels = ["r1111111", "r2222222", "r3333333", "r4444444"];
        let docker = FakeDocker::with_images(&images(&rels).iter().map(String::as_str).collect::<Vec<_>>());
        let caddy = FakeCaddy::new();
        for r in rels {
            run(&docker, &caddy, None, |t| deploy(t, &app(), r)).unwrap();
        }
        assert!(!docker.names().iter().any(|n| n.ends_with("r1111111")));
        assert!(!docker.images.borrow().contains("shop-web:r1111111"));
        assert!(docker.names().iter().any(|n| n.ends_with("r2222222")));
    }

    #[test]
    fn rollback_starts_the_previous_release_without_migrating() {
        let docker = FakeDocker::with_images(&images(&["r1111111", "r2222222"]).iter().map(String::as_str).collect::<Vec<_>>());
        let caddy = FakeCaddy::new();
        run(&docker, &caddy, None, |t| deploy(t, &app(), "r1111111")).unwrap();
        run(&docker, &caddy, None, |t| deploy(t, &app(), "r2222222")).unwrap();
        docker.log.borrow_mut().clear();
        let to = run(&docker, &caddy, None, |t| rollback(t, &app(), None)).unwrap();
        assert_eq!(to, "r1111111");
        assert_eq!(live_web(&caddy).as_deref(), Some("shop-staging-web-r1111111"));
        assert!(docker.log.borrow().iter().all(|l| !l.starts_with("migrate") && !l.starts_with("run")));
        assert!(docker.log.borrow().contains(&"stop shop-staging-web-r2222222".to_string()));
    }

    #[test]
    fn rollback_with_nothing_kept_says_so() {
        let docker = FakeDocker::with_images(&images(&["r1111111"]).iter().map(String::as_str).collect::<Vec<_>>());
        let caddy = FakeCaddy::new();
        run(&docker, &caddy, None, |t| deploy(t, &app(), "r1111111")).unwrap();
        let err = run(&docker, &caddy, None, |t| rollback(t, &app(), None)).unwrap_err();
        assert!(format!("{err:#}").contains("no earlier release"), "{err}");
    }

    #[test]
    fn status_names_the_live_and_kept_releases() {
        let docker = FakeDocker::with_images(&images(&["r1111111", "r2222222"]).iter().map(String::as_str).collect::<Vec<_>>());
        let caddy = FakeCaddy::new();
        run(&docker, &caddy, None, |t| deploy(t, &app(), "r1111111")).unwrap();
        run(&docker, &caddy, None, |t| deploy(t, &app(), "r2222222")).unwrap();
        let report = run(&docker, &caddy, None, |t| status(t, &app())).unwrap();
        assert!(report.contains("web  live r2222222"), "{report}");
        assert!(report.contains("kept r1111111"), "{report}");
    }
}
```

Above the tests put stubs for `Tools`, `deploy`, `rollback` and `status` with `todo!()` bodies.

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test deploy::`
Expected: panics at `todo!()`.

- [ ] **Step 3: Implement**

```rust
use crate::caddy::Caddy;
use crate::config::Deployment;
use crate::docker::{Docker, run_spec};
use crate::lock;
use crate::probe::Probe;
use crate::routes;
use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::time::Duration;

pub struct Tools<'a> {
    pub docker: &'a dyn Docker,
    pub caddy: &'a dyn Caddy,
    pub probe: &'a dyn Probe,
    pub sleep: &'a dyn Fn(Duration),
    pub state_dir: PathBuf,
    pub network: String,
    pub drain: Duration,
    pub keep: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Create,
    Restart,
}

pub fn deploy(t: &Tools, d: &Deployment, release: &str) -> Result<()> {
    for s in &d.services {
        let image = format!("{}:{release}", s.image);
        if !t.docker.image_exists(&image)? {
            bail!("image {image} does not exist; build it before deploying");
        }
    }
    let _app = lock::hold(&t.state_dir, &d.key())?;
    if let Some(m) = &d.migrate {
        let s = d.service(&m.service)?;
        println!("migrating with {}:{release}", s.image);
        let code = t.docker.run_once(&run_spec(d, s, release, &t.network), &m.command)?;
        if code != 0 {
            bail!("the migration exited with {code}; nothing was changed");
        }
    }
    go_live(t, d, release, Mode::Create)?;
    Ok(())
}

pub fn rollback(t: &Tools, d: &Deployment, to: Option<&str>) -> Result<String> {
    let _app = lock::hold(&t.state_dir, &d.key())?;
    let live = live_release(t, d)?;
    let releases = releases(t, d)?;
    let target = match to {
        Some(r) => releases.iter().find(|k| k.starts_with(r)).cloned().with_context(|| format!("release {r} is not kept"))?,
        None => releases
            .iter()
            .find(|r| Some(*r) != live.as_ref())
            .cloned()
            .context("there is no earlier release to roll back to")?,
    };
    go_live(t, d, &target, Mode::Restart)?;
    Ok(target)
}

pub fn status(t: &Tools, d: &Deployment) -> Result<String> {
    let servers = t.caddy.servers()?;
    let containers = t.docker.list(&d.key())?;
    let mut out = format!("{}\n", d.key());
    for s in &d.services {
        let live = routes::live(&servers, d, &s.name);
        let live_release = containers.iter().find(|c| Some(&c.name) == live.as_ref()).map(|c| c.release.clone());
        out.push_str(&format!("  {}  live {}\n", s.name, live_release.as_deref().unwrap_or("none")));
    }
    for r in releases(t, d)? {
        out.push_str(&format!("  kept {r}\n"));
    }
    Ok(out)
}

fn releases(t: &Tools, d: &Deployment) -> Result<Vec<String>> {
    let mut list = t.docker.list(&d.key())?;
    list.sort_by(|a, b| b.created.cmp(&a.created));
    let mut seen: Vec<String> = Vec::new();
    for c in list {
        if !seen.contains(&c.release) {
            seen.push(c.release);
        }
    }
    Ok(seen)
}

fn live_release(t: &Tools, d: &Deployment) -> Result<Option<String>> {
    let servers = t.caddy.servers()?;
    let first = &d.services[0].name;
    let Some(name) = routes::live(&servers, d, first) else { return Ok(None) };
    Ok(t.docker.list(&d.key())?.into_iter().find(|c| c.name == name).map(|c| c.release))
}

fn undo(t: &Tools, started: &[String], mode: Mode) {
    for name in started {
        let r = match mode {
            Mode::Create => t.docker.remove(name),
            Mode::Restart => t.docker.stop(name),
        };
        if let Err(e) = r {
            eprintln!("could not clean up {name}: {e:#}");
        }
    }
}

fn wait_healthy(t: &Tools, container: &str, port: u16, path: &str, attempts: u64) -> Result<()> {
    for _ in 0..attempts {
        if let Ok(host) = t.docker.host_port(container, port) {
            if t.probe.healthy(host, path) {
                return Ok(());
            }
        }
        (t.sleep)(Duration::from_secs(1));
    }
    bail!("{container} did not become healthy on {path} within {attempts} s")
}

fn go_live(t: &Tools, d: &Deployment, release: &str, mode: Mode) -> Result<()> {
    let mut started = Vec::new();
    let mut upstreams = Vec::new();
    for s in &d.services {
        let spec = run_spec(d, s, release, &t.network);
        println!("starting {}", spec.name);
        let up = match mode {
            Mode::Create => t.docker.run(&spec),
            Mode::Restart => t.docker.start(&spec.name),
        };
        if let Err(e) = up {
            undo(t, &started, mode);
            return Err(e);
        }
        started.push(spec.name.clone());
        if let Err(e) = wait_healthy(t, &spec.name, s.port, &s.health, s.health_timeout_secs) {
            undo(t, &started, mode);
            return Err(e.context("the previous release is still serving"));
        }
        upstreams.push((s.name.clone(), format!("{}:{}", spec.name, s.port)));
    }

    let previous = {
        let _caddy = lock::hold(&t.state_dir, "caddy")?;
        let switched = (|| -> Result<Vec<Option<String>>> {
            let mut servers = t.caddy.servers()?;
            let previous = d.services.iter().map(|s| routes::live(&servers, d, &s.name)).collect();
            routes::point(&mut servers, d, &upstreams)?;
            t.caddy.set_servers(&servers)?;
            Ok(previous)
        })();
        match switched {
            Ok(p) => p,
            Err(e) => {
                undo(t, &started, mode);
                return Err(e.context("could not switch Caddy; the previous release is still serving"));
            }
        }
    };
    println!("{} is live on {release}", d.key());

    (t.sleep)(t.drain);
    for old in previous.into_iter().flatten() {
        if !started.contains(&old) {
            if let Err(e) = t.docker.stop(&old) {
                eprintln!("could not stop {old}: {e:#}");
            }
        }
    }
    if let Err(e) = prune(t, d) {
        eprintln!("could not prune old releases: {e:#}");
    }
    Ok(())
}

fn prune(t: &Tools, d: &Deployment) -> Result<()> {
    let keep: Vec<String> = releases(t, d)?.into_iter().take(t.keep).collect();
    for c in t.docker.list(&d.key())? {
        if keep.contains(&c.release) {
            continue;
        }
        t.docker.remove(&c.name)?;
        if let Ok(s) = d.service(&c.service) {
            let _ = t.docker.remove_image(&format!("{}:{}", s.image, c.release));
        }
    }
    Ok(())
}
```

`src/main.rs`: add `mod deploy;`.

- [ ] **Step 4: Run the tests**

Run: `cargo test && cargo clippy -- -D warnings`
Expected: all pass. If `FakeProbe`'s raw pointer trips clippy, replace it with a `&'a FakeDocker` field and a lifetime on `FakeProbe`.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "Deploy, roll back and report an app with no gap in service

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7: The CLI

**Files:**
- Modify: `src/main.rs`

**Interfaces:**
- Consumes: `config::load`, `deploy::{Tools, deploy, rollback, status}`, `docker::CliDocker`, `caddy::SocketCaddy`, `probe::TcpProbe`.
- Produces: `heimdall deploy <config> --env <env> --release <sha>`, `heimdall rollback <config> --env <env> [--to <release>]`, `heimdall status <config> --env <env>`. Global options `--state-dir` (`HEIMDALL_STATE`, default `$HOME/.local/state/heimdall`), `--network` (`HEIMDALL_NETWORK`, default `imac-tunnel`). The Caddy socket is `<state-dir>/caddy/admin.sock`.

- [ ] **Step 1: Replace `src/main.rs`**

```rust
mod caddy;
mod config;
mod deploy;
mod docker;
mod http;
mod lock;
mod probe;
mod routes;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

#[derive(Parser)]
#[command(version, about = "A lightweight container orchestrator for a single machine: zero-downtime deploys, instant rollbacks and self-healing for Docker apps")]
struct Cli {
    #[arg(long, env = "HEIMDALL_STATE", global = true)]
    state_dir: Option<PathBuf>,
    #[arg(long, env = "HEIMDALL_NETWORK", default_value = "imac-tunnel", global = true)]
    network: String,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Deploy {
        config: PathBuf,
        #[arg(long)]
        env: String,
        #[arg(long)]
        release: String,
    },
    Rollback {
        config: PathBuf,
        #[arg(long)]
        env: String,
        #[arg(long)]
        to: Option<String>,
    },
    Status {
        config: PathBuf,
        #[arg(long)]
        env: String,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("heimdall: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let home = PathBuf::from(std::env::var("HOME").context("HOME is not set")?);
    let state_dir = cli.state_dir.unwrap_or_else(|| home.join(".local/state/heimdall"));
    let docker = docker::CliDocker;
    let caddy = caddy::SocketCaddy { socket: state_dir.join("caddy/admin.sock") };
    let probe = probe::TcpProbe;
    let sleep = |d: Duration| std::thread::sleep(d);
    let tools = deploy::Tools {
        docker: &docker,
        caddy: &caddy,
        probe: &probe,
        sleep: &sleep,
        state_dir,
        network: cli.network,
        drain: Duration::from_secs(10),
        keep: 3,
    };
    match cli.command {
        Cmd::Deploy { config, env, release } => deploy::deploy(&tools, &config::load(&config, &env, &home)?, &release),
        Cmd::Rollback { config, env, to } => {
            let r = deploy::rollback(&tools, &config::load(&config, &env, &home)?, to.as_deref())?;
            println!("rolled back to {r}");
            Ok(())
        }
        Cmd::Status { config, env } => {
            print!("{}", deploy::status(&tools, &config::load(&config, &env, &home)?)?);
            Ok(())
        }
    }
}
```

Remove any `#![allow(dead_code)]` added in Task 1.

- [ ] **Step 2: Check it builds and reports errors plainly**

Run: `cargo build && ./target/debug/heimdall status missing.toml --env staging; echo "exit $?"`
Expected: `heimdall: reading missing.toml: No such file or directory (os error 2)` and `exit 1`.

Run: `cargo test && cargo clippy -- -D warnings && cargo fmt --check`
Expected: all pass.

- [ ] **Step 3: Commit**

```bash
git add -A
git commit -m "Add the deploy, rollback and status commands

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 8: The shared Caddy and the end-to-end proof in CI

**Files:**
- Create: `deploy/caddy/compose.yml`, `deploy/caddy/caddy.json`, `tests/fixture/Dockerfile`, `tests/fixture/heimdall.toml`, `tests/integration.sh`, `.github/workflows/ci.yml`

**Interfaces:**
- Consumes: the `heimdall` binary from Task 7.
- Produces: `deploy/caddy/compose.yml`, run on the iMac in the rollout plan with `HEIMDALL_STATE=$HOME/.local/state/heimdall`.

- [ ] **Step 1: Caddy config**

`deploy/caddy/caddy.json`:

```json
{
  "admin": {
    "listen": "unix//run/heimdall/admin.sock",
    "origins": ["localhost"]
  },
  "apps": {
    "http": {
      "servers": {
        "public": {
          "listen": [":8080"],
          "automatic_https": { "disable": true },
          "routes": []
        }
      }
    }
  }
}
```

`deploy/caddy/compose.yml`:

```yaml
name: heimdall

services:
  caddy:
    image: caddy:2.10.2
    container_name: heimdall-caddy
    user: "${HEIMDALL_UID:-1000}:${HEIMDALL_GID:-1000}"
    command: ["caddy", "run", "--resume", "--config", "/etc/heimdall/caddy.json"]
    restart: unless-stopped
    read_only: true
    cap_drop: [ALL]
    security_opt: ["no-new-privileges:true"]
    environment:
      XDG_CONFIG_HOME: /state/config
      XDG_DATA_HOME: /state/data
    volumes:
      - ./caddy.json:/etc/heimdall/caddy.json:ro
      - ${HEIMDALL_STATE:?}/caddy:/run/heimdall
      - ${HEIMDALL_STATE:?}/caddy-state:/state
    ports:
      - "127.0.0.1:${HEIMDALL_HTTP_PORT:-8099}:8080"
    networks: [tunnel]

networks:
  tunnel:
    name: ${HEIMDALL_NETWORK:-imac-tunnel}
    external: true
```

Before `docker compose up`, the two host directories must exist and belong to that user: `mkdir -p "$HEIMDALL_STATE/caddy" "$HEIMDALL_STATE/caddy-state"`.

- [ ] **Step 2: The fixture app**

`tests/fixture/Dockerfile`:

```dockerfile
FROM busybox:1.37
ARG RELEASE
ARG HEALTH=health
RUN mkdir /www && echo "$RELEASE" > /www/index.html && echo ok > "/www/$HEALTH"
USER 1000
CMD ["httpd", "-f", "-p", "3000", "-h", "/www"]
```

`tests/fixture/heimdall.toml`:

```toml
app = "fixture"

[env.ci]

[env.ci.services.web]
hosts = ["fixture.test"]

[[service]]
name = "web"
image = "heimdall-fixture"
port = 3000
health = "/health"
health_timeout_secs = 15
read_only = true
```

- [ ] **Step 3: The integration script**

`tests/integration.sh`:

```bash
#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
bin="$root/target/release/heimdall"
export HEIMDALL_STATE=$(mktemp -d)
export HEIMDALL_NETWORK=heimdall-ci
export HEIMDALL_UID=$(id -u) HEIMDALL_GID=$(id -g)
config="$root/tests/fixture/heimdall.toml"
url=http://127.0.0.1:8099/
failures="$HEIMDALL_STATE/failures"

cleanup() {
  [ -n "${load:-}" ] && kill "$load" 2>/dev/null || true
  docker ps -aq --filter label=heimdall.app=fixture | xargs -r docker rm -f >/dev/null
  docker compose -f "$root/deploy/caddy/compose.yml" down >/dev/null 2>&1 || true
  docker network rm heimdall-ci >/dev/null 2>&1 || true
}
trap cleanup EXIT

build() { docker build -q -t "heimdall-fixture:$1" --build-arg RELEASE="$1" ${2:+--build-arg HEALTH=$2} "$root/tests/fixture" >/dev/null; }
serving() { curl -sf -H 'Host: fixture.test' "$url"; }
expect() {
  local got
  got=$(serving || true)
  [ "$got" = "$1" ] || { echo "expected $1, got '$got'"; exit 1; }
  echo "serving $1"
}

docker network create heimdall-ci >/dev/null
mkdir -p "$HEIMDALL_STATE/caddy" "$HEIMDALL_STATE/caddy-state"
docker compose -f "$root/deploy/caddy/compose.yml" up -d --quiet-pull
for _ in $(seq 30); do [ -S "$HEIMDALL_STATE/caddy/admin.sock" ] && break; sleep 1; done

build v1; build v2; build v3 missing-health

"$bin" deploy "$config" --env ci --release v1
expect v1

: > "$failures"
( while true; do serving >/dev/null || echo "$(date +%T.%N) failed" >> "$failures"; sleep 0.05; done ) &
load=$!

"$bin" deploy "$config" --env ci --release v2
expect v2

if "$bin" deploy "$config" --env ci --release v3; then
  echo "a release that never became healthy was deployed"; exit 1
fi
expect v2

"$bin" rollback "$config" --env ci
expect v1

kill "$load"; load=
"$bin" status "$config" --env ci

if [ -s "$failures" ]; then
  echo "requests failed during the switch:"; cat "$failures"; exit 1
fi
echo "no request failed across two deploys, a refused deploy and a rollback"
```

`chmod +x tests/integration.sh`.

- [ ] **Step 4: CI**

`.github/workflows/ci.yml`:

```yaml
name: CI

on:
  push:
    branches: [main]
  pull_request:

jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v7
      - run: rustup toolchain install stable --profile minimal --component clippy,rustfmt
      - run: cargo fmt --check
      - run: cargo clippy --all-targets -- -D warnings
      - run: cargo test
      - run: cargo build --release
      - run: tests/integration.sh
```

- [ ] **Step 5: Run it**

Locally, if Docker is available: `cargo build --release && tests/integration.sh`. Otherwise push a branch and open a pull request.
Expected: the last line reads `no request failed across two deploys, a refused deploy and a rollback`.

If Caddy refuses admin requests with a 403 about the Host or origin, change `origins` in `caddy.json` to `["localhost", ""]`, and if that still fails remove `origins` entirely; the socket's file permissions are the real guard.

- [ ] **Step 6: Commit**

```bash
git add -A
git commit -m "Prove in CI that deploys and rollbacks drop no requests

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 9: Releases and README

**Files:**
- Create: `.github/workflows/release.yml`, `README.md`, `LICENSE`

- [ ] **Step 1: Release workflow**

`.github/workflows/release.yml`:

```yaml
name: Release

on:
  push:
    tags: ["v*"]

permissions:
  contents: write

jobs:
  linux:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v7
      - run: rustup toolchain install stable --profile minimal
      - run: cargo build --release
      - run: |
          cp target/release/heimdall heimdall-x86_64-linux
          sha256sum heimdall-x86_64-linux > heimdall-x86_64-linux.sha256
      - env:
          GH_TOKEN: ${{ github.token }}
        run: gh release create "$GITHUB_REF_NAME" heimdall-x86_64-linux heimdall-x86_64-linux.sha256 --generate-notes
```

- [ ] **Step 2: README**

`README.md`:

````markdown
# Heimdall

A lightweight container orchestrator for a single machine: zero-downtime deploys, instant rollbacks and self-healing for Docker apps.

Heimdall starts a new release beside the old one, waits until it answers its health check, points
a shared Caddy at it, and only then stops the old one. A release that never becomes healthy is
removed and the old one keeps serving. The last three releases stay on disk, so a rollback takes
seconds.

## Use

```sh
heimdall deploy deploy/heimdall.toml --env staging --release "$GITHUB_SHA"
heimdall rollback deploy/heimdall.toml --env staging
heimdall status deploy/heimdall.toml --env staging
```

Images are built before `deploy`; Heimdall never builds. See
`docs/superpowers/specs/2026-12-02-deploy-manager-design.md` for the config format and the
sequence.

## Install

1. Run the shared Caddy: `mkdir -p ~/.local/state/heimdall/{caddy,caddy-state}`, then
   `HEIMDALL_STATE=~/.local/state/heimdall docker compose -f deploy/caddy/compose.yml up -d`.
2. Download `heimdall-x86_64-linux` from the latest release into `~/.local/bin/heimdall`.
3. Point your tunnel or proxy at `heimdall-caddy:8080`.
````

`LICENSE`: the standard MIT text with `Copyright (c) 2026 One Last Commit`.

- [ ] **Step 3: Commit and tag**

```bash
git add -A
git commit -m "Publish Linux binaries on each tag

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
git tag v0.1.0 && git push origin v0.1.0
```

Expected: the Release run attaches `heimdall-x86_64-linux` and its checksum to `v0.1.0`.

---

## Next plans

- `heimdall watch`: health polling, restarts, Telegram alerts, the start-up route check, and its systemd unit.
- Rollout: the shared Caddy on the iMac, then atomic-streaks staging (`deploy/heimdall.toml`, workflow, tunnel route), checked with a deploy and a rollback under load.
