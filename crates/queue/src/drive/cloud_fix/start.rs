use super::{CloudFixes, Go, Halt, OrWait};
use crate::cloud::runs::NoLane;
use crate::cloud::{fix_may_leave, Miss};
use crate::db::cloud_runs::Unstarted;
use crate::db::{ExpectedPrState, Store};
use crate::drive::fix::Fix;
use crate::drive::room::agent_choice;
use crate::git_push::run_folder::{names, upstream_ref, Start};
use crate::heavy::HEAVY_WAIT;
use crate::model::cloud::run::{lane_of, new_id, Ask, CloudRun, Step};
use crate::model::report::DriveReport;
use crate::model::{HostPr, IssueStage, QueueEntry};
use crate::shed::{default_lane_name, SpawnSpec};
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::collections::BTreeMap;

pub(in crate::drive) enum Away {
    Lane(String),
    Miss(Miss),
    Held,
}

pub(in crate::drive) struct Try<'a> {
    /// The fix may take a build slot of this host instead.
    pub free_here: bool,
    /// Set if Shed started no lane for another reason than its limit. The repo then asks for no more VMs in this drive.
    pub miss: &'a mut Option<Miss>,
}

enum Undo {
    Full(String),
    StaysHere(String),
    NotAsked,
}

pub(super) fn is_open_at(pr: &HostPr, number: u64, branch: &str, base: &str) -> bool {
    let is_open = pr.state.eq_ignore_ascii_case("open") && pr.same_repo;
    is_open && pr.number == number && pr.head_branch == branch && pr.base_branch == base
}

fn spec(run: &CloudRun, ask: &Ask) -> SpawnSpec {
    SpawnSpec {
        name: run.lane.clone(),
        repo: run.repo.clone(),
        issue: run.issue,
        role: "fix".into(),
        cwd: run.folder.clone(),
        agent: ask.agent.clone(),
        model: ask.model.clone(),
        effort: ask.effort.clone(),
        account: ask.account.clone(),
        prompt: ask.prompt.clone(),
        env: BTreeMap::new(),
        mcp_servers: Vec::new(),
    }
}

