use crate::caddy::Caddy;
use crate::config::Deployment;
use crate::docker::{ContainerInfo, Docker, Release, run_spec};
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

pub fn deploy(t: &Tools, d: &Deployment, release: &str, version: Option<&str>) -> Result<()> {
    if let Some(v) = version {
        check_version(v)?;
    }
    let mut r = Release::named(release);
    r.version = version.map(String::from);
    for s in &d.services {
        let image = format!("{}:{release}", s.image);
        match t.docker.image_id(&image)? {
            Some(id) => r.images.insert(s.name.clone(), id),
            None => bail!("image {image} does not exist; build it before deploying"),
        };
    }
    let _app = lock::hold(&t.state_dir, &d.key())?;
    if live_release(t, d)?.as_deref() == Some(release) {
        return reapply(t, d, release);
    }
    if let Some(m) = &d.migrate {
        let s = d.service(&m.service)?;
        let spec = run_spec(d, s, &r, &t.network);
        println!("migrating with {}:{release} ({})", s.image, spec.image);
        let code = t.docker.run_once(&spec, &m.command)?;
        if code != 0 {
            bail!("the migration exited with {code}; nothing was changed");
        }
    }
    go_live(t, d, &r, Mode::Create)
}

/// Versions become a Docker label, which `docker ps` prints comma-separated.
fn check_version(v: &str) -> Result<()> {
    let ok = !v.is_empty()
        && v.len() <= 128
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-+@/".contains(c));
    if !ok {
        bail!("version {v:?} may only use letters, digits and . _ - + @ /");
    }
    Ok(())
}

/// Does `wanted` name this container's release, by release prefix, exact
/// version or image digest prefix (with or without `sha256:`)?
fn names(c: &ContainerInfo, wanted: &str) -> bool {
    let hex = |s: &str| s.strip_prefix("sha256:").unwrap_or(s).to_string();
    c.release.starts_with(wanted)
        || (!c.version.is_empty() && c.version == wanted)
        || (!c.image.is_empty()
            && hex(wanted).len() >= 7
            && hex(&c.image).starts_with(&hex(wanted)))
}

pub fn rollback(t: &Tools, d: &Deployment, to: Option<&str>) -> Result<String> {
    let _app = lock::hold(&t.state_dir, &d.key())?;
    let live = live_release(t, d)?;
    let kept = releases(t, d)?;
    let containers = t.docker.list(&d.key())?;
    let target = match to {
        Some(r) => kept
            .iter()
            .find(|k| containers.iter().any(|c| &c.release == *k && names(c, r)))
            .cloned()
            .with_context(|| format!("release {r} is not kept; kept are {kept:?}"))?,
        None => kept
            .iter()
            .find(|r| Some(*r) != live.as_ref())
            .cloned()
            .context("there is no earlier release to roll back to")?,
    };
    if Some(&target) == live.as_ref() {
        bail!("{target} is already live for {}", d.key());
    }
    go_live(t, d, &Release::named(&target), Mode::Restart)?;
    Ok(target)
}

pub fn status(t: &Tools, d: &Deployment) -> Result<String> {
    let servers = t.caddy.servers()?;
    let containers = t.docker.list(&d.key())?;
    let mut out = format!("{}\n", d.key());
    for s in &d.services {
        let live = routes::live(&servers, d, &s.name);
        let release = containers
            .iter()
            .find(|c| Some(&c.name) == live.as_ref())
            .map(ContainerInfo::describe)
            .unwrap_or_else(|| "none".into());
        out.push_str(&format!("  {}  live {release}\n", s.name));
    }
    for r in releases(t, d)? {
        let version = containers
            .iter()
            .find(|c| c.release == r && !c.version.is_empty())
            .map(|c| format!(" {}", c.version))
            .unwrap_or_default();
        out.push_str(&format!("  kept {r}{version}\n"));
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
    let containers = t.docker.list(&d.key())?;
    Ok(d.services
        .iter()
        .filter_map(|s| routes::live(&servers, d, &s.name))
        .find_map(|name| containers.iter().find(|c| c.name == name))
        .map(|c| c.release.clone()))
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
        if let Ok(host) = t.docker.host_port(container, port)
            && t.probe.healthy(host, path)
        {
            return Ok(());
        }
        (t.sleep)(Duration::from_secs(1));
    }
    bail!("{container} did not become healthy on {path} within {attempts} s")
}

