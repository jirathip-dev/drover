use super::{can_land, first};
use crate::config::RepoConfig;
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{CheckState, HostPr, IssueStage, MergeTurn, PendingMerge, QueueEntry};
use crate::shed::FakeLaneRunner;
use crate::test_support::{drive_demo, green_pr, sample_entry};
use crate::worktree::manager::WorktreeManager;
use crate::worktree::{BranchFacts, UpdateOutcome};
use anyhow::{anyhow, Result};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

mod ended;
mod failed;
mod late;
mod line;

const PASS: &str = "VERDICT: PASS";
const AHEAD: &str = "ready, merges after PR #10 (issue #1), which is ahead in line";

#[derive(Default)]
struct Tree {
    host: FakeHost,
    built_on: Mutex<HashMap<String, usize>>,
    checked: Mutex<Vec<u64>>,
    fails_when_merged: bool,
    shares_a_file: bool,
}

fn head(issue: u64, landed: usize) -> String {
    format!("{issue:020x}{landed:020x}")
}

fn turn(place: u64) -> MergeTurn {
    let since = Store::now_ts();
    MergeTurn { place, since }
}

fn place(entry: &QueueEntry) -> Option<u64> {
    entry.workflow.merge_turn.map(|t| t.place)
}

fn issue_in(cwd: &Path) -> Option<u64> {
    cwd.file_name()?.to_str()?.rsplit('-').next()?.parse().ok()
}

impl Tree {
    fn landed(&self) -> Result<usize> {
        self.host.with_state(|s| s.merged_prs.len())
    }

    fn built_on(&self, head: &str) -> Option<usize> {
        let built = self.built_on.lock().unwrap_or_else(PoisonError::into_inner);
        built.get(head).copied()
    }

    fn build(&self, issue: u64) -> Result<String> {
        let landed = self.landed()?;
        let head = head(issue, landed);
        let mut built = self.built_on.lock().unwrap_or_else(PoisonError::into_inner);
        built.insert(head.clone(), landed);
        Ok(head)
    }

    fn checks_of(&self, issue: u64) -> usize {
        let checked = self.checked.lock().unwrap_or_else(PoisonError::into_inner);
        checked.iter().filter(|n| **n == issue).count()
    }
}

impl WorktreeManager for Tree {
    fn prepare(&self, _: &str, _: &RepoConfig, issue: u64, _: &str) -> Result<PathBuf> {
        Ok(std::env::temp_dir().join(format!("drv-merge-turn-{issue}")))
    }
    fn run_checks(&self, cwd: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        let issue = issue_in(cwd).ok_or_else(|| anyhow!("no issue in {}", cwd.display()))?;
        self.checked.lock().unwrap_or_else(PoisonError::into_inner).push(issue);
        Ok((!(self.fails_when_merged && self.landed()? > 0), "ran".into()))
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        Ok(std::env::temp_dir())
    }
    fn branch_facts(&self, _: &str, _: &RepoConfig, heads: &[String]) -> Result<HashMap<String, BranchFacts>> {
        let landed = self.landed()?;
        let facts = |h: &String| {
            let behind = self.built_on(h)? < landed;
            Some((h.clone(), BranchFacts { behind, files: vec![] }))
        };
        Ok(heads.iter().filter_map(facts).collect())
    }
    fn update(&self, _: &str, _: &RepoConfig, issue: u64, _: &str, _: &str) -> Result<UpdateOutcome> {
        if self.shares_a_file {
            return Ok(UpdateOutcome::Conflict {
                files: vec!["shared.rs".into()],
                refused: None,
            });
        }
        let head = self.build(issue)?;
        self.host.with_state(|s| {
            if let Some(pr) = s.prs.get_mut(&(issue * 10)) {
                pr.head_sha.clone_from(&head);
            }
        })?;
        Ok(UpdateOutcome::Updated {
            head,
            files: vec![],
            rebuilt: vec![],
        })
    }
}

