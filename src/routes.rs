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

const UNKNOWN_HOST: &str = "heimdall-unknown-host";

fn keep_404_last(servers: &mut Value) {
    if let Some(routes) = servers
        .pointer_mut("/public/routes")
        .and_then(Value::as_array_mut)
    {
        routes.retain(|r| r["@id"] != UNKNOWN_HOST);
        routes.push(json!({
            "@id": UNKNOWN_HOST,
            "handle": [{ "handler": "static_response", "status_code": 404 }]
        }));
    }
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
                .any(|(name, srv)| {
                    name != &id
                        && srv["listen"]
                            .as_array()
                            .is_some_and(|l| l.iter().any(|x| x == &listen))
                });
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
    keep_404_last(servers);
    Ok(())
}

fn container_of(r: &Value) -> Option<String> {
    let dial = r.pointer("/handle/0/upstreams/0/dial")?.as_str()?;
    Some(
        dial.rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(dial)
            .to_string(),
    )
}

pub fn live_all(servers: &Value) -> Vec<(String, String)> {
    let Some(map) = servers.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, server) in map {
        let Some(routes) = server["routes"].as_array() else {
            continue;
        };
        for r in routes {
            let Some(id) = r["@id"].as_str() else {
                continue;
            };
            if id == UNKNOWN_HOST || (name != "public" && id != name) {
                continue;
            }
            if let Some(container) = container_of(r) {
                out.push((id.to_string(), container));
            }
        }
    }
    out
}

pub fn live(servers: &Value, d: &Deployment, service: &str) -> Option<String> {
    let id = d.route_id(service);
    let public = servers
        .pointer("/public/routes")
        .and_then(Value::as_array)
        .and_then(|routes| routes.iter().find(|r| r["@id"] == id));
    if let Some(r) = public {
        return container_of(r);
    }
    container_of(servers.get(&id)?.pointer("/routes/0")?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Format, parse};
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

    fn app() -> Deployment {
        parse(APP, Format::Toml, "production", Path::new("/")).unwrap()
    }

    fn empty() -> Value {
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
        let d = app();
        let mut s = empty();
        point(&mut s, &d, &ups("aaaaaaaa")).unwrap();
        let route = &s["public"]["routes"][0];
        assert_eq!(route["@id"], "shop-production-web");
        assert_eq!(
            route["match"][0]["host"],
            json!(["shop.example", "www.shop.example"])
        );
        assert_eq!(
            route["handle"][0]["upstreams"][0]["dial"],
            "shop-production-web-aaaaaaaa:3000"
        );
        assert_eq!(s["shop-production-api"]["listen"], json!([":9101"]));
        assert_eq!(
            live(&s, &d, "web").as_deref(),
            Some("shop-production-web-aaaaaaaa")
        );
        assert_eq!(
            live(&s, &d, "api").as_deref(),
            Some("shop-production-api-aaaaaaaa")
        );
    }

    #[test]
    fn replaces_routes_in_place_and_leaves_other_apps_alone() {
        let d = app();
        let mut s = empty();
        s["public"]["routes"] = json!([{ "@id": "other-production-web", "handle": [] }]);
        point(&mut s, &d, &ups("aaaaaaaa")).unwrap();
        point(&mut s, &d, &ups("bbbbbbbb")).unwrap();
        let routes = s["public"]["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 3);
        assert_eq!(routes[0]["@id"], "other-production-web");
        assert_eq!(
            live(&s, &d, "web").as_deref(),
            Some("shop-production-web-bbbbbbbb")
        );
    }

    #[test]
    fn refuses_an_internal_port_another_server_holds() {
        let d = app();
        let mut s = empty();
        s["other-production-api"] = json!({ "listen": [":9101"], "routes": [] });
        let err = format!("{:#}", point(&mut s, &d, &ups("aaaaaaaa")).unwrap_err());
        assert!(err.contains("9101"), "{err}");
    }

    #[test]
    fn refuses_when_there_is_no_public_server() {
        let d = app();
        let mut s = json!({});
        assert!(point(&mut s, &d, &ups("aaaaaaaa")).is_err());
    }

    #[test]
    fn unknown_hosts_get_a_404_route_that_stays_last() {
        let d = app();
        let mut s = empty();
        s["public"]["routes"] = json!([{ "@id": "other-production-web", "handle": [] }]);
        point(&mut s, &d, &ups("aaaaaaaa")).unwrap();
        point(&mut s, &d, &ups("bbbbbbbb")).unwrap();
        let routes = s["public"]["routes"].as_array().unwrap();
        let ids: Vec<_> = routes.iter().map(|r| r["@id"].as_str().unwrap()).collect();
        assert_eq!(
            ids,
            [
                "other-production-web",
                "shop-production-web",
                "heimdall-unknown-host"
            ]
        );
        assert_eq!(routes[2]["handle"][0]["status_code"], 404);
        assert!(routes[2].get("match").is_none());
    }

    #[test]
    fn lists_every_live_route_for_the_watcher() {
        let d = app();
        let mut s = empty();
        s["public"]["routes"] = json!([{ "@id": "other-production-web", "handle": [{ "upstreams": [{ "dial": "other-web-x:80" }] }] }]);
        point(&mut s, &d, &ups("aaaaaaaa")).unwrap();
        let mut all = live_all(&s);
        all.sort();
        assert_eq!(
            all,
            [
                (
                    "other-production-web".to_string(),
                    "other-web-x".to_string()
                ),
                (
                    "shop-production-api".to_string(),
                    "shop-production-api-aaaaaaaa".to_string()
                ),
                (
                    "shop-production-web".to_string(),
                    "shop-production-web-aaaaaaaa".to_string()
                ),
            ]
        );
    }

    #[test]
    fn knows_nothing_is_live_before_the_first_deploy() {
        assert_eq!(live(&empty(), &app(), "web"), None);
        assert_eq!(live(&empty(), &app(), "api"), None);
    }
}
