mod publish;
mod settle;
mod start;

use super::lane_push::has_leak;
use super::{update_wait_heavy_bypasses, HeavyTickTracker, LaneCtx};
use crate::cloud::close::tell_left;
use crate::cloud::runs::{CloudRuns, Seen};
use crate::cloud::{self, Miss};
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, Store};
use crate::flow::FlowAction;
use crate::git_push::fix_git::FixGit;
use crate::git_push::run_folder::{clone_dir, RunFolder};
use crate::heavy::HEAVY_WAIT;
use crate::host::RepoHost;
use crate::model::cloud::run::{run_of, CloudRun, Step};
use crate::model::report::DriveReport;
use crate::model::{AskRecord, HostPr, IssueStage, LaneInfo, QueueEntry};
use crate::records::cloud::LEFT_NOTE;
use crate::worktree::manager::WorktreeManager;
use anyhow::{anyhow, Error, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

pub(super) use start::{Away, Try};

const TRAVELS: [&str; 3] = ["checks failed", "review failed", "verify failed"];

enum Halt {
    Wait { what: String, why: String },
    Broken(Error),
}

type Go<T = ()> = std::result::Result<T, Halt>;

impl From<Error> for Halt {
    fn from(err: Error) -> Self {
        Self::Broken(err)
    }
}

trait OrWait<T> {
    fn or_wait(self, what: &str) -> Go<T>;
}

impl<T> OrWait<T> for Result<T> {
    fn or_wait(self, what: &str) -> Go<T> {
        self.map_err(|err| Halt::Wait {
            what: what.into(),
            why: format!("{err:#}"),
        })
    }
}

pub(super) struct CloudFixes<'a> {
    ctx: &'a LaneCtx<'a>,
    host: &'a dyn RepoHost,
    runs: &'a dyn CloudRuns,
    work_dir: &'a Path,
    actor: &'a str,
}

pub(super) struct Told<'a> {
    pub report: &'a mut DriveReport,
    pub asks: &'a mut Vec<AskRecord>,
    /// The PRs that got new commits, and their new heads.
    pub pushed: Vec<(u64, String)>,
}

