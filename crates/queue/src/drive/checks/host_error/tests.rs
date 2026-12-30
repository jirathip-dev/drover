use super::*;
use crate::drive::checks::is_errored;
use crate::drive::DriveReport;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{IssueStage, QueueEntry};
use crate::ratchet::check::Lab;
use crate::scratch::ScratchDir;
use crate::shed::FakeLaneRunner;
use crate::test_support::{drive_demo, sample_entry};
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use crate::worktree::Bounds;
use anyhow::{anyhow, Context, Result};
use drover_ratchet::test_support::FakeLab;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;

const FULL: &str = "gatekeeper: target/core-surface.log: No space left on device (os error 28)";
const GREEN: &str = "echo 'ok    core/fmt   1s /   10s'";

struct Tree {
    dir: ScratchDir,
    measured: Mutex<(f64, &'static [&'static str])>,
}

impl WorktreeManager for Tree {
    drover_checks::folders!(self, _ => self.dir.to_path_buf());
    fn run_checks(&self, cwd: &Path, command: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        let work_dir = self.dir.to_path_buf();
        GitWorktreeManager { work_dir }.run_checks_limited(cwd, command, env, None, &Bounds::default())
    }
    fn ratchet_lab(&self, _: &RepoConfig, _: &Path, _: BTreeSet<u64>) -> Option<Box<dyn Lab>> {
        let (head, broken) = *self.measured.lock().ok()?;
        let guards = [("bugs-covered", 10.0, head), ("bugs-covered-ts", 1.0, 1.0)];
        Some(Box::new(FakeLab::guards(&guards, broken)))
    }
}

struct Rig {
    tree: Tree,
    cfg: RepoConfig,
    host: FakeHost,
    store: Store,
}

impl Rig {
    fn new() -> Result<Self> {
        let dir = ScratchDir::new("host-error")?;
        std::fs::create_dir(dir.join(".git"))?;
        let host = FakeHost::new();
        let pr = host.create_pr("Widget", "Fixes #1", "drover/issue-1", "staging")?;
        let store = Store::open_memory()?;
        let mut entry = sample_entry(1, IssueStage::Checking);
        entry.pr_number = Some(pr.number);
        store.queue_upsert(&entry)?;
        let rig = Self {
            tree: Tree {
                dir,
                measured: Mutex::default(),
            },
            cfg: RepoConfig {
                check_cmd: Some(". ./gate.sh".into()),
                ..RepoConfig::default()
            },
            host,
            store,
        };
        rig.gate(GREEN, 10.0, &[])?;
        Ok(rig)
    }

    fn gate(&self, script: &str, head: f64, broken: &'static [&'static str]) -> Result<()> {
        *self.tree.measured.lock().map_err(|_| anyhow!("poisoned"))? = (head, broken);
        Ok(std::fs::write(self.tree.dir.join("gate.sh"), script)?)
    }

    fn drive(&self) -> Result<DriveReport> {
        drive_demo(&self.cfg, &self.store, &self.host, &FakeLaneRunner::new(), &self.tree)
    }

    fn drive_into_error(&self) -> Result<()> {
        let err = self.drive().err().context("the check had a result")?;
        assert!(is_host_fault(&err), "{err:#}");
        Ok(())
    }

    fn entry(&self) -> Result<QueueEntry> {
        self.store.queue_get("demo", 1)?.context("no entry")
    }

    fn pause_is_over(&self) -> Result<()> {
        let mut entry = self.entry()?;
        entry.workflow.host_errors.as_mut().context("no host error")?.retry_at = 0;
        self.store.queue_upsert(&entry)
    }

    fn count(&self) -> Result<[usize; 4]> {
        let kinds = ["checks-error", "checks-fail", "spawn-fix", "checks-pass"];
        let events = self.store.recent_events(Some("demo"), 100)?;
        Ok(kinds.map(|kind| events.iter().filter(|e| e.kind == kind).count()))
    }
}

