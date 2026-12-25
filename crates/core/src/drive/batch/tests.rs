mod guards;
mod recheck;
mod rig;

use super::{host_fault, member_notes, Batch, CheckRun, Member, Phase, Step};
use crate::config::runners::RunnerName;
use crate::config::ProviderKind;
use crate::db::Store;
use crate::host::RepoHost;
use crate::model::IssueStage;
use anyhow::{anyhow, ensure, Result};
use rig::{git, Crash, Rig, GATE};
use std::path::Path;
use std::sync::atomic::Ordering;

fn member(n: u64) -> Member {
    Member {
        issue: n,
        pr: n * 10,
        head: format!("{n:040x}"),
        branch: format!("drover/issue-{n}"),
        title: format!("Change {n}"),
        body: format!("Fixes #{n}"),
        commit: format!("{:040x}", n * 100),
        guarded: false,
        commented: false,
        close_failed: false,
        done: false,
    }
}

fn batch(size: u64) -> Batch {
    Batch {
        repo: "demo".into(),
        id: "b1".into(),
        base: "f".repeat(40),
        members: (1..=size).map(member).collect(),
        phase: Phase::Checking,
        good: 0,
        bad: None,
        log: String::new(),
        measured: false,
        pr: None,
        errors: 0,
        retry_at: 0,
        tree_checked: false,
        failed_gates: vec![],
    }
}

fn split(size: u64, first_bad: usize) -> (usize, Option<usize>) {
    let mut b = batch(size);
    let mut checks = 0;
    loop {
        match b.step() {
            Step::Land => return (checks, None),
            Step::Culprit(index) => return (checks, Some(index)),
            Step::Check(count) => {
                checks += 1;
                if count > first_bad {
                    b.bad = Some(count);
                } else {
                    b.good = count;
                }
            }
        }
    }
}

#[test]
fn splitting_names_the_first_bad_member_in_few_checks() {
    assert_eq!(split(4, 9), (1, None));
    for size in 2..=9_usize {
        for bad in 0..size {
            let (checks, found) = split(u64::try_from(size).unwrap_or(0), bad);
            assert_eq!(found, Some(bad), "{size} members, {bad} bad");
            assert!(checks <= 5, "{checks} checks for {size} members");
        }
    }
}

#[test]
fn only_host_trouble_counts_as_a_host_fault() {
    let cwd = std::env::temp_dir();
    let run = |code, tail: &str| CheckRun {
        code,
        tail: tail.into(),
    };
    for bad in [
        run(None, ""),
        run(Some(137), "Killed: 9"),
        run(
            Some(1),
            "x\ngatekeeper: /w/a.log: No space left on device (os error 28)",
        ),
        run(
            Some(1),
            "gatekeeper: /w/target/gatekeeper/rust-test.log: No such file or directory",
        ),
    ] {
        assert!(host_fault(&bad, &cwd).is_some(), "{bad:?}");
    }
    assert!(host_fault(&run(Some(1), "test failed"), Path::new("/no/such/worktree")).is_some());
    for real in [
        run(Some(1), "assertion failed"),
        run(Some(101), "src/lib.rs: No such file or directory"),
        run(Some(2), ""),
    ] {
        assert_eq!(host_fault(&real, &cwd), None, "{real:?}");
    }
}

#[test]
fn the_batch_body_names_its_head_members_and_has_one_human_summary() -> Result<()> {
    let mut b = batch(3);
    let first = b.members.first_mut().ok_or_else(|| anyhow!("empty"))?;
    first.body = "Fixes #1\n\n## For humans\nown words\n\n## Mockup check\nmatches".into();
    let body = b.body(2)?;
    assert!(body.contains(b.head(2)?) && !body.contains(b.head(3)?), "{body}");
    assert!(
        body.contains("Closes #1\nCloses #2\n") && !body.contains("#3"),
        "{body}"
    );
    assert_eq!(body.matches("## For humans").count(), 1);
    assert!(
        body.contains("## Mockup check\nmatches") && !body.contains("own words"),
        "{body}"
    );
    assert_eq!(member_notes(&member(4), 5), "\n## From PR #40\n\nFixes\n");
    Ok(())
}

#[test]
fn a_green_batch_lands_every_member_from_one_check() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [
        rig.reviewed("a.txt", "a")?,
        rig.reviewed("b.txt", "b")?,
        rig.reviewed("c.txt", "c")?,
    ];
    rig.drive()?;
    let waiting = rig.svc()?.waiting(Some("demo"))?;
    let why = waiting.first().map_or_default(|w| w.why.clone());
    ensure!(
        waiting.iter().all(|w| w.why.contains("in batch ")) && why.contains(&format!("#{}", issues[1])),
        "{waiting:?}"
    );
    let actions = rig.drive()?;
    rig.assert_landed(&issues)?;
    rig.assert_only_checked_heads_pass()?;
    assert_eq!((rig.runs(), rig.merged_prs()?.len()), (1, 1));
    assert_eq!(actions.iter().filter(|a| a.contains("merged PR #")).count(), 3);
    assert!(rig.no_batch_left()?);
    let events = rig.events()?;
    let head = |kind: &str| {
        let e = events.iter().find(|e| e.kind == kind)?;
        e.data.get("head_sha")?.as_str().map(String::from)
    };
    let checked = head("batch-checks-pass").ok_or_else(|| anyhow!("no pass"))?;
    assert_eq!(head("batch-landed").as_ref(), Some(&checked));
    assert_eq!(rig.merged_prs()?.first().map(|m| m.1.clone()), Some(checked.clone()));
    let tree = |rev: &str| git(&rig.host.origin, &["rev-parse", &format!("{rev}^{{tree}}")]);
    assert_eq!(tree("refs/heads/staging")?, tree(&checked)?);
    assert_eq!(rig.count("batch-tree-mismatch")?, 0);
    Ok(())
}

