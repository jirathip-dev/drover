use anyhow::{anyhow, Result};
use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use drover_core::config::Config;
use drover_core::pets::fixtures::{pet_zip, png};
use drover_core::pets::MAX_PET_FILE_BYTES;
use drover_core::DroverService;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;

struct Site {
    home: PathBuf,
    app: Router,
}

impl Drop for Site {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.home));
    }
}

impl Site {
    fn new(label: &str) -> Result<Self> {
        let home = std::env::temp_dir().join(format!("drover-pets-api-{label}-{}", std::process::id()));
        std::fs::create_dir(&home)?;
        let svc = DroverService::open(Config {
            state_db: home.join("drover.db"),
            ..Config::default()
        })?;
        let app = crate::router_with_state(crate::app_state(Arc::new(svc), None));
        Ok(Self { home, app })
    }

    async fn send(&self, req: Request<Body>) -> Result<(StatusCode, HeaderMap, Vec<u8>)> {
        let resp = self.app.clone().oneshot(req).await?;
        let (parts, body) = resp.into_parts();
        Ok((parts.status, parts.headers, to_bytes(body, usize::MAX).await?.to_vec()))
    }

    async fn call(&self, method: &str, path: &str, kind: &str, body: Vec<u8>) -> Result<(StatusCode, Value)> {
        let req = Request::builder().method(method).uri(path);
        let req = req.header(header::CONTENT_TYPE, kind).body(Body::from(body))?;
        let (status, _, body) = self.send(req).await?;
        Ok((status, serde_json::from_slice(&body)?))
    }

    async fn call_json(&self, method: &str, path: &str, body: Value) -> Result<(StatusCode, Value)> {
        self.call(method, path, "application/json", body.to_string().into_bytes())
            .await
    }
}

fn fox() -> Vec<u8> {
    pet_zip(r#"{"id": "fox", "displayName": "Fox"}"#, "p.png", &png(1536, 2288, &[]))
}

#[tokio::test]
async fn a_pet_is_uploaded_chosen_and_removed() -> Result<()> {
    let site = Site::new("life")?;
    let (status, list) = site.call_json("GET", "/api/v1/pets", json!({})).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["default"], "horse");
    assert_eq!(
        list["agents"],
        json!({"antigravity": "drop", "claude": "horse", "codex": "horse"})
    );
    assert_eq!(list["pets"].as_array().map(Vec::len), Some(4));

    let (status, pet) = site.call("POST", "/api/v1/pets", "application/zip", fox()).await?;
    assert_eq!(status, StatusCode::OK, "{pet}");
    assert_eq!(
        (&pet["id"], &pet["name"], &pet["rows"]),
        (&json!("fox"), &json!("Fox"), &json!(11))
    );
    let (status, _) = site.call("POST", "/api/v1/pets", "application/zip", fox()).await?;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, list) = site
        .call_json("PUT", "/api/v1/pets/agents/claude", json!({"pet": "fox"}))
        .await?;
    assert_eq!((status, &list["agents"]["claude"]), (StatusCode::OK, &json!("fox")));
    let (status, _) = site
        .call_json("PUT", "/api/v1/pets/agents/claude", json!({"pet": "wolf"}))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, list) = site.call_json("DELETE", "/api/v1/pets/fox", json!({})).await?;
    assert_eq!((status, &list["agents"]["claude"]), (StatusCode::OK, &json!("horse")));
    for (id, want) in [("fox", StatusCode::NOT_FOUND), ("horse", StatusCode::CONFLICT)] {
        let (status, _) = site
            .call_json("DELETE", &format!("/api/v1/pets/{id}"), json!({}))
            .await?;
        assert_eq!(status, want, "{id}");
    }
    Ok(())
}

#[tokio::test]
async fn every_accepted_id_has_a_sheet_that_loads() -> Result<()> {
    let site = Site::new("ids")?;
    for (id, accepted) in [("agents", false), ("agent", true), ("agents-2", true), ("sheet", true)] {
        let zip = pet_zip(&format!(r#"{{"id": "{id}"}}"#), "p.png", &png(1536, 1872, &[]));
        let (status, pet) = site.call("POST", "/api/v1/pets", "application/zip", zip).await?;
        let want = if accepted {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        };
        assert_eq!(status, want, "{id}: {pet}");
    }
    let (_, list) = site.call_json("GET", "/api/v1/pets", json!({})).await?;
    let pets = list["pets"].as_array().ok_or_else(|| anyhow!("no pets"))?;
    assert_eq!(pets.len(), 7);
    for pet in pets {
        let path = pet["sheet"].as_str().ok_or_else(|| anyhow!("no sheet"))?;
        let (status, _, _) = site.send(Request::builder().uri(path).body(Body::empty())?).await?;
        assert_eq!(status, StatusCode::OK, "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn a_sheet_is_cached_by_its_version_and_served_only_as_a_picture() -> Result<()> {
    let site = Site::new("sheet")?;
    let (_, list) = site.call_json("GET", "/api/v1/pets", json!({})).await?;
    let path = list["pets"][0]["sheet"].as_str().ok_or_else(|| anyhow!("no sheet"))?;
    let get = |path: &str| Request::builder().uri(path);
    let (status, headers, body) = site.send(get(path).body(Body::empty())?).await?;
    assert_eq!(
        (status, &headers[header::CONTENT_TYPE]),
        (StatusCode::OK, &"image/png".parse()?)
    );
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(headers[header::CACHE_CONTROL], "public, max-age=31536000, immutable");
    assert!(body.starts_with(b"\x89PNG"));

    let tag = &headers[header::ETAG];
    let bare = get("/api/v1/pets/horse/sheet").header(header::IF_NONE_MATCH, tag);
    let (status, headers, body) = site.send(bare.body(Body::empty())?).await?;
    assert_eq!((status, body.len()), (StatusCode::NOT_MODIFIED, 0));
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    for path in [
        "/api/v1/pets/wolf/sheet",
        "/api/v1/pets/..%2Fdrover.db/sheet",
        "/api/v1/pets/horse/pet.json",
    ] {
        let (status, _, _) = site.send(get(path).body(Body::empty())?).await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn bad_uploads_and_inside_links_are_refused() -> Result<()> {
    let site = Site::new("refuse")?;
    for url in [
        "http://127.0.0.1:1/a.zip",
        "http://10.0.0.1/a.zip",
        "http://100.100.100.100/a.zip",
    ] {
        let (status, body) = site.call_json("POST", "/api/v1/pets", json!({"url": url})).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url} {body}");
    }
    let too_big = vec![0; MAX_PET_FILE_BYTES + 1];
    for (kind, body, want) in [
        ("application/zip", b"hello".to_vec(), StatusCode::BAD_REQUEST),
        ("application/json", b"{}".to_vec(), StatusCode::BAD_REQUEST),
        ("text/plain", fox(), StatusCode::UNSUPPORTED_MEDIA_TYPE),
        ("application/zip", too_big, StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let (status, body) = site.call("POST", "/api/v1/pets", kind, body).await?;
        assert_eq!(status, want, "{kind} {body}");
        assert!(body["error"].is_string(), "{body}");
    }
    assert!(!site.home.join("pets").exists());
    Ok(())
}
