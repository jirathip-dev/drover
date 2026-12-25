use crate::api::{ApiError, AppState};
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use drover_core::pets::{Pet, PetError, PetList, PetSource, MAX_PET_FILE_BYTES};
use drover_core::DroverService;
use serde::Deserialize;

pub(crate) fn router() -> Router<AppState> {
    let add = post(pet_add).layer(DefaultBodyLimit::max(MAX_PET_FILE_BYTES));
    Router::new()
        .route("/api/v1/pets", get(pets_list).merge(add))
        .route("/api/v1/pets/{id}", delete(pet_remove))
        .route("/api/v1/pets/{id}/sheet", get(pet_sheet))
        .route("/api/v1/pets/agents/{agent}", put(pet_choose))
}

#[derive(Deserialize)]
struct ChooseBody {
    pet: String,
}

#[derive(Deserialize)]
struct LinkBody {
    url: String,
}

#[derive(Deserialize)]
struct SheetQuery {
    v: Option<String>,
}

impl From<PetError> for ApiError {
    fn from(err: PetError) -> Self {
        let status = match &err {
            PetError::Refused(_) => StatusCode::BAD_REQUEST,
            PetError::Missing(_) => StatusCode::NOT_FOUND,
            PetError::Conflict(_) => StatusCode::CONFLICT,
            PetError::Download(_) => StatusCode::BAD_GATEWAY,
            PetError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self(status, err.to_string())
    }
}

async fn call<T: Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&DroverService) -> Result<T, PetError> + Send + 'static,
) -> Result<T, ApiError> {
    Ok(crate::api::blocking(st, move |svc| f(svc)).await??)
}

async fn change<T: Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&DroverService) -> Result<T, PetError> + Send + 'static,
) -> Result<Json<T>, ApiError> {
    let done = call(st, f).await?;
    st.notify();
    Ok(Json(done))
}

async fn pets_list(State(st): State<AppState>) -> Result<Json<PetList>, ApiError> {
    call(&st, DroverService::pets).await.map(Json)
}

async fn pet_choose(
    State(st): State<AppState>,
    Path(agent): Path<String>,
    Json(body): Json<ChooseBody>,
) -> Result<Json<PetList>, ApiError> {
    change(&st, move |svc| svc.choose_pet(&agent, &body.pet)).await
}

async fn pet_remove(State(st): State<AppState>, Path(id): Path<String>) -> Result<Json<PetList>, ApiError> {
    change(&st, move |svc| svc.remove_pet(&id)).await
}

async fn pet_add(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<Pet>, ApiError> {
    let body = body.map_err(|e| ApiError(e.status(), e.body_text()))?;
    let sent = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let kind = sent.and_then(|v| v.split(';').next()).unwrap_or_default().trim();
    let source = match kind.to_ascii_lowercase().as_str() {
        "application/json" => {
            let link: LinkBody =
                serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))?;
            PetSource::Link(link.url)
        }
        "application/zip" | "application/x-zip-compressed" | "application/octet-stream" => {
            PetSource::Zip(body.to_vec())
        }
        _ => {
            return Err(ApiError(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "send application/json with a url, or application/zip".into(),
            ))
        }
    };
    change(&st, move |svc| svc.add_pet(source)).await
}

async fn pet_sheet(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<SheetQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let sheet = call(&st, move |svc| svc.pet_sheet(&id)).await?;
    let etag = format!("\"{}\"", sheet.version);
    let cache = if query.v.as_deref() == Some(sheet.version.as_str()) {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let known = headers.get(header::IF_NONE_MATCH).is_some_and(|v| v == etag.as_str());
    let caching = [(header::ETAG, etag), (header::CACHE_CONTROL, cache.to_string())];
    if known {
        return Ok((StatusCode::NOT_MODIFIED, caching).into_response());
    }
    let content = [
        (header::CONTENT_TYPE, sheet.content_type),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((caching, content, sheet.bytes.into_owned()).into_response())
}

#[cfg(test)]
mod tests;
