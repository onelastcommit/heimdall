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
    pub key: String,
    pub service: String,
    pub release: String,
    pub running: bool,
    pub created: String,
    pub port: Option<u16>,
    pub health: Option<String>,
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
    fn list_managed(&self) -> Result<Vec<ContainerInfo>>;
    fn restart(&self, container: &str) -> Result<()>;
    fn logs(&self, container: &str, lines: u32) -> Result<String>;
}

pub fn run_spec(d: &Deployment, s: &Service, release: &str, network: &str) -> RunSpec {
    let labels = [
        ("heimdall.app", d.app.clone()),
        ("heimdall.env", d.env.clone()),
        ("heimdall.key", d.key()),
        ("heimdall.service", s.name.clone()),
        ("heimdall.release", release.to_string()),
        ("heimdall.port", s.port.to_string()),
        ("heimdall.health", s.health.clone()),
    ];
    RunSpec {
        name: d.container_name(&s.name, release),
        image: format!("{}:{release}", s.image),
        labels: labels
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        env_file: s.env_file.clone(),
        env: s
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .chain(
                s.release_env
                    .iter()
                    .map(|k| (k.clone(), release.to_string())),
            )
            .collect(),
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
    let mut pair = |flag: &str, value: String| {
        args.push(flag.to_string());
        args.push(value);
    };
    pair("--cap-drop", "ALL".into());
    pair("--security-opt", "no-new-privileges:true".into());
    pair("--network", spec.network.clone());
    if let Some(f) = &spec.env_file {
        pair("--env-file", f.display().to_string());
    }
    for (k, v) in &spec.env {
        pair("-e", format!("{k}={v}"));
    }
    for (k, v) in &spec.labels {
        pair("--label", format!("{k}={v}"));
    }
    if let Some(m) = &spec.memory {
        pair("--memory", m.clone());
    }
    if let Some(p) = spec.pids {
        pair("--pids-limit", p.to_string());
    }
    for t in &spec.tmpfs {
        pair("--tmpfs", t.clone());
    }
    for v in &spec.volumes {
        pair("-v", v.clone());
    }
    if spec.read_only {
        args.push("--read-only".into());
    }
}

pub fn run_args(spec: &RunSpec) -> Vec<String> {
    let mut args = strings(&[
        "run",
        "--detach",
        "--name",
        &spec.name,
        "--restart",
        "unless-stopped",
        "-p",
    ]);
    args.push(format!("127.0.0.1::{}", spec.port));
    shared_args(spec, &mut args);
    args.push(spec.image.clone());
    args
}

pub fn once_args(spec: &RunSpec, command: &[String]) -> Vec<String> {
    let mut args = strings(&["run", "--rm", "--name"]);
    args.push(format!("{}-migrate", spec.name));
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
        let v: serde_json::Value =
            serde_json::from_str(line).context("docker ps printed something that is not JSON")?;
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
            key: label("heimdall.key"),
            service: label("heimdall.service"),
            release: label("heimdall.release"),
            running: field("State") == "running",
            created: field("CreatedAt"),
            port: label("heimdall.port").parse().ok(),
            health: Some(label("heimdall.health")).filter(|h| h.starts_with('/')),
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

fn strings(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

pub struct CliDocker;

fn docker(args: &[String]) -> Result<std::process::Output> {
    Command::new("docker")
        .args(args)
        .output()
        .context("could not run docker")
}

fn checked(args: Vec<String>) -> Result<String> {
    let out = docker(&args)?;
    if !out.status.success() {
        bail!(
            "docker {} failed: {}",
            args.first().map(String::as_str).unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn ps(filter: &str) -> Result<Vec<ContainerInfo>> {
    parse_list(&checked(strings(&[
        "ps",
        "--all",
        "--no-trunc",
        "--filter",
        filter,
        "--format",
        "{{json .}}",
    ]))?)
}

impl Docker for CliDocker {
    fn image_exists(&self, image: &str) -> Result<bool> {
        Ok(docker(&strings(&["image", "inspect", image]))?
            .status
            .success())
    }

    fn run(&self, spec: &RunSpec) -> Result<()> {
        checked(run_args(spec)).map(|_| ())
    }

    fn run_once(&self, spec: &RunSpec, command: &[String]) -> Result<i32> {
        let status = Command::new("docker")
            .args(once_args(spec, command))
            .status()
            .context("could not run docker")?;
        Ok(status.code().unwrap_or(-1))
    }

    fn host_port(&self, container: &str, port: u16) -> Result<u16> {
        parse_port(&checked(strings(&[
            "port",
            container,
            &format!("{port}/tcp"),
        ]))?)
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
        ps(&format!("label=heimdall.key={key}"))
    }

    fn list_managed(&self) -> Result<Vec<ContainerInfo>> {
        ps("label=heimdall.key")
    }

    fn restart(&self, container: &str) -> Result<()> {
        checked(strings(&["restart", container])).map(|_| ())
    }

    fn logs(&self, container: &str, lines: u32) -> Result<String> {
        let out = docker(&strings(&["logs", "--tail", &lines.to_string(), container]))?;
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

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
env = { TRUST_PROXY = "true" }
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
            "-e TRUST_PROXY=true",
            "--label heimdall.key=shop-staging",
            "--label heimdall.service=web",
            "--label heimdall.release=0123456789",
            "--label heimdall.port=3000",
            "--label heimdall.health=/",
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
        assert!(
            args.starts_with("run --rm --name shop-staging-web-01234567-migrate"),
            "{args}"
        );
        assert!(!args.contains("--restart"));
        assert!(!args.contains("-p "));
        assert!(!args.contains("heimdall.key"));
        assert!(
            args.ends_with("shop-web:0123456789 node migrate.js"),
            "{args}"
        );
    }

    #[test]
    fn parses_docker_ps_json_lines() {
        let out = r#"{"Names":"shop-staging-web-01234567","State":"running","CreatedAt":"2026-12-02 10:00:00 +0000 UTC","Labels":"heimdall.app=shop,heimdall.key=shop-staging,heimdall.service=web,heimdall.release=0123456789,heimdall.port=3000,heimdall.health=/api/ok"}
{"Names":"shop-staging-web-aaaaaaaa","State":"exited","CreatedAt":"2026-12-01 10:00:00 +0000 UTC","Labels":"heimdall.service=web,heimdall.release=aaaaaaaa11"}
"#;
        let list = parse_list(out).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].service, "web");
        assert_eq!(list[0].release, "0123456789");
        assert!(list[0].running);
        assert!(!list[1].running);
        assert_eq!(list[1].created, "2026-12-01 10:00:00 +0000 UTC");
        assert_eq!(list[0].key, "shop-staging");
        assert_eq!(list[0].port, Some(3000));
        assert_eq!(list[0].health.as_deref(), Some("/api/ok"));
        assert_eq!(list[1].port, None);
        assert_eq!(list[1].health, None);
    }

    #[test]
    fn parses_docker_port() {
        assert_eq!(parse_port("127.0.0.1:49153\n").unwrap(), 49153);
        assert!(parse_port("").is_err());
    }
}
