use super::{ExpectedPrState, Store};
use crate::model::cloud::run::{run_of, CloudRun};
use crate::model::{HostPr, IssueStage, QueueEntry};
use crate::records::cloud::FIX_LEFT_NOTE;
use crate::records::pr_match::default_impl_branch;
use anyhow::{bail, ensure, Context, Result};
use rusqlite::params;
use serde_json::Value;
use std::collections::HashSet;
use std::hash::BuildHasher;

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS cloud_runs (
        id TEXT PRIMARY KEY,
        repo TEXT NOT NULL,
        issue INTEGER NOT NULL,
        pr INTEGER NOT NULL,
        branch TEXT NOT NULL,
        lane TEXT NOT NULL UNIQUE,
        out INTEGER NOT NULL DEFAULT 1,
        stopped INTEGER NOT NULL DEFAULT 0,
        data TEXT NOT NULL
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_cloud_runs_issue ON cloud_runs (repo, issue) WHERE out = 1;
    CREATE UNIQUE INDEX IF NOT EXISTS idx_cloud_runs_pr ON cloud_runs (repo, pr) WHERE out = 1;
    CREATE UNIQUE INDEX IF NOT EXISTS idx_cloud_runs_branch ON cloud_runs (repo, branch) WHERE out = 1;
    CREATE TRIGGER IF NOT EXISTS cloud_run_parked AFTER UPDATE OF stage ON queue_items
        WHEN NEW.stage = 'parked' AND OLD.stage <> 'parked'
    BEGIN
        UPDATE cloud_runs SET stopped = 1 WHERE repo = NEW.repo AND issue = NEW.issue AND out = 1;
    END;";

fn branches(entry: &QueueEntry) -> [Option<String>; 2] {
    [Some(default_impl_branch(entry)), entry.workflow.pr_head_branch.clone()]
}

const ALL: &str = "SELECT data, out, stopped FROM cloud_runs WHERE ";

/// How a run ends that never got its prompt.
pub struct Unstarted<'a> {
    /// Only this host runs the fix now.
    pub stays_here: bool,
    /// The issue's new waiting text, instead of the one from before.
    pub waiting: Option<&'a str>,
    pub events: &'a [(&'a str, Value)],
    pub actor: &'a str,
}

