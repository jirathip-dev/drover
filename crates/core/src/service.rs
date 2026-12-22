use crate::amend::{self, AmendReport};
use crate::config::{Config, RepoConfig};
use crate::db::{Store, StoreAccess};
use crate::drive::{drive_repo_with_context, DriveReport, DriveTurn, GitWorktreeManager, WorktreeManager};
use crate::flow::effective_in_flight_cap;
use crate::heavy::HeavySlots;
use crate::host::{build_host, civil_date, RepoHost};
use crate::liveness::{rotation_order, LaneAccounts};
use crate::model::{
    AccountInfo, AccountSummary, AgentKeyInfo, AskRecord, DashboardStats, EventRecord, ExternalPrInfo, FleetIssue,
    HostIssue, HostPr, IssueStage, LandHold, LaneInfo, QueueEntry, RecentDoneItem, RepoStatus, SharedSlice,
    StatusSnapshot, DEFAULT_DONE_HOURS, FLEET_SCOPE,
};
use crate::push::{self, CurlTransport, DeliveryReport, Escalation, PushMessage, PushSubscription, PushTransport};
use crate::schedule::{DriveBudget, Schedule};
use crate::shed::{is_drover_lane_name, paused_candidate, provider_of, LaneRunner, ShedRunner, SpawnSpec};
use crate::waiting::{self, RepoFacts, WaitRow};
use crate::webhook;
use anyhow::{anyhow, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

mod ci;
mod owner;
pub use owner::{OwnerMerge, OwnerReceipt};

/// Short TTL for cached per-repo open PR lists read by `status`, avoiding repeated slow host calls (such as `gh`
/// on GitHub) across UI/API polls while still picking up external PR changes quickly. Drive ticks refresh the cache
/// directly and PR mutations invalidate it immediately.
const OPEN_PRS_CACHE_TTL: Duration = Duration::from_secs(15);

#[derive(Default)]
struct OpenPrsCache {
    gen: u64,
    entries: HashMap<String, (Instant, Arc<[HostPr]>)>,
    /// `(config_gen, earliest_expiry)` when every active repo in `config_gen` is known fresh in `entries`.
    all_fresh_for_config_gen: Option<(u64, Instant)>,
}

enum ListedAccounts {
    EmptyConfigured(Arc<[String]>),
    Populated(Vec<(String, Vec<AccountInfo>)>),
}

enum OpenPrsFetch {
    /// Every active (non-paused) repo's open PRs are fresh in `cached_open_prs` at generation `gen`.
    CachedHit { gen: u64 },
    /// Missing repos were fetched and stored into `cached_open_prs` at generation `gen`.
    CachedFresh {
        gen: u64,
        map: HashMap<String, Arc<[HostPr]>>,
    },
    /// At least one repo was fetched uncached (e.g. TTL=0, concurrent invalidation, or partial host error).
    Uncached(HashMap<String, Arc<[HostPr]>>),
}

enum OpenPrsCacheLookup {
    Hit {
        gen: u64,
    },
    Miss {
        start_gen: u64,
        cached: HashMap<String, Arc<[HostPr]>>,
        missing_names: Vec<String>,
    },
}

struct ConfigState {
    config: Arc<Config>,
    /// Shared by scheduling snapshots, including across pause/resume config updates.
    schedule: Arc<Schedule>,
    configured_providers: Arc<[String]>,
    gen: u64,
}

impl ConfigState {
    fn new(config: Config) -> Self {
        let configured_providers = configured_providers_of(&config);
        Self {
            config: Arc::new(config),
            schedule: Arc::default(),
            configured_providers,
            gen: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StatusProjectionKey {
    store_version: (u64, i64),
    config_gen: u64,
    open_prs_gen: u64,
    done_hours: u64,
}

/// Materialized CQRS read projection for [`DroverService::status_with_done_hours`], shared across polls via `Arc`.
struct StatusProjection {
    gen: u64,
    key: StatusProjectionKey,
    /// Writer connection's `(total_changes, data_version)` at build/update time, enabling O(1) write-through.
    writer_version: Option<(u64, i64)>,
    built_at_now: i64,
    /// Inclusive upper bound on `now` while `recent_done` remains exact (`None` when `recent_done` is empty).
    recent_done_valid_until: Option<i64>,
    repos: SharedSlice<RepoStatus>,
    queue_items: SharedSlice<QueueEntry>,
    open_asks: SharedSlice<AskRecord>,
    recent_events: SharedSlice<EventRecord>,
    recent_done: SharedSlice<RecentDoneItem>,
    active_accounts: BTreeMap<String, String>,
}

/// Single-row write-through delta applied incrementally to [`StatusProjection`] without re-scanning SQLite.
enum ProjectionDelta {
    AppendEvent(EventRecord),
    QueueUpserted {
        entry: QueueEntry,
        event: Option<EventRecord>,
        complete: bool,
    },
    QueueRemoved {
        repo: String,
        issue: u64,
        event: Option<EventRecord>,
    },
    AskCreated {
        ask: AskRecord,
        event: EventRecord,
    },
    AskAnswered {
        ask_id: String,
        repo: String,
        updated_queue: Option<QueueEntry>,
        events: Vec<EventRecord>,
    },
}

/// Pre-encoded JSON payload for `/api/v1/status`, reused across polls with zero `serde_json` work.
struct CachedStatusJson {
    proj_gen: u64,
    done_hours: u64,
    now: i64,
    heavy: HeavySlots,
    active_lanes: Vec<LaneInfo>,
    accounts: Vec<AccountSummary>,
    bytes: Arc<[u8]>,
    /// Byte offset of `,"heavy":...` in `bytes` so a `now`-only tick splices `{"now":<ts>` without re-serializing.
    tail_offset: Option<usize>,
}

fn configured_providers_of(cfg: &Config) -> Arc<[String]> {
    let set: BTreeSet<String> = cfg
        .repo
        .values()
        .flat_map(|r| {
            std::iter::once(&r.agent)
                .chain(r.review_agent.as_ref())
                .chain(r.job.values().filter_map(|j| j.agent.as_ref()))
        })
        .filter(|a| !a.trim().is_empty())
        .map(|a| provider_of(a))
        .collect();
    Arc::from(set.into_iter().collect::<Vec<_>>())
}

/// A bare file name: not empty, no path separator, NUL, or leading dot (so never `.` or `..`).
fn is_plain_file_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\', '\0'])
}

pub type HostFactory = Arc<dyn Fn(&RepoConfig) -> Result<Box<dyn RepoHost>> + Send + Sync>;

/// Asked to run a drive tick soon: `(repo, reason)`, `None` for every repo. The daemon installs one so a change
/// made through the service (an answered ask, a new queue entry) is acted on without waiting for the next tick.
pub type KickHook = Arc<dyn Fn(Option<&str>, &str) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RatchetRequest {
    force: bool,
    repo: Option<String>,
    actor: String,
}

impl RatchetRequest {
    /// Whether `self` already subsumes `other` (same or fleet-wide repo scope, equal or stronger `force`).
    fn covers(&self, other: &Self) -> bool {
        let scope_ok = self.repo.is_none() || self.repo == other.repo;
        scope_ok && (self.force || !other.force)
    }
}

#[derive(Debug, Default)]
struct RatchetWorker {
    active_worker: Option<u64>,
    next_worker_id: u64,
    active_request: Option<RatchetRequest>,
    pending: VecDeque<RatchetRequest>,
}

impl RatchetWorker {
    /// Queue `req` deduplicated by `(repo, force)` ignoring `actor`:
    /// skip if already covered by the in-flight request or a pending one, upgrade a matching `repo` entry's `force`,
    /// and drop narrower pending entries covered by `None`.
    fn enqueue(&mut self, req: RatchetRequest) {
        if self.active_request.as_ref().is_some_and(|a| a.covers(&req)) {
            return;
        }
        if self.pending.iter().any(|p| p.covers(&req)) {
            return;
        }
        if let Some(existing) = self.pending.iter_mut().find(|p| p.repo == req.repo) {
            existing.force |= req.force;
            existing.actor = req.actor;
            return;
        }
        if req.repo.is_none() {
            self.pending.retain(|p| !req.covers(p));
        }
        self.pending.push_back(req);
    }
}

fn worktree_key(repo: &str, dir_name: &str) -> (String, String) {
    (repo.to_string(), dir_name.to_ascii_lowercase())
}

fn job_worktree_repo_and_dir(work_dir: &Path, wt_path: &Path) -> Option<(String, String)> {
    let rel = wt_path.strip_prefix(work_dir).ok()?;
    let mut comps = rel.components();
    let repo = comps.next()?.as_os_str().to_str()?;
    let dir = comps.next()?.as_os_str().to_str()?;
    if comps.next().is_some() || !dir.starts_with("job-") {
        return None;
    }
    Some((repo.to_string(), dir.to_string()))
}

#[derive(Debug, Default)]
struct JobRuntimeState {
    /// `(repo, job)` pairs currently executing in-process (manual single-job runs and scheduled job runs).
    /// Value is `true` when the entry holds one of the repo's `max_job_lanes` agent-job slots.
    running: HashMap<(String, String), bool>,
    /// Normalized `(repo, lowercase job_worktree_dir)` keys held by active non-job readers (e.g. `setup_scan`),
    /// with their original `dir_name` and reference count.
    pinned_worktrees: HashMap<(String, String), (String, usize)>,
    /// Normalized `(repo, lowercase job_worktree_dir)` keys currently being evicted by `housekeep`.
    evicting_worktrees: HashSet<(String, String)>,
}

impl JobRuntimeState {
    fn has_running_worktree(&self, repo: &str, dir_name: &str) -> bool {
        self.running
            .keys()
            .any(|(r, j)| r == repo && crate::worktree::job_worktree_dir(j).eq_ignore_ascii_case(dir_name))
    }

    fn is_worktree_protected(&self, repo: &str, dir_name: &str) -> bool {
        self.pinned_worktrees.contains_key(&worktree_key(repo, dir_name)) || self.has_running_worktree(repo, dir_name)
    }

    fn protected_worktree_paths(&self, work_dir: &Path) -> Vec<PathBuf> {
        let mut paths = Vec::with_capacity(self.running.len() + self.pinned_worktrees.len());
        for (repo, job) in self.running.keys() {
            paths.push(work_dir.join(repo).join(crate::worktree::job_worktree_dir(job)));
        }
        for ((repo, _), (dir_name, _)) in &self.pinned_worktrees {
            paths.push(work_dir.join(repo).join(dir_name));
        }
        paths
    }
}

#[derive(Default)]
struct LaneTarget {
    repo: Option<String>,
    issue: Option<u64>,
    role: Option<String>,
    cwd: Option<PathBuf>,
}

/// Single shared service facade powering CLI, HTTP `/api/v1`, and MCP tools identically.
pub struct DroverService {
    config: RwLock<ConfigState>,
    config_path: Option<PathBuf>,
    store: Arc<Mutex<Store>>,
    /// Path for lazily opening the query-only read connection on first read (`None` for `:memory:` stores).
    read_store_path: Option<PathBuf>,
    /// Query-only connection for read-only endpoints so they never contend with `store` writes.
    /// Opened lazily on first read so write-only CLI commands (e.g. `drover drive`) never allocate a second
    /// SQLite connection or page cache.
    read_store: OnceLock<Option<Mutex<Store>>>,
    lanes: Arc<dyn LaneRunner>,
    worktrees: Arc<dyn WorktreeManager>,
    host_factory: HostFactory,
    cached_hosts: Mutex<HashMap<String, Arc<dyn RepoHost>>>,
    /// Per-repo open PR snapshot cache shared between drive ticks and `status` polls.
    cached_open_prs: Mutex<OpenPrsCache>,
    open_prs_cache_ttl: Duration,
    /// Materialized CQRS read projection for `status_with_done_hours`, invalidated by store/config/PR generations.
    status_projection: Mutex<Option<Arc<StatusProjection>>>,
    /// Monotonic generation assigned to each materialized or incrementally updated `StatusProjection`.
    projection_gen: AtomicU64,
    /// Count of full SQLite projection rebuilds (observable in tests to verify O(1) write-through).
    projection_rebuilds: AtomicU64,
    /// Pre-serialized `/api/v1/status` JSON payload keyed by `(proj_gen, done_hours, live fields)`.
    status_json_cache: Mutex<Option<CachedStatusJson>>,
    /// In-memory cache of the initialized VAPID secret key (base64) so `GET /api/v1/push/vapid-key` never
    /// takes the write lock once initialized.
    cached_vapid_key: RwLock<Option<String>>,
    push_transport: Arc<dyn PushTransport>,
    /// Send pushes on the calling thread instead of a background one (tests).
    push_inline: bool,
    /// Advisory lock file serializing `drive_now` across processes (CLI vs daemon). `None` skips locking.
    drive_lock: Option<PathBuf>,
    ci: ci::Slot,
    kick_hook: RwLock<Option<KickHook>>,
    /// Serializes ratchet measurement runs within one service instance so concurrent ticks or API calls never distort
    /// timings (also covers in-memory test stores that have no lock file).
    ratchet_run_lock: Mutex<()>,
    /// Advisory lock file serializing ratchet measurement runs across processes sharing `state_db` (CLI vs daemon).
    /// `None` for in-memory stores.
    ratchet_lock: Option<PathBuf>,
    /// Coordinates non-blocking background ratchet passes queued by HTTP/MCP `run_jobs`.
    ratchet_worker: Mutex<RatchetWorker>,
    /// Notified whenever the active background ratchet worker clears `active_worker`.
    ratchet_worker_done: Condvar,
    /// In-process running jobs, pinned job worktrees, and active housekeeping worktree evictions.
    job_state: Mutex<JobRuntimeState>,
    /// Notified whenever `housekeep` finishes evicting a job worktree and clears `evicting_worktrees`.
    worktree_eviction_done: Condvar,
    /// Serializes agent job-lane listing, harvesting, `max_job_lanes` checks, and spawning so concurrent manual
    /// triggers and scheduled ticks cannot race past `max_job_lanes`.
    job_lane_lock: Mutex<()>,
    /// Incremented after an agent job lane spawns (before recording its `spawned` event or dropping its
    /// `running` slot) so concurrent `begin_single_job`, `list_jobs_status`, and `housekeep` calls re-list Shed
    /// lanes instead of acting on an ABA stale snapshot.
    job_lane_gen: AtomicU64,
    /// Directory holding cross-process advisory lock files for job reservations, worktree eviction coordination,
    /// and job-lane serialization (`<work_dir>/.job-locks` in production and custom-`work_dir` tests).
    job_locks_root: Option<PathBuf>,
}

impl DroverService {
    pub fn open(config: Config) -> Result<Self> {
        Self::open_with_path(config, None)
    }

    pub fn open_with_path(config: Config, config_path: Option<PathBuf>) -> Result<Self> {
        let store = Store::open(&config.state_db)?;
        let read_store_path = store.path();
        let config_state_db = config.state_db.clone();
        let job_locks_root = Some(job_locks_dir(&config.work_dir));
        let lanes: Arc<dyn LaneRunner> = Arc::new(ShedRunner::new(config.shed_socket.clone()));
        let worktrees: Arc<dyn WorktreeManager> = Arc::new(GitWorktreeManager {
            work_dir: config.work_dir.clone(),
        });
        let host_factory: HostFactory = Arc::new(build_host);
        Ok(Self::new_inner(
            config,
            config_path,
            store,
            read_store_path,
            lanes,
            worktrees,
            host_factory,
            Some(drive_lock_path(&config_state_db)),
            ci::Slot::new(Some(&config_state_db)),
            Some(ratchet_lock_path(&config_state_db)),
            job_locks_root,
        ))
    }

    pub fn with_components(
        config: Config,
        store: Store,
        lanes: Arc<dyn LaneRunner>,
        worktrees: Arc<dyn WorktreeManager>,
        host_factory: HostFactory,
    ) -> Self {
        let read_store_path = store.path();
        let ratchet_lock = read_store_path.as_deref().map(ratchet_lock_path);
        let ci = ci::Slot::new(read_store_path.as_deref());
        let job_locks_root = if config.work_dir == Config::default().work_dir {
            read_store_path.as_deref().map(|p| p.with_extension("job-locks"))
        } else {
            Some(job_locks_dir(&config.work_dir))
        };
        Self::new_inner(
            config,
            None,
            store,
            read_store_path,
            lanes,
            worktrees,
            host_factory,
            None,
            ci,
            ratchet_lock,
            job_locks_root,
        )
    }

    fn new_inner(
        config: Config,
        config_path: Option<PathBuf>,
        store: Store,
        read_store_path: Option<PathBuf>,
        lanes: Arc<dyn LaneRunner>,
        worktrees: Arc<dyn WorktreeManager>,
        host_factory: HostFactory,
        drive_lock: Option<PathBuf>,
        ci: ci::Slot,
        ratchet_lock: Option<PathBuf>,
        job_locks_root: Option<PathBuf>,
    ) -> Self {
        Self {
            config: RwLock::new(ConfigState::new(config)),
            config_path,
            store: Arc::new(Mutex::new(store)),
            read_store_path,
            read_store: OnceLock::new(),
            lanes,
            worktrees,
            host_factory,
            cached_hosts: Mutex::new(HashMap::new()),
            cached_open_prs: Mutex::new(OpenPrsCache::default()),
            open_prs_cache_ttl: OPEN_PRS_CACHE_TTL,
            status_projection: Mutex::new(None),
            projection_gen: AtomicU64::new(0),
            projection_rebuilds: AtomicU64::new(0),
            status_json_cache: Mutex::new(None),
            cached_vapid_key: RwLock::new(None),
            push_transport: Arc::new(CurlTransport),
            push_inline: false,
            drive_lock,
            ci,
            kick_hook: RwLock::new(None),
            ratchet_run_lock: Mutex::new(()),
            ratchet_lock,
            ratchet_worker: Mutex::new(RatchetWorker::default()),
            ratchet_worker_done: Condvar::new(),
            job_state: Mutex::new(JobRuntimeState::default()),
            worktree_eviction_done: Condvar::new(),
            job_lane_lock: Mutex::new(()),
            job_lane_gen: AtomicU64::new(0),
            job_locks_root,
        }
    }

    /// Install the hook [`Self::kick`] calls, replacing any earlier one.
    pub fn set_kick_hook(&self, hook: KickHook) {
        if let Ok(mut g) = self.kick_hook.write() {
            *g = Some(hook);
        }
    }

    /// Ask for a drive tick of `repo` (every repo for `None`) soon. Without a hook (CLI, tests) nothing happens:
    /// the next tick picks the change up.
    pub fn kick(&self, repo: Option<&str>, reason: &str) {
        let hook = self.kick_hook.read().ok().and_then(|g| g.clone());
        if let Some(hook) = hook {
            hook(repo, reason);
        }
    }

    pub(crate) fn with_store<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R> {
        let guard = self.store.lock().map_err(|_| anyhow!("store lock poisoned"))?;
        f(&guard)
    }

    /// Run a single-row mutation on `store` and incrementally update any warm [`StatusProjection`] without
    /// re-scanning SQLite, falling back cleanly to a rebuild if an external writer intervened.
    fn with_store_projected<R>(&self, f: impl FnOnce(&Store) -> Result<(R, Option<ProjectionDelta>)>) -> Result<R> {
        let writer = self.store.lock().map_err(|_| anyhow!("store lock poisoned"))?;
        let has_proj = self
            .status_projection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        let pre_writer_ver = if has_proj { Some(writer.state_version()?) } else { None };
        let (res, delta) = f(&writer)?;
        if let (Some(pre_ver), Some(delta)) = (pre_writer_ver, delta) {
            self.try_apply_projection_delta(&writer, pre_ver, delta);
        }
        Ok(res)
    }

    pub(crate) fn store_access(&self) -> crate::db::StoreAccess<'_> {
        crate::db::StoreAccess::Locked(&self.store)
    }

    fn read_store(&self) -> Option<&Mutex<Store>> {
        let path = self.read_store_path.as_deref()?;
        self.read_store
            .get_or_init(|| Store::open_reader(path).ok().map(Mutex::new))
            .as_ref()
    }

    /// [`Self::with_store`] for read-only work: on the query-only connection when there is one, so a drive
    /// holding `store` through slow checks never stalls it.
    pub(crate) fn with_read_store<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R> {
        let Some(reader) = self.read_store() else {
            return self.with_store(f);
        };
        let guard = reader.lock().map_err(|_| anyhow!("read store lock poisoned"))?;
        f(&guard)
    }

    pub(crate) fn read_cfg(&self) -> Result<Arc<Config>> {
        self.config
            .read()
            .map(|g| Arc::clone(&g.config))
            .map_err(|_| anyhow!("config lock poisoned"))
    }

    pub(crate) fn scheduling_snapshot(&self) -> Result<(Arc<Config>, Arc<Schedule>)> {
        self.config
            .read()
            .map(|g| (Arc::clone(&g.config), Arc::clone(&g.schedule)))
            .map_err(|_| anyhow!("config lock poisoned"))
    }

    fn read_cfg_with_gen(&self) -> Result<(Arc<Config>, Arc<[String]>, u64)> {
        self.config
            .read()
            .map(|g| (Arc::clone(&g.config), Arc::clone(&g.configured_providers), g.gen))
            .map_err(|_| anyhow!("config lock poisoned"))
    }

    pub fn set_repo_paused(&self, repo_name: &str, paused: bool, actor: &str) -> Result<RepoStatus> {
        {
            let mut guard = self.config.write().map_err(|_| anyhow!("config lock poisoned"))?;
            let mut next = (*guard.config).clone();
            let rcfg = next
                .repo
                .get_mut(repo_name)
                .ok_or_else(|| anyhow!("unknown repo `{repo_name}`"))?;
            rcfg.paused = paused;
            if let Some(path) = &self.config_path {
                next.save(path)?;
            }
            guard.configured_providers = configured_providers_of(&next);
            guard.config = Arc::new(next);
            guard.gen = guard.gen.wrapping_add(1);
        }
        self.with_store(|s| {
            s.append_event(
                repo_name,
                None,
                if paused { "repo-paused" } else { "repo-resumed" },
                actor,
                &serde_json::json!({ "paused": paused }),
            )
        })?;
        self.invalidate_open_prs_cache(repo_name);
        if paused {
            self.harvest_paused(Some(repo_name), actor);
        }
        let snap = self.status()?;
        snap.repos
            .iter()
            .find(|r| r.name == repo_name)
            .cloned()
            .ok_or_else(|| anyhow!("repo `{repo_name}` missing after update"))
    }

    pub(crate) fn lane_runner(&self) -> &dyn LaneRunner {
        self.lanes.as_ref()
    }

    pub(crate) fn host(&self, repo_name: &str) -> Result<Arc<dyn RepoHost>> {
        {
            let guard = self
                .cached_hosts
                .lock()
                .map_err(|_| anyhow!("host cache lock poisoned"))?;
            if let Some(h) = guard.get(repo_name) {
                return Ok(Arc::clone(h));
            }
        }
        let cfg_all = self.read_cfg()?;
        let cfg = cfg_all.repo(repo_name)?;
        let boxed = (self.host_factory)(cfg)?;
        let arc: Arc<dyn RepoHost> = Arc::from(boxed);
        let mut guard = self
            .cached_hosts
            .lock()
            .map_err(|_| anyhow!("host cache lock poisoned"))?;
        guard.insert(repo_name.to_string(), Arc::clone(&arc));
        Ok(arc)
    }

    /// Every configured provider and every Shed provider with at least one signed-in account, read outside the store
    /// lock; a configured provider Shed can't list shows none.
    fn list_accounts_with_providers(&self, configured: &Arc<[String]>) -> ListedAccounts {
        let all = self.lanes.all_accounts().unwrap_or_default();
        if all.is_empty() {
            return ListedAccounts::EmptyConfigured(Arc::clone(configured));
        }
        let mut result: BTreeMap<String, Vec<AccountInfo>> = BTreeMap::new();
        for (provider, accounts) in all {
            if configured.binary_search(&provider).is_ok() || accounts.iter().any(AccountInfo::is_signed_in) {
                result.insert(provider, accounts);
            }
        }
        for provider in configured.iter() {
            result.entry(provider.clone()).or_default();
        }
        ListedAccounts::Populated(result.into_iter().collect())
    }

    pub fn status(&self) -> Result<StatusSnapshot> {
        self.status_with_done_hours(DEFAULT_DONE_HOURS)
    }

    /// Pre-serialized JSON bytes for `/api/v1/status` with `recent_done` covering `done_hours`.
    ///
    /// Reuses cached bytes across polls when the materialized projection and live lane/account fields are
    /// unchanged, splicing only the leading `"now":<ts>` prefix when the unix timestamp ticks.
    pub fn status_json_with_done_hours(&self, done_hours: u64) -> Result<Arc<[u8]>> {
        let (proj_gen, snap) = self.status_with_projection(done_hours)?;
        let Some(proj_gen) = proj_gen else {
            return Ok(Arc::from(serde_json::to_vec(&snap)?));
        };
        {
            let mut guard = self.status_json_cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(cached) = guard.as_mut() {
                if cached.proj_gen == proj_gen
                    && cached.done_hours == done_hours
                    && cached.heavy == snap.heavy
                    && cached.active_lanes == snap.active_lanes
                    && cached.accounts == snap.accounts
                {
                    if cached.now == snap.now {
                        return Ok(Arc::clone(&cached.bytes));
                    }
                    if let Some(tail) = cached.tail_offset.and_then(|off| cached.bytes.get(off..)) {
                        let prefix = format!("{{\"now\":{}", snap.now);
                        let mut out = Vec::with_capacity(prefix.len().saturating_add(tail.len()));
                        out.extend_from_slice(prefix.as_bytes());
                        out.extend_from_slice(tail);
                        let bytes: Arc<[u8]> = Arc::from(out);
                        cached.now = snap.now;
                        cached.tail_offset = Some(prefix.len());
                        cached.bytes = Arc::clone(&bytes);
                        return Ok(bytes);
                    }
                }
            }
        }
        let encoded = serde_json::to_vec(&snap)?;
        let tail_offset = json_tail_offset(&encoded, snap.now);
        let bytes: Arc<[u8]> = Arc::from(encoded);
        let entry = CachedStatusJson {
            proj_gen,
            done_hours,
            now: snap.now,
            heavy: snap.heavy,
            active_lanes: snap.active_lanes,
            accounts: snap.accounts,
            bytes: Arc::clone(&bytes),
            tail_offset,
        };
        *self.status_json_cache.lock().unwrap_or_else(PoisonError::into_inner) = Some(entry);
        Ok(bytes)
    }

    fn next_projection_gen(&self) -> u64 {
        let next = self.projection_gen.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        if next == 0 {
            self.projection_gen.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
        } else {
            next
        }
    }

    fn store_open_prs_cache(&self, repo: &str, prs: Vec<HostPr>) {
        let mut guard = self.cached_open_prs.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if let Some((ts, existing)) = guard.entries.get_mut(repo) {
            if existing.as_ref() == prs.as_slice() {
                *ts = now;
                return;
            }
        }
        guard.gen = guard.gen.wrapping_add(1);
        guard.entries.insert(repo.to_string(), (now, Arc::from(prs)));
    }

    fn invalidate_open_prs_cache(&self, repo: &str) {
        let mut guard = self.cached_open_prs.lock().unwrap_or_else(PoisonError::into_inner);
        guard.gen = guard.gen.wrapping_add(1);
        guard.all_fresh_for_config_gen = None;
        guard.entries.remove(repo);
    }

    fn snapshot_cached_open_prs(&self, cfg_all: &Config) -> (u64, HashMap<String, Arc<[HostPr]>>) {
        let guard = self.cached_open_prs.lock().unwrap_or_else(PoisonError::into_inner);
        let mut map = HashMap::new();
        for (name, rcfg) in &cfg_all.repo {
            if rcfg.paused {
                continue;
            }
            if let Some((_, prs)) = guard.entries.get(name) {
                map.insert(name.clone(), Arc::clone(prs));
            }
        }
        (guard.gen, map)
    }

    fn lookup_open_prs_cache(&self, cfg_all: &Config, config_gen: u64, cache_enabled: bool) -> OpenPrsCacheLookup {
        let now = Instant::now();
        let mut guard = self.cached_open_prs.lock().unwrap_or_else(PoisonError::into_inner);
        if cache_enabled
            && guard
                .all_fresh_for_config_gen
                .is_some_and(|(cg, until)| cg == config_gen && now < until)
        {
            return OpenPrsCacheLookup::Hit { gen: guard.gen };
        }
        let mut missing_names = Vec::new();
        let mut earliest_ts: Option<Instant> = None;
        for (name, rcfg) in &cfg_all.repo {
            if rcfg.paused {
                continue;
            }
            if cache_enabled {
                if let Some((ts, _)) = guard.entries.get(name) {
                    if now.saturating_duration_since(*ts) < self.open_prs_cache_ttl {
                        earliest_ts = Some(earliest_ts.map_or(*ts, |prev| prev.min(*ts)));
                        continue;
                    }
                }
            }
            missing_names.push(name.clone());
        }
        if cache_enabled && missing_names.is_empty() {
            guard.all_fresh_for_config_gen = earliest_ts
                .and_then(|ts| ts.checked_add(self.open_prs_cache_ttl))
                .or_else(|| now.checked_add(self.open_prs_cache_ttl))
                .map(|until| (config_gen, until));
            return OpenPrsCacheLookup::Hit { gen: guard.gen };
        }
        let mut cached = HashMap::new();
        if cache_enabled {
            for (name, rcfg) in &cfg_all.repo {
                if rcfg.paused {
                    continue;
                }
                if let Some((ts, prs)) = guard.entries.get(name) {
                    if now.saturating_duration_since(*ts) < self.open_prs_cache_ttl {
                        cached.insert(name.clone(), Arc::clone(prs));
                    }
                }
            }
        }
        OpenPrsCacheLookup::Miss {
            start_gen: guard.gen,
            cached,
            missing_names,
        }
    }

    fn store_fetched_open_prs(
        &self,
        cfg_all: &Config,
        config_gen: u64,
        cache_enabled: bool,
        start_gen: u64,
        mut out: HashMap<String, Arc<[HostPr]>>,
        fetched: Vec<(String, Option<Vec<HostPr>>)>,
        mut all_fetched_ok: bool,
    ) -> OpenPrsFetch {
        let fetched_at = Instant::now();
        let mut guard = self.cached_open_prs.lock().unwrap_or_else(PoisonError::into_inner);
        let cache_writable = cache_enabled && guard.gen == start_gen;
        let mut changed_any = false;
        for (name, prs_opt) in fetched {
            if let Some(prs) = prs_opt {
                let arc_prs: Arc<[HostPr]> = Arc::from(prs);
                if cache_writable {
                    let unchanged = guard
                        .entries
                        .get(&name)
                        .is_some_and(|(_, existing)| existing.as_ref() == arc_prs.as_ref());
                    if !unchanged {
                        changed_any = true;
                    }
                    guard.entries.insert(name.clone(), (fetched_at, Arc::clone(&arc_prs)));
                }
                out.insert(name, arc_prs);
            } else {
                all_fetched_ok = false;
            }
        }
        if cache_writable && changed_any {
            guard.gen = guard.gen.wrapping_add(1);
        }
        if cache_writable && all_fetched_ok {
            let earliest_ts = cfg_all
                .repo
                .iter()
                .filter(|(_, rcfg)| !rcfg.paused)
                .filter_map(|(name, _)| guard.entries.get(name).map(|(ts, _)| *ts))
                .min();
            guard.all_fresh_for_config_gen = earliest_ts
                .and_then(|ts| ts.checked_add(self.open_prs_cache_ttl))
                .map(|until| (config_gen, until));
            if changed_any {
                OpenPrsFetch::CachedFresh {
                    gen: guard.gen,
                    map: out,
                }
            } else {
                OpenPrsFetch::CachedHit { gen: guard.gen }
            }
        } else {
            OpenPrsFetch::Uncached(out)
        }
    }

    fn fetch_active_open_prs(&self, cfg_all: &Config, config_gen: u64) -> OpenPrsFetch {
        let cache_enabled = !self.open_prs_cache_ttl.is_zero();
        let (start_gen, cached, missing_names) = match self.lookup_open_prs_cache(cfg_all, config_gen, cache_enabled) {
            OpenPrsCacheLookup::Hit { gen } => return OpenPrsFetch::CachedHit { gen },
            OpenPrsCacheLookup::Miss {
                start_gen,
                cached,
                missing_names,
            } => (start_gen, cached, missing_names),
        };
        let expected_missing = missing_names.len();
        let missing: Vec<(String, Arc<dyn RepoHost>)> = missing_names
            .into_iter()
            .filter_map(|name| self.host(&name).ok().map(|h| (name, h)))
            .collect();
        if missing.is_empty() {
            return OpenPrsFetch::Uncached(cached);
        }
        let hosts_ok = missing.len() == expected_missing;
        let fetched = fetch_hosts_open_prs(missing);
        let all_fetched_ok = hosts_ok && fetched.len() == expected_missing;
        self.store_fetched_open_prs(
            cfg_all,
            config_gen,
            cache_enabled,
            start_gen,
            cached,
            fetched,
            all_fetched_ok,
        )
    }

    fn cached_status_projection(&self, key: StatusProjectionKey, now: i64) -> Option<Arc<StatusProjection>> {
        let proj = self
            .status_projection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let valid = proj.key == key
            && now >= proj.built_at_now
            && proj.recent_done_valid_until.is_none_or(|until| now <= until);
        valid.then_some(proj)
    }

    fn resolve_open_prs_fetch(
        &self,
        cfg_all: &Config,
        open_prs_fetch: OpenPrsFetch,
    ) -> (Option<u64>, HashMap<String, Arc<[HostPr]>>) {
        match open_prs_fetch {
            OpenPrsFetch::CachedHit { gen } => {
                let (snap_gen, map) = self.snapshot_cached_open_prs(cfg_all);
                ((snap_gen == gen).then_some(gen), map)
            }
            OpenPrsFetch::CachedFresh { gen, map } => (Some(gen), map),
            OpenPrsFetch::Uncached(map) => (None, map),
        }
    }

    fn try_apply_projection_delta(&self, writer: &Store, pre_writer_ver: (u64, i64), delta: ProjectionDelta) {
        let Ok(post_writer_ver) = writer.state_version() else {
            return;
        };
        if post_writer_ver.1 != pre_writer_ver.1 {
            return;
        }
        let reader_guard;
        let new_reader_ver = if self.read_store_path.is_some() {
            let Some(reader_mutex) = self.read_store.get().and_then(Option::as_ref) else {
                return;
            };
            let Ok(guard) = reader_mutex.lock() else {
                return;
            };
            let Ok(ver) = guard.state_version() else {
                return;
            };
            if writer.data_version().ok() != Some(pre_writer_ver.1) {
                return;
            }
            reader_guard = Some(guard);
            ver
        } else {
            reader_guard = None;
            post_writer_ver
        };
        let mut proj_slot = self.status_projection.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(current) = proj_slot.as_ref() else {
            return;
        };
        if current.writer_version != Some(pre_writer_ver) {
            return;
        }
        let Ok((cfg_all, _, config_gen)) = self.read_cfg_with_gen() else {
            return;
        };
        if current.key.config_gen != config_gen {
            return;
        }
        let next_gen = self.next_projection_gen();
        let updated = apply_delta_to_projection(
            current,
            delta,
            &cfg_all,
            &self.cached_open_prs,
            new_reader_ver,
            post_writer_ver,
            next_gen,
        );
        if let Some(next_proj) = updated {
            *proj_slot = Some(Arc::new(next_proj));
        }
        drop(proj_slot);
        drop(reader_guard);
    }

    /// Full daemon status snapshot, with `recent_done` populated for the past `done_hours` hours.
    pub(crate) fn status_with_done_hours(&self, done_hours: u64) -> Result<StatusSnapshot> {
        Ok(self.status_with_projection(done_hours)?.1)
    }

    fn cache_projection(
        &self,
        mut proj: StatusProjection,
        is_separate_reader: bool,
        pre_writer_ver: Option<(u64, i64)>,
    ) -> u64 {
        let generation = proj.gen;
        proj.writer_version = if is_separate_reader {
            pre_writer_ver.and_then(|pre| {
                self.store
                    .try_lock()
                    .ok()
                    .and_then(|w| w.state_version().ok())
                    .filter(|post| *post == pre)
            })
        } else {
            Some(proj.key.store_version)
        };
        *self.status_projection.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(proj));
        generation
    }

    fn status_with_projection(&self, done_hours: u64) -> Result<(Option<u64>, StatusSnapshot)> {
        let active_lanes = self.lanes.list_lanes(None).unwrap_or_default();
        let (cfg_all, configured_providers, config_gen) = self.read_cfg_with_gen()?;
        let listed_accounts = self.list_accounts_with_providers(&configured_providers);
        let open_prs_fetch = self.fetch_active_open_prs(&cfg_all, config_gen);
        let (cached_gen, mut snapshot) = self.with_read_store(|store| {
            let store_version = store.state_version()?;
            let now = Store::now_ts();
            if let OpenPrsFetch::CachedHit { gen } = &open_prs_fetch {
                let expected = StatusProjectionKey {
                    store_version,
                    config_gen,
                    open_prs_gen: *gen,
                    done_hours,
                };
                if let Some(proj) = self.cached_status_projection(expected, now) {
                    let snap = snapshot_from_projection(store, &cfg_all, &proj, active_lanes, listed_accounts, now)?;
                    return Ok((Some(proj.gen), snap));
                }
            }
            let is_separate_reader =
                self.read_store_path.is_some() && self.read_store.get().is_some_and(Option::is_some);
            let pre_writer_ver = if is_separate_reader {
                self.store.try_lock().ok().and_then(|w| w.state_version().ok())
            } else {
                None
            };
            let build_store_version = store.state_version()?;
            let (cacheable_open_prs_gen, open_prs_by_repo) = self.resolve_open_prs_fetch(&cfg_all, open_prs_fetch);
            let key = StatusProjectionKey {
                store_version: build_store_version,
                config_gen,
                open_prs_gen: cacheable_open_prs_gen.unwrap_or(0),
                done_hours,
            };
            let proj_gen = self.next_projection_gen();
            let proj = build_status_projection(store, &cfg_all, &open_prs_by_repo, key, proj_gen, now)?;
            self.projection_rebuilds.fetch_add(1, Ordering::Relaxed);
            let snap = snapshot_from_projection(store, &cfg_all, &proj, active_lanes, listed_accounts, now)?;
            let post_store_version = store.state_version()?;
            let cached_gen = if cacheable_open_prs_gen.is_some() && post_store_version == build_store_version {
                Some(self.cache_projection(proj, is_separate_reader, pre_writer_ver))
            } else {
                None
            };
            Ok((cached_gen, snap))
        })?;
        if let Ok(Some(active)) = self.ci.current() {
            active.account(&mut snapshot.heavy);
            snapshot.heavy_in_flight = snapshot.heavy.active;
        }
        Ok((cached_gen, snapshot))
    }

    pub fn queue_list(&self, repo: Option<&str>, include_terminal: bool) -> Result<Vec<QueueEntry>> {
        self.with_read_store(|s| s.queue_list(repo, include_terminal))
    }

    /// Recently merged issues within the past `done_hours` hours, newest first.
    pub fn recent_done(&self, repo: Option<&str>, done_hours: u64) -> Result<Vec<RecentDoneItem>> {
        self.with_read_store(|s| s.recent_done(repo, done_hours))
    }

    /// Queue `issue` of `repo`, after checking on the host that it is an issue that exists: a PR number or a
    /// missing issue is refused, so a typo never becomes a lane.
    pub fn queue_add(&self, repo: &str, issue: u64, actor: &str) -> Result<QueueEntry> {
        let _ = self.read_cfg()?.repo(repo)?;
        let hi = self.verified_issue(repo, issue)?;
        let entry = self.with_store_projected(|s| {
            let (entry, event) =
                s.queue_add_labeled_with_event(repo, issue, Some(&hi.title), Some(&hi.url), &hi.labels, actor)?;
            let delta = event.map(|ev| ProjectionDelta::QueueUpserted {
                entry: entry.clone(),
                event: Some(ev),
                complete: true,
            });
            Ok((entry, delta))
        })?;
        self.kick(Some(repo), "issue queued");
        Ok(entry)
    }

    /// Queue `issue` of `repo` at top priority (ahead of regular backlog items) using metadata already returned by
    /// the host, emitting a `queued` event and kicking drive.
    pub(crate) fn queue_add_front_known(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        labels: &[String],
        actor: &str,
    ) -> Result<QueueEntry> {
        let entry = self.with_store_projected(|s| {
            let (entry, event) = s.queue_add_front_labeled_with_event(repo, issue, title, issue_url, labels, actor)?;
            let delta = event.map(|ev| ProjectionDelta::QueueUpserted {
                entry: entry.clone(),
                event: Some(ev),
                complete: true,
            });
            Ok((entry, delta))
        })?;
        self.kick(Some(repo), "issue queued");
        Ok(entry)
    }

    /// Queue `issue` of `repo` as a spike (drover#2): a time-boxed lane on `wip/spike-<slug>` that answers the
    /// question in the issue body, with no gates, review or PR. `timebox_secs` overrides the repo's
    /// `spike_timebox_secs` (default 2h).
    pub fn queue_add_spike(
        &self,
        repo: &str,
        issue: u64,
        timebox_secs: Option<u64>,
        actor: &str,
    ) -> Result<QueueEntry> {
        let cfg = self.read_cfg()?.repo(repo)?.clone();
        let hi = self.verified_issue(repo, issue)?;
        let spike = crate::model::SpikeState {
            timebox_secs: timebox_secs.unwrap_or(cfg.spike_timebox_secs),
            branch: crate::spike::branch_name(issue, &hi.title),
            ..crate::model::SpikeState::default()
        };
        let entry = self.with_store_projected(|s| {
            let (entry, event) =
                s.queue_add_spike_with_event(repo, issue, Some(&hi.title), Some(&hi.url), spike, actor)?;
            let delta = event.map(|ev| ProjectionDelta::QueueUpserted {
                entry: entry.clone(),
                event: Some(ev),
                complete: true,
            });
            Ok((entry, delta))
        })?;
        self.kick(Some(repo), "spike queued");
        Ok(entry)
    }

    /// Queue `issue` of `repo` adopting an existing open PR (`--from-pr` / `POST /api/v1/queue/adopt`).
    ///
    /// Refuses closed/merged PRs, fork or unverified head-repository PRs, spike branches, PRs linked to a different
    /// issue, and PRs whose `base_branch` does not match the repo's `integration` branch (`BASE_MISMATCH`).
    pub fn queue_add_from_pr(&self, repo: &str, issue: u64, pr_number: u64, actor: &str) -> Result<QueueEntry> {
        let cfg = self.read_cfg()?.repo(repo)?.clone();
        let hi = self.verified_issue(repo, issue)?;
        let host = self.host(repo)?;
        let pr = host
            .get_pr(pr_number)
            .map_err(|e| anyhow!("{repo} PR #{pr_number}: failed to load PR from host ({e:#})"))?;
        validate_pr_for_adoption(repo, &cfg, issue, &pr)?;
        let entry = self
            .with_store(|s| s.queue_add_from_pr(repo, issue, Some(&hi.title), Some(&hi.url), &hi.labels, &pr, actor))?;
        self.invalidate_open_prs_cache(repo);
        self.kick(Some(repo), "pr adopted");
        Ok(entry)
    }

    /// `issue` as the host has it, refused when it is a PR (every host numbers issues and PRs in one sequence, so
    /// a PR at that number means there is no issue there) or when the host has no such issue.
    pub(crate) fn verified_issue(&self, repo: &str, issue: u64) -> Result<HostIssue> {
        let host = self.host(repo)?;
        // From the full PR list, not `get_pr`: a failed `get_pr` can't tell "no PR there" from a host blip, and
        // a blip must refuse rather than let a PR number through.
        let prs = host
            .list_prs(false)
            .map_err(|e| anyhow!("{repo}#{issue}: can't list PRs to rule out a PR number ({e:#})"))?;
        if let Some(pr) = prs.iter().find(|p| p.number == issue) {
            return Err(anyhow!(
                "{repo}#{issue} is a pull request ({}), not an issue: queue the issue it fixes",
                pr.url
            ));
        }
        host.get_issue(issue)
            .map_err(|e| anyhow!("{repo}#{issue}: no such issue on the host ({e:#})"))
    }

    /// `drover land pause|resume`: hold or release PR merges for `repo`, or fleet-wide for `None`. Lanes (impl,
    /// checks, review, fix) keep working; a ready PR waits at its merge. Returns the holds in place afterwards.
    pub fn land_set_paused(
        &self,
        repo: Option<&str>,
        paused: bool,
        reason: &str,
        actor: &str,
    ) -> Result<Vec<LandHold>> {
        let scope = match repo {
            Some(r) => {
                let _ = self.read_cfg()?.repo(r)?;
                r
            }
            None => FLEET_SCOPE,
        };
        let holds = self.with_store(|s| {
            s.land_hold_set(scope, paused, reason, actor)?;
            s.land_holds()
        })?;
        if !paused {
            self.kick(repo, "landing resumed");
        }
        Ok(holds)
    }

    /// `drover amend`: add (or with `replace`, set) an owner note on a queued or in-flight issue. The note goes
    /// into the issue body's `## Amendments`, the entry's owner notes (every later impl/fix prompt), and the
    /// issue's live lane when it has one.
    pub fn amend(&self, repo: &str, issue: u64, text: &str, replace: bool, actor: &str) -> Result<AmendReport> {
        let _ = self.read_cfg()?.repo(repo)?;
        let text = text.trim();
        if text.is_empty() || text.contains('\n') {
            return Err(anyhow!("amend needs one non-empty line of text"));
        }
        let _ = self
            .with_read_store(|s| s.queue_get(repo, issue))?
            .filter(|e| !e.stage.is_terminal())
            .ok_or_else(|| anyhow!("{repo}#{issue} is not queued or in flight: amend only changes live work"))?;
        let line = amend::amendment_line(&civil_date(Store::now_ts()), text);
        let host = self.host(repo)?;
        let hi = host.get_issue(issue)?;
        // Both edits skip a line already there, so a retry after a failed local save adds nothing twice.
        host.edit_issue_body(issue, &amend::amend_body(&hi.body, &line, replace))?;

        // Re-read inside the write: drive may have moved the stage, lane or PR during the host calls above.
        let (notes, entry_lane) = self
            .with_store(|s| {
                s.queue_update_workflow(repo, issue, |fresh, wf| {
                    let notes =
                        amend::amend_notes(wf.notes.get(amend::OWNER_NOTES_KEY).map(String::as_str), &line, replace);
                    wf.notes.insert(amend::OWNER_NOTES_KEY.to_string(), notes.clone());
                    Ok((notes, fresh.lane.clone()))
                })
            })?
            .ok_or_else(|| anyhow!("{repo}#{issue} left the queue while amending; the issue body has the note"))?;
        let live_lane = entry_lane.filter(|name| {
            self.lanes
                .list_lanes(Some(repo))
                .is_ok_and(|ls| ls.iter().any(|l| &l.name == name && l.is_live()))
        });
        let sent = live_lane
            .as_deref()
            .map(|name| self.lanes.send_lane(name, &amend::lane_message(repo, issue, text)));
        let lane_error = sent.and_then(Result::err).map(|e| format!("{e:#}"));
        let lane_notified = live_lane.filter(|_| lane_error.is_none());
        self.with_store(|s| {
            s.append_event(
                repo,
                Some(issue),
                "amended",
                actor,
                &serde_json::json!({
                    "text": text,
                    "replace": replace,
                    "lane": lane_notified,
                    "lane_error": lane_error,
                }),
            )
        })?;
        Ok(AmendReport {
            repo: repo.to_string(),
            issue,
            notes,
            lane_notified,
            lane_error,
        })
    }

    /// `drover waiting`: why each queued or in-flight issue of `repo` (every repo for `None`) is waiting.
    pub fn waiting(&self, repo: Option<&str>) -> Result<Vec<WaitRow>> {
        let cfg_all = self.read_cfg()?;
        let targets = cfg_all.target_repos(repo)?;
        // An empty list would read every live lane as gone, so a shed outage is an error, not "Ready".
        let lanes = self
            .lanes
            .list_lanes(None)
            .map_err(|e| anyhow!("can't list shed lanes, so waiting can't tell which issues are live: {e:#}"))?;
        let now = Store::now_ts();
        let mut rows = Vec::new();
        for name in targets {
            let rcfg = cfg_all.repo(&name)?;
            let (entries, asks, hold) = self.with_read_store(|s| {
                Ok((
                    s.queue_list(Some(&name), true)?,
                    s.list_asks(Some(&name), true)?,
                    s.land_hold_for(&name)?,
                ))
            })?;
            let (effective_cap, recovery_active) =
                effective_in_flight_cap(rcfg.max_in_flight, rcfg.auto_recovery, rcfg.paused, &entries);
            let facts = RepoFacts {
                repo: &name,
                paused: rcfg.paused,
                entries: &entries,
                open_asks: &asks,
                lanes: &lanes,
                effective_cap,
                configured_cap: rcfg.max_in_flight,
                recovery_active,
                land_hold: hold.as_ref(),
                now,
            };
            rows.extend(entries.iter().filter_map(|e| waiting::explain(e, &facts)));
        }
        Ok(rows)
    }

    /// `drover doctor`: every readiness check of this host (shed, accounts, Anvil, Gatekeeper, backup, worktrees, setup gaps).
    pub fn doctor(&self) -> Result<crate::doctor::DoctorReport> {
        let cfg_all = self.read_cfg()?;
        // Only the queue/setup read holds the read store: the checks take seconds and drive, the API and amend need it.
        let (entries, setup) = self.with_read_store(|s| {
            let entries = s.queue_list(None, true)?;
            let setup = crate::setup_scan::snapshot_from_store(s, &cfg_all, None)?;
            Ok((entries, setup))
        })?;
        Ok(crate::doctor::run_with_setup(&cfg_all, &entries, &setup))
    }

    /// Every merge hold in place (`drover land status`).
    pub fn land_holds(&self) -> Result<Vec<LandHold>> {
        self.with_read_store(Store::land_holds)
    }

    pub fn queue_remove(&self, repo: &str, issue: u64, actor: &str) -> Result<bool> {
        self.with_store_projected(|s| {
            let (removed, event) = s.queue_remove_with_event(repo, issue, actor)?;
            let delta = removed.then(|| ProjectionDelta::QueueRemoved {
                repo: repo.to_string(),
                issue,
                event,
            });
            Ok((removed, delta))
        })
    }

    pub fn queue_reorder(&self, repo: &str, order: &[u64], actor: &str) -> Result<()> {
        let _ = self.read_cfg()?.repo(repo)?;
        self.with_store(|s| s.queue_reorder(repo, order, actor))
    }

    pub fn queue_set_blockers(&self, repo: &str, issue: u64, blockers: &[u64], actor: &str) -> Result<()> {
        let _ = self.read_cfg()?.repo(repo)?;
        self.with_store_projected(|s| {
            let (entry, event) = s.queue_set_blockers_with_event(repo, issue, blockers, actor)?;
            Ok((
                (),
                Some(ProjectionDelta::QueueUpserted {
                    entry,
                    event: Some(event),
                    complete: true,
                }),
            ))
        })
    }

    /// Park or unpark a queued issue; see [`Store::queue_set_parked`].
    pub fn queue_set_parked(&self, repo: &str, issue: u64, parked: bool, actor: &str) -> Result<bool> {
        let _ = self.read_cfg()?.repo(repo)?;
        self.with_store_projected(|s| {
            let (changed, entry, event) = s.queue_set_parked_with_event(repo, issue, parked, actor)?;
            let delta = entry.map(|e| ProjectionDelta::QueueUpserted {
                entry: e,
                event,
                complete: true,
            });
            Ok((changed, delta))
        })
    }

    pub fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>> {
        let mut lanes = self.lanes.list_lanes(repo)?;
        self.with_read_store(|store| enrich_lanes(store, &mut lanes, repo))?;
        Ok(lanes)
    }

    pub fn read_lane_tail(&self, name: &str, lines: usize) -> Result<String> {
        self.lanes.read_lane(name, lines)
    }

    /// Gracefully stop a drover-owned (`drv-*`) lane, detach and park its queued issue (so drive neither harvests a
    /// partial round nor respawns it until unparked), remove any raw HAR captures left behind, and emit a
    /// `lane-stopped` workflow event.
    pub fn stop_lane(&self, name: &str, actor: &str) -> Result<()> {
        if !is_drover_lane_name(name) {
            return Err(anyhow!(
                "refusing to stop non-drover session `{name}`: lane name must start with `drv-`"
            ));
        }
        let mut target = self.resolve_lane_target(name);
        // Detach and park before Shed emits Reply/Exited so a woken drive tick never harvests or respawns the lane.
        let stopped = self.with_store(|s| s.queue_stop_lane(name, actor))?;
        if let Err(err) = self.lanes.stop_lane(name) {
            if let Some(ref snap) = stopped {
                drop(self.with_store(|s| s.queue_restore_stopped_lane(name, snap)));
            }
            return Err(err);
        }
        let parked = stopped.as_ref().is_some_and(|s| s.parked);
        if let Some(snap) = stopped {
            target.repo = target.repo.or(Some(snap.repo));
            target.issue = target.issue.or(Some(snap.issue));
        }
        self.cleanup_terminated_lane_hars(name, &target);
        let repo_name = target.repo.unwrap_or_else(|| "drover".into());
        self.with_store(|s| {
            s.lane_watch_forget(name)?;
            s.append_event(
                &repo_name,
                target.issue,
                "lane-stopped",
                actor,
                &serde_json::json!({"lane": name, "action": "stop", "parked": parked}),
            )?;
            Ok(())
        })
    }

    /// Forcibly kill and remove a drover-owned (`drv-*`) lane, remove any raw HAR captures left behind, clear its
    /// queue/watch link without parking (so the next drive tick can respawn it cleanly), and emit a `lane-killed`
    /// workflow event.
    pub fn kill_lane(&self, name: &str, actor: &str) -> Result<()> {
        if !is_drover_lane_name(name) {
            return Err(anyhow!(
                "refusing to kill non-drover session `{name}`: lane name must start with `drv-`"
            ));
        }
        let mut target = self.resolve_lane_target(name);
        self.lanes.kill_lane(name)?;
        if target.cwd.is_some() {
            self.cleanup_terminated_lane_hars(name, &target);
        }
        let store_res = self.with_store(|s| {
            s.lane_watch_forget(name)?;
            if let Some((q_repo, q_issue)) = s.queue_clear_lane(name)? {
                target.repo.get_or_insert(q_repo);
                target.issue.get_or_insert(q_issue);
            }
            let repo_name = target.repo.as_deref().unwrap_or("drover");
            s.append_event(
                repo_name,
                target.issue,
                "lane-killed",
                actor,
                &serde_json::json!({"lane": name, "action": "kill"}),
            )?;
            Ok(())
        });
        if target.cwd.is_none() {
            self.cleanup_terminated_lane_hars(name, &target);
        }
        store_res
    }

    /// Best-effort lookup of `(repo, issue, role, cwd)` for a lane from Shed labels or active queue rows.
    fn resolve_lane_target(&self, name: &str) -> LaneTarget {
        let mut target = LaneTarget::default();
        if let Ok(lanes) = self.lanes.list_lanes(None) {
            if let Some(lane) = lanes.into_iter().find(|l| l.name == name) {
                target.repo = lane.repo;
                target.issue = lane.issue;
                target.role = lane.role;
                if !lane.cwd.is_empty() {
                    target.cwd = Some(PathBuf::from(lane.cwd));
                }
            }
        }
        if target.repo.is_none() || target.issue.is_none() {
            if let Ok(Some((repo, issue))) = self.with_read_store(|s| s.queue_find_by_lane(name)) {
                target.repo = target.repo.or(Some(repo));
                target.issue = target.issue.or(Some(issue));
            }
        }
        target
    }

    /// Remove any raw HAR captures left by a manually stopped or killed lane so credentials never persist on disk.
    fn cleanup_terminated_lane_hars(&self, name: &str, target: &LaneTarget) {
        let is_verify = target.role.as_deref() == Some("verify") || name.ends_with("-verify");
        let fallback_cwd = if target.cwd.is_none() {
            target.repo.as_deref().zip(target.issue).and_then(|(r, n)| {
                self.read_cfg()
                    .ok()
                    .map(|c| c.work_dir.join(r).join(format!("issue-{n}")))
            })
        } else {
            None
        };
        let Some(cwd) = target.cwd.as_deref().or(fallback_cwd.as_deref()) else {
            return;
        };
        if is_verify || crate::har::is_issue_worktree_dir(cwd) {
            crate::har::clear_har_files(cwd);
        }
    }

    pub fn create_ask(
        &self,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        question: &str,
        options: &[String],
        actor: &str,
    ) -> Result<AskRecord> {
        let ask = self.with_store_projected(|s| {
            let (ask, event) = s.create_ask_with_event(repo, issue, kind, question, options, actor)?;
            Ok((ask.clone(), Some(ProjectionDelta::AskCreated { ask, event })))
        })?;
        if let (Ok(cfg_all), Ok(v)) = (self.read_cfg(), serde_json::to_value(&ask)) {
            webhook::dispatch(&cfg_all.webhook, "ask.opened", repo, &v);
        }
        self.push_notify(repo, PushMessage::for_ask(&ask));
        Ok(ask)
    }

    pub fn list_asks(&self, repo: Option<&str>, open_only: bool) -> Result<Vec<AskRecord>> {
        self.with_read_store(|s| s.list_asks(repo, open_only))
    }

    /// The bytes of image `name` attached to ask `id`, or `None` when the ask has no such image. Only a file the ask
    /// lists is ever read, matched by exact file name, so `name` can never reach outside it (no `/`, `..` or
    /// symlinks).
    pub fn ask_image(&self, id: &str, name: &str) -> Result<Option<Vec<u8>>> {
        if !is_plain_file_name(name) {
            return Ok(None);
        }
        let Some(ask) = self.with_read_store(|s| s.get_ask(id))? else {
            return Ok(None);
        };
        let Some(path) = ask
            .images
            .iter()
            .map(PathBuf::from)
            .find(|p| p.file_name().is_some_and(|f| f == name))
        else {
            return Ok(None);
        };
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
            return Ok(None);
        }
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow!("reading ask {id} image {name}: {e}")),
        }
    }

    pub fn answer_ask(&self, id: &str, choice: &str, actor: &str) -> Result<AskRecord> {
        let adopted_pr = self.validate_pr_adopt_ask_choice(id, choice)?;
        let ask = self.with_store_projected(|s| {
            let (ask, updated_queue, events) = s.answer_ask_with_pr_delta(id, choice, actor, adopted_pr.as_ref())?;
            let delta = ProjectionDelta::AskAnswered {
                ask_id: ask.id.clone(),
                repo: ask.repo.clone(),
                updated_queue,
                events,
            };
            Ok((ask, Some(delta)))
        })?;
        if ask.kind == "pr-adopt" || adopted_pr.is_some() {
            self.invalidate_open_prs_cache(&ask.repo);
        }
        if ask.kind == crate::signal::SIGNAL_ASK_KIND {
            self.apply_signal_ask_answer(&ask, actor);
        } else if ask.kind == crate::ratchet::invariants::LAW_ASK_KIND {
            crate::ratchet::invariants::apply_law_ask_answer(self, &ask, actor);
        } else if ask.kind == crate::ratchet::file::REMOVAL_ASK_KIND {
            crate::ratchet::file::apply_removal_ask_answer(self, &ask, actor);
        }
        if let (Ok(cfg_all), Ok(v)) = (self.read_cfg(), serde_json::to_value(&ask)) {
            webhook::dispatch(&cfg_all.webhook, "ask.answered", &ask.repo, &v);
        }
        self.kick(Some(&ask.repo), "ask answered");
        Ok(ask)
    }

    /// For a drive-owned open `pr-adopt` ask, verify that a non-park / non-`Start fresh` answer matches one of
    /// the ask's offered `Adopt PR #N (<branch>)` options and revalidate that PR against live host state using the
    /// same constraints as `--from-pr`.
    fn validate_pr_adopt_ask_choice(&self, id: &str, choice: &str) -> Result<Option<HostPr>> {
        let maybe = self.with_read_store(|s| {
            Ok(match s.get_ask(id)? {
                Some(a) => Some((a, s.is_drive_owned(id)?)),
                None => None,
            })
        })?;
        let Some((ask, true)) = maybe else {
            return Ok(None);
        };
        if ask.status != "open" || ask.kind != "pr-adopt" {
            return Ok(None);
        }
        let resolved = crate::model::resolve_ask_choice(&ask.options, choice);
        if crate::model::is_park_answer(&resolved)
            || resolved
                .trim()
                .eq_ignore_ascii_case(crate::model::START_FRESH_PR_OPTION)
        {
            return Ok(None);
        }
        let pr_num = crate::model::match_offered_adopt_pr(&ask.options, &resolved).ok_or_else(|| {
            anyhow!(
                "answer `{resolved}` does not match any offered PR option on ask `{}`",
                ask.id
            )
        })?;
        let issue = ask
            .issue
            .ok_or_else(|| anyhow!("pr-adopt ask `{}` has no linked issue", ask.id))?;
        let cfg = self.read_cfg()?.repo(&ask.repo)?.clone();
        let host = self.host(&ask.repo)?;
        let pr = host
            .get_pr(pr_num)
            .map_err(|e| anyhow!("{} PR #{pr_num}: failed to load PR from host ({e:#})", ask.repo))?;
        validate_pr_for_adoption(&ask.repo, &cfg, issue, &pr)?;
        Ok(Some(pr))
    }

    pub fn recent_events(&self, repo: Option<&str>, limit: usize) -> Result<Vec<EventRecord>> {
        self.with_read_store(|s| s.recent_events(repo, limit))
    }

    /// See [`Store::list_events`].
    pub fn list_events(
        &self,
        repo: Option<&str>,
        before_seq: Option<i64>,
        kinds: &[String],
        limit: usize,
    ) -> Result<Vec<EventRecord>> {
        self.with_read_store(|s| s.list_events(repo, before_seq, kinds, limit))
    }

    pub fn list_all_issues(&self, repo: Option<&str>, open_only: bool) -> Result<Vec<FleetIssue>> {
        let cfg_all = self.read_cfg()?;
        let targets: Vec<(String, bool)> = match repo {
            Some(r) => {
                let cfg = cfg_all.repo(r)?;
                vec![(r.to_string(), cfg.paused)]
            }
            None => cfg_all.repo.iter().map(|(k, v)| (k.clone(), v.paused)).collect(),
        };
        let queue_entries = self.with_read_store(|s| s.queue_list(repo, false))?;
        let mut qmap: std::collections::HashMap<(String, u64), QueueEntry> = std::collections::HashMap::new();
        for q in queue_entries {
            qmap.insert((q.repo.clone(), q.issue), q);
        }
        let hosts: Vec<(String, bool, Arc<dyn RepoHost>)> = targets
            .into_iter()
            .filter_map(|(name, paused)| self.host(&name).ok().map(|h| (name, paused, h)))
            .collect();

        let results: Vec<(String, bool, Vec<HostIssue>)> = std::thread::scope(|s| {
            let handles: Vec<_> = hosts
                .into_iter()
                .map(|(name, paused, h)| {
                    s.spawn(move || {
                        let list = h.list_issues(open_only).unwrap_or_default();
                        (name, paused, list)
                    })
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });

        let mut out = Vec::new();
        for (name, paused, list) in results {
            for hi in list {
                let q = qmap.get(&(name.clone(), hi.number));
                out.push(FleetIssue {
                    repo: name.clone(),
                    paused,
                    number: hi.number,
                    title: hi.title,
                    body: hi.body,
                    state: hi.state,
                    labels: hi.labels,
                    url: hi.url,
                    queued: q.is_some(),
                    stage: q.map(|x| x.stage),
                    round: q.map_or(0, |x| x.round),
                    pr_number: q.and_then(|x| x.pr_number),
                    lane: q.and_then(|x| x.lane.clone()),
                    blocked_by: q.map_or_else(Vec::new, |x| x.blocked_by.clone()),
                    waiting: q.and_then(|x| x.waiting.clone()),
                });
            }
        }
        out.sort_by(|a, b| {
            b.queued
                .cmp(&a.queued)
                .then_with(|| a.paused.cmp(&b.paused))
                .then_with(|| b.number.cmp(&a.number))
                .then_with(|| a.repo.cmp(&b.repo))
        });
        Ok(out)
    }

    pub fn stats(&self) -> Result<DashboardStats> {
        let active_lanes = self.lanes.list_lanes(None).unwrap_or_default();
        let busy = active_lanes.iter().filter(|l| l.is_live()).count();
        self.with_read_store(|store| {
            let now = Store::now_ts();
            let (merged_7d, merged_daily, done_today, avg_rounds_ev) = store.merged_stats(now)?;
            let asks = store.list_asks(None, true)?;
            let approval = asks.iter().filter(|a| a.kind == "approval").count();
            let owner = asks.iter().filter(|a| a.kind == "owner" || a.kind == "fleet").count();
            let entries = store.queue_list(None, false)?;
            let rate_limited = count_rate_limited(&entries, &active_lanes);
            let in_progress = entries.iter().filter(|e| e.stage.is_in_flight()).count();
            let queued = entries.iter().filter(|e| e.stage == IssueStage::Queued).count();
            let in_flight = entries
                .iter()
                .filter(|e| e.stage.is_in_flight() || e.pr_number.is_some())
                .count();
            let cfg_all = self.read_cfg()?;
            let in_flight_cap = active_in_flight_cap(&cfg_all);
            let rounds_per_issue = if avg_rounds_ev > 1.0 {
                avg_rounds_ev
            } else {
                let active_rounds: Vec<f64> = entries
                    .iter()
                    .filter(|e| e.round > 0)
                    .map(|e| f64::from(e.round))
                    .collect();
                if active_rounds.is_empty() {
                    avg_rounds_ev
                } else {
                    let sum: f64 = active_rounds.iter().sum();
                    ((sum / f64::from(u32::try_from(active_rounds.len()).unwrap_or(1))) * 10.0).round() / 10.0
                }
            };
            Ok(DashboardStats {
                merged_7d,
                merged_daily,
                done_today,
                busy,
                approval,
                owner,
                rate_limited,
                rounds_per_issue,
                in_flight,
                in_flight_cap,
                needs_you: asks.len(),
                in_progress,
                queued,
            })
        })
    }

    pub fn list_issues(&self, repo: &str, open_only: bool) -> Result<Vec<HostIssue>> {
        self.host(repo)?.list_issues(open_only)
    }

    pub fn create_issue(
        &self,
        repo: &str,
        title: &str,
        body: &str,
        labels: &[String],
        enqueue: bool,
        actor: &str,
    ) -> Result<HostIssue> {
        let issue = self.host(repo)?.create_issue(title, body, labels)?;
        if enqueue {
            let _ = self.with_store(|s| {
                s.queue_add_labeled(repo, issue.number, Some(&issue.title), Some(&issue.url), labels, actor)
            })?;
        }
        Ok(issue)
    }

    pub fn list_prs(&self, repo: &str, open_only: bool) -> Result<Vec<HostPr>> {
        self.host(repo)?.list_prs(open_only)
    }

    /// Edit PR `pr_number`: `body` replaces its body (kept when `None`), `title` its title. Returns the PR as the
    /// host has it afterwards (`None` when it could not be read back) and the warnings for what failed after the
    /// edit: the edit itself is done by then, so a failed read-back or a lost `pr-edit` event is not an error.
    pub fn edit_pr(
        &self,
        repo: &str,
        pr_number: u64,
        title: Option<&str>,
        body: Option<&str>,
        actor: &str,
    ) -> Result<(Option<HostPr>, Vec<String>)> {
        if title.is_none() && body.is_none() {
            return Err(anyhow!("nothing to edit: give a title or a body"));
        }
        let host = self.host(repo)?;
        host.edit_pr(pr_number, title, body)?;
        self.invalidate_open_prs_cache(repo);
        let mut warnings = Vec::new();
        let pr = match host.get_pr(pr_number) {
            Ok(pr) => Some(pr),
            Err(e) => {
                warnings.push(format!("PR #{pr_number} was edited, but reading it back failed: {e:#}"));
                None
            }
        };
        let stored = self.with_store(|s| {
            s.append_event(
                repo,
                pr.as_ref().and_then(|p| p.issue),
                "pr-edit",
                actor,
                &serde_json::json!({"pr": pr_number, "title": title.is_some()}),
            )
        });
        if let Err(e) = stored {
            warnings.push(format!(
                "PR #{pr_number} was edited, but its pr-edit event was not recorded: {e:#}"
            ));
        }
        Ok((pr, warnings))
    }

    /// Mark a draft PR ready for review on the host, verify it is no longer a draft, update any matching tracked
    /// queue entry, and kick drive.
    pub fn mark_pr_ready(&self, repo: &str, pr_number: u64, actor: &str) -> Result<()> {
        let _ = self.read_cfg()?.repo(repo)?;
        let host = self.host(repo)?;
        host.mark_pr_ready(pr_number)?;
        let pr = host.get_pr(pr_number).map_err(|e| {
            anyhow!("{repo} PR #{pr_number}: marked ready on host, but failed to verify PR state ({e:#})")
        })?;
        if pr.draft {
            return Err(anyhow!(
                "{repo} PR #{pr_number} is still a draft on the host after marking ready"
            ));
        }
        self.invalidate_open_prs_cache(repo);
        let _ = self.with_store(|s| s.queue_mark_pr_ready(repo, pr_number, actor))?;
        self.kick(Some(repo), "pr marked ready");
        Ok(())
    }

    pub fn pr_diff(&self, repo: &str, pr_number: u64) -> Result<String> {
        self.host(repo)?.pr_diff(pr_number)
    }

    /// Inspect or restore one known interrupted fix under the same lock as drive.
    pub fn resume_conflict(
        &self,
        repo: &str,
        issue: u64,
        apply: bool,
        actor: &str,
    ) -> Result<crate::model::UpdateConflict> {
        let config = self.read_cfg()?;
        let cfg = config.repo(repo)?;
        let _guard = self
            .drive_lock
            .as_deref()
            .map(|p| acquire_drive_lock(p, Duration::from_millis(config.drive_lock_wait_ms)))
            .transpose()?;
        let entry = self
            .with_store(|s| s.queue_get(repo, issue))?
            .ok_or_else(|| anyhow!("issue not queued"))?;
        let number = entry.pr_number.ok_or_else(|| anyhow!("no tracked PR"))?;
        let pr = self.host(repo)?.get_pr(number)?;
        anyhow::ensure!(
            !cfg.paused
                && pr.number == number
                && pr.same_repo
                && !pr.draft
                && pr.state.eq_ignore_ascii_case("open")
                && pr.base_branch == cfg.integration
                && pr.issue.is_none_or(|n| n == issue)
                && entry.workflow.pr_head_branch.as_ref() == Some(&pr.head_branch)
                && entry.head_sha.as_ref() == Some(&pr.head_sha),
            "inactive or changed PR"
        );
        let cwd = self
            .worktrees
            .issue_worktree(repo, cfg, issue)
            .ok_or_else(|| anyhow!("checkout not found"))?;
        let conflict = crate::drive::repair::resume(
            self.store_access(),
            self.lanes.as_ref(),
            cfg,
            &cwd,
            &entry,
            apply,
            actor,
        )?;
        if apply {
            self.kick(Some(repo), "interrupted conflict repair");
        }
        Ok(conflict)
    }

    /// Pausing and housekeeping must not race a drive reading the same verdict. A busy drive defers this
    /// best-effort cleanup to the next tick. Only pass paused targets from the same config snapshot.
    fn harvest_paused(&self, only: Option<&str>, actor: &str) {
        let Ok(_guard) = self.maintenance_guard() else {
            return;
        };
        let Ok(cfg) = self.read_cfg() else { return };
        let Ok(listed) = self.lanes.list_lanes(only) else {
            return;
        };
        for (name, rcfg) in &cfg.repo {
            if !rcfg.paused || only.is_some_and(|r| r != name) || !listed.iter().any(|l| paused_candidate(l, name)) {
                continue;
            }
            if let Err(e) = self.drive_one(&cfg, name, rcfg, &mut DriveTurn::default(), None, &mut || None, actor) {
                drop(self.append_event(
                    name,
                    None,
                    "paused-harvest-failed",
                    actor,
                    &serde_json::json!({"error": e.to_string()}),
                ));
            }
        }
    }

    fn drive_one(
        &self,
        cfg_all: &Config,
        name: &str,
        cfg: &RepoConfig,
        turn: &mut DriveTurn,
        heavy: Option<&mut HeavySlots>,
        disk_wait: &mut dyn FnMut() -> Option<String>,
        actor: &str,
    ) -> Result<Option<DriveReport>> {
        let host = self.host(name)?;
        let mut opened = Vec::new();
        let mut open_prs_snapshot = None;
        // `drive_repo_with_context` acquires `self.store` only around SQLite operations, never across checks, git,
        // shed, or host HTTP calls, so concurrent API/MCP writes return immediately.
        let rep = drive_repo_with_context(
            name,
            cfg,
            StoreAccess::Locked(&self.store),
            host.as_ref(),
            self.lanes.as_ref(),
            self.worktrees.as_ref(),
            actor,
            &cfg_all.host_tools,
            cfg_all.policy_file.as_deref(),
            LaneAccounts {
                default: cfg_all.default_account.as_deref(),
                rotation: &cfg_all.accounts,
            },
            turn,
            heavy,
            disk_wait,
            &mut opened,
            Some(&mut open_prs_snapshot),
        );
        if rep.is_ok() {
            if let Some(prs) = open_prs_snapshot {
                self.store_open_prs_cache(name, prs);
            }
        }
        // Push what the drive opened even if it then failed: the next drive would count those asks as seen.
        for ask in &opened {
            self.push_notify(name, PushMessage::for_ask(ask));
        }
        rep
    }

    pub fn drive_now(&self, repo: Option<&str>, actor: &str) -> Result<Vec<DriveReport>> {
        self.drive_selected(repo, None, actor, None)
    }

    /// Drive a debounced batch under one fleet lock and slot budget. Repos removed
    /// since the kick was queued are skipped. Explicit single-repo drives stay strict.
    pub fn drive_kicked(&self, names: &BTreeSet<String>, actor: &str) -> Result<Vec<DriveReport>> {
        self.drive_selected(None, Some(names), actor, None)
    }

    /// The resident scheduler can hand local checks to its worker and keep handling kicks.
    pub fn drive_daemon(self: &Arc<Self>, names: Option<&BTreeSet<String>>, actor: &str) -> Result<Vec<DriveReport>> {
        self.drive_selected(None, names, actor, Some(self))
    }

    fn drive_selected(
        &self,
        repo: Option<&str>,
        kicked: Option<&BTreeSet<String>>,
        actor: &str,
        daemon: Option<&Arc<Self>>,
    ) -> Result<Vec<DriveReport>> {
        // Held until return: a concurrent `drover drive` and daemon tick take turns instead of racing.
        let drive_guard = self.drive_guard()?;
        let (cfg_all, schedule) = self.scheduling_snapshot()?;
        if let Some(name) = repo {
            cfg_all.repo(name)?;
        }
        let listed_lanes = self.drive_lanes(actor);
        let live_lanes = listed_lanes.as_deref().unwrap_or_default();
        let mut budget = DriveBudget::from_lanes(&cfg_all, live_lanes);
        let mut active = self.ci.current()?;
        if let Some(claim) = &active {
            claim.account(&mut budget.heavy);
        }
        let order = match repo {
            Some(name) => vec![name],
            None => schedule.drive_order(&cfg_all, kicked, &budget),
        };
        let mut turns: VecDeque<_> = order.into_iter().map(|name| (name, DriveTurn::default())).collect();
        let mut reports = Vec::with_capacity(turns.len());
        let mut checks = VecDeque::new();
        let mut disk_wait = self.drive_disk_gate(&cfg_all, actor, drive_guard.is_some());
        while !turns.is_empty() || !checks.is_empty() {
            if turns.is_empty() {
                turns = std::mem::take(&mut checks);
                schedule.order_checks(&mut turns);
            }
            let Some((name, mut turn)) = turns.pop_front() else {
                break;
            };
            let cfg = cfg_all.repo(name)?;
            if cfg.paused && !live_lanes.iter().any(|l| paused_candidate(l, name)) {
                continue;
            }
            turn.background = daemon.is_some();
            turn.checking.clone_from(&active);
            turn.retry_cursor = self.ci.retry_cursor(name);
            let mut rep = self.drive_turn(&cfg_all, name, actor, &mut turn, &mut budget, &schedule, &mut disk_wait);
            if let (Some(svc), Some(check)) = (daemon, turn.request.take()) {
                match svc.launch_check(check, cfg, actor, &mut budget.heavy) {
                    Ok(claim) => active = Some(claim),
                    Err(err) => rep = Err(err),
                }
            }
            match rep {
                Ok(None) if turn.ready_for_checks() => checks.push_back((name, turn)),
                Ok(None) => turns.push_back((name, turn)),
                Ok(Some(rep)) if !cfg.paused => {
                    reports.push(self.finish_drive(&cfg_all, name, actor, listed_lanes.as_deref(), rep));
                }
                Ok(_) => {}
                Err(err) => self.record_drive_error(name, actor, &err),
            }
        }
        // Also check on a harvest-only tick, after synchronous checks and completed build lanes.
        drop(disk_wait());
        Ok(reports)
    }

    fn record_drive_error(&self, name: &str, actor: &str, error: &anyhow::Error) {
        let detail = serde_json::json!({ "error": format!("{error:#}") });
        drop(self.append_event(name, None, "drive-error", actor, &detail));
    }

    /// Recheck free space at each admission. A failed sweep holds the rest of this tick only.
    fn drive_disk_gate<'a>(
        &'a self,
        cfg: &'a Config,
        actor: &'a str,
        locked: bool,
    ) -> impl FnMut() -> Option<String> + 'a {
        let mut blocked = None;
        move || {
            if locked && blocked.is_none() {
                blocked = self.maintain_disk(cfg, actor).wait;
            }
            blocked.clone()
        }
    }

    /// Account for each real grant before considering another repo, even if a
    /// later entry in this turn failed. No scheduling lock spans external I/O.
    fn drive_turn(
        &self,
        cfg_all: &Config,
        name: &str,
        actor: &str,
        turn: &mut DriveTurn,
        budget: &mut DriveBudget,
        schedule: &Schedule,
        disk_wait: &mut dyn FnMut() -> Option<String>,
    ) -> Result<Option<DriveReport>> {
        let cfg = cfg_all.repo(name)?;
        let DriveBudget {
            heavy: heavy_slots,
            held_serial,
        } = budget;
        turn.serial_busy = cfg.serial.iter().any(|lk| held_serial.contains(lk));
        let (builds, checks) = heavy_slots.grants();
        turn.spawned = false;
        let rep = self.drive_one(
            cfg_all,
            name,
            cfg,
            turn,
            cfg.heavy.then_some(heavy_slots),
            disk_wait,
            actor,
        );
        let claimed_serial = turn.spawned && !cfg.serial.is_empty();
        if claimed_serial {
            held_serial.extend(cfg.serial.iter().cloned());
        }
        let (new_builds, new_checks) = heavy_slots.grants();
        schedule.record(
            name,
            claimed_serial || new_builds > builds,
            new_checks > checks || turn.request.is_some(),
            turn.waiting,
        );
        rep
    }

    fn drive_lanes(&self, actor: &str) -> Option<Vec<LaneInfo>> {
        let lane_guard = self.lock_job_lanes();
        let mut listed = self.lanes.list_lanes(None).ok();
        if let Some(all) = &mut listed {
            // Job lanes belong to no queue entry, so no repo drive below would ever close them.
            match self.harvest_listed_job_lanes_locked(&lane_guard, all, actor) {
                Ok(closed) if !closed.is_empty() => {
                    let closed_set: HashSet<String> = closed.into_iter().collect();
                    all.retain(|l| !closed_set.contains(&l.name));
                }
                Ok(_) => {}
                Err(err) => {
                    drop(self.append_event(
                        "drover",
                        None,
                        "job-harvest-failed",
                        actor,
                        &serde_json::json!({ "error": format!("{err:#}") }),
                    ));
                }
            }
        }
        listed
    }

    fn finish_drive(
        &self,
        cfg_all: &Config,
        name: &str,
        actor: &str,
        listed_lanes: Option<&[LaneInfo]>,
        mut rep: DriveReport,
    ) -> DriveReport {
        // `ui_sync_repo`: git runs outside the store lock, its outcome is logged under it.
        if let Some((dir, synced)) = crate::ui_sync::check(cfg_all, name) {
            match self.with_store(|s| crate::ui_sync::record(s, name, actor, &dir, &synced)) {
                Ok(line) => rep.actions.extend(line),
                Err(e) => rep.actions.push(format!("{name}: ui_dir sync not logged: {e:#}")),
            }
        }
        for act in &rep.actions {
            if act.contains("merged PR #") {
                webhook::dispatch(
                    &cfg_all.webhook,
                    "pr.merged",
                    name,
                    &serde_json::json!({ "summary": act }),
                );
            } else if act.contains("escalated ask") {
                webhook::dispatch(
                    &cfg_all.webhook,
                    "ask.opened",
                    name,
                    &serde_json::json!({ "summary": act }),
                );
            }
        }
        self.push_escalation_alerts(name, &rep, listed_lanes);
        rep
    }

    /// Pushes `repo` entering rate-limit or recovery mode, once per entry. `lanes` is `None` when shed couldn't be
    /// listed: the rate-limit state is then kept as it was, so a hiccup doesn't re-alert an ongoing limit.
    pub(crate) fn push_escalation_alerts(&self, repo: &str, rep: &DriveReport, lanes: Option<&[LaneInfo]>) {
        let limited = lanes.map(|ls| {
            ls.iter()
                .filter(|l| l.repo.as_deref() == Some(repo) && l.state == "rate-limited")
                .count()
        });
        let Ok((before, now)) =
            self.with_store(|s| s.push_escalation_swap(repo, limited.map(|n| n > 0), rep.recovery_active))
        else {
            return;
        };
        if now.0 && !before.0 {
            let detail = format!(
                "{} lane(s) rate-limited; new work waits until they recover",
                limited.unwrap_or_default()
            );
            self.push_notify(repo, PushMessage::for_escalation(repo, Escalation::RateLimit, &detail));
        }
        if now.1 && !before.1 {
            let detail = format!(
                "repeated failures: in-flight cap cut to {} until a failing issue recovers",
                rep.effective_cap
            );
            self.push_notify(repo, PushMessage::for_escalation(repo, Escalation::Recovery, &detail));
        }
    }

    /// The VAPID public key (base64url, 65-byte point) for `PushManager.subscribe`, made on first use.
    pub fn push_vapid_public_key(&self) -> Result<String> {
        let key = self.push_vapid_key()?;
        Ok(push::b64url_encode(&push::public_bytes(&key)))
    }

    fn push_vapid_key(&self) -> Result<p256::SecretKey> {
        if let Some(raw) = self.cached_vapid_key.read().ok().and_then(|g| g.clone()) {
            return push::key_from_b64(&raw);
        }
        let raw = if let Some(k) = self.with_read_store(Store::push_vapid_key)? {
            k
        } else {
            let fresh = push::key_to_b64(&push::generate_key()?);
            self.with_store(|s| s.push_vapid_key_or_insert(&fresh))?
        };
        let key = push::key_from_b64(&raw)?;
        if let Ok(mut g) = self.cached_vapid_key.write() {
            *g = Some(raw);
        }
        Ok(key)
    }

    /// Whether alerts are sent (a `[push] subject` is configured).
    pub fn push_enabled(&self) -> Result<bool> {
        Ok(self.read_cfg()?.push.active_subject().is_some())
    }

    pub fn push_subscribe(&self, sub: &PushSubscription, actor: &str) -> Result<PushSubscription> {
        push::validate(sub)?;
        let label = sub.label.clone().unwrap_or_default();
        self.with_store(|s| {
            let saved = s.push_subscribe(sub)?;
            s.append_event(
                "drover",
                None,
                "push-subscribed",
                actor,
                &serde_json::json!({ "label": label }),
            )?;
            Ok(saved)
        })
    }

    pub fn push_unsubscribe(&self, endpoint: &str, actor: &str) -> Result<bool> {
        self.with_store(|s| {
            let removed = s.push_unsubscribe(endpoint)?;
            if removed {
                s.append_event("drover", None, "push-unsubscribed", actor, &serde_json::json!({}))?;
            }
            Ok(removed)
        })
    }

    pub fn push_subscriptions(&self) -> Result<Vec<PushSubscription>> {
        self.with_read_store(Store::push_subscriptions)
    }

    /// Sends `msg` to every subscription in the background; a no-op when alerts are off or nobody subscribed.
    pub(crate) fn push_notify(&self, repo: &str, msg: PushMessage) {
        let Ok(cfg) = self.read_cfg() else { return };
        let Some(subject) = cfg.push.active_subject().map(str::to_string) else {
            return;
        };
        let ttl = cfg.push.ttl();
        let Some(subs) = self.push_subscriptions().ok().filter(|s| !s.is_empty()) else {
            return;
        };
        let Ok(key) = self.push_vapid_key() else { return };
        let store = Arc::clone(&self.store);
        let transport = Arc::clone(&self.push_transport);
        let repo = repo.to_string();
        let send = move || {
            let report = push::deliver(&subs, &key, &subject, ttl, &msg, Store::now_ts(), transport.as_ref());
            if let Ok(guard) = store.lock() {
                drop(record_delivery(&guard, &repo, &msg, &report));
            }
        };
        if self.push_inline {
            send();
        } else {
            drop(std::thread::spawn(send));
        }
    }

    pub fn create_agent_key(&self, name: &str) -> Result<String> {
        self.with_store(|s| s.create_agent_key(name))
    }

    pub fn verify_agent_key(&self, token: &str) -> Result<Option<String>> {
        self.with_read_store(|s| s.verify_agent_key(token))
    }

    pub fn list_agent_keys(&self) -> Result<Vec<AgentKeyInfo>> {
        self.with_read_store(Store::list_agent_keys)
    }

    pub fn revoke_agent_key(&self, name: &str) -> Result<bool> {
        self.with_store(|s| s.revoke_agent_key(name))
    }

    pub fn config_snapshot(&self) -> Result<Config> {
        Ok((*self.read_cfg()?).clone())
    }

    pub fn with_store_ro<R>(&self, f: impl FnOnce(&Store) -> R) -> Result<R> {
        self.with_store(|s| Ok(f(s)))
    }

    pub fn append_event(
        &self,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        actor: &str,
        data: &serde_json::Value,
    ) -> Result<()> {
        self.with_store_projected(|s| {
            let ev = s.append_event(repo, issue, kind, actor, data)?;
            Ok(((), Some(ProjectionDelta::AppendEvent(ev))))
        })
    }

    pub(crate) fn spawn_job_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo> {
        self.lanes.spawn_lane(spec)
    }

    pub fn sync_mirrors(&self, repo: Option<&str>, actor: &str) -> Result<Vec<crate::ops::MirrorSyncResult>> {
        crate::ops::sync_mirrors(self, repo, actor)
    }

    /// One GitHub mirror watch pass: file `nightly` bugs for red Actions runs and publish releases.
    pub fn watch_mirrors(
        &self,
        repo: Option<&str>,
        actor: &str,
    ) -> Result<Vec<crate::mirror_watch::MirrorWatchReport>> {
        let cfg = self.read_cfg()?;
        let _lock = crate::mirror_watch::pass_lock(&crate::mirror_watch::lock_path(&cfg))?;
        let gh = crate::mirror_watch::GhCli {
            timeout: cfg.mirror_watch_timeout(),
            upload_timeout: cfg.mirror_upload_timeout(),
        };
        crate::mirror_watch::watch_mirrors(self, &gh, repo, actor)
    }

    /// Close finished or stalled scheduled job lanes, then remove orphaned worktrees (never a live lane's or an
    /// active in-process job's). When shed cannot list lanes, subagent worktree pruning and budget eviction of
    /// active/job worktrees are skipped so live lanes are never disrupted.
    pub fn housekeep(&self, actor: &str) -> Result<crate::ops::HousekeepReport> {
        self.housekeep_with_budget_and_hook(actor, None, &mut |_| {}, &mut |_| {})
    }

    fn protected_paths(&self, cfg: &Config) -> Option<Vec<PathBuf>> {
        let lanes = self.lanes.list_lanes(None).ok()?;
        let mut paths = crate::disk::lane_paths(&cfg.work_dir, lanes.iter());
        paths.extend(self.checking_paths()?);
        let jobs = self.job_state.lock().unwrap_or_else(PoisonError::into_inner);
        paths.extend(jobs.protected_worktree_paths(&cfg.work_dir));
        Some(paths)
    }

    fn maintain_disk(&self, cfg: &Config, actor: &str) -> crate::disk::Pressure {
        crate::disk::maintain(cfg, self.store_access(), actor, || self.protected_paths(cfg))
    }

    fn housekeeping_inventory(&self, actor: &str) -> Result<(u64, Option<Vec<PathBuf>>, Vec<String>)> {
        let lane_guard = self.lock_job_lanes();
        let gen_at_list = self.job_lane_gen.load(Ordering::Acquire);
        let Some(listed) = self.lanes.list_lanes(None).ok() else {
            return Ok((gen_at_list, None, Vec::new()));
        };
        let harvested = self.harvest_listed_job_lanes_locked(&lane_guard, &listed, actor)?;
        let harvested_set: HashSet<&str> = harvested.iter().map(String::as_str).collect();
        let Some(checking) = self.checking_paths() else {
            return Ok((gen_at_list, None, harvested));
        };
        let mut cwds = crate::disk::lane_paths(
            &self.read_cfg()?.work_dir,
            listed.iter().filter(|l| !harvested_set.contains(l.name.as_str())),
        );
        cwds.extend(checking);
        Ok((gen_at_list, Some(cwds), harvested))
    }

    /// The background check's checkout. Its ratchet base counts as the same work.
    fn checking_paths(&self) -> Option<Vec<PathBuf>> {
        let claim = self.ci.current().ok()?;
        let work_dir = &self.read_cfg().ok()?.work_dir;
        Some(
            claim
                .map(|c| work_dir.join(&c.repo).join(format!("issue-{}", c.issue)))
                .into_iter()
                .collect(),
        )
    }

    fn housekeep_with_budget_and_hook(
        &self,
        actor: &str,
        budget_bytes_override: Option<u64>,
        on_before_evict_claim: &mut dyn FnMut(&Path),
        on_during_evict: &mut dyn FnMut(&Path),
    ) -> Result<crate::ops::HousekeepReport> {
        let cfg_all = self.read_cfg()?;
        let (mut known_gen, mut live_shed_cwds, harvested) = self.housekeeping_inventory(actor)?;
        let pressure = if let Ok(_guard) = self.maintenance_guard() {
            self.maintain_disk(&cfg_all, actor)
        } else {
            live_shed_cwds = None;
            crate::disk::Pressure::default()
        };
        // This snapshot is only a scan optimization. Recheck ownership at each mutation.
        let initial_live_cwds: Option<Vec<PathBuf>> = live_shed_cwds.as_ref().map(|shed_cwds| {
            let mut cwds = shed_cwds.clone();
            let state = self.job_state.lock().unwrap_or_else(PoisonError::into_inner);
            cwds.extend(state.protected_worktree_paths(&cfg_all.work_dir));
            cwds
        });
        let mut evict = |base_clone: &Path, wt_path: &Path, kind: crate::ops::Eviction| -> bool {
            on_before_evict_claim(wt_path);
            let Some((repo_name, dir_name)) = job_worktree_repo_and_dir(&cfg_all.work_dir, wt_path) else {
                return self.evict_checkout(base_clone, wt_path, kind).unwrap_or(false);
            };
            let Some(shed_cwds) = live_shed_cwds.as_mut() else {
                return false;
            };
            let Some(_evict_guard) =
                self.try_claim_job_worktree_eviction(&repo_name, &dir_name, wt_path, shed_cwds, &mut known_gen)
            else {
                return false;
            };
            on_during_evict(wt_path);
            // A job may have started, committed and finished since the budget pass checked it.
            crate::clean::worktree_hold(wt_path, None).is_none() && crate::ops::evict_idle_worktree(base_clone, wt_path)
        };
        let mut rep = crate::ops::housekeep_with_access(
            &cfg_all,
            StoreAccess::Locked(&self.store),
            initial_live_cwds.as_deref(),
            budget_bytes_override,
            &mut evict,
            actor,
        )?;
        rep.removed_caches = pressure.removed;
        rep.disk_wait = crate::disk::settle(&cfg_all, pressure.wait, || crate::ops::disk_usage(&cfg_all.work_dir));
        rep.harvested_job_lanes = harvested;
        if cfg_all.repo.values().any(|r| r.paused) {
            self.harvest_paused(None, actor);
        }
        Ok(rep)
    }

    /// A busy drive or an unreadable reservation defers this candidate. Never hold the
    /// dispatcher across the inventory walk, budget recounts or job-specific evictions.
    fn evict_checkout(&self, base: &Path, path: &Path, kind: crate::ops::Eviction) -> Result<bool> {
        use crate::ops::Eviction;
        let Some(root) = base.parent() else { return Ok(false) };
        let Some(repo) = root.file_name().and_then(|n| n.to_str()) else {
            return Ok(false);
        };
        let _guard = self.maintenance_guard()?;
        let cfg = self.read_cfg()?;
        if cfg.work_dir.join(repo) != root || !crate::disk::real_dir(root) || !crate::disk::real_dir(path) {
            return Ok(false);
        }
        let Some(paths) = self.protected_paths(&cfg) else {
            return Ok(false);
        };
        let inventory = crate::disk::Inventory::load(&cfg, self.store_access(), paths)?;
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            return Ok(false);
        };
        if inventory.in_use(path, name) {
            return Ok(false);
        }
        let held = match kind {
            Eviction::Har(n) => {
                let owner = format!("issue-{n}");
                let wt = root.join(&owner);
                wt.try_exists()? || inventory.in_use(&wt, &owner)
            }
            Eviction::Subagent => {
                crate::ops::claude_worktree_is_live(
                    root,
                    base,
                    path,
                    &inventory.protected,
                    std::time::SystemTime::now(),
                ) || crate::clean::worktree_hold(path, None).is_some()
            }
            Eviction::Budget => inventory.hold(base, path).is_some(),
            Eviction::Orphan(n) => {
                inventory.active.contains(&(repo.to_string(), n)) || inventory.hold(base, path).is_some()
            }
        };
        if held {
            return Ok(false);
        }
        Ok(kind.remove(base, path))
    }

    fn try_claim_job_worktree_eviction(
        &self,
        repo: &str,
        dir_name: &str,
        wt_path: &Path,
        live_shed_cwds: &mut Vec<PathBuf>,
        known_gen: &mut u64,
    ) -> Option<JobWorktreeEvictionGuard<'_>> {
        loop {
            let gen_now = self.job_lane_gen.load(Ordering::Acquire);
            if gen_now != *known_gen {
                let Ok(listed) = self.lanes.list_lanes(None) else {
                    return None;
                };
                *live_shed_cwds = listed
                    .into_iter()
                    .filter(|l| !l.cwd.is_empty())
                    .map(|l| PathBuf::from(l.cwd))
                    .collect();
                *known_gen = gen_now;
            }
            if crate::ops::is_live_cwd(live_shed_cwds, wt_path) {
                return None;
            }
            let mut state = self.job_state.lock().unwrap_or_else(PoisonError::into_inner);
            if self.job_lane_gen.load(Ordering::Acquire) != *known_gen {
                drop(state);
                continue;
            }
            if state.is_worktree_protected(repo, dir_name) {
                return None;
            }
            let key = worktree_key(repo, dir_name);
            if state.evicting_worktrees.contains(&key) {
                return None;
            }
            let evict_lock = match self.job_locks_root.as_deref() {
                Some(root) => match try_claim_job_evict_lock(root, repo, dir_name) {
                    Ok(Some(file)) => Some(file),
                    Ok(None) | Err(_) => return None,
                },
                None => None,
            };
            state.evicting_worktrees.insert(key.clone());
            let guard = JobWorktreeEvictionGuard {
                svc: self,
                key,
                evict_lock,
            };
            drop(state);

            // Re-list Shed lanes after proving no cross-process job held `run.lock` and claiming `evict.lock`:
            // any agent lane spawned by another process before our claim is guaranteed visible in Shed now, while
            // any job starting after our claim will wait on `evict.lock` inside `prepare_job_worktree`.
            if self.job_locks_root.is_some() {
                let Ok(listed) = self.lanes.list_lanes(None) else {
                    return None;
                };
                *live_shed_cwds = listed
                    .into_iter()
                    .filter(|l| !l.cwd.is_empty())
                    .map(|l| PathBuf::from(l.cwd))
                    .collect();
                *known_gen = self.job_lane_gen.load(Ordering::Acquire);
                if crate::ops::is_live_cwd(live_shed_cwds, wt_path) {
                    return None;
                }
            }
            return Some(guard);
        }
    }

    /// Raw Shed lane listing without store enrichment, used under `job_lane_lock` for harvesting and cap checks.
    pub(crate) fn list_raw_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>> {
        self.lanes.list_lanes(repo)
    }

    /// Close finished or stalled scheduled job lanes (`issue == 0`) in `listed`; callers must hold `job_lane_lock`
    /// across both listing `listed` and calling this so a concurrent spawn cannot replace a finished lane mid-harvest.
    pub(crate) fn harvest_listed_job_lanes_locked(
        &self,
        _lane_guard: &JobLaneLockGuard<'_>,
        listed: &[LaneInfo],
        actor: &str,
    ) -> Result<Vec<String>> {
        let cfg = self.read_cfg()?;
        crate::ops::harvest_job_lanes(
            &cfg,
            self.lanes.as_ref(),
            StoreAccess::Locked(&self.store),
            listed,
            actor,
        )
    }

    /// Atomically list lanes and harvest finished or stalled job lanes under `job_lane_lock`.
    pub(crate) fn harvest_job_lanes_now(&self, actor: &str) -> Result<Vec<String>> {
        let lane_guard = self.lock_job_lanes();
        let Ok(listed) = self.lanes.list_lanes(None) else {
            return Ok(Vec::new());
        };
        self.harvest_listed_job_lanes_locked(&lane_guard, &listed, actor)
    }

    /// Wait for any in-flight housekeeping eviction on `(repo, job)`'s worktree to finish, then prepare it.
    pub(crate) fn prepare_job_worktree(&self, repo: &str, rcfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        let dir_name = crate::worktree::job_worktree_dir(job);
        let key = worktree_key(repo, &dir_name);
        let mut state = self.job_state.lock().unwrap_or_else(PoisonError::into_inner);
        while state.evicting_worktrees.contains(&key) {
            state = self
                .worktree_eviction_done
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(state);
        let _evict_shared = self
            .job_locks_root
            .as_deref()
            .map(|root| wait_job_evict_lock(root, repo, &dir_name))
            .transpose()?;
        self.worktrees.prepare_job(repo, rcfg, job)
    }

    fn pin_job_worktree(&self, repo: &str, job: &str) -> Result<JobWorktreePinGuard<'_>> {
        let dir_name = crate::worktree::job_worktree_dir(job);
        let pin_lock = self
            .job_locks_root
            .as_deref()
            .map(|root| acquire_job_pin_lock(root, repo, &dir_name))
            .transpose()?;
        let key = worktree_key(repo, &dir_name);
        let mut state = self.job_state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .pinned_worktrees
            .entry(key.clone())
            .and_modify(|(_, count)| *count = count.saturating_add(1))
            .or_insert((dir_name, 1));
        Ok(JobWorktreePinGuard {
            svc: self,
            key,
            pin_lock,
        })
    }

    /// Run the built-in `rethink` job for `repo` now (filing due rethink issues and blocking their children).
    pub(crate) fn run_rethink(&self, repo: &str, actor: &str) -> Result<crate::rethink::RethinkReport> {
        let cfg_all = self.read_cfg()?;
        let rcfg = cfg_all.repo(repo)?;
        let host = self.host(repo)?;
        // `run` locks the store itself, only around store work, so paging the host's issues never stalls the API.
        crate::rethink::run(
            repo,
            rcfg,
            &self.store,
            host.as_ref(),
            self.lanes.as_ref(),
            actor,
            Store::now_ts(),
        )
    }

    /// Run the built-in `hotspots` job for `repo` now, over its `hotspots` job worktree at the integration tip.
    pub(crate) fn run_hotspots(&self, repo: &str) -> Result<crate::hotspots::HotspotsReport> {
        let cfg_all = self.read_cfg()?;
        let rcfg = cfg_all.repo(repo)?;
        let cwd = self.prepare_job_worktree(repo, rcfg, crate::hotspots::JOB_NAME)?;
        let events = self.with_read_store(|s| s.events_of_kinds(repo, crate::hotspots::SIGNAL_EVENT_KINDS))?;
        let host = self.host(repo)?;
        crate::hotspots::run(repo, rcfg, host.as_ref(), &cwd, &events, Store::now_ts())
    }

    /// Read-only setup gap view from the latest stored `setup-scanned` events (no git or subprocesses).
    pub fn setup_snapshot(&self, repo: Option<&str>) -> Result<crate::setup_scan::SetupSnapshot> {
        let cfg_all = self.read_cfg()?;
        self.with_read_store(|s| crate::setup_scan::snapshot_from_store(s, &cfg_all, repo))
    }

    /// Scan `repo`'s job worktree and record one `setup-scanned` event; when `dir` is given, scan that ad-hoc
    /// checkout without recording `setup-scanned` so feature branches cannot overwrite authoritative scan state.
    pub fn setup_scan(
        &self,
        repo: &str,
        dir: Option<&std::path::Path>,
        actor: &str,
    ) -> Result<crate::setup_scan::ScanResult> {
        let cfg_all = self.read_cfg()?;
        let rcfg = cfg_all.repo(repo)?;
        let _pin = if dir.is_none() {
            Some(self.pin_job_worktree(repo, crate::setup_scan::JOB_NAME)?)
        } else {
            None
        };
        let cwd = match dir {
            Some(p) => p.to_path_buf(),
            None => self.prepare_job_worktree(repo, rcfg, crate::setup_scan::JOB_NAME)?,
        };
        let runner = crate::setup_runner::SystemToolRunner;
        let scan = crate::setup_scan::scan_with_runner(&cfg_all, repo, &cwd, &runner)?;
        if dir.is_none() {
            self.with_store(|s| crate::setup_scan::record_scan_result(s, &scan, actor))?;
        }
        Ok(scan)
    }

    /// Run the built-in daily `setup` job for `repo`: scan checkout, record `setup-scanned`, file/dedupe, close gone.
    pub(crate) fn run_setup(
        &self,
        repo: &str,
        close_gone: bool,
        actor: &str,
    ) -> Result<crate::setup_scan::SetupJobReport> {
        let cfg_all = self.read_cfg()?;
        let rcfg = cfg_all.repo(repo)?;
        let cwd = self.prepare_job_worktree(repo, rcfg, crate::setup_scan::JOB_NAME)?;
        let runner = crate::setup_runner::SystemToolRunner;
        crate::setup_scan::run_setup_job(self, repo, &cwd, close_gone, &runner, actor)
    }

    /// Run all due non-ratchet jobs (`nightly`, `rethink`, `hotspots`, `setup`, and custom non-ratchet jobs).
    pub fn run_due_non_ratchet_jobs(
        &self,
        force: bool,
        repo: Option<&str>,
        actor: &str,
    ) -> Result<Vec<crate::ops::JobRunReport>> {
        crate::ops::run_due_non_ratchet_jobs(self, force, repo, actor)
    }

    /// Run all due ratchet jobs sequentially under the service's in-process and cross-process ratchet locks.
    pub(crate) fn run_due_ratchet_jobs(
        &self,
        force: bool,
        repo: Option<&str>,
        actor: &str,
    ) -> Result<Vec<crate::ops::JobRunReport>> {
        self.run_due_ratchet_jobs_notifying(force, repo, actor, || {})
    }

    /// Run all due ratchet jobs, skipping lock acquisition when no ratchet jobs are due and invoking
    /// `on_wait` once before blocking when another thread or process currently holds the ratchet lock.
    pub fn run_due_ratchet_jobs_notifying<F>(
        &self,
        force: bool,
        repo: Option<&str>,
        actor: &str,
        mut on_wait: F,
    ) -> Result<Vec<crate::ops::JobRunReport>>
    where
        F: FnMut(),
    {
        if crate::ops::list_due_ratchet_jobs(self, force, repo)?.is_empty() {
            return Ok(Vec::new());
        }
        let mut notified = false;
        let _guard = match self.ratchet_run_lock.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                notified = true;
                on_wait();
                self.ratchet_run_lock.lock().unwrap_or_else(PoisonError::into_inner)
            }
        };
        let _file_guard = self
            .ratchet_lock
            .as_deref()
            .map(|path| {
                acquire_ratchet_lock_notifying(path, || {
                    if !notified {
                        notified = true;
                        on_wait();
                    }
                })
            })
            .transpose()?;
        crate::ops::run_due_ratchet_jobs(self, force, repo, actor)
    }

    /// Run due ratchet jobs only when no other ratchet pass (in this process or another sharing `state_db`) is
    /// currently running (used by the daemon's periodic tick).
    pub fn run_due_ratchet_jobs_if_idle(
        &self,
        force: bool,
        repo: Option<&str>,
        actor: &str,
    ) -> Result<Vec<crate::ops::JobRunReport>> {
        let _guard = match self.ratchet_run_lock.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Ok(Vec::new()),
        };
        let _file_guard = match self.ratchet_lock.as_deref() {
            Some(path) => match try_acquire_ratchet_lock(path)? {
                Some(file) => Some(file),
                None => return Ok(Vec::new()),
            },
            None => None,
        };
        crate::ops::run_due_ratchet_jobs(self, force, repo, actor)
    }

    /// Run due non-ratchet jobs immediately and schedule any due ratchet jobs onto a serialized background worker
    /// so HTTP/MCP `run_jobs` calls never hang on long build/test benchmarks.
    pub fn run_due_jobs_nonblocking(
        self: &Arc<Self>,
        force: bool,
        repo: Option<&str>,
        actor: &str,
    ) -> Result<Vec<crate::ops::JobRunReport>> {
        self.run_due_jobs_nonblocking_with(
            force,
            repo,
            actor,
            crate::ops::list_due_ratchet_jobs,
            spawn_ratchet_worker_thread,
        )
    }

    pub(crate) fn run_due_jobs_nonblocking_with<L, S>(
        self: &Arc<Self>,
        force: bool,
        repo: Option<&str>,
        actor: &str,
        list_due: L,
        spawn: S,
    ) -> Result<Vec<crate::ops::JobRunReport>>
    where
        L: FnOnce(&Self, bool, Option<&str>) -> Result<Vec<(String, String)>>,
        S: FnOnce(Arc<Self>, u64) -> std::io::Result<()>,
    {
        let mut reports = self.run_due_non_ratchet_jobs(force, repo, actor)?;
        let due_ratchet = match list_due(self, force, repo) {
            Ok(due) => due,
            Err(e) if reports.is_empty() => return Err(e),
            Err(e) => {
                reports.push(crate::ops::JobRunReport {
                    repo: repo.unwrap_or("*").into(),
                    job: "ratchet".into(),
                    status: "error".into(),
                    detail: format!("failed to list due ratchet jobs: {e:#}"),
                });
                return Ok(reports);
            }
        };
        if due_ratchet.is_empty() {
            return Ok(reports);
        }
        let req = RatchetRequest {
            force,
            repo: repo.map(str::to_string),
            actor: actor.to_string(),
        };
        let (status, detail) = match self.enqueue_ratchet_with(req, spawn) {
            Ok(()) => (
                "queued".to_string(),
                "scheduled in background ratchet runner".to_string(),
            ),
            Err(e) => (
                "error".to_string(),
                format!("failed to start background ratchet runner: {e}"),
            ),
        };
        for (repo_name, job_name) in due_ratchet {
            reports.push(crate::ops::JobRunReport {
                repo: repo_name,
                job: job_name,
                status: status.clone(),
                detail: detail.clone(),
            });
        }
        Ok(reports)
    }

    fn enqueue_ratchet_with<S>(self: &Arc<Self>, req: RatchetRequest, spawn: S) -> std::io::Result<()>
    where
        S: FnOnce(Arc<Self>, u64) -> std::io::Result<()>,
    {
        let mut w = self.ratchet_worker.lock().unwrap_or_else(PoisonError::into_inner);
        if w.active_worker.is_none() {
            let id = w.next_worker_id;
            spawn(Arc::clone(self), id)?;
            w.next_worker_id = id.wrapping_add(1);
            w.active_worker = Some(id);
        }
        w.enqueue(req);
        Ok(())
    }

    /// Wait up to `timeout` for any in-flight background ratchet worker to finish draining its queue (used before
    /// `drover mcp` exits). Returns `true` if the worker finished before `timeout`, or `false` if it is still
    /// active (e.g. waiting behind a long benchmark or another process holding `ratchet.lock`).
    pub fn wait_for_ratchet_worker(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut w = self.ratchet_worker.lock().unwrap_or_else(PoisonError::into_inner);
        while w.active_worker.is_some() {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let (guard, wait_res) = self
                .ratchet_worker_done
                .wait_timeout(w, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            w = guard;
            if wait_res.timed_out() && w.active_worker.is_some() {
                return false;
            }
        }
        true
    }

    /// Fast read-only status of every scheduled and ratchet job across one or all repos (`GET /api/v1/jobs`).
    ///
    /// Uses `with_read_store` so it never blocks behind a slow `drive()` holding `store`. Surfaces Shed lane-listing
    /// failures rather than falling back to an empty list that would misreport live or unconfirmed agent jobs.
    pub fn list_jobs_status(
        &self,
        repo: Option<&str>,
    ) -> std::result::Result<Vec<crate::ops::JobStatus>, JobsListError> {
        let cfg_all = self.read_cfg().map_err(|e| JobsListError::Internal(format!("{e:#}")))?;
        if let Some(r) = repo {
            if !cfg_all.repo.contains_key(r) {
                return Err(JobsListError::UnknownRepo(r.to_string()));
            }
        }
        loop {
            let gen_before = self.job_lane_gen.load(Ordering::Acquire);
            let lanes = self
                .lanes
                .list_lanes(None)
                .map_err(|e| JobsListError::Internal(format!("{e:#}")))?;
            let Some(mut running_jobs) = self.running_jobs_snapshot_if_gen(gen_before) else {
                continue;
            };
            if let Some(root) = self.job_locks_root.as_deref() {
                if let Ok(listed) = crate::ops::list_jobs(&cfg_all, repo) {
                    for info in listed {
                        let key = (info.repo, info.job);
                        if !running_jobs.contains(&key) {
                            let dir_name = crate::worktree::job_worktree_dir(&key.1);
                            if is_job_run_locked_externally(root, &key.0, &dir_name) {
                                running_jobs.insert(key);
                            }
                        }
                    }
                }
            }
            let statuses = self
                .with_read_store(|s| {
                    crate::ops::jobs_status_at(s, &cfg_all, repo, &lanes, &running_jobs, Store::now_ts())
                })
                .map_err(|e| JobsListError::Internal(format!("{e:#}")))?;
            if self.job_lane_gen.load(Ordering::Acquire) != gen_before {
                continue;
            }
            return Ok(statuses);
        }
    }

    /// Validate `(repo, job)` and reserve it for an asynchronous single-job run (`POST /api/v1/jobs/{repo}/{job}/run`).
    ///
    /// Surfaces Shed lane-listing failures and enforces `max_job_lanes` up front (returning
    /// [`JobStartError::LaneCapReached`]) so manual runs never accept `202` and silently disappear as `deferred`.
    pub fn begin_single_job(
        self: &Arc<Self>,
        repo: &str,
        job: &str,
        force: bool,
        actor: &str,
    ) -> std::result::Result<SingleJobPermit, JobStartError> {
        let cfg_all = self.read_cfg().map_err(|e| JobStartError::Internal(format!("{e:#}")))?;
        let Some(rcfg) = cfg_all.repo.get(repo) else {
            return Err(JobStartError::UnknownRepo(repo.to_string()));
        };
        let Some(resolved) = crate::ops::resolve_job(rcfg, job) else {
            return Err(JobStartError::UnknownJob {
                repo: repo.to_string(),
                job: job.to_string(),
            });
        };
        let is_agent = resolved.is_agent_job();
        let dir_name = crate::worktree::job_worktree_dir(job);
        loop {
            let gen_before = self.job_lane_gen.load(Ordering::Acquire);
            let lanes = self
                .lanes
                .list_lanes(None)
                .map_err(|e| JobStartError::Internal(format!("{e:#}")))?;
            let mut state = self.job_state.lock().unwrap_or_else(PoisonError::into_inner);
            if self.job_lane_gen.load(Ordering::Acquire) != gen_before {
                drop(state);
                continue;
            }
            check_single_job_slot(&state, &lanes, repo, job, &dir_name, is_agent, rcfg.max_job_lanes)?;
            let run_lock = match self.job_locks_root.as_deref() {
                Some(root) => match try_acquire_job_run_lock(root, repo, &dir_name) {
                    Ok(Some(file)) => Some(file),
                    Ok(None) => {
                        return Err(JobStartError::AlreadyRunning {
                            repo: repo.to_string(),
                            job: job.to_string(),
                            lane: None,
                        });
                    }
                    Err(e) => return Err(JobStartError::Internal(format!("{e:#}"))),
                },
                None => None,
            };
            state.running.insert((repo.to_string(), job.to_string()), is_agent);
            return Ok(SingleJobPermit {
                svc: Arc::clone(self),
                repo: repo.to_string(),
                job: job.to_string(),
                is_ratchet: resolved.is_ratchet(),
                force,
                actor: actor.to_string(),
                run_lock,
            });
        }
    }

    /// Reserve `(repo, job)` across both this process and any other process sharing `work_dir`, returning `None`
    /// if another scheduled or manual run already holds the reservation (or shares its sanitized job worktree
    /// directory in an unvalidated config).
    pub(crate) fn try_reserve_running_job(&self, repo: &str, job: &str) -> Option<RunningJobGuard<'_>> {
        let key = (repo.to_string(), job.to_string());
        let dir_name = crate::worktree::job_worktree_dir(job);
        let mut state = self.job_state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.running.contains_key(&key) || state.has_running_worktree(repo, &dir_name) {
            return None;
        }
        let run_lock = match self.job_locks_root.as_deref() {
            Some(root) => match try_acquire_job_run_lock(root, repo, &dir_name) {
                Ok(Some(file)) => Some(file),
                Ok(None) | Err(_) => return None,
            },
            None => None,
        };
        state.running.insert(key.clone(), false);
        Some(RunningJobGuard {
            svc: self,
            key,
            run_lock,
        })
    }

    /// Atomically verify `max_job_lanes` against both Shed's live job lanes and other in-process agent slot
    /// reservations, claiming the agent slot on `(repo, job)` when allowed.
    pub(crate) fn claim_agent_job_slot(
        &self,
        repo: &str,
        job: &str,
        shed_live_lanes: Option<&[String]>,
        max_job_lanes: usize,
    ) -> std::result::Result<(), String> {
        let lane_name = crate::ops::job_lane_name(repo, job);
        let Some(shed_live) = shed_live_lanes else {
            return match crate::ops::job_lane_wait(None, &lane_name, max_job_lanes) {
                Some(wait) => Err(wait),
                None => Ok(()),
            };
        };
        let mut state = self.job_state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut combined: BTreeSet<String> = shed_live.iter().cloned().collect();
        for ((r, j), &holds_slot) in &state.running {
            if r == repo && j != job && holds_slot {
                combined.insert(crate::ops::job_lane_name(repo, j));
            }
        }
        let combined_vec: Vec<String> = combined.into_iter().collect();
        if let Some(wait) = crate::ops::job_lane_wait(Some(&combined_vec), &lane_name, max_job_lanes) {
            return Err(wait);
        }
        state.running.insert((repo.to_string(), job.to_string()), true);
        Ok(())
    }

    /// Signal that an agent job lane just finished spawning so concurrent `begin_single_job`, `list_jobs_status`,
    /// and `housekeep` calls re-list Shed lanes instead of acting on a pre-spawn snapshot.
    pub(crate) fn bump_job_lane_gen(&self) {
        self.job_lane_gen.fetch_add(1, Ordering::Release);
    }

    /// Serialize agent job-lane listing, harvesting, `max_job_lanes` cap checking, and spawning across threads
    /// and across processes sharing `work_dir`.
    pub(crate) fn lock_job_lanes(&self) -> JobLaneLockGuard<'_> {
        let in_proc = self.job_lane_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let cross_proc = self
            .job_locks_root
            .as_deref()
            .and_then(|root| acquire_job_lanes_lock(root).ok());
        JobLaneLockGuard {
            _in_proc: in_proc,
            _cross_proc: cross_proc,
        }
    }

    /// Latest event sequence number recorded for `repo` (or across all repos when `repo` is `None`), or `0` if none.
    pub fn latest_event_seq(&self, repo: Option<&str>) -> Result<i64> {
        self.with_read_store(|s| Ok(s.recent_events(repo, 1)?.first().map_or(0, |e| e.seq)))
    }

    /// Find the sequence number of the newest `job-<job>` `spawned` event for `lane_name` after `after_seq`.
    pub fn find_job_spawn_seq(&self, repo: &str, job: &str, lane_name: &str, after_seq: i64) -> Result<Option<i64>> {
        let kind = format!("job-{job}");
        self.with_read_store(|s| {
            let events = s.events_of_kinds(repo, &[kind.as_str()])?;
            Ok(events
                .iter()
                .filter(|ev| {
                    ev.seq > after_seq
                        && ev.data.get("status").and_then(serde_json::Value::as_str) == Some("spawned")
                        && ev.data.get("detail").and_then(serde_json::Value::as_str) == Some(lane_name)
                })
                .map(|ev| ev.seq)
                .max())
        })
    }

    /// Poll a spawned agent job lane for completion, harvesting it when it exits or stalls.
    ///
    /// Used by the HTTP server so agent jobs started via the API still emit SSE completion updates even when
    /// automatic drive ticks and the Shed follower are disabled (`serve --drive-secs 0`).
    pub fn poll_spawned_job_lane(
        &self,
        repo: &str,
        job: &str,
        lane_name: &str,
        spawn_seq: Option<i64>,
        actor: &str,
    ) -> Result<SpawnedJobPoll> {
        let lane_guard = self.lock_job_lanes();
        if let Some(s_seq) = spawn_seq {
            let job_kind = format!("job-{job}");
            let already_handled = self.with_read_store(|s| {
                let events = s.events_of_kinds(repo, &[job_kind.as_str(), "lane-ended"])?;
                Ok(events.iter().any(|ev| {
                    if ev.seq <= s_seq {
                        return false;
                    }
                    if ev.kind == "lane-ended" {
                        let lane_ok = ev
                            .data
                            .get("lane")
                            .and_then(serde_json::Value::as_str)
                            .is_none_or(|l| l == lane_name);
                        lane_ok && crate::ops::job_name_for_lane_ended(repo, ev).as_deref() == Some(job)
                    } else {
                        ev.data.get("status").and_then(serde_json::Value::as_str) == Some("spawned")
                    }
                }))
            })?;
            if already_handled {
                return Ok(SpawnedJobPoll {
                    done: true,
                    notify: false,
                });
            }
        }
        let Ok(listed) = self.lanes.list_lanes(None) else {
            return Ok(SpawnedJobPoll {
                done: false,
                notify: false,
            });
        };
        let present = listed
            .iter()
            .any(|l| crate::ops::lane_matches_job(l, lane_name, repo, job));
        if !present {
            return Ok(SpawnedJobPoll {
                done: true,
                notify: true,
            });
        }
        let harvested = self.harvest_listed_job_lanes_locked(&lane_guard, &listed, actor)?;
        if harvested.iter().any(|n| n == lane_name) {
            return Ok(SpawnedJobPoll {
                done: true,
                notify: true,
            });
        }
        Ok(SpawnedJobPoll {
            done: false,
            notify: !harvested.is_empty(),
        })
    }

    fn running_jobs_snapshot_if_gen(&self, expected_gen: u64) -> Option<HashSet<(String, String)>> {
        let state = self.job_state.lock().unwrap_or_else(PoisonError::into_inner);
        if self.job_lane_gen.load(Ordering::Acquire) != expected_gen {
            return None;
        }
        Some(state.running.keys().cloned().collect())
    }

    fn run_single_ratchet_locked(
        &self,
        repo: &str,
        job: &str,
        force: bool,
        actor: &str,
    ) -> Result<crate::ops::JobRunReport> {
        let _guard = self.ratchet_run_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let _file_guard = self
            .ratchet_lock
            .as_deref()
            .map(|path| acquire_ratchet_lock_notifying(path, || {}))
            .transpose()?;
        crate::ops::run_single_ratchet_job(self, repo, job, force, actor)
    }
}

