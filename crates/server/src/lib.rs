#![allow(clippy::print_stderr, reason = "daemon prints listening address to stderr")]

pub mod api;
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
    let (events_tx, _) = broadcast::channel(64);
    let state = AppState {
        service,
        events_tx: events_tx.clone(),
        ui_dir,
    };
    let router = Router::new()
        .merge(api::router())
        .merge(mcp::router())
        .merge(ui::router())
        .with_state(state);
    (router, events_tx)
}

pub async fn serve(
    service: Arc<DroverService>,
    bind: &str,
    drive_interval_secs: u64,
    ui_dir: Option<std::path::PathBuf>,
) -> Result<()> {
    let (router, events_tx) = build_router_with_ui(Arc::clone(&service), ui_dir);

    if drive_interval_secs > 0 {
        let svc = Arc::clone(&service);
        let tx = events_tx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(drive_interval_secs));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let s = Arc::clone(&svc);
                drop(tokio::task::spawn_blocking(move || s.drive_now(None, "daemon")).await);
                drop(tx.send(()));
            }
        });
    }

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
                drop(tokio::task::spawn_blocking(move || s.run_due_jobs(false, None, "daemon")).await);
                drop(tx_jobs.send(()));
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
        fn run_checks(&self, _: &std::path::Path, _: &str) -> Result<(bool, String)> {
            Ok((true, "ok".into()))
        }
    }

    fn test_service() -> Result<Arc<DroverService>> {
        let mut cfg = Config::default();
        cfg.repo.insert(
            "demo".into(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "jirathip/demo".into(),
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
}
