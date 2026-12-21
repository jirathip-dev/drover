use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use drover_core::DroverService;
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

pub(crate) const DEFAULT_JOB_WATCH_POLL: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub struct AppState {
    pub service: Arc<DroverService>,
    pub events_tx: broadcast::Sender<()>,
    pub ui_dir: Option<PathBuf>,
    /// Drive kicks the daemon's drive loop acts on.
    pub(crate) kicks: Arc<crate::kick::Kicks>,
    /// Poll cadence for watching spawned agent job lanes so SSE completion updates fire even when `--drive-secs 0`.
    pub(crate) job_watch_poll: Duration,
}

impl AppState {
    pub(crate) fn notify(&self) {
        drop(self.events_tx.send(()));
    }
}

pub struct ApiError(pub StatusCode, pub String);

impl ApiError {
    #[must_use]
    pub fn internal(err: impl std::fmt::Display) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
    }

    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, msg.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

/// Runs `f` on the blocking pool: service calls take the store lock or shell out, and must never park the async
/// workers that serve `/api/v1/health`, the UI assets and the event stream. The outer error is a panicked task.
async fn blocking<T: Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&DroverService) -> anyhow::Result<T> + Send + 'static,
) -> Result<anyhow::Result<T>, ApiError> {
    let svc = Arc::clone(&st.service);
    tokio::task::spawn_blocking(move || f(&svc))
        .await
        .map_err(ApiError::internal)
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/status", get(status))
        .route("/api/v1/stats", get(stats))
        .route("/api/v1/setup", get(setup_snapshot))
        .route("/api/v1/jobs", get(jobs_list))
        .route("/api/v1/jobs/{repo}/{job}/run", post(job_run))
        .route("/api/v1/issues", get(all_issues_list))
        .route("/api/v1/queue", get(queue_list).post(queue_add))
        .route("/api/v1/queue/adopt", post(queue_adopt))
        .route("/api/v1/queue/{repo}/{issue}", delete(queue_remove))
        .route("/api/v1/queue/{repo}/reorder", post(queue_reorder))
        .route("/api/v1/queue/{repo}/{issue}/blockers", post(queue_blockers))
        .route("/api/v1/queue/{repo}/{issue}/park", post(queue_park))
        .route("/api/v1/lanes", get(lanes_list))
        .route("/api/v1/lanes/{name}/tail", get(lane_tail))
        .route("/api/v1/lanes/{name}/stop", post(lane_stop))
        .route("/api/v1/lanes/{name}/kill", post(lane_kill))
        .route("/api/v1/asks", get(asks_list).post(ask_create))
        .route("/api/v1/asks/{id}/answer", post(ask_answer))
        .route("/api/v1/asks/{id}/images/{name}", get(ask_image))
        .route("/api/v1/events", get(events_list))
        .route("/api/v1/repos/{repo}/pause", post(repo_pause))
        .route("/api/v1/repos/{repo}/issues", get(issues_list).post(issue_create))
        .route("/api/v1/repos/{repo}/prs", get(prs_list))
        .route("/api/v1/repos/{repo}/prs/{number}/diff", get(pr_diff))
        .route("/api/v1/repos/{repo}/prs/{pr}/ready", post(pr_mark_ready))
        .route("/api/v1/repos/{repo}/pulls/{pr}/ready", post(pr_mark_ready))
        .route("/api/v1/drive", post(drive_now))
        .route("/api/v1/ops/mirror-sync", post(ops_mirror_sync))
        .route("/api/v1/ops/mirror-watch", post(ops_mirror_watch))
        .route("/api/v1/ops/housekeep", post(ops_housekeep))
        .route("/api/v1/ops/jobs-run", post(ops_jobs_run))
        .route("/api/v1/hooks/{repo}", post(hook_trigger))
        .route("/api/v1/push/vapid-key", get(push_vapid_key))
        .route("/api/v1/push/subscribe", post(push_subscribe).delete(push_unsubscribe))
        .route("/api/v1/stream", get(stream))
}

/// `sha` names the build serving, so `drover self-update` can tell the restarted serve from the old one.
async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION"), "sha": drover_core::BUILD_SHA }))
}