/// Outcome of polling a spawned agent job lane via [`DroverService::poll_spawned_job_lane`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpawnedJobPoll {
    /// True when the watched spawn has ended (harvested, superseded, or vanished) and polling should stop.
    pub done: bool,
    /// True when state changed without another actor's notification (harvested here or vanished unconfirmed).
    pub notify: bool,
}

pub(crate) struct JobLaneLockGuard<'a> {
    _in_proc: std::sync::MutexGuard<'a, ()>,
    _cross_proc: Option<crate::lockfile::LockGuard>,
}

fn active_repo_agent_lanes(lanes: &[LaneInfo], running: &HashMap<(String, String), bool>, repo: &str) -> Vec<String> {
    let mut active: BTreeSet<String> = lanes
        .iter()
        .filter(|l| crate::ops::is_job_lane(l) && l.is_live() && l.repo.as_deref() == Some(repo))
        .map(|l| l.name.clone())
        .collect();
    for ((r, j), &holds_slot) in running {
        if r == repo && holds_slot {
            active.insert(crate::ops::job_lane_name(repo, j));
        }
    }
    active.into_iter().collect()
}

fn check_single_job_slot(
    state: &JobRuntimeState,
    lanes: &[LaneInfo],
    repo: &str,
    job: &str,
    dir_name: &str,
    is_agent: bool,
    max_job_lanes: usize,
) -> std::result::Result<(), JobStartError> {
    let key = (repo.to_string(), job.to_string());
    if state.running.contains_key(&key) || state.has_running_worktree(repo, dir_name) {
        return Err(JobStartError::AlreadyRunning {
            repo: repo.to_string(),
            job: job.to_string(),
            lane: None,
        });
    }
    if let Some(lane) = crate::ops::matching_live_job_lane(lanes, repo, job) {
        return Err(JobStartError::AlreadyRunning {
            repo: repo.to_string(),
            job: job.to_string(),
            lane: Some(lane),
        });
    }
    if is_agent {
        let active = active_repo_agent_lanes(lanes, &state.running, repo);
        if active.len() >= max_job_lanes {
            return Err(JobStartError::LaneCapReached {
                repo: repo.to_string(),
                job: job.to_string(),
                running: active,
                max_job_lanes,
            });
        }
    }
    Ok(())
}

