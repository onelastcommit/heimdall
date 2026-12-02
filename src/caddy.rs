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
        let stream = UnixStream::connect(&self.socket).with_context(|| {
            format!(
                "could not reach Caddy's admin socket at {}",
                self.socket.display()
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
