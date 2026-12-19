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
    dir: PathBuf,
    host: FakeHost,
    seen: Mutex<Vec<Seen>>,
}

impl WorktreeManager for BodyWorktree {
    fn prepare(&self, _repo_name: &str, _cfg: &RepoConfig, _issue: u64, _branch: &str) -> Result<PathBuf> {
        Ok(self.dir.clone())
    }

    fn run_checks(&self, cwd: &Path, check_cmd: &str, _env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        let file = check_cmd.rsplit("--pr-body ").next().unwrap_or_default().trim();
        let seen = Seen {
            cmd: check_cmd.to_string(),
            host_body: self.host.list_prs(true)?.first().map_or_default(|p| p.body.clone()),
            gate_body: std::fs::read_to_string(cwd.join(file)).unwrap_or_default(),
        };
        self.seen.lock().map_err(|_| anyhow!("poisoned"))?.push(seen);
        Ok((true, "ok".into()))
    }

    fn prepare_job(&self, _repo_name: &str, _cfg: &RepoConfig, _job: &str) -> Result<PathBuf> {
        Ok(self.dir.clone())
    }
}

/// A demo repo checked by `./.gatekeeper/run check`: issue #1's PR #2 is open with body `Fixes #1`, its impl lane
/// done.
fn setup(name: &str) -> Result<(DroverService, FakeHost, Arc<BodyWorktree>, Arc<FakeLaneRunner>)> {
    let dir = std::env::temp_dir().join(format!("drv-pr-body-sync-{}-{name}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(dir.join("target/gatekeeper"))?;
    std::fs::create_dir_all(dir.join(".drover"))?;
    let host = FakeHost::new();
    let worktrees = Arc::new(BodyWorktree {
        dir,
        host: host.clone(),
        seen: Mutex::new(Vec::new()),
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
    let dir = std::env::temp_dir().join(format!("drv-pr-body-sync-{}-unstored", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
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