#[test]
fn a_host_that_can_close_prs_closes_the_members() -> Result<()> {
    let rig = Rig::new(Some(2), GATE)?;
    rig.host.fake.with_state(|s| s.closes_prs = true)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive_times(2)?;
    rig.assert_landed(&issues)?;
    assert_eq!(rig.member_pr(issues[0])?.state, "closed");
    Ok(())
}

#[test]
fn one_culprit_gets_the_fix_round_and_the_others_land() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let good = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    let bad = rig.reviewed("bad.txt", "x")?;
    let last = rig.reviewed("d.txt", "d")?;
    rig.drive_times(6)?;
    rig.assert_landed(&good)?;
    rig.assert_landed(&[last])?;
    rig.assert_only_checked_heads_pass()?;
    let entry = rig.entry(bad)?;
    assert_eq!((entry.stage, entry.round), (IssueStage::Fix, 1));
    let spawned = rig.lanes.with_state(|s| s.spawned.clone())?;
    assert_eq!(spawned.iter().map(|s| s.issue).collect::<Vec<_>>(), vec![bad]);
    assert!(
        spawned.iter().all(|s| s.role == "fix" && s.prompt.contains("bad.txt")),
        "{spawned:?}"
    );
    assert!(!rig.files()?.contains("bad.txt"));
    Ok(())
}

#[test]
fn two_culprits_are_both_found_and_the_rest_land() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let first = rig.reviewed("bad1.txt", "x")?;
    let a = rig.reviewed("a.txt", "a")?;
    let second = rig.reviewed("bad2.txt", "x")?;
    let b = rig.reviewed("b.txt", "b")?;
    rig.drive_times(10)?;
    rig.assert_landed(&[a, b])?;
    rig.assert_only_checked_heads_pass()?;
    for issue in [first, second] {
        assert_eq!(rig.entry(issue)?.stage, IssueStage::Fix, "#{issue}");
    }
    assert_eq!(rig.count("batch-culprit")?, 2);
    Ok(())
}

#[test]
fn a_flaky_gate_blames_nobody() -> Result<()> {
    let rig = Rig::new(Some(3), "test -e ../flaked || { touch ../flaked; echo flake; exit 1; }")?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive_times(2)?;
    rig.assert_landed(&issues)?;
    assert_eq!((rig.runs(), rig.count("batch-culprit")?), (2, 0));
    Ok(())
}

#[test]
fn a_member_that_conflicts_is_left_out_and_keeps_its_own_path() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    rig.repo_mut()?.serialize_overlaps = false;
    rig.repo_mut()?.resolve_cmd = Some("echo one > same.txt; git add same.txt".into());
    rig.restart()?;
    let a = rig.reviewed("same.txt", "one\n")?;
    let clash = rig.reviewed("same.txt", "two\n")?;
    let b = rig.reviewed("b.txt", "b")?;
    rig.drive()?;
    let planned = rig
        .events()?
        .into_iter()
        .find(|e| e.kind == "batch-planned")
        .ok_or_else(|| anyhow!("no batch"))?;
    let out = planned.data.to_string();
    assert!(out.contains("it conflicts with an earlier member"), "{out}");
    let waiting = rig.entry(clash)?.waiting.unwrap_or_default();
    assert!(!waiting.contains("in batch"), "{waiting}");
    rig.drive()?;
    rig.assert_landed(&[a, b])?;
    assert_ne!(rig.entry(clash)?.stage, IssueStage::Merged);
    Ok(())
}

fn once(name: &str, then: &str) -> String {
    format!("test -e ../{name} || {{ touch ../{name}; {then}; }}; {GATE}")
}

