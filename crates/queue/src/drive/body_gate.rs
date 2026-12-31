use super::{checks, fix_check, pr_body, remote, DriveReport, LaneCtx, PrSnapshot, SpawnRequest, WorktreeManager};
use crate::config::{ProviderKind, RepoConfig};
use crate::db::{ExpectedPrState, PendingDriveAsk, Store};
use crate::flow::FlowAction;
use crate::model::{
    AskRecord, BodyAsk, BodyFailure, HostPr, IssueStage, LaneInfo, QueueEntry, BODY_ASK_KIND,
    PARK_FOR_INSPECTION_OPTION, RETRY_BODY_OPTION,
};
use crate::needs::{self, Need};
use crate::repo_ctx::RepoConventions;
use anyhow::{anyhow, Result};
use serde_json::json;
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

pub(crate) const GATE: &str = "core/pr-body";
pub const MAX_REQUESTS: u32 = 3;
pub const MAX_PUSHES: u32 = 5;
pub(super) const PUSH_WAIT: &str = "the PR body update failed";
const PUSH_PAUSE_SECS: i64 = 30;
const REPLY_SECS: i64 = 120;
const GATE_LIMIT: Duration = Duration::from_secs(120);
const OUTPUT_CHARS: usize = 2_000;
const PLACEHOLDER: &str = "[REPLACE:";
const FIX_REASON: &str = "the PR body fails core/pr-body";

pub(super) struct Gate {
    tool: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Passed,
    Failed(String),
    HostError(String),
}

pub(super) enum Step {
    Check,
    Wait,
    Fix(String),
}

fn has_gate(cwd: &Path) -> bool {
    let Some(config) = std::fs::read_to_string(cwd.join(needs::path(Need::GatekeeperConfig)))
        .ok()
        .and_then(|raw| toml::from_str::<toml::Value>(&raw).ok())
    else {
        return false;
    };
    let packs = config.get("packs").and_then(toml::Value::as_array);
    let off = config.get("off").is_some_and(|off| off.get(GATE).is_some());
    !off && packs.is_some_and(|packs| packs.iter().any(|p| p.as_str() == Some("core")))
}

fn unfilled(body: &str) -> Option<String> {
    let mut lines = body.lines().skip_while(|l| l.trim() != pr_body::HUMANS_HEADING);
    lines.next()?;
    let section: Vec<&str> = lines.take_while(|l| !l.starts_with("## ")).collect();
    let section = section.join("\n");
    let mut words = String::new();
    let mut rest = section.as_str();
    while let Some((before, comment)) = rest.split_once("<!--") {
        words.push_str(before);
        rest = comment.split_once("-->").map_or("", |(_, after)| after);
    }
    words.push_str(rest);
    let mut lines = words.lines().map(str::trim).filter(|l| !l.is_empty());
    let left_over = lines.clone().any(|l| l.starts_with(PLACEHOLDER));
    let written = !left_over && lines.any(|l| !l.starts_with("Head:"));
    (!written).then(|| {
        format!(
            "drover: the `{}` section holds no summary. Write 2-4 plain sentences there.",
            pr_body::HUMANS_HEADING
        )
    })
}

impl Gate {
    pub(super) fn find(cfg: &RepoConfig, cwd: &Path) -> Option<Self> {
        (!cfg.uses_host_ci()).then(|| Self::in_repo(cfg, cwd)).flatten()
    }

    fn in_repo(cfg: &RepoConfig, cwd: &Path) -> Option<Self> {
        if !has_gate(cwd) {
            return None;
        }
        let tool = if cwd.join(needs::path(Need::GatekeeperRun)).exists() {
            needs::gatekeeper_check_cmd()
        } else {
            let configured = RepoConventions::load(cwd).resolve_check_cmd(cfg.check_cmd.as_deref(), cwd)?;
            checks::gatekeeper_in(&pr_body::gate_command(cfg, &configured))?
        };
        Some(Self { tool })
    }

    fn lane_run(&self, cfg: &RepoConfig) -> String {
        fix_check::gate_run(&self.tool, &format!(" --gate {GATE}"), &cfg.integration)
    }

