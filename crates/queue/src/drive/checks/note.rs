use super::{Check, RUNNING};
use crate::check_runner::{digest, Runner};
use crate::config::runners::RunnerName;
use crate::config::{Config, RepoConfig};
use crate::db::{Store, StoreAccess};
use crate::host::RepoHost;
use crate::model::{HostPr, IssueStage};
use crate::process::running::Running;
use crate::process::{Left, Limit};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// The place on disk of a check that outlives this Drover, and when the check began if it was taken back from an earlier one.
#[derive(Default)]
pub struct Kept {
    pub(super) run: RefCell<Option<Running>>,
    pub(super) since: Option<i64>,
}

impl Kept {
    pub(super) fn is_taken(&self) -> bool {
        self.since.is_some()
    }

    pub(super) fn record(&self) -> Result<Option<String>> {
        let run = self.run.borrow();
        let run = run.as_ref().filter(|_| self.is_taken());
        run.map_or(Ok(None), Running::recorded)
    }

    pub(super) fn forget(&self) {
        drop(self.run.take());
    }

    pub(super) fn leave(&self) {
        if let Some(run) = self.run.take() {
            run.leave();
        }
    }

    pub(super) fn finish(
        &self,
        limit: Option<Duration>,
        stop: Option<&dyn Fn() -> bool>,
        leave: &dyn Fn() -> bool,
    ) -> Result<Option<(bool, String)>> {
        if !self.is_taken() {
            return Ok(None);
        }
        let limit = limit.map_or(Duration::MAX.into(), Limit::from);
        let wait = |run: &Running| run.finish(limit, stop.unwrap_or(&|| false), leave);
        let ended = self.run.borrow().as_ref().map(wait).context("the check has no place")?;
        if ended.as_ref().is_err_and(anyhow::Error::is::<Left>) {
            self.leave();
        }
        let out = ended?;
        Ok(Some((out.status.success(), crate::worktree::output_tail(&out))))
    }
}

#[derive(Serialize, Deserialize)]
struct Note {
    repo: String,
    issue: u64,
    pr: u64,
    round: u32,
    head: String,
    branch: String,
    cwd: PathBuf,
    body: String,
    refused: Vec<String>,
    command: String,
    overflow: bool,
    retry: bool,
    since: i64,
    settings: String,
}

fn settings(cfg: &RepoConfig) -> String {
    digest(&json!([cfg.check_cmd, cfg.integration, cfg.env]).to_string())
}

impl Note {
    fn is_of(&self, now: &HostPr, cfg: &RepoConfig) -> bool {
        now.state.eq_ignore_ascii_case("open")
            && now.head_sha == self.head
            && now.base_branch == cfg.integration
            && now.body == self.body
    }
}

impl Check {
    pub(super) fn note(&self, cfg: &RepoConfig) -> Result<String> {
        Ok(serde_json::to_string(&Note {
            repo: self.entry.repo.clone(),
            issue: self.entry.issue,
            pr: self.pr,
            round: self.entry.round,
            head: self.head.clone(),
            branch: self.branch.clone(),
            cwd: self.cwd.clone(),
            body: self.body.clone(),
            refused: self.refused.clone(),
            command: self.command.clone(),
            overflow: self.overflow,
            retry: self.retry,
            since: Store::now_ts(),
            settings: settings(cfg),
        })?)
    }

    /// The check that an earlier Drover wrote down as `note`, if the queue still waits for it and its PR did not change. A host that does not answer is no reason to end it.
    pub fn from_note(
        note: &str,
        cfg: &Config,
        store: StoreAccess<'_>,
        host: impl FnOnce(&str) -> Result<Arc<dyn RepoHost>>,
    ) -> Option<Self> {
        let note: Note = serde_json::from_str(note).ok()?;
        let repo = cfg.repo(&note.repo).ok()?;
        let entry = store.with(|s| s.queue_get(&note.repo, note.issue)).ok()??;
        let waits = entry.stage == IssueStage::Checking
            && entry.waiting.as_deref() == Some(RUNNING)
            && entry.lane.is_none()
            && entry.round == note.round
            && entry.pr_number == Some(note.pr)
            && entry.head_sha.as_ref() == Some(&note.head);
        if !waits || settings(repo) != note.settings {
            return None;
        }
        let now = host(&note.repo).and_then(|host| host.get_pr_fresh(note.pr));
        if now.is_ok_and(|now| !note.is_of(&now, repo)) {
            return None;
        }
        let name = RunnerName::Local;
        let settings = cfg.check_runner.get(&name).cloned().unwrap_or_default();
        Some(Self {
            entry,
            pr: note.pr,
            head: note.head,
            branch: note.branch,
            cwd: note.cwd,
            body: note.body,
            refused: note.refused,
            command: note.command,
            overflow: note.overflow,
            retry: note.retry,
            runner: Runner { name, settings },
            kept: Kept {
                run: RefCell::default(),
                since: Some(note.since),
            },
        })
    }

    pub fn is_taken_back(&self) -> bool {
        self.kept.is_taken()
    }

    #[must_use]
    pub fn goes_on(mut self, run: Running) -> Self {
        self.kept.run = RefCell::new(Some(run));
        self
    }
}
