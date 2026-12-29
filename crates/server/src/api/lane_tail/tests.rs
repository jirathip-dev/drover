use anyhow::Result;
use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use drover_core::config::Config;
use drover_core::scratch::ScratchDir;
use drover_core::DroverService;
use std::sync::Arc;
use tower::ServiceExt;

#[tokio::test]
async fn bug_139_an_unavailable_shed_is_not_blamed_on_the_request() -> Result<()> {
    let home = ScratchDir::new("lane-tail")?;
    let svc = DroverService::open(Config {
        state_db: home.join("drover.db"),
        work_dir: home.join("work"),
        shed_socket: home.join("no-shed.sock"),
        ..Config::default()
    })?;
    let (app, _) = crate::tests::build_router(Arc::new(svc));
    for (lane, want, why) in [
        (
            "drv-demo-1-impl",
            StatusCode::INTERNAL_SERVER_ERROR,
            "inspecting shed lane",
        ),
        ("user-shell", StatusCode::BAD_REQUEST, "non-drover session"),
    ] {
        let uri = format!("/api/v1/lanes/{lane}/tail");
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty())?)
            .await?;
        assert_eq!(resp.status(), want, "{lane}");
        let said = to_bytes(resp.into_body(), 64 * 1024).await?;
        assert!(String::from_utf8_lossy(&said).contains(why), "{said:?}");
    }
    Ok(())
}