/// Why [`DroverService::list_jobs_status`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobsListError {
    UnknownRepo(String),
    Internal(String),
}

impl std::fmt::Display for JobsListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownRepo(repo) => write!(f, "unknown repo `{repo}`"),
            Self::Internal(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for JobsListError {}

/// Why [`DroverService::begin_single_job`] refused to start a single-job run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobStartError {
    UnknownRepo(String),
    UnknownJob {
        repo: String,
        job: String,
    },
    AlreadyRunning {
        repo: String,
        job: String,
        lane: Option<String>,
    },
    LaneCapReached {
        repo: String,
        job: String,
        running: Vec<String>,
        max_job_lanes: usize,
    },
    Internal(String),
}

impl std::fmt::Display for JobStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownRepo(repo) => write!(f, "unknown repo `{repo}`"),
            Self::UnknownJob { repo, job } => write!(f, "unknown job `{job}` on repo `{repo}`"),
            Self::AlreadyRunning {
                repo,
                job,
                lane: Some(l),
            } => {
                write!(f, "job `{repo}/{job}` is already running (lane `{l}`)")
            }
            Self::AlreadyRunning { repo, job, lane: None } => {
                write!(f, "job `{repo}/{job}` is already running")
            }
            Self::LaneCapReached {
                repo,
                job,
                running,
                max_job_lanes,
            } => {
                if running.is_empty() {
                    write!(f, "cannot start `{repo}/{job}`: max_job_lanes is {max_job_lanes}")
                } else {
                    write!(
                        f,
                        "cannot start `{repo}/{job}`: {} of {max_job_lanes} job lane(s) running ({})",
                        running.len(),
                        running.join(", ")
                    )
                }
            }
            Self::Internal(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for JobStartError {}

struct JobWorktreePinGuard<'a> {
    svc: &'a DroverService,
    key: (String, String),
    pin_lock: Option<crate::lockfile::LockGuard>,
}

