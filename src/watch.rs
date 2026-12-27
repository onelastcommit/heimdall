use crate::caddy::Caddy;
use crate::docker::Docker;
use crate::probe::Probe;
use crate::routes;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub route: String,
    pub container: String,
    pub exists: bool,
    pub running: bool,
    pub healthy: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Restart(String),
    Alert(String),
}

#[derive(Default)]
struct Tracker {
    failures: u32,
    restarts: Vec<u64>,
    given_up: bool,
}

pub struct Watcher {
    pub failures_before_restart: u32,
    pub max_restarts: usize,
    pub window_secs: u64,
    trackers: BTreeMap<String, Tracker>,
}

impl Watcher {
    pub fn new(failures_before_restart: u32, max_restarts: usize, window_secs: u64) -> Self {
        Watcher {
            failures_before_restart,
            max_restarts,
            window_secs,
            trackers: BTreeMap::new(),
        }
    }

    pub fn tick(&mut self, now: u64, targets: &[Target]) -> Vec<Action> {
        self.trackers
            .retain(|name, _| targets.iter().any(|t| &t.container == name));
        let mut actions = Vec::new();
        let mut seen = BTreeSet::new();
        for t in targets {
            // A service with hosts and an internal_port has two routes to one container.
            if !seen.insert(&t.container) {
                continue;
            }
            let tracker = self.trackers.entry(t.container.clone()).or_default();
            if !t.exists {
                if !tracker.given_up {
                    tracker.given_up = true;
                    actions.push(Action::Alert(format!(
                        "{} routes to {}, which is missing",
                        t.route, t.container
                    )));
                }
                continue;
            }
            if t.running && t.healthy {
                if tracker.given_up {
                    actions.push(Action::Alert(format!(
                        "{} recovered on {}",
                        t.route, t.container
                    )));
                }
                *tracker = Tracker::default();
                continue;
            }
            if tracker.given_up {
                continue;
            }
            tracker.failures += 1;
            if tracker.failures < self.failures_before_restart {
                continue;
            }
            tracker.failures = 0;
            let window = self.window_secs;
            tracker
                .restarts
                .retain(|at| now.saturating_sub(*at) < window);
            if tracker.restarts.len() >= self.max_restarts {
                tracker.given_up = true;
                actions.push(Action::Alert(format!(
                    "{} is still unhealthy after {} restarts in {} minutes, so heimdall stopped restarting {}",
                    t.route,
                    tracker.restarts.len(),
                    window / 60,
                    t.container
                )));
            } else {
                tracker.restarts.push(now);
                actions.push(Action::Restart(t.container.clone()));
            }
        }
        actions
    }
}

pub trait Alert {
    fn send(&self, text: &str) -> Result<()>;
}

/// Telegram refuses a message longer than this many UTF-16 code units.
const TELEGRAM_LIMIT: usize = 4096;

/// The start of `text` that fits in `limit` UTF-16 code units.
fn clip(text: &str, limit: usize) -> &str {
    let mut units = 0;
    for (i, c) in text.char_indices() {
        units += c.len_utf16();
        if units > limit {
            return &text[..i];
        }
    }
    text
}

pub struct Telegram {
    pub token: String,
    pub chat_id: String,
}

impl Alert for Telegram {
    fn send(&self, text: &str) -> Result<()> {
        let config = format!(
            "url = \"https://api.telegram.org/bot{}/sendMessage\"\nsilent\nshow-error\nfail\nmax-time = 15\n",
            self.token
        );
        let mut child = Command::new("curl")
            .args(["--config", "-", "--data-urlencode"])
            .arg(format!("chat_id={}", self.chat_id))
            .args(["--data-urlencode"])
            .arg(format!("text={}", clip(text, TELEGRAM_LIMIT)))
            .args(["-o", "/dev/null"])
            .stdin(Stdio::piped())
            .spawn()
            .context("could not run curl")?;
        child
            .stdin
            .take()
            .context("curl has no stdin")?
            .write_all(config.as_bytes())?;
        let status = child.wait()?;
        if !status.success() {
            bail!("Telegram refused the message ({status})");
        }
        Ok(())
    }
}

