use crate::db::{Store, StoreAccess};
use anyhow::Result;
use drover_base::config::{Config, RepoConfig};
use drover_base::host::RepoHost;
use drover_base::model::{AskRecord, HostIssue, QueueEntry};
use drover_base::schedule::Schedule;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

/// What the ratchet jobs, the setup scan and the mirrors ask of Drover's service.
pub trait ServiceApi {
    fn with_store<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R>;
    fn with_read_store<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R>;
    fn store_access(&self) -> StoreAccess<'_>;
    fn read_cfg(&self) -> Result<Arc<Config>>;
    fn scheduling_snapshot(&self) -> Result<(Arc<Config>, Arc<Schedule>)>;
    fn host(&self, repo: &str) -> Result<Arc<dyn RepoHost>>;
    fn append_event(&self, repo: &str, issue: Option<u64>, kind: &str, actor: &str, data: &Value) -> Result<()>;
    fn list_issues(&self, repo: &str, open_only: bool) -> Result<Vec<HostIssue>>;
    fn create_issue(
        &self,
        repo: &str,
        title: &str,
        body: &str,
        labels: &[String],
        enqueue: bool,
        actor: &str,
    ) -> Result<HostIssue>;
    fn queue_add(&self, repo: &str, issue: u64, actor: &str) -> Result<QueueEntry>;
    fn queue_add_front_known(
        &self,
        repo: &str,
        issue: u64,
        title: Option<&str>,
        issue_url: Option<&str>,
        labels: &[String],
        actor: &str,
    ) -> Result<QueueEntry>;
    fn create_ask(
        &self,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        question: &str,
        options: &[String],
        actor: &str,
    ) -> Result<AskRecord>;
    fn create_ask_with_state(
        &self,
        repo: &str,
        kind: &str,
        question: &str,
        options: &[String],
        actor: &str,
        state_kind: &str,
        state: impl FnOnce(&str) -> Value,
    ) -> Result<AskRecord>;
    fn answer_ask(&self, id: &str, choice: &str, actor: &str) -> Result<AskRecord>;
    fn announce_ask(&self, ask: &AskRecord);
    fn kick(&self, repo: Option<&str>, reason: &str);
    fn stopping(&self) -> bool;
    fn prepare_job_worktree(&self, repo: &str, cfg: &RepoConfig, job: &str) -> Result<PathBuf>;

    fn with_store_ro<R>(&self, f: impl FnOnce(&Store) -> R) -> Result<R> {
        self.with_store(|s| Ok(f(s)))
    }

    fn config_snapshot(&self) -> Result<Config> {
        Ok((*self.read_cfg()?).clone())
    }
}