async fn stats(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let s = blocking(&st, DroverService::stats).await?.map_err(ApiError::internal)?;
    let v = serde_json::to_value(s).map_err(ApiError::internal)?;
    Ok(Json(v))
}

async fn setup_snapshot(State(st): State<AppState>, Query(q): Query<RepoFilter>) -> Result<Json<Value>, ApiError> {
    let snap = blocking(&st, move |svc| svc.setup_snapshot(q.repo.as_deref()))
        .await?
        .map_err(ApiError::bad_request_from_err)?;
    let v = serde_json::to_value(snap).map_err(ApiError::internal)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct AllIssuesQuery {
    repo: Option<String>,
    open: Option<bool>,
}

async fn all_issues_list(State(st): State<AppState>, Query(q): Query<AllIssuesQuery>) -> Result<Json<Value>, ApiError> {
    let svc = Arc::clone(&st.service);
    let open = q.open.unwrap_or(true);
    let repo = q.repo;
    let issues = tokio::task::spawn_blocking(move || svc.list_all_issues(repo.as_deref(), open))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::bad_request_from_err)?;
    let v = serde_json::to_value(issues).map_err(ApiError::internal)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct StatusQuery {
    done_hours: Option<u64>,
}

async fn status(State(st): State<AppState>, Query(q): Query<StatusQuery>) -> Result<Json<Value>, ApiError> {
    let done_hours = q.done_hours.unwrap_or(drover_core::model::DEFAULT_DONE_HOURS);
    let snap = blocking(&st, move |svc| svc.status_with_done_hours(done_hours))
        .await?
        .map_err(ApiError::internal)?;
    let v = serde_json::to_value(snap).map_err(ApiError::internal)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct QueueQuery {
    repo: Option<String>,
    all: Option<bool>,
    done_hours: Option<u64>,
}

async fn queue_list(State(st): State<AppState>, Query(q): Query<QueueQuery>) -> Result<Json<Value>, ApiError> {
    let all = q.all.unwrap_or(false);
    if let Some(done_hours) = q.done_hours {
        let (items, recent_done) = blocking(&st, move |svc| {
            let repo = q.repo.as_deref();
            let items = svc.queue_list(repo, all)?;
            let recent_done = svc.recent_done(repo, done_hours)?;
            Ok((items, recent_done))
        })
        .await?
        .map_err(ApiError::internal)?;
        return Ok(Json(json!({
            "items": items,
            "recent_done": recent_done,
            "done_hours": done_hours,
        })));
    }
    let items = blocking(&st, move |svc| svc.queue_list(q.repo.as_deref(), all))
        .await?
        .map_err(ApiError::internal)?;
    let v = serde_json::to_value(items).map_err(ApiError::internal)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct QueueAddBody {
    repo: String,
    issue: u64,
    actor: Option<String>,
    /// Queue it as a spike (drover#2).
    #[serde(default)]
    spike: bool,
    /// A spike's time box in seconds; default: the repo's `spike_timebox_secs`.
    #[serde(default)]
    spike_timebox_secs: Option<u64>,
    /// Adopt an existing open same-repo PR targeting the repo's integration branch.
    #[serde(default)]
    from_pr: Option<u64>,
}

async fn queue_add(State(st): State<AppState>, Json(body): Json<QueueAddBody>) -> Result<Json<Value>, ApiError> {
    let item = blocking(&st, move |svc| {
        let actor = body.actor.as_deref().unwrap_or("http");
        if body.spike && body.from_pr.is_some() {
            return Err(anyhow::anyhow!("`spike` and `from_pr` cannot be combined"));
        }
        if body.spike {
            svc.queue_add_spike(&body.repo, body.issue, body.spike_timebox_secs, actor)
        } else if body.spike_timebox_secs.is_some() {
            Err(anyhow::anyhow!("`spike_timebox_secs` needs `\"spike\": true`"))
        } else if let Some(pr_number) = body.from_pr {
            svc.queue_add_from_pr(&body.repo, body.issue, pr_number, actor)
        } else {
            svc.queue_add(&body.repo, body.issue, actor)
        }
    })
    .await?
    .map_err(ApiError::bad_request_from_err)?;
    st.notify();
    let v = serde_json::to_value(item).map_err(ApiError::internal)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct QueueAdoptBody {
    repo: String,
    issue: u64,
    #[serde(alias = "pr_number", alias = "from_pr")]
    pr: u64,
    actor: Option<String>,
}

async fn queue_adopt(State(st): State<AppState>, Json(body): Json<QueueAdoptBody>) -> Result<Json<Value>, ApiError> {
    let item = blocking(&st, move |svc| {
        let actor = body.actor.as_deref().unwrap_or("http");
        svc.queue_add_from_pr(&body.repo, body.issue, body.pr, actor)
    })
    .await?
    .map_err(ApiError::bad_request_from_err)?;
    st.notify();
    let v = serde_json::to_value(item).map_err(ApiError::internal)?;
    Ok(Json(v))
}

impl ApiError {
    fn bad_request_from_err(err: impl std::fmt::Display) -> Self {
        Self(StatusCode::BAD_REQUEST, err.to_string())
    }
}

async fn queue_remove(
    State(st): State<AppState>,
    Path((repo, issue)): Path<(String, u64)>,
) -> Result<Json<Value>, ApiError> {
    let removed = blocking(&st, move |svc| svc.queue_remove(&repo, issue, "http"))
        .await?
        .map_err(ApiError::internal)?;
    st.notify();
    Ok(Json(json!({ "removed": removed })))
}

#[derive(Deserialize)]
struct ReorderBody {
    order: Vec<u64>,
    actor: Option<String>,
}

async fn queue_reorder(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Json(body): Json<ReorderBody>,
) -> Result<Json<Value>, ApiError> {
    blocking(&st, move |svc| {
        svc.queue_reorder(&repo, &body.order, body.actor.as_deref().unwrap_or("http"))
    })
    .await?
    .map_err(ApiError::bad_request_from_err)?;
    st.notify();
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct BlockersBody {
    blockers: Vec<u64>,
    actor: Option<String>,
}

async fn queue_blockers(
    State(st): State<AppState>,
    Path((repo, issue)): Path<(String, u64)>,
    Json(body): Json<BlockersBody>,
) -> Result<Json<Value>, ApiError> {
    blocking(&st, move |svc| {
        svc.queue_set_blockers(&repo, issue, &body.blockers, body.actor.as_deref().unwrap_or("http"))
    })
    .await?
    .map_err(ApiError::bad_request_from_err)?;
    st.notify();
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ParkBody {
    parked: bool,
    actor: Option<String>,
}

async fn queue_park(
    State(st): State<AppState>,
    Path((repo, issue)): Path<(String, u64)>,
    Json(body): Json<ParkBody>,
) -> Result<Json<Value>, ApiError> {
    let parked = body.parked;
    let changed = blocking(&st, move |svc| {
        svc.queue_set_parked(&repo, issue, parked, body.actor.as_deref().unwrap_or("http"))
    })
    .await?
    .map_err(ApiError::bad_request_from_err)?;
    st.notify();
    Ok(Json(json!({ "ok": true, "parked": parked, "changed": changed })))
}

#[derive(Deserialize)]
struct RepoFilter {
    repo: Option<String>,
}

async fn lanes_list(State(st): State<AppState>, Query(q): Query<RepoFilter>) -> Result<Json<Value>, ApiError> {
    let lanes = blocking(&st, move |svc| svc.list_lanes(q.repo.as_deref()))
        .await?
        .map_err(ApiError::internal)?;
    let v = serde_json::to_value(lanes).map_err(ApiError::internal)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct TailQuery {
    lines: Option<usize>,
}

async fn lane_tail(
    State(st): State<AppState>,
    Path(name): Path<String>,
    Query(q): Query<TailQuery>,
) -> Result<Json<Value>, ApiError> {
    let lane = name.clone();
    let tail = blocking(&st, move |svc| svc.read_lane_tail(&lane, q.lines.unwrap_or(120)))
        .await?
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "name": name, "tail": tail })))
}

#[derive(Deserialize, Default)]
struct LaneControlBody {
    actor: Option<String>,
}

async fn lane_stop(
    State(st): State<AppState>,
    Path(name): Path<String>,
    body: Option<Json<LaneControlBody>>,
) -> Result<Json<Value>, ApiError> {
    let actor = body.and_then(|b| b.0.actor).unwrap_or_else(|| "http".into());
    let lane = name.clone();
    blocking(&st, move |svc| svc.stop_lane(&lane, &actor))
        .await?
        .map_err(ApiError::bad_request_from_err)?;
    st.notify();
    Ok(Json(json!({ "ok": true, "name": name, "action": "stop" })))
}

async fn lane_kill(
    State(st): State<AppState>,
    Path(name): Path<String>,
    body: Option<Json<LaneControlBody>>,
) -> Result<Json<Value>, ApiError> {
    let actor = body.and_then(|b| b.0.actor).unwrap_or_else(|| "http".into());
    let lane = name.clone();
    blocking(&st, move |svc| svc.kill_lane(&lane, &actor))
        .await?
        .map_err(ApiError::bad_request_from_err)?;
    st.notify();
    Ok(Json(json!({ "ok": true, "name": name, "action": "kill" })))
}

#[derive(Deserialize)]
struct AsksQuery {
    repo: Option<String>,
    open: Option<bool>,
}

async fn asks_list(State(st): State<AppState>, Query(q): Query<AsksQuery>) -> Result<Json<Value>, ApiError> {
    let asks = blocking(&st, move |svc| svc.list_asks(q.repo.as_deref(), q.open.unwrap_or(true)))
        .await?
        .map_err(ApiError::internal)?;
    let v = serde_json::to_value(asks).map_err(ApiError::internal)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct AskCreateBody {
    repo: String,
    issue: Option<u64>,
    kind: Option<String>,
    question: String,
    #[serde(default)]
    options: Vec<String>,
    actor: Option<String>,
}

async fn ask_create(State(st): State<AppState>, Json(body): Json<AskCreateBody>) -> Result<Json<Value>, ApiError> {
    if body.question.trim().is_empty() {
        return Err(ApiError::bad_request("question is required"));
    }
    let ask = blocking(&st, move |svc| {
        let kind = body.kind.as_deref().unwrap_or("owner");
        let actor = body.actor.as_deref().unwrap_or("http");
        svc.create_ask(&body.repo, body.issue, kind, &body.question, &body.options, actor)
    })
    .await?
    .map_err(ApiError::internal)?;
    st.notify();
    let v = serde_json::to_value(ask).map_err(ApiError::internal)?;
    Ok(Json(v))
}

/// An image attached to an ask (a stage approval ask's mockup), by file name. Unknown asks and names are a 404.
async fn ask_image(State(st): State<AppState>, Path((id, name)): Path<(String, String)>) -> Result<Response, ApiError> {
    let svc = Arc::clone(&st.service);
    let lookup = name.clone();
    let bytes = tokio::task::spawn_blocking(move || svc.ask_image(&id, &lookup))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no image `{name}` on this ask")))?;
    let content_type = if name.to_ascii_lowercase().ends_with(".png") {
        "image/png"
    } else {
        "application/octet-stream"
    };
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, content_type),
            (axum::http::header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Deserialize)]
struct AskAnswerBody {
    choice: String,
    actor: Option<String>,
}

async fn ask_answer(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<AskAnswerBody>,
) -> Result<Json<Value>, ApiError> {
    if body.choice.trim().is_empty() {
        return Err(ApiError::bad_request("choice is required"));
    }
    let ask = blocking(&st, move |svc| {
        svc.answer_ask(&id, &body.choice, body.actor.as_deref().unwrap_or("owner"))
    })
    .await?
    .map_err(ApiError::bad_request_from_err)?;
    st.notify();
    let v = serde_json::to_value(ask).map_err(ApiError::internal)?;
    Ok(Json(v))
}

async fn push_vapid_key(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let (key, enabled) = blocking(&st, |svc| Ok((svc.push_vapid_public_key()?, svc.push_enabled()?)))
        .await?
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "key": key, "enabled": enabled })))
}

