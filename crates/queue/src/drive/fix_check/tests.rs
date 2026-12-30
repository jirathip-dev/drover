use super::{handoff, Report, MOST_TESTS};
use crate::config::runners::RunnerName;
use crate::config::RepoConfig;
use crate::drive::checks::repeat::tests::Rig;
use crate::drive::findings_section;
use crate::drive::remote;
use crate::model::{CheckState, Failed, IssueStage};
use crate::needs;
use crate::scratch::ScratchDir;
use crate::test_support::sample_entry;
use anyhow::{Context, Result};
use serde_json::json;
use std::path::Path;

const LOG: &str = "target/gatekeeper/rust-test.log";
const FULL: &str = "run the full check once";

fn light(suites: &[&str]) -> RepoConfig {
    let mut cfg = RepoConfig {
        check_cmd: Some(needs::gatekeeper_check_cmd()),
        ..RepoConfig::default()
    };
    cfg.rounds.light_fix_checks = true;
    cfg.rounds.whole_suite_gates = own(suites);
    cfg
}

fn own(names: &[&str]) -> Vec<String> {
    names.iter().map(ToString::to_string).collect()
}

fn prompt(cfg: &RepoConfig, gates: &[&str], tests: &[(&str, &[&str])], rounds: u32) -> String {
    let tests = tests.iter().map(|(gate, t)| (gate.to_string(), own(t))).collect();
    let failed = Failed::new(own(gates), tests);
    let mut entry = sample_entry(1, IssueStage::Fix);
    for _ in 0..rounds {
        entry.workflow.start_fix_round();
        entry.workflow.record_failed_check(7, 1, &failed);
    }
    handoff(cfg, &entry, 7, "drover/issue-1", Path::new("/nowhere"))
}

fn shows(said: &str, parts: &[&str], never: &[&str]) {
    let parts = parts.iter().map(|part| (part, true));
    for (part, shown) in parts.chain(never.iter().map(|part| (part, false))) {
        assert_eq!(said.contains(part), shown, "{part:?} in:\n{said}");
    }
}

fn rig(gates: &[(&str, &str)], retries: u32) -> Result<Rig> {
    let mut rig = Rig::new(gates)?;
    let suites: Vec<_> = gates.iter().map(|(gate, _)| *gate).collect();
    rig.cfg.rounds = light(&suites).rounds;
    rig.cfg.check_cmd = Some(needs::gatekeeper_check_cmd());
    rig.cfg.ci_flaky_retries = retries;
    Ok(rig)
}

fn handed(rig: &Rig, runner: RunnerName, command: String) -> Result<String> {
    assert_eq!(rig.check(runner, command)?, CheckState::Fail);
    let entry = rig.store.queue_get("demo", 1)?.context("no entry")?;
    let steps = handoff(&rig.cfg, &entry, 10, "drover/issue-1", &rig.cwd);
    Ok(format!("{}\n{steps}", findings_section(&entry, &rig.head)))
}

#[test]
fn issue_531_a_failed_whole_suite_gate_is_not_asked_for_but_its_failed_tests_are() {
    let cfg = light(&["rust/test"]);
    let tests = [("rust/test", &["demo rows::parse", "demo rows::print"][..])];
    let whole = "--gate 'rust/test'";
    let named = [
        "by name.\nOf `rust/test`:\n- demo rows::parse\n- demo rows::print\n2. ",
        "--gate 'core/pr-body' --base",
        "run neither the full check nor the whole test suite",
    ];
    let said = prompt(&cfg, &["core/pr-body", "rust/test"], &tests, 1);
    shows(&said, &named, &[whole, "There may be more", FULL]);

    let unnamed = prompt(&cfg, &["rust/test"], &[], 1);
    shows(&unnamed, &["take their names from the findings above"], &["--gate"]);

    let many = vec!["demo rows::parse"; MOST_TESTS];
    let cut = prompt(&cfg, &["rust/test"], &[("rust/test", &many)], 1);
    shows(&cut, &["There may be more"], &[]);

    let later = prompt(&cfg, &["rust/test"], &tests, 2);
    let except = "(of rust/test, only the tests that failed, by name)";
    shows(&later, &[FULL, except], &[whole]);
}

