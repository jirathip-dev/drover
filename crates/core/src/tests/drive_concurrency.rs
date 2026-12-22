//! Concurrency guarantees when `drive` runs slow checks/subprocesses alongside API/MCP/CLI writes (#95).

use super::finish;
use crate::amend::OWNER_NOTES_KEY;
use crate::config::{Config, ProviderKind, PushConfig, RepoConfig, WebhookConfig};
use crate::db::Store;
use crate::drive::{DriveReport, WorktreeManager};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::IssueStage;
use crate::push::{self, PushSubscription, PushTransport};
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::Result;
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Parks `run_checks` on a channel barrier so tests can deterministically interleave concurrent writes without sleeps.
struct GatedChecks {
    calls: AtomicUsize,
    fail: std::sync::atomic::AtomicBool,
    error: std::sync::atomic::AtomicBool,
    entered: Mutex<Option<mpsc::Sender<()>>>,
    release: Mutex<mpsc::Receiver<()>>,
    /// Checks for these issues' checkouts always fail with an infrastructure error.
    error_issues: Mutex<Vec<u64>>,
    /// A real Git checkout returned by `prepare`, whose head, branch and cleanliness are read with Git.
    git: Mutex<Option<PathBuf>>,
}

impl GatedChecks {
    fn inert() -> Arc<Self> {
        Arc::new(Self::with_release(mpsc::channel().1))
    }

    fn with_release(release: mpsc::Receiver<()>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail: std::sync::atomic::AtomicBool::new(false),
            error: std::sync::atomic::AtomicBool::new(false),
            entered: Mutex::new(None),
            release: Mutex::new(release),
            error_issues: Mutex::default(),
            git: Mutex::new(None),
        }
    }

    /// From now on only these issues' checks hit a runner error.
    fn break_only(&self, issues: &[u64]) -> Result<()> {
        *self.error_issues.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = issues.to_vec();
        Ok(())
    }

    fn git(&self) -> Result<Option<crate::drive::GitWorktreeManager>> {
        let git = self.git.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
        Ok(git
            .as_ref()
            .map(|dir| crate::drive::GitWorktreeManager { work_dir: dir.clone() }))
    }
}

impl WorktreeManager for GatedChecks {
    fn prepare(&self, _: &str, _: &RepoConfig, issue: u64, _: &str) -> Result<PathBuf> {
        if let Some(git) = self.git()? {
            return Ok(git.work_dir);
        }
        Ok(PathBuf::from(format!("/tmp/noop-{issue}")))
    }

    fn checked_out_head(&self, cfg: &RepoConfig, cwd: &Path) -> Result<Option<String>> {
        self.git()?.map_or(Ok(None), |git| git.checked_out_head(cfg, cwd))
    }

    fn checked_out_branch(&self, cfg: &RepoConfig, cwd: &Path) -> Result<Option<String>> {
        self.git()?.map_or(Ok(None), |git| git.checked_out_branch(cfg, cwd))
    }

    fn is_dirty(&self, cfg: &RepoConfig, cwd: &Path) -> Result<Option<bool>> {
        self.git()?.map_or(Ok(None), |git| git.is_dirty(cfg, cwd))
    }

    fn run_checks(&self, cwd: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let broken = self
            .error_issues
            .lock()
            .map_err(|_| anyhow::anyhow!("poisoned"))?
            .clone();
        anyhow::ensure!(
            !broken
                .iter()
                .any(|issue| cwd == Path::new(&format!("/tmp/noop-{issue}"))),
            "check runner unavailable"
        );
        let entered = self.entered.lock().map_err(|_| anyhow::anyhow!("poisoned"))?.take();
        if let Some(tx) = entered {
            tx.send(())?;
            let rx = self.release.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
            rx.recv_timeout(Duration::from_secs(30))?;
        }
        anyhow::ensure!(!self.error.load(Ordering::SeqCst), "check command unavailable");
        Ok((!self.fail.load(Ordering::SeqCst), "check output".into()))
    }

    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        Ok(PathBuf::from("/tmp/noop"))
    }
}

struct CountingPush {
    sent: Arc<AtomicUsize>,
}

impl PushTransport for CountingPush {
    fn post(&self, _endpoint: &str, _headers: &[(String, String)], _body: &[u8]) -> Result<u16> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        Ok(201)
    }
}

struct GatedHarness {
    dir: PathBuf,
    db: PathBuf,
    svc: Arc<DroverService>,
    host: FakeHost,
    lanes: Arc<FakeLaneRunner>,
    gate: Arc<GatedChecks>,
    release_tx: mpsc::Sender<()>,
}

impl GatedHarness {
    fn new(tag: &str, mut cfg: Config, push: Option<Arc<dyn PushTransport>>) -> Result<Self> {
        let dir = temp_dir(tag)?;
        let db = dir.join("state.db");
        cfg.work_dir = dir.join("work");
        cfg.repo.entry("demo".into()).or_insert_with(test_repo_cfg);
        let (release_tx, release_rx) = mpsc::channel();
        let gate = Arc::new(GatedChecks::with_release(release_rx));
        let host = FakeHost::new();
        let lanes = Arc::new(FakeLaneRunner::new());
        let host_for_svc = host.clone();
        let mut svc = DroverService::with_components(
            cfg,
            Store::open(&db)?,
            lanes.clone(),
            gate.clone(),
            Arc::new(move |_| Ok(Box::new(host_for_svc.clone()))),
        );
        if let Some(transport) = push {
            svc = svc.with_inline_push(transport);
        }
        Ok(Self {
            dir,
            db,
            svc: Arc::new(svc),
            host,
            lanes,
            gate,
            release_tx,
        })
    }

    /// Create issue #1, advance it through impl + PR creation, and leave it ready for `RunChecks`.
    fn ready_issue_one_for_checks(&self) -> Result<u64> {
        let i1 = self.host.create_issue("First", "Body 1", &[])?;
        self.svc.queue_add("demo", i1.number, "test")?;
        self.svc.drive_now(Some("demo"), "test")?;
        self.host
            .create_pr("First", &format!("Fixes #{}", i1.number), "drover/issue-1", "staging")?;
        finish(&self.lanes, "drv-demo-1-impl", "done")?;
        Ok(i1.number)
    }

    /// Spawn `drive_now("demo")` on a background thread and wait until it enters `run_checks`.
    fn park_drive_in_checks(&self) -> Result<JoinHandle<Result<Vec<DriveReport>>>> {
        let (entered_tx, entered_rx) = mpsc::channel();
        *self.gate.entered.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = Some(entered_tx);
        let driver = Arc::clone(&self.svc);
        let handle = std::thread::spawn(move || driver.drive_now(Some("demo"), "test"));
        entered_rx.recv_timeout(Duration::from_secs(10))?;
        Ok(handle)
    }

    fn start_worker(&self) -> Result<mpsc::Receiver<()>> {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        self.svc.set_kick_hook(Arc::new(move |_, reason| {
            if reason == "local check finished" {
                let _sent = done_tx.send(());
            }
        }));
        *self.gate.entered.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = Some(entered_tx);
        self.svc.drive_daemon(None, "daemon")?;
        entered_rx.recv_timeout(Duration::from_secs(10))?;
        Ok(done_rx)
    }

    fn finish_worker(&self, done: &mpsc::Receiver<()>) -> Result<()> {
        self.release_tx.send(())?;
        done.recv_timeout(Duration::from_secs(10))?;
        Ok(())
    }

    /// Like [`Self::ready_issue_one_for_checks`] for two issues, in queue order.
    fn ready_two_issues_for_checks(&self) -> Result<[u64; 2]> {
        let first = self.host.create_issue("First", "Body 1", &[])?.number;
        let second = self.host.create_issue("Second", "Body 2", &[])?.number;
        self.svc.queue_add("demo", first, "test")?;
        self.svc.queue_add("demo", second, "test")?;
        self.svc.drive_now(Some("demo"), "test")?;
        for issue in [first, second] {
            self.host.create_pr(
                "PR",
                &format!("Fixes #{issue}"),
                &format!("drover/issue-{issue}"),
                "staging",
            )?;
            finish(&self.lanes, &format!("drv-demo-{issue}-impl"), "done")?;
        }
        Ok([first, second])
    }