pub struct LogOnly;

impl Alert for LogOnly {
    fn send(&self, text: &str) -> Result<()> {
        eprintln!("alert: {text}");
        Ok(())
    }
}

pub fn observe(docker: &dyn Docker, caddy: &dyn Caddy, probe: &dyn Probe) -> Result<Vec<Target>> {
    let servers = caddy.servers()?;
    let containers = docker.list_managed()?;
    let mut targets = Vec::new();
    for (route, container) in routes::live_all(&servers) {
        let info = containers.iter().find(|c| c.name == container);
        let healthy = match info {
            Some(c) if c.running => match (c.port, c.health.as_deref()) {
                (Some(port), Some(path)) => docker
                    .host_port(&c.name, port)
                    .is_ok_and(|host| probe.healthy(host, path)),
                _ => true,
            },
            _ => false,
        };
        targets.push(Target {
            route,
            exists: info.is_some(),
            running: info.is_some_and(|c| c.running),
            healthy,
            container,
        });
    }
    Ok(targets)
}

pub fn run(
    docker: &dyn Docker,
    caddy: &dyn Caddy,
    probe: &dyn Probe,
    alert: &dyn Alert,
    interval: Duration,
) -> ! {
    let mut watcher = Watcher::new(3, 3, 600);
    let started = Instant::now();
    println!("watching every {} s", interval.as_secs());
    loop {
        match observe(docker, caddy, probe) {
            Ok(targets) => {
                for action in watcher.tick(started.elapsed().as_secs(), &targets) {
                    match action {
                        Action::Restart(name) => {
                            println!("restarting {name}");
                            if let Err(e) = docker.restart(&name) {
                                eprintln!("could not restart {name}: {e:#}");
                            }
                        }
                        Action::Alert(text) => {
                            let tail = targets
                                .iter()
                                .find(|t| text.contains(&t.container) && t.exists)
                                .and_then(|t| docker.logs(&t.container, 15).ok())
                                .filter(|l| !l.trim().is_empty() && !text.contains("recovered"))
                                .map(|l| format!("\n\n{}", l.trim_end()))
                                .unwrap_or_default();
                            let text = match docker
                                .list_managed()
                                .ok()
                                .and_then(|l| l.into_iter().find(|c| text.contains(&c.name)))
                            {
                                Some(c) => format!("{text}\n{}", c.describe()),
                                None => text,
                            };
                            println!("alert: {text}");
                            if let Err(e) = alert.send(&format!("heimdall: {text}{tail}")) {
                                eprintln!("could not send the alert: {e:#}");
                            }
                        }
                    }
                }
            }
            Err(e) => eprintln!("could not check: {e:#}"),
        }
        std::thread::sleep(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watcher() -> Watcher {
        Watcher::new(3, 3, 600)
    }

    fn target(healthy: bool) -> Target {
        Target {
            route: "shop-staging-web".into(),
            container: "shop-staging-web-r1".into(),
            exists: true,
            running: true,
            healthy,
        }
    }

    fn restart() -> Action {
        Action::Restart("shop-staging-web-r1".into())
    }

    fn alerts(actions: &[Action]) -> Vec<String> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Alert(t) => Some(t.clone()),
                Action::Restart(_) => None,
            })
            .collect()
    }

    #[test]
    fn a_healthy_container_is_left_alone() {
        let mut w = watcher();
        for now in 0..10 {
            assert!(w.tick(now * 15, &[target(true)]).is_empty());
        }
    }

    #[test]
    fn three_failures_in_a_row_restart_it() {
        let mut w = watcher();
        assert!(w.tick(0, &[target(false)]).is_empty());
        assert!(w.tick(15, &[target(false)]).is_empty());
        assert_eq!(w.tick(30, &[target(false)]), [restart()]);
    }

    #[test]
    fn a_healthy_check_resets_the_count() {
        let mut w = watcher();
        w.tick(0, &[target(false)]);
        w.tick(15, &[target(false)]);
        w.tick(30, &[target(true)]);
        assert!(w.tick(45, &[target(false)]).is_empty());
        assert!(w.tick(60, &[target(false)]).is_empty());
        assert_eq!(w.tick(75, &[target(false)]), [restart()]);
    }

    #[test]
    fn a_stopped_container_counts_as_failing() {
        let mut w = watcher();
        let stopped = Target {
            running: false,
            ..target(true)
        };
        w.tick(0, std::slice::from_ref(&stopped));
        w.tick(15, std::slice::from_ref(&stopped));
        assert_eq!(w.tick(30, &[stopped]), [restart()]);
    }

    #[test]
    fn gives_up_after_three_restarts_in_ten_minutes_and_alerts_once() {
        let mut w = watcher();
        let mut restarts = 0;
        let mut all_alerts = Vec::new();
        for i in 0..20u64 {
            let actions = w.tick(i * 15, &[target(false)]);
            restarts += actions.iter().filter(|a| **a == restart()).count();
            all_alerts.extend(alerts(&actions));
        }
        assert_eq!(restarts, 3);
        assert_eq!(all_alerts.len(), 1, "{all_alerts:?}");
        assert!(
            all_alerts[0].contains("shop-staging-web"),
            "{}",
            all_alerts[0]
        );
    }

    #[test]
    fn restarts_older_than_the_window_do_not_count() {
        let mut w = watcher();
        let mut restarts = 0;
        for i in 0..200u64 {
            let healthy = i % 10 >= 3;
            let actions = w.tick(i * 60, &[target(healthy)]);
            restarts += actions.iter().filter(|a| **a == restart()).count();
            assert!(alerts(&actions).is_empty());
        }
        assert_eq!(restarts, 20);
    }

    #[test]
    fn says_when_it_recovers_after_giving_up() {
        let mut w = watcher();
        for i in 0..20u64 {
            w.tick(i * 15, &[target(false)]);
        }
        let back = w.tick(400, &[target(true)]);
        assert_eq!(alerts(&back).len(), 1);
        assert!(alerts(&back)[0].contains("recovered"), "{back:?}");
        assert!(w.tick(415, &[target(true)]).is_empty());
    }

    #[test]
    fn a_route_to_a_missing_container_alerts_once_and_never_restarts() {
        let mut w = watcher();
        let missing = Target {
            exists: false,
            running: false,
            healthy: false,
            ..target(false)
        };
        let first = w.tick(0, std::slice::from_ref(&missing));
        assert_eq!(alerts(&first).len(), 1);
        assert!(alerts(&first)[0].contains("missing"), "{first:?}");
        for i in 1..10u64 {
            assert!(w.tick(i * 15, std::slice::from_ref(&missing)).is_empty());
        }
    }

    #[test]
    fn two_routes_to_one_container_count_each_failure_once() {
        let mut w = watcher();
        let both = [
            target(false),
            Target {
                route: "shop-staging-web-internal".into(),
                ..target(false)
            },
        ];
        assert!(w.tick(0, &both).is_empty());
        assert!(w.tick(15, &both).is_empty());
        assert_eq!(w.tick(30, &both), [restart()]);
        assert!(w.tick(45, &both).is_empty());
    }

    #[test]
    fn clips_a_message_to_what_telegram_accepts() {
        assert_eq!(clip("short", 4096), "short");
        assert_eq!(clip(&"a".repeat(5000), 4096).len(), 4096);
        // An emoji is two UTF-16 code units and must not be cut in half.
        assert_eq!(clip("ab😀cd", 3), "ab");
        assert_eq!(clip("ab😀cd", 4), "ab😀");
    }

    #[test]
    fn a_new_release_starts_with_a_clean_slate() {
        let mut w = watcher();
        w.tick(0, &[target(false)]);
        w.tick(15, &[target(false)]);
        let next = Target {
            container: "shop-staging-web-r2".into(),
            ..target(false)
        };
        assert!(w.tick(30, std::slice::from_ref(&next)).is_empty());
        assert!(w.tick(45, std::slice::from_ref(&next)).is_empty());
        assert_eq!(
            w.tick(60, &[next]),
            [Action::Restart("shop-staging-web-r2".into())]
        );
    }
}
