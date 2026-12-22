//! #50: a PR body the lane writes in its worktree reaches the host before the check run reads it.

use super::{acted, finish};
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::drive::WorktreeManager;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const GATE: &str = "target/gatekeeper/pr-body.md";

/// What one check run saw: its command, the PR's host body, and the body file the command names.
#[derive(Debug, Clone)]
struct Seen {
    cmd: String,
    host_body: String,
    gate_body: String,
}

/// One real worktree folder; each check run passes and records what it saw.
struct BodyWorktree {
    dir: crate::scratch::ScratchDir,
    host: FakeHost,
    seen: Mutex<Vec<Seen>>,
    pass: AtomicBool,
    /// The next check run errors before it reads anything, as a lost worker would.
    error: AtomicBool,
}

impl WorktreeManager for BodyWorktree {
    fn prepare(&self, _repo_name: &str, _cfg: &RepoConfig, _issue: u64, _branch: &str) -> Result<PathBuf> {
        Ok(self.dir.to_path_buf())
    }

    fn run_checks(&self, cwd: &Path, check_cmd: &str, _env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        if self.error.swap(false, Ordering::Relaxed) {
            return Err(anyhow!("check worker lost"));
        }
        let file = check_cmd.rsplit("--pr-body ").next().unwrap_or_default().trim();
        let seen = Seen {
            cmd: check_cmd.to_string(),
            host_body: self.host.list_prs(true)?.first().map_or_default(|p| p.body.clone()),
            gate_body: std::fs::read_to_string(cwd.join(file)).unwrap_or_default(),
        };
        self.seen.lock().map_err(|_| anyhow!("poisoned"))?.push(seen);
        Ok((self.pass.load(Ordering::Relaxed), "local gate result".into()))
    }

    fn issue_worktree(&self, _repo_name: &str, _cfg: &RepoConfig, _issue: u64) -> Option<PathBuf> {
        Some(self.dir.to_path_buf())
    }

    fn prepare_job(&self, _repo_name: &str, _cfg: &RepoConfig, _job: &str) -> Result<PathBuf> {
        Ok(self.dir.to_path_buf())
    }
}

