use super::rig::{Rig, GATE};
use crate::config::ProviderKind;
use crate::model::IssueStage;
use anyhow::Result;

const FLAKE: &str = "test -e ../flaked || { touch ../flaked; echo flake; exit 1; }";

fn anvil(batch_max: Option<usize>, gate: &str) -> Result<Rig> {
    let mut rig = Rig::new(batch_max, gate)?;
    let repo = rig.repo_mut()?;
    repo.provider = ProviderKind::Anvil;
    repo.ci_flaky_retries = 0;
    rig.restart()?;
    Ok(rig)
}

pub(super) fn end_lanes(rig: &Rig) -> Result<()> {
    let live = rig.lanes.with_state(|s| {
        let running = s.lanes.values().filter(|l| l.state == "running");
        running.map(|l| (l.name.clone(), l.role.clone())).collect::<Vec<_>>()
    })?;
    for (name, role) in live {
        let said = match role.as_deref() {
            Some("review") => "fine\nVERDICT: PASS",
            _ => "nothing to change",
        };
        rig.lanes.finish_lane(&name, 0, said)?;
    }
    Ok(())
}

fn story(rig: &Rig, issue: u64) -> Result<Vec<String>> {
    for _ in 0..10 {
        rig.drive()?;
        end_lanes(rig)?;
    }
    let mut own = rig.events()?;
    own.retain(|e| e.issue == Some(issue));
    let mut kinds: Vec<String> = own.into_iter().map(|e| e.kind).collect();
    kinds.retain(|k| k.starts_with("checks-") || k.starts_with("spawn-") || k == "merged");
    Ok(kinds)
}

#[test]
fn a_flaky_check_is_run_again_after_a_fix_that_changed_nothing() -> Result<()> {
    for batch_max in [None, Some(4)] {
        let rig = anvil(batch_max, FLAKE)?;
        let issue = rig.reviewed("a.txt", "a")?;
        assert_eq!(
            story(&rig, issue)?,
            [
                "checks-started",
                "checks-fail",
                "spawn-fix",
                "checks-started",
                "checks-pass",
                "spawn-review",
                "merged"
            ],
            "{batch_max:?}"
        );
        let entry = rig.entry(issue)?;
        assert_eq!((entry.stage, entry.round, rig.runs()), (IssueStage::Merged, 1, 2));
    }
    Ok(())
}

#[test]
fn a_second_failure_with_nothing_changed_asks_the_owner() -> Result<()> {
    for batch_max in [None, Some(4)] {
        let rig = anvil(batch_max, "false")?;
        let issue = rig.reviewed("a.txt", "a")?;
        assert_eq!(
            story(&rig, issue)?,
            [
                "checks-started",
                "checks-fail",
                "spawn-fix",
                "checks-started",
                "checks-fail"
            ],
            "{batch_max:?}"
        );
        assert_eq!(rig.runs(), 2);
        let asks = rig.svc()?.list_asks(Some("demo"), true)?;
        let questions: Vec<&str> = asks.iter().map(|a| a.question.as_str()).collect();
        assert!(
            matches!(questions[..], [q] if q.contains("failed again with unchanged code and PR description")),
            "{questions:?}"
        );
    }
    Ok(())
}

#[test]
fn a_pr_that_owes_a_recheck_joins_no_batch() -> Result<()> {
    let rig = anvil(Some(4), &format!("{FLAKE}; {GATE}"))?;
    let failed = rig.reviewed("a.txt", "a")?;
    rig.drive_times(2)?;
    assert_eq!(rig.entry(failed)?.stage, IssueStage::Fix);
    let ready = [rig.reviewed("b.txt", "b")?, rig.reviewed("c.txt", "c")?];
    end_lanes(&rig)?;
    rig.drive()?;
    let batches = rig.svc()?.with_store(|s| s.batches("demo"))?;
    let members: Vec<u64> = batches.iter().flat_map(|b| b.members.iter().map(|m| m.issue)).collect();
    assert_eq!(members, ready);
    story(&rig, failed)?;
    rig.assert_landed(&ready)?;
    assert_eq!(rig.entry(failed)?.stage, IssueStage::Merged);
    rig.assert_only_checked_heads_pass()
}

#[test]
fn a_body_left_after_the_recheck_passed_is_not_published_unchecked() -> Result<()> {
    let rig = anvil(Some(4), FLAKE)?;
    let issue = rig.reviewed("a.txt", "a")?;
    rig.drive_times(2)?;
    end_lanes(&rig)?;
    rig.drive()?;
    assert_eq!((rig.runs(), rig.count("checks-pass")?), (2, 1));
    let checked = rig.member_pr(issue)?.body;
    rig.leave_body(issue, "later words")?;
    rig.drive()?;
    assert_eq!(rig.count("spawn-review")?, 1);
    assert_eq!(rig.member_pr(issue)?.body, checked);
    Ok(())
}

#[test]
fn a_fix_lane_gets_the_failed_gates_and_the_full_check_after_two_failed_rounds() -> Result<()> {
    let mut rig = anvil(None, "false")?;
    let red = r#"{"jobs":[{"gates":[{"id":"core/pin","outcome":{"passed":{}}},{"id":"rust/test","outcome":{"failed":{"exit":1}}},
        {"id":"rust/deep","outcome":"over-budget"},{"id":"x'; y","outcome":{"failed":{}}},{"id":"local/acme","outcome":{"failed":{}}}]}]}"#;
    let report = rig.dir.join("report.json");
    std::fs::write(&report, red)?;
    let repo = rig.repo_mut()?;
    (repo.rounds.light_fix_checks, repo.max_rounds) = (true, 5);
    repo.private_names = vec!["acme".into()];
    rig.commit("origin/staging", "staging", ".gitignore", "target/\n")?;
    rig.gate_script(&format!(
        "#!/bin/sh\nmkdir -p target/gatekeeper\ncp '{}' target/gatekeeper/report.json\nexit 1\n",
        report.display()
    ))?;
    let issue = rig.reviewed("a.txt", "a")?;
    let branch = format!("drover/issue-{issue}");
    let mut seen = Vec::new();
    for round in 1..=3 {
        rig.drive_times(2)?;
        assert_eq!(rig.entry(issue)?.round, round);
        let events = rig.events()?;
        let fail = events
            .iter()
            .rfind(|e| e.kind == "checks-fail")
            .map(|e| e.data["failed_gates"].clone());
        let prompt = rig
            .lanes
            .with_state(|s| s.spawned.last().map_or_default(|l| l.prompt.clone()))?;
        let named = ["rust/deep", "rust/test"].map(|g| prompt.contains(&format!("--gate '{g}' --base")));
        seen.push((fail, named, prompt.contains("run the full check once")));
        if round == 2 {
            std::fs::remove_file(&report)?;
        }
        rig.commit(&format!("origin/{branch}"), &branch, &format!("fix-{round}"), "x")?;
        end_lanes(&rig)?;
    }
    let both = Some(serde_json::json!(["rust/deep", "rust/test"]));
    let none = Some(serde_json::json!([]));
    assert_eq!(
        seen,
        [
            (both.clone(), [true; 2], false),
            (both, [true; 2], false),
            (none, [false; 2], true)
        ]
    );
    Ok(())
}