    /// Run one daemon drive and wait until any check it dispatched has released the worker.
    fn daemon_tick(&self) -> Result<()> {
        self.svc.drive_daemon(None, "tick")?;
        self.svc.wait_check_worker();
        Ok(())
    }

    /// Like [`Self::daemon_tick`] for a kick that names only `repo`.
    fn kick_tick(&self, repo: &str) -> Result<()> {
        self.svc.drive_daemon(Some(&[repo.to_string()].into()), "kick")?;
        self.svc.wait_check_worker();
        Ok(())
    }

    /// Queue a new issue in `repo` and take it through impl and PR creation, ready for `RunChecks`.
    fn ready_in(&self, repo: &str) -> Result<u64> {
        let issue = self.host.create_issue("Other", "body", &[])?.number;
        self.svc.queue_add(repo, issue, "test")?;
        self.svc.drive_now(Some(repo), "test")?;
        self.host.create_pr(
            "PR",
            &format!("Fixes #{issue}"),
            &format!("drover/issue-{issue}"),
            "staging",
        )?;
        finish(&self.lanes, &format!("drv-{repo}-{issue}-impl"), "done")?;
        Ok(issue)
    }

    fn started(&self, issue: u64) -> Result<usize> {
        self.started_in("demo", issue)
    }

    fn started_in(&self, repo: &str, issue: u64) -> Result<usize> {
        Ok(self
            .svc
            .recent_events(Some(repo), 200)?
            .iter()
            .filter(|e| e.kind == "checks-started" && e.issue == Some(issue))
            .count())
    }

    fn waiting(&self, issue: u64) -> Result<String> {
        Ok(self
            .svc
            .queue_list(Some("demo"), false)?
            .into_iter()
            .find(|q| q.issue == issue)
            .and_then(|q| q.waiting)
            .unwrap_or_default())
    }

    fn edit_pr(&self, edit: impl FnOnce(&mut crate::model::HostPr)) -> Result<()> {
        self.host.with_state(|s| s.prs.values_mut().next().map(edit))?;
        Ok(())
    }

    fn release(&self, handle: JoinHandle<Result<Vec<DriveReport>>>) -> Result<Vec<DriveReport>> {
        self.release_tx.send(())?;
        handle.join().map_err(|_| anyhow::anyhow!("drive panicked"))?
    }
}

#[test]
fn housekeep_allows_dispatch_after_scan_and_rechecks_ci_ownership() -> Result<()> {
    let h = GatedHarness::new("housekeep-ci", Config::default(), None)?;
    let issue = h.host.create_issue("First", "Body 1", &[])?;
    let pr = h.host.create_pr("First", "Fixes #1", "drover/issue-1", "staging")?;
    h.svc.queue_add_from_pr("demo", issue.number, pr.number, "test")?;
    let cfg = h.svc.read_cfg()?;
    let checkout = super::housekeep::managed_worktree(&cfg.work_dir, "demo", "issue-1")?;
    let base = super::housekeep::managed_worktree(&cfg.work_dir, "demo", "issue-1-ratchet-base")?;
    let host = h.host.clone();
    let peer = DroverService::with_components(
        (*cfg).clone(),
        Store::open(&h.db)?,
        h.lanes.clone(),
        h.gate.clone(),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    );
    let (entered, scanned) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let housekeeping = std::thread::spawn(move || {
        let mut first = true;
        peer.housekeep_with_budget_for_test(
            "test",
            1,
            &mut |_| {
                if std::mem::take(&mut first) {
                    assert!(entered.send(()).is_ok());
                    assert!(paused.recv_timeout(Duration::from_secs(10)).is_ok());
                }
            },
            &mut |_| {},
        )
    });
    scanned.recv_timeout(Duration::from_secs(10))?;
    let done = h.start_worker()?;
    resume.send(())?;
    let report = housekeeping
        .join()
        .map_err(|_| anyhow::anyhow!("housekeeping panicked"))??;
    h.finish_worker(&done)?;
    assert!(report.removed_worktrees.is_empty(), "{report:?}");
    assert!(checkout.exists() && base.exists());
    Ok(())
}

#[test]
fn daemon_check_releases_dispatcher_and_protects_the_same_checkout_across_services() -> Result<()> {
    let h = GatedHarness::new("daemon-ci", Config::default(), None)?;
    let first = h.ready_issue_one_for_checks()?;
    let done = h.start_worker()?;
    let other = h.host.create_issue("Independent", "new work", &[])?.number;
    h.svc.queue_add("demo", other, "test")?;
    h.svc.drive_daemon(None, "kick")?;
    let work = h.svc.queue_list(Some("demo"), false)?;
    assert!(work.iter().any(|q| q.issue == other && q.lane.is_some()));
    assert!(work
        .iter()
        .any(|q| q.issue == first && q.waiting.as_deref() == Some("checks running")));
    let host = h.host.clone();
    let peer = DroverService::with_components(
        (*h.svc.read_cfg()?).clone(),
        Store::open(&h.db)?,
        h.lanes.clone(),
        h.gate.clone(),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    );
    assert!(peer.clean(None, true, 14, "test").is_err());
    peer.drive_now(None, "cli")?;
    assert_eq!(h.gate.calls.load(Ordering::SeqCst), 1);
    assert!(h.host.with_state(|s| s.checks.is_empty())?);
    h.finish_worker(&done)?;
    assert_eq!(h.host.with_state(|s| s.checks.len())?, 1);
    h.svc.drive_daemon(None, "kick")?;
    assert!(h.lanes.with_state(|s| s.spawned.iter().any(|l| l.role == "review"))?);
    Ok(())
}

#[test]
fn daemon_check_discards_stale_pr_and_releases_worker_for_the_new_head() -> Result<()> {
    let h = GatedHarness::new("stale-ci", Config::default(), None)?;
    h.ready_issue_one_for_checks()?;
    let done = h.start_worker()?;
    let new_head = "a".repeat(40);
    h.host.with_state(|s| {
        if let Some(pr) = s.prs.values_mut().next() {
            pr.head_sha.clone_from(&new_head);
        }
    })?;
    h.finish_worker(&done)?;
    assert!(h.host.with_state(|s| s.checks.is_empty())?);
    assert!(h
        .svc
        .recent_events(Some("demo"), 10)?
        .iter()
        .any(|e| e.kind == "checks-stale"));
    h.gate.fail.store(true, Ordering::SeqCst);
    let next = h.start_worker()?;
    h.finish_worker(&next)?;
    assert_eq!(
        h.host.with_state(|s| s.checks.get(&new_head).copied())?,
        Some(crate::model::CheckState::Fail)
    );
    h.svc.drive_daemon(None, "kick")?;
    assert!(h.lanes.with_state(|s| s
        .spawned
        .iter()
        .any(|l| l.role == "fix" && l.prompt.contains("check output")))?);
    Ok(())
}

#[test]
fn daemon_check_is_not_dispatched_for_a_retargeted_pr() -> Result<()> {
    let h = GatedHarness::new("retarget-ci", Config::default(), None)?;
    let issue = h.ready_issue_one_for_checks()?;
    let done = h.start_worker()?;
    h.edit_pr(|pr| pr.base_branch = "main".into())?;
    h.finish_worker(&done)?;
    assert!(h
        .svc
        .recent_events(Some("demo"), 10)?
        .iter()
        .any(|e| e.kind == "checks-stale"));
    for _ in 0..3 {
        h.daemon_tick()?;
    }
    assert_eq!(h.gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.started(issue)?, 1);
    assert!(h.waiting(issue)?.contains("targets `main`, not `staging`"));
    Ok(())
}

