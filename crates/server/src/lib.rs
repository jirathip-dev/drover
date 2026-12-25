#![allow(clippy::print_stderr, reason = "daemon prints listening address to stderr")]

pub mod api;
mod kick;
pub mod mcp;
mod pets;
pub mod ui;

use anyhow::Result;
use api::AppState;
use axum::Router;
use drover_core::DroverService;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

pub fn build_router(service: Arc<DroverService>) -> (Router, broadcast::Sender<()>) {
    build_router_with_ui(service, None)
}

pub fn build_router_with_ui(
    service: Arc<DroverService>,
    ui_dir: Option<std::path::PathBuf>,
) -> (Router, broadcast::Sender<()>) {
    let state = app_state(service, ui_dir);
    let events_tx = state.events_tx.clone();
    (router_with_state(state), events_tx)
}

fn app_state(service: Arc<DroverService>, ui_dir: Option<std::path::PathBuf>) -> AppState {
    let (events_tx, _) = broadcast::channel(64);
    AppState {
        service,
        events_tx,
        ui_dir,
        kicks: Arc::new(kick::Kicks::default()),
        job_watch_poll: api::DEFAULT_JOB_WATCH_POLL,
    }
}

fn router_with_state(state: AppState) -> Router {
    Router::new()
        .merge(api::router())
        .merge(mcp::router())
        .merge(pets::router())
        .merge(ui::router())
        .with_state(state)
}

pub(crate) fn hooks_router_with_state(state: AppState) -> Router {
    api::hooks_only_router().with_state(state)
}

pub async fn serve_with_hooks(
    service: Arc<DroverService>,
    bind: &str,
    hooks_bind: Option<&str>,
    drive_interval_secs: u64,
    ui_dir: Option<std::path::PathBuf>,
) -> Result<()> {
    let state = app_state(Arc::clone(&service), ui_dir);
    let hooks_state = state.clone();
    let (events_tx, kicks) = (state.events_tx.clone(), Arc::clone(&state.kicks));
    let router = router_with_state(state);
    let cfg = service.config_snapshot()?;

    if drive_interval_secs > 0 {
        let k = Arc::clone(&kicks);
        service.set_kick_hook(Arc::new(move |repo, _reason| k.kick(repo)));
        kick::spawn_shed_follower(cfg.shed_socket.clone(), Arc::clone(&kicks), Duration::from_secs(5));
    }
    tokio::spawn(kick::drive_loop(
        Arc::clone(&service),
        kicks,
        events_tx.clone(),
        (drive_interval_secs > 0).then(|| Duration::from_secs(drive_interval_secs)),
        Duration::from_millis(cfg.kick_debounce_ms),
    ));

    if drive_interval_secs > 0 {
        spawn_daemon_timers(&service, &events_tx, &cfg);
    }
    if let Some(hb) = hooks_bind {
        spawn_hooks_listener(hb, hooks_state).await?;
    }
    let addr: SocketAddr = bind.parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let addr = listener.local_addr()?;
    let own = Arc::clone(&service);
    match tokio::task::spawn_blocking(move || own.announce_server(addr)).await? {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("another drover server already serves this config; pauses over stdio MCP go to that one");
        }
        Err(err) => eprintln!("other drover processes cannot find this server: {err:#}"),
    }
    eprintln!("drover listening on http://{addr}");
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal(service))
        .await?;
    Ok(())
}

async fn spawn_hooks_listener(hooks_bind: &str, hooks_state: AppState) -> Result<()> {
    let hooks_addr: SocketAddr = hooks_bind.parse()?;
    let hooks_listener = tokio::net::TcpListener::bind(hooks_addr).await?;
    eprintln!("drover hooks-only listener on http://{hooks_addr}");
    let hooks_app = hooks_router_with_state(hooks_state);
    tokio::spawn(async move {
        if let Err(err) = axum::serve(hooks_listener, hooks_app).await {
            eprintln!("drover hooks listener exited: {err}");
        }
    });
    Ok(())
}

fn spawn_daemon_timers(
    service: &Arc<DroverService>,
    events_tx: &broadcast::Sender<()>,
    cfg: &drover_core::config::Config,
) {
    if cfg
        .repo
        .values()
        .any(|repo| repo.outbound_ci.as_ref().is_some_and(|route| route.enabled))
    {
        spawn_periodic(service, events_tx, Duration::from_mins(1), Some("outbound CI"), |s| {
            if s.deliver_outbound_ci().is_err() {
                eprintln!("outbound CI did not finish, inspect delivery events");
            }
        });
    }
    if cfg.self_update.auto {
        match std::env::current_exe().and_then(|exe| exe.canonicalize()) {
            Ok(exe) => spawn_self_update(service, events_tx, Duration::from_secs(cfg.self_update.check_secs), exe),
            Err(e) => eprintln!("drover cannot update itself, its own path is unknown: {e}"),
        }
    }
    if cfg.mirror_push_secs > 0 {
        spawn_periodic(
            service,
            events_tx,
            Duration::from_secs(cfg.mirror_push_secs),
            None,
            |s| {
                drop(s.sync_mirrors(None, "daemon"));
            },
        );
    }
    if cfg.mirror_watch_secs > 0 {
        spawn_periodic(
            service,
            events_tx,
            Duration::from_secs(cfg.mirror_watch_secs),
            Some("mirror watch"),
            |s| match s.watch_mirrors(None, "daemon") {
                Ok(reports) => {
                    for r in reports.iter().filter(|r| r.status == "error") {
                        eprintln!(
                            "mirror watch {} {} {} {}: {}",
                            r.repo, r.mirror, r.kind, r.target, r.detail
                        );
                    }
                }
                Err(e) => eprintln!("mirror watch pass failed: {e:#}"),
            },
        );
    }
    spawn_periodic(service, events_tx, Duration::from_mins(5), Some("housekeeping"), |s| {
        if let Err(e) = s.housekeep_if_due() {
            eprintln!("housekeeping pass failed: {e:#}");
        }
    });
    spawn_periodic(service, events_tx, Duration::from_mins(15), None, |s| {
        drop(s.run_due_non_ratchet_jobs(false, None, "daemon"));
    });
    spawn_periodic(service, events_tx, Duration::from_mins(15), None, |s| {
        drop(s.run_due_ratchet_jobs_if_idle(false, None, "daemon"));
    });
}

fn spawn_self_update(
    service: &Arc<DroverService>,
    events_tx: &broadcast::Sender<()>,
    every: Duration,
    exe: std::path::PathBuf,
) {
    let (svc, tx, exe) = (Arc::clone(service), events_tx.clone(), Arc::new(exe));
    tokio::spawn(async move {
        let mut pause = every;
        loop {
            tokio::time::sleep(pause).await;
            let (s, exe) = (Arc::clone(&svc), Arc::clone(&exe));
            match tokio::task::spawn_blocking(move || s.self_update_pass(&exe)).await {
                Ok(pass) => {
                    pause = pass.next;
                    if pass.changed {
                        drop(tx.send(()));
                    }
                }
                Err(e) => {
                    eprintln!("self-update pass panicked: {e}");
                    pause = every;
                }
            }
        }
    });
}

async fn shutdown_signal(service: Arc<DroverService>) {
    wait_for_shutdown().await;
    drop(
        tokio::task::spawn_blocking(move || {
            service.drain_check_worker();
            service.drain_apns();
            service.drain_webhooks();
        })
        .await,
    );
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = term.recv() => return,
            _ = tokio::signal::ctrl_c() => return,
        }
    }
    drop(tokio::signal::ctrl_c().await);
}