#[derive(Deserialize)]
struct PushKeys {
    p256dh: String,
    auth: String,
}

/// `PushSubscription.toJSON()` plus an optional device `label`.
#[derive(Deserialize)]
struct PushSubscribeBody {
    endpoint: String,
    keys: PushKeys,
    label: Option<String>,
    actor: Option<String>,
}

async fn push_subscribe(
    State(st): State<AppState>,
    Json(body): Json<PushSubscribeBody>,
) -> Result<Json<Value>, ApiError> {
    let sub = drover_core::push::PushSubscription {
        endpoint: body.endpoint,
        p256dh: body.keys.p256dh,
        auth: body.keys.auth,
        label: body.label.filter(|l| !l.trim().is_empty()),
        created_at: 0,
    };
    let actor = body.actor.unwrap_or_else(|| "http".into());
    let svc = Arc::clone(&st.service);
    let (saved, enabled) = tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
        let saved = svc
            .push_subscribe(&sub, &actor)
            .map_err(ApiError::bad_request_from_err)?;
        let enabled = svc.push_enabled().map_err(ApiError::internal)?;
        Ok((saved, enabled))
    })
    .await
    .map_err(ApiError::internal)??;
    st.notify();
    Ok(Json(json!({
        "subscribed": true,
        "enabled": enabled,
        "label": saved.label,
        "created_at": saved.created_at,
    })))
}