fn sh_git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A real Git worktree for `issue`'s check, checked out detached (as `prepare_issue` falls back to when
/// `worktree add -B` fails) or on the PR branch, with the PR head pointed at it: `(worktree, head)`.
fn real_check_worktree(h: &GatedHarness, issue: u64, detach: bool) -> Result<(PathBuf, String)> {
    let repo = h.dir.join("repo");
    std::fs::create_dir_all(&repo)?;
    sh_git(&repo, &["init", "-b", "staging"])?;
    std::fs::write(repo.join("README.md"), "hello\n")?;
    sh_git(&repo, &["add", "."])?;
    sh_git(&repo, &["commit", "-m", "init"])?;
    let branch = format!("drover/issue-{issue}");
    sh_git(&repo, &["branch", &branch])?;
    let wt = h.dir.join("wt");
    let wt_arg = wt.to_string_lossy().into_owned();
    if detach {
        sh_git(&repo, &["worktree", "add", "--detach", &wt_arg, "staging"])?;
    } else {
        sh_git(&repo, &["worktree", "add", &wt_arg, &branch])?;
    }
    let head = sh_git(&wt, &["rev-parse", "HEAD"])?;
    h.edit_pr(|pr| pr.head_sha.clone_from(&head))?;
    *h.gate.git.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = Some(wt.clone());
    Ok((wt, head))
}

#[test]
fn daemon_check_refuses_a_detached_checkout_before_dispatch() -> Result<()> {
    let h = GatedHarness::new("detached-ci", Config::default(), None)?;
    let issue = h.ready_issue_one_for_checks()?;
    let (wt, head) = real_check_worktree(&h, issue, true)?;
    for _ in 0..3 {
        h.daemon_tick()?;
    }
    assert_eq!(h.gate.calls.load(Ordering::SeqCst), 0);
    assert!(h.waiting(issue)?.contains("worktree is detached"));
    // Once the PR branch is checked out, the same head is admitted and its result is published.
    sh_git(&wt, &["checkout", &format!("drover/issue-{issue}")])?;
    h.daemon_tick()?;
    assert_eq!(h.gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.host.with_state(|s| s.checks.get(&head).copied())?,
        Some(crate::model::CheckState::Pass)
    );
    Ok(())
}

/// The gatekeeper PR body files drive writes into the worktree before a run are drover's own, so a checkout
/// without an ignore rule for them stays clean and the passing result is published.
#[test]
fn daemon_gatekeeper_check_publishes_despite_drovers_own_body_files() -> Result<()> {
    let mut cfg = Config::default();
    let mut repo_cfg = test_repo_cfg();
    repo_cfg.check_cmd = Some("gatekeeper check".into());
    cfg.repo.insert("demo".into(), repo_cfg);
    let h = GatedHarness::new("gate-body-ci", cfg, None)?;
    let issue = h.ready_issue_one_for_checks()?;
    let (wt, head) = real_check_worktree(&h, issue, false)?;
    h.daemon_tick()?;
    assert!(wt.join(crate::drive::GATE_PR_BODY_DIR).join("pr-body.md").is_file());
    assert_eq!(h.gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.host.with_state(|s| s.checks.get(&head).copied())?,
        Some(crate::model::CheckState::Pass)
    );
    // An untracked file of the lane's own still makes the checkout dirty.
    std::fs::write(wt.join("stray.txt"), "x")?;
    assert_eq!(h.gate.is_dirty(&test_repo_cfg(), &wt)?, Some(true));
    Ok(())
}

#[test]
fn daemon_check_error_lets_other_ready_checks_run_before_retrying() -> Result<()> {
    let h = GatedHarness::new("error-turn-ci", Config::default(), None)?;
    let [first, second] = h.ready_two_issues_for_checks()?;
    h.gate.break_only(&[first])?;
    h.daemon_tick()?;
    assert_eq!((h.started(first)?, h.started(second)?), (1, 0));
    assert!(h.waiting(first)?.starts_with(crate::drive::checks::ERROR_WAIT));
    h.daemon_tick()?;
    assert_eq!((h.started(first)?, h.started(second)?), (1, 1));
    assert!(h.waiting(first)?.starts_with(crate::drive::checks::ERROR_WAIT));
    h.daemon_tick()?;
    assert_eq!((h.started(first)?, h.started(second)?), (2, 1));
    Ok(())
}

/// A host that rejects the status post must not leave the check ready to run again ahead of the others.
#[test]
fn daemon_check_status_post_failure_lets_other_ready_checks_run() -> Result<()> {
    let h = GatedHarness::new("status-fail-ci", Config::default(), None)?;
    let [first, second] = h.ready_two_issues_for_checks()?;
    h.host.with_state(|s| s.fail_commit_status = true)?;
    h.daemon_tick()?;
    assert_eq!((h.started(first)?, h.started(second)?), (1, 0));
    assert!(h.waiting(first)?.starts_with(crate::drive::checks::ERROR_WAIT));
    h.daemon_tick()?;
    assert_eq!((h.started(first)?, h.started(second)?), (1, 1));
    assert!(h.waiting(second)?.starts_with(crate::drive::checks::ERROR_WAIT));
    h.host.with_state(|s| s.fail_commit_status = false)?;
    h.daemon_tick()?;
    h.daemon_tick()?;
    assert_eq!((h.started(first)?, h.started(second)?), (2, 2));
    assert_eq!(h.host.with_state(|s| s.checks.len())?, 2);
    Ok(())
}

/// Errored checks take turns: a permanently broken one cannot keep a recovered one from its retry.
#[test]
fn daemon_check_errors_rotate_so_a_recovered_check_is_retried() -> Result<()> {
    let h = GatedHarness::new("error-rotate-ci", Config::default(), None)?;
    let [first, second] = h.ready_two_issues_for_checks()?;
    h.gate.error.store(true, Ordering::SeqCst);
    h.daemon_tick()?;
    h.daemon_tick()?;
    assert_eq!((h.started(first)?, h.started(second)?), (1, 1));
    assert!(h.waiting(second)?.starts_with(crate::drive::checks::ERROR_WAIT));
    h.gate.error.store(false, Ordering::SeqCst);
    h.gate.break_only(&[first])?;
    h.daemon_tick()?;
    assert_eq!((h.started(first)?, h.started(second)?), (2, 1));
    h.daemon_tick()?;
    assert_eq!((h.started(first)?, h.started(second)?), (2, 2));
    assert!(!h.waiting(second)?.starts_with(crate::drive::checks::ERROR_WAIT));
    assert!(h.waiting(first)?.starts_with(crate::drive::checks::ERROR_WAIT));
    Ok(())
}

/// Kicks that name one repository at a time keep each repository's retry turn, so a check that has recovered
/// is retried even when the other repository's errored check runs between every pair of `demo` retries.
#[test]
fn daemon_check_retries_rotate_per_repo_across_alternating_kicks() -> Result<()> {
    let mut cfg = Config::default();
    cfg.repo.insert("other".into(), test_repo_cfg());
    let h = GatedHarness::new("error-rotate-repos-ci", cfg, None)?;
    let [first, second] = h.ready_two_issues_for_checks()?;
    let third = h.ready_in("other")?;
    h.gate.error.store(true, Ordering::SeqCst);
    h.kick_tick("demo")?;
    h.kick_tick("demo")?;
    assert_eq!((h.started(first)?, h.started(second)?), (1, 1));
    // Consecutive `demo` kicks with no other repository in between: the first retry goes to the head of the queue.
    h.gate.error.store(false, Ordering::SeqCst);
    h.gate.break_only(&[first, third])?;
    h.kick_tick("demo")?;
    assert_eq!((h.started(first)?, h.started(second)?), (2, 1));
    // Fresh and retried checks in `other` run between `demo` retries without resetting its turn.
    for round in 1..=4 {
        h.kick_tick("other")?;
        assert_eq!(h.started_in("other", third)?, round);
        h.kick_tick("demo")?;
    }
    assert_eq!(h.started(second)?, 2, "the recovered check got its retry");
    assert!(!h.waiting(second)?.starts_with(crate::drive::checks::ERROR_WAIT));
    assert_eq!(h.started(first)?, 5);
    assert!(h.waiting(first)?.starts_with(crate::drive::checks::ERROR_WAIT));
    assert!(h.svc.queue_list(Some("other"), false)?.iter().any(|q| q.issue == third
        && q.waiting
            .as_deref()
            .is_some_and(|w| w.starts_with(crate::drive::checks::ERROR_WAIT))));
    Ok(())
}