#[test]
fn issue_288_a_host_error_in_a_check_fails_no_head_starts_no_fix_and_passes_on_retry() -> Result<()> {
    let abort = format!("{GREEN}\necho '{FULL}' >&2\nexit 2");
    for (gate, broken, head, named) in [
        (GREEN, &["files:bugs-covered-ts"][..], 10.0, "Too many open files"),
        (GREEN, &["files:bugs-covered-ts"], 9.0, "Too many open files"),
        (&abort, &[], 10.0, "No space left on device"),
    ] {
        let rig = Rig::new()?;
        rig.gate(gate, head, broken)?;
        rig.drive_into_error()?;
        assert_eq!(rig.count()?, [1, 0, 0, 0], "{named}");
        let entry = rig.entry()?;
        assert!(is_errored(&entry) && entry.failed_heads.is_empty(), "{entry:?}");
        assert_eq!((entry.stage, entry.round), (IssueStage::Checking, 0));
        let waiting = entry.waiting.unwrap_or_default();
        assert!(waiting.contains(named) && waiting.contains("try 1 of 5"), "{waiting}");
        assert!(rig.host.with_state(|s| s.checks.is_empty())?, "a status was posted");

        rig.gate(GREEN, 10.0, &[])?;
        rig.drive()?;
        assert_eq!(rig.count()?, [1, 0, 0, 0], "{named}: it retried without a pause");
        rig.pause_is_over()?;
        rig.drive()?;
        assert_eq!(rig.count()?, [1, 0, 0, 1], "{named}");
        assert_eq!(rig.entry()?.workflow.host_errors, None);
    }
    Ok(())
}

#[test]
fn issue_288_a_real_failure_fails_the_check_also_next_to_a_host_error() -> Result<()> {
    let failed_first = format!("echo 'FAIL  rust/test   9s /   10s'\necho '{FULL}' >&2\nexit 2");
    let words_of_a_test = format!("echo 'FAIL  rust/test   9s /   10s'\necho '      {FULL}'\nexit 1");
    for (gate, broken) in [
        (failed_first.as_str(), &[][..]),
        (&words_of_a_test, &[]),
        (GREEN, &["files:bugs-covered-ts", "both"]),
    ] {
        let rig = Rig::new()?;
        rig.gate(gate, 10.0, broken)?;
        rig.drive()?;
        assert_eq!(rig.count()?, [0, 1, 0, 0], "{gate}");
        let entry = rig.entry()?;
        assert_eq!((entry.failed_heads.len(), entry.workflow.host_errors), (1, None));
    }
    Ok(())
}

#[test]
fn issue_288_a_host_that_stays_broken_asks_the_owner_and_an_answer_checks_again() -> Result<()> {
    let rig = Rig::new()?;
    rig.gate(&format!("echo '{FULL}' >&2\nexit 2"), 10.0, &[])?;
    for _ in 0..MAX_ERRORS {
        rig.drive_into_error()?;
        rig.pause_is_over()?;
    }
    rig.drive()?;
    rig.drive()?;
    let asks = rig.store.list_asks(Some("demo"), true)?;
    let (ask, said) = (&asks[0], format!("{asks:?}"));
    for words in ["No space left on device", "broke 5 times in a row"] {
        assert_eq!(said.matches(words).count(), 1, "{said}");
    }
    assert_eq!(rig.entry()?.stage, IssueStage::WaitingAsk);
    assert_eq!(rig.count()?, [5, 0, 0, 0], "it ran again without an answer");

    rig.gate(GREEN, 10.0, &[])?;
    rig.store.answer_ask(&ask.id, RETRY_CHECK_OPTION, "owner")?;
    rig.drive()?;
    assert_eq!(rig.count()?, [5, 0, 0, 1]);
    Ok(())
}

#[test]
fn issue_288_a_new_head_starts_the_count_over() {
    let first = count(None, "aaa", "full");
    let second = count(Some(first.clone()), "aaa", "full");
    assert_eq!((first.tries, second.tries), (1, 2));
    assert!(second.retry_at > first.retry_at, "the pause grows");
    assert_eq!(count(Some(second), "bbb", "full").tries, 1);
}
