use crate::tests::test_service;
use anyhow::Result;
use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use drover_core::config::{Config, ProviderKind, RepoConfig};
use drover_core::DroverService;
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;

const PROXY: &str = "drover.example.com";
const REFUSED: StatusCode = StatusCode::FORBIDDEN;

struct Site {
    home: PathBuf,
    app: Router,
    hooks: Router,
}

impl Drop for Site {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.home));
    }
}

impl Site {
    fn new(label: &str, allowed: &[&str]) -> Result<Self> {
        let home = std::env::temp_dir().join(format!("drover-local-access-{label}-{}", std::process::id()));
        std::fs::create_dir(&home)?;
        let hooked = RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "demo".into(),
            ..RepoConfig::default()
        };
        let svc = DroverService::open(Config {
            state_db: home.join("drover.db"),
            work_dir: home.join("work"),
            allowed_hosts: allowed.iter().map(ToString::to_string).collect(),
            repo: [("demo".to_string(), hooked)].into(),
            ..Config::default()
        })?;
        let state = crate::app_state(Arc::new(svc), None);
        Ok(Self {
            home,
            app: crate::router_with_state(state.clone()),
            hooks: crate::hooks_router_with_state(state),
        })
    }

    async fn send(&self, line: &str, headers: &[(&str, &str)]) -> Result<(StatusCode, String)> {
        Self::send_to(&self.app, line, headers).await
    }

    async fn send_to(app: &Router, line: &str, headers: &[(&str, &str)]) -> Result<(StatusCode, String)> {
        let (method, path) = line.split_once(' ').unwrap_or(("GET", line));
        let mut req = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let resp = app.clone().oneshot(req.body(Body::empty())?).await?;
        let status = resp.status();
        if path.ends_with("/stream") {
            return Ok((status, String::new()));
        }
        let body = to_bytes(resp.into_body(), 1024 * 1024).await?;
        Ok((status, String::from_utf8_lossy(&body).into_owned()))
    }

    async fn status(&self, line: &str, headers: &[(&str, &str)]) -> Result<StatusCode> {
        Ok(self.send(line, headers).await?.0)
    }

    async fn on_both_listeners(&self, line: &str, headers: &[(&str, &str)]) -> Result<[StatusCode; 2]> {
        let (main, _) = Self::send_to(&self.app, line, headers).await?;
        let (hooks, _) = Self::send_to(&self.hooks, line, headers).await?;
        Ok([main, hooks])
    }
}

#[tokio::test]
async fn bug_140_a_name_that_is_not_drovers_own_is_refused_everywhere() -> Result<()> {
    let site = Site::new("rebind", &[PROXY])?;
    for host in [
        "evil.example",
        "evil.example:7780",
        "localhost.evil.example",
        "127.0.0.1.evil.example",
        "drover.example.com.evil.example",
        "sub.drover.example.com",
        "localhost@evil.example",
        "",
    ] {
        for line in [
            "GET /api/v1/status",
            "GET /api/v1/health",
            "GET /api/v1/stream",
            "GET /api/v1/pets",
            "GET /",
            "POST /api/v1/ops/housekeep",
            "DELETE /api/v1/queue/demo/1",
        ] {
            assert_eq!(site.status(line, &[("host", host)]).await?, REFUSED, "{host} {line}");
        }
    }
    let twice = [("host", "localhost"), ("host", "evil.example")];
    assert_eq!(site.status("GET /api/v1/health", &twice).await?, REFUSED);
    let absolute = "GET http://evil.example/api/v1/health";
    assert_eq!(site.status(absolute, &[("host", "localhost")]).await?, REFUSED);
    let (_, said) = site.send("GET /", &[("host", "evil.example")]).await?;
    assert!(
        said.contains("evil.example") && said.contains("allowed_hosts"),
        "{said}"
    );
    Ok(())
}