#[derive(Deserialize)]
struct PushUnsubscribeBody {
    endpoint: String,
    actor: Option<String>,
}

async fn push_unsubscribe(
    State(st): State<AppState>,
    Json(body): Json<PushUnsubscribeBody>,
) -> Result<Json<Value>, ApiError> {
    let removed = blocking(&st, move |svc| {
        svc.push_unsubscribe(&body.endpoint, body.actor.as_deref().unwrap_or("http"))
    })
    .await?
    .map_err(ApiError::internal)?;
    st.notify();
    Ok(Json(json!({ "removed": removed })))
}

/// Events `GET /api/v1/events` returns when the request has no `limit`.
const DEFAULT_EVENTS_PAGE: usize = 150;

#[derive(Deserialize)]
struct EventsQuery {
    repo: Option<String>,
    limit: Option<usize>,
    /// Page back: only events with a `seq` strictly below this.
    before_seq: Option<i64>,
    /// Comma-separated event kinds to keep, e.g. `review-verdict,verify-verdict`.
    kind: Option<String>,
}

/// The kinds of a comma-separated `kind` query value; blanks are dropped, so an empty value filters nothing.
fn parse_kinds(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(String::from)
        .collect()
}

async fn events_list(State(st): State<AppState>, Query(q): Query<EventsQuery>) -> Result<Json<Value>, ApiError> {
    let kinds = parse_kinds(q.kind.as_deref());
    let limit = q
        .limit
        .unwrap_or(DEFAULT_EVENTS_PAGE)
        .min(drover_core::db::MAX_EVENTS_PAGE);
    let svc = Arc::clone(&st.service);
    let repo = q.repo;
    let evs = tokio::task::spawn_blocking(move || svc.list_events(repo.as_deref(), q.before_seq, &kinds, limit))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;
    let v = serde_json::to_value(evs).map_err(ApiError::internal)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct OpenFilter {
    open: Option<bool>,
}

#[derive(Deserialize)]
struct RepoPauseBody {
    paused: bool,
    actor: Option<String>,
}

async fn repo_pause(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Json(body): Json<RepoPauseBody>,
) -> Result<Json<Value>, ApiError> {
    let info = blocking(&st, move |svc| {
        svc.set_repo_paused(&repo, body.paused, body.actor.as_deref().unwrap_or("http"))
    })
    .await?
    .map_err(ApiError::bad_request_from_err)?;
    st.notify();
    let v = serde_json::to_value(info).map_err(ApiError::internal)?;
    Ok(Json(v))
}

async fn issues_list(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Query(q): Query<OpenFilter>,
) -> Result<Json<Value>, ApiError> {
    let svc = Arc::clone(&st.service);
    let open = q.open.unwrap_or(true);
    let issues = tokio::task::spawn_blocking(move || svc.list_issues(&repo, open))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::bad_request_from_err)?;
    let v = serde_json::to_value(issues).map_err(ApiError::internal)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct IssueCreateBody {
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    enqueue: bool,
    actor: Option<String>,
}

async fn issue_create(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Json(body): Json<IssueCreateBody>,
) -> Result<Json<Value>, ApiError> {
    let svc = Arc::clone(&st.service);
    let actor = body.actor.unwrap_or_else(|| "http".into());
    let issue = tokio::task::spawn_blocking(move || {
        svc.create_issue(&repo, &body.title, &body.body, &body.labels, body.enqueue, &actor)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::bad_request_from_err)?;
    st.notify();
    let v = serde_json::to_value(issue).map_err(ApiError::internal)?;
    Ok(Json(v))
}

async fn prs_list(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Query(q): Query<OpenFilter>,
) -> Result<Json<Value>, ApiError> {
    let svc = Arc::clone(&st.service);
    let open = q.open.unwrap_or(true);
    let prs = tokio::task::spawn_blocking(move || svc.list_prs(&repo, open))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::bad_request_from_err)?;
    let v = serde_json::to_value(prs).map_err(ApiError::internal)?;
    Ok(Json(v))
}

async fn pr_diff(
    State(st): State<AppState>,
    Path((repo, number)): Path<(String, u64)>,
) -> Result<Json<Value>, ApiError> {
    let svc = Arc::clone(&st.service);
    let diff = tokio::task::spawn_blocking(move || svc.pr_diff(&repo, number))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::bad_request_from_err)?;
    Ok(Json(json!({ "diff": diff })))
}