    fn rules(&self, cfg: &RepoConfig, drover_pushes: bool, issue: u64) -> String {
        let (file, humans) = (crate::needs::LANE_BODY, pr_body::HUMANS_HEADING);
        let (last, before, later) = if drover_pushes {
            ("your last commit", "you end your turn", "commit")
        } else {
            ("the push", "you open the PR", "push")
        };
        format!(
            "This repo's `{GATE}` gate refuses a PR whose body breaks one of these rules:\n\
             - It has a `{humans}` section with 2-4 plain sentences that you write for this change.\n\
             - It names the full head SHA, as your evidence that you tested that exact commit.\n\
             - It has no \"Generated with\" line.\n\
             After {last}, write the body to `{file}` from this template and replace every `{PLACEHOLDER} ...]`. \
             Leave the file uncommitted:\n\
             ```markdown\n\
             Fixes #{issue}\n\n\
             {humans}\n\n\
             {PLACEHOLDER} 2-4 plain sentences on what changes for people and why]\n\n\
             ## Evidence\n\n\
             {PLACEHOLDER} the checks you ran and their results]\n\n\
             Head: {PLACEHOLDER} the full SHA that `git rev-parse HEAD` prints after {last}]\n\
             ```\n\
             Before {before}, check the body at that head with {}, and correct it until the gate passes. \
             After any later {later}, test the new head, refresh the body and run this again.",
            self.lane_run(cfg)
        )
    }

    fn run(
        &self,
        cfg: &RepoConfig,
        worktrees: &dyn WorktreeManager,
        cwd: &Path,
        head: &str,
        body: &str,
    ) -> Result<Verdict> {
        if let Some(why) = unfilled(body) {
            return Ok(Verdict::Failed(why));
        }
        let bounds = crate::worktree::Bounds::within(Some(GATE_LIMIT));
        let bounds = bounds.after(|bounds| worktrees.confirm_base(cfg, cwd, bounds))?;
        pr_body::write(cwd, pr_body::EARLY_BODY, body)?;
        let report = cwd.join(remote::REPORT);
        remote::remove(&report)?;
        let command = format!(
            "GATEKEEPER_HEAD='{}' {} --gate '{GATE}' --base 'origin/{}' --pr-body {}",
            head.replace('\'', ""),
            self.tool,
            cfg.integration.replace('\'', ""),
            pr_body::EARLY_BODY
        );
        let (ok, tail) = worktrees.run_checks_limited(cwd, &command, &cfg.lane_env()?, None, &bounds)?;
        let tail: String = cfg.scrub(tail.trim()).chars().take(OUTPUT_CHARS).collect();
        let report = remote::read_json(&report, "Gatekeeper report").map_err(|e| anyhow!("{e:#}: {tail}"))?;
        let outcome = remote::rows(&report)?
            .find(|row| row.get("id").is_some_and(|id| id == GATE))
            .and_then(|row| row.get("outcome"))
            .ok_or_else(|| anyhow!("the report has no {GATE} outcome"))?;
        let passed = ["passed", "cached", "off", "skipped"]
            .iter()
            .any(|kind| outcome.get(kind).is_some());
        Ok(match (ok, passed) {
            (true, true) => Verdict::Passed,
            (false, false) if outcome.pointer("/failed/exit").is_some() => Verdict::Failed(tail),
            _ => Verdict::HostError(tail),
        })
    }

    fn check(&self, cfg: &RepoConfig, worktrees: &dyn WorktreeManager, cwd: &Path, head: &str, body: &str) -> Verdict {
        self.run(cfg, worktrees, cwd, head, body)
            .unwrap_or_else(|err| Verdict::HostError(cfg.scrub(&format!("{err:#}"))))
    }
}

pub(super) fn lane_note(cfg: &RepoConfig, cwd: &Path) -> String {
    Gate::find(cfg, cwd).map_or_default(|_| {
        format!(" When your turn ends, Drover runs `{GATE}` on this body and does not start the official check until it passes.")
    })
}

pub(super) fn cloud_rules(cfg: &RepoConfig, cwd: &Path, issue: u64) -> Option<String> {
    Gate::in_repo(cfg, cwd).map(|gate| gate.rules(cfg, true, issue))
}