#[test]
fn daemon_check_reserves_a_build_slot_until_completion() -> Result<()> {
    let mut cfg = Config {
        max_heavy_in_flight: Some(1),
        max_heavy_checks: Some(0),
        ..Config::default()
    };
    cfg.repo.insert(
        "demo".into(),
        RepoConfig {
            heavy: true,
            ..test_repo_cfg()
        },
    );
    let h = GatedHarness::new("heavy-ci", cfg, None)?;
    h.ready_issue_one_for_checks()?;
    let done = h.start_worker()?;
    let other = h.host.create_issue("Second", "body", &[])?.number;
    h.svc.queue_add("demo", other, "test")?;
    h.svc.drive_daemon(None, "kick")?;
    assert_eq!(h.svc.status()?.heavy.active, 1);
    assert!(h
        .svc
        .queue_list(Some("demo"), false)?
        .iter()
        .any(|q| q.issue == other && q.lane.is_none()));
    h.finish_worker(&done)?;
    h.svc.drive_daemon(None, "kick")?;
    assert!(h
        .svc
        .queue_list(Some("demo"), false)?
        .iter()
        .any(|q| q.issue == other && q.lane.is_some()));
    Ok(())
}

#[test]
fn daemon_check_shutdown_drains_an_error_and_restart_ignores_unlocked_metadata() -> Result<()> {
    let h = GatedHarness::new("drain-ci", Config::default(), None)?;
    h.ready_issue_one_for_checks()?;
    let done = h.start_worker()?;
    h.gate.error.store(true, Ordering::SeqCst);
    h.release_tx.send(())?;
    h.svc.drain_check_worker();
    assert!(done.try_recv().is_err());
    assert!(h.host.with_state(|s| s.checks.is_empty())?);
    assert!(h
        .svc
        .recent_events(Some("demo"), 10)?
        .iter()
        .any(|e| e.kind == "checks-error"));
    let host = h.host.clone();
    let restart = DroverService::with_components(
        (*h.svc.read_cfg()?).clone(),
        Store::open(&h.db)?,
        h.lanes.clone(),
        h.gate.clone(),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    );
    h.gate.error.store(false, Ordering::SeqCst);
    restart.drive_now(None, "cli")?;
    assert_eq!(h.gate.calls.load(Ordering::SeqCst), 2);
    assert_eq!(h.host.with_state(|s| s.checks.len())?, 1);
    Ok(())
}

#[test]
fn daemon_check_does_not_publish_if_the_body_changes_at_the_same_head() -> Result<()> {
    let h = GatedHarness::new("body-ci", Config::default(), None)?;
    h.ready_issue_one_for_checks()?;
    let done = h.start_worker()?;
    h.host.with_state(|s| {
        for pr in s.prs.values_mut() {
            pr.body.push_str("\nNew evidence");
        }
    })?;
    h.finish_worker(&done)?;
    assert!(h.host.with_state(|s| s.checks.is_empty())?);
    Ok(())
}

#[test]
fn daemon_check_does_not_advance_past_a_new_owner_ask() -> Result<()> {
    let h = GatedHarness::new("ask-ci", Config::default(), None)?;
    let n = h.ready_issue_one_for_checks()?;
    let done = h.start_worker()?;
    h.svc.create_ask(
        "demo",
        Some(n),
        "owner",
        "Pending decision",
        &["Continue".into()],
        "owner",
    )?;
    h.finish_worker(&done)?;
    assert!(h.host.with_state(|s| s.checks.is_empty())?);
    assert!(h
        .svc
        .recent_events(Some("demo"), 10)?
        .iter()
        .any(|e| e.kind == "checks-stale"));
    Ok(())
}

