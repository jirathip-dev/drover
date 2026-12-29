use super::update::{git, init_git_fixture, push_change};
use super::{acted, demo_service_with, entry, finish, set_pr_head};
use crate::config::{ProviderKind, RemoteHostConfig, RepoConfig};
use crate::drive::GitWorktreeManager;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{CheckState, IssueStage, RETRY_IMPL_OPTION};
use crate::service::DroverService;
use crate::shed::{FakeLaneRunner, SpawnSpec};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;

type Rig = (PathBuf, DroverService, FakeHost, Arc<FakeLaneRunner>);

fn rig(tag: &str) -> Result<Rig> {
    let (tmp, seed, work, cfg) = init_git_fixture(tag)?;
    push_change(&seed, "staging", "", "file", "base")?;
    let cfg = RepoConfig {
        private_names: vec!["SecretClient".into()],
        remote: RemoteHostConfig {
            drover_push: Some(true),
            ..RemoteHostConfig::default()
        },
        ..cfg
    };
    let (svc, host, lanes) = demo_service_with(cfg, Arc::new(GitWorktreeManager { work_dir: work }))?;
    Ok((tmp, svc, host, lanes))
}

fn last_lane(lanes: &FakeLaneRunner) -> Result<SpawnSpec> {
    lanes
        .with_state(|s| s.spawned.last().cloned())?
        .context("no lane was spawned")
}

fn commit_all(cwd: &Path, message: &str) -> Result<()> {
    git(cwd, &["add", "-A"])?;
    git(cwd, &["commit", "-q", "-m", message])?;
    Ok(())
}