#[test]
fn integration_moving_during_the_check_forces_a_new_check() -> Result<()> {
    let mut rig = Rig::new(Some(3), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    let moved = rig.commit("origin/staging", "next", "other.txt", "o")?;
    let origin = rig.host.origin.display().to_string();
    let push = once(
        "moved",
        &format!("git -C '{origin}' update-ref refs/heads/staging {moved}"),
    );
    let runs = rig.dir.join("runs").display().to_string();
    rig.repo_mut()?.check_cmd = Some(format!("echo run >> '{runs}'; {push}"));
    rig.restart()?;
    rig.drive()?;
    assert_eq!(rig.count("batch-checks-pass")?, 1);
    rig.drive()?;
    assert!(rig.merged_prs()?.is_empty(), "the old pass was carried over");
    assert_eq!((rig.count("batch-dissolved")?, rig.runs()), (1, 2));
    rig.drive()?;
    rig.assert_landed(&issues)?;
    assert!(rig.files()?.contains("other.txt"));
    assert_eq!(rig.count("batch-tree-mismatch")?, 0);
    Ok(())
}

#[test]
fn a_member_head_changing_during_the_check_is_not_landed() -> Result<()> {
    let mut rig = Rig::new(Some(3), GATE)?;
    let a = rig.reviewed("a.txt", "a")?;
    let b = rig.reviewed("b.txt", "b")?;
    let changed = rig.reviewed("c.txt", "c")?;
    let next = rig.commit(&format!("origin/drover/issue-{changed}"), "next", "late.txt", "l")?;
    let origin = rig.host.origin.display().to_string();
    let push = once(
        "pushed",
        &format!("git -C '{origin}' update-ref refs/heads/drover/issue-{changed} {next}"),
    );
    rig.repo_mut()?.check_cmd = Some(push);
    rig.restart()?;
    rig.drive_times(3)?;
    rig.assert_landed(&[a, b])?;
    let entry = rig.entry(changed)?;
    assert_eq!(entry.stage, IssueStage::Review);
    let files = rig.files()?;
    assert!(!files.contains("c.txt") && !files.contains("late.txt"), "{files:?}");
    let lanes = rig.lanes.with_state(|s| s.spawned.clone())?;
    assert!(
        lanes
            .iter()
            .any(|l| l.issue == changed && l.role == "review" && l.prompt.contains(&next)),
        "{lanes:?}"
    );
    Ok(())
}

#[test]
fn a_host_failure_splits_nothing_and_checks_the_same_batch_again() -> Result<()> {
    let gate = "test -e ../full || { touch ../full; echo 'write: No space left on device (os error 28)'; exit 1; }";
    let rig = Rig::new(Some(3), gate)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    assert_eq!((rig.count("batch-error")?, rig.count("batch-checks-fail")?), (1, 0));
    let waiting = rig.entry(issues[0])?.waiting.unwrap_or_default();
    assert!(waiting.contains("No space left on device"), "{waiting}");
    rig.drive()?;
    assert_eq!(rig.runs(), 1, "it retried without a pause");
    rig.edit_batches(|b| b.retry_at = 0)?;
    rig.drive_times(2)?;
    rig.assert_landed(&issues)?;
    assert_eq!((rig.count("batch-planned")?, rig.count("batch-culprit")?), (1, 0));
    Ok(())
}

fn solo_story(batch_max: Option<usize>) -> Result<Vec<String>> {
    let rig = Rig::new(batch_max, GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive_times(3)?;
    for issue in issues {
        ensure!(rig.entry(issue)?.stage == IssueStage::Merged, "#{issue} did not land");
    }
    ensure!(rig.merged_prs()?.len() == 2 && rig.runs() == 2, "not landed alone");
    rig.kinds()
}

#[test]
fn unset_and_one_keep_the_events_of_today() -> Result<()> {
    let unset = solo_story(None)?;
    assert_eq!(unset, solo_story(Some(1))?);
    assert!(unset.iter().all(|k| !k.starts_with("batch")), "{unset:?}");
    let mut kinds = unset;
    kinds.retain(|k| k != "queued" && k != "review-verdict");
    assert_eq!(kinds, ["checks-pass", "checks-pass", "merged", "merged"]);
    Ok(())
}

#[test]
fn one_ready_pr_waits_for_no_company() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issue = rig.reviewed("a.txt", "a")?;
    rig.drive_times(2)?;
    assert_eq!(rig.entry(issue)?.stage, IssueStage::Merged);
    assert!(rig.kinds()?.iter().all(|k| !k.starts_with("batch")));
    Ok(())
}

#[test]
fn an_unreviewed_pr_is_reviewed_before_any_check_and_joins_no_batch() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let fresh = rig.reviewed("a.txt", "a")?;
    rig.edit(fresh, |e| e.last_verdict = None)?;
    let ready = [rig.reviewed("b.txt", "b")?, rig.reviewed("c.txt", "c")?];
    rig.drive()?;
    assert_eq!(rig.entry(fresh)?.stage, IssueStage::Review);
    rig.drive()?;
    rig.assert_landed(&ready)?;
    assert_ne!(rig.entry(fresh)?.stage, IssueStage::Merged);
    Ok(())
}

#[test]
fn the_oldest_reviews_go_first_and_held_prs_stay_out() -> Result<()> {
    let rig = Rig::new(Some(2), GATE)?;
    let all = ["a", "b", "c", "d", "e", "f"]
        .iter()
        .map(|f| rig.reviewed(f, f))
        .collect::<Result<Vec<_>>>()?;
    let [asked, blocked, drafted, late, x, y] = all[..] else {
        return Err(anyhow!("six issues"));
    };
    rig.reviewed_again(late)?;
    rig.svc()?.with_store(|s| {
        s.create_ask("demo", Some(asked), "owner", "ok?", &["yes".into()], "test")?;
        s.queue_set_blockers("demo", blocked, &[asked], "test")
    })?;
    let pr = rig.member_pr(drafted)?.number;
    rig.host.fake.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr) {
            p.draft = true;
        }
    })?;
    rig.drive()?;
    let batch = rig.svc()?.with_store(|s| s.batches("demo"))?;
    let members: Vec<u64> = batch.iter().flat_map(|b| b.members.iter().map(|m| m.issue)).collect();
    assert_eq!(members, vec![x, y]);
    Ok(())
}

#[test]
fn a_batch_check_that_overruns_the_local_limit_is_a_host_error() -> Result<()> {
    let mut rig = Rig::new(Some(3), "mkfifo ../never; read -r _ <../never")?;
    rig.cfg.check_runner.entry(RunnerName::Local).or_default().timeout_secs = Some(1);
    rig.restart()?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    assert_eq!((rig.count("batch-error")?, rig.count("batch-checks-fail")?), (1, 0));
    let waiting = rig.entry(issues[0])?.waiting.unwrap_or_default();
    assert!(waiting.contains("timed out after 1s"), "{waiting}");
    Ok(())
}

#[test]
fn a_land_hold_and_a_serial_group_turn_batching_off() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    let _issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.svc()?
        .with_store(|s| s.land_hold_set("demo", true, "release", "test"))?;
    rig.drive()?;
    assert_eq!(rig.count("batch-planned")?, 0);
    rig.repo_mut()?.serial = vec!["sim".into()];
    assert_eq!(rig.repo_mut()?.batch_limit(), None);
    Ok(())
}

