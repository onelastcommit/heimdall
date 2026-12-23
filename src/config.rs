use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    app: String,
    env: BTreeMap<String, EnvConfig>,
    #[serde(alias = "service")]
    services: Vec<ServiceConfig>,
    migrate: Option<Migrate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvConfig {
    env_file: Option<String>,
    #[serde(default)]
    services: BTreeMap<String, Override>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
struct Override {
    hosts: Option<Vec<String>>,
    volumes: Option<Vec<String>>,
    env_file: Option<String>,
    internal_port: Option<u16>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceConfig {
    name: String,
    image: String,
    port: u16,
    health: String,
    #[serde(default = "default_timeout")]
    health_timeout_secs: u64,
    env_file: Option<String>,
    release_env: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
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
    pub env: BTreeMap<String, String>,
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

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Format {
    Yaml,
    Toml,
}

impl Format {
    fn of(path: &Path) -> Result<Format> {
        match path.extension().and_then(|e| e.to_str()) {
            Some("yml" | "yaml") => Ok(Format::Yaml),
            Some("toml") => Ok(Format::Toml),
            _ => bail!("{} must end in .yml, .yaml or .toml", path.display()),
        }
    }
}

pub fn load(path: &Path, env: &str, home: &Path) -> Result<Deployment> {
    let format = Format::of(path)?;
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse(&text, format, env, home).with_context(|| format!("in {}", path.display()))
}

pub fn parse(text: &str, format: Format, env: &str, home: &Path) -> Result<Deployment> {
    let file: FileConfig = match format {
        Format::Yaml => serde_saphyr::from_str(text)?,
        Format::Toml => toml::from_str(text)?,
    };
    let Some(env_config) = file.env.get(env) else {
        bail!(
            "no environment \"{env}\"; the file has {:?}",
            file.env.keys().collect::<Vec<_>>()
        );
    };
    for name in env_config.services.keys() {
        if !file.services.iter().any(|s| &s.name == name) {
            bail!("env.{env}.services.{name} names a service that does not exist");
        }
    }
    let expand = |p: &str| match p.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(p),
    };
    let mut services = Vec::new();
    for s in file.services {
        let o = env_config
            .services
            .get(&s.name)
            .cloned()
            .unwrap_or_default();
        let env_file = o
            .env_file
            .or(s.env_file)
            .or_else(|| env_config.env_file.clone());
        services.push(Service {
            hosts: o.hosts.unwrap_or(s.hosts),
            volumes: o.volumes.unwrap_or(s.volumes),
            env_file: env_file.as_deref().map(expand),
            internal_port: o.internal_port.or(s.internal_port),
            name: s.name,
            image: s.image,
            port: s.port,
            health: s.health,
            health_timeout_secs: s.health_timeout_secs,
            release_env: s.release_env,
            env: s.env,
            memory: s.memory,
            pids: s.pids,
            read_only: s.read_only,
            tmpfs: s.tmpfs,
            after: s.after,
        });
    }
    let services = order(services)?;
    for s in &services {
        if s.hosts.is_empty() && s.internal_port.is_none() {
            bail!(
                "service \"{}\" needs hosts or an internal_port, or nothing can reach it",
                s.name
            );
        }
        if !s.health.starts_with('/') {
            bail!("service \"{}\": health must start with /", s.name);
        }
    }
    let d = Deployment {
        app: file.app,
        env: env.to_string(),
        services,
        migrate: file.migrate,
    };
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
                bail!(
                    "service \"{}\" comes after \"{a}\", which does not exist",
                    s.name
                );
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
            None => bail!(
                "the after lists form a cycle between {:?}",
                pending.iter().map(|s| &s.name).collect::<Vec<_>>()
            ),
        }
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const APP: &str = r#"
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
      api:
        env_file: /etc/shop/api.env

services:
  - name: web
    image: shop-web
    port: 3000
    health: /
    after: [api]
    release_env: SENTRY_RELEASE
    read_only: true
    tmpfs: [/tmp]
    env:
      TRUST_PROXY: "true"
      LOG_LEVEL: info
  - name: api
    image: shop-api
    port: 3001
    health: /health/live
    internal_port: 9101
    health_timeout_secs: 90
    memory: 512m
    pids: 256

migrate:
  service: api
  command: [node, dist/migrate]
"#;

    const APP_TOML: &str = r#"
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
env = { TRUST_PROXY = "true", LOG_LEVEL = "info" }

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
        let d = parse(APP, Format::Yaml, "production", home()).unwrap();
        assert_eq!(d.key(), "shop-production");
        let names: Vec<_> = d.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["api", "web"]);
        let web = d.service("web").unwrap();
        assert_eq!(web.hosts, ["shop.example"]);
        assert_eq!(web.volumes, ["shop_data:/data"]);
        assert_eq!(
            web.env_file.as_deref(),
            Some(Path::new("/home/me/.config/shop/production.env"))
        );
        assert_eq!(web.health_timeout_secs, 60);
        assert!(web.read_only);
        assert_eq!(web.env.get("TRUST_PROXY").map(String::as_str), Some("true"));
        assert_eq!(web.env.len(), 2);
        let api = d.service("api").unwrap();
        assert_eq!(api.internal_port, Some(9101));
        assert_eq!(api.health_timeout_secs, 90);
        assert_eq!(
            d.migrate.as_ref().unwrap().command,
            ["node", "dist/migrate"]
        );
    }

    #[test]
    fn per_service_overrides_win_over_the_environment() {
        let d = parse(APP, Format::Yaml, "staging", home()).unwrap();
        assert_eq!(
            d.service("api").unwrap().env_file.as_deref(),
            Some(Path::new("/etc/shop/api.env"))
        );
        assert_eq!(d.service("web").unwrap().hosts, ["staging.shop.example"]);
        assert!(d.service("web").unwrap().volumes.is_empty());
    }

    #[test]
    fn names_containers_and_routes() {
        let d = parse(APP, Format::Yaml, "production", home()).unwrap();
        assert_eq!(
            d.container_name("web", "0123456789abcdef"),
            "shop-production-web-01234567"
        );
        assert_eq!(d.container_name("web", "abc"), "shop-production-web-abc");
        assert_eq!(d.route_id("web"), "shop-production-web");
    }

    #[test]
    fn rejects_an_unknown_environment() {
        let err = parse(APP, Format::Yaml, "qa", home())
            .unwrap_err()
            .to_string();
        assert!(err.contains("no environment \"qa\""), "{err}");
    }

    #[test]
    fn rejects_a_service_nothing_can_reach() {
        let text = APP.replace("    internal_port: 9101\n", "");
        let err = format!(
            "{:#}",
            parse(&text, Format::Yaml, "production", home()).unwrap_err()
        );
        assert!(err.contains("\"api\""), "{err}");
    }

    #[test]
    fn rejects_a_cycle_in_after() {
        let text = APP.replace(
            "    internal_port: 9101\n",
            "    internal_port: 9101\n    after: [web]\n",
        );
        let err = format!(
            "{:#}",
            parse(&text, Format::Yaml, "production", home()).unwrap_err()
        );
        assert!(err.contains("cycle"), "{err}");
    }

    #[test]
    fn rejects_an_unknown_key() {
        let text = APP.replace("port: 3000", "port: 3000\n    prot: 1");
        assert!(parse(&text, Format::Yaml, "production", home()).is_err());
    }

    #[test]
    fn rejects_migrate_for_an_unknown_service() {
        let text = APP.replace("service: api", "service: db");
        assert!(parse(&text, Format::Yaml, "production", home()).is_err());
    }

    #[test]
    fn rejects_an_override_for_an_unknown_service() {
        let text = APP.replace("      api:", "      db:");
        assert!(parse(&text, Format::Yaml, "staging", home()).is_err());
    }

    #[test]
    fn yaml_and_toml_describe_the_same_deployment() {
        for env in ["production", "staging"] {
            assert_eq!(
                parse(APP, Format::Yaml, env, home()).unwrap(),
                parse(APP_TOML, Format::Toml, env, home()).unwrap()
            );
        }
    }

    #[test]
    fn rejects_a_duplicate_yaml_key() {
        let text = APP.replace("LOG_LEVEL: info", "LOG_LEVEL: info\n      LOG_LEVEL: debug");
        let err = format!(
            "{:#}",
            parse(&text, Format::Yaml, "production", home()).unwrap_err()
        );
        assert!(err.contains("duplicate"), "{err}");
    }

    #[test]
    fn picks_the_format_from_the_extension() {
        assert_eq!(
            Format::of(Path::new("a/heimdall.yml")).unwrap(),
            Format::Yaml
        );
        assert_eq!(
            Format::of(Path::new("heimdall.yaml")).unwrap(),
            Format::Yaml
        );
        assert_eq!(
            Format::of(Path::new("heimdall.toml")).unwrap(),
            Format::Toml
        );
        assert!(Format::of(Path::new("heimdall.json")).is_err());
        assert!(Format::of(Path::new("heimdall")).is_err());
    }
}
