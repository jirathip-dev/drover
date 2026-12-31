use crate::build_router_with_ui;
use crate::tests::test_service;
use anyhow::Result;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

#[tokio::test]
async fn ui_serves_root_pwa_manifest_and_icons_from_ui_dir() -> Result<()> {
    let dir = drover_core::scratch::ScratchDir::new("pwa-test")?;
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
    let (app, _) = build_router_with_ui(test_service()?, Some(dir.to_path_buf()));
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

    let (bare, _) = build_router_with_ui(test_service()?, None);
    let resp = bare
        .oneshot(Request::builder().uri("/manifest.webmanifest").body(Body::empty())?)
        .await?;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    Ok(())
}

async fn page(app: &axum::Router, uri: &str) -> Result<(String, String)> {
    let resp = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty())?)
        .await?;
    assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    let policy = resp.headers().get("content-security-policy");
    let policy = policy.map_or(Ok(""), |v| v.to_str())?.to_string();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await?;
    Ok((policy, String::from_utf8(bytes.to_vec())?))
}

fn inline_handlers(text: &str) -> Vec<&str> {
    text.split_whitespace()
        .filter(|word| word.trim_start_matches('<').starts_with("on") && word.contains("=\""))
        .collect()
}

#[tokio::test]
async fn bug_138_the_embedded_page_runs_no_script_from_stored_text() -> Result<()> {
    let (app, _) = build_router_with_ui(test_service()?, None);
    let (policy, html) = page(&app, "/").await?;
    assert!(policy.contains("script-src 'self';"), "{policy}");
    assert!(policy.contains("default-src 'none'") && policy.contains("frame-ancestors 'none'"));
    assert_eq!(html.matches("<script").count(), 1);
    assert!(html.contains("<script src=\"/embedded.js\"></script>"));

    let (_, js) = page(&app, "/embedded.js").await?;
    for text in [&html, &js] {
        assert_eq!(inline_handlers(text), Vec::<&str>::new());
    }
    Ok(())
}

#[tokio::test]
async fn bug_138_every_link_of_the_embedded_page_is_http_or_https() -> Result<()> {
    let (app, _) = build_router_with_ui(test_service()?, None);
    let (_, js) = page(&app, "/embedded.js").await?;
    assert!(js.contains("[\"http:\", \"https:\"].includes(new URL(raw).protocol)"));
    let links: Vec<&str> = js.lines().filter(|line| line.contains("href")).collect();
    assert_eq!(links.len(), 1, "{links:?}");
    assert!(links.iter().all(|line| line.contains("href=\"${esc(safe)}\"")));
    assert!(js.contains("const safe = safeHttpUrl(url);"));
    Ok(())
}

struct Folder(std::path::PathBuf);

impl Folder {
    fn new(label: &str) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("drover-files-{label}-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

async fn status(app: &axum::Router, uri: &str) -> Result<StatusCode> {
    let req = Request::builder().uri(uri).body(Body::empty())?;
    Ok(app.clone().oneshot(req).await?.status())
}

#[cfg(unix)]
#[tokio::test]
async fn bug_142_a_symlink_out_of_the_ui_folder_is_not_served() -> Result<()> {
    use std::os::unix::fs::symlink;
    let home = Folder::new("ui")?;
    let (dist, outside) = (home.0.join("dist"), home.0.join("outside"));
    std::fs::create_dir_all(dist.join("assets"))?;
    std::fs::create_dir_all(&outside)?;
    std::fs::write(outside.join("secret.txt"), "secret")?;
    std::fs::write(outside.join("index.html"), "secret")?;
    std::fs::write(dist.join("assets/app..v1.js"), "app")?;
    symlink(outside.join("secret.txt"), dist.join("linked.txt"))?;
    symlink(outside.join("index.html"), dist.join("index.html"))?;
    symlink(&outside, dist.join("packs"))?;
    symlink(&outside, dist.join("schemes"))?;
    symlink("assets/app..v1.js", dist.join("latest.js"))?;
    symlink(&dist, home.0.join("current"))?;

    for ui_dir in [dist, home.0.join("current")] {
        let (app, _) = build_router_with_ui(test_service()?, Some(ui_dir));
        for uri in [
            "/linked.txt",
            "/packs/secret.txt",
            "/schemes/secret.txt",
            "/assets/packs/secret.txt",
            "/assets/%2E%2E/outside/secret.txt",
            "/assets/assets",
        ] {
            assert_eq!(status(&app, uri).await?, StatusCode::NOT_FOUND, "{uri}");
        }
        assert!(!page(&app, "/").await?.1.contains("secret"));
        assert_eq!(page(&app, "/assets/assets/app..v1.js").await?.1, "app");
        assert_eq!(page(&app, "/latest.js").await?.1, "app");
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn bug_142_an_ask_image_behind_a_swapped_folder_is_not_served() -> Result<()> {
    let home = Folder::new("ask")?;
    let (tree, outside) = (home.0.join("tree"), home.0.join("outside"));
    for dir in [tree.join("docs/design"), outside.join("design")] {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("home.png"), b"png")?;
    }
    let svc = test_service()?;
    let images = [tree.join("docs/design/home.png").to_string_lossy().into_owned()];
    let stage = drover_core::flow::PreImplStage::Design;
    let (ask, _) =
        svc.with_store_ro(|s| s.open_stage_approval_ask("demo", 3, stage, "Approve?", &images, "drive"))??;
    let (app, _) = build_router_with_ui(svc, None);
    let uri = format!("/api/v1/asks/{}/images/home.png", ask.id);
    assert_eq!(status(&app, &uri).await?, StatusCode::OK);
    std::fs::rename(tree.join("docs"), tree.join("moved"))?;
    std::os::unix::fs::symlink(&outside, tree.join("docs"))?;
    assert_eq!(status(&app, &uri).await?, StatusCode::NOT_FOUND);
    Ok(())
}
