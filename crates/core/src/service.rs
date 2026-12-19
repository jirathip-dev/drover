use crate::config::{Config, RepoConfig};
use crate::db::Store;
use crate::drive::{drive_repo, DriveReport, GitWorktreeManager, WorktreeManager};
use crate::flow::effective_in_flight_cap;
use crate::host::{build_host, RepoHost};
use crate::model::{
    AgentKeyInfo, AskRecord, EventRecord, HostIssue, HostPr, LaneInfo, QueueEntry, RepoStatus,
    StatusSnapshot,
};
use crate::shed::{LaneRunner, ShedRunner};
use crate::webhook;
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub type HostFactory = Arc<dyn Fn(&RepoConfig) -> Result<Box<dyn RepoHost>> + Send + Sync>;

/// Single shared service facade powering CLI, HTTP `/api/v1`, and MCP tools identically.
pub struct DroverService {
    pub config: Config,
    store: Mutex<Store>,
    lanes: Arc<dyn LaneRunner>,
    worktrees: Arc<dyn WorktreeManager>,
    host_factory: HostFactory,
    cached_hosts: Mutex<HashMap<String, Arc<dyn RepoHost>>>,
}

impl DroverService {
    pub fn open(config: Config) -> Result<Self> {
        let store = Store::open(&config.state_db)?;
        let lanes: Arc<dyn LaneRunner> = Arc::new(ShedRunner::new(config.shed_socket.clone()));
        let worktrees: Arc<dyn WorktreeManager> = Arc::new(GitWorktreeManager {
            work_dir: config.work_dir.clone(),
        });
        let host_factory: HostFactory = Arc::new(build_host);
        Ok(Self {
            config,
            store: Mutex::new(store),
            lanes,
            worktrees,
            host_factory,
            cached_hosts: Mutex::new(HashMap::new()),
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
            config,
            store: Mutex::new(store),
            lanes,
            worktrees,
            host_factory,
            cached_hosts: Mutex::new(HashMap::new()),
        }
    }

    fn with_store<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R> {
        let guard = self
            .store
            .lock()
            .map_err(|_| anyhow!("store lock poisoned"))?;
        f(&guard)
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
        let cfg = self.config.repo(repo_name)?;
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
            for (name, rcfg) in &self.config.repo {
                let entries = store.queue_list(Some(name), false)?;
                let (effective_cap, recovery_active) = effective_in_flight_cap(
                    rcfg.max_in_flight,
                    rcfg.auto_recovery,
                    rcfg.paused,
                    &entries,
                );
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
        let _ = self.config.repo(repo)?;
        let (title, url) = match self.host(repo).and_then(|h| h.get_issue(issue)) {
            Ok(hi) => (Some(hi.title), Some(hi.url)),
            Err(_) => (None, None),
        };
        self.with_store(|s| s.queue_add(repo, issue, title.as_deref(), url.as_deref(), actor))
    }

    pub fn queue_remove(&self, repo: &str, issue: u64, actor: &str) -> Result<bool> {
        self.with_store(|s| s.queue_remove(repo, issue, actor))
    }

    pub fn queue_reorder(&self, repo: &str, order: &[u64], actor: &str) -> Result<()> {
        let _ = self.config.repo(repo)?;
        self.with_store(|s| s.queue_reorder(repo, order, actor))
    }

    pub fn queue_set_blockers(
        &self,
        repo: &str,
        issue: u64,
        blockers: &[u64],
        actor: &str,
    ) -> Result<()> {
        let _ = self.config.repo(repo)?;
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
        if let Ok(v) = serde_json::to_value(&ask) {
            webhook::dispatch(&self.config.webhook, "ask.opened", repo, v);
        }
        Ok(ask)
    }

    pub fn list_asks(&self, repo: Option<&str>, open_only: bool) -> Result<Vec<AskRecord>> {
        self.with_store(|s| s.list_asks(repo, open_only))
    }

    pub fn answer_ask(&self, id: &str, choice: &str, actor: &str) -> Result<AskRecord> {
        let ask = self.with_store(|s| s.answer_ask(id, choice, actor))?;
        if let Ok(v) = serde_json::to_value(&ask) {
            webhook::dispatch(&self.config.webhook, "ask.answered", &ask.repo, v);
        }
        Ok(ask)
    }

    pub fn recent_events(&self, repo: Option<&str>, limit: usize) -> Result<Vec<EventRecord>> {
        self.with_store(|s| s.recent_events(repo, limit))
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
                s.queue_add(repo, issue.number, Some(&issue.title), Some(&issue.url), actor)
            })?;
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
        let targets: Vec<String> = match repo {
            Some(r) => {
                let _ = self.config.repo(r)?;
                vec![r.to_string()]
            }
            None => self.config.repo.keys().cloned().collect(),
        };
        let mut reports = Vec::new();
        for name in targets {
            let cfg = self.config.repo(&name)?;
            let host = self.host(&name)?;
            let rep = self.with_store(|store| {
                drive_repo(
                    &name,
                    cfg,
                    store,
                    host.as_ref(),
                    self.lanes.as_ref(),
                    self.worktrees.as_ref(),
                    actor,
                )
            })?;
            for act in &rep.actions {
                if act.contains("merged PR #") {
                    webhook::dispatch(&self.config.webhook, "pr.merged", &name, serde_json::json!({ "summary": act }));
                } else if act.contains("escalated ask") {
                    webhook::dispatch(&self.config.webhook, "ask.opened", &name, serde_json::json!({ "summary": act }));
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
}