impl Drop for GatedHarness {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

fn temp_dir(tag: &str) -> Result<PathBuf> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("drover-issue95-{tag}-{}-{n}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn test_repo_cfg() -> RepoConfig {
    RepoConfig {
        provider: ProviderKind::Forgejo,
        slug: "example/demo".into(),
        check_cmd: Some("cargo test".into()),
        max_in_flight: 3,
        ..RepoConfig::default()
    }
}

fn sample_sub(endpoint: &str) -> Result<PushSubscription> {
    let device = push::generate_key()?;
    Ok(PushSubscription {
        endpoint: endpoint.into(),
        p256dh: push::b64url_encode(&push::public_bytes(&device)),
        auth: "BTBZMqHH6r4Tts7J_aSIgg".into(),
        label: Some("test-device".into()),
        created_at: 0,
    })
}

fn assert_queue_save_drive_guards(svc: &DroverService, parked_issue: u64, deleted_issue: u64) -> Result<()> {
    svc.with_store_ro(|s| {
        let e4 = s
            .queue_get("demo", parked_issue)?
            .ok_or_else(|| anyhow::anyhow!("missing #{parked_issue}"))?;
        let mut stale_parked = e4.clone();
        stale_parked.stage = IssueStage::Impl;
        stale_parked.lane = Some(format!("drv-demo-{parked_issue}-impl"));
        stale_parked.waiting = None;
        assert!(!s.queue_save_drive(&stale_parked)?);
        let after = s
            .queue_get("demo", parked_issue)?
            .ok_or_else(|| anyhow::anyhow!("missing #{parked_issue}"))?;
        assert_eq!(after.stage, IssueStage::Parked);
        assert_eq!(after.waiting, e4.waiting);
        assert_eq!(after.lane, None);

        let mut stale_deleted = e4;
        stale_deleted.issue = deleted_issue;
        assert!(!s.queue_save_drive(&stale_deleted)?);
        assert!(s.queue_get("demo", deleted_issue)?.is_none());
        Ok::<(), anyhow::Error>(())
    })?
}

fn assert_concurrent_mutations_survived(svc: &DroverService, issues: [u64; 4], pos_before: i64) -> Result<()> {
    let [n1, n2, n3, n4] = issues;
    let e1 = svc
        .with_store_ro(|s| s.queue_get("demo", n1))??
        .ok_or_else(|| anyhow::anyhow!("missing #1"))?;
    assert_eq!(e1.position, pos_before);
    assert_eq!(e1.blocked_by, vec![n2]);
    assert!(e1
        .workflow
        .notes
        .get(OWNER_NOTES_KEY)
        .is_some_and(|n| n.contains("keep tests deterministic")));
    assert!(e1.head_sha.is_some());

    let e2 = svc
        .with_store_ro(|s| s.queue_get("demo", n2))??
        .ok_or_else(|| anyhow::anyhow!("missing #2"))?;
    assert_eq!(e2.stage, IssueStage::Impl);
    assert!(svc.with_store_ro(|s| s.queue_get("demo", n3))??.is_none());
    let e4 = svc
        .with_store_ro(|s| s.queue_get("demo", n4))??
        .ok_or_else(|| anyhow::anyhow!("missing #4"))?;
    assert_eq!(e4.stage, IssueStage::Parked);
    assert_queue_save_drive_guards(svc, n4, n3)
}

/// While `drive` is parked in `run_checks` on issue #1, concurrent `amend`, `reorder`, `set_blockers`, `park`,
/// `queue_remove`, and `answer_ask` mutations are all preserved when `drive` finishes the tick.
#[test]
fn drive_preserves_concurrent_amend_reorder_blockers_remove_park_and_answer() -> Result<()> {
    let h = GatedHarness::new("preserve", Config::default(), None)?;
    let n1 = h.ready_issue_one_for_checks()?;
    let n2 = h.host.create_issue("Second", "Body 2", &[])?.number;
    let n3 = h.host.create_issue("Third", "Body 3", &[])?.number;
    let n4 = h.host.create_issue("Fourth", "Body 4", &[])?.number;

    h.svc.queue_add("demo", n2, "test")?;
    let ask2 = h
        .svc
        .create_ask("demo", Some(n2), "owner", "Proceed?", &["Retry".into()], "test")?;
    h.svc.with_store_ro(|s| {
        if let Some(mut e) = s.queue_get("demo", n2)? {
            e.stage = IssueStage::WaitingAsk;
            e.waiting = Some(format!("ask {}", ask2.id));
            s.queue_upsert(&e)?;
        }
        Ok::<(), anyhow::Error>(())
    })??;
    h.svc.queue_add("demo", n3, "test")?;
    h.svc.queue_add("demo", n4, "test")?;

    let drive = h.park_drive_in_checks()?;
    h.svc.amend("demo", n1, "keep tests deterministic", false, "owner")?;
    h.svc.queue_reorder("demo", &[n3, n1, n4, n2], "owner")?;
    h.svc.queue_set_blockers("demo", n1, &[n2], "owner")?;
    assert!(h.svc.queue_remove("demo", n3, "owner")?);
    assert!(h.svc.queue_set_parked("demo", n4, true, "owner")?);
    h.svc.answer_ask(&ask2.id, "Retry", "owner")?;

    let pos_before = h
        .svc
        .with_store_ro(|s| s.queue_get("demo", n1))??
        .ok_or_else(|| anyhow::anyhow!("missing #1"))?
        .position;
    let reports = h.release(drive)?;
    assert!(
        reports
            .iter()
            .flat_map(|r| &r.actions)
            .any(|a| a.contains("checks passed")),
        "{reports:?}"
    );
    assert_concurrent_mutations_survived(&h.svc, [n1, n2, n3, n4], pos_before)
}

/// Concurrent writes from the service AND a second WAL SQLite connection while `drive` runs produce zero `SQLITE_BUSY`
/// errors.
#[test]
fn concurrent_drive_and_wal_writers_have_zero_sqlite_busy() -> Result<()> {
    let h = GatedHarness::new("wal-busy", Config::default(), None)?;
    let _ = h.ready_issue_one_for_checks()?;
    let mut extras = Vec::new();
    for idx in 2..=12 {
        extras.push(h.host.create_issue(&format!("Issue {idx}"), "Body", &[])?.number);
    }

    let drive = h.park_drive_in_checks()?;
    let db_ext = h.db.clone();
    let external = std::thread::spawn(move || -> Result<()> {
        let other = Store::open(&db_ext)?;
        for n in 0..30_u64 {
            other.append_event("demo", Some(1), "external-write", "cli", &serde_json::json!({"n": n}))?;
        }
        Ok(())
    });

    let svc_writer = Arc::clone(&h.svc);
    let api_writer = std::thread::spawn(move || -> Result<()> {
        for issue in extras {
            svc_writer.queue_add("demo", issue, "http")?;
            let ask = svc_writer.create_ask("demo", Some(issue), "owner", "Q?", &["Ok".into()], "http")?;
            svc_writer.answer_ask(&ask.id, "Ok", "owner")?;
        }
        Ok(())
    });

    let svc = Arc::clone(&h.svc);
    let _ = h.release(drive)?;
    external.join().map_err(|_| anyhow::anyhow!("external panicked"))??;
    api_writer
        .join()
        .map_err(|_| anyhow::anyhow!("api writer panicked"))??;
    assert_eq!(svc.queue_list(Some("demo"), false)?.len(), 12);
    Ok(())
}

/// An ask opened via `create_ask` while `drive` is parked in `run_checks` is pushed once (by `create_ask`), never
/// double-pushed when `drive` completes.
#[test]
fn concurrent_create_ask_during_drive_is_not_double_pushed() -> Result<()> {
    let cfg = Config {
        push: PushConfig {
            subject: Some("mailto:owner@example.com".into()),
            ttl_secs: Some(3600),
        },
        ..Config::default()
    };
    let sent = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(CountingPush {
        sent: Arc::clone(&sent),
    });
    let h = GatedHarness::new("no-double-push", cfg, Some(transport))?;
    h.svc
        .push_subscribe(&sample_sub("https://push.example/sub1")?, "test")?;
    let _ = h.ready_issue_one_for_checks()?;

    let drive = h.park_drive_in_checks()?;
    h.svc
        .create_ask("demo", Some(99), "owner", "Manual ask", &["Ok".into()], "owner")?;
    assert_eq!(sent.load(Ordering::SeqCst), 1, "create_ask pushes once");

    let _ = h.release(drive)?;
    assert_eq!(
        sent.load(Ordering::SeqCst),
        1,
        "drive finishing must not re-push the concurrent create_ask"
    );
    Ok(())
}

/// Once initialized in SQLite, `push_vapid_public_key` reads via the query-only reader and caches in memory without
/// touching the write mutex.
#[test]
fn push_vapid_public_key_reads_and_caches_without_write_lock() -> Result<()> {
    let dir = temp_dir("vapid-cache")?;
    let db = dir.join("state.db");

    let seeded = DroverService::with_components(
        Config::default(),
        Store::open(&db)?,
        Arc::new(FakeLaneRunner::new()),
        GatedChecks::inert(),
        Arc::new(|_| Ok(Box::new(FakeHost::new()))),
    )
    .push_vapid_public_key()?;

    let svc = Arc::new(DroverService::with_components(
        Config::default(),
        Store::open(&db)?,
        Arc::new(FakeLaneRunner::new()),
        GatedChecks::inert(),
        Arc::new(|_| Ok(Box::new(FakeHost::new()))),
    ));

    let (held_tx, held_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let holder_svc = Arc::clone(&svc);
    let holder = std::thread::spawn(move || -> Result<()> {
        holder_svc.with_store(|_s| {
            held_tx.send(())?;
            release_rx.recv_timeout(Duration::from_secs(10))?;
            Ok(())
        })
    });
    held_rx.recv_timeout(Duration::from_secs(10))?;

    let (done_tx, done_rx) = mpsc::channel();
    let reader = Arc::clone(&svc);
    std::thread::spawn(move || {
        let res = (|| -> Result<(String, String)> {
            let cold = reader.push_vapid_public_key()?;
            let warm = reader.push_vapid_public_key()?;
            Ok((cold, warm))
        })();
        drop(done_tx.send(res));
    });
    let (cold, warm) = done_rx.recv_timeout(Duration::from_secs(2))??;
    assert_eq!(cold, seeded);
    assert_eq!(warm, seeded);

    release_tx.send(())?;
    holder.join().map_err(|_| anyhow::anyhow!("holder panicked"))??;
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

/// A slow/unresponsive webhook receiver never delays `answer_ask` because webhook delivery runs in a background thread.
#[test]
fn answer_ask_webhook_dispatch_is_non_blocking() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        if let Ok((_stream, _)) = listener.accept() {
            if release_rx.recv_timeout(Duration::from_secs(15)).is_ok() {}
        }
    });

    let cfg = Config {
        webhook: vec![WebhookConfig {
            url: format!("http://{addr}/hook"),
            events: vec!["ask.answered".into()],
            secret: String::new(),
        }],
        ..Config::default()
    };
    let svc = Arc::new(DroverService::with_components(
        cfg,
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        GatedChecks::inert(),
        Arc::new(|_| Ok(Box::new(FakeHost::new()))),
    ));
    let ask = svc.create_ask("demo", Some(1), "owner", "Ship?", &["Yes".into()], "test")?;

    let (done_tx, done_rx) = mpsc::channel();
    let caller = Arc::clone(&svc);
    let ask_id = ask.id.clone();
    std::thread::spawn(move || {
        drop(done_tx.send(caller.answer_ask(&ask_id, "Yes", "owner")));
    });
    let answered = done_rx.recv_timeout(Duration::from_secs(2))??;
    assert_eq!(answered.answer.as_deref(), Some("Yes"));

    drop(release_tx);
    drop(server.join());
    Ok(())
}