pub(in crate::drive) fn seed_pr(
    store: &Store,
    host: &FakeHost,
    issue: u64,
    head: &str,
    checks: CheckState,
    verdict: Option<&str>,
) -> Result<()> {
    let branch = format!("drover/issue-{issue}");
    let pr = HostPr {
        number: issue * 10,
        issue: Some(issue),
        body: format!("Fixes #{issue}"),
        head_branch: branch.clone(),
        ..green_pr(head)
    };
    host.with_state(|s| {
        s.checks.insert(head.to_string(), checks);
        s.prs.insert(pr.number, pr);
    })?;
    let mut entry = sample_entry(issue, IssueStage::Review);
    entry.pr_number = Some(issue * 10);
    entry.head_sha = Some(head.to_string());
    entry.last_verdict = verdict.map(String::from);
    entry.workflow.pr_head_branch = Some(branch);
    store.queue_upsert(&entry)
}

struct Rig {
    store: Store,
    tree: Tree,
    lanes: FakeLaneRunner,
    cfg: RepoConfig,
}

impl Rig {
    fn new(tree: Tree) -> Result<Self> {
        Ok(Self {
            store: Store::open_memory()?,
            tree,
            lanes: FakeLaneRunner::new(),
            cfg: RepoConfig {
                check_cmd: Some("gate".into()),
                max_in_flight: 99,
                ..RepoConfig::default()
            },
        })
    }

    fn add(&self, issue: u64, checks: CheckState, verdict: Option<&str>) -> Result<()> {
        let host = &self.tree.host;
        host.create_issue(&format!("Change {issue}"), "", &[])?;
        let head = self.tree.build(issue)?;
        seed_pr(&self.store, host, issue, &head, checks, verdict)
    }

    fn ready(&self, issue: u64) -> Result<()> {
        self.add(issue, CheckState::Pass, Some("PASS"))
    }

    fn checked(&self, issue: u64) -> Result<()> {
        self.add(issue, CheckState::Pass, None)
    }

    fn entry(&self, issue: u64) -> Result<QueueEntry> {
        let found = self.store.queue_get("demo", issue)?;
        found.ok_or_else(|| anyhow!("#{issue} is not queued"))
    }

    fn edit(&self, issue: u64, edit: impl FnOnce(&mut QueueEntry)) -> Result<()> {
        let mut entry = self.entry(issue)?;
        edit(&mut entry);
        self.store.queue_upsert(&entry)
    }

    fn drive(&self) -> Result<Vec<String>> {
        Ok(drive_demo(&self.cfg, &self.store, &self.tree.host, &self.lanes, &self.tree)?.actions)
    }

    fn pass_review(&self, issue: u64) -> Result<()> {
        self.lanes.finish_lane(&format!("drv-demo-{issue}-review"), 0, PASS)
    }

    fn staging_moves(&self) -> Result<()> {
        self.tree.host.with_state(|s| s.merged_prs.push((0, String::new())))
    }

    fn landed(&self) -> Result<Vec<u64>> {
        self.tree.host.with_state(|s| {
            let prs = s.merged_prs.iter().filter(|(pr, _)| *pr > 0);
            prs.map(|(pr, _)| pr / 10).collect()
        })
    }

    fn repeating(tree: Tree) -> Result<Self> {
        let rig = Self::new(tree)?;
        rig.checked(1)?;
        rig.staging_moves()?;
        rig.drive()?;
        Ok(rig)
    }
}

fn a_busy_repo(turn_secs: u64) -> Result<(Vec<u64>, usize)> {
    let mut rig = Rig::new(Tree::default())?;
    rig.cfg.merge_turn_secs = turn_secs;
    rig.checked(1)?;
    rig.edit(1, |e| e.position = 1000)?;
    rig.staging_moves()?;
    for issue in 2..20 {
        rig.ready(issue)?;
        rig.drive()?;
        if rig.entry(1)?.lane.is_some() {
            rig.pass_review(1)?;
        }
    }
    Ok((rig.landed()?, rig.tree.checks_of(1)))
}

#[test]
fn bug_381_a_checked_pr_lands_after_one_repeated_check_while_others_keep_coming() -> Result<()> {
    let (landed, checks) = a_busy_repo(0)?;
    assert!(!landed.contains(&1), "{landed:?}");
    assert!(checks > 5, "{checks}");

    let (landed, checks) = a_busy_repo(14_400)?;
    assert_eq!(checks, 1);
    let place = landed.iter().position(|n| *n == 1);
    assert!(place.is_some_and(|at| at <= 2), "{landed:?}");
    assert!(landed.len() > 10, "the others land after it: {landed:?}");
    Ok(())
}