#[test]
fn prs_that_need_a_ratchet_or_law_decision_stay_out() -> Result<()> {
    let rig = Rig::new(Some(9), GATE)?;
    let job = rig.reviewed("a.txt", "a")?;
    rig.svc()?
        .with_store(|s| crate::ratchet::store::record_job_issue(s, "demo", "shrink", job, None, "test"))?;
    let gate = "about = \"x\"\n[law]\nholds = [\"src/proof.rs\"]\n";
    let gates = crate::needs::path(crate::needs::Need::GatekeeperGates);
    let law = rig.reviewed(&format!("{gates}/law-x.toml"), gate)?;
    let plain = [rig.reviewed("b.txt", "b")?, rig.reviewed("c.txt", "c")?];
    rig.drive()?;
    let batch = rig.svc()?.with_store(|s| s.batches("demo"))?;
    let members: Vec<u64> = batch.iter().flat_map(|b| b.members.iter().map(|m| m.issue)).collect();
    assert_eq!(members, plain);
    for issue in [job, law] {
        assert_ne!(rig.entry(issue)?.stage, IssueStage::Merged);
    }
    Ok(())
}

#[test]
fn the_limit_is_refused_at_zero_and_on_only_above_one() -> Result<()> {
    let mut rig = Rig::new(None, GATE)?;
    for (max, limit, valid) in [
        (None, None, true),
        (Some(0), None, false),
        (Some(1), None, true),
        (Some(4), Some(4), true),
    ] {
        rig.repo_mut()?.batch_max = max;
        assert_eq!(rig.repo_mut()?.batch_limit(), limit, "{max:?}");
        assert_eq!(rig.cfg.validate().is_ok(), valid, "{max:?}");
    }
    for (runners, limit) in [
        (vec![RunnerName::Local, RunnerName::Runners], Some(4)),
        (vec![RunnerName::Runners, RunnerName::Local], None),
    ] {
        rig.repo_mut()?.check_runners.clone_from(&runners);
        assert_eq!(rig.repo_mut()?.batch_limit(), limit, "{runners:?}");
    }
    Ok(())
}

#[test]
fn a_hold_after_the_check_keeps_the_batch_until_it_lifts() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    rig.svc()?
        .with_store(|s| s.land_hold_set("demo", true, "release", "test"))?;
    rig.drive()?;
    assert_eq!(rig.merged_prs()?.len(), 0);
    let rows = rig.svc()?.waiting(Some("demo"))?;
    assert!(
        rows.iter()
            .all(|r| r.why.contains("landing paused") && r.why.contains("in batch")),
        "{rows:?}"
    );
    rig.svc()?.with_store(|s| s.land_hold_set("demo", false, "", "test"))?;
    rig.drive()?;
    rig.assert_landed(&issues)?;
    assert_eq!(rig.runs(), 1);
    Ok(())
}

#[test]
fn a_member_claimed_after_the_check_is_not_landed() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    rig.svc()?
        .queue_claim("demo", issues[1], "t3-code", None, true, "cli")?;
    let actions = rig.drive_times(3)?;
    assert!(
        actions.iter().any(|a| a.contains("is claimed by t3-code")),
        "{actions:?}"
    );
    let claimed = rig.entry(issues[1])?;
    assert_eq!(claimed.claimed_by.as_deref(), Some("t3-code"));
    assert_ne!(claimed.stage, IssueStage::Merged);
    assert!(!rig.files()?.contains("b.txt"));
    Ok(())
}

#[test]
fn a_batch_needs_every_enabled_verdict() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    rig.repo_mut()?.roles.push("verify".into());
    rig.restart()?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    let unverified = rig.reviewed("c.txt", "c")?;
    for issue in issues {
        rig.verified(issue)?;
    }
    rig.drive_times(2)?;
    rig.assert_landed(&issues)?;
    assert_eq!(rig.entry(unverified)?.stage, IssueStage::Verify);
    Ok(())
}

#[test]
fn a_refused_batch_pr_is_retired_and_its_members_go_alone() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    rig.host
        .fake
        .with_state(|s| s.refuse_merge = Some("not allowed".into()))?;
    rig.drive()?;
    rig.host.fake.with_state(|s| s.refuse_merge = None)?;
    rig.drive_times(3)?;
    for issue in issues {
        assert_eq!(rig.entry(issue)?.stage, IssueStage::Merged);
    }
    assert_eq!((rig.count("batch-planned")?, rig.merged_prs()?.len()), (1, 2));
    let titles = rig
        .host
        .fake
        .with_state(|s| s.prs.values().map(|p| p.title.clone()).collect::<Vec<_>>())?;
    assert!(titles.iter().any(|t| t.starts_with("SUPERSEDED: batch")), "{titles:?}");
    assert!(rig.no_batch_left()?);
    Ok(())
}

#[test]
fn a_lost_merge_answer_is_confirmed_and_never_merged_twice() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    rig.host.fake.with_state(|s| s.lose_merge_response = true)?;
    rig.drive_times(2)?;
    rig.assert_landed(&issues)?;
    assert_eq!(rig.merged_prs()?.len(), 1);
    Ok(())
}

#[test]
fn bug_314_a_batch_waits_for_an_unanswered_merge_before_it_sends_another() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    rig.host
        .fake
        .with_state(|s| s.defer_merge = Some("merge unconfirmed".into()))?;
    rig.drive()?;
    rig.edit_batches(|b| assert!(b.retry_at >= Store::now_ts() + 590, "{}", b.retry_at))?;
    let sent = rig.host.fake.with_state(|s| {
        s.defer_merge = None;
        s.merge_calls
    })?;
    assert_eq!(sent, 1);
    rig.edit_batches(|b| b.retry_at = 0)?;
    rig.drive_times(2)?;
    rig.assert_landed(&issues)?;
    Ok(())
}