/// One-shot channel barrier for synchronizing a background `drive_now` thread with a test thread.
struct Gate {
    entered: Mutex<Option<mpsc::Sender<()>>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl Gate {
    fn armed() -> (Self, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        (
            Self {
                entered: Mutex::new(Some(entered_tx)),
                release: Mutex::new(release_rx),
            },
            entered_rx,
            release_tx,
        )
    }

    fn disarmed() -> (Self, mpsc::Sender<()>) {
        let (release_tx, release_rx) = mpsc::channel();
        (
            Self {
                entered: Mutex::new(None),
                release: Mutex::new(release_rx),
            },
            release_tx,
        )
    }

    fn arm(&self) -> Result<mpsc::Receiver<()>> {
        let (tx, rx) = mpsc::channel();
        *self.entered.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = Some(tx);
        Ok(rx)
    }

    fn hit(&self) -> Result<()> {
        let entered = self.entered.lock().map_err(|_| anyhow::anyhow!("poisoned"))?.take();
        if let Some(tx) = entered {
            tx.send(())?;
            self.release
                .lock()
                .map_err(|_| anyhow::anyhow!("poisoned"))?
                .recv_timeout(Duration::from_secs(30))?;
        }
        Ok(())
    }
}

/// Wraps `FakeLaneRunner`, optionally gating `spawn_lane`/`close_lane` on a `Gate` or failing `spawn_lane`.
struct GatedLanes {
    inner: Arc<FakeLaneRunner>,
    spawn_gate: Option<(u64, Gate)>,
    close_gate: Option<Gate>,
    fail_spawn: bool,
}

impl crate::shed::LaneRunner for GatedLanes {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<crate::model::LaneInfo>> {
        self.inner.list_lanes(repo)
    }
    fn spawn_lane(&self, spec: &crate::shed::SpawnSpec) -> Result<crate::model::LaneInfo> {
        if let Some((issue, gate)) = &self.spawn_gate {
            if spec.issue == *issue {
                gate.hit()?;
            }
        }
        if self.fail_spawn {
            anyhow::bail!("simulated shed spawn failure");
        }
        self.inner.spawn_lane(spec)
    }
    fn read_lane(&self, name: &str, lines: usize) -> Result<String> {
        self.inner.read_lane(name, lines)
    }
    fn close_lane(&self, name: &str) -> Result<()> {
        if let Some(gate) = &self.close_gate {
            gate.hit()?;
        }
        self.inner.close_lane(name)
    }
    fn send_lane(&self, name: &str, text: &str) -> Result<()> {
        self.inner.send_lane(name, text)
    }
}

struct DesignApprovalHarness {
    dir: PathBuf,
    host: FakeHost,
    inner_lanes: Arc<FakeLaneRunner>,
    gated_lanes: Arc<GatedLanes>,
    release_tx: mpsc::Sender<()>,
    svc: Arc<DroverService>,
}

fn design_approval_harness(name: &str) -> Result<DesignApprovalHarness> {
    let dir = temp_dir(name)?;
    let mut cfg = Config::default();
    cfg.repo.insert(
        "demo".into(),
        RepoConfig {
            roles: vec!["design".into(), "impl".into()],
            approve_pre_impl: true,
            ..test_repo_cfg()
        },
    );
    let host = FakeHost::new();
    let inner_lanes = Arc::new(FakeLaneRunner::new());
    let (close_gate, release_tx) = Gate::disarmed();
    let gated_lanes = Arc::new(GatedLanes {
        inner: Arc::clone(&inner_lanes),
        spawn_gate: None,
        close_gate: Some(close_gate),
        fail_spawn: false,
    });
    let host_for_svc = host.clone();
    let svc = Arc::new(DroverService::with_components(
        cfg,
        Store::open(&dir.join("state.db"))?,
        gated_lanes.clone(),
        GatedChecks::inert(),
        Arc::new(move |_| Ok(Box::new(host_for_svc.clone()))),
    ));
    Ok(DesignApprovalHarness {
        dir,
        host,
        inner_lanes,
        gated_lanes,
        release_tx,
        svc,
    })
}

fn assert_stale_wait_and_unpark_guards(svc: &DroverService, issue: u64) -> Result<()> {
    let stale_waiting = svc
        .with_store_ro(|s| s.queue_get("demo", issue))??
        .ok_or_else(|| anyhow::anyhow!("missing issue"))?;
    assert_eq!(stale_waiting.stage, IssueStage::WaitingAsk);
    assert_eq!(stale_waiting.workflow.done, vec!["design"]);
    let asks = svc.list_asks(Some("demo"), true)?;
    let ask = asks.first().ok_or_else(|| anyhow::anyhow!("missing approval ask"))?;

    svc.answer_ask(&ask.id, "Request revisions: split into two phases", "owner")?;
    let mut stale_wait_update = stale_waiting;
    stale_wait_update.waiting = Some("waiting on owner ask".into());
    svc.with_store_ro(|s| {
        let expected_pr = crate::db::ExpectedPrState::from_entry(&stale_wait_update);
        assert!(!s.queue_save_drive_wait(&stale_wait_update, IssueStage::WaitingAsk, &expected_pr, true, false)?);
        assert!(!s.queue_save_drive(&stale_wait_update)?);
        Ok::<(), anyhow::Error>(())
    })??;

    let after = svc
        .with_store_ro(|s| s.queue_get("demo", issue))??
        .ok_or_else(|| anyhow::anyhow!("missing issue"))?;
    assert_eq!(after.stage, IssueStage::Queued);
    assert!(after.workflow.done.is_empty(), "revision request must reopen design");
    assert!(after.workflow.notes.contains_key("design-feedback"));

    assert!(svc.queue_set_parked("demo", issue, true, "owner")?);
    let stale_parked = svc
        .with_store_ro(|s| s.queue_get("demo", issue))??
        .ok_or_else(|| anyhow::anyhow!("missing issue"))?;
    assert!(svc.queue_set_parked("demo", issue, false, "owner")?);
    svc.with_store_ro(|s| {
        let expected_pr = crate::db::ExpectedPrState::from_entry(&stale_parked);
        assert!(!s.queue_save_drive_wait(&stale_parked, IssueStage::Parked, &expected_pr, false, false)?);
        assert!(!s.queue_save_drive(&stale_parked)?);
        Ok::<(), anyhow::Error>(())
    })?
}

/// While a finished `design` lane is being harvested, no stage-approval ask is visible until `close_lane` finishes
/// and commits atomically with `WaitingAsk` + `workflow.done`. And once an owner answers (requesting revisions) or
/// unparks an entry, stale drive saves cannot revert it or skip stage approval.
#[test]
fn stage_approval_answer_during_harvest_close_and_wait_is_never_dropped() -> Result<()> {
    let h = design_approval_harness("stage-approval-race")?;
    let issue = h.host.create_issue("Design me", "Body", &["design".into()])?;
    h.svc.queue_add("demo", issue.number, "test")?;
    h.svc.drive_now(Some("demo"), "test")?;
    finish(
        &h.inner_lanes,
        &format!("drv-demo-{}-design", issue.number),
        "Design v1",
    )?;

    let entered_rx = h
        .gated_lanes
        .close_gate
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing close gate"))?
        .arm()?;
    let driver = Arc::clone(&h.svc);
    let handle = std::thread::spawn(move || driver.drive_now(Some("demo"), "test"));
    entered_rx.recv_timeout(Duration::from_secs(10))?;

    // During `close_lane`, the approval ask must not exist yet (would race `answer_ask` against `stage = Design`).
    assert_eq!(h.svc.list_asks(Some("demo"), true)?.len(), 0);

    h.release_tx.send(())?;
    handle.join().map_err(|_| anyhow::anyhow!("drive panicked"))??;

    assert_stale_wait_and_unpark_guards(&h.svc, issue.number)?;

    // Next drive must rerun `design` (never skip straight to `impl`).
    h.svc.drive_now(Some("demo"), "test")?;
    let rerun = h
        .svc
        .with_store_ro(|s| s.queue_get("demo", issue.number))??
        .ok_or_else(|| anyhow::anyhow!("missing issue"))?;
    assert_eq!(rerun.stage, IssueStage::Design);
    drop(std::fs::remove_dir_all(&h.dir));
    Ok(())
}

/// Wraps `FakeHost` and parks `close_issue` for a specific issue number so tests can mutate SQLite mid-rethink.
struct GatedCloseHost {
    inner: FakeHost,
    gate_issue: u64,
    entered: Mutex<Option<mpsc::Sender<()>>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl RepoHost for GatedCloseHost {
    fn provider_name(&self) -> &'static str {
        self.inner.provider_name()
    }
    fn list_issues(&self, open_only: bool) -> Result<Vec<crate::model::HostIssue>> {
        self.inner.list_issues(open_only)
    }
    fn get_issue(&self, number: u64) -> Result<crate::model::HostIssue> {
        self.inner.get_issue(number)
    }
    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<crate::model::HostIssue> {
        self.inner.create_issue(title, body, labels)
    }
    fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
        self.inner.comment_issue(number, body)
    }
    fn edit_issue_body(&self, number: u64, body: &str) -> Result<()> {
        self.inner.edit_issue_body(number, body)
    }
    fn close_issue(&self, number: u64) -> Result<()> {
        if number == self.gate_issue {
            let entered = self.entered.lock().map_err(|_| anyhow::anyhow!("poisoned"))?.take();
            if let Some(tx) = entered {
                tx.send(())?;
                self.release
                    .lock()
                    .map_err(|_| anyhow::anyhow!("poisoned"))?
                    .recv_timeout(Duration::from_secs(30))?;
            }
        }
        self.inner.close_issue(number)
    }
    fn add_labels(&self, number: u64, labels: &[String]) -> Result<()> {
        self.inner.add_labels(number, labels)
    }
    fn list_prs(&self, open_only: bool) -> Result<Vec<crate::model::HostPr>> {
        self.inner.list_prs(open_only)
    }
    fn list_open_prs(&self) -> Result<Vec<crate::model::HostPr>> {
        self.inner.list_open_prs()
    }
    fn mark_pr_ready(&self, pr_number: u64) -> Result<()> {
        self.inner.mark_pr_ready(pr_number)
    }
    fn get_pr(&self, number: u64) -> Result<crate::model::HostPr> {
        self.inner.get_pr(number)
    }
    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<crate::model::HostPr> {
        self.inner.create_pr(title, body, head, base)
    }
    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()> {
        self.inner.edit_pr(pr_number, title, body)
    }
    fn pr_diff(&self, number: u64) -> Result<String> {
        self.inner.pr_diff(number)
    }
    fn pr_checks(&self, pr: &crate::model::HostPr) -> Result<crate::model::CheckState> {
        self.inner.pr_checks(pr)
    }
    fn post_commit_status(&self, sha: &str, state: &str, context: &str, description: &str) -> Result<()> {
        self.inner.post_commit_status(sha, state, context, description)
    }
    fn merge_pr(&self, target: &crate::model::PendingMerge, grant: &drover_laws::merge::MayMerge) -> Result<()> {
        self.inner.merge_pr(target, grant)
    }
}

