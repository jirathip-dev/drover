use crate::api::AppState;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use std::path::PathBuf;

const INDEX_HTML: &str = include_str!("../web/index.html");

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(index))
        .route("/play", get(index))
        .route("/assets/{*path}", get(asset))
}

fn read_ui_file(ui_dir: &Option<PathBuf>, rel: &str) -> Option<Vec<u8>> {
    let dir = ui_dir.as_ref()?;
    if rel.contains("..") || rel.starts_with('/') {
        return None;
    }
    std::fs::read(dir.join(rel)).ok()
}

fn content_type_for(rel: &str) -> &'static str {
    if rel.ends_with(".js") || rel.ends_with(".mjs") {
        "application/javascript; charset=utf-8"
    } else if rel.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if rel.ends_with(".svg") {
        "image/svg+xml"
    } else if rel.ends_with(".json") {
        "application/json"
    } else if rel.ends_with(".png") {
        "image/png"
    } else if rel.ends_with(".html") {
        "text/html; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

async fn index(State(st): State<AppState>) -> Response {
    if let Some(bytes) = read_ui_file(&st.ui_dir, "index.html") {
        return ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], bytes).into_response();
    }
    Html(INDEX_HTML).into_response()
}

async fn asset(State(st): State<AppState>, Path(path): Path<String>) -> Response {
    let Some(bytes) = read_ui_file(&st.ui_dir, &path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type_for(&path))
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