#[derive(Deserialize, Default)]
struct PrReadyBody {
    actor: Option<String>,
}

async fn pr_mark_ready(
    State(st): State<AppState>,
    Path((repo, pr)): Path<(String, u64)>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let parsed: PrReadyBody = if body.iter().all(u8::is_ascii_whitespace) {
        PrReadyBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))?
    };
    let actor = parsed.actor.unwrap_or_else(|| "http".into());
    let repo_for_resp = repo.clone();
    blocking(&st, move |svc| svc.mark_pr_ready(&repo, pr, &actor))
        .await?
        .map_err(ApiError::bad_request_from_err)?;
    st.notify();
    Ok(Json(
        json!({ "ok": true, "repo": repo_for_resp, "pr": pr, "draft": false }),
    ))
}

#[derive(Deserialize, Default)]
struct DriveBody {
    repo: Option<String>,
}

async fn drive_now(State(st): State<AppState>, body: Option<Json<DriveBody>>) -> Result<Json<Value>, ApiError> {
    let repo = body.and_then(|b| b.0.repo);
    let svc = Arc::clone(&st.service);
    let reports = tokio::task::spawn_blocking(move || svc.drive_now(repo.as_deref(), "http"))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;
    st.notify();
    let v = serde_json::to_value(reports).map_err(ApiError::internal)?;
    Ok(Json(v))
}

