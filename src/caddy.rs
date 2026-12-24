use crate::http;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub trait Caddy {
    fn servers(&self) -> Result<Value>;
    fn set_servers(&self, servers: &Value) -> Result<()>;
}

/// Caddy drops the odd new connection whenever it reloads its config, so the
/// container a route points at lives in a file that Caddy reads per request.
/// Callers only ever see container addresses; the files stay in this module.
pub struct SocketCaddy {
    /// The directory `deploy/caddy/compose.yml` mounts at `/run/heimdall`.
    pub dir: PathBuf,
}

impl SocketCaddy {
    fn call(&self, method: &str, body: Option<&str>) -> Result<String> {
        let socket = self.dir.join("admin.sock");
        let stream = UnixStream::connect(&socket).with_context(|| {
            format!(
                "could not reach Caddy's admin socket at {}",
                socket.display()
            )
        })?;
        stream.set_read_timeout(Some(Duration::from_secs(15)))?;
        let (status, text) = http::request(
            stream,
            method,
            "localhost",
            "/config/apps/http/servers",
            body,
        )?;
        if !(200..300).contains(&status) {
            bail!("Caddy answered {status} to {method}: {}", text.trim());
        }
        Ok(text)
    }

    fn config(&self) -> Result<Value> {
        let text = self.call("GET", None)?;
        serde_json::from_str(&text).context("Caddy's servers config is not JSON")
    }

    fn upstreams(&self) -> PathBuf {
        self.dir.join("upstreams")
    }
}

impl Caddy for SocketCaddy {
    fn servers(&self) -> Result<Value> {
        let mut servers = self.config()?;
        resolve(&mut servers, &self.upstreams());
        Ok(servers)
    }

    fn set_servers(&self, servers: &Value) -> Result<()> {
        apply(&self.config()?, servers, &self.upstreams(), |config| {
            self.call("PATCH", Some(&config.to_string())).map(|_| ())
        })
    }
}

fn placeholder(id: &str) -> String {
    format!("{{file./run/heimdall/upstreams/{id}}}")
}

fn each_dial(servers: &mut Value, mut f: impl FnMut(&str, &mut Value)) {
    let routes = servers
        .as_object_mut()
        .into_iter()
        .flat_map(|map| map.values_mut())
        .filter_map(|server| server.get_mut("routes")?.as_array_mut())
        .flatten();
    for route in routes {
        let Some(id) = route["@id"].as_str().map(String::from) else {
            continue;
        };
        if let Some(dial) = route.pointer_mut("/handle/0/upstreams/0/dial") {
            f(&id, dial);
        }
    }
}

fn resolve(servers: &mut Value, files: &Path) {
    each_dial(servers, |id, dial| {
        if *dial == placeholder(id)
            && let Ok(address) = std::fs::read_to_string(files.join(id))
        {
            *dial = address.into();
        }
    });
}

/// Point the files at `wanted`, and reload Caddy only if its routes differ too.
fn apply(
    current: &Value,
    wanted: &Value,
    files: &Path,
    reload: impl FnOnce(&Value) -> Result<()>,
) -> Result<()> {
    let mut config = wanted.clone();
    let mut addresses = Vec::new();
    each_dial(&mut config, |id, dial| {
        let file = placeholder(id);
        if let Some(address) = dial.as_str().filter(|a| *a != file) {
            addresses.push((files.join(id), address.to_string()));
            *dial = file.into();
        }
    });
    std::fs::create_dir_all(files).with_context(|| format!("creating {}", files.display()))?;
    let mut replaced = Vec::new();
    let result = addresses
        .iter()
        .try_for_each(|(file, address)| {
            let old = std::fs::read_to_string(file).ok();
            if old.as_ref() != Some(address) {
                write(file, address)?;
                replaced.push((file, old));
            }
            Ok(())
        })
        .and_then(|()| {
            if config == *current {
                Ok(())
            } else {
                reload(&config)
            }
        });
    if result.is_err() {
        for (file, old) in replaced {
            if let Some(old) = old
                && let Err(e) = write(file, &old)
            {
                eprintln!("could not restore {}: {e:#}", file.display());
            }
        }
    }
    result
}