#[test]
fn a_push_racing_the_merge_is_reported_as_a_tree_mismatch() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    publish_checks(&mut rig)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    let moved = rig.commit("origin/staging", "next", "other.txt", "o")?;
    let origin = rig.host.origin.clone();
    *rig.host
        .before_merge
        .lock()
        .map_err(|_| anyhow!("hook lock poisoned"))? = Some(Box::new(move || {
        git(&origin, &["update-ref", "refs/heads/staging", &moved]).map(|_| ())
    }));
    rig.drive_times(2)?;
    rig.assert_landed(&issues)?;
    assert_eq!(rig.count("batch-tree-mismatch")?, 1);
    assert_eq!(rig.count("outbound-same-tree")?, 0);
    Ok(())
}

#[test]
fn an_unclosed_issue_is_retried_until_it_closes() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.host.fake.with_state(|s| s.fail_close_issue.insert(issues[0]))?;
    rig.drive_times(4)?;
    assert_eq!(rig.count("close-issue-failed")?, 1);
    rig.host.fake.with_state(|s| s.fail_close_issue.clear())?;
    rig.drive()?;
    rig.assert_landed(&issues)?;
    assert!(rig.no_batch_left()?);
    Ok(())
}

#[test]
fn turning_batching_off_releases_an_unlanded_batch() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    rig.repo_mut()?.batch_max = None;
    rig.restart()?;
    rig.drive_times(3)?;
    for issue in issues {
        assert_eq!(rig.entry(issue)?.stage, IssueStage::Merged);
    }
    assert_eq!(rig.merged_prs()?.len(), 2);
    assert!(rig.no_batch_left()?);
    Ok(())
}

fn crash_story(at: usize, after: bool) -> Result<bool> {
    let mut rig = Rig::crashing(Some(4), GATE, Crash::new(at, after))?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    for _ in 0..5 {
        let svc = rig.svc()?.clone();
        let run = std::panic::AssertUnwindSafe(move || svc.drive_now(Some("demo"), "test"));
        if let Ok(done) = std::panic::catch_unwind(run) {
            done?;
        } else {
            rig.restart()?;
        }
    }
    rig.assert_landed(&issues)?;
    rig.assert_only_checked_heads_pass()?;
    ensure!(rig.merged_prs()?.len() == 1, "landed {} times", rig.merged_prs()?.len());
    ensure!(rig.no_batch_left()?, "a batch was left behind");
    let batch_prs = rig
        .host
        .fake
        .with_state(|s| s.prs.values().filter(|p| p.title.starts_with("batch: ")).count())?;
    ensure!(batch_prs == 1, "{batch_prs} batch PRs");
    Ok(rig.host.crash.hit.load(Ordering::SeqCst) == 1)
}

fn crash_everywhere(after: bool) -> Result<()> {
    let steps = 11;
    let hits = std::thread::scope(|scope| {
        let runs: Vec<_> = (1..=steps)
            .map(|at| (at, scope.spawn(move || crash_story(at, after))))
            .collect();
        runs.into_iter()
            .map(|(at, run)| {
                let hit = run.join().map_err(|_| anyhow!("step {at} panicked"))?;
                hit.map_err(|e| e.context(format!("killed at host call {at}")))
            })
            .collect::<Result<Vec<bool>>>()
    })?;
    assert_eq!(hits, vec![true; steps]);
    assert!(!crash_story(steps + 1, after)?, "a host call is not covered");
    Ok(())
}

#[test]
fn a_kill_before_any_host_call_neither_strands_nor_lands_twice() -> Result<()> {
    crash_everywhere(false)
}

#[test]
fn a_kill_after_any_host_call_neither_strands_nor_lands_twice() -> Result<()> {
    crash_everywhere(true)
}

#[test]
fn a_kill_during_the_check_runs_it_again() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    rig.edit_batches(|b| b.good = 0)?;
    rig.restart()?;
    rig.drive()?;
    assert_eq!(rig.merged_prs()?.len(), 0);
    rig.drive()?;
    rig.assert_landed(&issues)?;
    assert_eq!(rig.runs(), 2);
    Ok(())
}

#[test]
fn the_daemon_checks_a_batch_on_its_worker() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    let bad = rig.reviewed("bad.txt", "x")?;
    rig.daemon_times(5)?;
    rig.assert_landed(&issues)?;
    rig.assert_only_checked_heads_pass()?;
    assert_eq!(rig.entry(bad)?.stage, IssueStage::Fix);
    assert_eq!(rig.count("checks-started")?, 0);
    assert!(rig.count("batch-checks-started")? >= 2);
    Ok(())
}

fn order(rig: &Rig) -> Result<Vec<String>> {
    let mut kinds = rig.kinds()?;
    kinds.retain(|k| k.starts_with("batch-") || k == "checks-started" || k == "merged");
    Ok(kinds)
}

#[test]
fn a_formed_batch_gets_the_worker_before_an_older_pr_outside_it() -> Result<()> {
    let rig = Rig::new(Some(2), GATE)?;
    let outside = rig.reviewed("first.txt", "f")?;
    let batched = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.reviewed_again(outside)?;
    rig.svc()?.drive_daemon(None, "daemon")?;
    let waiting = rig.entry(outside)?.waiting.unwrap_or_default();
    assert_eq!(waiting, crate::drive::checks::WORKER_WAIT);
    rig.svc()?.wait_check_worker();
    rig.daemon_times(3)?;
    rig.assert_landed(&[batched[0], batched[1], outside])?;
    assert_eq!(rig.runs(), 2);
    assert_eq!(
        order(&rig)?,
        [
            "batch-planned",
            "batch-checks-started",
            "batch-checks-pass",
            "merged",
            "merged",
            "batch-landed",
            "checks-started",
            "merged"
        ]
    );
    Ok(())
}

