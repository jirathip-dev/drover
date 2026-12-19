use crate::config::{Config, RepoConfig};
use crate::db::Store;
use crate::drive::{drive_repo_with_context, DriveReport, GitWorktreeManager, WorktreeManager};
use crate::flow::effective_in_flight_cap;
use crate::host::{build_host, RepoHost};
use crate::model::{
    AgentKeyInfo, AskRecord, DashboardStats, EventRecord, FleetIssue, HostIssue, HostPr, IssueStage, LaneInfo,
    QueueEntry, RepoStatus, StatusSnapshot,
};
use crate::shed::{LaneRunner, ShedRunner, SpawnSpec};
use crate::webhook;
use anyhow::{anyhow, Result};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

pub type HostFactory = Arc<dyn Fn(&RepoConfig) -> Result<Box<dyn RepoHost>> + Send + Sync>;

/// Asked to run a drive tick soon: `(repo, reason)`, `None` for every repo. The daemon installs one so a change
/// made through the service (an answered ask, a new queue entry) is acted on without waiting for the next tick.
pub type KickHook = Arc<dyn Fn(Option<&str>, &str) + Send + Sync>;

/// Single shared service facade powering CLI, HTTP `/api/v1`, and MCP tools identically.
pub struct DroverService {
    config: RwLock<Config>,
    config_path: Option<PathBuf>,
    store: Mutex<Store>,
    lanes: Arc<dyn LaneRunner>,
    worktrees: Arc<dyn WorktreeManager>,
    host_factory: HostFactory,
    cached_hosts: Mutex<HashMap<String, Arc<dyn RepoHost>>>,
    /// Advisory lock file serializing `drive_now` across processes (CLI vs daemon). `None` skips locking.
    drive_lock: Option<PathBuf>,
    kick_hook: RwLock<Option<KickHook>>,
}

impl DroverService {
    pub fn open(config: Config) -> Result<Self> {
        Self::open_with_path(config, None)
    }

    pub fn open_with_path(config: Config, config_path: Option<PathBuf>) -> Result<Self> {
        let store = Store::open(&config.state_db)?;
        let config_state_db = config.state_db.clone();
        let lanes: Arc<dyn LaneRunner> = Arc::new(ShedRunner::new(config.shed_socket.clone()));
        let worktrees: Arc<dyn WorktreeManager> = Arc::new(GitWorktreeManager {
            work_dir: config.work_dir.clone(),
        });
        let host_factory: HostFactory = Arc::new(build_host);
        Ok(Self {
            config: RwLock::new(config),
            config_path,
            store: Mutex::new(store),
            lanes,
            worktrees,
            host_factory,
            cached_hosts: Mutex::new(HashMap::new()),
            drive_lock: Some(drive_lock_path(&config_state_db)),
            kick_hook: RwLock::new(None),
        })
    }

