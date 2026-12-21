use crate::api::AppState;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use std::path::Path as FsPath;

const INDEX_HTML: &str = include_str!("../web/index.html");
const SW_JS: &str = include_str!("../web/sw.js");

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(index))
        .route("/play", get(redirect_root))
        .route("/sw.js", get(sw_js))
        .route("/{file}", get(root_file))
        .route("/packs/{*path}", get(pack_asset))
        .route("/schemes/{*path}", get(scheme_asset))
        .route("/assets/{*path}", get(asset))
}

fn read_ui_file(ui_dir: Option<&FsPath>, rel: &str) -> Option<Vec<u8>> {
    let dir = ui_dir?;
    if rel.contains("..") || rel.starts_with('/') {
        return None;
    }
    std::fs::read(dir.join(rel)).ok()
}

fn content_type_for(rel: &str) -> &'static str {
    let ext = FsPath::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("json") => "application/json; charset=utf-8",
        Some("png") => "image/png",
        Some("webmanifest") => "application/manifest+json; charset=utf-8",
        Some("ico") => "image/x-icon",
        Some("html") => "text/html; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn ok_response(bytes: Vec<u8>, content_type: &'static str, cache: &'static str) -> Response {
    (
        [(header::CONTENT_TYPE, content_type), (header::CACHE_CONTROL, cache)],
        Body::from(bytes),
    )
        .into_response()
}

fn serve_rel(ui_dir: Option<&FsPath>, rel: &str) -> Response {
    match read_ui_file(ui_dir, rel) {
        Some(bytes) => ok_response(bytes, content_type_for(rel), "no-store, must-revalidate"),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn redirect_root() -> Redirect {
    Redirect::temporary("/")
}

async fn index(State(st): State<AppState>) -> Response {
    match read_ui_file(st.ui_dir.as_deref(), "index.html") {
        Some(bytes) => ok_response(bytes, "text/html; charset=utf-8", "no-store, must-revalidate"),
        None => Html(INDEX_HTML).into_response(),
    }
}

/// Served from the site root so its scope covers the whole UI; `--ui-dir`'s own `sw.js` wins.
async fn sw_js(State(st): State<AppState>) -> Response {
    let bytes = read_ui_file(st.ui_dir.as_deref(), "sw.js").unwrap_or_else(|| SW_JS.as_bytes().to_vec());
    ok_response(bytes, "application/javascript; charset=utf-8", "no-cache")
}

async fn pack_asset(State(st): State<AppState>, Path(path): Path<String>) -> Response {
    serve_rel(st.ui_dir.as_deref(), &format!("packs/{path}"))
}

async fn scheme_asset(State(st): State<AppState>, Path(path): Path<String>) -> Response {
    serve_rel(st.ui_dir.as_deref(), &format!("schemes/{path}"))
}

async fn asset(State(st): State<AppState>, Path(path): Path<String>) -> Response {
    serve_rel(st.ui_dir.as_deref(), &path)
}

async fn root_file(State(st): State<AppState>, Path(file): Path<String>) -> Response {
    if file.contains('/') || file.contains('\\') {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_rel(st.ui_dir.as_deref(), &file)
}
