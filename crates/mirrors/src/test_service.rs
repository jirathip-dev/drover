use crate::config::{Config, RepoConfig};
use crate::db::{Store, StoreAccess};
use crate::host::RepoHost;
use crate::model::{AskRecord, HostIssue, QueueEntry};
use crate::service_api::ServiceApi;
use anyhow::{anyhow, bail, Result};
use drover_base::schedule::Schedule;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

pub(crate) struct TestService {
    store: Mutex<Store>,
    config: RwLock<Arc<Config>>,
    schedule: Arc<Schedule>,
}

impl TestService {
    pub(crate) fn open(config: Config) -> Result<Self> {
        let store = if config.state_db.as_os_str() == ":memory:" {
            Store::open_memory()?
        } else {
            Store::open(&config.state_db)?
        };
        Ok(Self {
            store: Mutex::new(store),
            config: RwLock::new(Arc::new(config)),
            schedule: Arc::default(),
        })
    }

    pub(crate) fn replace_config(&self, config: Config) -> Result<()> {
        *self.config.write().map_err(|_| anyhow!("config lock poisoned"))? = Arc::new(config);
        Ok(())
    }
}

impl ServiceApi for TestService {
    fn with_store<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R> {
        f(&*self.store.lock().map_err(|_| anyhow!("store lock poisoned"))?)
    }
    fn with_read_store<R>(&self, f: impl FnOnce(&Store) -> Result<R>) -> Result<R> {
        self.with_store(f)
    }
    fn store_access(&self) -> StoreAccess<'_> {
        StoreAccess::Locked(&self.store)
    }
    fn read_cfg(&self) -> Result<Arc<Config>> {
        Ok(Arc::clone(
            &*self.config.read().map_err(|_| anyhow!("config lock poisoned"))?,
        ))
    }
    fn scheduling_snapshot(&self) -> Result<(Arc<Config>, Arc<Schedule>)> {
        Ok((self.read_cfg()?, Arc::clone(&self.schedule)))
    }
    fn append_event(&self, repo: &str, issue: Option<u64>, kind: &str, actor: &str, data: &Value) -> Result<()> {
        self.with_store(|s| s.append_event(repo, issue, kind, actor, data).map(drop))
    }
    fn host(&self, _: &str) -> Result<Arc<dyn RepoHost>> {
        bail!("not an outbound call")
    }
    fn list_issues(&self, _: &str, _: bool) -> Result<Vec<HostIssue>> {
        bail!("not an outbound call")
    }
    fn create_issue(&self, _: &str, _: &str, _: &str, _: &[String], _: bool, _: &str) -> Result<HostIssue> {
        bail!("not an outbound call")
    }
    fn queue_add(&self, _: &str, _: u64, _: &str) -> Result<QueueEntry> {
        bail!("not an outbound call")
    }
    fn queue_add_front_known(
        &self,
        _: &str,
        _: u64,
        _: Option<&str>,
        _: Option<&str>,
        _: &[String],
        _: &str,
    ) -> Result<QueueEntry> {
        bail!("not an outbound call")
    }
    fn create_ask(&self, _: &str, _: Option<u64>, _: &str, _: &str, _: &[String], _: &str) -> Result<AskRecord> {
        bail!("not an outbound call")
    }
    fn create_ask_with_state(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &[String],
        _: &str,
        _: &str,
        _: impl FnOnce(&str) -> Value,
    ) -> Result<AskRecord> {
        bail!("not an outbound call")
    }
    fn answer_ask(&self, id: &str, choice: &str, actor: &str) -> Result<AskRecord> {
        self.with_store(|s| s.answer_ask(id, choice, actor))
    }
    fn announce_ask(&self, _: &AskRecord) {}
    fn kick(&self, _: Option<&str>, _: &str) {}
    fn stopping(&self) -> bool {
        false
    }
    fn prepare_job_worktree(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        bail!("not an outbound call")
    }
}
