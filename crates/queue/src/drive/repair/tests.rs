use crate::config::{ProviderKind, RepoConfig};
use crate::db::Store;
use crate::drive::lookup::tests::{acted, at_its_limit, silent_after_a_nudge, tells};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::liveness::RETRY_LANE_OPTION;
use crate::shed::FakeLaneRunner;
use crate::test_support::drive_demo;
use crate::worktree::manager::GitWorktreeManager;
use anyhow::{anyhow, Result};
use drover_checks::test_support::{git, init_git_fixture, push_change, running_editor};
use std::path::PathBuf;

const FIX: &str = "drv-demo-1-fix";
const RESUMED: &str = "(Resume the interrupted fix in place.";

#[derive(Clone, Copy, Debug)]
enum Stop {
    Stall,
    Rotation,
}

struct Rig {
    tmp: PathBuf,
    wt: PathBuf,
    head: String,
    tip: String,
    cfg: RepoConfig,
    store: Store,
    host: FakeHost,
    lanes: FakeLaneRunner,
    trees: GitWorktreeManager,
}

impl Rig {
    fn new(tag: &str, max_rounds: u32, theirs: &str) -> Result<Self> {
        let (tmp, seed, work_dir, cfg) = init_git_fixture(&format!("stopped-{tag}"))?;
        let base = push_change(&seed, "staging", "", "file", "base")?;
        let head = push_change(&seed, "issue-1", &base, "file", "ours")?;
        let tip = push_change(&seed, "staging", &base, theirs, "theirs")?;
        let (store, host) = (Store::open_memory()?, FakeHost::new());
        let issue = host.create_issue("Repair", "AC", &[])?.number;
        store.queue_add("demo", issue, None, None, "t")?;
        let pr = host.create_pr("Repair", "Closes #1", "issue-1", "staging")?.number;
        host.with_state(|s| s.prs.get_mut(&pr).map(|p| p.head_sha.clone_from(&head)))?;
        Ok(Self {
            wt: work_dir.join("demo/issue-1"),
            tmp,
            head,
            tip,
            cfg: RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "owner/demo".into(),
                check_cmd: Some("true".into()),
                max_rounds,
                ..cfg
            },
            store,
            host,
            lanes: FakeLaneRunner::new(),
            trees: GitWorktreeManager { work_dir },
        })
    }

    fn reviewed(tag: &str) -> Result<Self> {
        let mut rig = Self::new(tag, 1, "other")?;
        rig.cfg.update_before_review = false;
        rig.tick("checks passed")?;
        rig.tick("spawned review lane")?;
        rig.lanes.finish_lane("drv-demo-1-review", 0, "VERDICT: PASS")?;
        Ok(rig)
    }

    fn merging(tag: &str, max_rounds: u32) -> Result<Self> {
        let rig = Self::new(tag, max_rounds, "file")?;
        rig.tick("update-conflict")?;
        rig.tick("spawned fix round 1")?;
        assert!(git(&rig.wt, &["merge", "--no-edit", "origin/staging"]).is_err());
        std::fs::write(rig.wt.join("file"), "half resolved")?;
        Ok(rig)
    }

    fn edited(tag: &str, max_rounds: u32) -> Result<Self> {
        let rig = Self::merging(tag, max_rounds)?;
        git(&rig.wt, &["merge", "--abort"])?;
        std::fs::write(rig.wt.join("file"), "staged edits")?;
        git(&rig.wt, &["add", "file"])?;
        std::fs::write(rig.wt.join("file"), "later edits")?;
        std::fs::write(rig.wt.join("notes"), "untracked")?;
        Ok(rig)
    }

    fn drive(&self) -> Result<Vec<String>> {
        Ok(drive_demo(&self.cfg, &self.store, &self.host, &self.lanes, &self.trees)?.actions)
    }

    #[track_caller]
    fn tick(&self, expected: &str) -> Result<()> {
        tells(&self.drive()?, &[expected]);
        Ok(())
    }

    fn stop(&self, how: Stop) -> Result<Vec<String>> {
        match how {
            Stop::Stall => silent_after_a_nudge(&self.store, FIX, || self.drive())?,
            Stop::Rotation => at_its_limit(&self.lanes, FIX)?,
        }
        self.drive()
    }

    #[track_caller]
    fn stop_tells(&self, how: Stop, expected: &str) -> Result<()> {
        tells(&self.stop(how)?, &[expected]);
        Ok(())
    }

    fn checkout(&self) -> Result<[String; 4]> {
        Ok([
            git(&self.wt, &["rev-parse", "HEAD"])?,
            git(&self.wt, &["ls-files", "--stage"])?,
            git(&self.wt, &["status", "--porcelain"])?,
            std::fs::read_to_string(self.wt.join("file"))?,
        ])
    }

    fn goes_on_in_round_one(&self, reason: &str) -> Result<()> {
        self.tick(&format!("spawned fix round 1 {reason}"))?;
        assert_eq!(self.store.list_asks(Some("demo"), true)?.len(), 0);
        let ended = self.store.events_of_kinds("demo", &["lane-ended"])?;
        let [end] = ended.as_slice() else {
            return Err(anyhow!("expected one end: {ended:?}"));
        };
        assert_eq!(end.data.get("stage").and_then(|s| s.as_str()), Some("fix"));
        assert_eq!(end.data.get("lane").and_then(|s| s.as_str()), Some(FIX));
        Ok(())
    }

    fn done(self) -> Result<()> {
        Ok(std::fs::remove_dir_all(self.tmp)?)
    }
}

