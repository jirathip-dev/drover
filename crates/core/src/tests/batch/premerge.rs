use super::recheck::end_lanes;
use super::rig::{git, Rig, GATE};
use crate::model::IssueStage;
use crate::waiting::WaitKind;
use anyhow::{anyhow, ensure, Result};

const TOKEN: &str = concat!("ghp_", "1234567890abcdef1234");
const ONE_DATED: &str = "ls dated*; test \"$(ls dated* | wc -l)\" -lt 2";

fn checked(batch_max: Option<usize>, cmd: &str) -> Result<Rig> {
    let mut rig = Rig::new(batch_max, GATE)?;
    let log = rig.dir.join("quick").display().to_string();
    rig.repo_mut()?.rebuild.premerge_cmd = Some(format!("echo run >> '{log}'; {cmd}"));
    rig.restart()?;
    Ok(rig)
}

fn quick_runs(rig: &Rig) -> usize {
    std::fs::read_to_string(rig.dir.join("quick")).map_or(0, |s| s.lines().count())
}

fn moving(rig: &mut Rig, once: bool, cmd: &str) -> Result<()> {
    let (origin, log) = (rig.host.origin.display(), rig.dir.join("quick").display().to_string());
    let next = "$(git -c user.name=t -c user.email=t@example.com commit-tree later^{tree} -p staging -m moved)";
    let when = if once { "[ -e ../moved ] ||" } else { "" };
    let cmd = format!(
        "echo run >> '{log}'; {when} (touch ../moved; cd '{origin}' && git update-ref refs/heads/staging {next}); {cmd}"
    );
    rig.repo_mut()?.rebuild.premerge_cmd = Some(cmd);
    rig.restart()
}

fn retry_now(rig: &Rig, issue: u64) -> Result<String> {
    let mut reason = None;
    rig.edit(issue, |e| {
        if let Some(retry) = e.workflow.merge_retry.as_mut() {
            retry.retry_at = 0;
            reason = Some(retry.reason.clone());
        }
    })?;
    reason.ok_or_else(|| anyhow!("#{issue} has no merge retry"))
}

#[test]
fn a_pr_that_the_first_merge_made_wrong_is_not_merged_and_gets_a_fix_round() -> Result<()> {
    let rig = checked(None, ONE_DATED)?;
    let (first, second) = (rig.ready_to_merge("dated1")?, rig.ready_to_merge("dated2")?);
    rig.drive()?;
    rig.assert_landed(&[first])?;
    assert_eq!((quick_runs(&rig), rig.count("premerge-failed")?), (2, 1));
    assert_eq!(rig.merged_prs()?.len(), 1);
    let rows = rig.svc()?.waiting(Some("demo"))?;
    ensure!(
        matches!(&rows[..], [row] if row.kind == WaitKind::ChecksFailing && row.why.contains("premerge_cmd")),
        "{rows:?}"
    );
    rig.drive()?;
    let entry = rig.entry(second)?;
    assert_eq!((entry.stage, entry.round), (IssueStage::Fix, 1));
    let spawned = rig.lanes.with_state(|s| s.spawned.clone())?;
    let prompts: Vec<&str> = spawned.iter().map(|s| s.prompt.as_str()).collect();
    ensure!(
        matches!(prompts[..], [p] if p.contains("dated1\ndated2") && p.contains("Merge `origin/staging`")),
        "{prompts:?}"
    );
    assert!(!rig.files()?.contains("dated2"));
    Ok(())
}

#[test]
fn a_fix_round_that_changed_nothing_is_judged_again() -> Result<()> {
    let rig = checked(None, "false")?;
    let issue = rig.ready_to_merge("a.txt")?;
    for _ in 0..5 {
        rig.drive()?;
        end_lanes(&rig)?;
    }
    assert_eq!(rig.count("premerge-failed")?, 2, "{:?}", rig.kinds()?);
    assert_eq!((rig.count("spawn-fix")?, rig.merged_prs()?.len()), (2, 0));
    assert_eq!(rig.entry(issue)?.round, 2);
    Ok(())
}