#[test]
fn a_split_keeps_the_worker_and_its_progress_until_it_ends() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let outside = rig.reviewed("first.txt", "f")?;
    let good = [
        rig.reviewed("a.txt", "a")?,
        rig.reviewed("b.txt", "b")?,
        rig.reviewed("c.txt", "c")?,
    ];
    let bad = rig.reviewed("bad.txt", "x")?;
    rig.reviewed_again(outside)?;
    rig.daemon_times(1)?;
    assert_eq!(rig.count("batch-checks-fail")?, 1);
    let ready = rig.ready_to_merge("ready.txt")?;
    rig.daemon_times(1)?;
    let waiting = rig.entry(ready)?.waiting.unwrap_or_default();
    assert!(waiting.starts_with("waiting for batch "), "{waiting}");
    rig.daemon_times(4)?;
    rig.assert_landed(&good)?;
    rig.assert_landed(&[outside, ready])?;
    assert_eq!(rig.entry(bad)?.stage, IssueStage::Fix);
    assert_eq!((rig.count("batch-dissolved")?, rig.count("batch-planned")?), (0, 1));
    let kinds = order(&rig)?;
    let solo = kinds.iter().position(|k| k == "checks-started");
    assert!(solo > kinds.iter().position(|k| k == "batch-landed"), "{kinds:?}");
    Ok(())
}

#[test]
fn a_batch_hands_its_failed_gates_to_the_culprits_fix_lane() -> Result<()> {
    let report = r#"{"jobs":[{"gates":[{"id":"rust/test","outcome":{"failed":{"exit":1}}}]}]}"#;
    let gate =
        format!("{GATE} || {{ mkdir -p target/gatekeeper; echo '{report}' >target/gatekeeper/report.json; false; }}");
    let rig = Rig::new(Some(4), &gate)?;
    let good = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    let bad = rig.reviewed("bad.txt", "x")?;
    rig.daemon_times(5)?;
    rig.assert_landed(&good)?;
    let events = rig.events()?;
    let red = events.iter().find(|e| e.kind == "batch-checks-fail");
    let gates = serde_json::json!(["rust/test"]);
    assert_eq!(red.map(|e| &e.data["failed_gates"]), Some(&gates));
    let kept = rig.entry(bad)?.workflow.failed_check;
    assert_eq!(
        kept.map(|f| (f.gates, f.fix_rounds)),
        Some((vec!["rust/test".into()], 0))
    );
    Ok(())
}

#[test]
fn a_base_that_moved_before_the_check_starts_is_noticed_first() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    rig.edit_batches(|b| b.good = 0)?;
    let ready = rig.ready_to_merge("ready.txt")?;
    rig.drive()?;
    rig.assert_landed(&[ready])?;
    assert_eq!((rig.count("batch-dissolved")?, rig.count("batch-planned")?), (1, 2));
    assert_eq!(rig.runs(), 2, "the batch was checked on the old base");
    rig.drive()?;
    rig.assert_landed(&issues)?;
    assert_eq!(rig.runs(), 2);
    Ok(())
}

#[test]
fn a_refused_push_backs_off_in_the_open_and_then_sends_members_alone() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    let hook = rig.host.origin.join("hooks/pre-receive");
    std::fs::create_dir_all(rig.host.origin.join("hooks"))?;
    std::fs::write(
        &hook,
        "#!/bin/sh\nwhile read -r _ _ ref; do case $ref in refs/heads/drover/batch-*) echo 'bad branch name'; exit 1;; esac; done\n",
    )?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    rig.drive_times(4)?;
    assert_eq!(rig.count("batch-error")?, 1, "it retried without a pause");
    let rows = rig.svc()?.waiting(Some("demo"))?;
    assert!(
        rows.len() == 2
            && rows.iter().all(|r| {
                r.who == "drive"
                    && r.why
                        .starts_with("landing hit a host error, retrying in 60s (try 1 of 5)")
                    && r.why.contains("bad branch name")
                    && r.why.contains("in batch ")
            }),
        "{rows:?}"
    );
    rig.retry_until_dissolved()?;
    assert_eq!(rig.count("batch-error")?, 5);
    rig.drive_times(3)?;
    for issue in issues {
        assert_eq!(rig.entry(issue)?.stage, IssueStage::Merged);
    }
    assert_eq!((rig.count("batch-planned")?, rig.merged_prs()?.len()), (1, 2));
    assert!(rig.no_batch_left()?);
    Ok(())
}

#[test]
fn a_refused_status_retires_the_batch_pr_after_the_last_try() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    rig.host.fake.with_state(|s| s.fail_commit_status = true)?;
    rig.retry_until_dissolved()?;
    rig.host.fake.with_state(|s| s.fail_commit_status = false)?;
    rig.drive_times(3)?;
    for issue in issues {
        assert_eq!(rig.entry(issue)?.stage, IssueStage::Merged);
    }
    assert_eq!(rig.merged_prs()?.len(), 2);
    assert!(rig.no_batch_left()?);
    Ok(())
}