#[test]
fn bug_337_a_leak_the_lane_pushed_itself_goes_to_the_owner_and_a_fix_lane_not_to_checks() -> Result<()> {
    let (tmp, svc, host, lanes) = rig("leak-pushed")?;
    let issue = host.create_issue("Add notes", "AC: notes", &[])?.number;
    svc.queue_add("demo", issue, "test")?;
    let tick = || svc.drive_now(Some("demo"), "test");
    assert!(acted(&tick()?, "spawned impl lane"));
    let cwd = last_lane(&lanes)?.cwd;
    std::fs::write(cwd.join("notes.md"), "for SecretClient\n")?;
    commit_all(&cwd, "notes")?;
    git(&cwd, &["push", "-q", "origin", "HEAD:refs/heads/drover/issue-1"])?;
    let pr = host
        .create_pr("Add notes", "Closes #1", "drover/issue-1", "staging")?
        .number;
    set_pr_head(&host, pr, &git(&cwd, &["rev-parse", "HEAD"])?)?;

    lanes.with_state(|s| s.lanes.clear())?;
    let reports = tick()?;
    assert!(
        acted(&reports, "blocked push"),
        "a vanished lane is scanned too: {reports:?}"
    );
    let asks = svc.list_asks(Some("demo"), true)?;
    let ask = asks.first().context("no ask")?;
    assert!(ask.question.contains("already on the host"), "{}", ask.question);
    svc.answer_ask(&ask.id, RETRY_IMPL_OPTION, "owner")?;
    let reports = tick()?;
    assert!(acted(&reports, "spawned fix round 1"), "{reports:?}");
    let fix = last_lane(&lanes)?;
    assert!(fix.prompt.contains("Leak scan findings") && fix.prompt.contains("Drover replaces the pushed branch"));

    git(&fix.cwd, &["reset", "-q", "--soft", "origin/staging"])?;
    std::fs::write(fix.cwd.join("notes.md"), "SecretClient again\n")?;
    commit_all(&fix.cwd, "still leaks")?;
    finish(&lanes, "drv-demo-1-fix", "done")?;
    assert!(acted(&tick()?, "blocked push"));
    let asks = svc.list_asks(Some("demo"), true)?;
    svc.answer_ask(&asks.first().context("no second ask")?.id, RETRY_IMPL_OPTION, "owner")?;
    let reports = tick()?;
    assert!(
        acted(&reports, "spawned fix round 2"),
        "{reports:?} {:?}",
        entry(&svc, issue)?.waiting
    );
    let fix = last_lane(&lanes)?;
    assert!(
        fix.prompt.contains("Rewrite them") && !fix.prompt.contains("Never reset"),
        "{}",
        fix.prompt
    );

    std::fs::write(fix.cwd.join("notes.md"), "for a client\n")?;
    git(&fix.cwd, &["commit", "-q", "-a", "--amend", "-m", "notes"])?;
    finish(&lanes, "drv-demo-1-fix", "done")?;
    let reports = tick()?;
    assert!(acted(&reports, "pushed `drover/issue-1`"), "{reports:?}");
    let pushed = git(&tmp.join("origin.git"), &["rev-parse", "drover/issue-1"])?;
    assert_eq!(pushed, git(&fix.cwd, &["rev-parse", "HEAD"])?);
    assert!(entry(&svc, issue)?.workflow.notes.is_empty());
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn bug_337_a_spike_prototype_is_scanned_and_pushed_by_drover() -> Result<()> {
    for (tag, text, clean) in [
        ("spike-clean", "a sketch\n", true),
        ("spike-leak", "for SecretClient\n", false),
    ] {
        let (tmp, svc, host, lanes) = rig(tag)?;
        let issue = host.create_issue("Try streams", "Can we?", &[])?.number;
        svc.queue_add_spike("demo", issue, None, "test")?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned spike lane"));
        let lane = last_lane(&lanes)?;
        assert!(lane.prompt.contains("do NOT run `git push`") && !lane.prompt.contains("push -u"));
        std::fs::write(lane.cwd.join("sketch.md"), text)?;
        commit_all(&lane.cwd, "sketch")?;
        finish(
            &lanes,
            "drv-demo-1-spike",
            "## Spike findings\n### Answer\nYes.\nADR needed: no",
        )?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spike findings posted"));
        let refs = git(&tmp.join("origin.git"), &["for-each-ref", "refs/heads/wip"])?;
        assert_eq!(!refs.is_empty(), clean, "{refs}");
        let notes = host.list_issue_comments(issue)?;
        assert_eq!(notes.iter().any(|c| c.body.contains("The leak scan found")), !clean);
        assert!(!notes.iter().any(|c| c.body.contains("SecretClient")));
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}

#[test]
fn bug_337_a_retry_after_a_leak_block_is_told_what_leaked_and_to_rewrite_the_commit() -> Result<()> {
    let (tmp, svc, host, lanes) = rig("leak-retry")?;
    let issue = host.create_issue("Add notes", "AC: notes", &[])?.number;
    svc.queue_add("demo", issue, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    let last = || last_lane(&lanes);
    let first = last()?;
    assert!(!first.prompt.contains("Leak scan findings"));

    std::fs::write(first.cwd.join("SecretClient.md"), "notes\n")?;
    git(&first.cwd, &["add", "."])?;
    git(&first.cwd, &["commit", "-q", "-m", "notes"])?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "blocked push"));
    assert_eq!(entry(&svc, issue)?.stage, IssueStage::WaitingAsk);
    let asks = svc.list_asks(Some("demo"), true)?;
    let ask = asks.first().context("no ask")?;
    assert!(!ask.question.contains("SecretClient"), "{}", ask.question);

    svc.answer_ask(&ask.id, RETRY_IMPL_OPTION, "owner")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    let retry = last()?;
    for part in [
        "private-name in the file name",
        "[hidden]",
        "git reset --soft",
        "origin/staging",
    ] {
        assert!(retry.prompt.contains(part), "{part} is missing from:\n{}", retry.prompt);
    }
    assert!(!retry.prompt.contains("SecretClient"));

    git(&retry.cwd, &["reset", "-q", "--soft", "origin/staging"])?;
    git(&retry.cwd, &["mv", "SecretClient.md", "notes.md"])?;
    git(&retry.cwd, &["commit", "-q", "-m", "notes"])?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "opened PR"));
    assert!(entry(&svc, issue)?.workflow.notes.is_empty());
    let pushed = git(&tmp.join("origin.git"), &["rev-parse", "drover/issue-1"])?;
    assert_eq!(pushed, git(&retry.cwd, &["rev-parse", "HEAD"])?);
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