async fn stream(State(st): State<AppState>) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let rx = st.events_tx.subscribe();
    let initial = tokio_stream::once(Ok(Event::default().event("update").data("init")));
    let updates = BroadcastStream::new(rx).filter_map(|res| match res {
        Ok(()) => Some(Ok(Event::default().event("update").data("tick"))),
        Err(_) => None,
    });
    Sse::new(initial.chain(updates)).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("ping"))
}

/// An Anvil webhook delivery for `repo` (a push, a new PR, a comment…): kick a drive tick of that repo. When the
/// repo has a `hook_secret`, the delivery must carry a matching `X-Anvil-Signature-256`.
async fn hook_trigger(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let cfg = blocking(&st, DroverService::config_snapshot)
        .await?
        .map_err(ApiError::internal)?;
    let rcfg = cfg
        .repo
        .get(&repo)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("unknown repo `{repo}`")))?;
    if let Some(secret) = rcfg.hook_secret.as_deref().filter(|s| !s.is_empty()) {
        let sent = headers
            .get("x-anvil-signature-256")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if !signature_matches(secret, &body, sent) {
            return Err(ApiError(StatusCode::UNAUTHORIZED, "bad webhook signature".into()));
        }
    }
    let event = headers
        .get("x-anvil-event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    st.kicks.kick(Some(&repo));
    Ok(Json(json!({ "accepted": true, "repo": repo, "event": event })))
}