impl Drop for JobWorktreePinGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.svc.job_state.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.pin_lock.take());
        let remove = state.pinned_worktrees.get_mut(&self.key).is_some_and(|(_, count)| {
            *count = count.saturating_sub(1);
            *count == 0
        });
        if remove {
            state.pinned_worktrees.remove(&self.key);
        }
    }
}

struct JobWorktreeEvictionGuard<'a> {
    svc: &'a DroverService,
    key: (String, String),
    evict_lock: Option<crate::lockfile::LockGuard>,
}

impl Drop for JobWorktreeEvictionGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.svc.job_state.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.evict_lock.take());
        state.evicting_worktrees.remove(&self.key);
        self.svc.worktree_eviction_done.notify_all();
    }
}

pub(crate) struct RunningJobGuard<'a> {
    svc: &'a DroverService,
    key: (String, String),
    run_lock: Option<crate::lockfile::LockGuard>,
}

impl Drop for RunningJobGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.svc.job_state.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.run_lock.take());
        state.running.remove(&self.key);
    }
}

/// Reservation for an asynchronous single-job execution returned by [`DroverService::begin_single_job`].
///
/// Releases the in-process and cross-process running-job claim automatically on drop (whether [`Self::run`]
/// completes, errors, panics, or is never called).
pub struct SingleJobPermit {
    svc: Arc<DroverService>,
    repo: String,
    job: String,
    is_ratchet: bool,
    force: bool,
    actor: String,
    run_lock: Option<crate::lockfile::LockGuard>,
}