/// A demo repo checked by `./.gatekeeper/run check`: issue #1's PR #2 is open with body `Fixes #1`, its impl lane
/// done.
fn setup(name: &str) -> Result<(DroverService, FakeHost, Arc<BodyWorktree>, Arc<FakeLaneRunner>)> {
    let dir = crate::scratch::ScratchDir::new(name)?;
    std::fs::create_dir_all(dir.join("target/gatekeeper"))?;
    std::fs::create_dir_all(dir.join(".drover"))?;
    let host = FakeHost::new();
    let worktrees = Arc::new(BodyWorktree {
        dir,
        host: host.clone(),
        seen: Mutex::new(Vec::new()),
        pass: AtomicBool::new(true),
        error: AtomicBool::new(false),
    });
    let lanes = Arc::new(FakeLaneRunner::new());
    let mut repo = BTreeMap::new();
    repo.insert(
        "demo".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            check_cmd: Some("./.gatekeeper/run check".into()),
            ci_flaky_retries: 0,
            ..RepoConfig::default()
        },
    );
    let host_clone = host.clone();
    let svc = DroverService::with_components(
        Config {
            repo,
            ..Config::default()
        },
        Store::open_memory()?,
        lanes.clone(),
        worktrees.clone(),
        Arc::new(move |_| Ok(Box::new(host_clone.clone()))),
    );
    let issue = host.create_issue("Widget", "body", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    host.create_pr("Widget", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    Ok((svc, host, worktrees, lanes))
}

fn seen(w: &BodyWorktree) -> Result<Vec<Seen>> {
    Ok(w.seen.lock().map_err(|_| anyhow!("poisoned"))?.clone())
}

fn event_kinds(svc: &DroverService) -> Result<Vec<String>> {
    Ok(svc
        .recent_events(Some("demo"), 100)?
        .into_iter()
        .map(|e| e.kind)
        .filter(|k| k.starts_with("pr-body"))
        .collect())
}

#[test]
fn a_lane_body_is_on_the_pr_before_the_gate_reads_it() -> Result<()> {
    let (svc, host, worktrees, _lanes) = setup("pushed")?;
    let body = "Fixes #1\n\n## For humans\nAdds the widget.\n\nHead: abc1234";
    std::fs::write(worktrees.dir.join(GATE), format!("{body}\n"))?;

    assert!(acted(
        &svc.drive_now(Some("demo"), "test")?,
        "body updated from target/gatekeeper/pr-body.md"
    ));
    let runs = seen(&worktrees)?;
    let run = runs.first().ok_or_else(|| anyhow!("no check run"))?;
    assert_eq!(run.host_body, body, "the host had the lane's body when the check ran");
    assert_eq!(run.gate_body, body, "the gate read the lane's body");
    assert!(run.cmd.ends_with(&format!("--pr-body {GATE}")), "{}", run.cmd);
    assert_eq!(event_kinds(&svc)?, vec!["pr-body-synced".to_string()]);
    assert_eq!(host.with_state(|s| s.pr_edits.len())?, 1);
    Ok(())
}

#[test]
fn a_drover_body_file_is_pushed_too() -> Result<()> {
    let (svc, host, worktrees, _lanes) = setup("drover")?;
    std::fs::write(worktrees.dir.join(".drover/pr-body.md"), "Fixes #1\n\nlane words\n")?;
    svc.drive_now(Some("demo"), "test")?;
    let edits = host.with_state(|s| s.pr_edits.clone())?;
    assert_eq!(edits, vec![(2, None, Some("Fixes #1\n\nlane words".to_string()))]);
    assert!(
        !worktrees.dir.join(".drover/pr-body.md").exists(),
        "a pushed lane file is spent, so it can't overwrite a later edit"
    );
    Ok(())
}

/// No lane body: nothing is pushed, and the gate reads the live body as before.
#[test]
fn without_a_lane_body_the_live_body_stands() -> Result<()> {
    let (svc, host, worktrees, _lanes) = setup("none")?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(host.with_state(|s| s.pr_edits.len())?, 0);
    let runs = seen(&worktrees)?;
    assert_eq!(runs.first().map(|r| r.gate_body.as_str()), Some("Fixes #1"));
    assert_eq!(event_kinds(&svc)?, Vec::<String>::new());
    Ok(())
}

/// A host that can't edit PRs (Anvil before PR edit): checks still run on the live body, the failure is
/// recorded, and the lane's file survives for the next try.
#[test]
fn a_refused_push_keeps_the_lane_file_and_checks_the_live_body() -> Result<()> {
    let (svc, host, worktrees, _lanes) = setup("refused")?;
    host.with_state(|s| s.fail_update_pr.insert(2))?;
    let body = "Fixes #1\n## For humans\nwords";
    std::fs::write(worktrees.dir.join(GATE), body)?;

    assert!(acted(
        &svc.drive_now(Some("demo"), "test")?,
        "failed: host refused editing PR #2"
    ));
    let runs = seen(&worktrees)?;
    let run = runs.first().ok_or_else(|| anyhow!("no check run"))?;
    assert_eq!(run.gate_body, "Fixes #1");
    assert!(
        run.cmd.ends_with("--pr-body target/gatekeeper/pr-body.live.md"),
        "{}",
        run.cmd
    );
    assert_eq!(std::fs::read_to_string(worktrees.dir.join(GATE))?, body);
    assert_eq!(
        std::fs::read_to_string(worktrees.dir.join("target/gatekeeper/pr-body.failed.md"))?,
        body,
        "the refused body is kept"
    );
    assert_eq!(event_kinds(&svc)?, vec!["pr-body-sync-failed".to_string()]);

    // The next run does not retry the same file, so no event piles up and no later host edit is overwritten.
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(event_kinds(&svc)?, vec!["pr-body-sync-failed".to_string()]);
    assert_eq!(host.with_state(|s| s.pr_edits.len())?, 0);
    Ok(())
}

/// The host edit went through but the `pr-edit` event can't be stored (a query-only store): the edit is reported
/// as done, with a warning, not as an error.
#[test]
fn an_unstored_edit_event_is_a_warning() -> Result<()> {
    let dir = crate::scratch::ScratchDir::new("unstored")?;
    let store = Store::open(&dir.join("drover.db"))?;
    let reader = store.reader()?.ok_or_else(|| anyhow!("no reader for a file store"))?;
    let host = FakeHost::new();
    host.create_pr("Widget", "Fixes #1", "drover/issue-1", "staging")?;
    let mut repo = BTreeMap::new();
    repo.insert(
        "demo".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            ..RepoConfig::default()
        },
    );
    let host_clone = host.clone();
    let svc = DroverService::with_components(
        Config {
            repo,
            ..Config::default()
        },
        reader,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(BodyWorktree {
            dir,
            host: host.clone(),
            seen: Mutex::new(Vec::new()),
            pass: AtomicBool::new(true),
            error: AtomicBool::new(false),
        }),
        Arc::new(move |_| Ok(Box::new(host_clone.clone()))),
    );
    let number = host.list_prs(true)?.first().map_or(0, |p| p.number);
    let (pr, warnings) = svc.edit_pr("demo", number, None, Some("new"), "cli")?;
    assert_eq!(pr.map(|p| p.body), Some("new".to_string()));
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("was edited, but its pr-edit event was not recorded")),
        "the edit is done, so a lost event is only a warning"
    );
    Ok(())
}