fn mutate_rethink_children_concurrently(store: &Mutex<Store>, rethink: u64, children: [u64; 4]) -> Result<()> {
    let [c_close_rm, c_close_edit, c_unblock_edit, c_unblock_rm] = children;
    let s = store.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
    assert!(s.queue_remove("demo", c_close_rm, "owner")?);
    assert!(s.queue_remove("demo", c_unblock_rm, "owner")?);
    s.queue_reorder("demo", &[c_unblock_edit, c_close_edit], "owner")?;
    s.queue_set_blockers("demo", c_close_edit, &[rethink, 999], "owner")?;
    s.queue_set_blockers("demo", c_unblock_edit, &[rethink, 888], "owner")?;
    assert!(s.queue_set_parked("demo", c_unblock_edit, true, "owner")?);
    for n in [c_close_edit, c_unblock_edit] {
        s.queue_update_workflow("demo", n, |_, wf| {
            wf.notes.insert(OWNER_NOTES_KEY.into(), "keep me".into());
            Ok(())
        })?;
    }
    Ok(())
}

fn assert_rethink_children_preserved(store: &Mutex<Store>, children: [u64; 4]) -> Result<()> {
    let [c_close_rm, c_close_edit, c_unblock_edit, c_unblock_rm] = children;
    let s = store.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
    assert!(
        s.queue_get("demo", c_close_rm)?.is_none(),
        "removed child must not be resurrected"
    );
    assert!(
        s.queue_get("demo", c_unblock_rm)?.is_none(),
        "removed child must not be resurrected"
    );
    let closed = s
        .queue_get("demo", c_close_edit)?
        .ok_or_else(|| anyhow::anyhow!("missing closed child"))?;
    assert_eq!(closed.stage, IssueStage::Closed);
    assert_eq!(closed.position, 20);
    assert_eq!(closed.blocked_by, vec![999]);
    assert_eq!(
        closed.workflow.notes.get(OWNER_NOTES_KEY).map(String::as_str),
        Some("keep me")
    );
    let unblocked = s
        .queue_get("demo", c_unblock_edit)?
        .ok_or_else(|| anyhow::anyhow!("missing unblocked child"))?;
    assert_eq!(unblocked.stage, IssueStage::Parked);
    assert_eq!(unblocked.position, 10);
    assert_eq!(unblocked.blocked_by, vec![888]);
    assert_eq!(
        unblocked.workflow.notes.get(OWNER_NOTES_KEY).map(String::as_str),
        Some("keep me")
    );
    Ok(())
}

/// While `rethink::on_merged_with_access` is mid-flight closing one child on the host, concurrent edits
/// (`reorder`, `amend`, `set_blockers`, `park`) and `queue_remove` on both closed and unblocked children are
/// preserved, and removed children are never resurrected.
#[test]
fn rethink_on_merged_preserves_concurrent_child_edits_and_removals() -> Result<()> {
    let dir = temp_dir("rethink-race")?;
    let store = Arc::new(Mutex::new(Store::open(&dir.join("state.db"))?));
    let host = FakeHost::new();

    let rethink = host.create_issue("rethink: demo api", "Clean up api", &["architect".into()])?;
    let children = [
        host.create_issue("Child removed mid-close", "b", &["bug".into()])?
            .number,
        host.create_issue("Child edited before close", "b", &["bug".into()])?
            .number,
        host.create_issue("Child edited before unblock", "b", &["bug".into()])?
            .number,
        host.create_issue("Child removed before unblock", "b", &["bug".into()])?
            .number,
    ];
    let pr = host.create_pr(
        "Rethink api",
        &format!(
            "Fixes #{}\n\n## Not fixed\n- #{}\n- #{}",
            rethink.number, children[2], children[3]
        ),
        "drover/issue-1",
        "staging",
    )?;
    {
        let s = store.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
        for n in children {
            s.queue_add("demo", n, None, None, "test")?;
            s.queue_set_blockers("demo", n, &[rethink.number], "test")?;
        }
    }

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let gated_host = Arc::new(GatedCloseHost {
        inner: host,
        gate_issue: children[0],
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(release_rx),
    });
    let (store_bg, host_bg, rethink_n, pr_n) = (Arc::clone(&store), Arc::clone(&gated_host), rethink.number, pr.number);
    let handle = std::thread::spawn(move || {
        crate::rethink::on_merged_with_access(
            "demo",
            crate::db::StoreAccess::Locked(&store_bg),
            host_bg.as_ref(),
            rethink_n,
            pr_n,
            &[],
            "test",
        )
    });

    entered_rx.recv_timeout(Duration::from_secs(10))?;
    mutate_rethink_children_concurrently(&store, rethink.number, children)?;
    release_tx.send(())?;
    let outcome = handle.join().map_err(|_| anyhow::anyhow!("rethink panicked"))??;
    assert!(outcome.failures.is_empty(), "{outcome:?}");

    assert_rethink_children_preserved(&store, children)?;
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

/// Parks `prepare` for a single issue number on a `Gate` so tests can park/mutate mid-prepare.
struct GatedPrepare {
    gate_issue: u64,
    gate: Gate,
}

impl WorktreeManager for GatedPrepare {
    fn prepare(&self, _: &str, _: &RepoConfig, issue: u64, _: &str) -> Result<PathBuf> {
        if issue == self.gate_issue {
            self.gate.hit()?;
        }
        Ok(PathBuf::from("/tmp/noop"))
    }

    fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }

    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        Ok(PathBuf::from("/tmp/noop"))
    }
}

#[derive(Clone, Copy)]
enum SpawnGate {
    PrepareFirst,
    SpawnFirst,
    FailSpawn,
}

struct SpawnParts {
    lanes: Arc<dyn crate::shed::LaneRunner>,
    worktrees: Arc<dyn WorktreeManager>,
    entered_rx: Option<mpsc::Receiver<()>>,
    release_tx: Option<mpsc::Sender<()>>,
}