/// Renamed into place, so Caddy never reads half an address.
fn write(file: &Path, address: &str) -> Result<()> {
    let new = file.with_file_name(".new");
    std::fs::write(&new, address)
        .and_then(|()| std::fs::rename(&new, file))
        .with_context(|| format!("writing {}", file.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn files() -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("heimdall-caddy-{}-{n}", std::process::id()))
    }

    fn servers(web: &str, api: &str) -> Value {
        let route = |id: &str, dial: &str| json!({ "@id": id, "handle": [{ "handler": "reverse_proxy", "upstreams": [{ "dial": dial }] }] });
        json!({
            "public": { "listen": [":8080"], "routes": [
                route("shop-web", web),
                { "@id": "heimdall-unknown-host", "handle": [{ "handler": "static_response", "status_code": 404 }] }
            ]},
            "shop-api": { "listen": [":9101"], "routes": [route("shop-api", api)] }
        })
    }

    fn applied(current: &Value, wanted: &Value, files: &Path) -> Option<Value> {
        let sent = RefCell::new(None);
        apply(current, wanted, files, |c| {
            *sent.borrow_mut() = Some(c.clone());
            Ok(())
        })
        .unwrap();
        sent.into_inner()
    }

    #[test]
    fn moves_addresses_out_of_the_config_with_one_reload() {
        let (files, v1) = (files(), servers("web-1:3000", "api-1:3001"));
        let mut config = applied(&v1, &v1, &files).expect("direct addresses need a reload");
        assert_eq!(
            config.pointer("/public/routes/0/handle/0/upstreams/0/dial"),
            Some(&json!("{file./run/heimdall/upstreams/shop-web}"))
        );
        assert!(!config.to_string().contains("api-1"));
        resolve(&mut config, &files);
        assert_eq!(config, v1);
    }

    #[test]
    fn switches_release_without_a_reload() {
        let (files, v1) = (files(), servers("web-1:3000", "api-1:3001"));
        let config = applied(&v1, &v1, &files).unwrap();
        let v2 = servers("web-2:3000", "api-2:3001");
        assert_eq!(applied(&config, &v2, &files), None);
        let mut now = config;
        resolve(&mut now, &files);
        assert_eq!(now, v2);
    }

    #[test]
    fn a_new_route_still_reloads() {
        let (files, v1) = (files(), servers("web-1:3000", "api-1:3001"));
        let config = applied(&v1, &v1, &files).unwrap();
        let mut wanted = v1.clone();
        wanted["shop-api"]["listen"] = json!([":9102"]);
        assert!(applied(&config, &wanted, &files).is_some());
    }

    #[test]
    fn a_refused_reload_puts_the_old_addresses_back() {
        let (files, v1) = (files(), servers("web-1:3000", "api-1:3001"));
        let mut config = applied(&v1, &v1, &files).unwrap();
        let mut wanted = servers("web-2:3000", "api-2:3001");
        wanted["shop-api"]["listen"] = json!([":1"]);
        assert!(apply(&config, &wanted, &files, |_| bail!("refused")).is_err());
        resolve(&mut config, &files);
        assert_eq!(config, v1);
    }

    #[test]
    fn a_missing_file_leaves_the_placeholder_for_the_next_deploy_to_replace() {
        let (files, v1) = (files(), servers("web-1:3000", "api-1:3001"));
        let config = applied(&v1, &v1, &files).unwrap();
        std::fs::remove_file(files.join("shop-web")).unwrap();
        let mut seen = config.clone();
        resolve(&mut seen, &files);
        assert_eq!(applied(&config, &seen, &files), None);
        assert!(!files.join("shop-web").exists());
        assert_eq!(applied(&config, &v1, &files), None);
        let mut now = config;
        resolve(&mut now, &files);
        assert_eq!(now, v1);
    }
}
