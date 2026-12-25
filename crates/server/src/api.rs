use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use drover_core::push::apns::{ApnsEnv, ApnsToken, TokenFilter, TokenKind};
use drover_core::DroverService;
use serde::{Deserialize, Serialize};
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
    pub(crate) kicks: Arc<crate::kick::Kicks>,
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

    fn bad_request_err(err: impl std::fmt::Display) -> Self {
        Self(StatusCode::BAD_REQUEST, err.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

type JsonRes<T = Value> = Result<Json<T>, ApiError>;

fn actor_or<'a>(actor: Option<&'a str>, default: &'static str) -> &'a str {
    actor.unwrap_or(default)
}

pub(crate) async fn blocking<T: Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&Arc<DroverService>) -> T + Send + 'static,
) -> Result<T, ApiError> {
    let svc = Arc::clone(&st.service);
    tokio::task::spawn_blocking(move || f(&svc))
        .await
        .map_err(ApiError::internal)
}

async fn call_ok<T: Serialize + Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&DroverService) -> anyhow::Result<T> + Send + 'static,
) -> JsonRes<T> {
    blocking(st, move |svc| f(svc))
        .await?
        .map_err(ApiError::internal)
        .map(Json)
}

async fn call_req<T: Serialize + Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&DroverService) -> anyhow::Result<T> + Send + 'static,
) -> JsonRes<T> {
    blocking(st, move |svc| f(svc))
        .await?
        .map_err(ApiError::bad_request_err)
        .map(Json)
}

async fn mut_ok<T: Serialize + Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&DroverService) -> anyhow::Result<T> + Send + 'static,
) -> JsonRes<T> {
    let res = call_ok(st, f).await?;
    st.notify();
    Ok(res)
}

async fn mut_req<T: Serialize + Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&DroverService) -> anyhow::Result<T> + Send + 'static,
) -> JsonRes<T> {
    let res = call_req(st, f).await?;
    st.notify();
    Ok(res)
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
        .route(
            "/api/v1/queue/{repo}/{issue}/claim",
            post(queue_claim).delete(queue_unclaim),
        )
        .route("/api/v1/queue/{repo}/{issue}/unclaim", post(queue_unclaim))
        .route("/api/v1/lanes", get(lanes_list))
        .route("/api/v1/lanes/{name}/tail", get(lane_tail))
        .route("/api/v1/lanes/{name}/stop", post(lane_stop))
        .route("/api/v1/lanes/{name}/kill", post(lane_kill))
        .route("/api/v1/needs-you", get(needs_you))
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
        .route("/api/v1/push/apns", post(apns_register).delete(apns_unregister))
        .route(
            "/api/v1/push/apns/activity",
            post(apns_activity_register).delete(apns_activity_unregister),
        )
        .route("/api/v1/stream", get(stream))
}

#[derive(Deserialize, Default)]
struct RepoFilter {
    repo: Option<String>,
}

#[derive(Deserialize)]
struct RepoOpenQuery {
    repo: Option<String>,
    open: Option<bool>,
}

#[derive(Deserialize, Default)]
struct ActorBody {
    actor: Option<String>,
}

#[derive(Deserialize)]
struct StatusQuery {
    done_hours: Option<u64>,
}

#[derive(Deserialize)]
struct QueueQuery {
    repo: Option<String>,
    all: Option<bool>,
    done_hours: Option<u64>,
}

#[derive(Deserialize)]
struct QueueAddBody {
    repo: String,
    issue: u64,
    actor: Option<String>,
    #[serde(default)]
    spike: bool,
    #[serde(default)]
    spike_timebox_secs: Option<u64>,
    #[serde(default)]
    from_pr: Option<u64>,
}

#[derive(Deserialize)]
struct QueueAdoptBody {
    repo: String,
    issue: u64,
    #[serde(alias = "pr_number", alias = "from_pr")]
    pr: u64,
    actor: Option<String>,
}