/// `drover prs edit`: a body, a title alone (keeping the body), or nothing (refused).
#[test]
fn edit_pr_replaces_the_body_or_the_title() -> Result<()> {
    let (svc, host, _worktrees, _lanes) = setup("edit")?;
    let (pr, warnings) = svc.edit_pr("demo", 2, None, Some("## For humans\nnew"), "cli")?;
    let pr = pr.ok_or_else(|| anyhow!("PR not read back"))?;
    assert_eq!((pr.title.as_str(), pr.body.as_str()), ("Widget", "## For humans\nnew"));
    assert_eq!(warnings, Vec::<String>::new());
    let (pr, _) = svc.edit_pr("demo", 2, Some("Better title"), None, "cli")?;
    let pr = pr.ok_or_else(|| anyhow!("PR not read back"))?;
    assert_eq!(
        (pr.title.as_str(), pr.body.as_str()),
        ("Better title", "## For humans\nnew")
    );
    assert!(svc.edit_pr("demo", 2, None, None, "cli").is_err());
    let title_edit = host.with_state(|s| s.pr_edits.get(1).cloned())?;
    assert_eq!(
        title_edit,
        Some((2, Some("Better title".to_string()), None)),
        "a title edit sends no body, so it can't race a body edit"
    );
    let edits = svc
        .recent_events(Some("demo"), 100)?
        .into_iter()
        .filter(|e| e.kind == "pr-edit")
        .count();
    assert_eq!(edits, 2);
    Ok(())
}

/// The host edit went through but reading the PR back fails: the edit is reported as done, with a warning, and the
/// `pr-edit` event is still stored.
#[test]
fn a_failed_read_back_after_an_edit_is_a_warning() -> Result<()> {
    let (svc, host, _worktrees, _lanes) = setup("readback")?;
    host.with_state(|s| {
        s.fail_get_pr.insert(2);
    })?;
    let (pr, warnings) = svc.edit_pr("demo", 2, None, Some("## For humans\nnew"), "cli")?;
    assert!(pr.is_none());
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("was edited, but reading it back failed")),
        "{warnings:?}"
    );
    assert_eq!(host.with_state(|s| s.pr_edits.len())?, 1);
    let edits = svc
        .recent_events(Some("demo"), 100)?
        .into_iter()
        .filter(|e| e.kind == "pr-edit")
        .count();
    assert_eq!(edits, 1);
    Ok(())
}

fn failed_anvil(name: &str) -> Result<(DroverService, FakeHost, Arc<BodyWorktree>, Arc<FakeLaneRunner>)> {
    let (svc, host, worktrees, lanes) = setup(name)?;
    let mut cfg = (*svc.read_cfg()?).clone();
    let repo = cfg.repo.get_mut("demo").ok_or_else(|| anyhow!("missing repo"))?;
    repo.provider = ProviderKind::Anvil;
    repo.slug = "demo".into();
    repo.private_names = vec!["fixture-marker".into()];
    repo.check_cmd = Some(format!(
        "DROVER_PRIVATE_NAMES=fixture-marker {}",
        crate::needs::gatekeeper_check_cmd()
    ));
    svc.replace_config(cfg)?;
    worktrees.pass.store(false, Ordering::Relaxed);
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(seen(&worktrees)?.len(), 1);
    Ok((svc, host, worktrees, lanes))
}

