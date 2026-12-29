use super::{blocking, ApiError, AppState, JsonRes};
use axum::extract::{Path, Query, State};
use axum::Json;
use drover_core::shed::NotOurLane;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
pub(super) struct TailQuery {
    lines: Option<usize>,
}

pub(super) async fn lane_tail(
    State(st): State<AppState>,
    Path(name): Path<String>,
    Query(q): Query<TailQuery>,
) -> JsonRes {
    let lane = name.clone();
    let tail = blocking(&st, move |svc| svc.read_lane_tail(&lane, q.lines.unwrap_or(120)))
        .await?
        .map_err(|err| {
            if err.is::<NotOurLane>() {
                ApiError::bad_request_err(err)
            } else {
                ApiError::internal(err)
            }
        })?;
    Ok(Json(json!({ "name": name, "tail": tail })))
}

#[cfg(test)]
mod tests;