impl CloudFixes<'_> {
    fn clone_dir(&self) -> PathBuf {
        clone_dir(self.work_dir, self.ctx.repo_name)
    }

    fn folder<'b>(&'b self, clone: &'b Path, run: &'b CloudRun) -> RunFolder<'b> {
        let cfg = self.ctx.cfg;
        let git = FixGit { cfg, clone };
        RunFolder { git, run }
    }

    fn say(&self, issue: u64, report: &mut DriveReport, what: &str) {
        let line = format!("{}#{issue}: {what}", self.ctx.repo_name);
        report.actions.push(self.ctx.cfg.scrub(&line));
    }

    fn save(&self, run: &CloudRun) -> Result<()> {
        self.ctx.store.with(|s| s.save_cloud_run(run))
    }

    fn hears(&self, run: &mut CloudRun, seen: Option<Seen>, then: impl FnOnce(&mut CloudRun)) -> Result<()> {
        let (before, is_lost) = (run.clone(), seen.is_none());
        if let Some(seen) = seen {
            run.seen = true;
            run.reported(seen.end);
            run.told = seen.told.map(|told| self.ctx.cfg.scrub(&told)).or(run.told.take());
            run.machine = Some(seen.machine)
                .filter(|name| !name.is_empty())
                .or(run.machine.take());
        }
        then(run);
        if is_lost {
            run.is_lost();
        }
        if *run != before {
            self.save(run)?;
        }
        drop(self.pin(run));
        Ok(())
    }

    fn pin(&self, run: &mut CloudRun) -> Go {
        let (clone, before) = (self.clone_dir(), run.clone());
        let named: Vec<&str> = run.named.iter().map(String::as_str).collect();
        let pinned = self.folder(&clone, run).pin(&named);
        let (tip, pins) = pinned.or_wait("Git does not keep the commits of a cloud fix")?;
        if run.step < Step::Noted || run.tip.is_none() {
            run.tip = tip;
        }
        run.pins = pins;
        if *run != before {
            self.save(run)?;
        }
        Ok(())
    }

    fn remove(&self, run: &mut CloudRun) -> Go {
        let what = format!("Shed has not removed cloud lane {} yet", run.lane);
        let seen = self.runs.remove(&run.lane).or_wait(&what)?;
        Ok(self.hears(run, seen, |run| run.removed = true)?)
    }

    pub(super) fn close_late(&self, lanes: &[LaneInfo], report: &mut DriveReport) -> Result<()> {
        for lane in lanes.iter().filter(|l| l.cloud && run_of(&l.name).is_some()) {
            if !self.ctx.store.with(|s| s.cloud_fix_is_over(&lane.name))? {
                continue;
            }
            let is_ours = self.runs.stop(&lane.name).is_ok_and(|seen| seen.is_some());
            if !is_ours || self.runs.remove(&lane.name).is_err() {
                continue;
            }
            let (repo, data) = (self.ctx.repo_name, json!({"lane": lane.name, "note": null}));
            self.ctx
                .store
                .with(|s| s.append_event(repo, lane.issue, "cloud-late-closed", self.actor, &data))?;
            let what = format!(
                "closed cloud lane {}, which came up after Drover gave up its start",
                lane.name
            );
            self.say(lane.issue.unwrap_or_default(), report, &what);
        }
        Ok(())
    }

    fn watch_machine(&self, run: &mut CloudRun, report: &mut DriveReport) -> Result<()> {
        let up = !run.machine_is_gone();
        if up == run.machine_told {
            return Ok(());
        }
        run.machine_told = up;
        if !up {
            return self.save(run);
        }
        let mins = run.ask.as_ref().map(|ask| ask.ttl_mins);
        let data = json!({"lane": run.lane, "machine": run.machine, "vm_ttl_mins": mins, "told": run.told});
        self.ctx.store.with(|s| {
            s.in_immediate_tx(|s| {
                s.append_event(&run.repo, Some(run.issue), "cloud-machine-up", self.actor, &data)?;
                s.save_cloud_run(run)
            })
        })?;
        let name = run.machine.as_deref().unwrap_or("of unknown name");
        let what = format!(
            "cloud lane {}: machine {name} may still be up. The provider ends it after the `vm_ttl_mins` of its start, or up to 15 minutes later",
            run.lane
        );
        self.say(run.issue, report, &what);
        Ok(())
    }

    fn tidy(&self, run: &CloudRun, tip: Option<&str>, report: &mut DriveReport) -> Option<(&'static str, Value)> {
        let (clone, lanes) = (self.clone_dir(), self.ctx.lanes);
        let tidied = if run.has_all() {
            let listed = if run.seen {
                lanes.list_lanes(None)
            } else {
                Ok(Vec::new())
            };
            listed.and_then(|lanes| self.folder(&clone, run).tidy(tip, &lanes))
        } else {
            Err(anyhow!("Shed may still copy commits into it"))
        };
        let why = self.ctx.cfg.scrub(&format!("{:#}", tidied.err()?));
        let (folder, branch) = (run.folder.display().to_string(), &run.local_branch);
        let what = format!(
            "cloud lane {}: its folder {folder} and branch `{branch}` stay: {why}",
            run.lane
        );
        self.say(run.issue, report, &what);
        Some((
            "cloud-fix-kept",
            json!({"lane": run.lane, "folder": folder, "branch": branch, "reason": why}),
        ))
    }

    fn waits(&self, run: &mut CloudRun, halt: Halt, report: &mut DriveReport) -> Result<()> {
        let (what, why) = match halt {
            Halt::Broken(err) => return Err(err),
            Halt::Wait { what, why } => (what, why),
        };
        if self.ctx.store.with(|s| s.cloud_run_waits(run, Some(&what)))? {
            self.say(run.issue, report, &format!("{what}: {why}"));
        }
        Ok(())
    }
}