#[test]
fn issue_148_a_stopped_fix_with_local_edits_goes_on_in_place_once_nobody_else_is_there() -> Result<()> {
    for how in [Stop::Stall, Stop::Rotation] {
        let rig = Rig::edited(&format!("edits-{how:?}"), 1)?;
        let before = rig.checkout()?;
        running_editor(&rig.lanes, &rig.wt)?;
        let held = rig.stop(how)?;
        assert!(!acted(&held, "spawned fix"), "{how:?}: {held:?}");
        rig.lanes.with_state(|s| s.lanes.remove("editor"))?;
        rig.goes_on_in_round_one(RESUMED)?;
        assert_eq!(rig.checkout()?, before, "{how:?}");
        rig.done()?;
    }
    Ok(())
}

#[test]
fn issue_148_a_stopped_fix_with_an_unfinished_merge_goes_on_with_that_merge() -> Result<()> {
    for how in [Stop::Stall, Stop::Rotation] {
        let rig = Rig::merging(&format!("merge-{how:?}"), 1)?;
        let before = rig.checkout()?;
        rig.stop_tells(how, "conflict-resumed")?;
        rig.goes_on_in_round_one("(merging origin/staging conflicts in file)")?;
        assert_eq!(rig.checkout()?, before, "{how:?}");
        assert_eq!(git(&rig.wt, &["rev-parse", "MERGE_HEAD"])?, rig.tip, "{how:?}");
        rig.done()?;
    }
    Ok(())
}

#[test]
fn issue_148_a_stopped_fix_is_not_resumed_after_the_pr_head_moved() -> Result<()> {
    let rig = Rig::edited("moved", 3)?;
    let before = rig.checkout()?;
    running_editor(&rig.lanes, &rig.wt)?;
    rig.stop(Stop::Stall)?;
    rig.lanes.with_state(|s| s.lanes.remove("editor"))?;
    let moved = push_change(&rig.tmp.join("seed"), "issue-1", &rig.head, "other", "pushed")?;
    rig.host
        .with_state(|s| s.prs.values_mut().for_each(|p| p.head_sha.clone_from(&moved)))?;
    for _ in 0..2 {
        let actions = rig.drive()?;
        assert!(!acted(&actions, "spawned fix"), "{actions:?}");
    }
    assert_eq!(rig.checkout()?, before);
    rig.done()
}

