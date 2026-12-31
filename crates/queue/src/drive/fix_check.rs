use super::remote::{self, MOST_TESTS};
use super::{body_gate, checks, finish_turn, full_turn, pr_body};
use crate::config::RepoConfig;
use crate::model::{Failed, FailedCheck, QueueEntry};
use crate::repo_ctx::RepoConventions;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

const FULL_CHECK_AFTER: u32 = 2;
const ROLE: &str = "fix";

pub(super) struct Report {
    cwd: PathBuf,
    path: PathBuf,
    pub(super) fresh: bool,
}

impl Report {
    pub(super) fn before(cwd: &Path) -> Self {
        let path = cwd.join(remote::REPORT);
        let fresh = remote::remove(&path).is_ok();
        let cwd = cwd.to_path_buf();
        Self { cwd, path, fresh }
    }

    pub(super) fn since(cwd: &Path, start: i64) -> Self {
        let path = cwd.join(remote::REPORT);
        let written = path.metadata().and_then(|m| m.modified()).ok();
        let written = written.and_then(|at| at.duration_since(UNIX_EPOCH).ok());
        let fresh = written.is_none_or(|at| i64::try_from(at.as_secs()).is_ok_and(|at| at >= start));
        let cwd = cwd.to_path_buf();
        Self { cwd, path, fresh }
    }

    pub(super) fn came_back(&self) -> bool {
        self.fresh && self.path.is_file()
    }

    pub(super) fn failed(&self, cfg: &RepoConfig) -> Failed {
        let report = self.fresh.then(|| remote::read_json(&self.path, "Gatekeeper report"));
        let Some(Ok(report)) = report else {
            return Failed::default();
        };
        remote::failed_in(cfg, &report, &|log| self.read(log))
    }

    fn read(&self, log: &str) -> String {
        let inside = Path::new(log).components().all(|c| matches!(c, Component::Normal(_)));
        let log = inside.then(|| std::fs::read(self.cwd.join(log)).ok()).flatten();
        String::from_utf8_lossy(&log.unwrap_or_default()).into_owned()
    }
}

fn is_whole_suite(cfg: &RepoConfig, gate: &str) -> bool {
    cfg.rounds.heavy_gates().iter().any(|g| g == gate)
}

pub(super) fn handoff(cfg: &RepoConfig, entry: &QueueEntry, pr: u64, branch: &str, cwd: &Path) -> String {
    let body = crate::needs::LANE_BODY;
    let steps = steps(cfg, entry, pr, cwd);
    let gated = body_gate::lane_note(cfg, cwd);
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

fn steps(cfg: &RepoConfig, entry: &QueueEntry, pr: u64, cwd: &Path) -> String {
    light_steps(cfg, entry, pr, cwd).unwrap_or_else(|| full_steps(cfg, entry.issue))
}

pub(super) fn steps_there(cfg: &RepoConfig, entry: &QueueEntry, pr: u64, cwd: &Path) -> String {
    let mut there = cfg.clone();
    there.rounds.turns = None;
    steps(&there, entry, pr, cwd)
}

pub(super) fn gate_run(tool: &str, only: &str, integration: &str) -> String {
    let body = crate::needs::LANE_BODY;
    format!("`GATEKEEPER_HEAD=$(git rev-parse HEAD) {tool}{only} --base origin/{integration} --pr-body {body}`")
}

fn full_run(cfg: &RepoConfig, issue: u64, tool: &str) -> String {
    let turn = full_turn::prefix(cfg, ROLE, issue);
    gate_run(&format!("{turn}{tool}"), "", &cfg.integration)
}

fn full_steps(cfg: &RepoConfig, issue: u64) -> String {
    let run = full_run(cfg, issue, &crate::needs::gatekeeper_check_cmd());
    let turns = full_turn::note(cfg, ROLE, issue);
    format!(
        "Run the repo's check command. For Gatekeeper use {run}.{turns} Fix failures locally, including \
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
    let failed = failed_step(cfg, last, &tool, &run);
    let core = run(" --pack core");
    let rounds = last.map_or(0, |f| f.fix_rounds);
    let end = if rounds >= FULL_CHECK_AFTER {
        format!(
            "4. The official check failed on the last {rounds} fix rounds, so once steps 1 to 3 pass, run the full \
             check once: {}. If it fails, fix what it names, commit, and repeat steps 1 to 3 plus one `--gate` run \
             for each gate it named{}. Do not run the full check a second time.{}",
            full_run(cfg, entry.issue, &tool),
            except_suites(cfg),
            full_turn::note(cfg, ROLE, entry.issue)
        )
    } else {
        "Beyond these steps, run neither the full check nor the whole test suite: the official check is the only full \
         run."
            .to_string()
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

fn failed_step(cfg: &RepoConfig, last: Option<&FailedCheck>, tool: &str, run: &dyn Fn(&str) -> String) -> String {
    let Some(last) = last.filter(|f| !f.gates.is_empty()) else {
        return unnamed_step(cfg, tool);
    };
    let (suites, light): (Vec<&String>, Vec<&String>) = last.gates.iter().partition(|g| is_whole_suite(cfg, g));
    let mut failed = Vec::new();
    if !light.is_empty() {
        let runs: Vec<String> = light.iter().map(|g| run(&format!(" --gate '{g}'"))).collect();
        failed.push(format!(
            "The gates that failed in the last official check:\n{}",
            runs.join("\n")
        ));
    }
    if !suites.is_empty() {
        failed.push(failed_tests(&suites, &last.tests));
    }
    failed.join("\n")
}

fn unnamed_step(cfg: &RepoConfig, tool: &str) -> String {
    let suites = match cfg.rounds.heavy_gates() {
        [] => String::new(),
        suites => format!(", nor a gate that runs the whole test suite ({})", quoted(suites)),
    };
    format!(
        "No failed gate is on record from the last official check. If the findings above show a failing command, rerun \
         that one. In this step, never rerun the full check (`{tool}` on all gates){suites}, even if the findings name \
         it as the command that failed. Then fix what its output shows, and run only the tests it names as failed."
    )
}

fn quoted(gates: &[impl AsRef<str>]) -> String {
    let gates: Vec<_> = gates.iter().map(|g| format!("`{}`", g.as_ref())).collect();
    gates.join(", ")
}

fn failed_tests(suites: &[&String], tests: &BTreeMap<String, Vec<String>>) -> String {
    let named = |gate: &&String| match tests.get(*gate) {
        None => format!(
            "Of `{gate}` Drover has no list, so take their names from the findings above or the gate's log. If neither \
             names a test, fix what they show and go on."
        ),
        Some(tests) => {
            let more = if tests.len() < MOST_TESTS {
                ""
            } else {
                "\nThere may be more of them: the gate's log on the machine that ran the check names them all."
            };
            format!("Of `{gate}`:\n- {}{more}", tests.join("\n- "))
        }
    };
    let list: Vec<_> = suites.iter().map(named).collect();
    format!(
        "Failed in the last official check, but too heavy for this light check: {}. Each runs the whole test suite, so \
         do not run it on its own, whatever rerun command the findings give. The official check runs it. Run only the \
         tests that failed, by name.\n{}",
        quoted(suites),
        list.join("\n")
    )
}

fn except_suites(cfg: &RepoConfig) -> String {
    match cfg.rounds.heavy_gates() {
        [] => String::new(),
        suites => format!(" (of {}, only the tests that failed, by name)", suites.join(", ")),
    }
}

#[cfg(test)]
mod tests;