impl SingleJobPermit {
    /// Execute only the reserved `(repo, job)`, recording an error event if execution fails or panics.
    pub fn run(self) -> Result<crate::ops::JobRunReport> {
        self.run_notifying(|_| {})
    }

    /// Execute only the reserved `(repo, job)`, invoking `on_harvest` whenever finished or stalled job lanes
    /// are harvested during dispatch (even if this job spawns asynchronously), and recording an error event if
    /// execution fails or panics.
    pub fn run_notifying(self, on_harvest: impl Fn(&[String])) -> Result<crate::ops::JobRunReport> {
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if self.is_ratchet {
                self.svc
                    .run_single_ratchet_locked(&self.repo, &self.job, self.force, &self.actor)
            } else {
                crate::ops::run_single_non_ratchet_job(
                    &self.svc,
                    &self.repo,
                    &self.job,
                    self.force,
                    &self.actor,
                    &on_harvest,
                )
            }
        }));
        match res {
            Ok(Ok(report)) => Ok(report),
            Ok(Err(err)) => {
                let msg = format!("{err:#}");
                drop(self.svc.append_event(
                    &self.repo,
                    None,
                    &format!("job-{}", self.job),
                    &self.actor,
                    &serde_json::json!({ "status": "error", "detail": msg }),
                ));
                Err(err)
            }
            Err(payload) => {
                let msg = format!("job runner panicked: {}", panic_payload_message(payload.as_ref()));
                drop(self.svc.append_event(
                    &self.repo,
                    None,
                    &format!("job-{}", self.job),
                    &self.actor,
                    &serde_json::json!({ "status": "error", "detail": msg }),
                ));
                Err(anyhow!("{msg}"))
            }
        }
    }
}