#[test]
fn the_command_runs_again_when_staging_moves_while_it_runs() -> Result<()> {
    for (later, lands) in [("fine", true), ("clash", false)] {
        let mut rig = Rig::new(None, GATE)?;
        rig.commit("origin/staging", "later", later, "x")?;
        moving(&mut rig, true, "! ls clash*")?;
        let issue = rig.ready_to_merge("a.txt")?;
        rig.drive()?;
        assert_eq!(quick_runs(&rig), 2, "{later}");
        assert_eq!(rig.entry(issue)?.stage == IssueStage::Merged, lands, "{later}");
        assert_eq!(rig.count("premerge-failed")?, usize::from(!lands), "{later}");
    }
    Ok(())
}

#[test]
fn nothing_merges_while_staging_moves_during_every_run() -> Result<()> {
    let mut rig = Rig::new(None, GATE)?;
    rig.commit("origin/staging", "later", "fine", "x")?;
    moving(&mut rig, false, "true")?;
    let issue = rig.ready_to_merge("a.txt")?;
    rig.drive()?;
    let waiting = rig.entry(issue)?.waiting.unwrap_or_default();
    ensure!(waiting.contains("moved during each run"), "{waiting}");
    assert_eq!((quick_runs(&rig), rig.merged_prs()?.len()), (3, 0));
    rig.repo_mut()?.rebuild.premerge_cmd = Some("true".into());
    rig.restart()?;
    rig.drive()?;
    rig.assert_landed(&[issue])
}

#[test]
fn without_the_command_a_merge_is_as_before() -> Result<()> {
    for batch_max in [None, Some(4)] {
        let rig = Rig::new(batch_max, GATE)?;
        let issues = [rig.reviewed("dated1", "x")?, rig.reviewed("dated2", "x")?];
        rig.drive_times(4)?;
        rig.assert_landed(&issues)?;
        assert!(!rig.cfg.work_dir.join("demo/premerge").exists());
    }
    Ok(())
}

#[test]
fn a_secret_in_the_command_or_its_output_is_never_recorded_or_told_to_a_lane() -> Result<()> {
    for (batch, end, kind) in [
        (None, ONE_DATED, "premerge-failed"),
        (Some(4), ONE_DATED, "batch-culprit"),
        (None, "exit 127", "merge-refused"),
        (Some(4), "exit 127", "batch-error"),
        (None, "\0", "merge-refused"),
        (Some(4), "\0", "batch-error"),
    ] {
        let rig = checked(batch, &format!("echo 'key {TOKEN}'; {end}"))?;
        let issues = [rig.reviewed("dated1", "x")?, rig.reviewed("dated2", "x")?];
        rig.drive_times(6)?;
        let kinds = rig.kinds()?;
        ensure!(kinds.iter().any(|k| k == kind), "{kind}: {kinds:?}");
        let prompts = rig.lanes.with_state(|s| format!("{:?}", s.spawned))?;
        let entries = issues.map(|issue| rig.entry(issue).map(|e| format!("{e:?}")));
        let mut told = format!("{:?}{prompts}", rig.events()?);
        for entry in entries {
            told.push_str(&entry?);
        }
        ensure!(!told.contains(TOKEN), "{kind}: {told}");
    }
    Ok(())
}

#[test]
fn a_command_that_gives_no_result_blocks_the_merge_and_says_why() -> Result<()> {
    for (cmd, limit, why) in [("sleep 30", 1, "timed out after 1s"), ("kill -9 $$", 60, "killed")] {
        let mut rig = checked(None, cmd)?;
        rig.repo_mut()?.rebuild.premerge_timeout_secs = limit;
        rig.restart()?;
        let issue = rig.ready_to_merge("a.txt")?;
        rig.drive()?;
        let reason = retry_now(&rig, issue)?;
        ensure!(
            reason.contains("premerge_cmd") && reason.contains(why),
            "{cmd}: {reason}"
        );
        assert_eq!(
            (rig.merged_prs()?.len(), rig.count("premerge-failed")?),
            (0, 0),
            "{cmd}"
        );
    }
    Ok(())
}

