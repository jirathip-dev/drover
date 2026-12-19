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
        .route("/board.css", get(board_css))
        .route("/app.js", get(app_js))
        .route("/scene.js", get(scene_js))
        .route("/sw.js", get(sw_js))
        .route("/build.js", get(build_js))
        .route("/{file}", get(root_file))
        .route("/manifest.webmanifest", get(manifest))
        .route("/icon-180.png", get(icon_180))
        .route("/icon-192.png", get(icon_192))
        .route("/icon-512.png", get(icon_512))
        .route("/favicon.ico", get(favicon))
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

fn serve_rel(ui_dir: Option<&FsPath>, rel: &str) -> Response {
    let Some(bytes) = read_ui_file(ui_dir, rel) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type_for(rel))
        .header(header::CACHE_CONTROL, "no-store, must-revalidate")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn redirect_root() -> Redirect {
    Redirect::temporary("/")
}

async fn index(State(st): State<AppState>) -> Response {
    if let Some(bytes) = read_ui_file(st.ui_dir.as_deref(), "index.html") {
        return (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store, must-revalidate"),
            ],
            bytes,
        )
            .into_response();
    }
    Html(INDEX_HTML).into_response()
}

async fn board_css(State(st): State<AppState>) -> Response {
    serve_rel(st.ui_dir.as_deref(), "board.css")
}

async fn app_js(State(st): State<AppState>) -> Response {
    serve_rel(st.ui_dir.as_deref(), "app.js")
}

async fn scene_js(State(st): State<AppState>) -> Response {
    serve_rel(st.ui_dir.as_deref(), "scene.js")
}

/// Served from the site root so its scope covers the whole UI; `--ui-dir`'s own `sw.js` wins.
async fn sw_js(State(st): State<AppState>) -> Response {
    let bytes = read_ui_file(st.ui_dir.as_deref(), "sw.js").unwrap_or_else(|| SW_JS.as_bytes().to_vec());
    (
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        bytes,
    )
        .into_response()
}

async fn manifest(State(st): State<AppState>) -> Response {
    serve_rel(st.ui_dir.as_deref(), "manifest.webmanifest")
}

async fn icon_180(State(st): State<AppState>) -> Response {
    serve_rel(st.ui_dir.as_deref(), "icon-180.png")
}

async fn icon_192(State(st): State<AppState>) -> Response {
    serve_rel(st.ui_dir.as_deref(), "icon-192.png")
}

async fn icon_512(State(st): State<AppState>) -> Response {
    serve_rel(st.ui_dir.as_deref(), "icon-512.png")
}

async fn favicon(State(st): State<AppState>) -> Response {
    serve_rel(st.ui_dir.as_deref(), "favicon.ico")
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

async fn build_js(State(st): State<AppState>) -> Response {
    serve_rel(st.ui_dir.as_deref(), "build.js")
}

async fn root_file(State(st): State<AppState>, Path(file): Path<String>) -> Response {
    if file.contains('/') || file.contains('\\') {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_rel(st.ui_dir.as_deref(), &file)
}