fn reapply(t: &Tools, d: &Deployment, release: &str) -> Result<()> {
    let running = t.docker.list(&d.key())?;
    let mut upstreams = Vec::new();
    for s in &d.services {
        let name = d.container_name(&s.name, release);
        if !running.iter().any(|c| c.name == name && c.running) {
            bail!(
                "{release} is live but does not run {name}; deploy a new release to add a service"
            );
        }
        upstreams.push((s.name.clone(), format!("{name}:{}", s.port)));
    }
    switch(t, d, &upstreams)?;
    println!(
        "{release} is already live for {}; routes reapplied",
        d.key()
    );
    Ok(())
}

fn switch(
    t: &Tools,
    d: &Deployment,
    upstreams: &[(String, String)],
) -> Result<Vec<Option<String>>> {
    let _caddy = lock::hold(&t.state_dir, "caddy")?;
    let mut servers = t.caddy.servers()?;
    let previous = d
        .services
        .iter()
        .map(|s| routes::live(&servers, d, &s.name))
        .collect();
    routes::point(&mut servers, d, upstreams)?;
    t.caddy.set_servers(&servers)?;
    Ok(previous)
}

fn go_live(t: &Tools, d: &Deployment, r: &Release, mode: Mode) -> Result<()> {
    let release = r.name.as_str();
    let mut started = Vec::new();
    let mut upstreams = Vec::new();
    for s in &d.services {
        let spec = run_spec(d, s, r, &t.network);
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

    let previous = match switch(t, d, &upstreams) {
        Ok(p) => p,
        Err(e) => {
            undo(t, &started, mode);
            return Err(e.context("could not switch Caddy; the previous release is still serving"));
        }
    };
    match &r.version {
        Some(v) => println!("{} is live on {release} ({v})", d.key()),
        None => println!("{} is live on {release}", d.key()),
    }

    (t.sleep)(t.drain);
    for old in previous.into_iter().flatten() {
        if !started.contains(&old)
            && let Err(e) = t.docker.stop(&old)
        {
            eprintln!("could not stop {old}: {e:#}");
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Format, Migrate, parse};
    use crate::docker::{ContainerInfo, RunSpec};
    use crate::routes;
    use anyhow::{Context, bail};
    use serde_json::{Value, json};
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fake_id(tag: &str) -> String {
        let hex: String = tag.bytes().map(|b| format!("{b:02x}")).collect();
        format!("sha256:{hex}")
    }

    #[derive(Default)]
    struct FakeDocker {
        images: RefCell<BTreeSet<String>>,
        containers: RefCell<BTreeMap<String, (ContainerInfo, u16)>>,
        log: RefCell<Vec<String>>,
        migrate_exit: i32,
        clock: RefCell<u16>,
    }

    impl FakeDocker {
        fn with_releases(releases: &[&str]) -> Self {
            let d = FakeDocker::default();
            for r in releases {
                d.images.borrow_mut().insert(format!("shop-web:{r}"));
                d.images.borrow_mut().insert(format!("shop-api:{r}"));
            }
            d
        }
        fn running(&self) -> Vec<String> {
            self.containers
                .borrow()
                .values()
                .filter(|(c, _)| c.running)
                .map(|(c, _)| c.name.clone())
                .collect()
        }
        fn names(&self) -> Vec<String> {
            self.containers.borrow().keys().cloned().collect()
        }
        fn logged(&self, line: &str) -> bool {
            self.log.borrow().iter().any(|l| l == line)
        }
    }

    impl Docker for FakeDocker {
        fn image_id(&self, image: &str) -> Result<Option<String>> {
            Ok(self.images.borrow().contains(image).then(|| fake_id(image)))
        }
        fn run(&self, spec: &RunSpec) -> Result<()> {
            self.log.borrow_mut().push(format!("run {}", spec.name));
            let label = |k: &str| {
                spec.labels
                    .iter()
                    .find(|(lk, _)| lk == k)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default()
            };
            let mut clock = self.clock.borrow_mut();
            *clock += 1;
            let info = ContainerInfo {
                name: spec.name.clone(),
                key: label("heimdall.key"),
                service: label("heimdall.service"),
                release: label("heimdall.release"),
                running: true,
                created: format!("2026-12-02 10:{:02}:00", *clock),
                port: label("heimdall.port").parse().ok(),
                health: Some(label("heimdall.health")),
                image: label("heimdall.image"),
                version: label("heimdall.version"),
            };
            self.log
                .borrow_mut()
                .push(format!("image {} {}", spec.name, spec.image));
            self.containers
                .borrow_mut()
                .insert(spec.name.clone(), (info, 40000 + *clock));
            Ok(())
        }
        fn run_once(&self, spec: &RunSpec, _: &[String]) -> Result<i32> {
            self.log
                .borrow_mut()
                .push(format!("migrate {}", spec.image));
            Ok(self.migrate_exit)
        }
        fn host_port(&self, container: &str, _: u16) -> Result<u16> {
            self.containers
                .borrow()
                .get(container)
                .map(|(_, p)| *p)
                .context("no such container")
        }
        fn start(&self, container: &str) -> Result<()> {
            self.log.borrow_mut().push(format!("start {container}"));
            self.containers
                .borrow_mut()
                .get_mut(container)
                .context("no such container")?
                .0
                .running = true;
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
            Ok(self
                .containers
                .borrow()
                .values()
                .map(|(c, _)| c.clone())
                .collect())
        }
        fn list_managed(&self) -> Result<Vec<ContainerInfo>> {
            self.list("")
        }
        fn restart(&self, container: &str) -> Result<()> {
            self.log.borrow_mut().push(format!("restart {container}"));
            Ok(())
        }
        fn logs(&self, _: &str, _: u32) -> Result<String> {
            Ok(String::new())
        }
    }

    struct FakeCaddy {
        servers: RefCell<Value>,
        fail: bool,
    }

    impl FakeCaddy {
        fn new() -> Self {
            FakeCaddy {
                servers: RefCell::new(json!({ "public": { "listen": [":8080"], "routes": [] } })),
                fail: false,
            }
        }
    }

    impl Caddy for FakeCaddy {
        fn servers(&self) -> Result<Value> {
            Ok(self.servers.borrow().clone())
        }
        fn set_servers(&self, s: &Value) -> Result<()> {
            if self.fail {
                bail!("Caddy is down");
            }
            *self.servers.borrow_mut() = s.clone();
            Ok(())
        }
    }

    struct FakeProbe<'a> {
        unhealthy_release: Option<String>,
        docker: &'a FakeDocker,
    }

    impl Probe for FakeProbe<'_> {
        fn healthy(&self, port: u16, _: &str) -> bool {
            let containers = self.docker.containers.borrow();
            let Some((c, _)) = containers.values().find(|(_, p)| *p == port) else {
                return false;
            };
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
internal_port = 9101
"#;

    fn app() -> Deployment {
        parse(APP, Format::Toml, "staging", Path::new("/")).unwrap()
    }

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn with<T>(
        docker: &FakeDocker,
        caddy: &FakeCaddy,
        unhealthy: Option<&str>,
        f: impl FnOnce(&Tools) -> T,
    ) -> T {
        let probe = FakeProbe {
            unhealthy_release: unhealthy.map(String::from),
            docker,
        };
        let sleep = |_: Duration| {};
        let state_dir = std::env::temp_dir().join(format!(
            "heimdall-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let t = Tools {
            docker,
            caddy,
            probe: &probe,
            sleep: &sleep,
            state_dir: state_dir.clone(),
            network: "net".into(),
            drain: Duration::from_secs(10),
            keep: 3,
        };
        let out = f(&t);
        let _ = std::fs::remove_dir_all(state_dir);
        out
    }

    fn live_web(caddy: &FakeCaddy) -> Option<String> {
        routes::live(&caddy.servers.borrow(), &app(), "web")
    }

    #[test]
    fn first_deploy_starts_in_order_and_routes() {
        let docker = FakeDocker::with_releases(&["r1111111"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap();
        assert_eq!(
            docker
                .log
                .borrow()
                .iter()
                .filter(|l| l.starts_with("run "))
                .collect::<Vec<_>>(),
            [
                "run shop-staging-api-r1111111",
                "run shop-staging-web-r1111111"
            ]
        );
        assert_eq!(
            live_web(&caddy).as_deref(),
            Some("shop-staging-web-r1111111")
        );
    }

    #[test]
    fn second_deploy_switches_then_stops_the_old_release() {
        let docker = FakeDocker::with_releases(&["r1111111", "r2222222"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r2222222", None)
        })
        .unwrap();
        assert_eq!(
            live_web(&caddy).as_deref(),
            Some("shop-staging-web-r2222222")
        );
        let mut running = docker.running();
        running.sort();
        assert_eq!(
            running,
            ["shop-staging-api-r2222222", "shop-staging-web-r2222222"]
        );
        assert!(
            docker
                .names()
                .contains(&"shop-staging-web-r1111111".to_string())
        );
    }

    #[test]
    fn a_missing_image_fails_before_anything_starts() {
        let docker = FakeDocker::default();
        docker
            .images
            .borrow_mut()
            .insert("shop-web:r1111111".into());
        let caddy = FakeCaddy::new();
        let err = with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("shop-api:r1111111"), "{err:#}");
        assert!(docker.log.borrow().is_empty());
    }

    #[test]
    fn a_failed_migration_changes_nothing() {
        let mut docker = FakeDocker::with_releases(&["r1111111"]);
        docker.migrate_exit = 1;
        let caddy = FakeCaddy::new();
        let mut d = app();
        d.migrate = Some(Migrate {
            service: "api".into(),
            command: vec!["m".into()],
        });
        assert!(with(&docker, &caddy, None, |t| deploy(t, &d, "r1111111", None)).is_err());
        assert_eq!(
            *docker.log.borrow(),
            [format!("migrate {}", fake_id("shop-api:r1111111"))]
        );
        assert_eq!(live_web(&caddy), None);
    }

    #[test]
    fn a_migration_runs_before_any_container_starts() {
        let docker = FakeDocker::with_releases(&["r1111111"]);
        let caddy = FakeCaddy::new();
        let mut d = app();
        d.migrate = Some(Migrate {
            service: "api".into(),
            command: vec!["m".into()],
        });
        with(&docker, &caddy, None, |t| deploy(t, &d, "r1111111", None)).unwrap();
        assert_eq!(
            docker.log.borrow()[0],
            format!("migrate {}", fake_id("shop-api:r1111111"))
        );
    }

    #[test]
    fn an_unhealthy_release_is_removed_and_the_old_one_keeps_serving() {
        let docker = FakeDocker::with_releases(&["r1111111", "r2222222"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap();
        let err = with(&docker, &caddy, Some("r2222222"), |t| {
            deploy(t, &app(), "r2222222", None)
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("healthy"), "{err:#}");
        assert_eq!(
            live_web(&caddy).as_deref(),
            Some("shop-staging-web-r1111111")
        );
        assert!(!docker.names().iter().any(|n| n.ends_with("r2222222")));
        assert_eq!(docker.running().len(), 2);
    }

    #[test]
    fn a_caddy_failure_removes_the_new_release() {
        let docker = FakeDocker::with_releases(&["r1111111"]);
        let mut caddy = FakeCaddy::new();
        caddy.fail = true;
        assert!(
            with(&docker, &caddy, None, |t| deploy(
                t,
                &app(),
                "r1111111",
                None
            ))
            .is_err()
        );
        assert!(docker.names().is_empty());
    }

    #[test]
    fn redeploying_the_live_release_reapplies_routes_without_restarting() {
        let docker = FakeDocker::with_releases(&["r1111111"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap();
        docker.log.borrow_mut().clear();
        let mut d = app();
        d.services
            .iter_mut()
            .find(|s| s.name == "web")
            .unwrap()
            .hosts
            .push("t.example".into());
        with(&docker, &caddy, None, |t| deploy(t, &d, "r1111111", None)).unwrap();
        let hosts = caddy.servers.borrow()["public"]["routes"][0]["match"][0]["host"].clone();
        assert_eq!(hosts, json!(["s.example", "t.example"]));
        assert!(docker.log.borrow().is_empty(), "{:?}", docker.log.borrow());
        assert_eq!(docker.running().len(), 2);
    }

    #[test]
    fn reapplying_refuses_a_service_the_live_release_does_not_run() {
        let docker = FakeDocker::with_releases(&["r1111111"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap();
        docker
            .containers
            .borrow_mut()
            .remove("shop-staging-api-r1111111");
        let err = with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("new release"), "{err:#}");
    }

    #[test]
    fn keeps_three_releases_and_removes_older_images() {
        let rels = ["r1111111", "r2222222", "r3333333", "r4444444"];
        let docker = FakeDocker::with_releases(&rels);
        let caddy = FakeCaddy::new();
        for r in rels {
            with(&docker, &caddy, None, |t| deploy(t, &app(), r, None)).unwrap();
        }
        assert!(!docker.names().iter().any(|n| n.ends_with("r1111111")));
        assert!(!docker.images.borrow().contains("shop-web:r1111111"));
        assert!(docker.names().iter().any(|n| n.ends_with("r2222222")));
        assert!(docker.images.borrow().contains("shop-web:r2222222"));
    }

    #[test]
    fn rollback_starts_the_previous_release_without_migrating() {
        let docker = FakeDocker::with_releases(&["r1111111", "r2222222"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r2222222", None)
        })
        .unwrap();
        docker.log.borrow_mut().clear();
        let to = with(&docker, &caddy, None, |t| rollback(t, &app(), None)).unwrap();
        assert_eq!(to, "r1111111");
        assert_eq!(
            live_web(&caddy).as_deref(),
            Some("shop-staging-web-r1111111")
        );
        assert!(
            docker
                .log
                .borrow()
                .iter()
                .all(|l| !l.starts_with("migrate") && !l.starts_with("run"))
        );
        assert!(docker.logged("stop shop-staging-web-r2222222"));
    }

    #[test]
    fn rollback_to_a_named_release() {
        let rels = ["r1111111", "r2222222", "r3333333"];
        let docker = FakeDocker::with_releases(&rels);
        let caddy = FakeCaddy::new();
        for r in rels {
            with(&docker, &caddy, None, |t| deploy(t, &app(), r, None)).unwrap();
        }
        let to = with(&docker, &caddy, None, |t| {
            rollback(t, &app(), Some("r1111"))
        })
        .unwrap();
        assert_eq!(to, "r1111111");
        assert_eq!(
            live_web(&caddy).as_deref(),
            Some("shop-staging-web-r1111111")
        );
    }

    #[test]
    fn a_failed_rollback_stops_what_it_started_and_keeps_serving() {
        let docker = FakeDocker::with_releases(&["r1111111", "r2222222"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r2222222", None)
        })
        .unwrap();
        assert!(
            with(&docker, &caddy, Some("r1111111"), |t| rollback(
                t,
                &app(),
                None
            ))
            .is_err()
        );
        assert_eq!(
            live_web(&caddy).as_deref(),
            Some("shop-staging-web-r2222222")
        );
        assert!(docker.names().iter().any(|n| n.ends_with("r1111111")));
        assert!(!docker.running().iter().any(|n| n.ends_with("r1111111")));
    }

    #[test]
    fn rollback_with_nothing_kept_says_so() {
        let docker = FakeDocker::with_releases(&["r1111111"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap();
        let err = with(&docker, &caddy, None, |t| rollback(t, &app(), None)).unwrap_err();
        assert!(format!("{err:#}").contains("no earlier release"), "{err:#}");
    }

    #[test]
    fn status_names_the_live_and_kept_releases() {
        let docker = FakeDocker::with_releases(&["r1111111", "r2222222"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r2222222", None)
        })
        .unwrap();
        let report = with(&docker, &caddy, None, |t| status(t, &app())).unwrap();
        assert!(report.contains("web  live r2222222"), "{report}");
        assert!(report.contains("kept r1111111"), "{report}");
    }

    #[test]
    fn containers_run_from_the_image_id_the_tag_pointed_at() {
        let docker = FakeDocker::with_releases(&["r1111111"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap();
        let web = fake_id("shop-web:r1111111");
        assert!(docker.logged(&format!("image shop-staging-web-r1111111 {web}")));
        let c = docker.containers.borrow()["shop-staging-web-r1111111"]
            .0
            .clone();
        assert_eq!(c.image, web);
        assert_eq!(c.version, "");
    }

    #[test]
    fn a_version_is_kept_with_the_release_and_shown() {
        let docker = FakeDocker::with_releases(&["r1111111", "r2222222"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", Some("api-v1.2.0"))
        })
        .unwrap();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r2222222", Some("api-v1.3.0"))
        })
        .unwrap();
        let report = with(&docker, &caddy, None, |t| status(t, &app())).unwrap();
        let digest = crate::docker::short_digest(&fake_id("shop-web:r2222222"));
        assert!(
            report.contains(&format!("web  live r2222222 api-v1.3.0 {digest}")),
            "{report}"
        );
        assert!(report.contains("kept r1111111 api-v1.2.0"), "{report}");
    }

    #[test]
    fn rollback_to_a_version() {
        let docker = FakeDocker::with_releases(&["r1111111", "r2222222"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", Some("v1.2.0"))
        })
        .unwrap();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r2222222", Some("v1.3.0"))
        })
        .unwrap();
        let to = with(&docker, &caddy, None, |t| {
            rollback(t, &app(), Some("v1.2.0"))
        })
        .unwrap();
        assert_eq!(to, "r1111111");
        let err = with(&docker, &caddy, None, |t| rollback(t, &app(), Some("v1.2"))).unwrap_err();
        assert!(format!("{err:#}").contains("not kept"), "{err:#}");
    }

    #[test]
    fn rollback_to_an_image_digest() {
        let docker = FakeDocker::with_releases(&["r1111111", "r2222222"]);
        let caddy = FakeCaddy::new();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", None)
        })
        .unwrap();
        with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r2222222", None)
        })
        .unwrap();
        let api = fake_id("shop-api:r1111111");
        let to = with(&docker, &caddy, None, |t| rollback(t, &app(), Some(&api))).unwrap();
        assert_eq!(to, "r1111111");
    }

    #[test]
    fn a_version_docker_cannot_label_is_refused_before_anything_starts() {
        let docker = FakeDocker::with_releases(&["r1111111"]);
        let caddy = FakeCaddy::new();
        let err = with(&docker, &caddy, None, |t| {
            deploy(t, &app(), "r1111111", Some("a,b=c"))
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("may only use"), "{err:#}");
        assert!(docker.log.borrow().is_empty());
    }
}