impl Store {
    fn cloud_runs(&self, only: &str, given: &[&dyn rusqlite::ToSql]) -> Result<Vec<CloudRun>> {
        let mut stmt = self.conn.prepare_cached(&format!("{ALL}{only}"))?;
        let rows = stmt.query_map(given, |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)))?;
        rows.map(|row| {
            let (data, out, stopped) = row?;
            let run: CloudRun = serde_json::from_str(&data).context("reading a saved cloud fix")?;
            Ok(CloudRun { out, stopped, ..run })
        })
        .collect()
    }

    /// The cloud fixes of `repo` that have not ended.
    pub fn open_cloud_runs(&self, repo: &str) -> Result<Vec<CloudRun>> {
        self.cloud_runs("repo = ?1 AND out = 1 ORDER BY rowid", &[&repo])
    }

    /// The cloud fix that has the issue.
    pub fn cloud_run_out(&self, repo: &str, issue: u64) -> Result<Option<CloudRun>> {
        let issue = i64::try_from(issue)?;
        Ok(self
            .cloud_runs("repo = ?1 AND issue = ?2 AND out = 1", &[&repo, &issue])?
            .pop())
    }

    pub fn cloud_run(&self, lane: &str) -> Result<Option<CloudRun>> {
        Ok(self.cloud_runs("lane = ?1", &[&lane])?.pop())
    }

    /// The entries whose lanes work on the PR or its branch.
    pub fn queue_with_pr(&self, repo: &str, pr: u64, branch: &str) -> Result<Vec<QueueEntry>> {
        let mut listed = self.queue_list(Some(repo), false)?;
        listed.retain(|e| e.pr_number == Some(pr) || branches(e).iter().flatten().any(|own| own == branch));
        Ok(listed)
    }

    /// Take the issue, the PR and its branch for `run`. False if something else has one of them.
    pub fn reserve_cloud_run<S: BuildHasher>(
        &self,
        run: &mut CloudRun,
        expected: (IssueStage, &ExpectedPrState),
        done_issues: &HashSet<u64, S>,
    ) -> Result<bool> {
        self.in_immediate_tx(|s| {
            let (issue, pr) = (i64::try_from(run.issue)?, i64::try_from(run.pr)?);
            let taken = "repo = ?1 AND out = 1 AND (issue = ?2 OR pr = ?3 OR branch = ?4)";
            if !s.cloud_runs(taken, &[&run.repo, &issue, &pr, &run.branch])?.is_empty() {
                return Ok(false);
            }
            let others = s.queue_with_pr(&run.repo, run.pr, &run.branch)?;
            if others.iter().any(|e| e.issue != run.issue && e.lane.is_some()) {
                return Ok(false);
            }
            let (stage, pr_state) = expected;
            let claim = s.queue_claim_spawn(&run.repo, run.issue, stage, IssueStage::Fix, pr_state, done_issues)?;
            let Some(claim) = claim else { return Ok(false) };
            run.back_to = Some((stage, claim.prev_waiting));
            s.conn.execute(
                "INSERT INTO cloud_runs (id, repo, issue, pr, branch, lane, data) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    run.id,
                    run.repo,
                    issue,
                    pr,
                    run.branch,
                    run.lane,
                    serde_json::to_string(run)?
                ],
            )?;
            run.out = true;
            Ok(true)
        })
    }

    /// Save the next step of `run`. A saved step is never taken back.
    pub fn save_cloud_run(&self, run: &CloudRun) -> Result<()> {
        self.in_immediate_tx(|s| {
            let saved = s.cloud_run(&run.lane)?.context("the cloud fix is not saved any more")?;
            ensure!(
                saved.step <= run.step && (saved.outcome.is_none() || saved.outcome == run.outcome),
                "{} is already at a later step",
                run.lane
            );
            s.write_run(run, saved.out)
        })
    }

    fn write_run(&self, run: &CloudRun, out: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE cloud_runs SET data = ?2, out = ?3 WHERE id = ?1",
            params![run.id, serde_json::to_string(run)?, out],
        )?;
        Ok(())
    }

    /// The owner ends the lane or parks its issue. A later unpark does not undo it.
    pub fn stop_cloud_run(&self, lane: &str) -> Result<bool> {
        let stop = "UPDATE cloud_runs SET stopped = 1 WHERE lane = ?1 AND out = 1";
        Ok(self.conn.execute(stop, params![lane])? > 0)
    }

    /// End a run whose prompt was never sent. The issue goes back to where it was, without a round.
    pub fn drop_cloud_run(&self, run: &CloudRun, end: &Unstarted<'_>) -> Result<()> {
        self.in_immediate_tx(|s| {
            let (stage, before) = run
                .back_to
                .as_ref()
                .context("the cloud fix has no stage to go back to")?;
            let waiting = end.waiting.or(before.as_deref());
            s.conn
                .execute("DELETE FROM cloud_runs WHERE id = ?1", params![run.id])?;
            s.queue_release_spawn(&run.repo, run.issue, IssueStage::Fix, *stage, waiting)?;
            if end.stays_here {
                s.queue_update_workflow(&run.repo, run.issue, |_, flow| {
                    flow.fixes_here = Some(run.from.clone());
                    Ok(())
                })?;
            }
            s.add_run_events(run, end.events, end.actor)
        })
    }

    /// The run waits for `why`, or goes on. The issue shows it, unless it waits for somebody. True if this is new.
    pub fn cloud_run_waits(&self, run: &mut CloudRun, why: Option<&str>) -> Result<bool> {
        if run.waiting.as_deref() == why {
            return Ok(false);
        }
        self.in_immediate_tx(|s| {
            let shown = s.queue_get(&run.repo, run.issue)?.filter(|e| {
                let others = e.has_claim() || matches!(e.stage, IssueStage::Parked | IssueStage::WaitingAsk);
                run.out && !others
            });
            if let Some(entry) = shown {
                s.queue_upsert(&QueueEntry {
                    waiting: Some(why.unwrap_or(&run.reason).into()),
                    updated_at: Self::now_ts(),
                    ..entry
                })?;
            }
            run.waiting = why.map(str::to_string);
            s.save_cloud_run(run)
        })?;
        Ok(true)
    }

    fn add_run_events(&self, run: &CloudRun, events: &[(&str, Value)], actor: &str) -> Result<()> {
        for (kind, data) in events {
            self.append_event(&run.repo, Some(run.issue), kind, actor, data)?;
        }
        Ok(())
    }

    /// Give the issue back after the decision, together with what the decision means for the next fix.
    pub fn end_cloud_run(&self, run: &CloudRun, events: &[(&str, Value)], actor: &str) -> Result<()> {
        ensure!(run.outcome.is_some(), "{} has no decision yet", run.lane);
        self.in_immediate_tx(|s| {
            if let Some(mut entry) = s.queue_get(&run.repo, run.issue)? {
                entry.after_cloud_fix(run);
                match run.left() {
                    Some(left) => entry.workflow.notes.insert(FIX_LEFT_NOTE.into(), left),
                    None => entry.workflow.notes.remove(FIX_LEFT_NOTE),
                };
                entry.lane.take_if(|lane| *lane == run.lane);
                entry.waiting.take_if(|why| Some(&*why) == run.waiting.as_ref());
                entry.updated_at = Self::now_ts();
                s.queue_upsert(&entry)?;
            }
            s.lane_watch_forget(&run.lane)?;
            s.add_run_events(run, events, actor)?;
            s.write_run(run, false)
        })
    }

    /// Fails while a cloud fix has the issue: nothing else knows about its commits.
    pub fn may_leave_queue(&self, repo: &str, issue: u64) -> Result<()> {
        if let Some(run) = self.cloud_run_out(repo, issue)? {
            bail!(
                "{repo}#{issue} stays in the queue: cloud fix lane {} works on PR #{}. Wait until Drover has settled its \
                 result, or stop the lane first",
                run.lane,
                run.pr
            );
        }
        Ok(())
    }

    pub(super) fn ensure_no_cloud_fix_has(&self, repo: &str, issue: u64, pr: &HostPr) -> Result<()> {
        if let Some(run) = self.cloud_run_out(repo, issue)?.filter(|run| run.pr != pr.number) {
            bail!(
                "{repo}#{issue} keeps PR #{} while cloud fix lane {} works on it",
                run.pr,
                run.lane
            );
        }
        let number = i64::try_from(pr.number)?;
        let theirs = "repo = ?1 AND out = 1 AND issue <> ?2 AND (pr = ?3 OR branch = ?4)";
        let mut runs = self.cloud_runs(theirs, &[&repo, &i64::try_from(issue)?, &number, &pr.head_branch])?;
        if let Some(run) = runs.pop() {
            bail!(
                "PR #{} (`{}`) is in use by cloud fix lane {}",
                pr.number,
                pr.head_branch,
                run.lane
            );
        }
        Ok(())
    }

    /// The cloud fix that has the issue, its PR or a branch that its lanes use.
    pub fn cloud_fix_on(&self, entry: &QueueEntry) -> Result<Option<CloudRun>> {
        let (issue, pr) = (
            i64::try_from(entry.issue)?,
            entry.pr_number.map(i64::try_from).transpose()?,
        );
        let [own, head] = branches(entry);
        let taken = "repo = ?1 AND out = 1 AND (issue = ?2 OR pr = ?3 OR branch IN (?4, ?5)) ORDER BY issue <> ?2";
        let runs = self.cloud_runs(taken, &[&entry.repo, &issue, &pr, &own, &head])?;
        Ok(runs.into_iter().next())
    }

    /// A cloud fix of the PR went wrong, so all its later fixes run on this host.
    pub fn cloud_fix_went_wrong(&self, repo: &str, pr: u64) -> Result<bool> {
        let wrong = "repo = ?1 AND pr = ?2 AND json_extract(data, '$.outcome.aside.always') = 1";
        Ok(!self.cloud_runs(wrong, &[&repo, &i64::try_from(pr)?])?.is_empty())
    }

    /// What the last cloud fix of the PR left on this host, if it was set aside.
    pub fn last_cloud_fix_left(&self, repo: &str, pr: u64) -> Result<Option<String>> {
        let last = "repo = ?1 AND pr = ?2 AND out = 0 ORDER BY rowid DESC LIMIT 1";
        let mut runs = self.cloud_runs(last, &[&repo, &i64::try_from(pr)?])?;
        Ok(runs.pop().and_then(|run| run.left()))
    }

    /// The lane belongs to a cloud fix that has ended or never got a prompt.
    pub fn cloud_fix_is_over(&self, lane: &str) -> Result<bool> {
        Ok(run_of(lane).is_some() && self.cloud_run(lane)?.is_none_or(|run| !run.out))
    }
}

#[cfg(test)]
mod tests;
