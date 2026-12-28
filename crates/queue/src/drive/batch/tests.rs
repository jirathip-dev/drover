mod waits;
use super::merging::{overdue, MERGE_LIMIT_SECS};
use super::MAX_ERRORS;
use crate::config::RepoConfig;
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{HostPr, IssueStage};
use crate::records::batch::{Batch, Phase};
use crate::scratch::ScratchDir;
use crate::shed::FakeLaneRunner;
use crate::test_support::{drive_demo, sample_entry};
use crate::worktree::batch_tree::{BatchTree, CheckRun};
use crate::worktree::manager::WorktreeManager;
use anyhow::{anyhow, Result};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

const BUSY: &str =
    "Anvil is still working on PR #9 (HTTP 409): PR demo #9 is busy: timed out after 5000ms waiting for PR lock";

thread_local! {
    static LATER: Cell<i64> = const { Cell::new(0) };
}

pub(super) fn clock() -> i64 {
    Store::now_ts() + LATER.get()
}

struct Tree {
    host: FakeHost,
    moved: AtomicBool,
    checks: AtomicUsize,
    base_takes_secs: AtomicI64,
    compared_with: Mutex<Vec<String>>,
}

impl WorktreeManager for Tree {
    fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<PathBuf> {
        Ok(std::env::temp_dir())
    }
    fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        self.checks.fetch_add(1, SeqCst);
        Ok((true, String::new()))
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        Ok(std::env::temp_dir())
    }
    fn batch_tree(&self) -> Option<&dyn BatchTree> {
        Some(self)
    }
}

impl BatchTree for Tree {
    fn base(&self, _: &str, _: &RepoConfig) -> Result<String> {
        LATER.set(LATER.get() + self.base_takes_secs.load(SeqCst));
        Ok(if self.moved.load(SeqCst) { "b" } else { "a" }.repeat(40))
    }
    fn checkout(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        Ok(std::env::temp_dir())
    }
    fn switch(&self, _: &RepoConfig, _: &Path, _: &str) -> Result<()> {
        Ok(())
    }
    fn merge(&self, _: &RepoConfig, _: &Path, head: &str, _: &str) -> Result<Option<String>> {
        Ok(Some(head.replacen('0', "c", 1)))
    }
    fn check(
        &self,
        _: &Path,
        _: &str,
        _: &BTreeMap<String, String>,
        _: Option<&File>,
        _: Option<Duration>,
    ) -> Result<CheckRun> {
        self.checks.fetch_add(1, SeqCst);
        Ok(CheckRun {
            code: Some(0),
            tail: String::new(),
        })
    }
    fn push(&self, _: &str, _: &RepoConfig, commit: &str, branch: &str) -> Result<()> {
        let (commit, branch) = (commit.to_string(), branch.to_string());
        let pr = self
            .host
            .create_pr("batch: test", "Closes the members", &branch, "staging")?;
        self.host.with_state(|s| {
            if let Some(p) = s.prs.get_mut(&pr.number) {
                p.head_sha = commit;
            }
        })
    }
    fn landed(&self, _: &str, cfg: &RepoConfig, _: &str, _: &str) -> Result<bool> {
        let mut seen = self.compared_with.lock().unwrap_or_else(PoisonError::into_inner);
        seen.push(cfg.integration.clone());
        Ok(true)
    }
}

struct Rig {
    dir: ScratchDir,
    store: Store,
    host: FakeHost,
    tree: Tree,
    cfg: RepoConfig,
    batch_pr: u64,
}

impl Rig {
    fn asked(answer: impl FnOnce(&FakeHost) -> Result<()>) -> Result<Self> {
        let dir = ScratchDir::new("batch-merge")?;
        let host = FakeHost::new();
        let mut rig = Self {
            store: Store::open(&dir.join("state.db"))?,
            tree: Tree {
                host: host.clone(),
                moved: AtomicBool::new(false),
                checks: AtomicUsize::new(0),
                base_takes_secs: AtomicI64::new(0),
                compared_with: Mutex::default(),
            },
            cfg: RepoConfig {
                check_cmd: Some("gate".into()),
                batch_max: Some(2),
                max_in_flight: 9,
                ..RepoConfig::default()
            },
            batch_pr: 0,
            dir,
            host,
        };
        for issue in [1, 2] {
            rig.reviewed(issue)?;
        }
        rig.drive()?;
        assert_eq!(rig.members()?, [1, 2]);
        assert_eq!(rig.tree.checks.load(SeqCst), 1);
        for issue in [3, 4] {
            rig.reviewed(issue)?;
        }
        answer(&rig.host)?;
        rig.drive()?;
        let found = rig.host.with_state(|s| {
            let mut prs = s.prs.values();
            prs.find(|p| p.head_branch.starts_with("drover/batch-"))
                .map(|p| p.number)
        })?;
        rig.batch_pr = found.ok_or_else(|| anyhow!("no batch PR"))?;
        Ok(rig)
    }

