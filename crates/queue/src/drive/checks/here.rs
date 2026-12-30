use super::repeat::{Ended, First, Rounds};
use super::{with_ratchet, Check, HeadWatch, Ran, Watch};
use crate::config::RepoConfig;
use crate::db::StoreAccess;
use crate::drive::WorktreeManager;
use crate::heavy::commands::Permit;
use crate::model::RemotePass;
use crate::process::{go_on, Clock, Left, Limit, Stop};
use crate::worktree::{Bounds, Keep};
use anyhow::Result;
use std::collections::BTreeMap;
use std::fs::File;
use std::time::Duration;

type Env = BTreeMap<String, String>;

const PERMIT_PAUSE: Duration = Duration::from_secs(1);

impl Check {
    fn admitted(&self, cfg: &RepoConfig, wait: Duration, watch: &Watch<'_>) -> Result<Option<(Env, Option<Permit>)>> {
        let mut env = cfg.lane_env()?;
        let permit = self.permit(cfg, wait, watch)?;
        if let Some(permit) = &permit {
            permit.mark(&mut env);
        }
        Ok((cfg.command_pool.is_none() || permit.is_some()).then_some((env, permit)))
    }

    fn permit(&self, cfg: &RepoConfig, wait: Duration, watch: &Watch<'_>) -> Result<Option<Permit>> {
        let Some(pool) = &cfg.command_pool else {
            return Ok(None);
        };
        let stop = watch.outdated.map(HeadWatch::stop);
        loop {
            let permit = pool.check(self.entry.issue, wait)?;
            if permit.is_some() || !self.kept.is_taken() {
                return Ok(permit);
            }
            go_on(stop.as_deref())?;
            if (watch.stop)() {
                self.kept.leave();
                return Err(Left.into());
            }
            std::thread::sleep(PERMIT_PAUSE);
        }
    }

    pub(super) fn run_here(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        actor: &str,
        wait: Duration,
        watch: &Watch<'_>,
    ) -> Result<Ran> {
        let stop = watch.outdated.map(HeadWatch::stop);
        let limit = self.runner.limit();
        let clock = limit.map(Clock::start);
        let taken = self.kept.finish(limit, stop.as_deref(), watch.stop)?;
        let Some((env, permit)) = self.admitted(cfg, wait, watch)? else {
            return Ok(Ran::NoCapacity);
        };
        let lease = permit.as_ref().map(Permit::lease);
        let clock = clock.filter(|_| taken.is_some()).or_else(|| limit.map(Clock::start));
        let remote = self.finishing(cfg).filter(|_| taken.is_none());
        let bounds = |limit| Bounds {
            limit,
            stop: stop.as_deref(),
            hold: None,
            keep: None,
        };
        let run = |command: &str, limit| {
            go_on(stop.as_deref())?;
            worktrees.run_checks_limited(&self.cwd, command, &env, lease, &bounds(limit))
        };
        let note = self.note(cfg)?;
        let keep = Keep {
            note: &note,
            leave: watch.stop,
            held: &self.kept.run,
        };
        let first = |command: &str, limit: Option<Limit>| {
            if let Some(found) = &taken {
                return Ok(found.clone());
            }
            go_on(stop.as_deref())?;
            let bounds = Bounds {
                keep: Some(&keep),
                ..bounds(limit)
            };
            worktrees.run_checks_limited(&self.cwd, command, &env, lease, &bounds)
        };
        let rounds = Rounds {
            cfg,
            cwd: &self.cwd,
            command: &self.command,
            limit,
            ready: &|limit| worktrees.confirm_base(cfg, &self.cwd, &bounds(limit)),
            run: &run,
            note: &|again| {
                go_on(stop.as_deref())?;
                self.kept.forget();
                self.note_repeat(again, cfg, store, actor)
            },
        };
        let only = remote.map(|p| p.left.as_slice());
        let first = First {
            run: &first,
            since: self.kept.since,
        };
        let ended = rounds.go_from(Some(&first), only, clock, cfg.ci_flaky_retries)?;
        self.after_gates(cfg, store, worktrees, actor, (lease, stop.clone()), ended, remote)
    }

    fn after_gates(
        &self,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        worktrees: &dyn WorktreeManager,
        actor: &str,
        (lease, stop): (Option<&File>, Option<Stop>),
        ended: Ended,
        remote: Option<&RemotePass>,
    ) -> Result<Ran> {
        let (mut ok, mut tail, clock) = (ended.ok, ended.tail, ended.clock);
        let ratchet = if ok {
            let mut lab = self.lab(cfg, store, worktrees, lease, clock.as_ref(), stop.clone())?;
            let outcome = crate::ratchet::check::run_with_access(store, &self.part(), lab.as_deref_mut(), actor)?;
            go_on(stop.as_deref())?;
            clock.as_ref().map(Clock::left).transpose()?;
            (ok, tail) = with_ratchet(&outcome, tail);
            Some(outcome)
        } else {
            None
        };
        Ok(Self::done(cfg, ok, &tail, ended.failed, ratchet, remote.cloned()))
    }
}