#[tokio::test]
async fn addresses_localhost_and_allowed_hosts_are_answered_on_any_port() -> Result<()> {
    let site = Site::new("own", &["Drover.Example.com:8443"])?;
    for host in [
        "localhost",
        "LocalHost:7780",
        "127.0.0.1:7780",
        "[::1]:7780",
        "192.0.2.7:7780",
        "drover.example.com",
        "DROVER.example.com:443",
        "drover.example.com.:8443",
    ] {
        for line in ["GET /api/v1/health", "GET /api/v1/stream", "GET /"] {
            assert_eq!(
                site.status(line, &[("host", host)]).await?,
                StatusCode::OK,
                "{host} {line}"
            );
        }
    }
    assert_eq!(site.status("GET /api/v1/health", &[]).await?, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn bug_140_a_page_of_another_site_cannot_change_anything() -> Result<()> {
    let site = Site::new("csrf", &[])?;
    let host = ("host", "localhost:7780");
    for from in [
        ("sec-fetch-site", "cross-site"),
        ("sec-fetch-site", "same-site"),
        ("origin", "https://evil.example"),
        ("origin", "http://localhost:3000"),
        ("origin", "http://localhost:7780.evil.example"),
        ("origin", "null"),
    ] {
        for line in [
            "POST /api/v1/ops/housekeep",
            "POST /api/v1/drive",
            "POST /api/v1/lanes/drv-demo-1-impl/kill",
            "DELETE /api/v1/queue/demo/1",
        ] {
            assert_eq!(site.status(line, &[host, from]).await?, REFUSED, "{from:?} {line}");
        }
        let hook = site.on_both_listeners("POST /api/v1/hooks/demo", &[host, from]).await?;
        assert_eq!(hook, [REFUSED; 2], "{from:?}");
        let health = site.on_both_listeners("GET /api/v1/health", &[host, from]).await?;
        assert_eq!(health, [StatusCode::OK; 2], "{from:?}");
    }
    Ok(())
}

#[tokio::test]
async fn the_cli_the_app_and_drovers_own_pages_can_change_things() -> Result<()> {
    let site = Site::new("clients", &[PROXY, "mini:8080"])?;
    let origin = |of: &'static str| ("origin", of);
    let own_page = ("sec-fetch-site", "same-origin");
    for headers in [
        vec![("host", "127.0.0.1:7780")],
        vec![("host", PROXY), ("user-agent", "ExampleApp/1")],
        vec![("host", "localhost:7780"), origin("http://localhost:7780")],
        vec![("host", PROXY), origin("https://drover.example.com"), own_page],
        vec![("host", PROXY), origin("https://drover.example.com")],
        vec![("host", "127.0.0.1:7780"), origin("https://drover.example.com")],
        vec![("host", "127.0.0.1:7780"), origin("http://mini:8080")],
        vec![
            ("host", "127.0.0.1:7780"),
            origin("https://other.example.com"),
            own_page,
        ],
        vec![("host", "127.0.0.1:7780"), ("sec-fetch-site", "none")],
    ] {
        let status = site.status("POST /api/v1/ops/housekeep", &headers).await?;
        assert_eq!(status, StatusCode::OK, "{headers:?}");
    }
    Ok(())
}

#[tokio::test]
async fn webhooks_and_mcp_work_under_any_host_name() -> Result<()> {
    let site = Site::new("machines", &[])?;
    let host = ("host", "mini.example.com:7780");
    let hook = site.on_both_listeners("POST /api/v1/hooks/demo", &[host]).await?;
    assert_eq!(hook, [StatusCode::OK; 2]);
    let health = site.on_both_listeners("GET /api/v1/health", &[host]).await?;
    assert_eq!(health, [REFUSED; 2]);

    let svc = test_service()?;
    let key = svc.create_agent_key("agent", false)?;
    let (app, _) = crate::build_router_with_ui(svc, None);
    for (token, want) in [(key.as_str(), StatusCode::OK), ("drv_wrong", StatusCode::UNAUTHORIZED)] {
        let req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(host.0, host.1)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#))?;
        assert_eq!(app.clone().oneshot(req).await?.status(), want);
    }
    Ok(())
}