impl Drop for SingleJobPermit {
    fn drop(&mut self) {
        let mut state = self.svc.job_state.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.run_lock.take());
        state.running.remove(&(self.repo.clone(), self.job.clone()));
    }
}

struct RatchetWorkerGuard {
    svc: Arc<DroverService>,
    id: u64,
}

impl Drop for RatchetWorkerGuard {
    fn drop(&mut self) {
        let mut w = self.svc.ratchet_worker.lock().unwrap_or_else(PoisonError::into_inner);
        if w.active_worker == Some(self.id) {
            w.active_worker = None;
            w.active_request = None;
            self.svc.ratchet_worker_done.notify_all();
        }
    }
}

fn spawn_ratchet_worker_thread(svc: Arc<DroverService>, id: u64) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("drover-ratchet-jobs".into())
        .spawn(move || run_ratchet_worker_loop(&svc, id))
        .map(|_| ())
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown panic payload".into()
    }
}

fn run_ratchet_worker_loop(svc: &Arc<DroverService>, id: u64) {
    let _guard = RatchetWorkerGuard {
        svc: Arc::clone(svc),
        id,
    };
    loop {
        let next = {
            let mut w = svc.ratchet_worker.lock().unwrap_or_else(PoisonError::into_inner);
            let item = w.pending.pop_front();
            w.active_request.clone_from(&item);
            if item.is_none() && w.active_worker == Some(id) {
                w.active_worker = None;
                svc.ratchet_worker_done.notify_all();
            }
            item
        };
        let Some(req) = next else { break };
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            svc.run_due_ratchet_jobs(req.force, req.repo.as_deref(), &req.actor)
        }));
        let err_msg = match res {
            Ok(Ok(_)) => None,
            Ok(Err(e)) => Some(format!("{e:#}")),
            Err(payload) => Some(format!(
                "background ratchet runner panicked: {}",
                panic_payload_message(payload.as_ref())
            )),
        };
        if let Some(error) = err_msg {
            let scope = req.repo.as_deref().unwrap_or(FLEET_SCOPE);
            drop(svc.append_event(
                scope,
                None,
                "job-ratchet",
                &req.actor,
                &serde_json::json!({ "status": "error", "error": error }),
            ));
        }
    }
}

