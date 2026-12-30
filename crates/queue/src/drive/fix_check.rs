use super::{body_gate, checks, finish_turn, pr_body, remote};
use crate::config::RepoConfig;
use crate::model::QueueEntry;
use crate::repo_ctx::RepoConventions;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const FULL_CHECK_AFTER: u32 = 2;

pub(super) struct Report {
    path: PathBuf,
    pub(super) fresh: bool,
}

impl Report {
    pub(super) fn before(cwd: &Path) -> Self {
        let path = cwd.join(remote::REPORT);
        let fresh = remote::remove(&path).is_ok();
        Self { path, fresh }
    }

    pub(super) fn since(cwd: &Path, start: i64) -> Self {
        let path = cwd.join(remote::REPORT);
        let written = path.metadata().and_then(|m| m.modified()).ok();
        let written = written.and_then(|at| at.duration_since(UNIX_EPOCH).ok());
        let fresh = written.is_none_or(|at| i64::try_from(at.as_secs()).is_ok_and(|at| at >= start));
        Self { path, fresh }
    }

    pub(super) fn came_back(&self) -> bool {
        self.fresh && self.path.is_file()
    }

    pub(super) fn failed_gates(&self, cfg: &RepoConfig) -> Vec<String> {
        if !self.fresh {
            return Vec::new();
        }
        let Ok(report) = remote::read_json(&self.path, "Gatekeeper report") else {
            return Vec::new();
        };
        let Ok(rows) = remote::rows(&report) else {
            return Vec::new();
        };
        let failed: BTreeSet<&str> = rows
            .filter(|row| {
                row.get("outcome")
                    .is_some_and(|o| o == "over-budget" || o.get("failed").is_some())
            })
            .filter_map(|row| row.get("id")?.as_str())
            .filter(|id| remote::is_gate_id(id) && cfg.scrub(id) == *id)
            .collect();
        failed.into_iter().map(String::from).collect()
    }
}

pub(super) fn handoff(cfg: &RepoConfig, entry: &QueueEntry, pr: u64, branch: &str, cwd: &Path) -> String {
    let body = crate::needs::LANE_BODY;
    let light = light_steps(cfg, entry, pr, cwd);
    let gated = body_gate::lane_note(cfg, cwd);
    let steps = light.unwrap_or_else(|| full_steps(&cfg.integration));
    let commit_step = if cfg.drover_pushes() {
        format!(
            "Commit on `{branch}` (do NOT run `git push`: Drover will leak-scan and push `{branch}` after you finish)."
        )
    } else {
        format!("Commit and push to `{branch}`. Before finishing, check the exact pushed HEAD.")
    };
    format!(
        "{commit_step}\n\
         Update the full PR body in `{body}` with the current SHA (`git rev-parse HEAD`) and test evidence. \
         Preserve the issue link and human summary. Leave this file uncommitted for Drover to publish before checks.{gated}\n\
         {steps} {} Report the final SHA and results, or the exact blocker.",
        finish_turn(cfg)
    )
}

pub(super) fn gate_run(tool: &str, only: &str, integration: &str) -> String {
    let body = crate::needs::LANE_BODY;
    format!("`GATEKEEPER_HEAD=$(git rev-parse HEAD) {tool}{only} --base origin/{integration} --pr-body {body}`")
}

fn full_steps(integration: &str) -> String {
    let run = gate_run(&crate::needs::gatekeeper_check_cmd(), "", integration);
    format!(
        "Run the repo's check command. For Gatekeeper use {run}. Fix failures locally, including \
         core/duplication, rust/complexity, core/test-health and core/pr-body. After any new commit, refresh \
         the SHA and rerun checks until green."
    )
}

fn light_steps(cfg: &RepoConfig, entry: &QueueEntry, pr: u64, cwd: &Path) -> Option<String> {
    if !cfg.rounds.light_fix_checks {
        return None;
    }
    let configured = RepoConventions::load(cwd).resolve_check_cmd(cfg.check_cmd.as_deref(), cwd)?;
    let tool = checks::gatekeeper_in(&pr_body::gate_command(cfg, &configured))?;
    let run = |only: &str| gate_run(&tool, only, &cfg.integration);
    let last = entry.workflow.failed_check.as_ref().filter(|f| f.pr == pr);
    let gates = last.map_or(&[][..], |f| &f.gates);
    let failed = if gates.is_empty() {
        "No failed gate is on record from the last official check. If the findings above show a failing command, \
         rerun that one."
            .to_string()
    } else {
        let runs: Vec<String> = gates.iter().map(|g| run(&format!(" --gate '{g}'"))).collect();
        format!("The gates that failed in the last official check:\n{}", runs.join("\n"))
    };
    let core = run(" --pack core");
    let rounds = last.map_or(0, |f| f.fix_rounds);
    let end = if rounds >= FULL_CHECK_AFTER {
        format!(
            "4. The official check failed on the last {rounds} fix rounds, so once steps 1 to 3 pass, run the full \
             check once: {}. If it fails, fix what it names, commit, and repeat steps 1 to 3 plus one `--gate` run \
             for each gate it named. Do not run the full check a second time.",
            run("")
        )
    } else {
        "Do not run the full check or the whole test suite: the official check is the only full run.".to_string()
    };
    Some(format!(
        "Run this light check on that HEAD. It does not count for the merge.\n\
         1. {failed}\n\
         2. The cheap core gates: {core}. They cover core/pr-body, core/duplication, core/test-health, \
         core/test-sleeps and core/ratchet.\n\
         3. Tests related to your change, with the repo's own quick command if its instructions name one.\n\
         Fix failures locally. After any new commit, refresh the SHA and repeat these steps until they pass.\n\
         {end}"
    ))
}