#[test]
fn anvil_rechecks_a_fixed_lane_body_on_the_same_head_without_another_repair() -> Result<()> {
    let (svc, host, worktrees, lanes) = failed_anvil("unchanged")?;
    svc.drive_now(Some("demo"), "test")?;
    let before = host.get_pr(2)?;
    let good = format!(
        "Fixes #1\n\n## For humans\nFixed the evidence.\n\nHead: {}",
        before.head_sha
    );
    std::fs::write(
        worktrees.dir.join(crate::needs::path(crate::needs::Need::PrBody)),
        &good,
    )?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(seen(&worktrees)?.len(), 1);
    assert_eq!(host.get_pr(2)?.body, before.body);
    finish(&lanes, "drv-demo-1-fix", "done")?;
    worktrees.pass.store(true, Ordering::Relaxed);
    svc.drive_now(Some("demo"), "test")?;
    let after = host.get_pr(2)?;
    assert_eq!(after.head_sha, before.head_sha);
    assert_eq!(after.body, good);
    let runs = seen(&worktrees)?;
    assert_eq!(runs.len(), 2);
    assert!(runs.last().is_some_and(|r| r.gate_body == good && r.host_body == good));
    assert_eq!(host.pr_checks(&after)?, crate::model::CheckState::Pass);
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(seen(&worktrees)?.len(), 2);
    assert_eq!(
        svc.queue_list(Some("demo"), false)?
            .first()
            .and_then(|e| e.lane.as_deref()),
        Some("drv-demo-1-review")
    );
    Ok(())
}

#[test]
fn anvil_direct_body_edit_spends_only_one_fresh_check() -> Result<()> {
    let (svc, host, worktrees, _lanes) = failed_anvil("direct")?;
    let pr = host.get_pr(2)?;
    let changed = format!("Fixes #1\n\n## For humans\nFirst revision.\n\nHead: {}", pr.head_sha);
    host.edit_pr(2, None, Some(&changed))?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(seen(&worktrees)?.len(), 2);
    host.edit_pr(2, None, Some(&format!("  {changed}\n")))?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(seen(&worktrees)?.len(), 2);
    assert_eq!(host.pr_checks(&pr)?, crate::model::CheckState::Fail);
    Ok(())
}

#[test]
fn configured_hygiene_names_do_not_hide_gatekeeper_inputs_or_appear_in_diagnostics() -> Result<()> {
    let (svc, host, worktrees, _lanes) = failed_anvil("prefix")?;
    let runs = seen(&worktrees)?;
    let r = runs.first().ok_or_else(|| anyhow!("missing run"))?;
    assert_eq!(r.gate_body, "Fixes #1");
    assert!(r
        .cmd
        .contains(&format!("GATEKEEPER_HEAD='{}'", host.get_pr(2)?.head_sha)));
    assert!(r.cmd.contains("--base 'origin/staging'"));
    assert!(r.cmd.ends_with(&format!("--pr-body {GATE}")));
    let state = serde_json::to_string(&svc.queue_list(Some("demo"), false)?)?;
    assert!(!state.contains("fixture-marker") && !r.cmd.contains("fixture-marker"));
    Ok(())
}

#[test]
fn anvil_unchanged_fix_gets_one_recheck_before_asking_the_owner() -> Result<()> {
    let (svc, host, worktrees, lanes) = failed_anvil("bounded")?;
    svc.drive_now(Some("demo"), "test")?;
    finish(&lanes, "drv-demo-1-fix", "the gate still fails")?;
    for _ in 0..4 {
        svc.drive_now(Some("demo"), "test")?;
    }
    assert_eq!(seen(&worktrees)?.len(), 2);
    assert_eq!(host.pr_checks(&host.get_pr(2)?)?, crate::model::CheckState::Fail);
    let asks = svc.list_asks(Some("demo"), true)?;
    assert_eq!(asks.len(), 1);
    let ask = asks.first().ok_or_else(|| anyhow!("missing escalation"))?;
    assert!(ask.question.contains("unchanged"));
    svc.answer_ask(&ask.id, "Give one more fix round", "owner")?;
    svc.drive_now(Some("demo"), "test")?;
    let entries = svc.queue_list(Some("demo"), false)?;
    assert_eq!(entries.first().and_then(|e| e.lane.as_deref()), Some("drv-demo-1-fix"));
    Ok(())
}