pub(super) fn impl_howto(cfg: &RepoConfig, cwd: &Path, branch: &str, title: &str, issue: u64) -> Option<String> {
    let rules = Gate::in_repo(cfg, cwd)?.rules(cfg, cfg.drover_pushes(), issue);
    let file = crate::needs::LANE_BODY;
    if cfg.drover_pushes() {
        return Some(format!(
            "When finished, run tests and commit your changes on `{branch}`.\n{rules}\n\
             Do NOT run `git push` or open a PR yourself: Drover will leak-scan your commits, push `{branch}`, and open \
             the PR targeting `{}` with the contents of `{file}` as its body.",
            cfg.integration
        ));
    }
    let open = if cfg.provider == ProviderKind::Anvil {
        let api = super::anvil_prs_url(cfg);
        let fields = json!({"head_branch": branch, "base_branch": cfg.integration, "title": title, "issue": issue})
            .to_string()
            .replace('\'', "'\\''");
        format!(
            "Then open the PR on Anvil with `anvil prs create` (head `{branch}`, base `{}`, `--issue {issue}`, \
             `--body \"$(cat {file})\"`) or its API:\n\
             `jq -n --rawfile body {file} '{fields} + {{body: $body}}' | curl -sS -X POST {api} \
             -H 'Content-Type: application/json' --data-binary @-`\n\
             Keep `\"issue\": {issue}` so Anvil links the PR to the issue.",
            cfg.integration
        )
    } else {
        format!(
            "Then open a pull request targeting `{}` with the contents of `{file}` as its body.",
            cfg.integration
        )
    };
    Some(format!(
        "When finished, run tests, commit and `git push -u origin {branch}`.\n{rules}\n{open} Exit cleanly once the PR \
         is created."
    ))
}

pub(super) struct Early<'a> {
    pub(super) ctx: &'a LaneCtx<'a>,
    pub(super) worktrees: &'a dyn WorktreeManager,
    pub(super) actor: &'a str,
}