#[test]
fn a_command_that_cannot_start_is_tried_three_times_and_then_asks() -> Result<()> {
    let rig = checked(None, "no-such-command-352")?;
    let issue = rig.ready_to_merge("a.txt")?;
    for _ in 0..3 {
        rig.drive()?;
        let reason = retry_now(&rig, issue)?;
        ensure!(reason.contains("it exited 127"), "{reason}");
    }
    rig.drive()?;
    let asks = rig.svc()?.list_asks(Some("demo"), true)?;
    ensure!(
        matches!(&asks[..], [ask] if ask.question.contains("it exited 127")),
        "{asks:?}"
    );
    let counts = (rig.merged_prs()?.len(), rig.count("spawn-fix")?, quick_runs(&rig));
    assert_eq!(counts, (0, 0, 3));
    Ok(())
}

#[test]
fn a_pr_that_conflicts_right_before_the_merge_is_updated_and_not_judged() -> Result<()> {
    let rig = checked(None, "true")?;
    let (first, second) = (rig.ready_to_merge("same")?, rig.reviewed("same", "other")?);
    let head = rig.entry(second)?.head_sha.unwrap_or_default();
    crate::host::RepoHost::post_commit_status(&rig.host, &head, "success", "drover/checks", "passed")?;
    rig.drive()?;
    rig.assert_landed(&[first])?;
    let retry = rig.entry(second)?.workflow.merge_retry;
    ensure!(retry.as_ref().is_some_and(|r| r.refresh && !r.fix), "{retry:?}");
    assert_eq!((quick_runs(&rig), rig.count("premerge-failed")?), (1, 0));
    Ok(())
}

#[test]
fn the_command_does_not_run_while_landing_is_paused() -> Result<()> {
    let rig = checked(None, "true")?;
    let issue = rig.ready_to_merge("a.txt")?;
    rig.svc()?
        .with_store(|s| s.land_hold_set("demo", true, "release", "test"))?;
    rig.drive()?;
    let waiting = rig.entry(issue)?.waiting.unwrap_or_default();
    ensure!(waiting.contains("landing paused"), "{waiting}");
    assert_eq!((quick_runs(&rig), rig.merged_prs()?.len()), (0, 0));
    Ok(())
}

#[test]
fn a_batch_is_judged_as_one_tree_and_only_the_pr_that_breaks_it_is_sent_back() -> Result<()> {
    let rig = checked(Some(4), ONE_DATED)?;
    let good = [rig.reviewed("dated1", "x")?, rig.reviewed("a.txt", "a")?];
    let bad = rig.reviewed("dated2", "x")?;
    let last = rig.reviewed("d.txt", "d")?;
    rig.drive_times(6)?;
    rig.assert_landed(&good)?;
    rig.assert_landed(&[last])?;
    rig.assert_only_checked_heads_pass()?;
    assert_eq!((rig.runs(), rig.count("batch-culprit")?), (2, 1));
    assert_eq!(rig.entry(bad)?.stage, IssueStage::Fix);
    let spawned = rig.lanes.with_state(|s| s.spawned.clone())?;
    let sent: Vec<_> = spawned.iter().map(|s| (s.issue, s.role.as_str())).collect();
    assert_eq!(sent, [(bad, "fix")]);
    ensure!(
        spawned.iter().all(|s| s.prompt.contains("dated1\ndated2")),
        "{spawned:?}"
    );
    assert!(!rig.files()?.contains("dated2") && rig.no_batch_left()?);
    Ok(())
}

#[test]
fn a_batch_does_not_land_on_a_staging_that_moved_during_the_command() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    rig.commit("origin/staging", "later", "fine", "x")?;
    moving(&mut rig, true, "true")?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive_times(6)?;
    rig.assert_landed(&issues)?;
    assert_eq!((rig.runs(), quick_runs(&rig)), (2, 2));
    assert_eq!(
        (rig.count("batch-dissolved")?, rig.count("batch-tree-mismatch")?),
        (1, 0)
    );
    let tip = git(&rig.host.origin, &["ls-tree", "--name-only", "refs/heads/staging"])?;
    ensure!(tip.contains("fine"), "{tip}");
    Ok(())
}