#[derive(Deserialize)]
struct ReorderBody {
    order: Vec<u64>,
    actor: Option<String>,
}

#[derive(Deserialize)]
struct BlockersBody {
    blockers: Vec<u64>,
    actor: Option<String>,
}

#[derive(Deserialize)]
struct ParkBody {
    parked: bool,
    actor: Option<String>,
}

#[derive(Deserialize)]
struct QueueClaimBody {
    by: String,
    #[serde(default)]
    ttl_secs: Option<u64>,
    #[serde(default)]
    force: bool,
    actor: Option<String>,
}

#[derive(Deserialize, Default)]
struct QueueUnclaimBody {
    by: Option<String>,
    #[serde(default)]
    force: bool,
    actor: Option<String>,
}

#[derive(Deserialize)]
struct TailQuery {
    lines: Option<usize>,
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

#[derive(Deserialize)]
struct AskAnswerBody {
    choice: String,
    actor: Option<String>,
}

#[derive(Deserialize)]
struct PushKeys {
    p256dh: String,
    auth: String,
}

#[derive(Deserialize)]
struct PushSubscribeBody {
    endpoint: String,
    keys: PushKeys,
    label: Option<String>,
    actor: Option<String>,
}

#[derive(Deserialize)]
struct PushUnsubscribeBody {
    endpoint: String,
    actor: Option<String>,
}

#[derive(Deserialize)]
struct ApnsBody {
    token: String,
    env: ApnsEnv,
    device_id: String,
    actor: Option<String>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ActivityKind {
    Start,
    Update,
}

impl From<ActivityKind> for TokenKind {
    fn from(k: ActivityKind) -> Self {
        match k {
            ActivityKind::Start => Self::Start,
            ActivityKind::Update => Self::Update,
        }
    }
}

#[derive(Deserialize)]
struct ApnsActivityBody {
    token: String,
    env: ApnsEnv,
    kind: ActivityKind,
    activity_id: Option<String>,
    device_id: Option<String>,
    #[serde(default)]
    pinned: bool,
    actor: Option<String>,
}

#[derive(Deserialize)]
struct ApnsRemoveBody {
    token: Option<String>,
    env: Option<ApnsEnv>,
    device_id: Option<String>,
    actor: Option<String>,
}

#[derive(Deserialize)]
struct ApnsActivityRemoveBody {
    token: Option<String>,
    env: Option<ApnsEnv>,
    kind: Option<ActivityKind>,
    activity_id: Option<String>,
    device_id: Option<String>,
    actor: Option<String>,
}

const DEFAULT_EVENTS_PAGE: usize = 150;

#[derive(Deserialize)]
struct EventsQuery {
    repo: Option<String>,
    limit: Option<usize>,
    before_seq: Option<i64>,
    kind: Option<String>,
}

#[derive(Deserialize)]
struct OpenFilter {
    open: Option<bool>,
}

#[derive(Deserialize)]
struct RepoPauseBody {
    paused: bool,
    actor: Option<String>,
    config: Option<String>,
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

#[derive(Deserialize, Default)]
struct OpsRepoBody {
    repo: Option<String>,
    force: Option<bool>,
}

#[derive(Deserialize, Default)]
struct JobRunBody {
    force: Option<bool>,
    actor: Option<String>,
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION"), "sha": drover_core::BUILD_SHA }))
}

async fn stats(State(st): State<AppState>) -> JsonRes<drover_core::model::DashboardStats> {
    call_ok(&st, DroverService::stats).await
}

async fn setup_snapshot(
    State(st): State<AppState>,
    Query(q): Query<RepoFilter>,
) -> JsonRes<drover_core::setup_scan::SetupSnapshot> {
    call_req(&st, move |svc| svc.setup_snapshot(q.repo.as_deref())).await
}

async fn all_issues_list(
    State(st): State<AppState>,
    Query(q): Query<RepoOpenQuery>,
) -> JsonRes<Vec<drover_core::model::FleetIssue>> {
    call_req(&st, move |svc| {
        svc.list_all_issues(q.repo.as_deref(), q.open.unwrap_or(true))
    })
    .await
}

async fn status(State(st): State<AppState>, Query(q): Query<StatusQuery>) -> Result<Response, ApiError> {
    let done_hours = q.done_hours.unwrap_or(drover_core::model::DEFAULT_DONE_HOURS);
    let bytes = blocking(&st, move |svc| svc.status_json_with_done_hours(done_hours))
        .await?
        .map_err(ApiError::internal)?;
    Ok((
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        Bytes::from_owner(bytes),
    )
        .into_response())
}

async fn queue_list(State(st): State<AppState>, Query(q): Query<QueueQuery>) -> JsonRes {
    let all = q.all.unwrap_or(false);
    call_ok(&st, move |svc| {
        let repo = q.repo.as_deref();
        let items = svc.queue_list(repo, all)?;
        Ok(match q.done_hours {
            Some(done_hours) => json!({
                "items": items,
                "recent_done": svc.recent_done(repo, done_hours)?,
                "done_hours": done_hours,
            }),
            None => serde_json::to_value(items)?,
        })
    })
    .await
}

async fn queue_add(
    State(st): State<AppState>,
    Json(body): Json<QueueAddBody>,
) -> JsonRes<drover_core::model::QueueEntry> {
    mut_req(&st, move |svc| {
        let actor = actor_or(body.actor.as_deref(), "http");
        if body.spike && body.from_pr.is_some() {
            anyhow::bail!("`spike` and `from_pr` cannot be combined");
        }
        if body.spike {
            svc.queue_add_spike(&body.repo, body.issue, body.spike_timebox_secs, actor)
        } else if body.spike_timebox_secs.is_some() {
            anyhow::bail!("`spike_timebox_secs` needs `\"spike\": true`")
        } else if let Some(pr) = body.from_pr {
            svc.queue_add_from_pr(&body.repo, body.issue, pr, actor)
        } else {
            svc.queue_add(&body.repo, body.issue, actor)
        }
    })
    .await
}

async fn queue_adopt(
    State(st): State<AppState>,
    Json(body): Json<QueueAdoptBody>,
) -> JsonRes<drover_core::model::QueueEntry> {
    mut_req(&st, move |svc| {
        svc.queue_add_from_pr(&body.repo, body.issue, body.pr, actor_or(body.actor.as_deref(), "http"))
    })
    .await
}

async fn queue_remove(State(st): State<AppState>, Path((repo, issue)): Path<(String, u64)>) -> JsonRes {
    mut_ok(&st, move |svc| {
        Ok(json!({ "removed": svc.queue_remove(&repo, issue, "http")? }))
    })
    .await
}

async fn queue_reorder(State(st): State<AppState>, Path(repo): Path<String>, Json(body): Json<ReorderBody>) -> JsonRes {
    mut_req(&st, move |svc| {
        svc.queue_reorder(&repo, &body.order, actor_or(body.actor.as_deref(), "http"))?;
        Ok(json!({ "ok": true }))
    })
    .await
}

async fn queue_blockers(
    State(st): State<AppState>,
    Path((repo, issue)): Path<(String, u64)>,
    Json(body): Json<BlockersBody>,
) -> JsonRes {
    mut_req(&st, move |svc| {
        svc.queue_set_blockers(&repo, issue, &body.blockers, actor_or(body.actor.as_deref(), "http"))?;
        Ok(json!({ "ok": true }))
    })
    .await
}

async fn queue_park(
    State(st): State<AppState>,
    Path((repo, issue)): Path<(String, u64)>,
    Json(body): Json<ParkBody>,
) -> JsonRes {
    mut_req(&st, move |svc| {
        let changed = svc.queue_set_parked(&repo, issue, body.parked, actor_or(body.actor.as_deref(), "http"))?;
        Ok(json!({ "ok": true, "parked": body.parked, "changed": changed }))
    })
    .await
}

async fn queue_claim(
    State(st): State<AppState>,
    Path((repo, issue)): Path<(String, u64)>,
    Json(body): Json<QueueClaimBody>,
) -> JsonRes<drover_core::model::QueueEntry> {
    mut_req(&st, move |svc| {
        let actor = actor_or(body.actor.as_deref(), "http");
        svc.queue_claim(&repo, issue, &body.by, body.ttl_secs, body.force, actor)
    })
    .await
}

async fn queue_unclaim(
    State(st): State<AppState>,
    Path((repo, issue)): Path<(String, u64)>,
    body: Option<Json<QueueUnclaimBody>>,
) -> JsonRes<drover_core::model::QueueEntry> {
    let body = body.map_or_default(|Json(b)| b);
    mut_req(&st, move |svc| {
        let actor = actor_or(body.actor.as_deref(), "http");
        svc.queue_unclaim(&repo, issue, body.by.as_deref(), body.force, actor)
    })
    .await
}

async fn lanes_list(
    State(st): State<AppState>,
    Query(q): Query<RepoFilter>,
) -> JsonRes<Vec<drover_core::model::LaneInfo>> {
    call_ok(&st, move |svc| svc.list_lanes(q.repo.as_deref())).await
}

async fn lane_tail(State(st): State<AppState>, Path(name): Path<String>, Query(q): Query<TailQuery>) -> JsonRes {
    call_ok(&st, move |svc| {
        let tail = svc.read_lane_tail(&name, q.lines.unwrap_or(120))?;
        Ok(json!({ "name": name, "tail": tail }))
    })
    .await
}

async fn lane_control(
    st: AppState,
    name: String,
    body: Option<Json<ActorBody>>,
    action: &'static str,
    op: fn(&DroverService, &str, &str) -> anyhow::Result<()>,
) -> JsonRes {
    let actor = body.and_then(|b| b.0.actor).unwrap_or_else(|| "http".into());
    mut_req(&st, move |svc| {
        op(svc, &name, &actor)?;
        Ok(json!({ "ok": true, "name": name, "action": action }))
    })
    .await
}

async fn lane_stop(State(st): State<AppState>, Path(name): Path<String>, body: Option<Json<ActorBody>>) -> JsonRes {
    lane_control(st, name, body, "stop", DroverService::stop_lane).await
}

async fn lane_kill(State(st): State<AppState>, Path(name): Path<String>, body: Option<Json<ActorBody>>) -> JsonRes {
    lane_control(st, name, body, "kill", DroverService::kill_lane).await
}

async fn needs_you(State(st): State<AppState>) -> JsonRes<drover_core::needs_you::NeedsYou> {
    call_ok(&st, DroverService::needs_you).await
}

async fn asks_list(
    State(st): State<AppState>,
    Query(q): Query<RepoOpenQuery>,
) -> JsonRes<Vec<drover_core::model::AskRecord>> {
    call_ok(&st, move |svc| svc.list_asks(q.repo.as_deref(), q.open.unwrap_or(true))).await
}

async fn ask_create(
    State(st): State<AppState>,
    Json(body): Json<AskCreateBody>,
) -> JsonRes<drover_core::model::AskRecord> {
    if body.question.trim().is_empty() {
        return Err(ApiError::bad_request("question is required"));
    }
    mut_ok(&st, move |svc| {
        svc.create_ask(
            &body.repo,
            body.issue,
            body.kind.as_deref().unwrap_or("owner"),
            &body.question,
            &body.options,
            actor_or(body.actor.as_deref(), "http"),
        )
    })
    .await
}

async fn ask_image(State(st): State<AppState>, Path((id, name)): Path<(String, String)>) -> Result<Response, ApiError> {
    let lookup = name.clone();
    let bytes = blocking(&st, move |svc| svc.ask_image(&id, &lookup))
        .await?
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

async fn ask_answer(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<AskAnswerBody>,
) -> JsonRes<drover_core::model::AskRecord> {
    if body.choice.trim().is_empty() {
        return Err(ApiError::bad_request("choice is required"));
    }
    mut_req(&st, move |svc| {
        svc.answer_ask(&id, &body.choice, actor_or(body.actor.as_deref(), "owner"))
    })
    .await
}

async fn push_vapid_key(State(st): State<AppState>) -> JsonRes {
    call_ok(&st, |svc| {
        Ok(json!({ "key": svc.push_vapid_public_key()?, "enabled": svc.push_enabled()? }))
    })
    .await
}

async fn push_subscribe(State(st): State<AppState>, Json(body): Json<PushSubscribeBody>) -> JsonRes {
    let sub = drover_core::push::PushSubscription {
        endpoint: body.endpoint,
        p256dh: body.keys.p256dh,
        auth: body.keys.auth,
        label: body.label.filter(|l| !l.trim().is_empty()),
        created_at: 0,
    };
    let actor = body.actor.unwrap_or_else(|| "http".into());
    let (saved, enabled) = blocking(&st, move |svc| -> Result<_, ApiError> {
        let saved = svc.push_subscribe(&sub, &actor).map_err(ApiError::bad_request_err)?;
        let enabled = svc.push_enabled().map_err(ApiError::internal)?;
        Ok((saved, enabled))
    })
    .await??;
    st.notify();
    Ok(Json(json!({
        "subscribed": true,
        "enabled": enabled,
        "label": saved.label,
        "created_at": saved.created_at,
    })))
}

async fn push_unsubscribe(State(st): State<AppState>, Json(body): Json<PushUnsubscribeBody>) -> JsonRes {
    mut_ok(&st, move |svc| {
        let removed = svc.push_unsubscribe(&body.endpoint, actor_or(body.actor.as_deref(), "http"))?;
        Ok(json!({ "removed": removed }))
    })
    .await
}

async fn register_apns(st: &AppState, token: ApnsToken, actor: Option<String>) -> JsonRes {
    let enabled = blocking(st, move |svc| -> Result<_, ApiError> {
        svc.apns_register(token, actor_or(actor.as_deref(), "http"))
            .map_err(ApiError::bad_request_err)?;
        svc.apns_ready().map_err(ApiError::internal)
    })
    .await??;
    st.notify();
    Ok(Json(json!({ "registered": true, "enabled": enabled })))
}

async fn unregister_apns(st: &AppState, filter: TokenFilter, actor: Option<String>) -> JsonRes {
    mut_req(st, move |svc| {
        let removed = svc.apns_unregister(filter, actor_or(actor.as_deref(), "http"))?;
        Ok(json!({ "removed": removed > 0 }))
    })
    .await
}

async fn apns_register(State(st): State<AppState>, Json(body): Json<ApnsBody>) -> JsonRes {
    let token = ApnsToken {
        token: body.token,
        env: body.env,
        kind: TokenKind::Alert,
        device_id: Some(body.device_id),
        activity_id: None,
        pinned: false,
    };
    register_apns(&st, token, body.actor).await
}

async fn apns_unregister(State(st): State<AppState>, Json(body): Json<ApnsRemoveBody>) -> JsonRes {
    let filter = TokenFilter {
        kinds: vec![TokenKind::Alert],
        token: body.token,
        env: body.env,
        device_id: body.device_id,
        activity_id: None,
    };
    unregister_apns(&st, filter, body.actor).await
}

async fn apns_activity_register(State(st): State<AppState>, Json(body): Json<ApnsActivityBody>) -> JsonRes {
    let token = ApnsToken {
        token: body.token,
        env: body.env,
        kind: body.kind.into(),
        device_id: body.device_id,
        activity_id: body.activity_id,
        pinned: body.pinned,
    };
    register_apns(&st, token, body.actor).await
}

async fn apns_activity_unregister(State(st): State<AppState>, Json(body): Json<ApnsActivityRemoveBody>) -> JsonRes {
    let filter = TokenFilter {
        kinds: body
            .kind
            .map_or_else(|| vec![TokenKind::Start, TokenKind::Update], |k| vec![k.into()]),
        token: body.token,
        env: body.env,
        device_id: body.device_id,
        activity_id: body.activity_id,
    };
    unregister_apns(&st, filter, body.actor).await
}

fn parse_kinds(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(String::from)
        .collect()
}

async fn events_list(
    State(st): State<AppState>,
    Query(q): Query<EventsQuery>,
) -> JsonRes<Vec<drover_core::model::EventRecord>> {
    let kinds = parse_kinds(q.kind.as_deref());
    let limit = q
        .limit
        .unwrap_or(DEFAULT_EVENTS_PAGE)
        .min(drover_core::db::MAX_EVENTS_PAGE);
    call_ok(&st, move |svc| {
        svc.list_events(q.repo.as_deref(), q.before_seq, &kinds, limit)
    })
    .await
}

async fn repo_pause(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Json(body): Json<RepoPauseBody>,
) -> JsonRes<drover_core::model::RepoStatus> {
    mut_req(&st, move |svc| {
        if let Some(config) = &body.config {
            svc.check_serves(config)?;
        }
        svc.set_repo_paused(&repo, body.paused, actor_or(body.actor.as_deref(), "http"))
    })
    .await
}

async fn issues_list(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Query(q): Query<OpenFilter>,
) -> JsonRes<Vec<drover_core::model::HostIssue>> {
    call_req(&st, move |svc| svc.list_issues(&repo, q.open.unwrap_or(true))).await
}

async fn issue_create(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Json(body): Json<IssueCreateBody>,
) -> JsonRes<drover_core::model::HostIssue> {
    mut_req(&st, move |svc| {
        svc.create_issue(
            &repo,
            &body.title,
            &body.body,
            &body.labels,
            body.enqueue,
            actor_or(body.actor.as_deref(), "http"),
        )
    })
    .await
}

async fn prs_list(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Query(q): Query<OpenFilter>,
) -> JsonRes<Vec<drover_core::model::HostPr>> {
    call_req(&st, move |svc| svc.list_prs(&repo, q.open.unwrap_or(true))).await
}

async fn pr_diff(State(st): State<AppState>, Path((repo, number)): Path<(String, u64)>) -> JsonRes {
    call_req(&st, move |svc| Ok(json!({ "diff": svc.pr_diff(&repo, number)? }))).await
}

async fn pr_mark_ready(State(st): State<AppState>, Path((repo, pr)): Path<(String, u64)>, body: Bytes) -> JsonRes {
    let parsed: ActorBody = if body.iter().all(u8::is_ascii_whitespace) {
        ActorBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))?
    };
    let actor = parsed.actor.unwrap_or_else(|| "http".into());
    mut_req(&st, move |svc| {
        svc.mark_pr_ready(&repo, pr, &actor)?;
        Ok(json!({ "ok": true, "repo": repo, "pr": pr, "draft": false }))
    })
    .await
}

async fn drive_now(
    State(st): State<AppState>,
    body: Option<Json<RepoFilter>>,
) -> JsonRes<Vec<drover_core::drive::DriveReport>> {
    let repo = body.and_then(|b| b.0.repo);
    mut_ok(&st, move |svc| svc.drive_now(repo.as_deref(), "http")).await
}

async fn stream(State(st): State<AppState>) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let rx = st.events_tx.subscribe();
    let initial = tokio_stream::once(Ok(Event::default().event("update").data("init")));
    let updates =
        BroadcastStream::new(rx).filter_map(|res| res.ok().map(|()| Ok(Event::default().event("update").data("tick"))));
    Sse::new(initial.chain(updates)).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("ping"))
}