#[test]
fn anvil_preserves_an_external_edit_over_a_copy_of_the_failed_body() -> Result<()> {
    let (svc, host, worktrees, _) = failed_anvil("stale-copy")?;
    let before = host.get_pr(2)?;
    let path = worktrees.dir.join(crate::needs::path(crate::needs::Need::PrBody));
    std::fs::write(&path, &before.body)?;
    let fixed = format!("Fixes #1\n\n## For humans\nCorrect evidence for {}", before.head_sha);
    host.edit_pr(2, None, Some(&fixed))?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(seen(&worktrees)?.len(), 2);
    assert_eq!(host.get_pr(2)?.body, fixed);
    assert!(seen(&worktrees)?.last().is_some_and(|r| r.gate_body == fixed));
    Ok(())
}

#[test]
fn anvil_body_refresh_cannot_replace_failure_with_an_empty_gate() -> Result<()> {
    let (svc, host, worktrees, _) = failed_anvil("gate-removed")?;
    let mut cfg = (*svc.read_cfg()?).clone();
    cfg.repo
        .get_mut("demo")
        .ok_or_else(|| anyhow!("missing repo"))?
        .check_cmd = None;
    svc.replace_config(cfg)?;
    host.edit_pr(2, None, Some("Fixes #1\n\n## For humans\nNew evidence."))?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(seen(&worktrees)?.len(), 1);
    assert_eq!(host.pr_checks(&host.get_pr(2)?)?, crate::model::CheckState::Fail);
    Ok(())
}

#[test]
fn legacy_failure_on_current_head_uses_the_already_published_correction_once() -> Result<()> {
    let (svc, host, worktrees, _) = failed_anvil("upgrade")?;
    let pr = host.get_pr(2)?;
    svc.with_store(|s| {
        let mut e = s.queue_get("demo", 1)?.ok_or_else(|| anyhow!("missing issue"))?;
        e.workflow.failed_input = None;
        e.workflow.checked_input = None;
        s.queue_upsert(&e)
    })?;
    let fixed = format!("Fixes #1\n\n## For humans\nAlready published for {}", pr.head_sha);
    host.edit_pr(2, None, Some(&fixed))?;
    std::fs::write(
        worktrees.dir.join(crate::needs::path(crate::needs::Need::PrBody)),
        &fixed,
    )?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    let runs = seen(&worktrees)?;
    assert_eq!(runs.len(), 2);
    assert!(runs
        .last()
        .is_some_and(|r| r.host_body == fixed && r.gate_body == fixed));
    assert_eq!(host.pr_checks(&pr)?, crate::model::CheckState::Fail);
    let saved = serde_json::to_string(&svc.queue_list(Some("demo"), false)?)?;
    assert!(saved.contains("body_digest") && !saved.contains("Already published"));
    Ok(())
}

#[test]
fn a_passed_recheck_is_not_repeated_while_another_check_fails() -> Result<()> {
    let (svc, host, worktrees, lanes) = failed_anvil("other-check")?;
    svc.drive_now(Some("demo"), "test")?;
    let head = host.get_pr(2)?.head_sha;
    let good = format!("Fixes #1\n\n## For humans\nFixed the evidence.\n\nHead: {head}");
    std::fs::write(
        worktrees.dir.join(crate::needs::path(crate::needs::Need::PrBody)),
        &good,
    )?;
    finish(&lanes, "drv-demo-1-fix", "done")?;
    worktrees.pass.store(true, Ordering::Relaxed);
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(seen(&worktrees)?.len(), 2);
    host.post_commit_status(&head, "failure", "lint/other", "another named check failed")?;
    for _ in 0..3 {
        svc.drive_now(Some("demo"), "test")?;
    }
    assert_eq!(seen(&worktrees)?.len(), 2);
    Ok(())
}

