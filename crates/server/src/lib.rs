#![allow(clippy::print_stderr, reason = "daemon prints listening address to stderr")]

pub mod api;
mod kick;
pub mod mcp;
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
    }
}

fn router_with_state(state: AppState) -> Router {
    Router::new()
        .merge(api::router())
        .merge(mcp::router())
        .merge(ui::router())
        .with_state(state)
}

pub async fn serve(
    service: Arc<DroverService>,
    bind: &str,
    drive_interval_secs: u64,
    ui_dir: Option<std::path::PathBuf>,
) -> Result<()> {
    let state = app_state(Arc::clone(&service), ui_dir);
    let (events_tx, kicks) = (state.events_tx.clone(), Arc::clone(&state.kicks));
    let router = router_with_state(state);
    let cfg = service.config_snapshot()?;

    // Anvil webhooks (`/api/v1/hooks/{repo}`) always kick. With automatic ticks on, so do Shed lane events and
    // changes made through the service (answered asks, queued issues); the periodic tick is then only a fallback.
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
        let mirror_secs = service.config_snapshot().map_or(3600, |c| c.mirror_push_secs);
        if mirror_secs > 0 {
            let svc = Arc::clone(&service);
            let tx = events_tx.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(mirror_secs));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                interval.tick().await; // skip immediate boot burst
                loop {
                    interval.tick().await;
                    let s = Arc::clone(&svc);
                    drop(tokio::task::spawn_blocking(move || s.sync_mirrors(None, "daemon")).await);
                    drop(tx.send(()));
                }
            });
        }

        let watch_secs = service.config_snapshot().map_or_else(
            |_| drover_core::config::Config::default().mirror_watch_secs,
            |c| c.mirror_watch_secs,
        );
        if watch_secs > 0 {
            let svc = Arc::clone(&service);
            let tx = events_tx.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(watch_secs));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                interval.tick().await; // skip immediate boot burst
                loop {
                    interval.tick().await;
                    let s = Arc::clone(&svc);
                    match tokio::task::spawn_blocking(move || s.watch_mirrors(None, "daemon")).await {
                        Ok(Ok(reports)) => {
                            for r in reports.iter().filter(|r| r.status == "error") {
                                eprintln!(
                                    "mirror watch {} {} {} {}: {}",
                                    r.repo, r.mirror, r.kind, r.target, r.detail
                                );
                            }
                        }
                        Ok(Err(e)) => eprintln!("mirror watch pass failed: {e:#}"),
                        Err(e) => eprintln!("mirror watch pass panicked: {e}"),
                    }
                    drop(tx.send(()));
                }
            });
        }

        let svc_hk = Arc::clone(&service);
        let tx_hk = events_tx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(3600));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            loop {
                interval.tick().await;
                let s = Arc::clone(&svc_hk);
                drop(tokio::task::spawn_blocking(move || s.housekeep("daemon")).await);
                drop(tx_hk.send(()));
            }
        });

        let svc_jobs = Arc::clone(&service);
        let tx_jobs = events_tx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_mins(15));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            loop {
                interval.tick().await;
                let s = Arc::clone(&svc_jobs);
                drop(tokio::task::spawn_blocking(move || s.run_due_non_ratchet_jobs(false, None, "daemon")).await);
                drop(tx_jobs.send(()));
            }
        });

        let svc_ratchet = Arc::clone(&service);
        let tx_ratchet = events_tx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_mins(15));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            loop {
                interval.tick().await;
                let s = Arc::clone(&svc_ratchet);
                drop(tokio::task::spawn_blocking(move || s.run_due_ratchet_jobs_if_idle(false, None, "daemon")).await);
                drop(tx_ratchet.send(()));
            }
        });
    }

    let addr: SocketAddr = bind.parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    eprintln!("drover listening on http://{addr}");
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    drop(tokio::signal::ctrl_c().await);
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

    /// An Anvil delivery kicks a drive of its repo; an unknown repo is a 404, and a repo with a `hook_secret`
    /// takes only a delivery signed with it.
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

        // Only attached files, by exact name: no traversal, no other ask, no other file.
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

        // Without a ui_dir the assets are absent rather than a server error.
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
        let token = svc.create_agent_key("t3-code")?;
        let (app, _) = build_router(Arc::clone(&svc));

        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "drover_status", "arguments": {} }
        });

        // Missing auth -> 401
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

        // Valid Bearer -> 200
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

        // Revoked key -> 401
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

    /// `GET /api/v1/events` pages back with `before_seq` and keeps only the comma-separated `kind`s (#31).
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

    /// Without `limit`, `GET /api/v1/events` returns the latest 150 events, as before #31.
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

    /// A `demo` service with one issue in flight (`running`) and one still `queued`, for the park tests (#21).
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

    /// `POST /api/v1/queue/{repo}/{issue}/park` parks a queued issue so drive skips it, and unparks it back to
    /// `queued` so drive picks it up, logging `parked` then `unparked` (#21).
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
        // Parking again is a no-op, not an error.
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

    /// Parking or unparking an issue that isn't in the queue, or is in flight, is a 400 and changes nothing (#21).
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

    /// Parks the first `run_checks` call until released, like a minutes-long Gatekeeper, Kani or Xcode check.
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

    /// A file-backed service whose drive is parked inside `run_checks` until the returned sender fires.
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
        // An issue whose impl lane finished with a PR: the next drive runs its checks.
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

    /// While a drive runs a slow check, the dashboard reads still answer at once (#43).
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
        ] {
            let answered = tokio::time::timeout(Duration::from_secs(1), call(&app, "GET", uri, None)).await;
            let (code, body) = answered.map_err(|_| anyhow::anyhow!("{uri} hung behind the drive"))??;
            assert_eq!(code, StatusCode::OK, "{uri}: {body}");
            if uri == "/api/v1/queue" {
                assert_eq!(body.as_array().map_or(0, Vec::len), 1, "{body}");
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

    /// While a drive is parked inside a slow check command, write and push endpoints persist to WAL and return in
    /// <100 ms without waiting for the check to finish (#95).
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
        exercise_writes_during_slow_check(&app, &ask.id, second.number, Duration::from_millis(100)).await?;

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

    fn account_row(name: &str, state: &str, window: Option<(&str, u32, u64)>) -> drover_core::model::AccountInfo {
        let max_used_pct = window.map(|(_, pct, _)| pct);
        let windows = window
            .map(|(label, used_pct, resets_at)| drover_core::model::UsageWindow {
                label: label.into(),
                used_pct,
                resets_at: Some(resets_at),
            })
            .into_iter()
            .collect();
        drover_core::model::AccountInfo {
            name: name.into(),
            state: state.into(),
            limited_until: None,
            max_used_pct,
            left_pct: max_used_pct.map(|p| 100_u32.saturating_sub(p)),
            windows,
            ending: false,
            runs: 0,
        }
    }

    #[tokio::test]
    async fn status_endpoint_returns_all_signed_in_providers_with_windows() -> Result<()> {
        let mut repos = std::collections::BTreeMap::new();
        repos.insert(
            "demo".to_string(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "example/demo".into(),
                agent: "claude".into(),
                ..RepoConfig::default()
            },
        );
        let fake_host = FakeHost::new();
        let lanes = Arc::new(FakeLaneRunner::new());
        lanes.with_state(|s| {
            s.accounts.insert(
                "antigravity-acp".into(),
                vec![account_row("work", "signed_in", Some(("quota", 5, 1_797_742_511)))],
            );
            s.accounts.insert(
                "codex".into(),
                vec![account_row("guyjrt", "signed_in", Some(("7d", 0, 1_798_330_355)))],
            );
            s.accounts
                .insert("gemini".into(), vec![account_row("default", "signed_out", None)]);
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
        assert_eq!(body.pointer("/accounts/0/accounts/0/left_pct"), Some(&json!(95)));
        assert_eq!(
            body.pointer("/accounts/0/accounts/0/windows/0/label"),
            Some(&json!("quota"))
        );
        assert_eq!(
            body.pointer("/accounts/0/accounts/0/windows/0/resets_at"),
            Some(&json!(1_797_742_511_u64))
        );
        Ok(())
    }

    #[tokio::test]
    async fn api_setup_reads_latest_setup_scanned_events_without_subprocesses() -> Result<()> {
        let svc = test_service()?;
        let (app, _) = build_router(Arc::clone(&svc));

        // Before any scan: returns configured repo with empty gaps and no scanned_at.
        let (code, body) = call(&app, "GET", "/api/v1/setup", None).await?;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body.pointer("/repos/0/repo"), Some(&json!("demo")));
        assert_eq!(body.pointer("/repos/0/gaps"), Some(&json!([])));
        assert!(body.pointer("/repos/0/scanned_at").is_none());

        // After a stored `setup-scanned` event: GET /api/v1/setup?repo=demo returns its gaps read-only.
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

        // Unknown repo -> 400.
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
                    model: Some("claude-opus-4-6".into()),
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
        let (app, _) = build_router(svc);

        for (uri, ptr) in [("/api/v1/status", "/active_lanes/0"), ("/api/v1/lanes", "/0")] {
            let (code, body) = call(&app, "GET", uri, None).await?;
            assert_eq!(code, StatusCode::OK, "{uri}: {body}");
            let lane = body
                .pointer(ptr)
                .ok_or_else(|| anyhow::anyhow!("missing lane at {uri}{ptr}: {body}"))?;
            assert_eq!(lane.get("model"), Some(&json!("claude-opus-4-6")));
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
}