fn failed_github_pr(tag: &str) -> Result<(Rig, SpawnSpec)> {
    let (tmp, svc, host, lanes) = rig(tag)?;
    let mut cfg = (*svc.read_cfg()?).clone();
    let repo = cfg.repo.get_mut("demo").context("no repo")?;
    repo.provider = ProviderKind::Github;
    repo.remote.required_checks = vec!["drover/checks".into()];
    repo.max_rounds = 1;
    svc.replace_config(cfg)?;
    host.with_state(|s| s.origin = Some(tmp.join("origin.git")))?;
    let issue = host.create_issue("Add notes", "AC: notes", &[])?.number;
    svc.queue_add("demo", issue, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    let first = last_lane(&lanes)?;
    lane_work(&first.cwd, "first")?;
    set_checks(&host, &first.cwd, CheckState::Fail)?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "opened PR #2"));
    assert!(!lane_body(&first.cwd).exists(), "the PR was opened with it");
    if entry(&svc, issue)?.stage != IssueStage::Fix {
        svc.drive_now(Some("demo"), "test")?;
    }
    let fix = last_lane(&lanes)?;
    assert!(fix.prompt.contains("(round 1)"), "{}", fix.prompt);
    Ok(((tmp, svc, host, lanes), fix))
}

fn lane_body(cwd: &Path) -> PathBuf {
    cwd.join(crate::needs::path(crate::needs::Need::PrBody))
}

fn write_body(cwd: &Path, text: &str) -> Result<()> {
    let path = lane_body(cwd);
    std::fs::create_dir_all(path.parent().context("no body dir")?)?;
    Ok(std::fs::write(path, format!("Fixes #1\n\n{text}\n"))?)
}

fn lane_work(cwd: &Path, text: &str) -> Result<()> {
    std::fs::write(cwd.join("notes.md"), text)?;
    commit_all(cwd, text)?;
    write_body(cwd, text)
}

fn set_checks(host: &FakeHost, cwd: &Path, state: CheckState) -> Result<()> {
    let head = git(cwd, &["rev-parse", "HEAD"])?;
    host.with_state(|s| s.checks.insert(head, state))?;
    Ok(())
}

#[test]
fn bug_337_the_last_fix_round_is_judged_at_the_head_drover_pushed() -> Result<()> {
    for (tag, host_lags) in [("fix-head", false), ("fix-head-lag", true)] {
        let ((tmp, svc, host, lanes), fix) = failed_github_pr(tag)?;
        let old = host.get_pr(2)?.head_sha;
        lane_work(&fix.cwd, "second")?;
        set_checks(&host, &fix.cwd, CheckState::Pass)?;
        finish(&lanes, "drv-demo-1-fix", "done")?;
        if host_lags {
            host.with_state(|s| s.origin = None)?;
            let reports = svc.drive_now(Some("demo"), "test")?;
            assert!(acted(&reports, &format!("the host still shows {old}")), "{reports:?}");
            assert_eq!(entry(&svc, 1)?.stage, IssueStage::Fix);
            host.with_state(|s| s.origin = Some(tmp.join("origin.git")))?;
        }
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "spawned review lane"), "{reports:?}");
        assert!(
            !acted(&reports, "refused") && !acted(&reports, "escalated"),
            "{reports:?}"
        );
        assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 0);
        let head = git(&fix.cwd, &["rev-parse", "HEAD"])?;
        assert_eq!(entry(&svc, 1)?.head_sha, Some(head));
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}

#[test]
fn bug_337_a_fix_lanes_pr_body_is_published_on_a_host_ci_repo() -> Result<()> {
    for (tag, commits) in [("fix-body", true), ("fix-body-only", false)] {
        let ((tmp, svc, host, lanes), fix) = failed_github_pr(tag)?;
        assert_eq!(host.get_pr(2)?.body, "Fixes #1\n\nfirst");
        if commits {
            lane_work(&fix.cwd, "second")?;
        } else {
            write_body(&fix.cwd, "second")?;
        }
        finish(&lanes, "drv-demo-1-fix", "done")?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "PR #2 body updated"), "{reports:?}");
        assert_eq!(acted(&reports, "pushed `drover/issue-1`"), commits);
        assert_eq!(host.get_pr(2)?.body, "Fixes #1\n\nsecond");
        assert_eq!(host.with_state(|s| s.pr_edits.len())?, 1);
        assert!(!lane_body(&fix.cwd).exists(), "a published file is spent");
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}
