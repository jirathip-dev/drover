use super::{Check, Ran, Reservation, Watch};
use crate::config::RepoConfig;
use crate::db::{Store, StoreAccess};
use crate::drive::slot::Slot;
use crate::drive::WorktreeManager;
use anyhow::Result;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

pub const STARTED: &str = "checks-started";
pub const TAKEN_BACK: &str = "checks-taken-back";

impl Check {
    /// The data of the `checks-started` event: the runner that has the check, and why others are left out for this commit.
    pub fn started(&self) -> serde_json::Value {
        let now = Store::now_ts();
        let skips = self.entry.workflow.runner_skips.iter();
        let skips = skips.filter(|s| s.counts(&self.head, now));
        let skipped: Vec<_> = skips.map(|s| json!({"runner": s.runner, "why": s.why})).collect();
        json!({"pr": self.pr, "head_sha": self.head, "runner": self.runner.name, "skipped": skipped})
    }

    pub(in crate::drive) fn run_inline(
        &self,
        slots: Option<&Arc<Slot>>,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        actor: &str,
    ) -> Result<Ran> {
        let held = slots
            .map(|s| s.claim(Reservation::new(self, cfg), self.runner.settings.slots()))
            .transpose()?;
        let (repo, issue) = (&self.entry.repo, self.entry.issue);
        store.with(|s| s.append_event(repo, Some(issue), STARTED, actor, &self.started()))?;
        let stop = || slots.is_some_and(|s| s.stopping());
        let watch = held.as_ref().map_or(
            Watch {
                slot: None,
                stop: &stop,
                outdated: None,
            },
            |held| held.watch(&stop, None),
        );
        self.run(cfg, store, worktrees, actor, Duration::ZERO, &watch)
    }
}