#[test]
fn bug_381_a_held_pr_says_what_it_waits_for_and_goes_before_later_ones() -> Result<()> {
    let rig = Rig::repeating(Tree::default())?;
    let first_place = place(&rig.entry(1)?);
    assert!(first_place.is_some());
    rig.ready(3)?;
    rig.edit(3, |e| e.position = 90)?;
    rig.drive()?;
    let held = rig.entry(3)?;
    assert_eq!(held.waiting.as_deref(), Some(AHEAD));
    assert!(place(&held) > first_place);

    rig.ready(4)?;
    rig.drive()?;
    let later = rig.entry(4)?;
    assert!(place(&later) > place(&held));
    assert_eq!(rig.landed()?, Vec::<u64>::new());

    rig.drive()?;
    rig.pass_review(1)?;
    for _ in 0..3 {
        rig.drive()?;
    }
    assert_eq!(rig.landed()?, [1, 3, 4]);
    assert_eq!(rig.entry(1)?.workflow.merge_turn, None);
    Ok(())
}

#[test]
fn bug_381_a_failure_in_the_merged_tree_blocks_the_merge_and_frees_the_turn() -> Result<()> {
    let rig = Rig::repeating(Tree {
        fails_when_merged: true,
        ..Tree::default()
    })?;
    rig.ready(3)?;
    for _ in 0..4 {
        rig.drive()?;
    }
    let failed = rig.entry(1)?;
    assert_eq!((failed.stage, failed.workflow.merge_turn), (IssueStage::Fix, None));
    assert_eq!(rig.landed()?, [3]);
    Ok(())
}

#[test]
fn bug_381_a_shared_file_blocks_the_merge_and_holds_nobody() -> Result<()> {
    let rig = Rig::repeating(Tree {
        shares_a_file: true,
        ..Tree::default()
    })?;
    assert_eq!(rig.entry(1)?.workflow.merge_turn, None);
    rig.ready(3)?;
    rig.drive()?;
    assert_eq!(rig.entry(1)?.stage, IssueStage::Fix);
    assert_eq!(rig.landed()?, [3]);
    Ok(())
}

#[test]
fn bug_381_a_failed_pr_frees_the_turn_while_its_fix_round_still_waits() -> Result<()> {
    let mut rig = Rig::new(Tree::default())?;
    rig.cfg.serial = vec!["db".into()];
    rig.checked(3)?;
    rig.add(1, CheckState::Pass, Some("FAIL"))?;
    for (issue, place) in [(3, 1), (1, 2)] {
        rig.edit(issue, |e| e.workflow.merge_turn = Some(turn(place)))?;
    }
    rig.drive()?;
    assert!(rig.entry(3)?.lane.is_some());
    let failed = rig.entry(1)?;
    assert_eq!(failed.waiting.as_deref(), Some("serial lock busy"));
    assert_eq!((failed.stage, failed.workflow.merge_turn), (IssueStage::Review, None));
    Ok(())
}

#[test]
fn bug_381_the_repeated_check_runs_before_the_other_checks() -> Result<()> {
    let rig = Rig::new(Tree::default())?;
    for issue in [2, 3, 5] {
        rig.add(issue, CheckState::None, None)?;
    }
    rig.edit(5, |e| e.workflow.merge_turn = Some(turn(1)))?;
    rig.drive()?;
    let checked = rig.tree.checked.lock().map_err(|_| anyhow!("poisoned"))?.clone();
    assert_eq!(checked, [5, 2, 3]);
    Ok(())
}