#[test]
fn legacy_failure_rechecks_a_pending_body_without_the_head_sha_once() -> Result<()> {
    let (svc, host, worktrees, _) = failed_anvil("legacy-pending")?;
    svc.with_store(|s| {
        let mut e = s.queue_get("demo", 1)?.ok_or_else(|| anyhow!("missing issue"))?;
        e.workflow.failed_input = None;
        e.workflow.checked_input = None;
        s.queue_upsert(&e)
    })?;
    let corrected = "Fixes #1\n\n## For humans\nCorrected description";
    std::fs::write(
        worktrees.dir.join(crate::needs::path(crate::needs::Need::PrBody)),
        corrected,
    )?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(host.get_pr(2)?.body, corrected);
    assert_eq!(seen(&worktrees)?.len(), 2);
    for _ in 0..3 {
        svc.drive_now(Some("demo"), "test")?;
    }
    assert_eq!(seen(&worktrees)?.len(), 2);
    Ok(())
}

#[test]
fn a_refused_body_that_cannot_be_spent_is_not_new_evidence_every_tick() -> Result<()> {
    let (svc, host, worktrees, _) = failed_anvil("refused-unspent")?;
    host.with_state(|s| s.fail_update_pr.insert(2))?;
    // The refused body can't be saved, so the lane's file can't be spent and stays pending.
    std::fs::create_dir_all(worktrees.dir.join("target/gatekeeper/pr-body.failed.md"))?;
    let lane = worktrees.dir.join(crate::needs::path(crate::needs::Need::PrBody));
    std::fs::write(&lane, "Fixes #1\n\n## For humans\nRefused description")?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(seen(&worktrees)?.len(), 2);
    assert!(lane.exists(), "the file could not be spent");
    for _ in 0..4 {
        svc.drive_now(Some("demo"), "test")?;
    }
    assert_eq!(seen(&worktrees)?.len(), 2);
    assert_eq!(event_kinds(&svc)?, vec!["pr-body-sync-failed".to_string()]);
    assert_eq!(host.pr_checks(&host.get_pr(2)?)?, crate::model::CheckState::Fail);
    Ok(())
}

#[test]
fn legacy_failure_rechecks_a_direct_host_edit_without_the_head_sha_once() -> Result<()> {
    let (svc, host, worktrees, lanes) = failed_anvil("legacy-direct")?;
    svc.drive_now(Some("demo"), "test")?;
    finish(&lanes, "drv-demo-1-fix", "done")?;
    svc.with_store(|s| {
        let mut e = s.queue_get("demo", 1)?.ok_or_else(|| anyhow!("missing issue"))?;
        e.workflow.failed_input = None;
        e.workflow.checked_input = None;
        s.queue_upsert(&e)
    })?;
    let corrected = "Fixes #1\n\n## For humans\nCites the commit before the integration merge.";
    host.edit_pr(2, None, Some(corrected))?;
    svc.drive_now(Some("demo"), "test")?;
    let runs = seen(&worktrees)?;
    assert_eq!(runs.len(), 2);
    assert!(runs.last().is_some_and(|r| r.gate_body == corrected));
    for _ in 0..3 {
        svc.drive_now(Some("demo"), "test")?;
    }
    assert_eq!(seen(&worktrees)?.len(), 2);
    Ok(())
}

#[test]
fn a_stale_lane_body_that_cannot_be_spent_never_replaces_a_later_host_edit() -> Result<()> {
    let (svc, host, worktrees, _) = failed_anvil("stale-unspent")?;
    // The lane file still holds the body the check failed with, and its folder is read-only so it can't be spent.
    let lane_dir = worktrees.dir.join(".drover");
    std::fs::write(
        worktrees.dir.join(crate::needs::path(crate::needs::Need::PrBody)),
        host.get_pr(2)?.body,
    )?;
    set_readonly(&lane_dir, true)?;
    let good = "Fixes #1\n\n## For humans\nPublished correction";
    host.edit_pr(2, None, Some(good))?;
    let mut bodies = Vec::new();
    for _ in 0..3 {
        svc.drive_now(Some("demo"), "test")?;
        bodies.push(host.get_pr(2)?.body);
    }
    set_readonly(&lane_dir, false)?;
    assert_eq!(bodies, vec![good.to_string(); 3]);
    assert_eq!(seen(&worktrees)?.len(), 2, "the host edit is checked once");
    Ok(())
}