pub(crate) fn hooks_only_router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/hooks/{repo}", post(hook_trigger))
}

async fn hook_trigger(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> JsonRes {
    let cfg = blocking(&st, |svc| svc.config_snapshot())
        .await?
        .map_err(ApiError::internal)?;
    let rcfg = cfg
        .repo
        .get(&repo)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("unknown repo `{repo}`")))?;
    verify_webhook_auth(rcfg.provider, rcfg.hook_secret.as_deref(), &headers, &body)?;
    let event = headers
        .get("x-anvil-event")
        .or_else(|| headers.get("x-github-event"))
        .or_else(|| headers.get("x-vss-event-type"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    st.service.invalidate_host_cache(&repo);
    st.kicks.kick(Some(&repo));
    Ok(Json(json!({ "accepted": true, "repo": repo, "event": event })))
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn verify_webhook_auth(
    provider: drover_core::config::ProviderKind,
    secret_opt: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(), ApiError> {
    let secret = secret_opt.map(str::trim).filter(|s| !s.is_empty());
    match provider {
        drover_core::config::ProviderKind::Anvil => {
            if let Some(secret) = secret {
                let sent = headers
                    .get("x-anvil-signature-256")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if !signature_matches(secret, body, sent) {
                    return Err(ApiError(StatusCode::UNAUTHORIZED, "bad webhook signature".into()));
                }
            }
            Ok(())
        }
        drover_core::config::ProviderKind::Github | drover_core::config::ProviderKind::Forgejo => {
            let Some(secret) = secret else {
                return Err(ApiError(
                    StatusCode::UNAUTHORIZED,
                    "hook_secret must be configured for remote webhooks".into(),
                ));
            };
            let sent = headers
                .get("x-hub-signature-256")
                .or_else(|| headers.get("x-anvil-signature-256"))
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if !signature_matches(secret, body, sent) {
                return Err(ApiError(StatusCode::UNAUTHORIZED, "bad webhook signature".into()));
            }
            Ok(())
        }
        drover_core::config::ProviderKind::Azure => {
            let Some(secret) = secret else {
                return Err(ApiError(
                    StatusCode::UNAUTHORIZED,
                    "hook_secret must be configured for Azure webhooks".into(),
                ));
            };
            if let Some(sent) = headers.get("x-drover-webhook-secret").and_then(|v| v.to_str().ok()) {
                if constant_time_eq(secret, sent) {
                    return Ok(());
                }
            }
            if let Some(sent) = headers.get("x-hub-signature-256").and_then(|v| v.to_str().ok()) {
                if signature_matches(secret, body, sent) {
                    return Ok(());
                }
            }
            Err(ApiError(StatusCode::UNAUTHORIZED, "bad Azure webhook secret".into()))
        }
    }
}

fn signature_matches(secret: &str, body: &[u8], sent: &str) -> bool {
    let want = format!(
        "sha256={}",
        drover_core::webhook::hmac_sha256_hex(secret.as_bytes(), body)
    );
    constant_time_eq(&want, sent)
}

async fn ops_mirror_sync(
    State(st): State<AppState>,
    body: Option<Json<OpsRepoBody>>,
) -> JsonRes<Vec<drover_core::ops::MirrorSyncResult>> {
    let repo = body.and_then(|b| b.0.repo);
    mut_ok(&st, move |svc| svc.sync_mirrors(repo.as_deref(), "http")).await
}

async fn ops_mirror_watch(
    State(st): State<AppState>,
    body: Option<Json<OpsRepoBody>>,
) -> JsonRes<Vec<drover_core::mirror_watch::MirrorWatchReport>> {
    let repo = body.and_then(|b| b.0.repo);
    mut_ok(&st, move |svc| svc.watch_mirrors(repo.as_deref(), "http")).await
}

async fn ops_housekeep(State(st): State<AppState>) -> JsonRes<drover_core::ops::HousekeepReport> {
    mut_ok(&st, |svc| svc.housekeep("http")).await
}

struct JobLaneWatchTarget {
    repo: String,
    job: String,
    lane_name: String,
    spawn_seq: Option<i64>,
    actor: String,
}

impl JobLaneWatchTarget {
    fn from_spawn(
        svc: &DroverService,
        repo: String,
        job: String,
        lane_name: String,
        before_seq: i64,
        actor: String,
    ) -> Self {
        let spawn_seq = svc
            .find_job_spawn_seq(&repo, &job, &lane_name, before_seq)
            .ok()
            .flatten();
        Self {
            repo,
            job,
            lane_name,
            spawn_seq,
            actor,
        }
    }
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
            let (r, j, l, a, spawn_seq) = (
                target.repo.clone(),
                target.job.clone(),
                target.lane_name.clone(),
                target.actor.clone(),
                target.spawn_seq,
            );
            match tokio::task::spawn_blocking(move || svc_strong.poll_spawned_job_lane(&r, &j, &l, spawn_seq, &a)).await
            {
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

async fn ops_jobs_run(
    State(st): State<AppState>,
    body: Option<Json<OpsRepoBody>>,
) -> JsonRes<Vec<drover_core::ops::JobRunReport>> {
    let (repo, force) = body.map_or((None, false), |Json(b)| (b.repo, b.force.unwrap_or(false)));
    let (res, spawned_targets) = blocking(&st, move |svc| -> anyhow::Result<_> {
        let before_seq = svc.latest_event_seq(repo.as_deref()).unwrap_or(0);
        let reports = svc.run_due_jobs_nonblocking(force, repo.as_deref(), "http")?;
        let targets = reports
            .iter()
            .filter(|rep| rep.status == "spawned")
            .map(|rep| {
                JobLaneWatchTarget::from_spawn(
                    svc,
                    rep.repo.clone(),
                    rep.job.clone(),
                    rep.detail.clone(),
                    before_seq,
                    "http".into(),
                )
            })
            .collect::<Vec<_>>();
        Ok((reports, targets))
    })
    .await?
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
    Ok(Json(res))
}

async fn jobs_list(
    State(st): State<AppState>,
    Query(q): Query<RepoFilter>,
) -> JsonRes<Vec<drover_core::ops::JobStatus>> {
    blocking(&st, move |svc| svc.list_jobs_status(q.repo.as_deref()))
        .await?
        .map_err(|err| match err {
            drover_core::service::JobsListError::UnknownRepo(_) => ApiError::bad_request(err.to_string()),
            drover_core::service::JobsListError::Internal(msg) => ApiError(StatusCode::INTERNAL_SERVER_ERROR, msg),
        })
        .map(Json)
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
        let before_seq = svc_bg.latest_event_seq(Some(&repo)).unwrap_or(0);
        let tx_harvest = tx.clone();
        match permit.run_notifying(|_| drop(tx_harvest.send(()))) {
            Ok(rep) if rep.status == "spawned" => {
                let target = JobLaneWatchTarget::from_spawn(&svc_bg, repo, job, rep.detail, before_seq, actor);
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
    let (force, actor) = body.map_or((true, "http".into()), |Json(b)| {
        (b.force.unwrap_or(true), b.actor.unwrap_or_else(|| "http".into()))
    });
    let (r, j, begin_actor) = (repo.clone(), job.clone(), actor.clone());
    let permit = blocking(&st, move |svc| svc.begin_single_job(&r, &j, force, &begin_actor))
        .await?
        .map_err(map_job_start_error)?;
    st.notify();
    run_job_permit_background(&st, permit, repo.clone(), job.clone(), actor);
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "ok": true, "repo": repo, "job": job, "started": true })),
    ))
}