impl SpawnGate {
    fn build_parts(self, first: u64) -> SpawnParts {
        let inner = Arc::new(FakeLaneRunner::new());
        match self {
            Self::PrepareFirst => {
                let (gate, rx, tx) = Gate::armed();
                SpawnParts {
                    lanes: inner,
                    worktrees: Arc::new(GatedPrepare {
                        gate_issue: first,
                        gate,
                    }),
                    entered_rx: Some(rx),
                    release_tx: Some(tx),
                }
            }
            Self::SpawnFirst => {
                let (gate, rx, tx) = Gate::armed();
                SpawnParts {
                    lanes: Arc::new(GatedLanes {
                        inner,
                        spawn_gate: Some((first, gate)),
                        close_gate: None,
                        fail_spawn: false,
                    }),
                    worktrees: GatedChecks::inert(),
                    entered_rx: Some(rx),
                    release_tx: Some(tx),
                }
            }
            Self::FailSpawn => SpawnParts {
                lanes: Arc::new(GatedLanes {
                    inner,
                    spawn_gate: None,
                    close_gate: None,
                    fail_spawn: true,
                }),
                worktrees: GatedChecks::inert(),
                entered_rx: None,
                release_tx: None,
            },
        }
    }
}

struct SpawnRaceHarness {
    dir: PathBuf,
    svc: Arc<DroverService>,
    issues: Vec<u64>,
    entered_rx: Option<mpsc::Receiver<()>>,
    release_tx: Option<mpsc::Sender<()>>,
}

impl SpawnRaceHarness {
    fn new(name: &str, count: usize, mode: SpawnGate) -> Result<Self> {
        let dir = temp_dir(name)?;
        let host = FakeHost::new();
        let mut issues = Vec::with_capacity(count);
        for idx in 1..=count {
            issues.push(
                host.create_issue(&format!("Issue {idx}"), &format!("Body {idx}"), &[])?
                    .number,
            );
        }
        let parts = mode.build_parts(issues.first().copied().unwrap_or(0));
        let mut cfg = Config::default();
        cfg.repo.insert(
            "demo".into(),
            RepoConfig {
                max_in_flight: 1,
                ..test_repo_cfg()
            },
        );
        let host_for_svc = host.clone();
        let svc = Arc::new(DroverService::with_components(
            cfg,
            Store::open(&dir.join("state.db"))?,
            parts.lanes,
            parts.worktrees,
            Arc::new(move |_| Ok(Box::new(host_for_svc.clone()))),
        ));
        for &num in &issues {
            svc.queue_add("demo", num, "test")?;
        }
        Ok(Self {
            dir,
            svc,
            issues,
            entered_rx: parts.entered_rx,
            release_tx: parts.release_tx,
        })
    }

    fn drive_with_mid_hook(&self, hook: impl FnOnce(&DroverService) -> Result<()>) -> Result<()> {
        let driver = Arc::clone(&self.svc);
        let handle = std::thread::spawn(move || driver.drive_now(Some("demo"), "test"));
        if let Some(rx) = &self.entered_rx {
            rx.recv_timeout(Duration::from_secs(10))?;
        }
        hook(&self.svc)?;
        if let Some(tx) = &self.release_tx {
            tx.send(())?;
        }
        handle.join().map_err(|_| anyhow::anyhow!("drive panicked"))??;
        Ok(())
    }

    fn entry(&self, issue: u64) -> Result<crate::model::QueueEntry> {
        self.svc
            .with_store_ro(|s| s.queue_get("demo", issue))??
            .ok_or_else(|| anyhow::anyhow!("missing #{issue}"))
    }

    fn live_lanes(&self) -> Result<Vec<String>> {
        Ok(self
            .svc
            .list_lanes(Some("demo"))?
            .into_iter()
            .filter(crate::model::LaneInfo::is_live)
            .map(|l| l.name)
            .collect())
    }
}

/// Parking an issue while drive is in `worktrees.prepare` aborts before Shed is called: no lane runs on the parked
/// issue, and the next queued issue respects `max_in_flight = 1`.
#[test]
fn park_during_worktree_prepare_aborts_spawn_and_respects_max_in_flight() -> Result<()> {
    let h = SpawnRaceHarness::new("park-prepare", 2, SpawnGate::PrepareFirst)?;
    let (i1, i2) = (h.issues[0], h.issues[1]);
    h.drive_with_mid_hook(|svc| {
        assert!(svc.queue_set_parked("demo", i1, true, "owner")?);
        Ok(())
    })?;

    let e1 = h.entry(i1)?;
    assert_eq!(e1.stage, IssueStage::Parked);
    assert_eq!(e1.lane, None);
    assert_eq!(h.entry(i2)?.stage, IssueStage::Impl);
    assert_eq!(h.live_lanes()?, vec!["drv-demo-2-impl"]);
    drop(std::fs::remove_dir_all(&h.dir));
    Ok(())
}

/// Because drive claims `Queued -> Impl` before calling Shed, parking an issue while `spawn_lane` is running is
/// rejected (`not queued`), no lane ever runs on a parked issue, and `max_in_flight = 1` holds across ticks.
#[test]
fn park_during_spawn_lane_is_rejected_and_max_in_flight_holds() -> Result<()> {
    let h = SpawnRaceHarness::new("park-spawn", 2, SpawnGate::SpawnFirst)?;
    let (i1, i2) = (h.issues[0], h.issues[1]);
    h.drive_with_mid_hook(|svc| {
        let park_err = svc
            .queue_set_parked("demo", i1, true, "owner")
            .err()
            .ok_or_else(|| anyhow::anyhow!("park must be refused once drive claimed impl"))?;
        assert!(park_err.to_string().contains("not queued"), "{park_err}");
        Ok(())
    })?;

    // A second tick must still see #1 in flight and hold #2 at `max_in_flight = 1`.
    h.svc.drive_now(Some("demo"), "test")?;
    let e1 = h.entry(i1)?;
    assert_eq!(e1.stage, IssueStage::Impl);
    assert_eq!(e1.lane.as_deref(), Some("drv-demo-1-impl"));
    assert_eq!(h.entry(i2)?.stage, IssueStage::Queued);
    assert_eq!(h.live_lanes()?, vec!["drv-demo-1-impl"]);
    drop(std::fs::remove_dir_all(&h.dir));
    Ok(())
}

/// Dequeuing an issue while `spawn_lane` is running never resurrects the row and immediately closes the orphaned lane.
#[test]
fn dequeue_during_spawn_lane_closes_orphan_lane_and_does_not_resurrect() -> Result<()> {
    let h = SpawnRaceHarness::new("dequeue-spawn", 1, SpawnGate::SpawnFirst)?;
    let i1 = h.issues[0];
    h.drive_with_mid_hook(|svc| {
        assert!(svc.queue_remove("demo", i1, "owner")?);
        Ok(())
    })?;

    assert!(h.svc.with_store_ro(|s| s.queue_get("demo", i1))??.is_none());
    assert_eq!(h.live_lanes()?, Vec::<String>::new());
    assert!(!h
        .svc
        .recent_events(Some("demo"), 50)?
        .iter()
        .any(|e| e.kind == "spawn-impl" && e.issue == Some(i1)));
    drop(std::fs::remove_dir_all(&h.dir));
    Ok(())
}

/// If Shed fails to spawn a claimed lane, the claim rolls back to `Queued` so the issue can still be parked or retried.
#[test]
fn spawn_failure_releases_claim_back_to_queued() -> Result<()> {
    let h = SpawnRaceHarness::new("spawn-fail-rollback", 1, SpawnGate::FailSpawn)?;
    let i1 = h.issues[0];
    h.svc.drive_now(Some("demo"), "test")?;

    let after = h.entry(i1)?;
    assert_eq!(after.stage, IssueStage::Queued);
    assert_eq!(after.lane, None);
    assert!(h.svc.queue_set_parked("demo", i1, true, "owner")?);
    drop(std::fs::remove_dir_all(&h.dir));
    Ok(())
}