    pub fn with_components(
        config: Config,
        store: Store,
        lanes: Arc<dyn LaneRunner>,
        worktrees: Arc<dyn WorktreeManager>,
        host_factory: HostFactory,
    ) -> Self {
        Self {
            config: RwLock::new(config),
            config_path: None,
            store: Mutex::new(store),
            lanes,
            worktrees,
            host_factory,
            cached_hosts: Mutex::new(HashMap::new()),
            drive_lock: None,
            kick_hook: RwLock::new(None),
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

    fn with_store<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R> {
        let guard = self.store.lock().map_err(|_| anyhow!("store lock poisoned"))?;
        f(&guard)
    }

    fn read_cfg(&self) -> Result<Config> {
        self.config
            .read()
            .map(|g| g.clone())
            .map_err(|_| anyhow!("config lock poisoned"))
    }

    pub fn set_repo_paused(&self, repo_name: &str, paused: bool, actor: &str) -> Result<RepoStatus> {
        {
            let mut guard = self.config.write().map_err(|_| anyhow!("config lock poisoned"))?;
            let rcfg = guard
                .repo
                .get_mut(repo_name)
                .ok_or_else(|| anyhow!("unknown repo `{repo_name}`"))?;
            rcfg.paused = paused;
            if let Some(path) = &self.config_path {
                guard.save(path)?;
            }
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
        let snap = self.status()?;
        snap.repos
            .into_iter()
            .find(|r| r.name == repo_name)
            .ok_or_else(|| anyhow!("repo `{repo_name}` missing after update"))
    }

    fn host(&self, repo_name: &str) -> Result<Arc<dyn RepoHost>> {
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

    pub fn status(&self) -> Result<StatusSnapshot> {
        let active_lanes = self.lanes.list_lanes(None).unwrap_or_default();
        self.with_store(|store| {
            let all_asks = store.list_asks(None, true)?;
            let recent_events = store.recent_events(None, 30)?;
            let mut repos = Vec::new();
            let cfg_all = self.read_cfg()?;
            for (name, rcfg) in &cfg_all.repo {
                let entries = store.queue_list(Some(name), false)?;
                let (effective_cap, recovery_active) =
                    effective_in_flight_cap(rcfg.max_in_flight, rcfg.auto_recovery, rcfg.paused, &entries);
                let in_flight = entries
                    .iter()
                    .filter(|e| e.stage.is_in_flight() || e.pr_number.is_some())
                    .count();
                let open_asks = all_asks.iter().filter(|a| a.repo == *name).count();
                repos.push(RepoStatus {
                    name: name.clone(),
                    provider: rcfg.provider.as_str().to_string(),
                    slug: rcfg.slug.clone(),
                    integration: rcfg.integration.clone(),
                    paused: rcfg.paused,
                    auto_recovery: rcfg.auto_recovery,
                    recovery_active,
                    in_flight,
                    effective_cap,
                    configured_cap: rcfg.max_in_flight,
                    queued: entries.len(),
                    open_asks,
                    web_url: rcfg.web_base(),
                });
            }
            Ok(StatusSnapshot {
                now: Store::now_ts(),
                repos,
                active_lanes,
                open_asks: all_asks,
                recent_events,
            })
        })
    }

    pub fn queue_list(&self, repo: Option<&str>, include_terminal: bool) -> Result<Vec<QueueEntry>> {
        self.with_store(|s| s.queue_list(repo, include_terminal))
    }

    pub fn queue_add(&self, repo: &str, issue: u64, actor: &str) -> Result<QueueEntry> {
        let _ = self.read_cfg()?.repo(repo)?;
        let (title, url) = match self.host(repo).and_then(|h| h.get_issue(issue)) {
            Ok(hi) => (Some(hi.title), Some(hi.url)),
            Err(_) => (None, None),
        };
        let entry = self.with_store(|s| s.queue_add(repo, issue, title.as_deref(), url.as_deref(), actor))?;
        self.kick(Some(repo), "issue queued");
        Ok(entry)
    }

    pub fn queue_remove(&self, repo: &str, issue: u64, actor: &str) -> Result<bool> {
        self.with_store(|s| s.queue_remove(repo, issue, actor))
    }

    pub fn queue_reorder(&self, repo: &str, order: &[u64], actor: &str) -> Result<()> {
        let _ = self.read_cfg()?.repo(repo)?;
        self.with_store(|s| s.queue_reorder(repo, order, actor))
    }

    pub fn queue_set_blockers(&self, repo: &str, issue: u64, blockers: &[u64], actor: &str) -> Result<()> {
        let _ = self.read_cfg()?.repo(repo)?;
        self.with_store(|s| s.queue_set_blockers(repo, issue, blockers, actor))
    }

    pub fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>> {
        self.lanes.list_lanes(repo)
    }

    pub fn read_lane_tail(&self, name: &str, lines: usize) -> Result<String> {
        self.lanes.read_lane(name, lines)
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
        let ask = self.with_store(|s| s.create_ask(repo, issue, kind, question, options, actor))?;
        if let (Ok(cfg_all), Ok(v)) = (self.read_cfg(), serde_json::to_value(&ask)) {
            webhook::dispatch(&cfg_all.webhook, "ask.opened", repo, &v);
        }
        Ok(ask)
    }

    pub fn list_asks(&self, repo: Option<&str>, open_only: bool) -> Result<Vec<AskRecord>> {
        self.with_store(|s| s.list_asks(repo, open_only))
    }

    pub fn answer_ask(&self, id: &str, choice: &str, actor: &str) -> Result<AskRecord> {
        let ask = self.with_store(|s| s.answer_ask(id, choice, actor))?;
        if let (Ok(cfg_all), Ok(v)) = (self.read_cfg(), serde_json::to_value(&ask)) {
            webhook::dispatch(&cfg_all.webhook, "ask.answered", &ask.repo, &v);
        }
        self.kick(Some(&ask.repo), "ask answered");
        Ok(ask)
    }

    pub fn recent_events(&self, repo: Option<&str>, limit: usize) -> Result<Vec<EventRecord>> {
        self.with_store(|s| s.recent_events(repo, limit))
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
        let queue_entries = self.with_store(|s| s.queue_list(repo, false))?;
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
        self.with_store(|store| {
            let now = Store::now_ts();
            let (merged_7d, merged_daily, done_today, avg_rounds_ev) = store.merged_stats(now)?;
            let asks = store.list_asks(None, true)?;
            let approval = asks.iter().filter(|a| a.kind == "approval").count();
            let owner = asks.iter().filter(|a| a.kind == "owner" || a.kind == "fleet").count();
            let entries = store.queue_list(None, false)?;
            let rate_limited = entries
                .iter()
                .filter(|e| {
                    e.waiting
                        .as_deref()
                        .is_some_and(|w| w.to_lowercase().contains("rate") || w.to_lowercase().contains("limit"))
                })
                .count();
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
            let _ =
                self.with_store(|s| s.queue_add(repo, issue.number, Some(&issue.title), Some(&issue.url), actor))?;
        }
        Ok(issue)
    }

    pub fn list_prs(&self, repo: &str, open_only: bool) -> Result<Vec<HostPr>> {
        self.host(repo)?.list_prs(open_only)
    }

    pub fn pr_diff(&self, repo: &str, pr_number: u64) -> Result<String> {
        self.host(repo)?.pr_diff(pr_number)
    }

    pub fn drive_now(&self, repo: Option<&str>, actor: &str) -> Result<Vec<DriveReport>> {
        // Held until return: a concurrent `drover drive` and daemon tick take turns instead of racing.
        let _drive_guard = self.drive_lock.as_deref().map(acquire_drive_lock).transpose()?;
        let cfg_all = self.read_cfg()?;
        let targets: Vec<String> = match repo {
            Some(r) => {
                let _ = cfg_all.repo(r)?;
                vec![r.to_string()]
            }
            None => cfg_all.repo.keys().cloned().collect(),
        };
        let live_lanes = self.lanes.list_lanes(None).unwrap_or_default();
        let mut active_heavy: usize = 0;
        let mut held_serial: HashSet<String> = HashSet::new();
        for lane in live_lanes.iter().filter(|l| l.is_live()) {
            if let Some(rname) = lane.repo.as_deref() {
                if let Some(rcfg) = cfg_all.repo.get(rname) {
                    if rcfg.heavy {
                        active_heavy += 1;
                    }
                    for lk in &rcfg.serial {
                        held_serial.insert(lk.clone());
                    }
                }
            }
        }
        let mut reports = Vec::new();
        for name in targets {
            let cfg = cfg_all.repo(&name)?;
            if cfg.paused {
                continue;
            }
            let mut effective_cfg = cfg.clone();
            let heavy_full = effective_cfg.heavy && active_heavy >= cfg_all.max_heavy;
            let serial_busy = effective_cfg.serial.iter().any(|lk| held_serial.contains(lk));
            if heavy_full || serial_busy {
                effective_cfg.max_in_flight = 0;
            }
            let host = self.host(&name)?;
            let rep = match self.with_store(|store| {
                drive_repo_with_context(
                    &name,
                    &effective_cfg,
                    store,
                    host.as_ref(),
                    self.lanes.as_ref(),
                    self.worktrees.as_ref(),
                    actor,
                    &cfg_all.host_tools,
                    cfg_all.policy_file.as_deref(),
                    cfg_all.default_account.as_deref(),
                )
            }) {
                Ok(rep) => rep,
                Err(err) => {
                    drop(self.append_event(
                        &name,
                        None,
                        "drive-error",
                        actor,
                        &serde_json::json!({ "error": format!("{err:#}") }),
                    ));
                    continue;
                }
            };
            let spawned = rep.actions.iter().any(|a| a.contains("spawned "));
            if spawned {
                if cfg.heavy {
                    active_heavy += 1;
                }
                for lk in &cfg.serial {
                    held_serial.insert(lk.clone());
                }
            }
            for act in &rep.actions {
                if act.contains("merged PR #") {
                    webhook::dispatch(
                        &cfg_all.webhook,
                        "pr.merged",
                        &name,
                        &serde_json::json!({ "summary": act }),
                    );
                } else if act.contains("escalated ask") {
                    webhook::dispatch(
                        &cfg_all.webhook,
                        "ask.opened",
                        &name,
                        &serde_json::json!({ "summary": act }),
                    );
                }
            }
            reports.push(rep);
        }
        Ok(reports)
    }

    pub fn create_agent_key(&self, name: &str) -> Result<String> {
        self.with_store(|s| s.create_agent_key(name))
    }

    pub fn verify_agent_key(&self, token: &str) -> Result<Option<String>> {
        self.with_store(|s| s.verify_agent_key(token))
    }

    pub fn list_agent_keys(&self) -> Result<Vec<AgentKeyInfo>> {
        self.with_store(Store::list_agent_keys)
    }

    pub fn revoke_agent_key(&self, name: &str) -> Result<bool> {
        self.with_store(|s| s.revoke_agent_key(name))
    }

    pub fn config_snapshot(&self) -> Result<Config> {
        self.read_cfg()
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
        self.with_store(|s| {
            let _ = s.append_event(repo, issue, kind, actor, data)?;
            Ok(())
        })
    }

    pub fn spawn_job_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo> {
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

    pub fn housekeep(&self, actor: &str) -> Result<crate::ops::HousekeepReport> {
        let cfg_all = self.read_cfg()?;
        self.with_store(|s| crate::ops::housekeep(&cfg_all, s, actor))
    }

    pub fn run_due_jobs(&self, force: bool, repo: Option<&str>, actor: &str) -> Result<Vec<crate::ops::JobRunReport>> {
        crate::ops::run_due_jobs(self, force, repo, actor)
    }
}

/// `<state_dir>/drive.lock`, next to the state database.
fn drive_lock_path(state_db: &std::path::Path) -> PathBuf {
    state_db
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("drive.lock"), |d| d.join("drive.lock"))
}

/// Blocks until this process holds the exclusive advisory lock on `path`; released when the file drops.
fn acquire_drive_lock(path: &std::path::Path) -> Result<std::fs::File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| anyhow!("open drive lock {}: {e}", path.display()))?;
    file.lock()
        .map_err(|e| anyhow!("lock drive lock {}: {e}", path.display()))?;
    Ok(file)
}

fn active_in_flight_cap(cfg: &Config) -> usize {
    cfg.repo.values().filter(|r| !r.paused).map(|r| r.max_in_flight).sum()
}