impl CloudFixes<'_> {
    pub(in crate::drive) fn start(
        &self,
        fix: &Fix<'_>,
        entry: &mut QueueEntry,
        Try { free_here, miss }: Try<'_>,
        report: &mut DriveReport,
    ) -> Result<Away> {
        let mut run = match self.plan(fix, entry) {
            Ok(run) => run,
            Err(why) => return self.stays_here(fix, entry, &format!("{why:#}"), free_here),
        };
        self.ctx.go_on()?;
        let expected = (fix.stage, fix.expected_pr);
        let reserve = |s: &Store| s.reserve_cloud_run(&mut run, expected, fix.done_issues);
        if !self.ctx.store.with(reserve)? {
            return Ok(Away::Held);
        }
        if let Err(why) = self.make_ready(fix, entry, &mut run) {
            let undo = Undo::StaysHere(format!("{why:#}"));
            return self.back(run, entry, undo, free_here, report);
        }
        self.save(&run)?;
        if let Err(why) = self.may_ask(&run) {
            let undo = Undo::StaysHere(format!("{why:#}"));
            return self.back(run, entry, undo, free_here, report);
        }
        if let Err(stopped) = self.ctx.go_on() {
            self.undo(&run, Undo::NotAsked, true, report)?;
            return Err(stopped);
        }
        let ask = run.ask.as_ref().context("the cloud fix has no saved request")?;
        let started = self.runs.start(&spec(&run, ask), &upstream_ref(&run.id));
        if matches!(started, Err(NoLane::Refused(_) | NoLane::Silent(_))) {
            *miss = Some(Miss::NotStarted);
        }
        match started {
            Ok(seen) => {
                self.hears(&mut run, Some(seen), |_| ())?;
                match self.may_ask(&run) {
                    Ok(()) if self.launch(&mut run, entry, fix.expected_pr, report)? => {
                        return Ok(Away::Lane(run.lane))
                    }
                    Ok(()) => {}
                    Err(why) => {
                        let what = format!("cloud lane {} gets no prompt: {why:#}", run.lane);
                        self.say(run.issue, report, &what);
                    }
                }
            }
            Err(NoLane::Full(why)) => return self.back(run, entry, Undo::Full(why), free_here, report),
            Err(NoLane::Refused(why)) => return self.back(run, entry, Undo::StaysHere(why), free_here, report),
            Err(NoLane::Silent(why)) => {
                let what = format!("Shed does not say whether cloud lane {} started: {why}", run.lane);
                self.say(run.issue, report, &what);
            }
        }
        self.give_up(run, report).map(|()| Away::Held)
    }

    fn may_ask(&self, run: &CloudRun) -> Result<()> {
        self.folder(&self.clone_dir(), run).is_unchanged(&run.from)?;
        let saved = self.ctx.store.with(|s| s.cloud_run(&run.lane))?;
        ensure!(saved.is_some_and(|saved| !saved.stopped), "the owner stopped it");
        Ok(())
    }

    fn plan(&self, fix: &Fix<'_>, entry: &QueueEntry) -> Result<CloudRun> {
        let (ctx, head) = (self.ctx, fix.head);
        let pr = fix.pr.context("the host did not show the PR")?;
        ensure!(
            is_open_at(pr, fix.pr_number, fix.branch, &pr.base_branch),
            "the host does not show `{}` as open",
            fix.branch
        );
        let start = Start {
            issue: entry.issue,
            branch: fix.branch,
            head,
        };
        let (clone, upstream) = start.check(self.work_dir, ctx.repo_name, ctx.cfg)?;
        let id = new_id()?;
        let (folder, local_branch) = names(&clone, &id);
        let run = CloudRun {
            repo: ctx.repo_name.into(),
            issue: entry.issue,
            pr: fix.pr_number,
            branch: fix.branch.into(),
            base: pr.base_branch.clone(),
            from: head.into(),
            upstream,
            text: pr.body.clone(),
            round: fix.round,
            reason: fix.reason.into(),
            lane: lane_of(&default_lane_name(ctx.repo_name, entry.issue, "fix"), &id),
            folder,
            local_branch,
            id,
            ..CloudRun::default()
        };
        self.folder(&clone, &run).unused()?;
        Ok(run)
    }

    fn make_ready(&self, fix: &Fix<'_>, entry: &QueueEntry, run: &mut CloudRun) -> Result<()> {
        let ctx = self.ctx;
        self.folder(&self.clone_dir(), run).make()?;
        let prompt = fix.there(ctx, entry, run)?;
        fix_may_leave(ctx.cfg, &run.folder, &prompt, (&run.from, &run.upstream))?;
        let (agent, model, effort) = agent_choice(ctx.cfg, false);
        let pinned = ctx.cfg.account.as_deref();
        let account = pinned.map(|_| ctx.accounts.for_spawn(ctx.store, &agent, pinned));
        run.ask = Some(Ask {
            agent,
            model,
            effort,
            account: account.transpose()?.flatten(),
            prompt,
            ttl_mins: ctx.cloud.ttl_mins,
            asked_at: Store::now_ts(),
        });
        run.step = Step::Asked;
        Ok(())
    }

    fn launch(
        &self,
        run: &mut CloudRun,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        report: &mut DriveReport,
    ) -> Result<bool> {
        let mut started = entry.clone();
        started.stage = IssueStage::Fix;
        started.lane = Some(run.lane.clone());
        started.lane_started(true);
        started.updated_at = Store::now_ts();
        crate::drive::fix::begin(&mut started, run.round, &run.from, &run.reason);
        let data = json!({"pr": run.pr, "head_sha": run.from, "round": run.round, "reason": run.reason,
                          "lane": run.lane, "branch": run.branch});
        let waited = run.waiting.take();
        run.step = Step::Prompted;
        let sent = self.ctx.store.with(|s| {
            s.in_immediate_tx(|s| {
                let stopped = s.cloud_run(&run.lane)?.is_none_or(|saved| saved.stopped);
                let event = Some(("cloud-fix-started", &data));
                if stopped || !s.queue_commit_spawn(&started, expected, event, self.actor)? {
                    return Ok(false);
                }
                s.save_cloud_run(run).map(|()| true)
            })
        })?;
        if !sent {
            (run.step, run.waiting) = (Step::Asked, waited);
            return Ok(false);
        }
        *entry = started;
        let prompt = run.ask.as_ref().map_or("", |ask| ask.prompt.as_str());
        match self.runs.prompt(&run.lane, prompt) {
            Ok(()) => run.step = Step::Running,
            Err(err) => {
                let why = self.ctx.cfg.scrub(&format!("sending the prompt failed: {err:#}"));
                self.say(run.issue, report, &format!("cloud lane {}: {why}", run.lane));
                run.cut = Some(why);
            }
        }
        self.save(run)?;
        Ok(true)
    }

    pub(super) fn give_up(&self, mut run: CloudRun, report: &mut DriveReport) -> Result<()> {
        if run.step < Step::Asked {
            return self.undo(&run, Undo::NotAsked, true, report).map(drop);
        }
        if let Err(halt) = self.is_surely_gone(&mut run, report) {
            return self.waits(&mut run, halt, report);
        }
        let why = format!("nothing told in time that cloud lane {} started", run.lane);
        self.undo(&run, Undo::StaysHere(why), true, report).map(drop)
    }

    fn is_surely_gone(&self, run: &mut CloudRun, report: &mut DriveReport) -> Go {
        if !run.removed {
            let is_late = run.ask.as_ref().is_none_or(|ask| ask.start_is_over(Store::now_ts()));
            let what = format!("Shed may still start cloud lane {}, and Drover ends it", run.lane);
            let seen = self.runs.look(&run.lane).or_wait(&what)?;
            if seen.is_some() {
                self.hears(run, seen, |_| ())?;
                let removed = self.end_unprompted(run, &what);
                self.watch_machine(run, report)?;
                removed?;
            } else if !run.seen && !is_late {
                return Err(Halt::Wait {
                    what,
                    why: "nothing else works on the PR until then".into(),
                });
            }
        }
        if run.machine.is_some() {
            self.watch_machine(run, report)?;
        }
        if run.seen {
            self.pin(run)?;
        }
        Ok(())
    }

    fn end_unprompted(&self, run: &mut CloudRun, what: &str) -> Go {
        let stopped = self.runs.stop(&run.lane).or_wait(what)?;
        if stopped.is_some() {
            self.hears(run, stopped, |_| ())?;
        }
        self.remove(run)
    }

    fn stays_here(&self, fix: &Fix<'_>, entry: &mut QueueEntry, why: &str, free_here: bool) -> Result<Away> {
        let ctx = self.ctx;
        let data = json!({"pr": fix.pr_number, "head_sha": fix.head, "reason": ctx.cfg.scrub(why)});
        entry.workflow.fixes_here = Some(fix.head.into());
        if !free_here {
            entry.waiting = Some(HEAVY_WAIT.into());
        }
        entry.updated_at = Store::now_ts();
        let saved = ctx.store.with(|s| {
            s.in_immediate_tx(|s| {
                let saved = s.queue_save_drive_expected(entry, fix.expected_pr)?;
                if saved {
                    s.append_event(ctx.repo_name, Some(entry.issue), "cloud-fallback", self.actor, &data)?;
                }
                Ok(saved)
            })
        })?;
        Ok(if saved {
            Away::Miss(Miss::MayNotLeave)
        } else {
            Away::Held
        })
    }

    fn back(
        &self,
        run: CloudRun,
        entry: &mut QueueEntry,
        undo: Undo,
        free_here: bool,
        report: &mut DriveReport,
    ) -> Result<Away> {
        let miss = self.undo(&run, undo, free_here, report)?;
        if miss == Miss::NotStarted {
            entry.workflow.fixes_here = Some(run.from);
            if !free_here {
                entry.waiting = Some(HEAVY_WAIT.into());
            }
        }
        Ok(Away::Miss(miss))
    }

    fn undo(&self, run: &CloudRun, undo: Undo, free_here: bool, report: &mut DriveReport) -> Result<Miss> {
        let mut events: Vec<_> = self.tidy(run, Some(&run.from), report).into_iter().collect();
        let (miss, why) = match undo {
            Undo::Full(why) => (Miss::NoFreeVm, free_here.then_some(why)),
            Undo::StaysHere(why) => (Miss::NotStarted, Some(why)),
            Undo::NotAsked => (Miss::NoFreeVm, None),
        };
        if let Some(why) = why {
            let (why, machine) = (self.ctx.cfg.scrub(&why), NoLane::left_machine(&why).map(str::to_string));
            let data = json!({"lane": run.lane, "pr": run.pr, "head_sha": run.from, "reason": why, "machine": machine});
            events.push(("cloud-fallback", data));
        }
        let stays_here = miss == Miss::NotStarted;
        let end = Unstarted {
            stays_here,
            waiting: (stays_here && !free_here).then_some(HEAVY_WAIT),
            events: &events,
            actor: self.actor,
        };
        self.ctx.store.with(|s| s.drop_cloud_run(run, &end))?;
        Ok(miss)
    }
}