fn set_readonly(dir: &Path, readonly: bool) -> Result<()> {
    let mut perms = std::fs::metadata(dir)?.permissions();
    perms.set_readonly(readonly);
    Ok(std::fs::set_permissions(dir, perms)?)
}

#[test]
fn a_head_the_pr_returns_to_still_publishes_its_corrected_body() -> Result<()> {
    let (svc, host, worktrees, lanes) = failed_anvil("return-head")?;
    let first = host.get_pr(2)?.head_sha;
    for head in ["e".repeat(40), first.clone()] {
        host.with_state(|s| {
            if let Some(p) = s.prs.get_mut(&2) {
                p.head_sha = head;
            }
        })?;
        svc.drive_now(Some("demo"), "test")?;
    }
    finish(&lanes, "drv-demo-1-fix", "done")?;
    let good = "Fixes #1\n\n## For humans\nCorrection on the first head";
    std::fs::write(worktrees.dir.join(crate::needs::path(crate::needs::Need::PrBody)), good)?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(host.get_pr(2)?.head_sha, first);
    assert_eq!(host.get_pr(2)?.body, good);
    assert!(seen(&worktrees)?.last().is_some_and(|r| r.gate_body == good));
    Ok(())
}

/// Review finding 1 (round 7): a body the host refused once, whose file drive spent, is pushed when the lane writes
/// it again after the host accepts edits.
#[test]
fn a_refused_body_written_again_is_pushed_once_the_host_accepts_edits() -> Result<()> {
    let (svc, host, worktrees, _) = failed_anvil("refused-rewrite")?;
    host.with_state(|s| s.fail_update_pr.insert(2))?;
    let lane = worktrees.dir.join(crate::needs::path(crate::needs::Need::PrBody));
    let good = "Fixes #1\n\n## For humans\nCorrection the host refused once";
    std::fs::write(&lane, good)?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(seen(&worktrees)?.len(), 2);
    assert!(!lane.exists(), "the refused file is spent");
    host.with_state(|s| s.fail_update_pr.remove(&2))?;
    std::fs::write(&lane, good)?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(host.get_pr(2)?.body, good);
    let runs = seen(&worktrees)?;
    assert_eq!(runs.len(), 3);
    assert!(runs.last().is_some_and(|r| r.gate_body == good && r.host_body == good));
    Ok(())
}

/// Review finding 2 (round 7): a recheck after an unchanged fix that errors in the worker, or while publishing its
/// status, is still owed: it runs again instead of starting another fix.
#[test]
fn an_errored_recheck_after_a_fix_runs_again() -> Result<()> {
    let (svc, host, worktrees, lanes) = failed_anvil("worker-error")?;
    let svc = Arc::new(svc.with_drive_lock_for_test(worktrees.dir.join("drive.lock")));
    let mut cfg = (*svc.read_cfg()?).clone();
    cfg.work_dir = worktrees.dir.to_path_buf();
    cfg.repo.get_mut("demo").ok_or_else(|| anyhow!("missing repo"))?.heavy = true;
    cfg.min_free_disk_gb = Some(0);
    svc.replace_config(cfg.clone())?;
    let names: std::collections::BTreeSet<String> = ["demo".to_string()].into();
    svc.drive_now(Some("demo"), "test")?;
    finish(&lanes, "drv-demo-1-fix", "done")?;
    worktrees.error.store(true, Ordering::Relaxed);
    svc.drive_daemon(Some(&names), "test")?;
    svc.wait_check_worker();
    assert_eq!(seen(&worktrees)?.len(), 1, "the worker errored before the gate ran");
    cfg.min_free_disk_gb = Some(u64::MAX);
    svc.replace_config(cfg.clone())?;
    svc.drive_daemon(Some(&names), "test")?;
    svc.wait_check_worker();
    assert_eq!(seen(&worktrees)?.len(), 1, "low disk defers the retry");
    cfg.min_free_disk_gb = Some(0);
    svc.replace_config(cfg)?;
    host.with_state(|s| s.fail_commit_status = true)?;
    svc.drive_daemon(Some(&names), "test")?;
    svc.wait_check_worker();
    assert_eq!(
        seen(&worktrees)?.len(),
        2,
        "the retry ran, but its status was not published"
    );
    host.with_state(|s| s.fail_commit_status = false)?;
    worktrees.pass.store(true, Ordering::Relaxed);
    svc.drive_daemon(Some(&names), "test")?;
    svc.wait_check_worker();
    assert_eq!(seen(&worktrees)?.len(), 3);
    assert_eq!(host.pr_checks(&host.get_pr(2)?)?, crate::model::CheckState::Pass);
    assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 0, "no owner ask");
    let fixes = svc
        .recent_events(Some("demo"), 100)?
        .iter()
        .filter(|e| e.kind == "spawn-fix")
        .count();
    assert_eq!(fixes, 1, "no second fix round");
    Ok(())
}