#[test]
fn issue_148_local_edits_go_on_when_the_owner_retries_a_fix_that_kept_stalling() -> Result<()> {
    let rig = Rig::edited("retried", 2)?;
    let before = rig.checkout()?;
    for expected in [RESUMED, RESUMED, "stalled after 2 respawn(s), escalated ask"] {
        rig.stop_tells(Stop::Stall, expected)?;
    }
    let asks = rig.store.list_asks(Some("demo"), true)?;
    let ask = asks.first().ok_or_else(|| anyhow!("no ask"))?;
    rig.store.answer_ask(&ask.id, RETRY_LANE_OPTION, "owner")?;
    rig.tick(&format!("spawned fix round 2 {RESUMED}"))?;
    assert_eq!(rig.checkout()?, before);
    rig.done()
}

fn stopped_before_and_during_the_merge(edited: bool, before_it: Stop, started: &str) -> Result<()> {
    let rig = Rig::merging(&format!("twice-{edited}"), 3)?;
    git(&rig.wt, &["merge", "--abort"])?;
    if edited {
        std::fs::write(rig.wt.join("notes"), "untracked")?;
    }
    rig.stop_tells(before_it, started)?;
    assert!(git(&rig.wt, &["merge", "--no-edit", "origin/staging"]).is_err());
    std::fs::write(rig.wt.join("file"), "half resolved")?;
    let before = rig.checkout()?;
    rig.stop_tells(Stop::Stall, "conflict-resumed")?;
    rig.tick("spawned fix round 1 (merging origin/staging conflicts in file")?;
    assert_eq!(rig.checkout()?, before);
    assert_eq!(rig.store.list_asks(Some("demo"), true)?.len(), 0);
    rig.done()
}

#[test]
fn issue_148_a_fix_stopped_before_and_during_its_merge_goes_on_with_that_merge() -> Result<()> {
    stopped_before_and_during_the_merge(false, Stop::Stall, "(merging origin/staging conflicts in file)")
}

#[test]
fn issue_148_a_fix_stopped_with_edits_and_then_during_its_merge_goes_on_with_that_merge() -> Result<()> {
    stopped_before_and_during_the_merge(true, Stop::Rotation, RESUMED)
}

#[test]
fn issue_148_a_resumed_fix_goes_on_in_its_round_after_its_checkout_became_clean() -> Result<()> {
    let rig = Rig::edited("cleaned", 1)?;
    rig.stop_tells(Stop::Stall, RESUMED)?;
    git(&rig.wt, &["reset", "--hard"])?;
    std::fs::remove_file(rig.wt.join("notes"))?;
    let expected = "spawned fix round 1 (merging origin/staging conflicts in file)";
    rig.stop_tells(Stop::Rotation, expected)?;
    let entry = rig.store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("no entry"))?;
    assert_eq!((entry.round, entry.lane.as_deref()), (1, Some(FIX)));
    rig.done()
}

#[test]
fn issue_148_a_stopped_rebase_lane_goes_on_with_its_local_edits() -> Result<()> {
    for how in [Stop::Stall, Stop::Rotation] {
        let rig = Rig::reviewed(&format!("rebase-{how:?}"))?;
        rig.host.with_state(|s| s.fail_merge = Some("conflict".into()))?;
        rig.tick("spawned rebase fix lane")?;
        let events = rig.store.events_of_kinds("demo", &["spawn-fix"])?;
        let [start] = events.as_slice() else {
            return Err(anyhow!("expected one start: {events:?}"));
        };
        let expected = serde_json::json!({"pr": 2, "head_sha": rig.head, "round": 1, "branch": "issue-1",
            "reason": "merge conflict with staging", "lane": FIX});
        assert_eq!(start.data, expected);
        std::fs::write(rig.wt.join("file"), "half rebased")?;
        let before = rig.checkout()?;
        rig.stop_tells(how, &format!("spawned fix round 1 {RESUMED}"))?;
        assert_eq!(rig.checkout()?, before, "{how:?}");
        rig.done()?;
    }
    Ok(())
}
