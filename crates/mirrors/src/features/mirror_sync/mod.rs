mod ask;
mod health;
mod remote;

use crate::config::{MirrorConfig, ProviderKind, RepoConfig};
use crate::db::outbound::MirrorTip;
use crate::db::Store;
use crate::git::resolve_mirror_branches;
use crate::host::may_have_arrived;
use crate::outbound::confirm_tip;
use crate::records::mirror::{mirror_address, MirrorPush, OpenPush, PushReason, FAILED, PUSHED};
use crate::records::needs_you::PushFailure;
use crate::service_api::ServiceApi;
use anyhow::Result;
use ask::settle_asks;
pub use health::{mirror_health, MirrorHealth, MirrorState};
use remote::{is_bare_repo, Anvil, Remote};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const DAEMON: &str = "daemon";
const MAY_STILL_RUN: &str = "an earlier push of this branch may still be running, so no second one was started";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorSyncResult {
    pub repo: String,
    pub remote_url: String,
    pub branch: String,
    pub ok: bool,
    /// The pushed commit, or why nothing was confirmed: a fixed text, or what is wrong with a file of private names.
    pub detail: String,
}

/// Push configured mirrors for one or all attached Anvil repos (with leak check), then open or close the owner asks about failing ones. The `daemon` skips a commit the leak scan refused.
pub fn sync_mirrors(svc: &impl ServiceApi, repo: Option<&str>, actor: &str) -> Result<Vec<MirrorSyncResult>> {
    sync_with(svc, &Anvil, repo, actor)
}

fn sync_with(
    svc: &impl ServiceApi,
    remote: &dyn Remote,
    repo: Option<&str>,
    actor: &str,
) -> Result<Vec<MirrorSyncResult>> {
    let (cfg_all, schedule) = svc.scheduling_snapshot()?;
    let targets = schedule.mirror_sync.targets(&cfg_all, repo, |cfg| {
        !cfg.mirror.is_empty() && cfg.provider == ProviderKind::Anvil
    })?;
    let mut results = Vec::new();
    for name in targets.into_iter().take_while(|_| !svc.stopping()) {
        results.extend(sync_repo(svc, remote, &name, cfg_all.repo(&name)?, actor)?);
    }
    for name in cfg_all.target_repos(repo)?.into_iter().take_while(|_| !svc.stopping()) {
        settle_asks(svc, &name, cfg_all.repo(&name)?)?;
    }
    Ok(results)
}

fn sync_repo(
    svc: &impl ServiceApi,
    remote: &dyn Remote,
    repo: &str,
    cfg: &RepoConfig,
    actor: &str,
) -> Result<Vec<MirrorSyncResult>> {
    let mut results = Vec::new();
    let unreadable = cfg.batch_mirrors && !is_bare_repo(cfg);
    for mirror in &cfg.mirror {
        for branch in resolve_mirror_branches(cfg, &mirror.branch) {
            let line = Line {
                svc,
                remote,
                repo,
                cfg,
                mirror,
                branch: &branch,
                actor,
            };
            let done = if unreadable {
                line.source_unreadable().map(Some)
            } else {
                line.sync()
            };
            let Some(Outcome { ok, detail }) = done? else {
                continue;
            };
            results.push(MirrorSyncResult {
                repo: repo.to_string(),
                remote_url: mirror_address(&mirror.remote_url),
                branch,
                ok,
                detail,
            });
        }
    }
    Ok(results)
}

struct Outcome {
    ok: bool,
    detail: String,
}

impl Outcome {
    fn waiting() -> Self {
        Self {
            ok: false,
            detail: MAY_STILL_RUN.into(),
        }
    }
}

struct Line<'a, S> {
    svc: &'a S,
    remote: &'a dyn Remote,
    repo: &'a str,
    cfg: &'a RepoConfig,
    mirror: &'a MirrorConfig,
    branch: &'a str,
    actor: &'a str,
}