#[test]
fn issue_531_failed_tests_come_from_the_log_of_a_whole_suite_gate_only() -> Result<()> {
    let dir = ScratchDir::new("failed-tests")?;
    std::fs::create_dir_all(dir.join(needs::GATE_DIR))?;
    let log = "    failed: printed by a test\n12 tests · 2 run 3 times\nfailed: demo a::b in all 3 runs\n\
               failed: demo waits in all rooms\nflaky: demo c::d passed 1 of 3 runs\nfailed: demo acme::e\n\
               warn: over 10 s, not listed: demo f::g 12.0 s\n";
    std::fs::write(dir.join(LOG), log)?;
    let mut cfg = light(&["rust/test"]);
    cfg.private_names = vec!["acme".into()];
    let mut off = cfg.clone();
    off.rounds.light_fix_checks = false;
    let red = json!({"failed": {"exit": 1}});
    for (gate, log) in [("rust/test", LOG), ("core/arch", LOG), ("rust/test", "../x.log")] {
        let report = Report::before(&dir);
        let rows = json!({"jobs": [{"gates": [{"id": gate, "outcome": red, "log": log}]}]});
        std::fs::write(dir.join(remote::REPORT), rows.to_string())?;
        let failed = report.failed(&cfg);
        assert_eq!(Report::since(&dir, 0).failed(&cfg), failed, "a check taken back");
        assert_eq!(failed.gates, [gate]);
        let hidden = cfg.scrub("demo acme::e");
        let all = [&hidden, "demo a::b", "demo c::d", "demo waits in all rooms"];
        let named = (gate, log) == ("rust/test", LOG);
        let all = named.then(|| (gate.to_string(), own(&all)));
        assert_eq!(failed.tests, all.into_iter().collect(), "{gate} {log}");
        let off = report.failed(&off);
        assert_eq!((off.gates, off.tests.len()), (own(&[gate]), 0), "light checks are off");
    }
    Ok(())
}

#[test]
fn issue_531_each_suite_keeps_its_own_tests_or_its_own_fallback() -> Result<()> {
    let rig = rig(&[("rust/test", "red"), ("swift/test", "red")], 0)?;
    rig.logs("rust/test", "failed: demo rows::parse\n")?;
    rig.logs("swift/test", "error: it broke\n")?;
    let said = handed(&rig, RunnerName::Local, rig.command())?;
    let list = "Of `rust/test`:\n- demo rows::parse\nOf `swift/test` Drover has no list, so take their names";
    shows(&said, &[list], &["--gate"]);
    Ok(())
}

fn hands_over(runner: RunnerName, says: &str, light_checks: bool) -> Result<()> {
    let slow = "warn: over 10 s, not listed: demo slow::one 12.0 s\n".repeat(216);
    let mut rig = rig(&[("rust/test", says)], u32::from(says.contains(' ')))?;
    rig.cfg.rounds.light_fix_checks = light_checks;
    rig.cfg.private_names = vec!["acme".into()];
    let log = format!("failed: demo rows::parse\nfailed: demo acme::e\n{slow}");
    rig.logs("rust/test", &log)?;
    let said = handed(&rig, runner, rig.command())?;
    let list = format!("\n- {}\n- demo rows::parse\n", rig.cfg.scrub("demo acme::e"));
    assert_eq!(said.contains(&list), light_checks, "{said}");
    shows(&said, &[], &["acme", "--gate 'rust/test'"]);
    let tail = rig.events("checks-fail")?.remove(0)["tail"].to_string();
    shows(&tail, &["slow::one"], &["rows::parse"]);
    let kept = rig.store.queue_get("demo", 1)?.and_then(|e| e.workflow.failed_check);
    assert_eq!(kept.context("no failed check")?.tests.is_empty(), !light_checks);
    Ok(())
}

#[test]
fn issue_531_a_local_check_hands_its_failed_tests_to_the_fix_lane() -> Result<()> {
    hands_over(RunnerName::Local, "red", true)?;
    hands_over(RunnerName::Local, "red red", true)
}

#[test]
fn issue_531_a_remote_check_hands_over_failed_tests_that_its_output_no_longer_shows() -> Result<()> {
    hands_over(RunnerName::Runners, "red", true)?;
    hands_over(RunnerName::Runners, "red", false)
}

#[test]
fn issue_531_a_remote_repeat_hands_over_its_failed_tests() -> Result<()> {
    hands_over(RunnerName::Runners, "red red", true)
}

#[test]
fn issue_531_a_missing_report_never_leads_back_to_the_full_check() -> Result<()> {
    for lose in ["rm", "printf { >"] {
        let rig = rig(&[("rust/test", "pass")], 0)?;
        let command = format!("{} && {lose} {} && false", rig.command(), remote::REPORT);
        let said = handed(&rig, RunnerName::Local, command.clone())?;
        let found = format!("Check command `{command}` failed");
        let tool = needs::gatekeeper_check_cmd();
        let never =
            format!("never rerun the full check (`{tool}` on all gates), nor a gate that runs the whole test suite");
        let suite = "the whole test suite (`rust/test`), even if the findings name it as the command that failed";
        let record = "No failed gate is on record";
        shows(&said, &[&found, record, &never, suite], &[FULL, "--gate"]);
    }
    Ok(())
}