impl Early<'_> {
    fn note(&self, entry: &QueueEntry, kind: &str, data: &serde_json::Value) -> Result<()> {
        let (store, repo, issue) = (self.ctx.store, self.ctx.repo_name, Some(entry.issue));
        store.with(|s| s.append_event(repo, issue, kind, self.actor, data))?;
        Ok(())
    }

    fn say(&self, entry: &QueueEntry, report: &mut DriveReport, what: &str) {
        let line = format!("{}#{}: {what}", self.ctx.repo_name, entry.issue);
        report.actions.push(line);
    }

    fn judge(
        &self,
        gate: &Gate,
        entry: &mut QueueEntry,
        pr: &HostPr,
        cwd: &Path,
        body: &str,
    ) -> Result<Option<String>> {
        let body_digest = crate::check_runner::digest(body);
        let known = entry.workflow.body_gate.as_ref().filter(|g| g.pr == pr.number);
        if let Some(failure) = known
            .and_then(|g| g.failed.as_ref())
            .filter(|f| f.head == pr.head_sha && f.body_digest == body_digest)
        {
            return Ok(Some(failure.output.clone()));
        }
        let data = |field: &str, said: &str| json!({"pr": pr.number, "head_sha": pr.head_sha, field: said});
        match gate.check(self.ctx.cfg, self.worktrees, cwd, &pr.head_sha, body) {
            Verdict::Passed => {
                entry.workflow.body_gate = None;
                Ok(None)
            }
            Verdict::HostError(error) => {
                self.note(entry, "pr-body-gate-error", &data("error", &error))?;
                Ok(None)
            }
            Verdict::Failed(output) => {
                self.note(entry, "pr-body-gate-fail", &data("tail", &output))?;
                entry.workflow.body_gate_for(pr.number).failed = Some(BodyFailure {
                    head: pr.head_sha.clone(),
                    body_digest,
                    output: output.clone(),
                });
                Ok(Some(output))
            }
        }
    }

    fn at_pushed_head(&self, cwd: &Path, pr: &HostPr) -> bool {
        let cfg = self.ctx.cfg;
        let head = self.worktrees.checked_out_head(cfg, cwd);
        head.is_ok_and(|h| h.is_none_or(|h| h.eq_ignore_ascii_case(&pr.head_sha)))
            && self.worktrees.is_dirty(cfg, cwd).is_ok_and(|dirty| dirty != Some(true))
    }

    fn lane_pr(&self, entry: &QueueEntry, prs: &mut PrSnapshot<'_>, entries: &[QueueEntry]) -> Option<HostPr> {
        let known = match entry.pr_number {
            Some(n) => n,
            None if prs.has_open_pr_for_impl_harvest(entry, entries).ok()? => {
                super::match_eligible_pr_for_entry(entry, self.ctx.cfg, &prs.prs, entries, self.ctx.trusted_authors)?
                    .number
            }
            None => return None,
        };
        let pr = prs.host.get_pr(known).ok()?;
        let ours = pr.number == known
            && super::is_open_ready_same_repo_pr(&pr)
            && pr.base_branch == self.ctx.cfg.integration
            && pr.issue.is_none_or(|n| n == entry.issue);
        ours.then_some(pr)
    }

    pub(super) fn keeps_lane(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        prs: &mut PrSnapshot<'_>,
        entries: &[QueueEntry],
        report: &mut DriveReport,
    ) -> Result<bool> {
        let cwd = Path::new(&lane.cwd);
        let asks = matches!(entry.stage, IssueStage::Impl | IssueStage::Fix)
            && lane.state == "done"
            && !self.ctx.cfg.paused
            && !entry.has_claim()
            && entry.workflow.spike.is_none()
            && cwd.is_absolute();
        let Some(gate) = asks.then(|| Gate::find(self.ctx.cfg, cwd)).flatten() else {
            return Ok(false);
        };
        let Some(pr) = self
            .lane_pr(entry, prs, entries)
            .filter(|pr| self.at_pushed_head(cwd, pr))
        else {
            return Ok(false);
        };
        let body =
            pr_body::unpublished(cwd, &pr, entry.workflow.failed_input.as_ref()).unwrap_or_else(|| pr.body.clone());
        let seen = entry.workflow.body_gate.clone().filter(|g| g.pr == pr.number);
        let Some(output) = self.judge(&gate, entry, &pr, cwd, &body)? else {
            return Ok(false);
        };
        let now = Store::now_ts();
        if let Some(ask) = seen.as_ref().and_then(|g| g.asked.as_ref()) {
            let unread = ask.lane == lane.name
                && ask.turn_ended == lane.since
                && seen.as_ref().map(|g| &g.failed) == entry.workflow.body_gate.as_ref().map(|g| &g.failed);
            if unread {
                return Ok(now.saturating_sub(ask.sent_at) < REPLY_SECS);
            }
        }
        self.ask_lane(&gate, entry, lane, &pr, &output, report)
    }

    fn ask_lane(
        &self,
        gate: &Gate,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        pr: &HostPr,
        output: &str,
        report: &mut DriveReport,
    ) -> Result<bool> {
        if entry.workflow.body_gate_for(pr.number).requests >= MAX_REQUESTS {
            return Ok(false);
        }
        let text = format!(
            "drover: your turn ended, but the body of PR #{} fails `{GATE}` at the pushed head `{}`, so the official \
             check has not started.\n```\n{output}\n```\n{}",
            pr.number,
            pr.head_sha,
            correction(gate, self.ctx.cfg)
        );
        if let Err(err) = crate::cloud::tell(self.ctx.lanes, (self.ctx.cfg, self.ctx.cloud), entry, &lane.name, &text) {
            self.say(
                entry,
                report,
                &format!("could not ask lane {} for a PR body: {err:#}", lane.name),
            );
            return Ok(false);
        }
        let now = Store::now_ts();
        let state = entry.workflow.body_gate_for(pr.number);
        state.requests = state.requests.saturating_add(1);
        state.asked = Some(BodyAsk {
            lane: lane.name.clone(),
            turn_ended: lane.since,
            sent_at: now,
        });
        let asked = state.requests;
        entry.waiting = Some(format!(
            "asked the lane to correct the PR body ({asked}/{MAX_REQUESTS})"
        ));
        entry.updated_at = now;
        self.ctx.store.with(|s| s.queue_save_drive(entry))?;
        let data = json!({"pr": pr.number, "head_sha": pr.head_sha, "lane": lane.name, "request": asked});
        self.note(entry, "pr-body-asked", &data)?;
        self.say(
            entry,
            report,
            &format!("asked lane {} to correct the body of PR #{}", lane.name, pr.number),
        );
        Ok(true)
    }

    pub(super) fn before_check(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        pr: &HostPr,
        cwd: &Path,
        sync: &pr_body::Sync,
        judged: bool,
        report: &mut DriveReport,
        opened: &mut Vec<AskRecord>,
    ) -> Result<Step> {
        if let pr_body::Sync::Deferred { error, .. } = sync {
            let state = entry.workflow.body_gate_for(pr.number);
            state.push_tries = state.push_tries.saturating_add(1);
            let tries = state.push_tries;
            if tries >= MAX_PUSHES {
                let why = format!(
                    "could not be updated after {tries} tries: {}",
                    self.ctx.cfg.scrub(error)
                );
                self.ask_owner(entry, expected, pr, &why, report, opened)?;
                return Ok(Step::Wait);
            }
            let pause = PUSH_PAUSE_SECS.saturating_mul(i64::from(tries));
            state.push_at = Store::now_ts().saturating_add(pause);
            entry.waiting = Some(push_wait(tries));
            entry.updated_at = Store::now_ts();
            self.ctx.store.with(|s| s.queue_save_drive_expected(entry, expected))?;
            return Ok(Step::Wait);
        }
        if let Some(state) = entry.workflow.body_gate.as_mut() {
            (state.push_tries, state.push_at) = (0, 0);
        }
        let Some(gate) = Gate::find(self.ctx.cfg, cwd).filter(|_| !judged) else {
            return Ok(Step::Check);
        };
        let Some(output) = self.judge(&gate, entry, pr, cwd, &pr.body)? else {
            return Ok(Step::Check);
        };
        self.say(
            entry,
            report,
            &format!("PR #{} body fails {GATE}, checks not started", pr.number),
        );
        if entry.workflow.body_gate_for(pr.number).requests < MAX_REQUESTS {
            return Ok(Step::Fix(output));
        }
        let why = format!("still fails `{GATE}` after {MAX_REQUESTS} requests to correct it:\n{output}\n");
        self.ask_owner(entry, expected, pr, &why, report, opened)?;
        Ok(Step::Wait)
    }

    pub(super) fn fits_batch(&self, entry: &mut QueueEntry, pr: &HostPr, cwd: &Path) -> Result<bool> {
        let Some(gate) = Gate::find(self.ctx.cfg, cwd).filter(|_| self.at_pushed_head(cwd, pr)) else {
            return Ok(true);
        };
        let before = entry.workflow.body_gate.clone();
        let fits = self.judge(&gate, entry, pr, cwd, &pr.body)?.is_none();
        if entry.workflow.body_gate != before {
            self.ctx.store.with(|s| s.queue_save_drive(entry))?;
        }
        Ok(fits)
    }

    fn ask_owner(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        pr: &HostPr,
        why: &str,
        report: &mut DriveReport,
        opened: &mut Vec<AskRecord>,
    ) -> Result<()> {
        let (repo, issue) = (self.ctx.repo_name, entry.issue);
        let question = format!(
            "{repo}#{issue}: the body of PR #{} {why}\nHow should we proceed?",
            pr.number
        );
        let options = [RETRY_BODY_OPTION.to_string(), PARK_FOR_INSPECTION_OPTION.to_string()];
        let pending = PendingDriveAsk::Standard {
            kind: BODY_ASK_KIND,
            question: &question,
            options: &options,
            images: &[],
            waiting: None,
        };
        entry.updated_at = Store::now_ts();
        let asked = self
            .ctx
            .store
            .with(|s| s.queue_save_drive_with_ask_expected(entry, expected, Some(pending), None, &[], self.actor))?;
        if let Some((ask, created)) = asked {
            self.say(entry, report, &format!("PR body needs the owner, ask {}", ask.id));
            if created {
                opened.push(ask);
            }
        }
        Ok(())
    }

    fn fix_prompt(&self, gate: &Gate, entry: &QueueEntry, pr: &HostPr, output: &str) -> String {
        format!(
            "Correct only the body of PR #{} for {}#{} on branch `{}`. Its code is not in question: do not edit, \
             commit or push anything.\nHead: {}\n\n`{GATE}` fails on the body at that head:\n```\n{output}\n```\n\
             The current body is in `{}`. Read it and the change (`git diff origin/{}...HEAD`).\n{} {}",
            pr.number,
            self.ctx.repo_name,
            entry.issue,
            pr.head_branch,
            pr.head_sha,
            pr_body::EARLY_BODY,
            self.ctx.cfg.integration,
            correction(gate, self.ctx.cfg),
            super::finish_turn(self.ctx.cfg),
        )
    }

    pub(super) fn spawn_fix(
        &self,
        entry: &mut QueueEntry,
        expected: &ExpectedPrState,
        pr: &HostPr,
        cwd: &Path,
        output: &str,
        done_issues: &HashSet<u64>,
        report: &mut DriveReport,
    ) -> Result<Option<String>> {
        let Some(gate) = Gate::find(self.ctx.cfg, cwd) else {
            return Ok(None);
        };
        pr_body::write(cwd, pr_body::EARLY_BODY, &pr.body)?;
        let prompt = self.fix_prompt(&gate, entry, pr, output);
        let req = SpawnRequest {
            expected_stage: entry.stage,
            target_stage: IssueStage::Fix,
            expected_pr: expected.clone(),
            role: "fix",
            cwd: cwd.to_path_buf(),
            prompt,
            cloud_prompt: None,
            reviewer: false,
            actor: self.actor,
        };
        let round = entry.round;
        let lane = self.ctx.claim_and_spawn(
            entry,
            req,
            done_issues,
            |e| {
                e.head_sha = Some(pr.head_sha.clone());
                e.waiting = Some(FIX_REASON.into());
                e.workflow.review_rounds.fix = None;
                let state = e.workflow.body_gate_for(pr.number);
                state.requests = state.requests.saturating_add(1);
            },
            |lane| {
                Some((
                    "spawn-fix".into(),
                    json!({"pr": pr.number, "head_sha": pr.head_sha, "round": round, "reason": FIX_REASON,
                        "lane": lane, "branch": pr.head_branch, "body_only": true}),
                ))
            },
        )?;
        if let Some(name) = &lane {
            self.say(
                entry,
                report,
                &format!("spawned lane {name} to correct the body of PR #{}", pr.number),
            );
        }
        Ok(lane)
    }
}