fn spawn_periodic(
    service: &Arc<DroverService>,
    events_tx: &broadcast::Sender<()>,
    period: Duration,
    panic_label: Option<&'static str>,
    work: fn(&Arc<DroverService>),
) {
    let (svc, tx) = (Arc::clone(service), events_tx.clone());
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        loop {
            interval.tick().await;
            let s = Arc::clone(&svc);
            if let Err(e) = tokio::task::spawn_blocking(move || work(&s)).await {
                if let Some(label) = panic_label {
                    eprintln!("{label} pass panicked: {e}");
                }
            }
            drop(tx.send(()));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use drover_core::config::{Config, ProviderKind, RepoConfig};
    use drover_core::db::Store;
    use drover_core::drive::WorktreeManager;
    use drover_core::host::fake::FakeHost;
    use drover_core::host::RepoHost;
    use drover_core::shed::FakeLaneRunner;
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use tower::ServiceExt;

    struct NoopWorktree;
    impl WorktreeManager for NoopWorktree {
        fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<PathBuf> {
            Ok(PathBuf::from("/tmp/noop"))
        }
        fn run_checks(
            &self,
            _: &std::path::Path,
            _: &str,
            _: &std::collections::BTreeMap<String, String>,
        ) -> Result<(bool, String)> {
            Ok((true, "ok".into()))
        }
        fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
            Ok(PathBuf::from("/tmp/noop"))
        }
    }

    fn test_service() -> Result<Arc<DroverService>> {
        let mut cfg = Config::default();
        cfg.repo.insert(
            "demo".into(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "example/demo".into(),
                check_cmd: Some("cargo test".into()),
                max_in_flight: 2,
                ..RepoConfig::default()
            },
        );
        let store = Store::open_memory()?;
        let fake_host = FakeHost::new();
        let host_factory =
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(fake_host.clone())) });
        Ok(Arc::new(DroverService::with_components(
            cfg,
            store,
            Arc::new(FakeLaneRunner::new()),
            Arc::new(NoopWorktree),
            host_factory,
        )))
    }

    fn test_hook_state(cfg: Config) -> Result<(AppState, Arc<kick::Kicks>)> {
        let fake_host = FakeHost::new();
        let svc = Arc::new(DroverService::with_components(
            cfg,
            Store::open_memory()?,
            Arc::new(FakeLaneRunner::new()),
            Arc::new(NoopWorktree),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(fake_host.clone())) }),
        ));
        let state = app_state(svc, None);
        let kicks = Arc::clone(&state.kicks);
        Ok((state, kicks))
    }

    #[tokio::test]
    async fn anvil_webhook_kicks_its_repo_and_checks_the_signature() -> Result<()> {
        let mut cfg = Config::default();
        for (name, secret) in [("demo", None), ("signed", Some("s3cret".to_string()))] {
            cfg.repo.insert(
                name.into(),
                RepoConfig {
                    provider: ProviderKind::Anvil,
                    slug: name.into(),
                    hook_secret: secret,
                    ..RepoConfig::default()
                },
            );
        }
        let (state, kicks) = test_hook_state(cfg)?;
        let app = router_with_state(state);
        let body = r#"{"event":"pr.opened","repo":"signed"}"#;
        let post = |repo: &str, sig: Option<String>| -> Result<Request<Body>> {
            let mut req = Request::builder()
                .method("POST")
                .uri(format!("/api/v1/hooks/{repo}"))
                .header("X-Anvil-Event", "pr.opened");
            if let Some(sig) = sig {
                req = req.header("X-Anvil-Signature-256", sig);
            }
            Ok(req.body(Body::from(body))?)
        };
        let good = format!(
            "sha256={}",
            drover_core::webhook::hmac_sha256_hex(b"s3cret", body.as_bytes())
        );
        let cases = [
            ("demo", None, StatusCode::OK),
            ("nope", None, StatusCode::NOT_FOUND),
            ("signed", None, StatusCode::UNAUTHORIZED),
            ("signed", Some("sha256=00".to_string()), StatusCode::UNAUTHORIZED),
            ("signed", Some(good), StatusCode::OK),
        ];
        for (repo, sig, want) in cases {
            let resp = app.clone().oneshot(post(repo, sig)?).await?;
            assert_eq!(resp.status(), want, "{repo}");
        }
        assert_eq!(
            kicks.take(),
            Some(kick::Target::Repos(["demo", "signed"].map(String::from).into()))
        );
        Ok(())
    }

    fn remote_hook_config() -> Config {
        let mut cfg = Config::default();
        for (name, provider, slug, secret) in [
            ("gh-signed", ProviderKind::Github, "o/r", Some("gh-secret")),
            ("gh-unsigned", ProviderKind::Github, "o/r2", None),
            ("az-signed", ProviderKind::Azure, "org/proj/repo", Some("az-secret")),
        ] {
            cfg.repo.insert(
                name.into(),
                RepoConfig {
                    provider,
                    slug: slug.into(),
                    hook_secret: secret.map(String::from),
                    ..RepoConfig::default()
                },
            );
        }
        cfg
    }

    async fn send_hook(app: &Router, uri: &str, headers: &[(&str, &str)], body: &str) -> Result<StatusCode> {
        let mut req = Request::builder().method("POST").uri(uri);
        for &(k, v) in headers {
            req = req.header(k, v);
        }
        let resp = app.clone().oneshot(req.body(Body::from(body.to_string()))?).await?;
        Ok(resp.status())
    }

    #[tokio::test]
    async fn remote_webhooks_require_secrets_and_hooks_only_router_blocks_admin_api() -> Result<()> {
        let (state, kicks) = test_hook_state(remote_hook_config())?;
        let app = hooks_router_with_state(state);

        let admin = app
            .clone()
            .oneshot(Request::builder().uri("/api/v1/status").body(Body::empty())?)
            .await?;
        assert_eq!(admin.status(), StatusCode::NOT_FOUND);
        let health = app
            .clone()
            .oneshot(Request::builder().uri("/api/v1/health").body(Body::empty())?)
            .await?;
        assert_eq!(health.status(), StatusCode::OK);

        let body = r#"{"action":"completed"}"#;
        let gh_sig = format!(
            "sha256={}",
            drover_core::webhook::hmac_sha256_hex(b"gh-secret", body.as_bytes())
        );
        assert_eq!(
            send_hook(&app, "/api/v1/hooks/gh-unsigned", &[], body).await?,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send_hook(
                &app,
                "/api/v1/hooks/gh-signed",
                &[("X-GitHub-Event", "check_suite"), ("X-Hub-Signature-256", &gh_sig)],
                body
            )
            .await?,
            StatusCode::OK
        );
        assert_eq!(
            send_hook(
                &app,
                "/api/v1/hooks/az-signed",
                &[("X-Drover-Webhook-Secret", "wrong")],
                body
            )
            .await?,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send_hook(
                &app,
                "/api/v1/hooks/az-signed",
                &[("X-Drover-Webhook-Secret", "az-secret")],
                body
            )
            .await?,
            StatusCode::OK
        );
        assert_eq!(
            kicks.take(),
            Some(kick::Target::Repos(["az-signed", "gh-signed"].map(String::from).into()))
        );
        Ok(())
    }

    #[tokio::test]
    async fn api_serves_ui_and_fleet_wide_asks() -> Result<()> {
        let svc = test_service()?;
        let _ = svc.create_ask(
            "demo",
            None,
            "fleet",
            "Should we merge queue wave A?",
            &["yes".into(), "no".into()],
            "agent",
        )?;
        let (app, _) = build_router(svc);

        let resp = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty())?)
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .oneshot(Request::builder().uri("/api/v1/asks").body(Body::empty())?)
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64).await?;
        let asks: Value = serde_json::from_slice(&bytes)?;
        let arr = asks.as_array().ok_or_else(|| anyhow::anyhow!("expected array"))?;
        assert_eq!(arr.len(), 1);
        assert_eq!(
            arr.first().and_then(|v| v.get("kind")).and_then(Value::as_str),
            Some("fleet")
        );
        assert!(arr.first().and_then(|v| v.get("issue")).is_some_and(Value::is_null));
        Ok(())
    }

    #[tokio::test]
    async fn http_and_mcp_give_the_same_needs_you_answer_and_a_change_ticks_the_stream() -> Result<()> {
        let lanes = FakeLaneRunner::new();
        let mut cfg = Config::default();
        cfg.repo.insert(
            "demo".into(),
            RepoConfig {
                provider: ProviderKind::Anvil,
                slug: "demo".into(),
                mirror: serde_json::from_value(json!([{ "remote_url": "https://github.com/o/r", "branch": "main" }]))?,
                ..RepoConfig::default()
            },
        );
        let host = FakeHost::new();
        let issue = host.create_issue("Quiet", "AC: done", &[])?.number;
        let svc = Arc::new(DroverService::with_components(
            cfg,
            Store::open_memory()?,
            Arc::new(lanes.clone()),
            Arc::new(NoopWorktree),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
        ));
        let (app, events_tx) = build_router(Arc::clone(&svc));
        let mut ticks = events_tx.subscribe();
        let (code, clear) = call(&app, "GET", "/api/v1/needs-you", None).await?;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(clear, json!({ "ok": true, "items": [], "unreadable": [] }));
        assert!(ticks.try_recv().is_err(), "reading changes nothing");

        svc.queue_add("demo", issue, "test")?;
        svc.drive_now(None, "test")?;
        svc.drive_now(None, "test")?;
        svc.backdate_lane_progress_for_test("drv-demo-1-impl", 9 * 3600)?;
        for _ in 0..3 {
            let failure = json!({ "remote_url": "https://github.com/o/r", "branch": "main", "error": "no route" });
            svc.append_event("demo", None, "mirror-failed", "daemon", &failure)?;
        }
        let body = json!({ "repo": "demo", "question": "Go?", "options": ["yes"] });
        let (code, _) = call(&app, "POST", "/api/v1/asks", Some(body)).await?;
        assert_eq!(code, StatusCode::OK);
        ticks.try_recv()?;

        let (_, http) = call(&app, "GET", "/api/v1/needs-you", None).await?;
        let kinds: Vec<&str> = http
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|i| i.get("kind").and_then(Value::as_str))
            .collect();
        assert_eq!(kinds, ["ask", "stuck-lane", "mirror"], "{http}");
        let req = serde_json::from_value(json!({
            "id": 1, "method": "tools/call", "params": { "name": "drover_needs_you", "arguments": {} }
        }))?;
        let answer = json!(mcp::handle_request(&svc, &mcp::Caller::full("mcp:agent"), &req));
        let text = answer.pointer("/result/content/0/text").and_then(Value::as_str);
        let mcp: Value = serde_json::from_str(text.unwrap_or_default())?;
        assert_eq!(mcp, http);
        assert_eq!(json!(svc.needs_you()?), http);
        Ok(())
    }

    #[tokio::test]
    async fn ask_images_are_listed_and_served_by_name_only() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drover-ask-images-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(dir.join("docs/design"))?;
        let png = dir.join("docs/design/home.png");
        std::fs::write(&png, b"\x89PNG home")?;
        std::fs::write(dir.join("secret.png"), b"not attached")?;
        let svc = test_service()?;
        let images = vec![png.to_string_lossy().into_owned()];
        let (ask, _) = svc.with_store_ro(|s| {
            s.open_stage_approval_ask(
                "demo",
                3,
                drover_core::flow::PreImplStage::Design,
                "Approve?",
                &images,
                "drive",
            )
        })??;
        let (app, _) = build_router(svc);
        let get = |uri: String| Request::builder().uri(uri).body(Body::empty());

        let resp = app
            .clone()
            .oneshot(get(format!("/api/v1/asks/{}/images/home.png", ask.id))?)
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("content-type").and_then(|v| v.to_str().ok()),
            Some("image/png")
        );
        let bytes = axum::body::to_bytes(resp.into_body(), 1024).await?;
        assert_eq!(&bytes[..], b"\x89PNG home");

        for uri in [
            format!("/api/v1/asks/{}/images/secret.png", ask.id),
            format!("/api/v1/asks/{}/images/..%2F..%2Fsecret.png", ask.id),
            format!("/api/v1/asks/{}/images/%2E%2E", ask.id),
            "/api/v1/asks/q999/images/home.png".to_string(),
        ] {
            let resp = app.clone().oneshot(get(uri.clone())?).await?;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        }

        for uri in ["/api/v1/asks", "/api/v1/status"] {
            let resp = app.clone().oneshot(get(uri.to_string())?).await?;
            let v: Value = serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 1024 * 64).await?)?;
            let asks = if uri.ends_with("asks") {
                Some(&v)
            } else {
                v.get("open_asks")
            };
            let first = asks.and_then(|a| a.get(0)).and_then(|a| a.get("images"));
            assert_eq!(first, Some(&serde_json::json!(images)), "{uri}");
        }
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[tokio::test]
    async fn ui_serves_root_pwa_manifest_and_icons_from_ui_dir() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drover-pwa-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let files = [
            ("manifest.webmanifest", "application/manifest+json; charset=utf-8"),
            ("icon-180.png", "image/png"),
            ("icon-192.png", "image/png"),
            ("icon-512.png", "image/png"),
            ("favicon.ico", "image/x-icon"),
        ];
        for (name, _) in files {
            std::fs::write(dir.join(name), format!("bytes:{name}"))?;
        }
        let (app, _) = build_router_with_ui(test_service()?, Some(dir.clone()));
        for (name, ctype) in files {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(format!("/{name}")).body(Body::empty())?)
                .await?;
            assert_eq!(resp.status(), StatusCode::OK, "{name}");
            let got = resp.headers().get("content-type").and_then(|v| v.to_str().ok());
            assert_eq!(got, Some(ctype), "{name}");
            let bytes = axum::body::to_bytes(resp.into_body(), 1024).await?;
            assert_eq!(bytes.as_ref(), format!("bytes:{name}").as_bytes());
        }
        std::fs::remove_dir_all(&dir)?;

        let (bare, _) = build_router(test_service()?);
        let resp = bare
            .oneshot(Request::builder().uri("/manifest.webmanifest").body(Body::empty())?)
            .await?;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        Ok(())
    }

    #[tokio::test]
    async fn mcp_http_enforces_bearer_key_and_dispatches_tools() -> Result<()> {
        let svc = test_service()?;
        let token = svc.create_agent_key("t3-code", false)?;
        let (app, _) = build_router(Arc::clone(&svc));

        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "drover_status", "arguments": {} }
        });

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))?,
            )
            .await?;
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let authed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(payload.to_string()))?,
            )
            .await?;
        assert_eq!(authed.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(authed.into_body(), 1024 * 64).await?;
        let body: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(body.pointer("/result/isError").and_then(Value::as_bool), Some(false));

        assert!(svc.revoke_agent_key("t3-code")?);
        let revoked = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(payload.to_string()))?,
            )
            .await?;
        assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);
        Ok(())
    }

    async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> Result<(StatusCode, Value)> {
        let mut req = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let resp = app.clone().oneshot(req.body(body)?).await?;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64).await?;
        Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
    }

    #[tokio::test]
    async fn events_endpoint_pages_by_before_seq_and_filters_kinds() -> Result<()> {
        let svc = test_service()?;
        for kind in ["merged", "review-verdict", "lane-ended", "verify-verdict", "merged"] {
            svc.append_event("demo", Some(1), kind, "test", &json!({}))?;
        }
        let (app, _) = build_router(Arc::clone(&svc));
        let seqs_kinds = |v: &Value| -> Vec<(i64, String)> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| Some((e.get("seq")?.as_i64()?, e.get("kind")?.as_str()?.to_string())))
                .collect()
        };

        let (code, all) = call(&app, "GET", "/api/v1/events?repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{all}");
        let all = seqs_kinds(&all);
        assert_eq!(all.len(), 5);
        assert!(all.windows(2).all(|w| matches!(w, [a, b] if a.0 > b.0)), "{all:?}");

        let newest = all.first().map_or(0, |e| e.0);
        let (_, page) = call(
            &app,
            "GET",
            &format!("/api/v1/events?repo=demo&limit=2&before_seq={newest}"),
            None,
        )
        .await?;
        assert_eq!(seqs_kinds(&page), all.get(1..3).unwrap_or_default());

        let (_, verdicts) = call(
            &app,
            "GET",
            "/api/v1/events?kind=review-verdict,%20verify-verdict",
            None,
        )
        .await?;
        let kinds: Vec<String> = seqs_kinds(&verdicts).into_iter().map(|e| e.1).collect();
        assert_eq!(kinds, ["verify-verdict", "review-verdict"]);

        let (_, merged) = call(
            &app,
            "GET",
            &format!("/api/v1/events?kind=merged&before_seq={newest}"),
            None,
        )
        .await?;
        assert_eq!(seqs_kinds(&merged), all.get(4..).unwrap_or_default());
        Ok(())
    }

    #[tokio::test]
    async fn events_endpoint_defaults_to_150_events() -> Result<()> {
        let svc = test_service()?;
        for _ in 0..160 {
            svc.append_event("demo", Some(1), "merged", "test", &json!({}))?;
        }
        let (app, _) = build_router(Arc::clone(&svc));
        let (code, v) = call(&app, "GET", "/api/v1/events", None).await?;
        assert_eq!(code, StatusCode::OK, "{v}");
        assert_eq!(v.as_array().map_or(0, Vec::len), 150);
        Ok(())
    }

    const APNS: [&str; 2] = ["/api/v1/push/apns", "/api/v1/push/apns/activity"];

    async fn post_status(app: &Router, path: &str, body: &Value) -> Result<(StatusCode, String)> {
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))?;
        let resp = app.clone().oneshot(request).await?;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 4096).await?;
        Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
    }

    #[tokio::test]
    async fn apns_endpoints_register_and_remove_tokens() -> Result<()> {
        let (app, _) = build_router(test_service()?);
        let [alerts, activity] = APNS;
        let token = "ab".repeat(32);
        for (path, body) in [
            (
                alerts,
                json!({ "token": token, "env": "sandbox", "device_id": "phone" }),
            ),
            (
                activity,
                json!({ "token": "cd".repeat(80), "env": "production", "kind": "start" }),
            ),
            (
                activity,
                json!({ "token": token, "env": "production", "kind": "update", "activity_id": "A1", "pinned": true }),
            ),
        ] {
            let (status, said) = post_status(&app, path, &body).await?;
            assert_eq!(status, StatusCode::OK, "{said}");
            let said: Value = serde_json::from_str(&said)?;
            assert_eq!(said, json!({ "registered": true, "enabled": false }));
        }
        for (path, body, removed) in [
            (activity, json!({ "activity_id": "A1" }), true),
            (activity, json!({ "activity_id": "A1" }), false),
            (alerts, json!({ "device_id": "phone" }), true),
            (alerts, json!({ "token": token }), false),
        ] {
            let (code, got) = call(&app, "DELETE", path, Some(body.clone())).await?;
            assert_eq!(code, StatusCode::OK, "{got}");
            assert_eq!(got, json!({ "removed": removed }), "{path} {body}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn apns_endpoints_refuse_malformed_requests() -> Result<()> {
        let (app, _) = build_router(test_service()?);
        let [alerts, activity] = APNS;
        let token = "ab".repeat(32);
        let (bad, unknown) = (StatusCode::BAD_REQUEST, StatusCode::UNPROCESSABLE_ENTITY);
        for (path, body, want) in [
            (
                alerts,
                json!({ "token": "nope", "env": "sandbox", "device_id": "phone" }),
                bad,
            ),
            (
                alerts,
                json!({ "token": token, "env": "staging", "device_id": "phone" }),
                unknown,
            ),
            (
                activity,
                json!({ "token": token, "env": "production", "kind": "update" }),
                bad,
            ),
            (
                activity,
                json!({ "token": token, "env": "production", "kind": "alert" }),
                unknown,
            ),
        ] {
            let (status, said) = post_status(&app, path, &body).await?;
            assert_eq!(status, want, "{path} {body}");
            assert!(!said.contains(&token), "a token was echoed: {said}");
        }
        let (code, _) = call(&app, "DELETE", alerts, Some(json!({}))).await?;
        assert_eq!(code, bad);
        Ok(())
    }

    #[tokio::test]
    async fn push_endpoints_store_and_remove_subscriptions() -> Result<()> {
        let svc = test_service()?;
        let (app, _) = build_router(Arc::clone(&svc));

        let (code, key) = call(&app, "GET", "/api/v1/push/vapid-key", None).await?;
        assert_eq!(code, StatusCode::OK);
        let k = key.get("key").and_then(Value::as_str).unwrap_or_default().to_string();
        assert_eq!(drover_core::push::b64url_decode(&k)?.len(), 65);
        assert_eq!(key.get("enabled").and_then(Value::as_bool), Some(false));
        let (_, again) = call(&app, "GET", "/api/v1/push/vapid-key", None).await?;
        assert_eq!(again.get("key").and_then(Value::as_str), Some(k.as_str()));

        let device = drover_core::push::generate_key()?;
        let p256dh = drover_core::push::b64url_encode(&drover_core::push::public_bytes(&device));
        let sub = json!({
            "endpoint": "https://push.example/dev1",
            "keys": { "p256dh": p256dh, "auth": "BTBZMqHH6r4Tts7J_aSIgg" },
            "label": "phone",
        });
        let (code, body) = call(&app, "POST", "/api/v1/push/subscribe", Some(sub)).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.get("subscribed").and_then(Value::as_bool), Some(true));
        let subs = svc.push_subscriptions()?;
        assert_eq!(subs.len(), 1);
        assert_eq!(subs.first().and_then(|s| s.label.as_deref()), Some("phone"));

        let bad =
            json!({ "endpoint": "http://insecure/x", "keys": { "p256dh": p256dh, "auth": "BTBZMqHH6r4Tts7J_aSIgg" } });
        let (code, _) = call(&app, "POST", "/api/v1/push/subscribe", Some(bad)).await?;
        assert_eq!(code, StatusCode::BAD_REQUEST);

        let gone = json!({ "endpoint": "https://push.example/dev1" });
        let (code, body) = call(&app, "DELETE", "/api/v1/push/subscribe", Some(gone)).await?;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body.get("removed").and_then(Value::as_bool), Some(true));
        assert_eq!(svc.push_subscriptions()?.len(), 0);

        let resp = app
            .oneshot(Request::builder().uri("/sw.js").body(Body::empty())?)
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64).await?;
        assert!(String::from_utf8_lossy(&bytes).contains("showNotification"));
        Ok(())
    }

    fn park_fixture() -> Result<(Arc<DroverService>, Router, u64, u64)> {
        let mut cfg = Config::default();
        cfg.repo.insert(
            "demo".into(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "example/demo".into(),
                max_in_flight: 2,
                ..RepoConfig::default()
            },
        );
        let fake_host = FakeHost::new();
        let host = fake_host.clone();
        let svc = Arc::new(DroverService::with_components(
            cfg,
            Store::open_memory()?,
            Arc::new(FakeLaneRunner::new()),
            Arc::new(NoopWorktree),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
        ));
        let queued = fake_host.create_issue("Add widget", "Please add a widget", &[])?.number;
        let running = fake_host.create_issue("Add gadget", "Please add a gadget", &[])?.number;
        svc.queue_add("demo", running, "test")?;
        svc.drive_now(Some("demo"), "test")?;
        svc.queue_add("demo", queued, "test")?;
        let (app, _) = build_router(Arc::clone(&svc));
        Ok((svc, app, queued, running))
    }

    fn queue_stage(svc: &DroverService, issue: u64) -> Result<Option<String>> {
        Ok(svc
            .queue_list(Some("demo"), true)?
            .into_iter()
            .find(|e| e.issue == issue)
            .map(|e| e.stage.as_str().to_string()))
    }

    async fn park(app: &Router, issue: u64, parked: bool) -> Result<(StatusCode, Value)> {
        let body = json!({"parked": parked, "actor": "ui"});
        call(app, "POST", &format!("/api/v1/queue/demo/{issue}/park"), Some(body)).await
    }

    #[tokio::test]
    async fn queue_park_endpoint_parks_and_unparks_a_queued_issue() -> Result<()> {
        let (svc, app, queued, _) = park_fixture()?;
        assert_eq!(queue_stage(&svc, queued)?.as_deref(), Some("queued"));

        let (code, body) = park(&app, queued, true).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.get("changed").and_then(Value::as_bool), Some(true));
        assert_eq!(queue_stage(&svc, queued)?.as_deref(), Some("parked"));
        svc.drive_now(Some("demo"), "test")?;
        assert_eq!(queue_stage(&svc, queued)?.as_deref(), Some("parked"));
        let (code, body) = park(&app, queued, true).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.get("changed").and_then(Value::as_bool), Some(false));

        let (code, body) = park(&app, queued, false).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(queue_stage(&svc, queued)?.as_deref(), Some("queued"));
        let kinds: Vec<String> = svc
            .list_events(Some("demo"), None, &[], 50)?
            .into_iter()
            .filter(|e| e.issue == Some(queued) && e.actor == "ui")
            .map(|e| e.kind)
            .collect();
        assert_eq!(kinds, ["unparked", "parked"]);
        svc.drive_now(Some("demo"), "test")?;
        assert_ne!(queue_stage(&svc, queued)?.as_deref(), Some("queued"));
        Ok(())
    }

    #[tokio::test]
    async fn queue_park_endpoint_refuses_an_issue_that_is_not_queued() -> Result<()> {
        let (svc, app, _, running) = park_fixture()?;
        let (code, _) = park(&app, 999, true).await?;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        let before = queue_stage(&svc, running)?;
        assert_ne!(before.as_deref(), Some("queued"));
        for parked in [true, false] {
            let (code, body) = park(&app, running, parked).await?;
            assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(queue_stage(&svc, running)?, before);
        }
        Ok(())
    }

    struct GatedChecks {
        entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl WorktreeManager for GatedChecks {
        fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<PathBuf> {
            Ok(PathBuf::from("/tmp/noop"))
        }
        fn run_checks(
            &self,
            _: &std::path::Path,
            _: &str,
            _: &std::collections::BTreeMap<String, String>,
        ) -> Result<(bool, String)> {
            let entered = self.entered.lock().map_err(|_| anyhow::anyhow!("poisoned"))?.take();
            if let Some(tx) = entered {
                tx.send(())?;
                let rx = self.release.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
                rx.recv_timeout(Duration::from_secs(60))?;
            }
            Ok((true, "ok".into()))
        }
        fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
            Ok(PathBuf::from("/tmp/noop"))
        }
    }

    type ParkedDrive = (
        Arc<DroverService>,
        FakeHost,
        std::thread::JoinHandle<Result<Vec<drover_core::drive::DriveReport>>>,
        std::sync::mpsc::Sender<()>,
    );

    fn parked_drive(db: &std::path::Path) -> Result<ParkedDrive> {
        let mut cfg = Config::default();
        cfg.repo.insert(
            "demo".into(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "example/demo".into(),
                check_cmd: Some("cargo test".into()),
                max_in_flight: 2,
                ..RepoConfig::default()
            },
        );
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let gate = Arc::new(GatedChecks {
            entered: std::sync::Mutex::new(None),
            release: std::sync::Mutex::new(release_rx),
        });
        let fake_host = FakeHost::new();
        let lanes = Arc::new(FakeLaneRunner::new());
        let host = fake_host.clone();
        let svc = Arc::new(DroverService::with_components(
            cfg,
            Store::open(db)?,
            lanes.clone(),
            gate.clone(),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
        ));
        let issue = fake_host.create_issue("Add widget", "Please add a widget", &[])?;
        svc.queue_add("demo", issue.number, "test")?;
        svc.drive_now(Some("demo"), "test")?;
        fake_host.create_pr("Add widget", "Fixes #1", "drover/issue-1", "staging")?;
        lanes.finish_lane("drv-demo-1-impl", 0, "done")?;
        *gate.entered.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = Some(entered_tx);
        let driver = Arc::clone(&svc);
        let drive = std::thread::spawn(move || driver.drive_now(Some("demo"), "test"));
        entered_rx.recv_timeout(Duration::from_secs(30))?;
        Ok((svc, fake_host, drive, release_tx))
    }

    #[tokio::test]
    async fn read_endpoints_answer_while_a_drive_runs_slow_checks() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drover-slow-drive-reads-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        let db = dir.join("state.db");
        let (svc, _host, drive, release) = tokio::task::spawn_blocking(move || parked_drive(&db)).await??;

        let (app, _) = build_router(Arc::clone(&svc));
        for uri in [
            "/api/v1/health",
            "/api/v1/status",
            "/api/v1/events",
            "/api/v1/queue",
            "/api/v1/asks",
            "/api/v1/stats",
            "/api/v1/jobs",
        ] {
            let answered = tokio::time::timeout(Duration::from_secs(1), call(&app, "GET", uri, None)).await;
            let (code, body) = answered.map_err(|_| anyhow::anyhow!("{uri} hung behind the drive"))??;
            assert_eq!(code, StatusCode::OK, "{uri}: {body}");
            if uri == "/api/v1/queue" {
                assert_eq!(body.as_array().map_or(0, Vec::len), 1, "{body}");
            }
            if uri == "/api/v1/jobs" {
                assert!(body.as_array().is_some_and(|a| !a.is_empty()), "{body}");
            }
        }

        release.send(())?;
        let reports = drive.join().map_err(|_| anyhow::anyhow!("drive panicked"))??;
        let checked = reports
            .iter()
            .flat_map(|r| &r.actions)
            .any(|a| a.contains("checks passed"));
        assert!(checked, "{reports:?}");
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    async fn call_within(
        app: &axum::Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
        budget: Duration,
    ) -> Result<Value> {
        let answered = tokio::time::timeout(budget, call(app, method, uri, body)).await;
        let (code, body) =
            answered.map_err(|_| anyhow::anyhow!("{method} {uri} exceeded {budget:?} behind drive"))??;
        assert_eq!(code, StatusCode::OK, "{method} {uri}: {body}");
        Ok(body)
    }

    async fn exercise_writes_during_slow_check(
        app: &axum::Router,
        ask_id: &str,
        issue_number: u64,
        budget: Duration,
    ) -> Result<()> {
        let ans = call_within(
            app,
            "POST",
            &format!("/api/v1/asks/{ask_id}/answer"),
            Some(json!({ "choice": "Yes" })),
            budget,
        )
        .await?;
        assert_eq!(ans.get("answer").and_then(Value::as_str), Some("Yes"));

        let queued = call_within(
            app,
            "POST",
            "/api/v1/queue",
            Some(json!({ "repo": "demo", "issue": issue_number })),
            budget,
        )
        .await?;
        assert_eq!(queued.get("issue").and_then(Value::as_u64), Some(issue_number));

        let paused = call_within(
            app,
            "POST",
            "/api/v1/repos/demo/pause",
            Some(json!({ "paused": true })),
            budget,
        )
        .await?;
        assert_eq!(paused.get("paused").and_then(Value::as_bool), Some(true));
        let resumed = call_within(
            app,
            "POST",
            "/api/v1/repos/demo/pause",
            Some(json!({ "paused": false })),
            budget,
        )
        .await?;
        assert_eq!(resumed.get("paused").and_then(Value::as_bool), Some(false));

        let key_body = call_within(app, "GET", "/api/v1/push/vapid-key", None, budget).await?;
        let key = key_body
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        assert_eq!(drover_core::push::b64url_decode(&key)?.len(), 65);
        let cached_body = call_within(app, "GET", "/api/v1/push/vapid-key", None, budget).await?;
        assert_eq!(cached_body.get("key").and_then(Value::as_str), Some(key.as_str()));

        let device = drover_core::push::generate_key()?;
        let p256dh = drover_core::push::b64url_encode(&drover_core::push::public_bytes(&device));
        let sub = json!({
            "endpoint": "https://push.example/during-drive",
            "keys": { "p256dh": p256dh, "auth": "BTBZMqHH6r4Tts7J_aSIgg" },
            "label": "laptop",
        });
        let sub_body = call_within(app, "POST", "/api/v1/push/subscribe", Some(sub), budget).await?;
        assert_eq!(sub_body.get("subscribed").and_then(Value::as_bool), Some(true));
        Ok(())
    }

    #[tokio::test]
    async fn write_and_push_endpoints_answer_while_a_drive_runs_slow_checks() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drover-slow-drive-writes-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        let db = dir.join("state.db");
        let (svc, host, drive, release) = tokio::task::spawn_blocking(move || parked_drive(&db)).await??;

        let kicks = Arc::new(std::sync::Mutex::new(Vec::<(Option<String>, String)>::new()));
        let kicks_hook = Arc::clone(&kicks);
        svc.set_kick_hook(Arc::new(move |repo, reason| {
            if let Ok(mut g) = kicks_hook.lock() {
                g.push((repo.map(ToString::to_string), reason.to_string()));
            }
        }));

        let second = host.create_issue("Second issue", "Queue while checks run", &[])?;
        let ask = svc.create_ask(
            "demo",
            None,
            "owner",
            "Approve deploy window?",
            &["Yes".into(), "No".into()],
            "test",
        )?;

        let (app, _) = build_router(Arc::clone(&svc));
        exercise_writes_during_slow_check(&app, &ask.id, second.number, Duration::from_secs(2)).await?;

        let recorded_kicks = kicks.lock().map_err(|_| anyhow::anyhow!("poisoned"))?.clone();
        assert!(
            recorded_kicks
                .iter()
                .any(|(r, why)| r.as_deref() == Some("demo") && why == "ask answered"),
            "{recorded_kicks:?}"
        );
        assert!(
            recorded_kicks
                .iter()
                .any(|(r, why)| r.as_deref() == Some("demo") && why == "issue queued"),
            "{recorded_kicks:?}"
        );

        release.send(())?;
        let reports = drive.join().map_err(|_| anyhow::anyhow!("drive panicked"))??;
        assert!(
            reports
                .iter()
                .flat_map(|r| &r.actions)
                .any(|a| a.contains("checks passed")),
            "{reports:?}"
        );
        let asks = svc.list_asks(Some("demo"), false)?;
        assert_eq!(
            asks.iter().find(|a| a.id == ask.id).and_then(|a| a.answer.as_deref()),
            Some("Yes")
        );
        let queue = svc.queue_list(Some("demo"), false)?;
        assert!(queue.iter().any(|e| e.issue == second.number), "{queue:?}");
        assert_eq!(svc.push_subscriptions()?.len(), 1);

        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    fn account_row(
        name: &str,
        state: &str,
        raw_windows: &[(&str, u32, Option<u64>)],
    ) -> drover_core::model::AccountInfo {
        let windows = drover_core::model::normalize_windows(
            raw_windows
                .iter()
                .map(|&(id, used_pct, resets_at)| drover_core::model::QuotaWindow::new(id, used_pct, resets_at))
                .collect(),
        );
        let binding = drover_core::model::binding_window(&windows);
        let used_pct = binding.map(|w| w.used_pct);
        let resets_at = binding.and_then(|w| w.resets_at);
        drover_core::model::AccountInfo {
            name: name.into(),
            state: state.into(),
            limited_until: None,
            used_pct,
            resets_at,
            max_used_pct: used_pct,
            left_pct: used_pct.map(|p| 100_u32.saturating_sub(p)),
            windows,
            ending: false,
            runs: 0,
        }
    }

    fn assert_dual_window_account(body: &Value, idx: usize, used_pct: u32, resets_at: u64, second_used_pct: u32) {
        let base = format!("/accounts/{idx}/accounts/0");
        assert_eq!(body.pointer(&format!("{base}/used_pct")), Some(&json!(used_pct)));
        assert_eq!(body.pointer(&format!("{base}/max_used_pct")), Some(&json!(used_pct)));
        assert_eq!(
            body.pointer(&format!("{base}/left_pct")),
            Some(&json!(100_u32.saturating_sub(used_pct)))
        );
        assert_eq!(body.pointer(&format!("{base}/resets_at")), Some(&json!(resets_at)));
        assert_eq!(body.pointer(&format!("{base}/windows/0/id")), Some(&json!("5h")));
        assert_eq!(body.pointer(&format!("{base}/windows/0/label")), Some(&json!("5h")));
        assert_eq!(body.pointer(&format!("{base}/windows/1/id")), Some(&json!("7d")));
        assert_eq!(
            body.pointer(&format!("{base}/windows/1/used_pct")),
            Some(&json!(second_used_pct))
        );
    }

    #[tokio::test]
    async fn status_endpoint_returns_all_signed_in_providers_with_windows() -> Result<()> {
        let repos = std::collections::BTreeMap::from([(
            "demo".to_string(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "example/demo".into(),
                agent: "claude".into(),
                ..RepoConfig::default()
            },
        )]);
        let fake_host = FakeHost::new();
        let lanes = Arc::new(FakeLaneRunner::new());
        lanes.with_state(|s| {
            let ag = account_row(
                "work",
                "signed_in",
                &[("7d", 5, Some(1_798_200_000)), ("5h", 19, Some(1_797_742_511))],
            );
            let cl = account_row(
                "guyjrt",
                "signed_in",
                &[("5h", 25, Some(1_797_740_000)), ("7d", 88, Some(1_798_174_800))],
            );
            let cx = account_row(
                "guyjrt",
                "signed_in",
                &[("5h", 10, Some(1_797_750_000)), ("7d", 42, Some(1_798_330_355))],
            );
            s.accounts.insert("antigravity-acp".into(), vec![ag]);
            s.accounts.insert("claude".into(), vec![cl]);
            s.accounts.insert("codex".into(), vec![cx]);
            s.accounts
                .insert("gemini".into(), vec![account_row("default", "signed_out", &[])]);
        })?;
        let svc = Arc::new(DroverService::with_components(
            Config {
                repo: repos,
                ..Config::default()
            },
            Store::open_memory()?,
            lanes,
            Arc::new(NoopWorktree),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(fake_host.clone())) }),
        ));
        let (app, _) = build_router(svc);
        let (code, body) = call(&app, "GET", "/api/v1/status", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        let providers: Vec<&str> = body
            .get("accounts")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("accounts not array"))?
            .iter()
            .filter_map(|p| p.get("provider").and_then(Value::as_str))
            .collect();
        assert_eq!(providers, vec!["antigravity-acp", "claude", "codex"]);
        assert_dual_window_account(&body, 0, 19, 1_797_742_511, 5);
        assert_dual_window_account(&body, 1, 88, 1_798_174_800, 88);
        assert_dual_window_account(&body, 2, 42, 1_798_330_355, 42);
        Ok(())
    }

    #[tokio::test]
    async fn api_setup_reads_latest_setup_scanned_events_without_subprocesses() -> Result<()> {
        let svc = test_service()?;
        let (app, _) = build_router(Arc::clone(&svc));

        let (code, body) = call(&app, "GET", "/api/v1/setup", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.pointer("/repos/0/repo"), Some(&json!("demo")));
        assert_eq!(body.pointer("/repos/0/gaps"), Some(&json!([])));
        assert!(body.pointer("/repos/0/scanned_at").is_none());

        svc.append_event(
            "demo",
            None,
            "setup-scanned",
            "test",
            &json!({
                "gaps": [{
                    "id": "verify-recipe",
                    "gap": "missing `.drover/verify.md`",
                    "fix": "write verify recipe",
                    "scope": { "kind": "repo" },
                    "required": true,
                    "feature": "verify"
                }]
            }),
        )?;
        let (code, body) = call(&app, "GET", "/api/v1/setup?repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.pointer("/repos/0/gaps/0/id"), Some(&json!("verify-recipe")));
        assert_eq!(body.pointer("/repos/0/gaps/0/required"), Some(&json!(true)));
        assert!(body.pointer("/repos/0/scanned_at").and_then(Value::as_i64).is_some());

        let (code, _) = call(&app, "GET", "/api/v1/setup?repo=nope", None).await?;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        Ok(())
    }

    fn demo_service(store: Store, lanes: Arc<FakeLaneRunner>) -> (Arc<DroverService>, FakeHost) {
        let mut repos = std::collections::BTreeMap::new();
        repos.insert(
            "demo".to_string(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "example/demo".into(),
                ..RepoConfig::default()
            },
        );
        let fake_host = FakeHost::new();
        let host = fake_host.clone();
        let svc = Arc::new(DroverService::with_components(
            Config {
                repo: repos,
                ..Config::default()
            },
            store,
            lanes,
            Arc::new(NoopWorktree),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
        ));
        (svc, fake_host)
    }

    #[tokio::test]
    async fn status_and_lanes_endpoints_expose_lane_telemetry_and_branch_pr() -> Result<()> {
        let store = Store::open_memory()?;
        store.append_event_at(
            1_797_700_000,
            "demo",
            Some(96),
            "spawn-impl",
            "drover",
            &json!({"lane": "drv-demo-96-impl", "branch": "drover/issue-96", "pr": 148}),
        )?;
        let lanes = Arc::new(FakeLaneRunner::new());
        lanes.with_state(|s| {
            s.lanes.insert(
                "drv-demo-96-impl".into(),
                drover_core::model::LaneInfo {
                    name: "drv-demo-96-impl".into(),
                    repo: Some("demo".into()),
                    issue: Some(96),
                    role: Some("impl".into()),
                    state: "working".into(),
                    cwd: "/tmp/demo-96".into(),
                    model: Some("opus".into()),
                    model_name: Some("Opus 5.6".into()),
                    effort: Some("high".into()),
                    since: Some(1_797_700_000),
                    tok_s: Some(47),
                    rss_bytes: Some(128 * 1024 * 1024),
                    cpu_pct: Some(22),
                    ..drover_core::model::LaneInfo::default()
                },
            );
        })?;
        let (svc, _) = demo_service(store, lanes);
        let (app, _) = build_router(svc.clone());

        let req = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "drover_lanes_list", "arguments": {} }
        }))?;
        let answer = json!(mcp::handle_request(&svc, &mcp::Caller::full("mcp:agent"), &req));
        let text = answer.pointer("/result/content/0/text").and_then(Value::as_str);
        let listed: Value = serde_json::from_str(text.unwrap_or_default())?;
        assert_eq!(listed.pointer("/0/model"), Some(&json!("opus")), "{answer}");
        assert_eq!(listed.pointer("/0/model_name"), Some(&json!("Opus 5.6")), "{answer}");

        for (uri, ptr) in [("/api/v1/status", "/active_lanes/0"), ("/api/v1/lanes", "/0")] {
            let (code, body) = call(&app, "GET", uri, None).await?;
            assert_eq!(code, StatusCode::OK, "{uri}: {body}");
            let lane = body
                .pointer(ptr)
                .ok_or_else(|| anyhow::anyhow!("missing lane at {uri}{ptr}: {body}"))?;
            assert_eq!(lane.get("model"), Some(&json!("opus")));
            assert_eq!(lane.get("model_name"), Some(&json!("Opus 5.6")));
            assert_eq!(lane.get("effort"), Some(&json!("high")));
            assert_eq!(lane.get("since"), Some(&json!(1_797_700_000)));
            assert_eq!(lane.get("tok_s"), Some(&json!(47)));
            assert_eq!(lane.get("rss_bytes"), Some(&json!(128 * 1024 * 1024)));
            assert_eq!(lane.get("cpu_pct"), Some(&json!(22)));
            assert_eq!(lane.get("branch"), Some(&json!("drover/issue-96")));
            assert_eq!(lane.get("pr_number"), Some(&json!(148)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn lane_stop_and_kill_endpoints_control_drover_lanes_and_reject_non_drover() -> Result<()> {
        let lanes = Arc::new(FakeLaneRunner::new());
        lanes.with_state(|s| {
            s.lanes.insert(
                "drv-demo-42-impl".into(),
                drover_core::model::LaneInfo {
                    name: "drv-demo-42-impl".into(),
                    repo: Some("demo".into()),
                    issue: Some(42),
                    role: Some("impl".into()),
                    state: "working".into(),
                    cwd: "/tmp".into(),
                    ..drover_core::model::LaneInfo::default()
                },
            );
        })?;
        let (svc, _) = demo_service(Store::open_memory()?, lanes.clone());
        let (app, _) = build_router(Arc::clone(&svc));

        let (code, _) = call(&app, "POST", "/api/v1/lanes/user-shell/stop", None).await?;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        let (code, _) = call(&app, "POST", "/api/v1/lanes/user-shell/kill", None).await?;
        assert_eq!(code, StatusCode::BAD_REQUEST);

        let (code, body) = call(&app, "POST", "/api/v1/lanes/drv-demo-42-impl/stop", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.get("action"), Some(&json!("stop")));
        assert_eq!(lanes.with_state(|s| s.stopped.clone())?, vec!["drv-demo-42-impl"]);

        let (code, body) = call(
            &app,
            "POST",
            "/api/v1/lanes/drv-demo-42-impl/kill",
            Some(json!({ "actor": "dashboard" })),
        )
        .await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.get("action"), Some(&json!("kill")));
        assert_eq!(lanes.with_state(|s| s.killed.clone())?, vec!["drv-demo-42-impl"]);

        let events = svc.recent_events(Some("demo"), 10)?;
        assert!(events
            .iter()
            .any(|e| e.kind == "lane-stopped" && e.issue == Some(42) && e.actor == "http"));
        assert!(events
            .iter()
            .any(|e| e.kind == "lane-killed" && e.issue == Some(42) && e.actor == "dashboard"));
        Ok(())
    }

    #[tokio::test]
    async fn lane_stop_parks_and_kill_respawns_across_drive_tick() -> Result<()> {
        let lanes = Arc::new(FakeLaneRunner::new());
        let (svc, host) = demo_service(Store::open_memory()?, lanes.clone());
        let stop_issue = host.create_issue("Stop via HTTP", "body", &[])?;
        let kill_issue = host.create_issue("Kill via HTTP", "body", &[])?;
        svc.queue_add("demo", stop_issue.number, "test")?;
        svc.queue_add("demo", kill_issue.number, "test")?;
        svc.drive_now(Some("demo"), "test")?;
        let (app, _) = build_router(Arc::clone(&svc));

        let stop_lane = format!("drv-demo-{}-impl", stop_issue.number);
        let kill_lane = format!("drv-demo-{}-impl", kill_issue.number);

        let (code, body) = call(&app, "POST", &format!("/api/v1/lanes/{stop_lane}/stop"), None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        let (code, body) = call(&app, "POST", &format!("/api/v1/lanes/{kill_lane}/kill"), None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");

        svc.drive_now(Some("demo"), "test")?;

        let queue = svc.queue_list(Some("demo"), false)?;
        let stopped = queue
            .iter()
            .find(|q| q.issue == stop_issue.number)
            .ok_or_else(|| anyhow::anyhow!("missing stopped queue row"))?;
        assert_eq!(stopped.stage, drover_core::model::IssueStage::Parked);
        assert_eq!(stopped.lane, None);
        assert_eq!(stopped.round, 0);

        let killed = queue
            .iter()
            .find(|q| q.issue == kill_issue.number)
            .ok_or_else(|| anyhow::anyhow!("missing killed queue row"))?;
        assert_eq!(killed.stage, drover_core::model::IssueStage::Impl);
        assert_eq!(killed.lane.as_deref(), Some(kill_lane.as_str()));
        assert_eq!(killed.round, 0);
        Ok(())
    }

    #[tokio::test]
    async fn status_and_queue_endpoints_expose_recent_done_and_keep_queue_array_compat() -> Result<()> {
        let store = Store::open_memory()?;
        store.append_event(
            "demo",
            Some(9),
            "merged",
            "drover",
            &json!({"pr": 99, "head_sha": "1111aaaa", "title": "Recent merge"}),
        )?;
        let now = store.recent_events(Some("demo"), 1)?.first().map_or(0, |e| e.ts);
        store.append_event_at(
            now - 36 * 3600,
            "demo",
            Some(8),
            "merged",
            "drover",
            &json!({"pr": 88, "head_sha": "2222bbbb", "title": "Two-day merge"}),
        )?;
        let (svc, host) = demo_service(store, Arc::new(FakeLaneRunner::new()));
        let issue = host.create_issue("Queued item", "body", &[])?;
        svc.queue_add("demo", issue.number, "test")?;
        let (app, _) = build_router(svc);

        let (code, body) = call(&app, "GET", "/api/v1/status", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.get("recent_done").and_then(Value::as_array).map(Vec::len), Some(1));
        assert_eq!(body.pointer("/recent_done/0/issue"), Some(&json!(9)));
        assert_eq!(body.pointer("/recent_done/0/merge_sha"), Some(&json!("1111aaaa")));

        let (code, body) = call(&app, "GET", "/api/v1/status?done_hours=72", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.get("recent_done").and_then(Value::as_array).map(Vec::len), Some(2));
        assert_eq!(body.pointer("/recent_done/1/issue"), Some(&json!(8)));

        let (code, body) = call(&app, "GET", "/api/v1/queue", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().map(Vec::len), Some(1), "{body}");

        let (code, body) = call(&app, "GET", "/api/v1/queue?done_hours=72&repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.get("done_hours"), Some(&json!(72)));
        assert_eq!(body.get("items").and_then(Value::as_array).map(Vec::len), Some(1));
        assert_eq!(body.get("recent_done").and_then(Value::as_array).map(Vec::len), Some(2));
        Ok(())
    }

    #[tokio::test]
    async fn api_status_surfaces_external_prs_and_adopt_endpoints() -> Result<()> {
        let (svc, host) = demo_service(Store::open_memory()?, Arc::new(FakeLaneRunner::new()));
        let i1 = host.create_issue("Draft PR issue", "body", &[])?;
        let i2 = host.create_issue("Adopt endpoint issue", "body", &[])?;
        let pr_draft = host.create_pr("Outside draft", "Closes #1", "t3/draft-1", "staging")?;
        host.with_state(|s| {
            if let Some(p) = s.prs.get_mut(&pr_draft.number) {
                p.draft = true;
                p.author = Some("t3-code".into());
                p.updated_at = 1_700_000_200;
            }
        })?;
        let pr_ready = host.create_pr("Outside ready", "Closes #2", "codex/ready-2", "staging")?;
        let pr_wrong = host.create_pr("Wrong base", "Closes #2", "ext/main-2", "main")?;
        let (app, _) = build_router(svc);

        let (code, body) = call(&app, "GET", "/api/v1/status", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(
            body.pointer("/repos/0/external_prs")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(3)
        );
        assert_eq!(body.pointer("/repos/0/external_prs/0/draft"), Some(&json!(true)));
        assert_eq!(body.pointer("/repos/0/external_prs/0/issue"), Some(&json!(i1.number)));
        assert_eq!(body.pointer("/repos/0/external_prs/0/author"), Some(&json!("t3-code")));

        let (code, _) = call(
            &app,
            "POST",
            "/api/v1/queue",
            Some(json!({"repo": "demo", "issue": i1.number, "spike": true, "from_pr": pr_draft.number})),
        )
        .await?;
        assert_eq!(code, StatusCode::BAD_REQUEST);

        let (code, body) = call(
            &app,
            "POST",
            "/api/v1/queue/adopt",
            Some(json!({"repo": "demo", "issue": i2.number, "pr": pr_wrong.number})),
        )
        .await?;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
        assert!(body
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|e| e.contains("BASE_MISMATCH")));

        let (code, body) = call(
            &app,
            "POST",
            "/api/v1/queue/adopt",
            Some(json!({"repo": "demo", "issue": i2.number, "pr": pr_ready.number})),
        )
        .await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.get("pr_number"), Some(&json!(pr_ready.number)));
        assert_eq!(body.get("pr_draft"), Some(&json!(false)));
        Ok(())
    }

    #[tokio::test]
    async fn api_pr_ready_endpoint_clears_draft_state() -> Result<()> {
        let (svc, host) = demo_service(Store::open_memory()?, Arc::new(FakeLaneRunner::new()));
        let i1 = host.create_issue("Draft PR issue", "body", &[])?;
        let pr_draft = host.create_pr("Outside draft", "Closes #1", "t3/draft-1", "staging")?;
        host.with_state(|s| {
            if let Some(p) = s.prs.get_mut(&pr_draft.number) {
                p.draft = true;
            }
        })?;
        let (app, _) = build_router(svc);

        let (code, body) = call(
            &app,
            "POST",
            "/api/v1/queue",
            Some(json!({"repo": "demo", "issue": i1.number, "from_pr": pr_draft.number})),
        )
        .await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.get("pr_draft"), Some(&json!(true)));
        assert_eq!(
            body.get("waiting"),
            Some(&json!(format!("PR #{} is draft", pr_draft.number)))
        );

        let (code, body) = call(&app, "GET", "/api/v1/status", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.pointer("/queue_items/0/pr_draft"), Some(&json!(true)));

        let (code, body) = call(
            &app,
            "POST",
            &format!("/api/v1/repos/demo/pulls/{}/ready", pr_draft.number),
            None,
        )
        .await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.get("ok"), Some(&json!(true)));
        assert_eq!(body.get("draft"), Some(&json!(false)));

        let (code, body) = call(&app, "GET", "/api/v1/status", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.pointer("/queue_items/0/pr_draft"), Some(&json!(false)));
        assert_eq!(body.pointer("/queue_items/0/waiting"), Some(&Value::Null));
        Ok(())
    }

    fn find_job_json<'a>(list: &'a Value, repo: &str, job: &str) -> Result<&'a Value> {
        list.as_array()
            .and_then(|arr| {
                arr.iter().find(|entry| {
                    entry.get("repo").and_then(Value::as_str) == Some(repo)
                        && entry.get("job").and_then(Value::as_str) == Some(job)
                })
            })
            .ok_or_else(|| anyhow::anyhow!("missing job {repo}/{job} in {list}"))
    }

    fn jobs_test_config() -> Config {
        let mut custom = std::collections::BTreeMap::new();
        custom.insert(
            "advisory".into(),
            drover_core::config::ScheduledJobConfig {
                prompt: Some("Audit advisory".into()),
                interval_secs: Some(3600),
                ..drover_core::config::ScheduledJobConfig::default()
            },
        );
        custom.insert(
            "audit".into(),
            drover_core::config::ScheduledJobConfig {
                prompt: Some("Run audit".into()),
                interval_secs: Some(7200),
                ..drover_core::config::ScheduledJobConfig::default()
            },
        );
        let mut repos = std::collections::BTreeMap::new();
        repos.insert(
            "demo".into(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "example/demo".into(),
                local_nightly: true,
                nightly_cmd: Some("true".into()),
                job: custom,
                ..RepoConfig::default()
            },
        );
        repos.insert(
            "other".into(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "example/other".into(),
                mirror: serde_json::from_value(json!([{ "remote_url": "https://github.com/o/r" }])).unwrap_or_default(),
                ..RepoConfig::default()
            },
        );
        Config {
            repo: repos,
            ..Config::default()
        }
    }

    struct GatedJobWorktree {
        entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl WorktreeManager for GatedJobWorktree {
        fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<PathBuf> {
            Ok(std::env::temp_dir())
        }
        fn run_checks(
            &self,
            _: &std::path::Path,
            _: &str,
            _: &std::collections::BTreeMap<String, String>,
        ) -> Result<(bool, String)> {
            Ok((true, "ok".into()))
        }
        fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
            let entered = self.entered.lock().map_err(|_| anyhow::anyhow!("poisoned"))?.take();
            if let Some(tx) = entered {
                tx.send(())?;
                let rx = self.release.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
                rx.recv_timeout(Duration::from_secs(60))?;
            }
            Ok(std::env::temp_dir())
        }
    }

    fn seed_jobs_endpoint_store() -> Result<Store> {
        let store = Store::open_memory()?;
        let events = [
            (None, "job-nightly", json!({ "ok": true, "tail": "all green" })),
            (
                None,
                "ratchet-seeded",
                json!({ "job": "speed-app", "metric": "p99", "value": 200.0, "unit": "ms", "better": "lower" }),
            ),
            (
                Some(42),
                "ratchet-moved",
                json!({ "job": "speed-app", "metric": "p99", "from": 200.0, "to": 140.0, "unit": "ms", "better": "lower" }),
            ),
            (
                None,
                "ratchet-seeded",
                json!({ "job": "speed-app", "metric": "allocs", "value": 100.0, "unit": "count", "better": "lower" }),
            ),
            (
                None,
                "ratchet-slipped",
                json!({ "job": "speed-app", "metric": "allocs", "held": 100.0, "seen": 130.0 }),
            ),
            (
                Some(42),
                "ratchet-run",
                json!({ "job": "speed-app", "issue": 42, "playbook": "speed" }),
            ),
            (
                Some(42),
                "job-speed-app",
                json!({ "kind": "ratchet", "status": "filed", "detail": "filed #42", "ratchet": true }),
            ),
            (None, "job-skipped", json!({ "job": "speed-build", "why": "no recipe" })),
            (
                None,
                "job-speed-build",
                json!({ "kind": "ratchet", "status": "skipped", "detail": "skip: no recipe", "ratchet": true }),
            ),
        ];
        for (issue, kind, payload) in events {
            store.append_event("demo", issue, kind, "drover", &payload)?;
        }
        let run = json!({ "mirror": "o/r", "branch": "main", "run_id": 70, "conclusion": "failure", "run_at": 1_797_674_400 });
        store.append_event("other", None, "mirror-nightly-run", "drover", &run)?;
        drop(store.queue_add("demo", 42, Some("speed-app: cut p99"), None, "drover")?);
        Ok(store)
    }

    fn jobs_endpoint_router() -> Result<Router> {
        let lanes = Arc::new(FakeLaneRunner::new());
        lanes.with_state(|s| {
            s.lanes.insert(
                "drv-demo-job-advisory".into(),
                drover_core::model::LaneInfo {
                    name: "drv-demo-job-advisory".into(),
                    repo: Some("demo".into()),
                    state: "working".into(),
                    cwd: "/tmp/job-advisory".into(),
                    ..drover_core::model::LaneInfo::default()
                },
            );
        })?;
        let host = FakeHost::new();
        let svc = Arc::new(DroverService::with_components(
            jobs_test_config(),
            seed_jobs_endpoint_store()?,
            lanes,
            Arc::new(NoopWorktree),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
        ));
        Ok(build_router(svc).0)
    }

    #[tokio::test]
    async fn jobs_endpoint_lists_jobs_and_ratchet_metrics_with_repo_filter() -> Result<()> {
        let app = jobs_endpoint_router()?;

        let (code, all) = call(&app, "GET", "/api/v1/jobs", None).await?;
        assert_eq!(code, StatusCode::OK, "{all}");
        assert!(find_job_json(&all, "demo", "nightly").is_ok());
        assert!(find_job_json(&all, "other", "rethink").is_ok());
        let remote = find_job_json(&all, "other", "nightly")?;
        for (key, want) in [
            ("status", json!("failed")),
            ("last_run_at", json!(1_797_674_400)),
            ("last_summary", json!("o/r run 70: failure on main")),
            ("source", json!("mirror")),
            ("enabled", json!(false)),
        ] {
            assert_eq!(remote.get(key), Some(&want), "{remote}");
        }

        let (code, filtered) = call(&app, "GET", "/api/v1/jobs?repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{filtered}");
        assert!(filtered
            .as_array()
            .is_some_and(|arr| arr.iter().all(|j| j.get("repo") == Some(&json!("demo")))));

        let nightly = find_job_json(&filtered, "demo", "nightly")?;
        assert_eq!(nightly.get("status"), Some(&json!("ok")));
        assert_eq!(nightly.get("source"), None);
        assert_eq!(nightly.get("due"), Some(&json!(false)));
        assert_eq!(nightly.get("builtin"), Some(&json!(true)));
        assert_eq!(nightly.get("ratchet"), Some(&json!(false)));
        assert!(nightly.get("last_run_at").and_then(Value::as_i64).is_some());
        assert!(nightly.get("next_run_at").and_then(Value::as_i64).is_some());

        let advisory = find_job_json(&filtered, "demo", "advisory")?;
        assert_eq!(advisory.get("status"), Some(&json!("running")));
        assert_eq!(advisory.get("active_lane"), Some(&json!("drv-demo-job-advisory")));

        let speed_build = find_job_json(&filtered, "demo", "speed-build")?;
        assert_eq!(speed_build.get("status"), Some(&json!("skipped")));
        assert_eq!(speed_build.get("skip_reason"), Some(&json!("no recipe")));

        let speed_app = find_job_json(&filtered, "demo", "speed-app")?;
        assert_eq!(speed_app.get("open_issue"), Some(&json!(42)));
        assert_eq!(
            speed_app.get("metrics"),
            Some(&json!([
                { "name": "p99", "value": 140.0, "prev_value": 200.0, "unit": "ms", "better": "lower", "slipped": false },
                { "name": "allocs", "value": 100.0, "prev_value": null, "unit": "count", "better": "lower", "slipped": true }
            ]))
        );

        let (code, _) = call(&app, "GET", "/api/v1/jobs?repo=missing", None).await?;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        Ok(())
    }

    async fn assert_gated_nightly_run(
        app: &Router,
        svc: &DroverService,
        events_rx: &mut tokio::sync::broadcast::Receiver<()>,
        entered_rx: std::sync::mpsc::Receiver<()>,
        release_tx: std::sync::mpsc::Sender<()>,
    ) -> Result<()> {
        let (code, body) = tokio::time::timeout(
            Duration::from_secs(2),
            call(app, "POST", "/api/v1/jobs/demo/nightly/run", None),
        )
        .await
        .map_err(|_| anyhow::anyhow!("POST /api/v1/jobs/demo/nightly/run blocked"))??;
        assert_eq!(code, StatusCode::ACCEPTED, "{body}");
        assert_eq!(
            body,
            json!({ "ok": true, "repo": "demo", "job": "nightly", "started": true })
        );
        tokio::time::timeout(Duration::from_secs(2), events_rx.recv()).await??;
        tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5))).await??;

        let (code, during) = call(app, "GET", "/api/v1/jobs?repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{during}");
        assert_eq!(
            find_job_json(&during, "demo", "nightly")?.get("status"),
            Some(&json!("running"))
        );

        let (code, conflict) = call(app, "POST", "/api/v1/jobs/demo/nightly/run", None).await?;
        assert_eq!(code, StatusCode::CONFLICT, "{conflict}");

        release_tx.send(())?;
        tokio::time::timeout(Duration::from_secs(5), events_rx.recv()).await??;

        let (code, after) = call(app, "GET", "/api/v1/jobs?repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{after}");
        let nightly = find_job_json(&after, "demo", "nightly")?;
        assert_eq!(nightly.get("status"), Some(&json!("ok")));
        assert_eq!(nightly.get("due"), Some(&json!(false)));
        assert!(nightly.get("last_run_at").and_then(Value::as_i64).is_some());
        assert_eq!(
            find_job_json(&after, "demo", "advisory")?.get("status"),
            Some(&json!("never"))
        );
        assert_eq!(
            find_job_json(&after, "demo", "audit")?.get("status"),
            Some(&json!("never"))
        );
        let recorded: Vec<String> = svc
            .recent_events(Some("demo"), 20)?
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(recorded, vec!["job-nightly"]);
        Ok(())
    }

    struct TestJobLanes {
        inner: Arc<FakeLaneRunner>,
        fail_list: std::sync::atomic::AtomicBool,
        fail_spawn: std::sync::atomic::AtomicBool,
        spawned_tx: tokio::sync::mpsc::UnboundedSender<String>,
    }

    impl TestJobLanes {
        fn new() -> (
            Arc<Self>,
            Arc<FakeLaneRunner>,
            tokio::sync::mpsc::UnboundedReceiver<String>,
        ) {
            let inner = Arc::new(FakeLaneRunner::new());
            let (spawned_tx, spawned_rx) = tokio::sync::mpsc::unbounded_channel();
            let runner = Arc::new(Self {
                inner: Arc::clone(&inner),
                fail_list: std::sync::atomic::AtomicBool::new(false),
                fail_spawn: std::sync::atomic::AtomicBool::new(false),
                spawned_tx,
            });
            (runner, inner, spawned_rx)
        }
    }

    impl drover_core::shed::LaneRunner for TestJobLanes {
        fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<drover_core::model::LaneInfo>> {
            if self.fail_list.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(anyhow::anyhow!("shed socket unavailable"));
            }
            self.inner.list_lanes(repo)
        }

        fn spawn_lane(&self, spec: &drover_core::shed::SpawnSpec) -> Result<drover_core::model::LaneInfo> {
            if self.fail_spawn.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(anyhow::anyhow!("shed spawn failed"));
            }
            let lane = self.inner.spawn_lane(spec)?;
            drop(self.spawned_tx.send(lane.name.clone()));
            Ok(lane)
        }

        fn read_lane(&self, name: &str, lines: usize) -> Result<String> {
            self.inner.read_lane(name, lines)
        }

        fn close_lane(&self, name: &str) -> Result<drover_core::shed::Closed> {
            self.inner.close_lane(name)
        }

        fn send_lane(&self, name: &str, text: &str) -> Result<()> {
            self.inner.send_lane(name, text)
        }
    }

    async fn spawn_advisory_and_assert_no_premature_sse(
        app: &Router,
        events_rx: &mut broadcast::Receiver<()>,
        spawned_rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    ) -> Result<()> {
        let (code, body) = call(
            app,
            "POST",
            "/api/v1/jobs/demo/advisory/run",
            Some(json!({ "actor": "dashboard" })),
        )
        .await?;
        assert_eq!(code, StatusCode::ACCEPTED, "{body}");
        tokio::time::timeout(Duration::from_secs(2), events_rx.recv()).await??;
        let lane = tokio::time::timeout(Duration::from_secs(5), spawned_rx.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("spawn channel closed"))?;
        assert_eq!(lane, "drv-demo-job-advisory");
        assert!(
            tokio::time::timeout(Duration::from_millis(12), events_rx.recv())
                .await
                .is_err(),
            "agent job must not emit a premature completion SSE notification at spawn time"
        );
        Ok(())
    }

    #[tokio::test]
    async fn job_run_endpoint_returns_202_rejects_404_and_409_and_streams_sse() -> Result<()> {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let gate = Arc::new(GatedJobWorktree {
            entered: std::sync::Mutex::new(Some(entered_tx)),
            release: std::sync::Mutex::new(release_rx),
        });
        let (lanes, fake_lanes, mut spawned_rx) = TestJobLanes::new();
        let host = FakeHost::new();
        let svc = Arc::new(DroverService::with_components(
            jobs_test_config(),
            Store::open_memory()?,
            lanes,
            gate,
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
        ));
        let (app, events_tx) = build_router(Arc::clone(&svc));
        let mut events_rx = events_tx.subscribe();

        let (code, _) = call(&app, "POST", "/api/v1/jobs/missing/nightly/run", None).await?;
        assert_eq!(code, StatusCode::NOT_FOUND);
        let (code, _) = call(&app, "POST", "/api/v1/jobs/demo/missing/run", None).await?;
        assert_eq!(code, StatusCode::NOT_FOUND);

        assert_gated_nightly_run(&app, &svc, &mut events_rx, entered_rx, release_tx).await?;
        spawn_advisory_and_assert_no_premature_sse(&app, &mut events_rx, &mut spawned_rx).await?;

        let spawned: Vec<String> = fake_lanes.with_state(|s| s.spawned.iter().map(|sp| sp.name.clone()).collect())?;
        assert_eq!(spawned, vec!["drv-demo-job-advisory"]);
        let (code, live) = call(&app, "GET", "/api/v1/jobs?repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{live}");
        let advisory = find_job_json(&live, "demo", "advisory")?;
        assert_eq!(advisory.get("status"), Some(&json!("running")));
        assert_eq!(advisory.get("active_lane"), Some(&json!("drv-demo-job-advisory")));

        let (code, conflict) = call(&app, "POST", "/api/v1/jobs/demo/advisory/run", None).await?;
        assert_eq!(code, StatusCode::CONFLICT, "{conflict}");
        let (code, cap_conflict) = call(&app, "POST", "/api/v1/jobs/demo/audit/run", None).await?;
        assert_eq!(code, StatusCode::CONFLICT, "{cap_conflict}");
        Ok(())
    }

    async fn assert_agent_clean_and_failed_termination(
        app: &Router,
        kicks: &kick::Kicks,
        fake_lanes: &FakeLaneRunner,
        events_rx: &mut broadcast::Receiver<()>,
        spawned_rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    ) -> Result<()> {
        let lane_name = "drv-demo-job-advisory";
        spawn_advisory_and_assert_no_premature_sse(app, events_rx, spawned_rx).await?;
        fake_lanes.with_state(|s| {
            if let Some(l) = s.lanes.get_mut(lane_name) {
                l.state = "done".into();
                l.exit = Some(0);
            }
            s.tails.insert(lane_name.into(), "clean run\n".into());
        })?;
        kicks.kick(Some("demo"));
        tokio::time::timeout(Duration::from_secs(5), events_rx.recv()).await??;
        let (code, body) = call(app, "GET", "/api/v1/jobs?repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        let adv = find_job_json(&body, "demo", "advisory")?;
        assert_eq!(adv.get("status"), Some(&json!("ok")), "{adv}");
        assert_eq!(adv.get("active_lane"), Some(&Value::Null), "{adv}");

        spawn_advisory_and_assert_no_premature_sse(app, events_rx, spawned_rx).await?;
        fake_lanes.with_state(|s| {
            if let Some(l) = s.lanes.get_mut(lane_name) {
                l.state = "exited".into();
                l.exit = Some(1);
            }
            s.tails.insert(lane_name.into(), "audit failed\n".into());
        })?;
        kicks.kick(Some("demo"));
        tokio::time::timeout(Duration::from_secs(5), events_rx.recv()).await??;
        let (code, body) = call(app, "GET", "/api/v1/jobs?repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        let adv = find_job_json(&body, "demo", "advisory")?;
        assert_eq!(adv.get("status"), Some(&json!("error")), "{adv}");
        assert!(
            adv.get("last_summary")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains("exit 1") && s.contains("audit failed")),
            "{adv}"
        );
        Ok(())
    }

    async fn assert_agent_stalled_and_spawn_error_termination(
        app: &Router,
        svc: &DroverService,
        kicks: &kick::Kicks,
        runner: &TestJobLanes,
        events_rx: &mut broadcast::Receiver<()>,
        spawned_rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    ) -> Result<()> {
        let lane_name = "drv-demo-job-advisory";
        spawn_advisory_and_assert_no_premature_sse(app, events_rx, spawned_rx).await?;
        runner.inner.with_state(|s| {
            s.tails.insert(lane_name.into(), String::new());
        })?;
        svc.backdate_lane_watch_for_test(lane_name, 400)?;
        kicks.kick(Some("demo"));
        tokio::time::timeout(Duration::from_secs(5), events_rx.recv()).await??;
        let (code, body) = call(app, "GET", "/api/v1/jobs?repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        let adv = find_job_json(&body, "demo", "advisory")?;
        assert_eq!(adv.get("status"), Some(&json!("error")), "{adv}");
        assert!(
            adv.get("last_summary")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains("stalled")),
            "{adv}"
        );

        runner.fail_spawn.store(true, std::sync::atomic::Ordering::SeqCst);
        let (code, body) = call(app, "POST", "/api/v1/jobs/demo/advisory/run", None).await?;
        assert_eq!(code, StatusCode::ACCEPTED, "{body}");
        tokio::time::timeout(Duration::from_secs(2), events_rx.recv()).await??;
        tokio::time::timeout(Duration::from_secs(5), events_rx.recv()).await??;
        let (code, body) = call(app, "GET", "/api/v1/jobs?repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        let adv = find_job_json(&body, "demo", "advisory")?;
        assert_eq!(adv.get("status"), Some(&json!("error")), "{adv}");
        assert!(
            adv.get("last_summary")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains("shed spawn failed")),
            "{adv}"
        );
        Ok(())
    }

    type JobLaneTestHarness = (
        Arc<DroverService>,
        Arc<TestJobLanes>,
        Arc<FakeLaneRunner>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    );

    fn job_lane_test_service(cfg: Config) -> Result<JobLaneTestHarness> {
        let (runner, fake_lanes, spawned_rx) = TestJobLanes::new();
        let host = FakeHost::new();
        let svc = Arc::new(DroverService::with_components(
            cfg,
            Store::open_memory()?,
            runner.clone(),
            Arc::new(NoopWorktree),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
        ));
        Ok((svc, runner, fake_lanes, spawned_rx))
    }

    async fn await_advisory_status(
        app: &Router,
        events_rx: &mut broadcast::Receiver<()>,
        wait: Duration,
        expected_status: &str,
        summary_needles: &[&str],
    ) -> Result<Value> {
        tokio::time::timeout(wait, events_rx.recv()).await??;
        let (code, body) = call(app, "GET", "/api/v1/jobs?repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        let adv = find_job_json(&body, "demo", "advisory")?;
        assert_eq!(adv.get("status"), Some(&json!(expected_status)), "{adv}");
        for needle in summary_needles {
            assert!(
                adv.get("last_summary")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.contains(needle)),
                "expected {needle:?} in {adv}"
            );
        }
        Ok(adv.clone())
    }

    #[tokio::test]
    async fn agent_job_notifies_sse_on_clean_failed_stalled_and_spawn_error_termination() -> Result<()> {
        let (svc, runner, fake_lanes, mut spawned_rx) = job_lane_test_service(jobs_test_config())?;
        let state = app_state(Arc::clone(&svc), None);
        let kicks = Arc::clone(&state.kicks);
        let mut events_rx = state.events_tx.subscribe();
        let drive_task = tokio::spawn(kick::drive_loop(
            Arc::clone(&svc),
            Arc::clone(&kicks),
            state.events_tx.clone(),
            None,
            Duration::from_millis(5),
        ));
        let app = router_with_state(state);

        assert_agent_clean_and_failed_termination(&app, &kicks, &fake_lanes, &mut events_rx, &mut spawned_rx).await?;
        assert_agent_stalled_and_spawn_error_termination(&app, &svc, &kicks, &runner, &mut events_rx, &mut spawned_rx)
            .await?;
        drive_task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn jobs_endpoints_surface_shed_list_failure_with_500() -> Result<()> {
        let (svc, runner, _, mut spawned_rx) = job_lane_test_service(jobs_test_config())?;
        let (app, events_tx) = build_router(Arc::clone(&svc));
        let mut events_rx = events_tx.subscribe();

        spawn_advisory_and_assert_no_premature_sse(&app, &mut events_rx, &mut spawned_rx).await?;
        runner.fail_list.store(true, std::sync::atomic::Ordering::SeqCst);

        let (code, body) = call(&app, "GET", "/api/v1/jobs?repo=demo", None).await?;
        assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let (code, body) = call(&app, "POST", "/api/v1/jobs/demo/advisory/run", None).await?;
        assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let (code, body) = call(&app, "POST", "/api/v1/jobs/demo/audit/run", None).await?;
        assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let (code, body) = call(&app, "GET", "/api/v1/jobs?repo=missing", None).await?;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
        Ok(())
    }

    async fn dispatch_and_assert_harvest_sse(
        app: &Router,
        events_rx: &mut broadcast::Receiver<()>,
        spawned_rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
        job: &str,
        label: &str,
    ) -> Result<Value> {
        let path = format!("/api/v1/jobs/demo/{job}/run");
        let (code, body) = call(app, "POST", &path, None).await?;
        assert_eq!(code, StatusCode::ACCEPTED, "{label}: {body}");
        tokio::time::timeout(Duration::from_secs(2), events_rx.recv()).await??;
        let lane = tokio::time::timeout(Duration::from_secs(5), spawned_rx.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("{label}: spawn channel closed"))?;
        assert_eq!(lane, format!("drv-demo-job-{job}"));
        tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .map_err(|_| anyhow::anyhow!("{label}: missing SSE completion update for harvested job"))??;
        let (code, jobs) = call(app, "GET", "/api/v1/jobs?repo=demo", None).await?;
        assert_eq!(code, StatusCode::OK, "{label}: {jobs}");
        Ok(jobs)
    }

    #[tokio::test]
    async fn manual_agent_dispatch_notifies_sse_when_it_harvests_other_job() -> Result<()> {
        let mut cfg = jobs_test_config();
        if let Some(rcfg) = cfg.repo.get_mut("demo") {
            rcfg.max_job_lanes = 2;
        }
        let (svc, _, fake_lanes, mut spawned_rx) = job_lane_test_service(cfg)?;
        let (app, events_tx) = build_router(Arc::clone(&svc));
        let mut events_rx = events_tx.subscribe();

        spawn_advisory_and_assert_no_premature_sse(&app, &mut events_rx, &mut spawned_rx).await?;
        fake_lanes.with_state(|s| {
            if let Some(l) = s.lanes.get_mut("drv-demo-job-advisory") {
                l.state = "done".into();
                l.exit = Some(0);
            }
            s.tails
                .insert("drv-demo-job-advisory".into(), "advisory complete\n".into());
        })?;
        let jobs = dispatch_and_assert_harvest_sse(&app, &mut events_rx, &mut spawned_rx, "audit", "finished").await?;
        let adv = find_job_json(&jobs, "demo", "advisory")?;
        assert_eq!(adv.get("status"), Some(&json!("ok")), "{adv}");
        assert_eq!(adv.get("active_lane"), Some(&Value::Null), "{adv}");
        assert_eq!(
            find_job_json(&jobs, "demo", "audit")?.get("status"),
            Some(&json!("running"))
        );

        fake_lanes.with_state(|s| {
            s.tails.insert("drv-demo-job-audit".into(), String::new());
        })?;
        svc.backdate_lane_watch_for_test("drv-demo-job-audit", 400)?;
        let jobs =
            dispatch_and_assert_harvest_sse(&app, &mut events_rx, &mut spawned_rx, "advisory", "stalled").await?;
        let audit = find_job_json(&jobs, "demo", "audit")?;
        assert_eq!(audit.get("status"), Some(&json!("error")), "{audit}");
        assert!(
            audit
                .get("last_summary")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains("stalled")),
            "{audit}"
        );
        assert_eq!(
            find_job_json(&jobs, "demo", "advisory")?.get("status"),
            Some(&json!("running"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn agent_job_notifies_sse_without_drive_ticks_or_follower() -> Result<()> {
        let (svc, _, fake_lanes, mut spawned_rx) = job_lane_test_service(jobs_test_config())?;
        let mut state = app_state(Arc::clone(&svc), None);
        state.job_watch_poll = Duration::from_millis(5);
        let mut events_rx = state.events_tx.subscribe();
        let app = router_with_state(state);
        let lane_name = "drv-demo-job-advisory";
        let wait = Duration::from_secs(3);

        spawn_advisory_and_assert_no_premature_sse(&app, &mut events_rx, &mut spawned_rx).await?;
        fake_lanes.with_state(|s| {
            if let Some(l) = s.lanes.get_mut(lane_name) {
                l.state = "done".into();
                l.exit = Some(0);
            }
            s.tails.insert(lane_name.into(), "clean without drive\n".into());
        })?;
        let adv = await_advisory_status(&app, &mut events_rx, wait, "ok", &[]).await?;
        assert_eq!(adv.get("active_lane"), Some(&Value::Null), "{adv}");

        spawn_advisory_and_assert_no_premature_sse(&app, &mut events_rx, &mut spawned_rx).await?;
        fake_lanes.with_state(|s| {
            if let Some(l) = s.lanes.get_mut(lane_name) {
                l.state = "exited".into();
                l.exit = Some(1);
            }
            s.tails.insert(lane_name.into(), "failed without drive\n".into());
        })?;
        await_advisory_status(&app, &mut events_rx, wait, "error", &["exit 1", "failed without drive"]).await?;

        fake_lanes.with_state(|s| {
            s.tails.insert(lane_name.into(), String::new());
        })?;
        spawn_advisory_and_assert_no_premature_sse(&app, &mut events_rx, &mut spawned_rx).await?;
        svc.backdate_lane_watch_for_test(lane_name, 400)?;
        await_advisory_status(&app, &mut events_rx, wait, "error", &["stalled"]).await?;

        spawn_advisory_and_assert_no_premature_sse(&app, &mut events_rx, &mut spawned_rx).await?;
        fake_lanes.with_state(|s| {
            s.lanes.remove(lane_name);
        })?;
        await_advisory_status(&app, &mut events_rx, wait, "error", &["ended without confirmation"]).await?;
        Ok(())
    }

    #[tokio::test]
    async fn ops_jobs_run_notifies_sse_when_spawned_agent_finishes_without_drive_ticks() -> Result<()> {
        let mut cfg = jobs_test_config();
        if let Some(rcfg) = cfg.repo.get_mut("demo") {
            for name in ["nightly", "rethink", "hotspots", "setup", "audit"] {
                rcfg.job.insert(
                    name.to_string(),
                    drover_core::config::ScheduledJobConfig {
                        enabled: false,
                        ..drover_core::config::ScheduledJobConfig::default()
                    },
                );
            }
        }
        let (svc, _, fake_lanes, mut spawned_rx) = job_lane_test_service(cfg)?;
        let mut state = app_state(Arc::clone(&svc), None);
        assert_eq!(state.job_watch_poll, api::DEFAULT_JOB_WATCH_POLL);
        state.job_watch_poll = Duration::from_millis(5);
        let mut events_rx = state.events_tx.subscribe();
        let app = router_with_state(state);

        let (code, body) = call(
            &app,
            "POST",
            "/api/v1/ops/jobs-run",
            Some(json!({ "repo": "demo", "force": true })),
        )
        .await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        tokio::time::timeout(Duration::from_secs(2), events_rx.recv()).await??;
        let lane = tokio::time::timeout(Duration::from_secs(2), spawned_rx.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("spawn channel closed"))?;
        assert_eq!(lane, "drv-demo-job-advisory");

        fake_lanes.with_state(|s| {
            if let Some(l) = s.lanes.get_mut(&lane) {
                l.state = "done".into();
                l.exit = Some(0);
            }
            s.tails.insert(lane.clone(), "ops run complete\n".into());
        })?;
        let adv = await_advisory_status(&app, &mut events_rx, Duration::from_secs(5), "ok", &[]).await?;
        assert_eq!(adv.get("active_lane"), Some(&Value::Null), "{adv}");
        Ok(())
    }

    #[tokio::test]
    async fn status_endpoint_serves_cached_json_and_reflects_mutations() -> Result<()> {
        let svc = test_service()?;
        let (app, _) = build_router(Arc::clone(&svc));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/status")
            .body(Body::empty())?;
        let resp = app.clone().oneshot(req).await?;
        assert_eq!(resp.status(), StatusCode::OK);
        let content_type = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.starts_with("application/json"),
            "unexpected content-type: {content_type}"
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await?;
        let snap1: drover_core::model::StatusSnapshot = serde_json::from_slice(&bytes)?;
        assert_eq!(snap1.repos.len(), 1);
        assert!(snap1.recent_events.is_empty());

        svc.append_event("demo", Some(42), "note", "owner", &json!({"k": "v"}))?;

        let req2 = Request::builder()
            .method("GET")
            .uri("/api/v1/status")
            .body(Body::empty())?;
        let resp2 = app.oneshot(req2).await?;
        assert_eq!(resp2.status(), StatusCode::OK);
        let bytes2 = axum::body::to_bytes(resp2.into_body(), usize::MAX).await?;
        let snap2: drover_core::model::StatusSnapshot = serde_json::from_slice(&bytes2)?;
        assert!(snap2
            .recent_events
            .iter()
            .any(|e| e.kind == "note" && e.issue == Some(42)));
        Ok(())
    }

    fn claim_test_service() -> Result<(Arc<DroverService>, FakeHost)> {
        let mut cfg = Config::default();
        cfg.repo.insert(
            "demo".into(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "example/demo".into(),
                check_cmd: Some("cargo test".into()),
                max_in_flight: 2,
                ..RepoConfig::default()
            },
        );
        let host = FakeHost::new();
        let host_clone = host.clone();
        let svc = Arc::new(DroverService::with_components(
            cfg,
            Store::open_memory()?,
            Arc::new(FakeLaneRunner::new()),
            Arc::new(NoopWorktree),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host_clone.clone())) }),
        ));
        Ok((svc, host))
    }

    async fn call_mcp_tool(app: &Router, token: &str, name: &str, arguments: Value) -> Result<Value> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(payload.to_string()))?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        Ok(serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 65536).await?,
        )?)
    }

    #[tokio::test]
    async fn a_read_only_key_reads_over_http_and_changes_nothing() -> Result<()> {
        let (svc, host) = claim_test_service()?;
        let issue = host.create_issue("Watched issue", "body", &[])?;
        svc.queue_add("demo", issue.number, "test")?;
        let token = svc.create_agent_key("watcher", true)?;
        let (app, events_tx) = build_router(Arc::clone(&svc));
        let mut ticks = events_tx.subscribe();
        let failed = |body: &Value| body.pointer("/result/isError").and_then(Value::as_bool);
        let read = call_mcp_tool(&app, &token, "drover_needs_you", json!({})).await?;
        assert_eq!(failed(&read), Some(false), "{read}");
        let args = json!({ "repo": "demo", "issue": issue.number });
        let refused = call_mcp_tool(&app, &token, "drover_queue_remove", args.clone()).await?;
        assert_eq!(failed(&refused), Some(true), "{refused}");
        assert_eq!(svc.queue_list(Some("demo"), false)?.len(), 1);
        assert!(ticks.try_recv().is_err(), "reading changes nothing");

        let full = svc.create_agent_key("watcher", false)?;
        let removed = call_mcp_tool(&app, &full, "drover_queue_remove", args).await?;
        assert_eq!(failed(&removed), Some(false), "{removed}");
        ticks.try_recv()?;
        Ok(())
    }

    #[tokio::test]
    async fn http_claim_and_unclaim_endpoints_work() -> Result<()> {
        let (svc, host) = claim_test_service()?;
        let i1 = host.create_issue("HTTP claimed issue", "body", &[])?;
        let (app, _) = build_router(svc);

        let (code, claimed) = call(
            &app,
            "POST",
            &format!("/api/v1/queue/demo/{}/claim", i1.number),
            Some(json!({ "by": "t3-code", "ttl_secs": 900 })),
        )
        .await?;
        assert_eq!(code, StatusCode::OK, "{claimed}");
        assert_eq!(claimed.get("claimed_by").and_then(Value::as_str), Some("t3-code"));
        assert!(claimed.get("claimed_until").and_then(Value::as_i64).is_some());

        let (dup_code, _) = call(
            &app,
            "POST",
            &format!("/api/v1/queue/demo/{}/claim", i1.number),
            Some(json!({ "by": "other-agent" })),
        )
        .await?;
        assert_eq!(dup_code, StatusCode::BAD_REQUEST);

        let (wrong_code, _) = call(
            &app,
            "POST",
            &format!("/api/v1/queue/demo/{}/unclaim", i1.number),
            Some(json!({ "by": "other-agent" })),
        )
        .await?;
        assert_eq!(wrong_code, StatusCode::BAD_REQUEST);

        let (del_code, unclaimed) =
            call(&app, "DELETE", &format!("/api/v1/queue/demo/{}/claim", i1.number), None).await?;
        assert_eq!(del_code, StatusCode::OK, "{unclaimed}");
        assert!(unclaimed.get("claimed_by").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn mcp_claim_and_unclaim_tools_work() -> Result<()> {
        let (svc, host) = claim_test_service()?;
        let issue = host.create_issue("MCP claimed issue", "body", &[])?;
        let token = svc.create_agent_key("t3-code", false)?;
        let (app, _) = build_router(Arc::clone(&svc));

        let body = call_mcp_tool(
            &app,
            &token,
            "drover_queue_claim",
            json!({ "repo": "demo", "issue": issue.number, "by": "t3-code", "ttl_secs": 1800 }),
        )
        .await?;
        assert_eq!(body.pointer("/result/isError").and_then(Value::as_bool), Some(false));
        let text = body
            .pointer("/result/content/0/text")
            .and_then(Value::as_str)
            .unwrap_or("");
        let claimed_val: Value = serde_json::from_str(text)?;
        assert_eq!(claimed_val.get("claimed_by").and_then(Value::as_str), Some("t3-code"));

        let body2 = call_mcp_tool(
            &app,
            &token,
            "drover_queue_unclaim",
            json!({ "repo": "demo", "issue": issue.number, "by": "t3-code" }),
        )
        .await?;
        assert_eq!(body2.pointer("/result/isError").and_then(Value::as_bool), Some(false));
        let items = svc.queue_list(Some("demo"), false)?;
        assert_eq!(
            items
                .iter()
                .find(|e| e.issue == issue.number)
                .and_then(|e| e.claimed_by.as_deref()),
            None
        );
        Ok(())
    }
}