    fn busy() -> Result<Self> {
        Self::asked(|host| host.with_state(|s| s.defer_merge = Some(BUSY.into())))
    }

    fn reviewed(&self, issue: u64) -> Result<()> {
        self.host.create_issue(&format!("Change {issue}"), "", &[])?;
        let mut entry = sample_entry(issue, IssueStage::Review);
        let branch = format!("drover/issue-{issue}");
        let head = format!("{issue:040x}");
        let number = issue * 10;
        let mut pr = crate::test_support::green_pr(&head);
        pr.number = number;
        pr.issue = Some(issue);
        pr.body = format!("Fixes #{issue}");
        pr.head_branch.clone_from(&branch);
        self.host.with_state(|s| s.prs.insert(number, pr))?;
        entry.pr_number = Some(number);
        entry.head_sha = Some(head.clone());
        entry.last_verdict = Some("PASS".into());
        entry.workflow.pr_head_branch = Some(branch);
        self.store.queue_upsert(&entry)?;
        let data = serde_json::json!({"verdict": "PASS", "head_sha": head});
        self.store
            .append_event("demo", Some(issue), "review-verdict", "test", &data)?;
        Ok(())
    }

    fn drive(&self) -> Result<Vec<String>> {
        let lanes = FakeLaneRunner::new();
        Ok(drive_demo(&self.cfg, &self.store, &self.host, &lanes, &self.tree)?.actions)
    }

    fn restart(&mut self) -> Result<()> {
        self.store = Store::open(&self.dir.join("state.db"))?;
        Ok(())
    }

    fn edit(&self, edit: impl Fn(&mut Batch)) -> Result<()> {
        for mut b in self.store.batches("demo")? {
            edit(&mut b);
            self.store.batch_put(&b)?;
        }
        Ok(())
    }

    fn members(&self) -> Result<Vec<u64>> {
        let batches = self.store.batches("demo")?;
        let active = batches.iter().filter(|b| b.active());
        Ok(active.flat_map(|b| b.members.iter().map(|m| m.issue)).collect())
    }

    fn change_batch_pr(&self, change: Change) -> Result<()> {
        self.host.with_state(|s| s.prs.get_mut(&self.batch_pr).map(change))?;
        Ok(())
    }

    fn host_merges(&self) -> Result<()> {
        self.host.with_state(|s| {
            if let Some(pr) = s.prs.get_mut(&self.batch_pr) {
                pr.state = "merged".into();
            }
        })?;
        self.tree.moved.store(true, SeqCst);
        Ok(())
    }

    fn events(&self, kind: &str) -> Result<Vec<serde_json::Value>> {
        let mut found = self.store.recent_events(Some("demo"), 500)?;
        found.retain(|e| e.kind == kind);
        Ok(found.into_iter().map(|e| e.data).collect())
    }

    fn waiting(&self, issue: u64) -> Result<String> {
        let entry = self.store.queue_get("demo", issue)?;
        Ok(entry.and_then(|e| e.waiting).unwrap_or_default())
    }

    fn merges_sent(&self) -> Result<usize> {
        self.host.with_state(|s| s.merge_calls)
    }

    fn assert_held(&self) -> Result<()> {
        assert_eq!(self.members()?, [1, 2]);
        assert_eq!(
            self.tree.checks.load(SeqCst),
            1,
            "a check ran while the merge may be running"
        );
        assert_eq!(self.events("batch-planned")?.len(), 1);
        assert_eq!(self.events("batch-dissolved")?.len(), 0);
        Ok(())
    }