#[test]
fn a_batch_pr_that_cannot_be_opened_leaves_no_branch_behind() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    rig.host.fake.with_state(|s| s.fail_list_prs = true)?;
    rig.retry_until_dissolved()?;
    assert!(!rig.no_batch_left()?);
    rig.host.fake.with_state(|s| s.fail_list_prs = false)?;
    rig.drive_times(3)?;
    assert!(rig.no_batch_left()?);
    for issue in issues {
        assert_eq!(rig.entry(issue)?.stage, IssueStage::Merged);
    }
    Ok(())
}

#[test]
fn a_merge_found_after_the_last_try_still_lands_the_batch() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive()?;
    rig.host.fake.with_state(|s| s.lose_merge_response = true)?;
    rig.drive()?;
    rig.edit_batches(|b| b.errors = super::MAX_ERRORS)?;
    rig.drive()?;
    rig.assert_landed(&issues)?;
    assert_eq!((rig.merged_prs()?.len(), rig.count("batch-dissolved")?), (1, 0));
    Ok(())
}

fn conflicting(rig: &Rig) -> Result<[u64; 2]> {
    Ok([rig.reviewed("same.txt", "one\n")?, rig.reviewed("same.txt", "two\n")?])
}

fn needing_a_decision(rig: &Rig) -> Result<[u64; 2]> {
    let gates = crate::needs::path(crate::needs::Need::GatekeeperGates);
    let gate = "about = \"x\"\n[law]\nholds = [\"src/proof.rs\"]\n";
    Ok([
        rig.reviewed(&format!("{gates}/law-x.toml"), gate)?,
        rig.reviewed("b.txt", "b")?,
    ])
}

fn left_out_with_bodies(prs: fn(&Rig) -> Result<[u64; 2]>, run: fn(&Rig) -> Result<()>) -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    rig.repo_mut()?.serialize_overlaps = false;
    rig.gate_wants_body("fresh words")?;
    let issues = prs(&rig)?;
    for issue in issues {
        rig.leave_body(issue, "fresh words")?;
    }
    run(&rig)?;
    let kinds = rig.kinds()?;
    for wrong in ["batch-planned", "checks-stale", "checks-fail", "spawn-fix"] {
        assert!(!kinds.iter().any(|k| k == wrong), "{kinds:?}");
    }
    for issue in issues {
        let own = rig.events()?.into_iter().filter(|e| e.issue == Some(issue));
        let passed = own.filter(|e| e.kind == "checks-pass").count();
        assert_eq!(passed, 1, "#{issue}: {kinds:?}");
        assert_eq!(rig.member_pr(issue)?.body, format!("Fixes #{issue}\n\nfresh words"));
    }
    assert_eq!((rig.runs(), rig.count("pr-body-synced")?), (2, 2));
    Ok(())
}

#[test]
fn a_manual_drive_checks_left_out_prs_with_the_body_it_just_published() -> Result<()> {
    left_out_with_bodies(conflicting, |rig| rig.drive().map(|_| ()))?;
    left_out_with_bodies(needing_a_decision, |rig| rig.drive().map(|_| ()))
}

#[test]
fn the_daemon_checks_left_out_prs_once_with_the_body_it_just_published() -> Result<()> {
    left_out_with_bodies(conflicting, |rig| rig.daemon_times(2))?;
    left_out_with_bodies(needing_a_decision, |rig| rig.daemon_times(2))
}

#[test]
fn a_pending_body_is_published_before_the_review_starts() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issue = rig.reviewed("a.txt", "a")?;
    rig.edit(issue, |e| e.last_verdict = None)?;
    rig.leave_body(issue, "fresh words")?;
    rig.drive()?;
    let mut kinds = rig.kinds()?;
    kinds.retain(|k| k == "pr-body-synced" || k == "spawn-review");
    assert_eq!(kinds, ["pr-body-synced", "spawn-review"]);
    assert!(rig.member_pr(issue)?.body.contains("fresh words"));
    assert_eq!(rig.runs(), 0);
    Ok(())
}

#[test]
fn an_error_after_the_check_ran_counts_as_a_try_and_pauses_the_batch() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    let (runs, lock) = (rig.dir.join("runs"), rig.drive_lock());
    rig.repo_mut()?.check_cmd = Some(format!(
        "echo run >> '{}'; test -e ../broken || {{ touch ../broken; rm -f '{lock}'; mkdir '{lock}'; }}",
        runs.display(),
        lock = lock.display(),
    ));
    rig.restart()?;
    rig.daemon_times(1)?;
    std::fs::remove_dir(&lock)?;
    assert_eq!((rig.count("batch-error")?, rig.count("batch-checks-pass")?), (1, 0));
    let waiting = rig.entry(issues[0])?.waiting.unwrap_or_default();
    assert!(
        waiting.starts_with("batch check hit a host error, retrying in 60s (try 1 of 5): open lock "),
        "{waiting}"
    );
    rig.daemon_times(2)?;
    assert_eq!(rig.runs(), 1, "it retried without a pause");
    rig.edit_batches(|b| b.retry_at = 0)?;
    rig.daemon_times(2)?;
    rig.assert_landed(&issues)?;
    assert_eq!((rig.runs(), rig.count("batch-planned")?), (2, 1));
    Ok(())
}

fn publish_checks(rig: &mut Rig) -> Result<()> {
    rig.repo_mut()?.outbound_ci = Some(serde_json::from_value(serde_json::json!({
        "enabled": true, "provider": "github", "project": "example/demo", "publish_checks": true
    }))?);
    rig.restart()
}

