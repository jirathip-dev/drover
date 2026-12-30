use super::DroverService;
use crate::config::{Config, RepoConfig};
use crate::db::{Store, StoreAccess};
use crate::host::RepoHost;
use crate::model::{AskRecord, HostIssue, QueueEntry};
use crate::schedule::Schedule;
use crate::service_api::ServiceApi;
use crate::{mirror_watch::intake, outbound};
use anyhow::{ensure, Context, Result};
use drover_mirrors::mirror_sync::MirrorSyncResult;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

impl ServiceApi for DroverService {
    fn with_store<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R> {
        Self::with_store(self, f)
    }

    fn with_read_store<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R> {
        Self::with_read_store(self, f)
    }

    fn store_access(&self) -> StoreAccess<'_> {
        Self::store_access(self)
    }

    fn read_cfg(&self) -> Result<Arc<Config>> {
        Self::read_cfg(self)
    }

    fn scheduling_snapshot(&self) -> Result<(Arc<Config>, Arc<Schedule>)> {
        Self::scheduling_snapshot(self)
    }

    fn host(&self, repo: &str) -> Result<Arc<dyn RepoHost>> {
        Self::host(self, repo)
    }

    fn append_event(&self, repo: &str, issue: Option<u64>, kind: &str, actor: &str, data: &Value) -> Result<()> {
        Self::append_event(self, repo, issue, kind, actor, data)
    }

    fn list_issues(&self, repo: &str, open_only: bool) -> Result<Vec<HostIssue>> {
        Self::list_issues(self, repo, open_only)
    }

    fn create_issue(
        &self,
        repo: &str,
        title: &str,
        body: &str,
        labels: &[String],
        enqueue: bool,
        actor: &str,
    ) -> Result<HostIssue> {
        Self::file_issue(self, repo, title, body, labels, enqueue, actor)
    }

    fn queue_add(&self, repo: &str, issue: u64, actor: &str) -> Result<QueueEntry> {
        Self::queue_add(self, repo, issue, actor)
    }

    fn queue_add_front_known(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        labels: &[String],
        actor: &str,
    ) -> Result<QueueEntry> {
        Self::queue_add_front_known(self, repo, issue, title, issue_url, labels, actor)
    }

    fn create_ask(
        &self,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        question: &str,
        options: &[String],
        actor: &str,
    ) -> Result<AskRecord> {
        Self::create_ask(self, repo, issue, kind, question, options, actor)
    }

    fn create_ask_with_state(
        &self,
        repo: &str,
        kind: &str,
        question: &str,
        options: &[String],
        actor: &str,
        state_kind: &str,
        state: impl FnOnce(&str) -> Value,
    ) -> Result<AskRecord> {
        Self::create_ask_with_state(self, repo, kind, question, options, actor, state_kind, state)
    }

    fn answer_ask(&self, id: &str, choice: &str, actor: &str) -> Result<AskRecord> {
        Self::answer_ask(self, id, choice, actor)
    }

    fn announce_ask(&self, ask: &AskRecord) {
        Self::announce_ask(self, ask);
    }

    fn kick(&self, repo: Option<&str>, reason: &str) {
        Self::kick(self, repo, reason);
    }

    fn stopping(&self) -> bool {
        Self::stopping(self)
    }

    fn prepare_job_worktree(&self, repo: &str, cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        Self::prepare_job_worktree(self, repo, cfg, job)
    }
}

impl DroverService {
    pub fn sync_mirrors(&self, repo: Option<&str>, actor: &str) -> Result<Vec<MirrorSyncResult>> {
        let synced = drover_mirrors::mirror_sync::sync_mirrors(self, repo, actor);
        self.announce_needs_you();
        synced
    }

    /// Fails when only the owner may answer ask `id`, as for issues from the GitHub mirror.
    pub fn check_agent_may_answer(&self, id: &str) -> Result<()> {
        intake::check_agent_may_answer(self, id)?;
        if std::env::var_os("DROVER_MANAGED_LANE").is_some() {
            self.with_read_store(|s| crate::ratchet::lower_counts::check_lane_may_answer(s, id))?;
        }
        Ok(())
    }

    /// Fails unless ask `id` is of one of the `kinds` a key may answer.
    pub fn check_ask_kind(&self, id: &str, kinds: &[String]) -> Result<()> {
        let ask = self.with_read_store(|s| s.get_ask(id))?;
        let kind = ask.map(|a| a.kind).with_context(|| format!("ask `{id}` not found"))?;
        ensure!(
            kinds.contains(&kind),
            "ask `{id}` is refused: this agent key may answer only {}, not `{kind}`",
            kinds.join(", ")
        );
        Ok(())
    }

    pub fn deliver_outbound_ci(&self) -> Result<()> {
        outbound::deliver(self)
    }

    pub fn mirror_check(&self, repo: &str, head: &str, base: &str, body: &Path) -> Result<()> {
        outbound::check_snapshot(self, repo, head, base, body)
    }
}