/// Prunes endpoints the push service dropped and logs one `push-sent` event.
fn record_delivery(store: &Store, repo: &str, msg: &PushMessage, report: &DeliveryReport) -> Result<()> {
    for endpoint in &report.gone {
        store.push_unsubscribe(endpoint)?;
    }
    store.append_event(
        repo,
        None,
        "push-sent",
        "drover",
        &serde_json::json!({
            "title": msg.title,
            "sent": report.sent,
            "pruned": report.gone.len(),
            "errors": report.errors,
        }),
    )?;
    Ok(())
}

/// `<state_dir>/drive.lock`, next to the state database.
fn drive_lock_path(state_db: &std::path::Path) -> PathBuf {
    state_db
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("drive.lock"), |d| d.join("drive.lock"))
}

/// Takes the exclusive advisory lock on `path`, waiting at most `wait` for another holder to release it; released
/// when the guard drops. A still-held lock after `wait` is an error, so a slow drive never stalls the caller.
fn acquire_drive_lock(path: &std::path::Path, wait: std::time::Duration) -> Result<crate::lockfile::LockGuard> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| anyhow!("open drive lock {}: {e}", path.display()))?;
    if crate::lockfile::lock_within(&file, wait).map_err(|e| anyhow!("lock drive lock {}: {e}", path.display()))? {
        return Ok(crate::lockfile::LockGuard::new(file));
    }
    Err(anyhow!(
        "drive lock {} still held by another drive after {} ms; skipping this drive",
        path.display(),
        wait.as_millis()
    ))
}

/// `<state_db>.ratchet.lock` (replacing the DB extension), next to the state database.
fn ratchet_lock_path(state_db: &std::path::Path) -> PathBuf {
    state_db.with_extension("ratchet.lock")
}

fn open_ratchet_lock_file(path: &std::path::Path) -> Result<std::fs::File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| anyhow!("open ratchet lock {}: {e}", path.display()))
}

/// Try the exclusive advisory lock on `path` without blocking; if another process holds it, invoke `on_wait` and
/// then block until the lock is released.
fn acquire_ratchet_lock_notifying(
    path: &std::path::Path,
    on_wait: impl FnOnce(),
) -> Result<crate::lockfile::LockGuard> {
    let file = open_ratchet_lock_file(path)?;
    match file.try_lock() {
        Ok(()) => Ok(crate::lockfile::LockGuard::new(file)),
        Err(std::fs::TryLockError::WouldBlock) => {
            on_wait();
            file.lock()
                .map_err(|e| anyhow!("lock ratchet lock {}: {e}", path.display()))?;
            Ok(crate::lockfile::LockGuard::new(file))
        }
        Err(std::fs::TryLockError::Error(e)) => Err(anyhow!("lock ratchet lock {}: {e}", path.display())),
    }
}