impl<S: ServiceApi> Line<'_, S> {
    fn push_of<'s>(&'s self, sha: &'s str) -> MirrorPush<'s> {
        MirrorPush {
            repo: self.repo,
            remote: &self.mirror.remote_url,
            branch: self.branch,
            sha,
            leak_check: self.mirror.leak_check,
        }
    }

    fn done(&self, sha: &str, data: &Value) -> Result<Outcome> {
        self.svc.append_event(self.repo, None, PUSHED, self.actor, data)?;
        Ok(Outcome {
            ok: true,
            detail: sha.to_string(),
        })
    }

    fn failed(&self, reason: PushReason, data: &Value) -> Result<Outcome> {
        self.svc.append_event(self.repo, None, FAILED, self.actor, data)?;
        Ok(Outcome {
            ok: false,
            detail: reason.to_string(),
        })
    }

    fn source_unreadable(&self) -> Result<Outcome> {
        self.failed(PushReason::SourceUnreadable, &self.push_of("").source_failed())
    }

    fn failures(&self) -> Result<Vec<PushFailure>> {
        self.svc
            .with_read_store(|s| s.mirror_failures(self.repo, &self.mirror.remote_url, self.branch))
    }

    fn is_current(&self, head: &str) -> Result<bool> {
        let tip = MirrorTip {
            repo: self.repo,
            remote: &self.mirror.remote_url,
            branch: self.branch,
            require_scan: self.cfg.outbound_ci.as_ref().is_some_and(|r| r.enabled) && self.mirror.leak_check,
        };
        let receipt = self.svc.with_read_store(|s| s.last_mirror_tip(&tip, Store::now_ts()))?;
        Ok(receipt.as_deref() == Some(head) && self.failures()?.is_empty())
    }

    fn sync(&self) -> Result<Option<Outcome>> {
        let head = match self.remote.head(self.cfg, self.branch) {
            Ok(Some(head)) => head,
            Ok(None) => return Ok(None),
            Err(_) => return self.source_unreadable().map(Some),
        };
        if self.is_current(&head)? {
            return Ok(None);
        }
        let mut found = None;
        let open = |s: &Store| s.open_mirror_push(self.repo, &self.mirror.remote_url, self.branch);
        if let Some(open) = self.svc.with_read_store(open)? {
            if open.is_active(Store::now_ts()) {
                return Ok(Some(Outcome::waiting()));
            }
            found = self.look_for(&open)?;
            if found.is_some() && self.is_current(&head)? {
                return Ok(found);
            }
        }
        if self.actor == DAEMON && self.mirror.leak_check && self.was_refused(&head)? {
            return Ok(found);
        }
        self.push(&head).map(Some)
    }

    fn look_for(&self, open: &OpenPush) -> Result<Option<Outcome>> {
        if !self.tip().is_ok_and(|tip| tip.as_ref() == Some(&open.sha)) {
            return Ok(None);
        }
        let push = self.push_of(&open.sha);
        let seen = self.svc.with_store(|s| s.mirror_push_seen(&push, open, self.actor))?;
        Ok(seen.then(|| Outcome {
            ok: true,
            detail: open.sha.clone(),
        }))
    }

    fn was_refused(&self, head: &str) -> Result<bool> {
        Ok(self
            .failures()?
            .iter()
            .any(|f| f.is_leak_refusal() && f.sha.as_deref() == Some(head)))
    }

    fn tip(&self) -> Result<Option<String>> {
        self.remote.tip(self.cfg, &self.mirror.remote_url, self.branch)
    }

    fn push(&self, head: &str) -> Result<Outcome> {
        let push = self.push_of(head);
        if let Err(why) = self.cfg.all_private_names() {
            let detail = format!("{why:#}");
            self.failed(PushReason::NamesUnknown, &push.names_unknown(&detail))?;
            return Ok(Outcome { ok: false, detail });
        }
        let begin = |s: &Store| s.begin_mirror_push(&push, self.actor, Store::now_ts());
        let Some(started) = self.svc.with_store(begin)? else {
            return Ok(Outcome::waiting());
        };
        match self.remote.push(self.cfg, &push) {
            Ok(sha) if confirm_tip(head, &sha).is_ok() => self.done(head, &started.pushed()),
            Err(err) if !may_have_arrived(&err) => {
                let reason = PushReason::of_answer(&format!("{err:#}"));
                self.failed(reason, &started.failed(reason))
            }
            _ => match self.tip() {
                Ok(Some(tip)) if tip == head => self.done(head, &started.seen()),
                read => self.failed(PushReason::NoAnswer, &started.unanswered(read.is_ok())),
            },
        }
    }
}

#[cfg(test)]
mod tests;