/// Whether `sent` is `sha256=<hex HMAC-SHA256 of body under secret>`, compared in constant time.
fn signature_matches(secret: &str, body: &[u8], sent: &str) -> bool {
    let want = format!(
        "sha256={}",
        drover_core::webhook::hmac_sha256_hex(secret.as_bytes(), body)
    );
    want.len() == sent.len() && want.bytes().zip(sent.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

#[derive(Deserialize, Default)]
struct OpsRepoBody {
    repo: Option<String>,
    force: Option<bool>,
}

async fn ops_mirror_sync(State(st): State<AppState>, body: Option<Json<OpsRepoBody>>) -> Result<Json<Value>, ApiError> {
    let repo = body.and_then(|b| b.0.repo);
    let svc = Arc::clone(&st.service);
    let res = tokio::task::spawn_blocking(move || svc.sync_mirrors(repo.as_deref(), "http"))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;
    st.notify();
    let v = serde_json::to_value(res).map_err(ApiError::internal)?;
    Ok(Json(v))
}

async fn ops_mirror_watch(
    State(st): State<AppState>,
    body: Option<Json<OpsRepoBody>>,
) -> Result<Json<Value>, ApiError> {
    let repo = body.and_then(|b| b.0.repo);
    let svc = Arc::clone(&st.service);
    let res = tokio::task::spawn_blocking(move || svc.watch_mirrors(repo.as_deref(), "http"))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;
    st.notify();
    let v = serde_json::to_value(res).map_err(ApiError::internal)?;
    Ok(Json(v))
}

async fn ops_housekeep(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let svc = Arc::clone(&st.service);
    let res = tokio::task::spawn_blocking(move || svc.housekeep("http"))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;
    st.notify();
    let v = serde_json::to_value(res).map_err(ApiError::internal)?;
    Ok(Json(v))
}

struct JobLaneWatchTarget {
    repo: String,
    job: String,
    lane_name: String,
    spawn_seq: Option<i64>,
    actor: String,
}

fn spawn_job_lane_watcher(
    handle: &tokio::runtime::Handle,
    svc: std::sync::Weak<DroverService>,
    tx: broadcast::Sender<()>,
    target: JobLaneWatchTarget,
    poll_interval: Duration,
) {
    let period = poll_interval.max(Duration::from_millis(1));
    drop(handle.spawn(async move {
        let mut ticker = tokio::time::interval(period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let Some(svc_strong) = svc.upgrade() else {
                break;
            };
            let r = target.repo.clone();
            let j = target.job.clone();
            let l = target.lane_name.clone();
            let a = target.actor.clone();
            let spawn_seq = target.spawn_seq;
            let outcome =
                tokio::task::spawn_blocking(move || svc_strong.poll_spawned_job_lane(&r, &j, &l, spawn_seq, &a)).await;
            match outcome {
                Ok(Ok(poll)) => {
                    if poll.notify {
                        drop(tx.send(()));
                    }
                    if poll.done {
                        break;
                    }
                }
                Ok(Err(_)) => {}
                Err(_) => break,
            }
        }
    }));
}

async fn ops_jobs_run(State(st): State<AppState>, body: Option<Json<OpsRepoBody>>) -> Result<Json<Value>, ApiError> {
    let (repo, force) = match body {
        Some(Json(b)) => (b.repo, b.force.unwrap_or(false)),
        None => (None, false),
    };
    let svc = Arc::clone(&st.service);
    let (res, spawned_targets) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let before_seq = svc.latest_event_seq(repo.as_deref()).unwrap_or(0);
        let reports = svc.run_due_jobs_nonblocking(force, repo.as_deref(), "http")?;
        let mut targets = Vec::new();
        for rep in &reports {
            if rep.status == "spawned" {
                let spawn_seq = svc
                    .find_job_spawn_seq(&rep.repo, &rep.job, &rep.detail, before_seq)
                    .ok()
                    .flatten();
                targets.push(JobLaneWatchTarget {
                    repo: rep.repo.clone(),
                    job: rep.job.clone(),
                    lane_name: rep.detail.clone(),
                    spawn_seq,
                    actor: "http".into(),
                });
            }
        }
        Ok((reports, targets))
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;
    st.notify();
    let handle = tokio::runtime::Handle::current();
    for target in spawned_targets {
        spawn_job_lane_watcher(
            &handle,
            Arc::downgrade(&st.service),
            st.events_tx.clone(),
            target,
            st.job_watch_poll,
        );
    }
    let v = serde_json::to_value(res).map_err(ApiError::internal)?;
    Ok(Json(v))
}

async fn jobs_list(State(st): State<AppState>, Query(q): Query<RepoFilter>) -> Result<Json<Value>, ApiError> {
    let svc = Arc::clone(&st.service);
    let repo = q.repo;
    let jobs = tokio::task::spawn_blocking(move || svc.list_jobs_status(repo.as_deref()))
        .await
        .map_err(ApiError::internal)?
        .map_err(|err| match err {
            drover_core::service::JobsListError::UnknownRepo(_) => ApiError::bad_request(err.to_string()),
            drover_core::service::JobsListError::Internal(msg) => ApiError(StatusCode::INTERNAL_SERVER_ERROR, msg),
        })?;
    let v = serde_json::to_value(jobs).map_err(ApiError::internal)?;
    Ok(Json(v))
}

#[derive(Deserialize, Default)]
struct JobRunBody {
    force: Option<bool>,
    actor: Option<String>,
}

fn map_job_start_error(err: drover_core::service::JobStartError) -> ApiError {
    match err {
        drover_core::service::JobStartError::UnknownRepo(_)
        | drover_core::service::JobStartError::UnknownJob { .. } => ApiError(StatusCode::NOT_FOUND, err.to_string()),
        drover_core::service::JobStartError::AlreadyRunning { .. }
        | drover_core::service::JobStartError::LaneCapReached { .. } => ApiError(StatusCode::CONFLICT, err.to_string()),
        drover_core::service::JobStartError::Internal(msg) => ApiError(StatusCode::INTERNAL_SERVER_ERROR, msg),
    }
}

fn run_job_permit_background(
    st: &AppState,
    permit: drover_core::service::SingleJobPermit,
    repo: String,
    job: String,
    actor: String,
) {
    let tx = st.events_tx.clone();
    let svc_bg = Arc::clone(&st.service);
    let handle = tokio::runtime::Handle::current();
    let poll_interval = st.job_watch_poll;
    drop(tokio::task::spawn_blocking(move || {
        // Spawned agent lanes run asynchronously until Shed exits or stall reaping harvests them. Watch the spawned
        // lane so completion SSE updates still fire even when automatic drive ticks and the Shed follower are disabled
        // (`serve --drive-secs 0`). Any other job lanes harvested during dispatch still notify immediately.
        let before_seq = svc_bg.latest_event_seq(Some(&repo)).unwrap_or(0);
        let tx_harvest = tx.clone();
        match permit.run_notifying(|_| drop(tx_harvest.send(()))) {
            Ok(rep) if rep.status == "spawned" => {
                let spawn_seq = svc_bg
                    .find_job_spawn_seq(&repo, &job, &rep.detail, before_seq)
                    .ok()
                    .flatten();
                let target = JobLaneWatchTarget {
                    repo,
                    job,
                    lane_name: rep.detail,
                    spawn_seq,
                    actor,
                };
                spawn_job_lane_watcher(&handle, Arc::downgrade(&svc_bg), tx, target, poll_interval);
            }
            _ => drop(tx.send(())),
        }
    }));
}

async fn job_run(
    State(st): State<AppState>,
    Path((repo, job)): Path<(String, String)>,
    body: Option<Json<JobRunBody>>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let (force, actor) = match body {
        Some(Json(b)) => (b.force.unwrap_or(true), b.actor.unwrap_or_else(|| "http".into())),
        None => (true, "http".into()),
    };
    let svc = Arc::clone(&st.service);
    let (r, j, begin_actor) = (repo.clone(), job.clone(), actor.clone());
    let permit = tokio::task::spawn_blocking(move || svc.begin_single_job(&r, &j, force, &begin_actor))
        .await
        .map_err(ApiError::internal)?
        .map_err(map_job_start_error)?;
    st.notify();
    run_job_permit_background(&st, permit, repo.clone(), job.clone(), actor);
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "ok": true, "repo": repo, "job": job, "started": true })),
    ))
}