#[test]
fn a_batch_waits_when_the_command_gives_no_result() -> Result<()> {
    let rig = checked(Some(4), "no-such-command-352")?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive_times(3)?;
    for issue in issues {
        let waiting = rig.entry(issue)?.waiting.unwrap_or_default();
        ensure!(
            waiting.contains("premerge_cmd") && waiting.contains("127"),
            "#{issue}: {waiting}"
        );
    }
    assert_eq!((rig.count("batch-error")?, rig.count("batch-culprit")?), (1, 0));
    assert_eq!((rig.merged_prs()?.len(), rig.runs()), (0, 1));
    Ok(())
}

fn set_command(rig: &mut Rig, cmd: &str) -> Result<()> {
    let log = rig.dir.join("quick").display().to_string();
    rig.repo_mut()?.rebuild.premerge_cmd = Some(format!("echo run >> '{log}'; {cmd}"));
    rig.restart()
}

fn unanswered() -> Result<(Rig, [u64; 2])> {
    let rig = checked(Some(4), "true")?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.host
        .fake
        .with_state(|s| s.defer_merge = Some("the merge may still run".into()))?;
    rig.drive_times(2)?;
    assert_eq!((merges_sent(&rig)?, quick_runs(&rig)), (1, 1));
    rig.host.fake.with_state(|s| s.defer_merge = None)?;
    rig.edit_batches(|b| {
        assert!(b.merge_sent.is_some());
        b.retry_at = 0;
    })?;
    Ok((rig, issues))
}

fn merges_sent(rig: &Rig) -> Result<usize> {
    rig.host.fake.with_state(|s| s.merge_calls)
}

#[test]
fn a_batch_merge_without_an_answer_is_not_sent_again_when_the_command_fails() -> Result<()> {
    let (mut rig, issues) = unanswered()?;
    set_command(&mut rig, "false")?;
    rig.drive_times(3)?;
    assert_eq!((merges_sent(&rig)?, quick_runs(&rig)), (1, 2));
    assert_eq!((rig.merged_prs()?.len(), rig.count("batch-dissolved")?), (0, 0));
    for issue in issues {
        let waiting = rig.entry(issue)?.waiting.unwrap_or_default();
        ensure!(
            waiting.contains("not asked again: `premerge_cmd` failed"),
            "#{issue}: {waiting}"
        );
    }
    rig.host.land_open_batch()?;
    rig.drive_times(2)?;
    rig.assert_landed(&issues)?;
    assert_eq!((merges_sent(&rig)?, rig.count("batch-landed")?), (1, 1));
    Ok(())
}

#[test]
fn a_batch_merge_without_an_answer_is_sent_again_only_after_the_command_passes() -> Result<()> {
    let (mut rig, issues) = unanswered()?;
    set_command(&mut rig, "no-such-command-352")?;
    rig.drive()?;
    let waiting = rig.entry(issues[0])?.waiting.unwrap_or_default();
    ensure!(waiting.contains("asking again") && waiting.contains("127"), "{waiting}");
    rig.svc()?
        .with_store(|s| s.land_hold_set("demo", true, "release", "test"))?;
    rig.edit_batches(|b| b.retry_at = 0)?;
    rig.drive()?;
    assert_eq!((merges_sent(&rig)?, quick_runs(&rig)), (1, 2));
    rig.svc()?
        .with_store(|s| s.land_hold_set("demo", false, "release", "test"))?;
    set_command(&mut rig, "true")?;
    rig.edit_batches(|b| b.retry_at = 0)?;
    rig.drive_times(2)?;
    rig.assert_landed(&issues)?;
    assert_eq!((merges_sent(&rig)?, quick_runs(&rig)), (2, 3));
    Ok(())
}