    fn assert_landed_once(&self) -> Result<()> {
        assert_eq!(self.events("batch-landed")?.len(), 1);
        assert_eq!(self.events("batch-dissolved")?.len(), 0);
        assert_eq!(self.events("merged")?.len(), 2);
        for issue in [1, 2] {
            let entry = self.store.queue_get("demo", issue)?;
            assert_eq!(entry.map(|e| e.stage), Some(IssueStage::Merged));
        }
        let own: Vec<_> = self.events("checks-pass")?.into_iter().collect();
        assert!(own.iter().all(|e| e["pr"] != 10 && e["pr"] != 20), "{own:?}");
        Ok(())
    }

    fn dissolved_because(&self) -> Result<String> {
        let events = self.events("batch-dissolved")?;
        let reason = events.first().and_then(|e| e["reason"].as_str());
        Ok(reason.unwrap_or_default().to_string())
    }
}

#[test]
fn bug_354_a_busy_merge_keeps_the_batch_until_it_lands() -> Result<()> {
    let rig = Rig::busy()?;
    rig.assert_held()?;
    let shown = rig.waiting(1)?;
    assert!(
        shown.starts_with(&format!("waiting for the merge of batch PR #{}", rig.batch_pr)) && shown.contains("is busy"),
        "{shown}"
    );
    rig.drive()?;
    assert_eq!(rig.merges_sent()?, 1, "it asked again without a pause");
    for asked in 2..=MAX_ERRORS + 2 {
        rig.edit(|b| b.retry_at = 0)?;
        rig.drive()?;
        assert_eq!(rig.merges_sent()?, usize::try_from(asked)?);
        rig.assert_held()?;
    }
    rig.host_merges()?;
    rig.drive()?;
    rig.assert_landed_once()?;
    assert_eq!(rig.merges_sent()?, usize::try_from(MAX_ERRORS + 2)?);
    Ok(())
}

#[test]
fn bug_354_a_restart_before_the_answer_looks_first_and_waits_for_the_merge() -> Result<()> {
    for landed_while_down in [true, false] {
        let mut rig = Rig::busy()?;
        rig.edit(|b| b.retry_at = 0)?;
        rig.restart()?;
        if landed_while_down {
            rig.host_merges()?;
            rig.drive()?;
            assert_eq!(rig.merges_sent()?, 1, "it sent the merge again before it looked");
        } else {
            rig.drive()?;
            rig.assert_held()?;
            assert_eq!(rig.merges_sent()?, 2);
            rig.host_merges()?;
            rig.drive()?;
        }
        rig.assert_landed_once()?;
    }
    Ok(())
}

#[test]
fn bug_354_a_moved_base_does_not_split_a_batch_that_may_be_merging() -> Result<()> {
    let rig = Rig::busy()?;
    rig.tree.moved.store(true, SeqCst);
    rig.edit(|b| b.retry_at = 0)?;
    rig.drive()?;
    rig.assert_held()?;
    assert_eq!(rig.merges_sent()?, 1, "a stale batch was sent again");
    let shown = rig.waiting(2)?;
    assert!(
        shown.contains("not asked again") && shown.contains("`staging` moved"),
        "{shown}"
    );
    rig.host_merges()?;
    rig.drive()?;
    rig.assert_landed_once()
}

#[test]
fn bug_354_a_refused_merge_dissolves_the_batch_at_once_or_after_a_busy_answer() -> Result<()> {
    let moved = "Anvil merge refused (HTTP 409), refresh the PR head and review: PR head changed";
    let refuse = |host: &FakeHost| {
        host.with_state(|s| {
            s.defer_merge = None;
            s.stale_merge = Some(moved.into());
        })
    };
    let first = Rig::asked(refuse)?;
    let later = Rig::busy()?;
    refuse(&later.host)?;
    later.edit(|b| b.retry_at = 0)?;
    later.drive()?;
    for rig in [first, later] {
        let why = rig.dissolved_because()?;
        assert!(why.contains("the host refused PR") && why.contains(moved), "{why}");
        assert!(!rig.members()?.contains(&1), "{:?}", rig.members()?);
    }
    Ok(())
}

#[test]
fn bug_354_a_merge_that_landed_before_the_second_request_is_not_a_refusal() -> Result<()> {
    let rig = Rig::busy()?;
    rig.edit(|b| b.retry_at = 0)?;
    rig.host.with_state(|s| {
        s.defer_merge = None;
        s.merged_meanwhile = true;
    })?;
    rig.drive()?;
    rig.assert_landed_once()
}