pub(super) fn holds_push(entry: &QueueEntry, pr: &HostPr, cwd: &Path) -> Option<String> {
    let state = entry.workflow.body_gate.as_ref().filter(|g| g.pr == pr.number)?;
    let due = state.push_at > Store::now_ts();
    (due && pr_body::unpublished(cwd, pr, entry.workflow.failed_input.as_ref()).is_some())
        .then(|| push_wait(state.push_tries))
}

pub(super) fn fix_action(entry: &QueueEntry, pr: &HostPr) -> FlowAction {
    FlowAction::SpawnFix {
        pr_number: pr.number,
        head_sha: pr.head_sha.clone(),
        next_round: entry.round,
        reason: FIX_REASON.into(),
    }
}

fn push_wait(tries: u32) -> String {
    format!("{PUSH_WAIT}, trying again ({tries}/{MAX_PUSHES})")
}

fn correction(gate: &Gate, cfg: &RepoConfig) -> String {
    format!(
        "Write the whole corrected body to `{}` and leave it uncommitted. Keep the issue link and every true part of \
         the current body. The `{}` section needs 2-4 plain sentences about this change. The head SHA in the body is \
         your evidence that you tested that exact commit: if you have not, run the tests related to the change there \
         first, and report a failure instead of naming the SHA. Then run {} until it passes, and end your turn. Drover \
         publishes the file.",
        crate::needs::LANE_BODY,
        pr_body::HUMANS_HEADING,
        gate.lane_run(cfg)
    )
}