/// Try to take the exclusive advisory lock on `path` without blocking; returns `Ok(None)` when another process holds it.
fn try_acquire_ratchet_lock(path: &std::path::Path) -> Result<Option<crate::lockfile::LockGuard>> {
    let file = open_ratchet_lock_file(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(crate::lockfile::LockGuard::new(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(anyhow!("lock ratchet lock {}: {e}", path.display())),
    }
}

/// Directory under `work_dir` holding cross-process advisory lock files for job worktrees and lane operations.
fn job_locks_dir(work_dir: &Path) -> PathBuf {
    work_dir.join(".job-locks")
}

/// Collision-free, case-insensitive-FS-safe lock stem for `(repo, dir_name)`.
fn job_worktree_lock_stem(repo: &str, dir_name: &str) -> String {
    let mut h = Sha256::new();
    h.update(repo.as_bytes());
    h.update([0u8]);
    h.update(dir_name.to_ascii_lowercase().as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn open_job_lock_file(path: &Path) -> Result<std::fs::File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| anyhow!("open job lock {}: {e}", path.display()))
}

fn lock_job_coord(root: &Path, stem: &str) -> Result<crate::lockfile::LockGuard> {
    let path = root.join(format!("{stem}.coord.lock"));
    let file = open_job_lock_file(&path)?;
    file.lock()
        .map_err(|e| anyhow!("lock job coord {}: {e}", path.display()))?;
    Ok(crate::lockfile::LockGuard::new(file))
}

/// Acquire the cross-process exclusive job reservation lock for `(repo, dir_name)` without blocking on another run.
fn try_acquire_job_run_lock(root: &Path, repo: &str, dir_name: &str) -> Result<Option<crate::lockfile::LockGuard>> {
    let stem = job_worktree_lock_stem(repo, dir_name);
    let _coord = lock_job_coord(root, &stem)?;
    let path = root.join(format!("{stem}.run.lock"));
    let file = open_job_lock_file(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(crate::lockfile::LockGuard::new(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(anyhow!("lock job run {}: {e}", path.display())),
    }
}

/// Acquire a shared cross-process pin lock on `(repo, dir_name)` (used by `setup_scan` so housekeeping skips it).
fn acquire_job_pin_lock(root: &Path, repo: &str, dir_name: &str) -> Result<crate::lockfile::LockGuard> {
    let stem = job_worktree_lock_stem(repo, dir_name);
    let path = root.join(format!("{stem}.run.lock"));
    let file = open_job_lock_file(&path)?;
    file.lock_shared()
        .map_err(|e| anyhow!("lock job pin {}: {e}", path.display()))?;
    Ok(crate::lockfile::LockGuard::new(file))
}

/// Atomically verify no job or pin holds `run.lock` and claim exclusive `evict.lock` for `(repo, dir_name)`.
///
/// Drops `run.lock` immediately after claiming `evict.lock` so a new job starting during eviction is not falsely
/// rejected as `AlreadyRunning` and instead waits on `evict.lock` inside `prepare_job_worktree`.
fn try_claim_job_evict_lock(root: &Path, repo: &str, dir_name: &str) -> Result<Option<crate::lockfile::LockGuard>> {
    let stem = job_worktree_lock_stem(repo, dir_name);
    let _coord = lock_job_coord(root, &stem)?;
    let run_path = root.join(format!("{stem}.run.lock"));
    let run_file = open_job_lock_file(&run_path)?;
    let run_guard = match run_file.try_lock() {
        Ok(()) => crate::lockfile::LockGuard::new(run_file),
        Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
        Err(std::fs::TryLockError::Error(e)) => return Err(anyhow!("probe job run {}: {e}", run_path.display())),
    };
    let evict_path = root.join(format!("{stem}.evict.lock"));
    let evict_file = open_job_lock_file(&evict_path)?;
    match evict_file.try_lock() {
        Ok(()) => {
            drop(run_guard);
            Ok(Some(crate::lockfile::LockGuard::new(evict_file)))
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(anyhow!("lock job evict {}: {e}", evict_path.display())),
    }
}

/// Wait until any in-flight cross-process housekeeping eviction on `(repo, dir_name)` completes, returning a shared
/// guard held while preparing the worktree.
fn wait_job_evict_lock(root: &Path, repo: &str, dir_name: &str) -> Result<crate::lockfile::LockGuard> {
    let stem = job_worktree_lock_stem(repo, dir_name);
    let path = root.join(format!("{stem}.evict.lock"));
    let file = open_job_lock_file(&path)?;
    file.lock_shared()
        .map_err(|e| anyhow!("wait job evict {}: {e}", path.display()))?;
    Ok(crate::lockfile::LockGuard::new(file))
}

/// Probe whether another process currently holds an exclusive job run lock on `(repo, dir_name)` without creating
/// files or racing against `try_acquire_job_run_lock` / `try_claim_job_evict_lock`.
fn is_job_run_locked_externally(root: &Path, repo: &str, dir_name: &str) -> bool {
    let stem = job_worktree_lock_stem(repo, dir_name);
    let run_path = root.join(format!("{stem}.run.lock"));
    let Ok(run_file) = std::fs::OpenOptions::new().read(true).open(&run_path) else {
        return false;
    };
    let Ok(_coord) = lock_job_coord(root, &stem) else {
        return false;
    };
    match run_file.try_lock_shared() {
        Ok(()) => {
            drop(run_file.unlock());
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

/// Cross-process mutex serializing job-lane listing, harvesting, `max_job_lanes` checks, and spawning.
fn acquire_job_lanes_lock(root: &Path) -> Result<crate::lockfile::LockGuard> {
    let path = root.join("job-lanes.lock");
    let file = open_job_lock_file(&path)?;
    file.lock()
        .map_err(|e| anyhow!("lock job lanes {}: {e}", path.display()))?;
    Ok(crate::lockfile::LockGuard::new(file))
}

/// Exact phrases (word-bounded, excluding path segments) that identify a rate-limit wait state.
const RATE_LIMIT_PHRASES: [&str; 10] = [
    "rate-limited",
    "rate-limiting",
    "rate-limit",
    "rate limited",
    "rate limiting",
    "rate limit",
    "rate_limited",
    "rate_limit",
    "ratelimited",
    "ratelimit",
];

fn is_non_rate_limit_wait(lower: &str) -> bool {
    lower.starts_with(crate::flow::OVERLAP_WAIT_PREFIX)
        || (lower.starts_with("merging ") && lower.contains(" conflicts in "))
        || lower.starts_with("refused:")
}

fn is_identifier_or_path_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'/' | b'\\' | b'_' | b'-')
}

fn is_before_phrase_boundary(b: u8) -> bool {
    !is_identifier_or_path_byte(b) && b != b'.'
}

fn is_after_phrase_boundary(bytes: &[u8], end: usize) -> bool {
    match bytes.get(end).copied() {
        None => true,
        // Allow sentence-ending periods (e.g. "rate-limited." or "rate-limit..."), but reject extensions/identifiers
        // such as "rate-limit.md" or "rate-limit.1".
        Some(b'.') => bytes
            .get(end + 1)
            .copied()
            .is_none_or(|next| !is_identifier_or_path_byte(next)),
        Some(b) => !is_identifier_or_path_byte(b),
    }
}

fn contains_bounded_phrase(haystack: &str, phrase: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack.get(start..).and_then(|s| s.find(phrase)) {
        let idx = start + rel;
        let before_ok = idx == 0
            || bytes
                .get(idx.saturating_sub(1))
                .copied()
                .is_some_and(is_before_phrase_boundary);
        let end = idx + phrase.len();
        let after_ok = is_after_phrase_boundary(bytes, end);
        if before_ok && after_ok {
            return true;
        }
        start = end;
    }
    false
}

/// Whether a queue entry's `waiting` text explicitly describes a rate-limit wait, avoiding false positives on
/// overlap/conflict file lists (e.g. `crates/`, `rate-limit.md`) or bare `"limit"`.
#[must_use]
pub(crate) fn is_rate_limit_waiting(waiting: &str) -> bool {
    let lower = waiting.trim().to_ascii_lowercase();
    if is_non_rate_limit_wait(&lower) {
        return false;
    }
    RATE_LIMIT_PHRASES
        .iter()
        .any(|phrase| contains_bounded_phrase(&lower, phrase))
}

fn count_rate_limited(entries: &[QueueEntry], active_lanes: &[LaneInfo]) -> usize {
    let rate_limited_lanes: HashSet<&str> = active_lanes
        .iter()
        .filter(|l| l.state == "rate-limited")
        .map(|l| l.name.as_str())
        .collect();
    entries
        .iter()
        .filter(|e| {
            e.lane.as_deref().is_some_and(|n| rate_limited_lanes.contains(n))
                || e.waiting.as_deref().is_some_and(is_rate_limit_waiting)
        })
        .count()
}

fn active_in_flight_cap(cfg: &Config) -> usize {
    cfg.repo.values().filter(|r| !r.paused).map(|r| r.max_in_flight).sum()
}

/// `/api/v1/status`'s `accounts`: per provider, the account new lanes start on (the last rotation's pick, else
/// `default_account`), the rotation order and what Shed lists.
fn account_summaries_from_map(
    active_accounts: &BTreeMap<String, String>,
    cfg: &Config,
    listed: ListedAccounts,
) -> Vec<AccountSummary> {
    match listed {
        ListedAccounts::EmptyConfigured(configured) => {
            if configured.is_empty() {
                return Vec::new();
            }
            configured
                .iter()
                .map(|provider| AccountSummary {
                    active: active_accounts
                        .get(provider)
                        .cloned()
                        .or_else(|| cfg.default_account.clone()),
                    rotation: rotation_order(&cfg.accounts, &[]),
                    provider: provider.clone(),
                    accounts: Vec::new(),
                })
                .collect()
        }
        ListedAccounts::Populated(listed) => listed
            .into_iter()
            .map(|(provider, accounts)| AccountSummary {
                active: active_accounts
                    .get(&provider)
                    .cloned()
                    .or_else(|| cfg.default_account.clone()),
                rotation: rotation_order(&cfg.accounts, &accounts),
                provider,
                accounts,
            })
            .collect(),
    }
}

/// Fill in `branch`, `pr_number`, and fallback `since` on each lane from its active queue row and spawn event(s).
fn enrich_lanes(store: &Store, lanes: &mut [LaneInfo], repo_filter: Option<&str>) -> Result<()> {
    if lanes.is_empty() {
        return Ok(());
    }
    let queue = store.queue_list(repo_filter, false)?;
    enrich_lanes_with_queue(store, lanes, &queue)
}

fn enrich_lanes_with_queue(store: &Store, lanes: &mut [LaneInfo], queue: &[QueueEntry]) -> Result<()> {
    if lanes.is_empty() {
        return Ok(());
    }
    for lane in lanes.iter_mut() {
        let matched = queue
            .iter()
            .find(|e| e.lane.as_deref() == Some(lane.name.as_str()))
            .or_else(|| {
                let repo = lane.repo.as_deref()?;
                let issue = lane.issue?;
                queue.iter().find(|e| e.repo == repo && e.issue == issue)
            });
        if let Some(entry) = matched {
            if lane.pr_number.is_none() {
                lane.pr_number = entry.pr_number;
            }
            if let Some(spike) = &entry.workflow.spike {
                if lane.branch.is_none() && !spike.branch.is_empty() {
                    lane.branch = Some(spike.branch.clone());
                }
                if lane.since.is_none() {
                    lane.since = spike.started_at;
                }
            }
        }
        if lane.branch.is_none() || lane.pr_number.is_none() || lane.since.is_none() {
            let repo = lane.repo.as_deref().or_else(|| matched.map(|e| e.repo.as_str()));
            let issue = lane.issue.or_else(|| matched.map(|e| e.issue));
            let meta = store.lane_spawn_meta(&lane.name, repo, issue)?;
            if lane.branch.is_none() {
                lane.branch = meta.branch;
            }
            if lane.pr_number.is_none() {
                lane.pr_number = meta.pr_number;
            }
            if lane.since.is_none() {
                lane.since = meta.since;
            }
        }
        if lane.branch.is_none() {
            if let Some(entry) = matched {
                if entry.workflow.spike.is_none() {
                    lane.branch = Some(
                        entry
                            .workflow
                            .pr_head_branch
                            .clone()
                            .unwrap_or_else(|| crate::drive::default_impl_branch(entry)),
                    );
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn json_tail_offset(bytes: &[u8], now: i64) -> Option<usize> {
    let prefix = format!("{{\"now\":{now}");
    let prefix_bytes = prefix.as_bytes();
    if bytes.starts_with(prefix_bytes) && bytes.get(prefix_bytes.len()) == Some(&b',') {
        Some(prefix_bytes.len())
    } else {
        None
    }
}

fn prepend_recent_events(
    existing: &SharedSlice<EventRecord>,
    added: &[EventRecord],
) -> Option<SharedSlice<EventRecord>> {
    if added.iter().any(|e| e.kind == "merged") {
        return None;
    }
    if added.is_empty() {
        return Some(existing.clone());
    }
    let mut out = Vec::with_capacity(30.min(existing.len().saturating_add(added.len())));
    for ev in added.iter().rev() {
        if out.len() >= 30 {
            break;
        }
        out.push(ev.clone());
    }
    for ev in existing {
        if out.len() >= 30 {
            break;
        }
        out.push(ev.clone());
    }
    Some(SharedSlice::from(out))
}

fn update_repo_open_asks_count(
    repos: &SharedSlice<RepoStatus>,
    repo: &str,
    open_asks: &[AskRecord],
) -> SharedSlice<RepoStatus> {
    if !repos.iter().any(|r| r.name == repo) {
        return repos.clone();
    }
    let count = open_asks.iter().filter(|a| a.repo == repo).count();
    let mut next = repos.to_vec();
    if let Some(slot) = next.iter_mut().find(|r| r.name == repo) {
        slot.open_asks = count;
    }
    SharedSlice::from(next)
}

fn rebuild_single_repo_status(
    proj: &StatusProjection,
    repo: &str,
    cfg_all: &Config,
    open_prs_cache: &Mutex<OpenPrsCache>,
    queue_items: &mut [QueueEntry],
    open_asks: &[AskRecord],
) -> Option<SharedSlice<RepoStatus>> {
    let Some(rcfg) = cfg_all.repo.get(repo) else {
        return Some(proj.repos.clone());
    };
    let repo_open_prs: Arc<[HostPr]> = {
        let guard = open_prs_cache.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.gen != proj.key.open_prs_gen {
            return None;
        }
        if rcfg.paused {
            Arc::from([])
        } else {
            guard
                .entries
                .get(repo)
                .map_or_else(|| Arc::from([]), |(_, prs)| Arc::clone(prs))
        }
    };
    let start = queue_items.iter().take_while(|e| e.repo.as_str() < repo).count();
    let (_, after_start) = queue_items.split_at_mut(start);
    let len = after_start.iter().take_while(|e| e.repo == repo).count();
    let (repo_entries, _) = after_start.split_at_mut(len);
    let updated = build_repo_status(repo, rcfg, repo_entries, &repo_open_prs, open_asks);
    let mut repos = proj.repos.to_vec();
    let slot = repos.iter_mut().find(|r| r.name == repo)?;
    *slot = updated;
    Some(SharedSlice::from(repos))
}

fn upsert_entry_in_queue(existing_queue: &[QueueEntry], entry: QueueEntry) -> Vec<QueueEntry> {
    let mut next_queue = Vec::with_capacity(existing_queue.len().saturating_add(1));
    let mut inserted = entry.stage.is_terminal();
    for item in existing_queue {
        if item.repo == entry.repo && item.issue == entry.issue {
            continue;
        }
        if !inserted
            && (entry.repo.as_str(), entry.position, entry.issue) < (item.repo.as_str(), item.position, item.issue)
        {
            next_queue.push(entry.clone());
            inserted = true;
        }
        next_queue.push(item.clone());
    }
    if !inserted {
        next_queue.push(entry);
    }
    next_queue
}

struct DeltaSlices {
    repos: SharedSlice<RepoStatus>,
    queue_items: SharedSlice<QueueEntry>,
    open_asks: SharedSlice<AskRecord>,
    recent_events: SharedSlice<EventRecord>,
}

fn prepend_optional_event(
    existing: &SharedSlice<EventRecord>,
    event: Option<EventRecord>,
) -> Option<SharedSlice<EventRecord>> {
    match event {
        Some(ev) => prepend_recent_events(existing, &[ev]),
        None => Some(existing.clone()),
    }
}

fn touches_recent_done(proj: &StatusProjection, repo: &str, issue: u64) -> bool {
    proj.recent_done.iter().any(|d| d.repo == repo && d.issue == issue)
}

fn apply_queue_upsert_delta(
    proj: &StatusProjection,
    mut entry: QueueEntry,
    event: Option<EventRecord>,
    complete: bool,
    cfg_all: &Config,
    open_prs_cache: &Mutex<OpenPrsCache>,
) -> Option<DeltaSlices> {
    if touches_recent_done(proj, &entry.repo, entry.issue) {
        return None;
    }
    if !complete {
        let existing = proj
            .queue_items
            .iter()
            .find(|e| e.repo == entry.repo && e.issue == entry.issue);
        if let Some(old) = existing {
            if entry.title.is_none() {
                entry.title.clone_from(&old.title);
            }
            if entry.issue_url.is_none() {
                entry.issue_url.clone_from(&old.issue_url);
            }
        } else if entry.title.is_none() || entry.issue_url.is_none() {
            return None;
        }
    }
    let recent_events = prepend_optional_event(&proj.recent_events, event)?;
    let repo = entry.repo.clone();
    let mut next_queue = upsert_entry_in_queue(&proj.queue_items, entry);
    let repos = rebuild_single_repo_status(proj, &repo, cfg_all, open_prs_cache, &mut next_queue, &proj.open_asks)?;
    Some(DeltaSlices {
        repos,
        queue_items: SharedSlice::from(next_queue),
        open_asks: proj.open_asks.clone(),
        recent_events,
    })
}

fn apply_queue_removed_delta(
    proj: &StatusProjection,
    repo: &str,
    issue: u64,
    event: Option<EventRecord>,
    cfg_all: &Config,
    open_prs_cache: &Mutex<OpenPrsCache>,
) -> Option<DeltaSlices> {
    if touches_recent_done(proj, repo, issue) {
        return None;
    }
    let recent_events = prepend_optional_event(&proj.recent_events, event)?;
    let mut next_queue: Vec<QueueEntry> = proj
        .queue_items
        .iter()
        .filter(|e| !(e.repo == repo && e.issue == issue))
        .cloned()
        .collect();
    let repos = rebuild_single_repo_status(proj, repo, cfg_all, open_prs_cache, &mut next_queue, &proj.open_asks)?;
    Some(DeltaSlices {
        repos,
        queue_items: SharedSlice::from(next_queue),
        open_asks: proj.open_asks.clone(),
        recent_events,
    })
}

fn apply_ask_created_delta(proj: &StatusProjection, ask: AskRecord, event: EventRecord) -> Option<DeltaSlices> {
    let recent_events = prepend_recent_events(&proj.recent_events, &[event])?;
    let repo = ask.repo.clone();
    let mut next_asks = Vec::with_capacity(proj.open_asks.len().saturating_add(1));
    let mut inserted = false;
    for existing in &proj.open_asks {
        if !inserted && ask.created_at < existing.created_at {
            next_asks.push(ask.clone());
            inserted = true;
        }
        next_asks.push(existing.clone());
    }
    if !inserted {
        next_asks.push(ask);
    }
    let repos = update_repo_open_asks_count(&proj.repos, &repo, &next_asks);
    Some(DeltaSlices {
        repos,
        queue_items: proj.queue_items.clone(),
        open_asks: SharedSlice::from(next_asks),
        recent_events,
    })
}

fn apply_ask_answered_delta(
    proj: &StatusProjection,
    ask_id: &str,
    repo: &str,
    updated_queue: Option<QueueEntry>,
    events: &[EventRecord],
    cfg_all: &Config,
    open_prs_cache: &Mutex<OpenPrsCache>,
) -> Option<DeltaSlices> {
    let recent_events = prepend_recent_events(&proj.recent_events, events)?;
    let next_asks: Vec<AskRecord> = proj.open_asks.iter().filter(|a| a.id != ask_id).cloned().collect();
    let (repos, queue_items) = if let Some(entry) = updated_queue {
        if touches_recent_done(proj, &entry.repo, entry.issue) {
            return None;
        }
        let entry_repo = entry.repo.clone();
        let mut next_queue = upsert_entry_in_queue(&proj.queue_items, entry);
        let mut repos =
            rebuild_single_repo_status(proj, &entry_repo, cfg_all, open_prs_cache, &mut next_queue, &next_asks)?;
        if entry_repo != repo {
            repos = update_repo_open_asks_count(&repos, repo, &next_asks);
        }
        (repos, SharedSlice::from(next_queue))
    } else {
        (
            update_repo_open_asks_count(&proj.repos, repo, &next_asks),
            proj.queue_items.clone(),
        )
    };
    Some(DeltaSlices {
        repos,
        queue_items,
        open_asks: SharedSlice::from(next_asks),
        recent_events,
    })
}

fn apply_delta_to_projection(
    proj: &StatusProjection,
    delta: ProjectionDelta,
    cfg_all: &Config,
    open_prs_cache: &Mutex<OpenPrsCache>,
    new_reader_ver: (u64, i64),
    post_writer_ver: (u64, i64),
    next_gen: u64,
) -> Option<StatusProjection> {
    let slices = match delta {
        ProjectionDelta::AppendEvent(ev) => DeltaSlices {
            repos: proj.repos.clone(),
            queue_items: proj.queue_items.clone(),
            open_asks: proj.open_asks.clone(),
            recent_events: prepend_recent_events(&proj.recent_events, &[ev])?,
        },
        ProjectionDelta::QueueUpserted { entry, event, complete } => {
            apply_queue_upsert_delta(proj, entry, event, complete, cfg_all, open_prs_cache)?
        }
        ProjectionDelta::QueueRemoved { repo, issue, event } => {
            apply_queue_removed_delta(proj, &repo, issue, event, cfg_all, open_prs_cache)?
        }
        ProjectionDelta::AskCreated { ask, event } => apply_ask_created_delta(proj, ask, event)?,
        ProjectionDelta::AskAnswered {
            ask_id,
            repo,
            updated_queue,
            events,
        } => apply_ask_answered_delta(proj, &ask_id, &repo, updated_queue, &events, cfg_all, open_prs_cache)?,
    };
    Some(StatusProjection {
        gen: next_gen,
        key: StatusProjectionKey {
            store_version: new_reader_ver,
            ..proj.key
        },
        writer_version: Some(post_writer_ver),
        built_at_now: proj.built_at_now,
        recent_done_valid_until: proj.recent_done_valid_until,
        repos: slices.repos,
        queue_items: slices.queue_items,
        open_asks: slices.open_asks,
        recent_events: slices.recent_events,
        recent_done: proj.recent_done.clone(),
        active_accounts: proj.active_accounts.clone(),
    })
}

fn build_status_projection(
    store: &Store,
    cfg_all: &Config,
    open_prs_by_repo: &HashMap<String, Arc<[HostPr]>>,
    key: StatusProjectionKey,
    proj_gen: u64,
    now: i64,
) -> Result<StatusProjection> {
    let all_asks = store.list_asks(None, true)?;
    let recent_events = store.recent_events(None, 30)?;
    let recent_done = store.recent_done_at(None, key.done_hours, now)?;
    let mut all_queue = store.queue_list(None, false)?;
    let repos = build_repo_statuses(cfg_all, &mut all_queue, open_prs_by_repo, &all_asks);
    let active_accounts = store.all_active_accounts()?;
    let window_secs = i64::try_from(key.done_hours).unwrap_or(i64::MAX).saturating_mul(3600);
    let recent_done_valid_until = recent_done
        .iter()
        .map(|i| i.merged_at)
        .min()
        .map(|m| m.saturating_add(window_secs));
    Ok(StatusProjection {
        gen: proj_gen,
        key,
        writer_version: None,
        built_at_now: now,
        recent_done_valid_until,
        repos: SharedSlice::from(repos),
        queue_items: SharedSlice::from(all_queue),
        open_asks: SharedSlice::from(all_asks),
        recent_events: SharedSlice::from(recent_events),
        recent_done: SharedSlice::from(recent_done),
        active_accounts,
    })
}

#[inline]
fn snapshot_from_projection(
    store: &Store,
    cfg_all: &Config,
    proj: &StatusProjection,
    mut active_lanes: Vec<LaneInfo>,
    listed_accounts: ListedAccounts,
    now: i64,
) -> Result<StatusSnapshot> {
    if !active_lanes.is_empty() {
        enrich_lanes_with_queue(store, &mut active_lanes, &proj.queue_items)?;
    }
    let heavy = HeavySlots::from_lanes(cfg_all, &active_lanes);
    let accounts = account_summaries_from_map(&proj.active_accounts, cfg_all, listed_accounts);
    Ok(StatusSnapshot {
        now,
        heavy_in_flight: heavy.active,
        heavy_cap: heavy.max,
        heavy,
        repos: proj.repos.clone(),
        queue_items: proj.queue_items.clone(),
        active_lanes,
        open_asks: proj.open_asks.clone(),
        recent_events: proj.recent_events.clone(),
        recent_done: proj.recent_done.clone(),
        accounts,
    })
}

fn build_repo_statuses(
    cfg_all: &Config,
    all_queue: &mut [QueueEntry],
    open_prs_by_repo: &HashMap<String, Arc<[HostPr]>>,
    all_asks: &[AskRecord],
) -> Vec<RepoStatus> {
    let mut rest = all_queue;
    let mut repos = Vec::with_capacity(cfg_all.repo.len());
    for (name, rcfg) in &cfg_all.repo {
        // `all_queue` is ordered by `repo ASC`, matching `BTreeMap` iteration order.
        let skip = rest.iter().take_while(|e| e.repo.as_str() < name.as_str()).count();
        let (_, after_skip) = rest.split_at_mut(skip);
        let len = after_skip.iter().take_while(|e| e.repo == *name).count();
        let (repo_entries, tail) = after_skip.split_at_mut(len);
        rest = tail;
        let repo_open_prs = open_prs_by_repo.get(name).map_or(&[][..], Arc::as_ref);
        repos.push(build_repo_status(name, rcfg, repo_entries, repo_open_prs, all_asks));
    }
    repos
}

fn build_repo_status(
    name: &str,
    rcfg: &RepoConfig,
    repo_entries: &mut [QueueEntry],
    repo_open_prs: &[HostPr],
    all_asks: &[AskRecord],
) -> RepoStatus {
    let external_prs = refresh_repo_queue_entries(repo_entries, repo_open_prs, rcfg.paused);
    let (effective_cap, recovery_active) =
        effective_in_flight_cap(rcfg.max_in_flight, rcfg.auto_recovery, rcfg.paused, repo_entries);
    let in_flight = repo_entries
        .iter()
        .filter(|e| e.stage.is_in_flight() || e.pr_number.is_some())
        .count();
    let open_asks = all_asks.iter().filter(|a| a.repo == name).count();
    RepoStatus {
        name: name.to_string(),
        provider: rcfg.provider.as_str().to_string(),
        slug: rcfg.slug.clone(),
        integration: rcfg.integration.clone(),
        paused: rcfg.paused,
        auto_recovery: rcfg.auto_recovery,
        recovery_active,
        in_flight,
        effective_cap,
        configured_cap: rcfg.max_in_flight,
        queued: repo_entries.len(),
        open_asks,
        web_url: rcfg.web_base(),
        max_rounds: rcfg.max_rounds,
        heavy: rcfg.heavy,
        external_prs,
    }
}

fn refresh_repo_queue_entries(
    repo_entries: &mut [QueueEntry],
    repo_open_prs: &[HostPr],
    paused: bool,
) -> Vec<ExternalPrInfo> {
    if repo_open_prs.is_empty() {
        return Vec::new();
    }
    let open_by_num: HashMap<u64, &HostPr> = repo_open_prs
        .iter()
        .filter(|pr| pr.state.eq_ignore_ascii_case("open"))
        .map(|pr| (pr.number, pr))
        .collect();
    let mut tracked_prs = HashSet::new();
    let mut tracked_branches = HashSet::new();
    for entry in repo_entries {
        if let Some(pr_num) = entry.pr_number {
            if !paused {
                tracked_prs.insert(pr_num);
            }
            if let Some(live_pr) = open_by_num.get(&pr_num) {
                entry.pr_draft = live_pr.draft;
                let draft_msg = format!("PR #{pr_num} is draft");
                if live_pr.draft && entry.waiting.is_none() {
                    entry.waiting = Some(draft_msg);
                } else if !live_pr.draft && entry.waiting.as_deref() == Some(draft_msg.as_str()) {
                    entry.waiting = None;
                }
            }
        }
        if !paused {
            if let Some(branch) = &entry.workflow.pr_head_branch {
                tracked_branches.insert(branch.clone());
            } else if entry.workflow.spike.is_none() && (entry.pr_number.is_some() || entry.stage.is_in_flight()) {
                tracked_branches.insert(crate::drive::default_impl_branch(entry));
            }
        }
    }
    if paused {
        Vec::new()
    } else {
        collect_external_prs(repo_open_prs, &tracked_prs, &tracked_branches)
    }
}

/// Validate a live host PR before adopting it for `issue` of `repo` (shared by `--from-pr` and `pr-adopt` asks).
pub(crate) fn validate_pr_for_adoption(repo: &str, cfg: &RepoConfig, issue: u64, pr: &HostPr) -> Result<()> {
    if !pr.state.eq_ignore_ascii_case("open") {
        return Err(anyhow!(
            "{repo} PR #{} is {} (only open PRs can be adopted)",
            pr.number,
            pr.state
        ));
    }
    if !pr.same_repo {
        return Err(anyhow!(
            "{repo} PR #{} is from a fork or unverified head repository and cannot be adopted",
            pr.number
        ));
    }
    if pr.base_branch != cfg.integration {
        return Err(anyhow!(
            "BASE_MISMATCH: {repo} PR #{} targets `{}` but `{repo}` integration branch is `{}`",
            pr.number,
            pr.base_branch,
            cfg.integration
        ));
    }
    if pr.head_branch.starts_with(crate::spike::SPIKE_BRANCH_PREFIX) {
        return Err(anyhow!(
            "{repo} PR #{} is on spike branch `{}` and cannot be adopted as a normal PR",
            pr.number,
            pr.head_branch
        ));
    }
    if let Some(linked) = pr.issue {
        if linked != issue {
            return Err(anyhow!(
                "{repo} PR #{} is already linked to issue #{linked}, not #{issue}",
                pr.number
            ));
        }
    }
    Ok(())
}

fn collect_external_prs(
    repo_open_prs: &[HostPr],
    tracked_prs: &HashSet<u64>,
    tracked_branches: &HashSet<String>,
) -> Vec<ExternalPrInfo> {
    repo_open_prs
        .iter()
        .filter(|pr| {
            pr.state.eq_ignore_ascii_case("open")
                && !tracked_prs.contains(&pr.number)
                && !(pr.same_repo && tracked_branches.contains(&pr.head_branch))
        })
        .map(|pr| ExternalPrInfo {
            number: pr.number,
            title: pr.title.clone(),
            head_branch: pr.head_branch.clone(),
            base_branch: pr.base_branch.clone(),
            draft: pr.draft,
            issue: crate::drive::pr_linked_issue(pr),
            author: pr.author.clone(),
            url: pr.url.clone(),
            updated_at: pr.updated_at,
        })
        .collect()
}

fn fetch_hosts_open_prs(hosts: Vec<(String, Arc<dyn RepoHost>)>) -> Vec<(String, Option<Vec<HostPr>>)> {
    if hosts.len() <= 1 || hosts.iter().all(|(_, h)| h.provider_name() == "fake") {
        hosts
            .into_iter()
            .map(|(name, h)| (name, h.list_open_prs().ok()))
            .collect()
    } else {
        std::thread::scope(|scope| {
            let handles: Vec<_> = hosts
                .into_iter()
                .map(|(name, h)| scope.spawn(move || (name, h.list_open_prs().ok())))
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        })
    }
}

// Test-only helpers live at the end of the file: gatekeeper's test-sleeps and test-health gates treat every line
// after a file's first `#[cfg(test)]` as test code.
#[cfg(test)]
impl DroverService {
    /// Sends Web Push through `transport` on the calling thread, so tests see each post as it happens.
    #[must_use]
    pub(crate) fn with_inline_push(mut self, transport: Arc<dyn PushTransport>) -> Self {
        self.push_transport = transport;
        self.push_inline = true;
        self
    }

    #[must_use]
    pub(crate) fn with_drive_lock_for_test(mut self, path: PathBuf) -> Self {
        self.drive_lock = Some(path);
        self
    }

    #[must_use]
    pub(crate) fn with_ratchet_lock_for_test(mut self, path: Option<PathBuf>) -> Self {
        self.ratchet_lock = path;
        self
    }

    #[must_use]
    pub(crate) fn with_open_prs_cache_ttl_for_test(mut self, ttl: Duration) -> Self {
        self.open_prs_cache_ttl = ttl;
        self
    }

    pub(crate) fn status_projection_rebuilds(&self) -> u64 {
        self.projection_rebuilds.load(Ordering::Relaxed)
    }

    pub(crate) fn status_json(&self) -> Result<Arc<[u8]>> {
        self.status_json_with_done_hours(DEFAULT_DONE_HOURS)
    }

    pub(crate) fn queue_upsert(&self, entry: &QueueEntry) -> Result<()> {
        self.with_store_projected(|s| {
            s.queue_upsert(entry)?;
            Ok((
                (),
                Some(ProjectionDelta::QueueUpserted {
                    entry: entry.clone(),
                    event: None,
                    complete: false,
                }),
            ))
        })
    }

    pub(crate) fn status_projection_gen(&self) -> Option<u64> {
        self.status_projection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|p| p.gen)
    }

    pub(crate) fn clear_status_projection_for_test(&self) {
        *self.status_projection.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    pub(crate) fn replace_config(&self, cfg: Config) -> Result<()> {
        let mut guard = self.config.write().map_err(|_| anyhow!("config lock poisoned"))?;
        guard.configured_providers = configured_providers_of(&cfg);
        guard.config = Arc::new(cfg);
        guard.gen = guard.gen.wrapping_add(1);
        let mut cache = self.cached_open_prs.lock().unwrap_or_else(PoisonError::into_inner);
        cache.gen = cache.gen.wrapping_add(1);
        cache.entries.clear();
        cache.all_fresh_for_config_gen = None;
        Ok(())
    }

    pub(crate) fn ratchet_worker_snapshot(&self) -> (bool, usize) {
        let w = self.ratchet_worker.lock().unwrap_or_else(PoisonError::into_inner);
        (w.active_worker.is_some(), w.pending.len())
    }

    /// Run all due jobs (non-ratchet and ratchet) synchronously in tests.
    pub(crate) fn run_due_jobs(
        &self,
        force: bool,
        repo: Option<&str>,
        actor: &str,
    ) -> Result<Vec<crate::ops::JobRunReport>> {
        let mut reports = self.run_due_non_ratchet_jobs(force, repo, actor)?;
        reports.extend(self.run_due_ratchet_jobs(force, repo, actor)?);
        Ok(reports)
    }

    pub(crate) fn housekeep_with_budget_for_test(
        &self,
        actor: &str,
        budget_bytes: u64,
        on_before_evict_claim: &mut dyn FnMut(&Path),
        on_during_evict: &mut dyn FnMut(&Path),
    ) -> Result<crate::ops::HousekeepReport> {
        self.housekeep_with_budget_and_hook(actor, Some(budget_bytes), on_before_evict_claim, on_during_evict)
    }

    pub(crate) fn run_panicking_ratchet_worker_guard_for_test(self: &Arc<Self>) {
        let id = {
            let mut w = self.ratchet_worker.lock().unwrap_or_else(PoisonError::into_inner);
            let id = w.next_worker_id;
            w.next_worker_id = id.wrapping_add(1);
            w.active_worker = Some(id);
            id
        };
        let svc = Arc::clone(self);
        let handle = std::thread::spawn(move || {
            let _guard = RatchetWorkerGuard { svc, id };
            std::panic::panic_any("simulated ratchet worker unwind");
        });
        drop(handle.join());
    }
}

#[cfg(any(test, feature = "test-support"))]
impl DroverService {
    /// Backdates `lane`'s stall watch timestamp by `secs` seconds for deterministic stall tests.
    pub fn backdate_lane_watch_for_test(&self, lane: &str, secs: i64) -> Result<()> {
        self.with_store(|s| s.lane_watch_backdate(lane, secs))
    }
}