#[test]
fn bug_354_a_merge_without_an_answer_is_given_up_after_the_limit() -> Result<()> {
    let rig = Rig::busy()?;
    let sent = Store::now_ts();
    rig.edit(|b| b.merge_sent = Some(sent - MERGE_LIMIT_SECS + 60))?;
    rig.drive()?;
    rig.assert_held()?;
    rig.edit(|b| b.merge_sent = Some(sent - MERGE_LIMIT_SECS))?;
    rig.drive()?;
    let why = rig.dissolved_because()?;
    assert_eq!(
        why,
        format!(
            "batch PR #{} was not confirmed as merged within 30 minutes",
            rig.batch_pr
        )
    );
    assert_eq!(rig.merges_sent()?, 1);
    let left = rig.store.batches("demo")?;
    assert!(left
        .iter()
        .all(|b| b.members.iter().all(|m| m.issue > 2) || b.phase == Phase::Dropped));
    Ok(())
}

type Change = fn(&mut HostPr);

const OTHER_TARGETS: [Change; 4] = [
    |pr| pr.head_sha = "d".repeat(40),
    |pr| pr.head_branch = "drover/batch-other".into(),
    |pr| pr.base_branch = "release".into(),
    |pr| pr.same_repo = false,
];

#[test]
fn bug_354_a_merge_of_anything_but_the_checked_target_lands_no_member() -> Result<()> {
    for sent in [true, false] {
        for change in OTHER_TARGETS {
            let rig = Rig::busy()?;
            if !sent {
                rig.edit(|b| b.merge_sent = None)?;
            }
            rig.change_batch_pr(change)?;
            rig.host_merges()?;
            rig.drive()?;
            let why = rig.dissolved_because()?;
            assert!(why.contains("not the checked"), "{why}");
            rig.drive()?;
            assert_eq!(rig.events("batch-landed")?.len(), 0);
            assert_eq!(
                rig.events("merged")?.iter().filter(|e| e["batch"].is_string()).count(),
                0
            );
            let left = rig.store.batches("demo")?;
            assert!(
                left.iter().all(|b| b.pr != Some(rig.batch_pr)),
                "the batch was not retired"
            );
        }
    }
    Ok(())
}

#[test]
fn bug_354_an_open_pr_other_than_the_stored_target_is_not_merged() -> Result<()> {
    let other_number: Change = |pr| pr.number = 77;
    for change in OTHER_TARGETS.into_iter().chain([other_number]) {
        let rig = Rig::busy()?;
        rig.change_batch_pr(change)?;
        rig.edit(|b| b.retry_at = 0)?;
        rig.drive()?;
        assert_eq!(rig.merges_sent()?, 1, "it asked to merge another target");
        rig.assert_held()?;
    }
    Ok(())
}

#[test]
fn bug_354_a_refusal_outlives_a_failed_lookup_and_a_restart() -> Result<()> {
    for landed in [false, true] {
        let mut rig = Rig::asked(|host| {
            host.with_state(|s| {
                s.stale_merge = Some("PR head changed".into());
                s.on_get_pr = Some(waits::no_lookup_after_a_merge);
            })
        })?;
        rig.assert_held()?;
        let shown = rig.waiting(1)?;
        assert!(
            shown.contains("looking again") && shown.contains("PR head changed"),
            "{shown}"
        );
        rig.restart()?;
        rig.edit(|b| b.retry_at = 0)?;
        rig.drive()?;
        rig.assert_held()?;
        rig.host.with_state(|s| {
            s.on_get_pr = None;
            s.stale_merge = None;
        })?;
        if landed {
            rig.host_merges()?;
        }
        rig.edit(|b| b.retry_at = 0)?;
        rig.drive()?;
        assert_eq!(rig.merges_sent()?, 1, "a refused merge was sent again");
        if landed {
            rig.assert_landed_once()?;
        } else {
            let why = rig.dissolved_because()?;
            assert!(
                why.contains("the host refused PR") && why.contains("PR head changed"),
                "{why}"
            );
        }
    }
    Ok(())
}

