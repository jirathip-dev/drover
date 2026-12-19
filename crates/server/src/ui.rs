use crate::api::AppState;
use axum::response::Html;
use axum::routing::get;
use axum::Router;

const INDEX_HTML: &str = include_str!("../web/index.html");

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(index))
        .route("/play", get(index))
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}