/// Review finding 3 (round 7): a stale lane file does not hide a correction the lane wrote to the gate file.
#[test]
fn a_stale_lane_file_does_not_hide_a_gate_file_correction() -> Result<()> {
    let (svc, host, worktrees, _) = failed_anvil("stale-lane-gate")?;
    let lane = worktrees.dir.join(crate::needs::path(crate::needs::Need::PrBody));
    std::fs::write(&lane, host.get_pr(2)?.body)?;
    let good = "Fixes #1\n\n## For humans\nCorrection in the gate file";
    std::fs::write(worktrees.dir.join(GATE), good)?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(host.get_pr(2)?.body, good);
    let runs = seen(&worktrees)?;
    assert_eq!(runs.len(), 2);
    assert!(runs.last().is_some_and(|r| r.gate_body == good));
    assert!(!lane.exists(), "the stale lane file is spent");
    Ok(())
}

#[derive(Debug)]
enum Pause {
    Lanes,
    Commands,
    BeforeCommandAdmission,
}

#[test]
fn capacity_waits_preserve_a_failed_workers_retry() -> Result<()> {
    for background in [false, true] {
        for pause in [Pause::Lanes, Pause::Commands, Pause::BeforeCommandAdmission] {
            retry_through_pause(background, &pause)?;
        }
    }
    Ok(())
}

fn retry_through_pause(background: bool, pause: &Pause) -> Result<()> {
    let (svc, host, worktrees, lanes) = failed_anvil("capacity-retry")?;
    let svc = Arc::new(svc);
    let names = ["demo".to_string()].into();
    let daemon = || -> Result<()> {
        svc.drive_daemon(Some(&names), "test")?;
        svc.wait_check_worker();
        Ok(())
    };
    svc.drive_now(Some("demo"), "test")?;
    finish(&lanes, "drv-demo-1-fix", "done")?;
    worktrees.error.store(true, Ordering::Relaxed);
    daemon()?;
    assert_eq!(seen(&worktrees)?.len(), 1);
    let mut cfg = (*svc.read_cfg()?).clone();
    cfg.state_db = worktrees.dir.join("state.db");
    cfg.repo.get_mut("demo").ok_or_else(|| anyhow!("missing repo"))?.heavy = true;
    cfg.heavy_commands = !matches!(pause, Pause::Lanes);
    let config = worktrees.dir.join("limits.toml");
    let mut limit = |n| {
        cfg.max_heavy_in_flight = Some(n);
        cfg.save(&config)
    };
    limit(usize::from(matches!(pause, Pause::BeforeCommandAdmission)))?;
    svc.replace_config(Config::load(&config)?)?;
    limit(0)?;
    if background {
        daemon()?;
    } else {
        svc.drive_now(Some("demo"), "test")?;
    }
    assert_eq!(seen(&worktrees)?.len(), 1, "no capacity");
    limit(1)?;
    svc.replace_config(Config::load(&config)?)?;
    worktrees.pass.store(true, Ordering::Relaxed);
    daemon()?;
    assert_eq!(seen(&worktrees)?.len(), 2, "background={background}, pause={pause:?}");
    assert_eq!(host.pr_checks(&host.get_pr(2)?)?, crate::model::CheckState::Pass);
    assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 0);
    let events = svc.recent_events(Some("demo"), 100)?;
    assert_eq!(events.iter().filter(|e| e.kind == "spawn-fix").count(), 1);
    Ok(())
}