#[test]
fn bug_354_an_accepted_merge_into_another_branch_lands_no_member() -> Result<()> {
    let rig = Rig::asked(|host| host.with_state(|s| s.merge_lands_on = Some("release".into())))?;
    let why = rig.dissolved_because()?;
    assert!(
        why.contains("into `release`") && why.contains("not the checked") && why.contains("into `staging`"),
        "{why}"
    );
    assert_eq!(rig.events("batch-landed")?.len(), 0);
    let merged = rig.events("merged")?;
    assert!(merged.iter().all(|e| !e["batch"].is_string()), "{merged:?}");
    Ok(())
}

#[test]
fn bug_354_an_accepted_merge_waits_until_the_host_shows_it() -> Result<()> {
    for lookup_fails in [true, false] {
        let rig = Rig::asked(|host| {
            host.with_state(|s| {
                s.merge_shows_late = !lookup_fails;
                if lookup_fails {
                    s.on_get_pr = Some(waits::no_lookup_after_a_merge);
                }
            })
        })?;
        rig.assert_held()?;
        let shown = rig.waiting(1)?;
        assert!(shown.contains("the host accepted the merge"), "{shown}");
        rig.host.with_state(|s| s.on_get_pr = None)?;
        rig.host_merges()?;
        rig.drive()?;
        rig.assert_landed_once()?;
        assert_eq!(rig.merges_sent()?, 1);
    }
    Ok(())
}

#[test]
fn bug_354_a_new_integration_branch_does_not_change_the_target_of_a_sent_merge() -> Result<()> {
    for retargeted in [false, true] {
        let mut rig = Rig::busy()?;
        rig.cfg.integration = "release".into();
        rig.edit(|b| b.retry_at = 0)?;
        rig.restart()?;
        rig.drive()?;
        rig.assert_held()?;
        assert_eq!(rig.merges_sent()?, 1, "it asked again for another integration branch");
        let shown = rig.waiting(1)?;
        assert!(shown.contains("is now `release`, not `staging`"), "{shown}");
        if retargeted {
            rig.change_batch_pr(|pr| pr.base_branch = "release".into())?;
        }
        rig.host_merges()?;
        rig.restart()?;
        rig.drive()?;
        if retargeted {
            let why = rig.dissolved_because()?;
            assert!(
                why.contains("not the checked") && why.contains("into `staging`"),
                "{why}"
            );
            assert_eq!(rig.events("batch-landed")?.len(), 0);
            continue;
        }
        rig.assert_landed_once()?;
        let merged = rig.events("merged")?;
        assert!(merged.iter().all(|e| e["integration"] == "staging"), "{merged:?}");
        let compared = rig.tree.compared_with.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(*compared, ["staging"]);
    }
    Ok(())
}

#[test]
fn bug_354_a_batch_stored_without_its_integration_branch_takes_the_configured_one() -> Result<()> {
    let mut rig = Rig::busy()?;
    let batch = rig.store.batches("demo")?.pop().ok_or_else(|| anyhow!("no batch"))?;
    assert_eq!(batch.integration, "staging");
    let mut old = serde_json::to_value(&batch)?;
    old.as_object_mut().and_then(|o| o.remove("integration"));
    rig.store.batch_put(&serde_json::from_value(old)?)?;
    rig.drive()?;
    rig.assert_held()?;
    let stored = rig.store.batch_get("demo", &batch.id)?;
    assert_eq!(stored.map(|b| b.integration), Some("staging".to_string()));
    rig.cfg.integration = "release".into();
    rig.host_merges()?;
    rig.drive()?;
    rig.assert_landed_once()
}

#[test]
fn bug_354_a_retry_that_reaches_the_limit_in_its_gates_is_not_sent() -> Result<()> {
    let rig = Rig::busy()?;
    let sent = Store::now_ts() - MERGE_LIMIT_SECS + 60;
    rig.edit(|b| {
        b.retry_at = 0;
        b.merge_sent = Some(sent);
    })?;
    assert!(!overdue(sent), "the limit was over before the gates ran");
    rig.tree.base_takes_secs.store(60, SeqCst);
    rig.drive()?;
    assert_eq!(rig.merges_sent()?, 1, "it asked again after the limit");
    let why = rig.dissolved_because()?;
    assert!(why.contains("was not confirmed as merged within 30 minutes"), "{why}");
    Ok(())
}

#[test]
fn bug_354_the_limit_starts_exactly_30_minutes_after_the_first_request() {
    let now = Store::now_ts();
    assert!(overdue(now - MERGE_LIMIT_SECS));
    assert!(!overdue(now - MERGE_LIMIT_SECS + 60));
}