#[test]
fn a_batch_landing_its_checked_files_records_evidence_for_its_own_pr() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    publish_checks(&mut rig)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive_times(3)?;
    rig.assert_landed(&issues)?;
    let events = rig.events()?;
    let same = events
        .iter()
        .filter(|e| e.kind == "outbound-same-tree")
        .collect::<Vec<_>>();
    let [same] = same.as_slice() else {
        anyhow::bail!("expected one evidence event")
    };
    let landed = events
        .iter()
        .find(|e| e.kind == "batch-landed")
        .ok_or_else(|| anyhow!("no landing"))?;
    let tip = git(&rig.host.origin, &["rev-parse", "refs/heads/staging"])?;
    assert_eq!(same.data["pr"], landed.data["pr"]);
    assert_eq!(same.data["checked_sha"], landed.data["head_sha"]);
    assert_eq!(same.data["merge_sha"], tip.as_str());
    assert_eq!(
        same.data["tree"],
        git(&rig.host.origin, &["rev-parse", "refs/heads/staging^{tree}"])?.as_str()
    );
    Ok(())
}

#[test]
fn a_member_whose_body_fails_the_gate_gets_a_body_lane_instead_of_a_batch() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    rig.gate_script(
        "#!/bin/sh\ncase \"$*\" in *--gate*) ;; *) exit 0 ;; esac\n\
         while [ \"$1\" != --pr-body ]; do shift; done\n\
         code=0 seen='{\"passed\":{}}'\n\
         grep -q '## For humans' \"$2\" || code=1 seen='{\"failed\":{\"exit\":1}}'\n\
         printf '{\"jobs\":[{\"gates\":[{\"id\":\"core/pr-body\",\"outcome\":%s}]}]}' \"$seen\" >target/gatekeeper/report.json\n\
         exit $code\n",
    )?;
    let config = crate::needs::path(crate::needs::Need::GatekeeperConfig);
    rig.commit("origin/staging", "staging", config, "packs = [\"core\"]\n")?;
    rig.commit("origin/staging", "staging", ".gitignore", "target/\n")?;
    let bad = rig.reviewed("a.txt", "a")?;
    let good = [rig.reviewed("b.txt", "b")?, rig.reviewed("c.txt", "c")?];
    rig.leave_body(bad, "no section")?;
    for issue in good {
        rig.leave_body(issue, "## For humans\nAdds a file.")?;
    }
    rig.drive()?;
    let events = rig.events()?;
    let planned = events
        .iter()
        .find(|e| e.kind == "batch-planned")
        .ok_or_else(|| anyhow::anyhow!("no batch"))?;
    let members = planned.data["members"].as_array().map_or(0, Vec::len);
    assert_eq!(members, good.len(), "{}", planned.data);
    rig.drive_times(3)?;
    let events = rig.events()?;
    let fixes: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "spawn-fix")
        .map(|e| e.issue)
        .collect();
    assert_eq!(fixes, [Some(bad)]);
    assert_eq!(rig.count("pr-body-gate-fail")?, 1, "the failure is judged once");
    Ok(())
}

#[test]
fn a_batch_with_an_unapproved_ci_edit_never_lands() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    rig.reviewed("one", "one")?;
    let workflow = ".github/workflows/ci.yml";
    let edits = rig.reviewed(workflow, "on: push\n")?;
    let pr = rig.entry(edits)?.pr_number.ok_or_else(|| anyhow!("no PR"))?;
    rig.host
        .fake
        .with_state(|s| s.changed_files.insert(pr, vec![workflow.to_string()]))?;
    rig.drive()?;
    assert_eq!(rig.count("batch-checks-pass")?, 1, "{:?}", rig.kinds()?);
    assert!(rig.merged_prs()?.is_empty(), "landed before the switch");
    rig.repo_mut()?.provider = ProviderKind::Github;
    rig.restart()?;
    rig.drive()?;
    let events = rig.events()?;
    let dissolved = events.iter().find(|e| e.kind == "batch-dissolved");
    let reason = dissolved
        .and_then(|e| e.data.get("reason")?.as_str())
        .unwrap_or_default();
    assert!(
        reason.contains("edits CI/policy files without owner approval"),
        "{reason} {:?}",
        rig.kinds()?
    );
    assert_eq!(rig.merged_prs()?.len(), 0);
    Ok(())
}

#[test]
fn a_failed_pr_creation_is_retried_without_another_impl_lane() -> Result<()> {
    let mut rig = Rig::new(None, GATE)?;
    rig.repo_mut()?.provider = ProviderKind::Github;
    rig.restart()?;
    let issue = rig.host.fake.create_issue("Widget", "", &[])?.number;
    rig.svc()?.queue_add("demo", issue, "test")?;
    rig.drive()?;
    let lane = rig.entry(issue)?.lane.ok_or_else(|| anyhow!("no impl lane"))?;
    let cwd = rig.cfg.work_dir.join(format!("demo/issue-{issue}"));
    std::fs::write(cwd.join("widget"), "done\n")?;
    git(&cwd, &["add", "widget"])?;
    git(&cwd, &["commit", "-q", "-m", "widget"])?;
    rig.host.fake.with_state(|s| s.fail_create_pr = true)?;
    rig.lanes.finish_lane(&lane, 0, "done")?;
    let actions = rig.drive()?;
    assert!(
        actions.iter().any(|a| a.contains("failed: host unavailable")),
        "{actions:?}"
    );

    rig.host.fake.with_state(|s| s.fail_create_pr = false)?;
    rig.edit(issue, |e| e.workflow.impl_retry_after = Some(0))?;
    rig.drive_times(2)?;
    assert_eq!(rig.host.fake.list_open_prs()?.len(), 1);
    assert_eq!(rig.count("spawn-impl")?, 1);
    assert!(rig.entry(issue)?.pr_number.is_some());
    Ok(())
}