impl<'c> LaneCtx<'c> {
    pub(super) fn cloud_fixes<'a>(
        &'a self,
        host: &'a dyn RepoHost,
        worktrees: &'a dyn WorktreeManager,
        actor: &'a str,
    ) -> Option<CloudFixes<'a>>
    where
        'c: 'a,
    {
        Some(CloudFixes {
            ctx: self,
            host,
            runs: self.lanes.cloud_runs()?,
            work_dir: worktrees.root()?,
            actor,
        })
    }

    pub(super) fn says_to(&self) -> (&RepoConfig, bool) {
        (self.cfg, self.cloud.any())
    }

    pub(super) fn goes_to_cloud(
        &self,
        entry: &QueueEntry,
        action: &FlowAction,
        (pr, last_miss): (Option<&HostPr>, Option<Miss>),
    ) -> bool {
        match action {
            FlowAction::SpawnImpl => {
                self.cloud.impls && !last_miss.is_some_and(Miss::ends_tries) && cloud::fits("impl", self.cfg, entry)
            }
            FlowAction::SpawnFix { pr_number, reason, .. } => {
                let merges = pr.is_some_and(|pr| pr.mergeable);
                let shed_works = last_miss != Some(Miss::NotStarted);
                self.cloud.fixes && shed_works && merges && self.fix_travels(entry, *pr_number, reason)
            }
            _ => false,
        }
    }

    fn fix_travels(&self, entry: &QueueEntry, pr: u64, reason: &str) -> bool {
        let needs_this_host =
            has_leak(entry) || entry.workflow.notes.contains_key(LEFT_NOTE) || !self.cfg.mcp.is_empty();
        let went_wrong = || self.store.with(|s| s.cloud_fix_went_wrong(self.repo_name, pr));
        let alone = || self.store.with(|s| s.bundle_members(self.repo_name, entry.issue));
        TRAVELS.iter().any(|why| reason.starts_with(why))
            && !needs_this_host
            && entry.workflow.fixes_here.is_none()
            && went_wrong().is_ok_and(|wrong| !wrong)
            && alone().is_ok_and(|members| members.is_empty())
    }

    pub(super) fn cloud_left(&self, pr: u64) -> Result<String> {
        let left = self.store.with(|s| s.last_cloud_fix_left(self.repo_name, pr))?;
        Ok(left.map_or_default(|left| tell_left(&left)))
    }

    pub(super) fn holds(
        &self,
        entry: &mut QueueEntry,
        open_ask: bool,
        claimed: impl FnOnce(&mut QueueEntry) -> Result<bool>,
    ) -> Result<bool> {
        let run = self.store.with(|s| s.cloud_fix_on(entry))?;
        if run.as_ref().is_some_and(|run| run.issue == entry.issue) || claimed(entry)? {
            return Ok(true);
        }
        let Some(run) = run else { return Ok(false) };
        if !open_ask && !matches!(entry.stage, IssueStage::Parked | IssueStage::WaitingAsk) {
            let waiting = format!("cloud fix lane {} works on this branch or PR", run.lane);
            self.shows_wait(entry, waiting)?;
        }
        Ok(true)
    }

    fn shows_wait(&self, entry: &mut QueueEntry, waiting: String) -> Result<()> {
        if entry.waiting.as_ref() != Some(&waiting) {
            let expected = ExpectedPrState::from_entry(entry);
            (entry.waiting, entry.updated_at) = (Some(waiting), Store::now_ts());
            self.store.with(|s| s.queue_save_drive_expected(entry, &expected))?;
        }
        Ok(())
    }

    pub(super) fn waits_for_other_lane(&self, entry: &mut QueueEntry, pr: u64, branch: &str) -> Result<bool> {
        if !self.cloud.fixes {
            return Ok(false);
        }
        let same = self.store.with(|s| s.queue_with_pr(self.repo_name, pr, branch))?;
        let is_same = |issue: u64| issue == entry.issue || same.iter().any(|e| e.issue == issue);
        let started_there = |lane: &LaneInfo| {
            let meta = self
                .store
                .with(|s| s.lane_spawn_meta(&lane.name, Some(self.repo_name), None));
            meta.map(|meta| meta.pr_number == Some(pr) || meta.branch.as_deref() == Some(branch))
        };
        let mut waiting = None;
        match self.lanes.list_lanes(Some(self.repo_name)) {
            Err(_) => waiting = Some("Shed does not say which lanes run".into()),
            Ok(lanes) => {
                for lane in lanes.iter().filter(|l| l.is_live()) {
                    let is_over = lane.cloud && self.store.with(|s| s.cloud_fix_is_over(&lane.name))?;
                    if !is_over && (lane.issue.is_some_and(is_same) || started_there(lane)?) {
                        waiting = Some(format!("lane {} still works on this issue, PR or branch", lane.name));
                    }
                }
            }
        }
        let Some(waiting) = waiting else { return Ok(false) };
        self.shows_wait(entry, waiting).map(|()| true)
    }

    pub(super) fn lets_fixes_go_first(&self, issue: u64, remaining: &VecDeque<u64>, entries: &[QueueEntry]) -> bool {
        let find = |issue: u64| entries.iter().find(|e| e.issue == issue);
        let is_new =
            |e: &QueueEntry| e.stage == IssueStage::Queued && e.pr_number.is_none() && cloud::fits("impl", self.cfg, e);
        let has_pr = |e: &QueueEntry| e.pr_number.is_some() && e.lane.is_none();
        self.cloud.impls
            && self.cloud.fixes
            && find(issue).is_some_and(is_new)
            && remaining.iter().filter_map(|n| find(*n)).any(has_pr)
    }

    fn wait_for_vm(
        &self,
        entry: &mut QueueEntry,
        stage: IssueStage,
        expected_pr: &ExpectedPrState,
        bypasses: u32,
        actor: &str,
    ) -> Result<Option<String>> {
        let known = entry.waiting.as_deref() == Some(cloud::FULL_WAIT);
        if known && entry.workflow.heavy_bypasses == bypasses {
            return Ok(None);
        }
        entry.waiting = Some(cloud::FULL_WAIT.into());
        entry.updated_at = Store::now_ts();
        self.store.with(|s| {
            s.in_immediate_tx(|s| {
                let saved = s.queue_save_drive_wait(entry, stage, expected_pr, false, false)?;
                if let Some(pr) = entry.pr_number.filter(|_| saved && !known) {
                    let data = json!({"pr": pr, "waiting": cloud::FULL_WAIT});
                    s.append_event(self.repo_name, Some(entry.issue), "cloud-full", actor, &data)?;
                }
                Ok(())
            })
        })?;
        Ok((!known).then(|| format!("waiting for a cloud VM or a build slot here: {}", cloud::FULL_WAIT)))
    }

    pub(super) fn wait_after_miss(
        &self,
        entry: &mut QueueEntry,
        expected_pr: &ExpectedPrState,
        miss: Miss,
        (tracker, share): (&mut HeavyTickTracker, bool),
        actor: &str,
        report: &mut DriveReport,
    ) -> Result<()> {
        let told = if miss == Miss::NoFreeVm {
            let bypasses = entry.workflow.heavy_bypasses;
            update_wait_heavy_bypasses(entry, true, cloud::FULL_WAIT, tracker, share);
            self.wait_for_vm(entry, entry.stage, expected_pr, bypasses, actor)?
        } else {
            Some(format!("could not go to a cloud VM, waiting to run here: {HEAVY_WAIT}"))
        };
        let line = told.map(|t| format!("{}#{}: {t}", self.repo_name, entry.issue));
        report.actions.extend(line);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