#[test]
fn bug_381_only_a_pr_that_can_land_now_holds_others() {
    let holds = |change: fn(&mut QueueEntry)| {
        let mut entry = sample_entry(1, IssueStage::Checking);
        entry.pr_number = Some(10);
        change(&mut entry);
        can_land(&entry, &HashSet::from([7]))
    };
    assert!(holds(|_| {}));
    assert!(holds(|e| e.stage = IssueStage::Queued));
    assert!(holds(|e| e.stage = IssueStage::Review));
    assert!(holds(|e| e.stage = IssueStage::Verify));
    assert!(holds(|e| e.blocked_by = vec![7]));
    assert!(holds(|e| e.waiting = Some(crate::heavy::HEAVY_WAIT.into())));

    assert!(!holds(|e| e.stage = IssueStage::Fix));
    assert!(!holds(|e| e.stage = IssueStage::Parked));
    assert!(!holds(|e| e.pr_number = None));
    assert!(!holds(|e| e.pr_draft = true));
    assert!(!holds(|e| e.blocked_by = vec![7, 8]));
    assert!(!holds(|e| e.claimed_by = Some("alice".into())));
    for stuck in [
        |e: &mut QueueEntry| e.waiting = Some("held behind #2 (both PRs change a.rs)".into()),
        |e: &mut QueueEntry| e.waiting = Some("refused checks: worktree has uncommitted changes".into()),
        |e: &mut QueueEntry| e.waiting = Some("update with origin/staging failed: no network".into()),
        |e: &mut QueueEntry| e.waiting = Some("low disk space: 1 GiB free".into()),
        |e: &mut QueueEntry| e.waiting = Some(format!("{}: runner gone", crate::drive::checks::ERROR_WAIT)),
    ] {
        assert!(!holds(stuck));
    }
}

#[test]
fn bug_381_a_merge_already_sent_to_the_host_is_not_held() -> Result<()> {
    let rig = Rig::repeating(Tree::default())?;
    rig.ready(3)?;
    let pr = rig.tree.host.get_pr(30)?;
    rig.edit(3, |e| e.workflow.pending_merge = Some(PendingMerge::reviewed(&pr)))?;
    rig.drive()?;
    assert_eq!(rig.landed()?, [3]);
    Ok(())
}

#[test]
fn bug_381_a_turn_that_ran_out_holds_nobody_and_is_replaced_at_the_back() -> Result<()> {
    let rig = Rig::repeating(Tree::default())?;
    rig.edit(1, |e| e.workflow.merge_turn = Some(MergeTurn { place: 1, since: 1 }))?;
    rig.ready(3)?;
    rig.edit(3, |e| e.workflow.merge_turn = Some(turn(2)))?;
    rig.ready(4)?;
    rig.edit(4, |e| {
        e.stage = IssueStage::Parked;
        e.workflow.merge_turn = Some(turn(7));
    })?;
    rig.drive()?;
    assert_eq!(rig.landed()?, [3]);
    rig.drive()?;
    let replaced = rig.entry(1)?;
    assert_eq!(place(&replaced), Some(8));
    assert!(replaced.workflow.merge_turn.is_some_and(|t| t.since > 1));
    Ok(())
}

#[test]
fn bug_381_an_open_ask_on_the_pr_ahead_holds_nobody() -> Result<()> {
    let rig = Rig::repeating(Tree::default())?;
    rig.store
        .create_ask("demo", Some(1), "escalate", "How?", &["Park issue".into()], "test")?;
    rig.ready(3)?;
    rig.drive()?;
    assert_eq!(rig.landed()?, [3]);
    Ok(())
}

#[test]
fn batches_and_a_first_update_take_no_turn() -> Result<()> {
    let mut rig = Rig::new(Tree::default())?;
    rig.add(1, CheckState::None, None)?;
    rig.staging_moves()?;
    let old = rig.entry(1)?.head_sha;
    rig.drive()?;
    assert_ne!(rig.entry(1)?.head_sha, old);
    assert_eq!(rig.entry(1)?.workflow.merge_turn, None);

    rig = Rig::new(Tree::default())?;
    rig.cfg.batch_max = Some(4);
    rig.checked(1)?;
    rig.staging_moves()?;
    rig.drive()?;
    assert_ne!(rig.entry(1)?.head_sha, old);
    assert_eq!(rig.entry(1)?.workflow.merge_turn, None);
    Ok(())
}

#[test]
fn prs_with_a_turn_are_driven_first_and_the_rest_keep_their_order() {
    let mut entries: Vec<QueueEntry> = (1..=5).map(|n| sample_entry(n, IssueStage::Checking)).collect();
    for (issue, place) in [(3, 20), (5, 10)] {
        for e in entries.iter_mut().filter(|e| e.issue == issue) {
            e.workflow.merge_turn = Some(turn(place));
        }
    }
    let mut queue = VecDeque::from([4, 3, 1, 5, 2]);
    let mut deferred = VecDeque::from([1, 3]);
    first(&RepoConfig::default(), false, [&mut queue, &mut deferred], &entries);
    assert_eq!((queue, deferred), ([5, 3, 4, 1, 2].into(), [3, 1].into()));
}
