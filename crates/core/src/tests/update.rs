//! Pre-merge update lane and multi-PR file-overlap predictor (#8).

use super::{acted, demo_service_with, finish, green_pr, sample_entry};
use crate::config::RepoConfig;
use crate::drive::WorktreeManager;
use crate::flow::{decide, find_overlap, FlowAction, IssueFacts, Overlap};
use crate::host::RepoHost;
use crate::model::{CheckState, IssueStage, QueueEntry, StageVerdict, UpdateConflict};
use crate::worktree::{BranchFacts, UpdateOutcome};
use anyhow::{anyhow, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

fn with_pr(issue: u64, stage: IssueStage) -> QueueEntry {
    let mut e = sample_entry(issue, stage);
    e.pr_number = Some(issue * 10);
    e
}

fn touched(rows: &[(u64, &[&str])]) -> HashMap<u64, Vec<String>> {
    rows.iter().map(|(i, f)| (*i, strings(f))).collect()
}

#[test]
fn overlap_holds_only_behind_an_earlier_live_peer_sharing_files() {
    let me = with_pr(5, IssueStage::Checking);
    let early = with_pr(2, IssueStage::Review);
    let later = with_pr(9, IssueStage::Review);
    let files = touched(&[
        (5, &["src/a.rs", "src/b.rs"]),
        (2, &["src/b.rs", "src/c.rs", "src/a.rs"]),
        (9, &["src/a.rs"]),
    ]);
    let none = HashSet::new();
    let entries = vec![me.clone(), early.clone(), later.clone()];

    assert_eq!(
        find_overlap(&me, &entries, &files, &none),
        Some(Overlap {
            issue: 2,
            files: strings(&["src/a.rs", "src/b.rs"]),
        })
    );
    // The earlier PR is never held by a later one.
    assert_eq!(find_overlap(&early, &entries, &files, &none), None);
    // Disjoint files: no hold.
    let disjoint = touched(&[(5, &["src/a.rs"]), (2, &["src/z.rs"])]);
    assert_eq!(find_overlap(&me, &entries, &disjoint, &none), None);
    // No open PR for `me`: nothing to predict.
    assert_eq!(
        find_overlap(&me, &entries, &touched(&[(2, &["src/a.rs"])]), &none),
        None
    );

    // A peer that cannot land soon never holds anyone.
    for stage in [
        IssueStage::Merged,
        IssueStage::Closed,
        IssueStage::Parked,
        IssueStage::WaitingAsk,
    ] {
        let mut stuck = early.clone();
        stuck.stage = stage;
        assert_eq!(
            find_overlap(&me, &[me.clone(), stuck], &files, &none),
            None,
            "{stage:?}"
        );
    }
    let asked: HashSet<u64> = [2].into_iter().collect();
    assert_eq!(find_overlap(&me, &entries, &files, &asked), None);
    // A peer blocked on `me` would deadlock: ignore it.
    let mut blocked = early;
    blocked.blocked_by = vec![5];
    assert_eq!(find_overlap(&me, &[me.clone(), blocked], &files, &none), None);
}

#[test]
fn overlap_picks_the_earliest_overlapping_peer_by_queue_position() {
    let me = with_pr(7, IssueStage::Checking);
    let mut first = with_pr(4, IssueStage::Fix);
    first.position = 1;
    let mut second = with_pr(3, IssueStage::Review);
    second.position = 2;
    let files = touched(&[(7, &["x.rs"]), (4, &["x.rs"]), (3, &["x.rs"])]);
    let got = find_overlap(&me, &[second, me.clone(), first], &files, &HashSet::new());
    assert_eq!(got.map(|o| o.issue), Some(4));
}

struct Case {
    entry: QueueEntry,
    head: String,
    checks: CheckState,
    verify: bool,
    behind: bool,
    overlap: Option<Overlap>,
}

impl Case {
    fn new(head: char) -> Self {
        let mut entry = sample_entry(7, IssueStage::Checking);
        entry.pr_number = Some(70);
        Self {
            entry,
            head: sha(head),
            checks: CheckState::Pass,
            verify: false,
            behind: false,
            overlap: None,
        }
    }

    fn reviewed(mut self, pass: bool) -> Self {
        self.entry.head_sha = Some(self.head.clone());
        self.entry.last_verdict = Some(if pass { "PASS" } else { "FAIL" }.into());
        self
    }

    fn decide(&self) -> FlowAction {
        decide(
            &IssueFacts {
                entry: self.entry.clone(),
                pr: Some(green_pr(&self.head)),
                checks: self.checks,
                lane_live: false,
                open_ask: false,
                integration: "staging".into(),
                max_rounds: 3,
                pre_impl: None,
                verify: self.verify,
                behind: self.behind,
                overlap: self.overlap.clone(),
                now: 0,
            },
            true,
            &HashSet::new(),
        )
    }
}

#[test]
fn stale_base_schedules_update_before_checks_and_review_lanes() {
    let head = sha('a');
    let update = FlowAction::Update {
        pr_number: 70,
        head_sha: head.clone(),
    };
    // Behind and unreviewed: update first, whether checks have run yet or not.
    for checks in [CheckState::None, CheckState::Pass] {
        let case = Case {
            checks,
            behind: true,
            ..Case::new('a')
        };
        assert_eq!(case.decide(), update, "{checks:?}");
    }
    // Up to date: the usual checks then review.
    let fresh = Case {
        checks: CheckState::None,
        ..Case::new('a')
    };
    assert!(matches!(fresh.decide(), FlowAction::RunChecks { .. }));
    assert!(matches!(Case::new('a').decide(), FlowAction::SpawnReview { .. }));
    // Pending or failing checks keep their own handling.
    let pending = Case {
        checks: CheckState::Pending,
        behind: true,
        ..Case::new('a')
    };
    assert!(matches!(pending.decide(), FlowAction::Wait { .. }));
    let failing = Case {
        checks: CheckState::Fail,
        behind: true,
        ..Case::new('a')
    };
    assert!(matches!(failing.decide(), FlowAction::SpawnFix { .. }));
    // Reviewed and nothing left to verify: a stale base does not block the merge.
    let done = Case {
        behind: true,
        ..Case::new('a')
    }
    .reviewed(true);
    assert!(matches!(done.decide(), FlowAction::Merge { .. }));
    // A failed review goes to fix, not update.
    let failed = Case {
        behind: true,
        ..Case::new('a')
    }
    .reviewed(false);
    assert!(matches!(failed.decide(), FlowAction::SpawnFix { .. }));
}

#[test]
fn overlap_waits_for_a_green_check_and_preserves_updates_and_repairs() {
    let mut case = Case {
        checks: CheckState::None,
        overlap: Some(Overlap {
            issue: 2,
            files: strings(&["src/a.rs"]),
        }),
        ..Case::new('a')
    };
    assert!(matches!(case.decide(), FlowAction::RunChecks { .. }));
    case.behind = true;
    assert!(matches!(case.decide(), FlowAction::Update { .. }));
    case.checks = CheckState::Fail;
    assert!(matches!(case.decide(), FlowAction::SpawnFix { .. }));
    case.checks = CheckState::Pending;
    assert!(matches!(case.decide(), FlowAction::Wait { reason } if reason.contains("checks pending")));
}

#[test]
fn overlap_skips_clean_and_unavailable_peers_before_the_first_real_conflict() {
    let me = with_pr(8, IssueStage::Checking);
    let mut entries: Vec<_> = (1..=9).rev().map(|n| with_pr(n, IssueStage::Review)).collect();
    for p in &mut entries {
        if p.issue == 2 {
            p.blocked_by.push(me.issue);
        }
    }
    let mut files: HashMap<_, _> = (1..=9).map(|i| (i, strings(&["shared"]))).collect();
    files.insert(3, strings(&["other"]));
    let asked = HashSet::from([1]);
    let mut probed = Vec::new();
    let hold = crate::flow::find_overlap_unless(&me, &entries, &files, &asked, |p| {
        probed.push(p.issue);
        p.issue == 4
    });
    assert_eq!(probed, [4, 5]);
    assert_eq!(hold.map(|o| o.issue), Some(5));
}

#[test]
fn overlap_holds_review_ahead_of_update() -> Result<()> {
    let held = Case {
        behind: true,
        overlap: Some(Overlap {
            issue: 2,
            files: strings(&["src/a.rs"]),
        }),
        ..Case::new('a')
    };
    let FlowAction::Wait { reason } = held.decide() else {
        return Err(anyhow!("expected hold"));
    };
    assert!(reason.contains("#2") && reason.contains("src/a.rs"), "{reason}");
    // A finished review is never held: overlap only orders review lanes.
    let reviewed = Case {
        overlap: held.overlap.clone(),
        ..Case::new('a')
    }
    .reviewed(true);
    assert!(matches!(reviewed.decide(), FlowAction::Merge { .. }));
    Ok(())
}

#[test]
fn update_conflict_at_head_becomes_a_fix_round_then_an_ask() -> Result<()> {
    let mut case = Case::new('a');
    case.entry.workflow.update_conflict = Some(UpdateConflict {
        head: sha('a'),
        files: strings(&["src/a.rs", "Cargo.lock"]),
    });
    let FlowAction::SpawnFix { reason, next_round, .. } = case.decide() else {
        return Err(anyhow!("expected fix"));
    };
    assert_eq!(next_round, 1);
    assert_eq!(reason, "merging origin/staging conflicts in src/a.rs, Cargo.lock");
    case.entry.round = 3;
    assert!(matches!(case.decide(), FlowAction::EscalateAsk { .. }));
    // A conflict recorded at an older head no longer applies.
    let mut moved = Case::new('b');
    moved.entry.workflow.update_conflict = case.entry.workflow.update_conflict.clone();
    assert!(matches!(moved.decide(), FlowAction::SpawnReview { .. }));
    Ok(())
}

#[test]
fn verify_runs_at_the_reviewed_head_without_an_update() -> Result<()> {
    // drover-laws walks no pure update once a verdict sits at the head, so an update between
    // review and verify would force a second review: verify the reviewed head as it is.
    let mut case = Case {
        behind: true,
        verify: true,
        ..Case::new('a')
    }
    .reviewed(true);
    assert!(matches!(case.decide(), FlowAction::SpawnVerify { ref head_sha, .. } if *head_sha == sha('a')));
    case.entry.workflow.verify = Some(StageVerdict {
        sha: sha('a'),
        pass: true,
    });
    let FlowAction::Merge { grant, .. } = case.decide() else {
        return Err(anyhow!("expected merge"));
    };
    assert_eq!(grant.head().to_string(), sha('a'));
    Ok(())
}

/// Worktree manager whose branch facts and update result the test scripts.
#[derive(Default)]
struct ScriptedWorktree {
    facts: Mutex<HashMap<String, BranchFacts>>,
    outcome: Mutex<Option<UpdateOutcome>>,
    updated: Mutex<Vec<(String, String)>>,
    compatible: Mutex<HashSet<(String, String)>>,
    probes: Mutex<Vec<(String, String)>>,
}

impl ScriptedWorktree {
    fn set_behind(&self, head: &str, behind: bool) -> Result<()> {
        let mut facts = self.facts.lock().map_err(|_| anyhow!("poisoned"))?;
        facts.insert(
            head.to_string(),
            BranchFacts {
                behind,
                files: strings(&["src/lib.rs"]),
            },
        );
        Ok(())
    }

    fn set_outcome(&self, outcome: UpdateOutcome) -> Result<()> {
        *self.outcome.lock().map_err(|_| anyhow!("poisoned"))? = Some(outcome);
        Ok(())
    }
}

impl WorktreeManager for ScriptedWorktree {
    fn prepare(&self, _repo_name: &str, _cfg: &RepoConfig, issue: u64, _branch: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/drv-update-test-{issue}")))
    }

    fn run_checks(&self, _cwd: &Path, _check_cmd: &str, _env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }

    fn prepare_job(&self, _repo_name: &str, _cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/drv-update-test-job-{job}")))
    }

    fn branch_facts(
        &self,
        _repo_name: &str,
        _cfg: &RepoConfig,
        heads: &[String],
    ) -> Result<HashMap<String, BranchFacts>> {
        let facts = self.facts.lock().map_err(|_| anyhow!("poisoned"))?;
        Ok(heads
            .iter()
            .filter_map(|h| facts.get(h).map(|f| (h.clone(), f.clone())))
            .collect())
    }

    fn heads_merge_cleanly(&self, _repo_name: &str, earlier: &str, later: &str) -> bool {
        let pair = (earlier.to_owned(), later.to_owned());
        self.probes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(pair.clone());
        self.compatible.lock().is_ok_and(|known| known.contains(&pair))
    }

    fn update(
        &self,
        _repo_name: &str,
        _cfg: &RepoConfig,
        _issue: u64,
        branch: &str,
        head: &str,
    ) -> Result<UpdateOutcome> {
        self.updated
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .push((branch.to_string(), head.to_string()));
        self.outcome
            .lock()
            .map_err(|_| anyhow!("poisoned"))?
            .clone()
            .ok_or_else(|| anyhow!("no scripted outcome"))
    }
}

#[test]
fn drive_updates_stale_pr_then_reviews_the_new_head() -> Result<()> {
    let wt = Arc::new(ScriptedWorktree::default());
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt.clone())?;
    let issue = host.create_issue("Add widget", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    let pr = host.create_pr("Add widget", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;

    // Behind staging: drover merges staging in before running checks or review.
    let new_head = sha('e');
    wt.set_behind(&pr.head_sha, true)?;
    wt.set_outcome(UpdateOutcome::Updated {
        head: new_head.clone(),
        files: strings(&["src/lib.rs"]),
    })?;
    assert!(acted(
        &svc.drive_now(Some("demo"), "test")?,
        "pure-update with origin/staging"
    ));
    let updated = wt.updated.lock().map_err(|_| anyhow!("poisoned"))?.clone();
    assert_eq!(updated, vec![("drover/issue-1".to_string(), pr.head_sha.clone())]);
    let pure_events: Vec<_> = svc
        .recent_events(Some("demo"), 50)?
        .into_iter()
        .filter(|e| e.kind == "pure-update")
        .collect();
    assert_eq!(pure_events.len(), 1);
    assert_eq!(
        pure_events.first().and_then(|e| e.data.get("files")),
        Some(&serde_json::json!(["src/lib.rs"]))
    );
    let sigs = crate::hotspots::signals_from_events(&pure_events, 0);
    assert_eq!(
        sigs.get("src/lib.rs"),
        Some(&crate::hotspots::FileSignals {
            conflict_predicted: 0,
            update_rounds: 1,
        })
    );

    // The host now reports the pushed merge as the PR head; it is current.
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.head_sha.clone_from(&new_head);
        }
    })?;
    wt.set_behind(&new_head, false)?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
    let review_prompt = lanes.with_state(|s| {
        s.spawned
            .iter()
            .find(|l| l.role == "review")
            .map_or_default(|l| l.prompt.clone())
    })?;
    assert!(review_prompt.contains(&new_head), "review must target the updated head");
    assert!(review_prompt.contains("pure-update"));
    assert!(review_prompt.contains("drover/checks"));
    assert!(review_prompt.contains("exact head"));
    finish(&lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "merged PR"));
    let merged = host.with_state(|s| s.merged_prs.clone())?;
    assert_eq!(merged.first().map(|m| m.1.clone()), Some(new_head));
    Ok(())
}

#[test]
fn drive_turns_update_conflict_into_fix_round_naming_files() -> Result<()> {
    let wt = Arc::new(ScriptedWorktree::default());
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt.clone())?;
    let issue = host.create_issue("Add widget", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    let pr = host.create_pr("Add widget", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;

    wt.set_behind(&pr.head_sha, true)?;
    wt.set_outcome(UpdateOutcome::Conflict {
        files: strings(&["src/lib.rs"]),
    })?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "update-conflict"));
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned fix round 1"));
    let fix_prompt = lanes.with_state(|s| {
        s.spawned
            .iter()
            .find(|l| l.role == "fix")
            .map_or_default(|l| l.prompt.clone())
    })?;
    assert!(fix_prompt.contains("merging origin/staging conflicts in src/lib.rs"));
    Ok(())
}

fn seed_shared_file(
    svc: &super::DroverService,
    host: &super::FakeHost,
    lanes: &super::FakeLaneRunner,
    wt: &ScriptedWorktree,
) -> Result<(crate::model::HostPr, crate::model::HostPr)> {
    for title in ["First", "Second"] {
        let issue = host.create_issue(title, "AC", &[])?;
        svc.queue_add("demo", issue.number, "test")?;
    }
    svc.drive_now(Some("demo"), "test")?;
    let first = host.create_pr("First", "Fixes #1", "drover/issue-1", "staging")?;
    let second = host.create_pr("Second", "Fixes #2", "drover/issue-2", "staging")?;
    for (n, pr) in [(1, &first), (2, &second)] {
        finish(lanes, &format!("drv-demo-{n}-impl"), "done")?;
        wt.set_behind(&pr.head_sha, false)?;
    }
    Ok((first, second))
}

#[test]
fn drive_holds_review_of_later_pr_overlapping_an_earlier_one() -> Result<()> {
    let wt = Arc::new(ScriptedWorktree::default());
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt.clone())?;
    seed_shared_file(&svc, &host, &lanes, &wt)?;
    svc.drive_now(Some("demo"), "test")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spawned review lane drv-demo-1-review"));
    assert!(!acted(&reports, "drv-demo-2-review"));
    let entries = svc.queue_list(Some("demo"), true)?;
    let waiting = entries.iter().find(|e| e.issue == 2).and_then(|e| e.waiting.clone());
    assert!(waiting.is_some_and(|w| w.contains("held behind #1")));

    // Holding PR #2 emits one `conflict-predicted` event (deduplicated across repeat ticks) with its overlapping files.
    let predicted: Vec<_> = svc
        .recent_events(Some("demo"), 50)?
        .into_iter()
        .filter(|e| e.kind == "conflict-predicted")
        .collect();
    assert_eq!(predicted.len(), 1, "{predicted:?}");
    assert_eq!(predicted.first().and_then(|e| e.issue), Some(2));
    assert_eq!(
        predicted.first().and_then(|e| e.data.get("files")),
        Some(&serde_json::json!(["src/lib.rs"]))
    );
    assert_eq!(
        predicted.first().and_then(|e| e.data.get("peer")),
        Some(&serde_json::json!(1))
    );
    let sigs = crate::hotspots::signals_from_events(&predicted, 0);
    assert_eq!(
        sigs.get("src/lib.rs"),
        Some(&crate::hotspots::FileSignals {
            conflict_predicted: 1,
            update_rounds: 0,
        })
    );
    Ok(())
}

#[test]
fn a_peer_updated_this_tick_cannot_clear_a_hold_using_its_old_head() -> Result<()> {
    let wt = Arc::new(ScriptedWorktree::default());
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt.clone())?;
    let (first, second) = seed_shared_file(&svc, &host, &lanes, &wt)?;
    wt.set_behind(&first.head_sha, true)?;
    for pr in [&first, &second] {
        host.post_commit_status(&pr.head_sha, "success", "drover/checks", "passed")?;
    }
    let updated = sha('f');
    wt.set_outcome(UpdateOutcome::Updated {
        head: updated.clone(),
        files: Vec::new(),
    })?;
    wt.compatible
        .lock()
        .map_err(|_| anyhow!("poisoned"))?
        .insert((first.head_sha, second.head_sha.clone()));
    let tick = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&tick, "pure-update"));
    assert!(!acted(&tick, "drv-demo-2-review"));
    assert!(wt.probes.lock().map_err(|_| anyhow!("poisoned"))?.is_empty());
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&first.number) {
            p.head_sha.clone_from(&updated);
        }
    })?;
    wt.set_behind(&updated, false)?;
    let tick = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&tick, "drv-demo-2-review"));
    assert_eq!(
        *wt.probes.lock().map_err(|_| anyhow!("poisoned"))?,
        [(updated, second.head_sha)]
    );
    Ok(())
}

#[test]
fn compatible_heads_can_review_independently_and_disabled_policy_never_probes() -> Result<()> {
    for enabled in [true, false] {
        let wt = Arc::new(ScriptedWorktree::default());
        let cfg = RepoConfig {
            serialize_overlaps: enabled,
            ..RepoConfig::default()
        };
        let (svc, host, lanes) = demo_service_with(cfg, wt.clone())?;
        let (first, second) = seed_shared_file(&svc, &host, &lanes, &wt)?;
        let pair = (first.head_sha, second.head_sha);
        if enabled {
            wt.compatible
                .lock()
                .map_err(|_| anyhow!("poisoned"))?
                .insert(pair.clone());
        }
        let checks = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&checks, "demo#1: PR #3 checks passed"));
        assert!(acted(&checks, "demo#2: PR #4 checks passed"));
        assert!(wt.probes.lock().map_err(|_| anyhow!("poisoned"))?.is_empty());
        let reviews = svc.drive_now(Some("demo"), "test")?;
        for n in [1, 2] {
            assert!(acted(&reviews, &format!("spawned review lane drv-demo-{n}-review")));
        }
        let expected = if enabled { vec![pair] } else { vec![] };
        assert_eq!(*wt.probes.lock().map_err(|_| anyhow!("poisoned"))?, expected);
    }
    Ok(())
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = std::process::Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", super::test_git_config())
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()?;
    if !out.status.success() {
        return Err(anyhow!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Commit `content` to `file` on `branch` (reset to `from`, unless empty) in `seed` and push it.
fn push_change(seed: &Path, branch: &str, from: &str, file: &str, content: &str) -> Result<String> {
    if !from.is_empty() {
        git(seed, &["checkout", "-q", "-B", branch, from])?;
    }
    let path = seed.join(file);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, content)?;
    git(seed, &["add", file])?;
    git(seed, &["commit", "-q", "-m", &format!("{branch}: {file}")])?;
    git(
        seed,
        &["push", "-q", "-f", "origin", &format!("HEAD:refs/heads/{branch}")],
    )?;
    git(seed, &["rev-parse", "HEAD"])
}

fn init_git_fixture(tag: &str) -> Result<(PathBuf, PathBuf, PathBuf, RepoConfig)> {
    static TPL: std::sync::OnceLock<std::result::Result<(PathBuf, PathBuf), String>> = std::sync::OnceLock::new();
    let (tpl_origin, tpl_seed) = TPL
        .get_or_init(|| {
            let build = || -> Result<(PathBuf, PathBuf)> {
                let tpl = std::env::temp_dir().join(format!("drover-update-tpl-{}", std::process::id()));
                drop(std::fs::remove_dir_all(&tpl));
                let (origin, seed) = (tpl.join("origin.git"), tpl.join("seed"));
                std::fs::create_dir_all(&seed)?;
                git(
                    &tpl,
                    &["init", "-q", "--bare", "-b", "staging", &origin.to_string_lossy()],
                )?;
                git(&seed, &["init", "-q", "-b", "staging"])?;
                git(&seed, &["remote", "add", "origin", &origin.to_string_lossy()])?;
                Ok((origin, seed))
            };
            build().map_err(|e| format!("{e:#}"))
        })
        .as_ref()
        .map_err(|e| anyhow!("{e}"))?;

    let tmp = std::env::temp_dir().join(format!("drover-update-{tag}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let (origin, seed, work) = (tmp.join("origin.git"), tmp.join("seed"), tmp.join("work"));
    super::copy_dir_all(tpl_origin, &origin)?;
    super::copy_dir_all(tpl_seed, &seed)?;
    let cfg_path = seed.join(".git/config");
    let cfg_text = std::fs::read_to_string(&cfg_path)?;
    std::fs::write(
        &cfg_path,
        cfg_text.replace(&tpl_origin.to_string_lossy().into_owned(), &origin.to_string_lossy()),
    )?;
    let cfg = RepoConfig {
        clone_url: Some(origin.to_string_lossy().into_owned()),
        integration: "staging".into(),
        ..RepoConfig::default()
    };
    Ok((tmp, seed, work, cfg))
}

struct Interrupted {
    tmp: PathBuf,
    wt: PathBuf,
    head: String,
    tip: String,
    svc: crate::DroverService,
    lanes: Arc<crate::shed::FakeLaneRunner>,
    host: crate::host::fake::FakeHost,
}

fn interrupt_fix(tag: &str) -> Result<Interrupted> {
    interrupt_fix_in(tag, &["file"], |_| {})
}

/// Interrupt round 1 mid-merge on a conflict in every one of `files`, after `tune` adjusts the
/// repo config. Each file is left "half resolved" and unstaged.
fn interrupt_fix_in(tag: &str, files: &[&str], tune: impl FnOnce(&mut RepoConfig)) -> Result<Interrupted> {
    use crate::drive::GitWorktreeManager;
    let (tmp, seed, work, mut cfg) = init_git_fixture(tag)?;
    tune(&mut cfg);
    let mut base = String::new();
    for file in files {
        base = push_change(&seed, "staging", "", file, "base")?;
    }
    let mut head = String::new();
    for (n, file) in files.iter().enumerate() {
        head = push_change(&seed, "issue-1", if n == 0 { &base } else { "" }, file, "ours")?;
    }
    let mut tip = String::new();
    for (n, file) in files.iter().enumerate() {
        tip = push_change(&seed, "staging", if n == 0 { &base } else { "" }, file, "theirs")?;
    }
    let wt = work.join("demo/issue-1");
    let (svc, host, lanes) = demo_service_with(cfg, Arc::new(GitWorktreeManager { work_dir: work }))?;
    let issue = host.create_issue("Repair", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    let pr = host.create_pr("Repair", "Closes #1", "issue-1", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.head_sha.clone_from(&head);
        }
    })?;
    let tick = || svc.drive_now(Some("demo"), "test");
    assert!(acted(&tick()?, "update-conflict"));
    assert!(acted(&tick()?, "spawned fix round 1"));
    assert!(git(&wt, &["merge", "--no-edit", "origin/staging"]).is_err());
    for file in files {
        std::fs::write(wt.join(file), "half resolved")?;
    }
    finish(&lanes, "drv-demo-1-fix", "interrupted")?;
    push_change(&seed, "staging", &tip, "other", "later")?;
    Ok(Interrupted {
        tmp,
        wt,
        head,
        tip,
        svc,
        lanes,
        host,
    })
}

#[test]
fn interrupted_merge_returns_to_a_fix_lane_without_losing_partial_resolution() -> Result<()> {
    let Interrupted {
        tmp,
        wt,
        head,
        tip,
        svc,
        lanes,
        ..
    } = interrupt_fix("resume")?;
    let index = git(&wt, &["ls-files", "--stage"])?;
    let tick = || svc.drive_now(Some("demo"), "test");
    assert!(acted(&tick()?, "conflict-resumed"));
    let reports = tick()?;
    assert!(acted(&reports, "spawned fix round 2"), "{reports:?}");
    let prompt = lanes.with_state(|s| s.spawned.last().map_or_default(|lane| lane.prompt.clone()))?;
    assert!(prompt.contains("MERGE_HEAD"), "{prompt}");
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, head);
    assert_eq!(git(&wt, &["rev-parse", "MERGE_HEAD"])?, tip);
    assert_eq!(git(&wt, &["ls-files", "--stage"])?, index);
    assert_eq!(std::fs::read_to_string(wt.join("file"))?, "half resolved");
    finish(&lanes, "drv-demo-1-fix", "interrupted again")?;
    assert!(acted(&tick()?, "conflict-resumed"));
    assert!(acted(&tick()?, "spawned fix round 3"));
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

fn refuse_unsafe_repair(
    svc: &crate::DroverService,
    wt: &Path,
    head: &str,
    tip: &str,
    host: &crate::host::fake::FakeHost,
    lanes: &crate::shed::FakeLaneRunner,
) -> Result<()> {
    use crate::model::LaneInfo;
    let resume = |apply| svc.resume_conflict("demo", 1, apply, "test");
    let set_head = |sha: &str| {
        host.with_state(|s| {
            if let Some(pr) = s.prs.values_mut().next() {
                pr.head_sha = sha.into();
            }
        })
    };
    set_head(tip)?;
    assert!(resume(true).is_err());
    set_head(head)?;
    let marker = wt.join(git(wt, &["rev-parse", "--git-path", "MERGE_HEAD"])?);
    std::fs::write(&marker, format!("{head}\n"))?;
    assert!(resume(true).is_err());
    std::fs::write(&marker, format!("{tip}\n"))?;
    let busy = LaneInfo {
        name: "busy".into(),
        state: "running".into(),
        cwd: wt.display().to_string(),
        ..LaneInfo::default()
    };
    lanes.with_state(|s| s.lanes.insert(busy.name.clone(), busy))?;
    assert!(resume(true).is_err());
    lanes.with_state(|s| {
        s.lanes.clear();
        s.fail_list = true;
    })?;
    assert!(resume(true).is_err());
    lanes.with_state(|s| s.fail_list = false)?;
    Ok(())
}

#[test]
fn interrupted_merge_manual_resume_checks_history_checkout_and_live_owner() -> Result<()> {
    let Interrupted {
        tmp,
        wt,
        head,
        tip,
        svc,
        lanes,
        host,
    } = interrupt_fix("resume-cli")?;
    let resume = |apply| svc.resume_conflict("demo", 1, apply, "test");
    let tick = || svc.drive_now(Some("demo"), "test");
    let other = wt.join("unrelated");
    std::fs::write(&other, "keep me")?;
    assert!(acted(&tick()?, "update-failed"));
    assert!(resume(true).is_err());
    assert_eq!(std::fs::read_to_string(&other)?, "keep me");
    git(&wt, &["add", "unrelated"])?;
    assert!(resume(true).is_err());
    git(&wt, &["restore", "--staged", "unrelated"])?;
    std::fs::remove_file(&other)?;
    let before = svc.queue_list(Some("demo"), false)?;
    let snapshot = before.first().ok_or_else(|| anyhow!("missing queue item"))?;
    let mut stale = snapshot.clone();
    stale.round += 1;
    assert!(!svc.with_store(|s| s.restore_conflict(&stale, snapshot, "stale", "test"))?);
    refuse_unsafe_repair(&svc, &wt, &head, &tip, &host, &lanes)?;
    git(&wt, &["add", "file"])?;
    assert_eq!(resume(false)?.head, head);
    assert_eq!(svc.queue_list(Some("demo"), false)?, before);
    assert_eq!(resume(true)?.files, ["file"]);
    assert!(resume(true).is_err());
    std::fs::write(&other, "arrived while queued")?;
    assert!(!acted(&tick()?, "spawned fix"));
    std::fs::remove_file(&other)?;
    assert!(acted(&tick()?, "spawned fix round 2"));
    assert_eq!(git(&wt, &["show", ":file"])?, "half resolved");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn interrupted_merge_recovers_before_a_host_reported_conflict_is_fixed() -> Result<()> {
    let Interrupted { tmp, wt, svc, host, .. } = interrupt_fix("unmergeable")?;
    host.with_state(|s| s.prs.values_mut().for_each(|p| p.mergeable = false))?;
    let tick = || svc.drive_now(Some("demo"), "test");
    let reports = tick()?;
    assert!(acted(&reports, "conflict-resumed"), "{reports:?}");
    let reports = tick()?;
    assert!(acted(&reports, "spawned fix round 2"), "{reports:?}");
    assert_eq!(std::fs::read_to_string(wt.join("file"))?, "half resolved");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn interrupted_merge_runs_an_owner_granted_round() -> Result<()> {
    use crate::model::ONE_MORE_ROUND_OPTION;
    let Interrupted { tmp, svc, .. } = interrupt_fix_in("granted", &["file"], |cfg| cfg.max_rounds = 1)?;
    let tick = || svc.drive_now(Some("demo"), "test");
    assert!(acted(&tick()?, "conflict-resumed"));
    assert!(!acted(&tick()?, "spawned fix"));
    let asks = svc.list_asks(Some("demo"), true)?;
    let ask = asks.first().ok_or_else(|| anyhow!("missing escalation"))?;
    svc.answer_ask(&ask.id, ONE_MORE_ROUND_OPTION, "owner")?;
    let reports = tick()?;
    assert!(
        acted(&reports, "spawned fix round 1"),
        "{reports:?} {:?}",
        svc.queue_list(Some("demo"), false)?
    );
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn interrupted_merge_is_not_dispatched_after_the_pr_is_retargeted() -> Result<()> {
    let Interrupted { tmp, wt, svc, host, .. } = interrupt_fix("retarget")?;
    let tick = || svc.drive_now(Some("demo"), "test");
    assert!(acted(&tick()?, "conflict-resumed"));
    host.with_state(|s| s.prs.values_mut().for_each(|p| p.base_branch = "main".into()))?;
    let reports = tick()?;
    assert!(!acted(&reports, "spawned fix"), "{reports:?}");
    assert!(git(&wt, &["rev-parse", "MERGE_HEAD"]).is_ok());
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn interrupted_merge_recovers_a_conflict_in_a_non_ascii_file() -> Result<()> {
    let Interrupted { tmp, svc, .. } = interrupt_fix_in("unicode", &["caf\u{e9}"], |_| {})?;
    let queued = svc.queue_list(Some("demo"), false)?;
    assert!(
        queued
            .iter()
            .any(|e| e.waiting.as_deref().is_some_and(|w| w.contains("caf\u{e9}"))),
        "{queued:?}"
    );
    let tick = || svc.drive_now(Some("demo"), "test");
    let reports = tick()?;
    assert!(acted(&reports, "conflict-resumed"), "{reports:?}");
    assert!(acted(&tick()?, "spawned fix round 2"));
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn interrupted_merge_recovers_a_conflict_across_several_files() -> Result<()> {
    let Interrupted {
        tmp,
        wt,
        head,
        tip,
        svc,
        lanes,
        ..
    } = interrupt_fix_in("multi", &["a.txt", "b.txt", "c\u{e9}.txt"], |_| {})?;
    std::fs::write(wt.join("a.txt"), "resolved")?;
    git(&wt, &["add", "a.txt"])?;
    let index = git(&wt, &["ls-files", "--stage"])?;
    let tick = || svc.drive_now(Some("demo"), "test");
    let reports = tick()?;
    assert!(acted(&reports, "conflict-resumed"), "{reports:?}");
    let queued = svc.queue_list(Some("demo"), false)?;
    let entry = queued.first().ok_or_else(|| anyhow!("missing queue item"))?;
    let recorded = entry.workflow.update_conflict.as_ref().map(|c| c.files.clone());
    assert_eq!(
        recorded.as_deref(),
        Some(&["a.txt".to_string(), "b.txt".into(), "c\u{e9}.txt".into()][..])
    );
    let reports = tick()?;
    assert!(acted(&reports, "spawned fix round 2"), "{reports:?}");
    let prompt = lanes.with_state(|s| s.spawned.last().map_or_default(|lane| lane.prompt.clone()))?;
    for file in ["a.txt", "b.txt", "c\u{e9}.txt"] {
        assert!(prompt.contains(file), "{file}: {prompt}");
    }
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, head);
    assert_eq!(git(&wt, &["rev-parse", "MERGE_HEAD"])?, tip);
    assert_eq!(git(&wt, &["ls-files", "--stage"])?, index);
    assert_eq!(std::fs::read_to_string(wt.join("a.txt"))?, "resolved");
    assert_eq!(std::fs::read_to_string(wt.join("b.txt"))?, "half resolved");
    assert_eq!(std::fs::read_to_string(wt.join("c\u{e9}.txt"))?, "half resolved");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn git_repair_recreates_a_missing_or_dangling_pointer_without_overwriting_dirty_work() -> Result<()> {
    use crate::worktree::ensure_issue_worktree;
    let (tmp, seed, work, cfg) = init_git_fixture("repair")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base")?;
    let branch = "issue-1";
    let head = push_change(&seed, branch, &base, "a.txt", "pushed")?;
    let prepare = || ensure_issue_worktree(&work, "demo", &cfg, 1, branch);
    let wt = prepare()?.worktree;
    std::fs::write(wt.join("a.txt"), "dirty")?;
    prepare()?;
    assert_eq!(std::fs::read_to_string(wt.join("a.txt"))?, "dirty");
    git(&wt, &["add", "a.txt"])?;
    git(&wt, &["commit", "-qm", "unpublished edit"])?;
    let local = git(&wt, &["rev-parse", "HEAD"])?;
    std::fs::write(wt.join("a.txt"), "staged only")?;
    git(&wt, &["add", "a.txt"])?;
    std::fs::write(wt.join("a.txt"), "more edits")?;
    let admin = PathBuf::from(git(&wt, &["rev-parse", "--absolute-git-dir"])?);
    std::fs::write(admin.join("locked"), "keep")?;
    std::fs::remove_file(wt.join(".git"))?;
    assert!(prepare().is_err());
    assert!(!work.join("demo/recovered-1-1").exists());
    std::fs::remove_file(admin.join("locked"))?;
    for broken in [None, Some("gitdir: ../missing\n"), Some("invalid\n")] {
        if let Some(pointer) = broken {
            std::fs::write(wt.join(".git"), pointer)?;
        }
        let paths = prepare()?;
        assert_eq!(git(&paths.worktree, &["rev-parse", "HEAD"])?, head);
        assert_eq!(git(&paths.worktree, &["status", "--porcelain"])?, "");
        assert_eq!(git(&paths.worktree, &["branch", "--show-current"])?, branch);
        assert_eq!(std::fs::read_to_string(wt.join("a.txt"))?, "pushed");
    }
    let repo = work.join("demo/repo.git");
    assert_eq!(git(&repo, &["rev-parse", "refs/drover/recovered-1-1"])?, local);
    assert_eq!(
        git(&repo, &["show", "refs/drover/recovered-1-1-index:a.txt"])?,
        "staged only"
    );
    let index = work.join("demo/recovered-1-1/index");
    let staged = std::process::Command::new("git")
        .current_dir(&repo)
        .env("GIT_INDEX_FILE", index)
        .args(["show", ":a.txt"])
        .output()?;
    assert_eq!(staged.stdout, b"staged only");
    assert_eq!(
        std::fs::read_to_string(work.join("demo/recovered-1-1/checkout/a.txt"))?,
        "more edits"
    );
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn git_repair_refuses_another_worktrees_index_or_an_unrelated_repo() -> Result<()> {
    use crate::worktree::ensure_issue_worktree;
    let (tmp, seed, work, cfg) = init_git_fixture("foreign")?;
    push_change(&seed, "staging", "", "a.txt", "base")?;
    let first = ensure_issue_worktree(&work, "demo", &cfg, 1, "issue-1")?.worktree;
    let second = work.join("demo/issue-2");
    std::fs::create_dir(&second)?;
    std::fs::copy(first.join(".git"), second.join(".git"))?;
    let prepare = || ensure_issue_worktree(&work, "demo", &cfg, 2, "issue-2");
    assert!(prepare().is_err());
    assert_eq!(git(&first, &["branch", "--show-current"])?, "issue-1");
    std::fs::remove_file(second.join(".git"))?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(first.join(".git"), second.join(".git"))?;
        assert!(prepare().is_err());
        std::fs::remove_file(second.join(".git"))?;
    }
    git(&second, &["init", "-q"])?;
    assert!(prepare().is_err());
    assert!(second.join(".git").is_dir());
    assert!(!work.join("demo/recovered-2-1").exists());
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn git_repair_requires_a_lane_check_even_for_direct_manager_calls() -> Result<()> {
    use crate::drive::GitWorktreeManager;
    let (tmp, seed, work, cfg) = init_git_fixture("repair-manager")?;
    let head = push_change(&seed, "staging", "", "a.txt", "base")?;
    let manager = GitWorktreeManager { work_dir: work };
    let wt = manager.prepare("demo", &cfg, 1, "issue-1")?;
    std::fs::remove_file(wt.join(".git"))?;
    std::fs::write(wt.join("a.txt"), "still in use")?;
    assert!(manager.prepare("demo", &cfg, 1, "issue-1").is_err());
    assert!(manager.update("demo", &cfg, 1, "issue-1", &head).is_err());
    assert!(!wt.join(".git").exists());
    assert_eq!(std::fs::read_to_string(wt.join("a.txt"))?, "still in use");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn git_repair_holds_live_work_then_recovers_and_updates_the_pushed_head_once() -> Result<()> {
    use crate::drive::GitWorktreeManager;
    use crate::model::LaneInfo;
    let (tmp, seed, work, cfg) = init_git_fixture("repair-drive")?;
    let base = push_change(&seed, "staging", "", "base", "base")?;
    let head = push_change(&seed, "issue-1", &base, "change", "pr")?;
    let tip = push_change(&seed, "staging", &base, "base", "new base")?;
    let wt = work.join("demo/issue-1");
    let nested = wt.join("src");
    std::fs::create_dir_all(&nested)?;
    std::fs::write(nested.join("untracked"), "keep")?;
    let (svc, host, lanes) = demo_service_with(cfg, Arc::new(GitWorktreeManager { work_dir: work }))?;
    let issue = host.create_issue("Change", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    let pr = host.create_pr("Change", "Closes #1", "issue-1", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.head_sha.clone_from(&head);
        }
    })?;
    let lane = LaneInfo {
        name: "drv-demo-2-impl".into(),
        repo: Some("demo".into()),
        issue: Some(2),
        state: "working".into(),
        cwd: nested.to_string_lossy().into_owned(),
        ..LaneInfo::default()
    };
    lanes.with_state(|s| s.lanes.insert(lane.name.clone(), lane))?;
    svc.drive_now(Some("demo"), "test")?;
    assert!(!wt.join(".git").exists());
    lanes.with_state(|s| {
        s.lanes.clear();
        s.fail_list = true;
    })?;
    svc.drive_now(Some("demo"), "test")?;
    assert!(!wt.join(".git").exists());
    lanes.with_state(|s| s.fail_list = false)?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "pure-update"));
    let events = svc.recent_events(Some("demo"), 50)?;
    let mut repairs = events.iter().filter(|e| e.kind == "worktree-repaired");
    let event = repairs.next().ok_or_else(|| anyhow!("no repair logged"))?;
    assert_eq!(event.issue, Some(1));
    assert!(repairs.next().is_none());
    let saved = event
        .data
        .get("saved")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("no backup"))?;
    assert_eq!(std::fs::read_to_string(Path::new(saved).join("src/untracked"))?, "keep");
    git(&wt, &["merge-base", "--is-ancestor", &head, "HEAD"])?;
    git(&wt, &["merge-base", "--is-ancestor", &tip, "HEAD"])?;
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn bare_overlap_probe_checks_each_exact_head_without_touching_a_checkout_or_refs() -> Result<()> {
    let (tmp, seed, work, cfg) = init_git_fixture("overlap")?;
    let contents = "one\n2\n3\n4\n5\n6\n7\n8\n9\nten\n";
    push_change(&seed, "staging", "", "shared", contents)?;
    let earlier = push_change(&seed, "first", "staging", "shared", &contents.replace("one", "first"))?;
    let later = push_change(&seed, "second", "staging", "shared", &contents.replace("ten", "second"))?;
    let moved = push_change(&seed, "second", "", "shared", &contents.replace("one", "collision"))?;
    let wt = crate::drive::GitWorktreeManager { work_dir: work.clone() };
    assert!(!wt.heads_merge_cleanly("demo", &earlier, &later));
    let bare = crate::worktree::ensure_bare(&work, "demo", &cfg)?;
    let refs = git(&bare, &["show-ref"])?;
    let head = git(&seed, &["rev-parse", "HEAD"])?;
    std::fs::write(seed.join("shared"), "staged edit")?;
    git(&seed, &["add", "shared"])?;
    std::fs::write(seed.join("shared"), "unstaged edit")?;
    let index = git(&seed, &["write-tree"])?;
    assert!(wt.heads_merge_cleanly("demo", &earlier, &later));
    for unknown_or_conflict in [&moved[..], &sha('f'), "second", "HEAD", "--help"] {
        assert!(!wt.heads_merge_cleanly("demo", &earlier, unknown_or_conflict));
    }
    assert_eq!(git(&bare, &["show-ref"])?, refs);
    assert!(!bare.join("index").exists());
    assert_eq!(git(&seed, &["rev-parse", "HEAD"])?, head);
    assert_eq!(git(&seed, &["write-tree"])?, index);
    assert_eq!(std::fs::read_to_string(seed.join("shared"))?, "unstaged edit");
    drop(std::fs::remove_dir_all(tmp));
    Ok(())
}

#[test]
fn git_branch_facts_and_update_merge_against_a_real_repo() -> Result<()> {
    use crate::worktree::{branch_facts, ensure_issue_worktree, update_branch};
    let (tmp, seed, work, cfg) = init_git_fixture("git")?;
    let origin = tmp.join("origin.git");
    let base = push_change(&seed, "staging", "", "a.txt", "one\n")?;
    let clean = push_change(&seed, "drover/issue-1", &base, "b.txt", "pr one\n")?;
    let clash = push_change(&seed, "drover/issue-2", &base, "a.txt", "pr two\n")?;
    push_change(&seed, "staging", &base, "a.txt", "staging moved\n")?;

    let unknown = sha('d');
    let facts = branch_facts(&work, "demo", &cfg, &[clean.clone(), clash.clone(), unknown.clone()])?;
    let expect = |behind, files: &[&str]| {
        Some(BranchFacts {
            behind,
            files: strings(files),
        })
    };
    assert_eq!(facts.get(&clean).cloned(), expect(true, &["b.txt"]));
    assert_eq!(facts.get(&clash).cloned(), expect(true, &["a.txt"]));
    assert!(!facts.contains_key(&unknown));

    // Disjoint clean merge: pushed, keeps the PR head as a parent, reports no shared files, and is no longer behind.
    let wt1 = ensure_issue_worktree(&work, "demo", &cfg, 1, "drover/issue-1")?.worktree;
    let UpdateOutcome::Updated { head, files } = update_branch(&cfg, &wt1, "drover/issue-1", &clean)? else {
        return Err(anyhow!("expected a pushed merge"));
    };
    assert!(files.is_empty(), "{files:?}");
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/drover/issue-1"])?, head);
    git(&wt1, &["merge-base", "--is-ancestor", &clean, &head])?;
    let after = branch_facts(&work, "demo", &cfg, std::slice::from_ref(&head))?;
    assert_eq!(after.get(&head).cloned(), expect(false, &["b.txt"]));
    assert_eq!(
        update_branch(&cfg, &wt1, "drover/issue-1", &head)?,
        UpdateOutcome::UpToDate
    );

    // Conflicting merge: aborted, files named, worktree left clean, nothing pushed.
    let wt2 = ensure_issue_worktree(&work, "demo", &cfg, 2, "drover/issue-2")?.worktree;
    let got = update_branch(&cfg, &wt2, "drover/issue-2", &clash)?;
    assert_eq!(
        got,
        UpdateOutcome::Conflict {
            files: strings(&["a.txt"])
        }
    );
    assert_eq!(git(&wt2, &["status", "--porcelain"])?, "");
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/drover/issue-2"])?, clash);
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn git_update_merge_reports_shared_files_on_clean_three_way_merge() -> Result<()> {
    use crate::worktree::{ensure_issue_worktree, update_branch};
    let (tmp, seed, work, cfg) = init_git_fixture("shared")?;
    let base = push_change(&seed, "staging", "", "a.txt", "line1\nline2\nline3\nline4\nline5\n")?;
    let pr_head = push_change(
        &seed,
        "drover/issue-3",
        &base,
        "a.txt",
        "line1\nline2\nline3\nline4\npr three\n",
    )?;
    push_change(
        &seed,
        "staging",
        &base,
        "a.txt",
        "staging moved\nline2\nline3\nline4\nline5\n",
    )?;
    let wt = ensure_issue_worktree(&work, "demo", &cfg, 3, "drover/issue-3")?.worktree;
    let UpdateOutcome::Updated { files, .. } = update_branch(&cfg, &wt, "drover/issue-3", &pr_head)? else {
        return Err(anyhow!("expected a clean 3-way merge"));
    };
    assert_eq!(files, strings(&["a.txt"]));
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

/// Point `repo`'s `core.excludesFile` at an empty file inside `tmp` so the host's global gitignore
/// cannot mask missing `info/exclude` entries or prevent committing test fixtures at excluded paths.
fn isolate_global_excludes(tmp: &Path, repo: &Path) -> Result<()> {
    let empty = tmp.join("empty-global-ignore");
    std::fs::write(&empty, "")?;
    git(repo, &["config", "core.excludesFile", &empty.to_string_lossy()])?;
    Ok(())
}

#[test]
fn untracked_antigravity_skill_does_not_mark_worktree_dirty_or_block_update_branch() -> Result<()> {
    use crate::worktree::{ensure_issue_worktree, is_dirty, update_branch};
    let (tmp, seed, work, cfg) = init_git_fixture("antigravity-untracked")?;
    let origin = tmp.join("origin.git");
    let base = push_change(&seed, "staging", "", "a.txt", "one\n")?;
    let pr_head = push_change(&seed, "drover/issue-102", &base, "b.txt", "pr\n")?;
    push_change(&seed, "staging", &base, "a.txt", "two\n")?;

    let paths = ensure_issue_worktree(&work, "demo", &cfg, 102, "drover/issue-102")?;
    isolate_global_excludes(&tmp, &paths.worktree)?;

    // Drop the untracked harness file `antigravity-acp` writes into every lane worktree's CWD.
    let skill = paths.worktree.join("skills/system/run-workflow/SKILL.md");
    if let Some(parent) = skill.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&skill, "# run-workflow\n")?;

    assert!(
        !is_dirty(&cfg, &paths.worktree)?,
        "untracked skill file must be ignored"
    );
    let UpdateOutcome::Updated { head, files } = update_branch(&cfg, &paths.worktree, "drover/issue-102", &pr_head)?
    else {
        return Err(anyhow!("expected clean update_branch with untracked skill file"));
    };
    assert!(files.is_empty(), "{files:?}");
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/drover/issue-102"])?, head);

    // Existing worktree upgrade path: even if `bare/info/exclude` lacked the entry previously,
    // `ensure_issue_worktree` populates it before checking cleanliness and advances the worktree.
    std::fs::write(paths.bare.join("info/exclude"), "")?;
    assert!(
        is_dirty(&cfg, &paths.worktree)?,
        "without info/exclude the untracked skill file would mark the worktree dirty"
    );
    git(&seed, &["fetch", "-q", "origin"])?;
    let next_head = push_change(&seed, "drover/issue-102", &head, "c.txt", "more\n")?;
    let refreshed = ensure_issue_worktree(&work, "demo", &cfg, 102, "drover/issue-102")?;
    assert!(!is_dirty(&cfg, &refreshed.worktree)?);
    assert_eq!(git(&refreshed.worktree, &["rev-parse", "HEAD"])?, next_head);

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn tracked_antigravity_skill_path_remains_affected_by_dirty_check_and_update_branch() -> Result<()> {
    use crate::worktree::{ensure_issue_worktree, is_dirty, update_branch};
    let (tmp, seed, work, cfg) = init_git_fixture("antigravity-tracked")?;
    isolate_global_excludes(&tmp, &seed)?;

    let skill_rel = "skills/system/run-workflow/SKILL.md";
    let base = push_change(&seed, "staging", "", skill_rel, "tracked v1\n")?;
    let pr_head = push_change(&seed, "drover/issue-103", &base, "feature.txt", "feat\n")?;
    push_change(&seed, "staging", &base, "other.txt", "upstream\n")?;

    let paths = ensure_issue_worktree(&work, "demo", &cfg, 103, "drover/issue-103")?;
    isolate_global_excludes(&tmp, &paths.worktree)?;

    assert!(!is_dirty(&cfg, &paths.worktree)?);

    // Modifying a tracked file at the excluded path must still mark the worktree dirty and stop update_branch.
    std::fs::write(paths.worktree.join(skill_rel), "tracked local edit\n")?;
    assert!(is_dirty(&cfg, &paths.worktree)?);
    let err = update_branch(&cfg, &paths.worktree, "drover/issue-103", &pr_head)
        .err()
        .ok_or_else(|| anyhow!("expected update_branch to reject dirty tracked skill file"))?;
    assert!(err.to_string().contains("uncommitted changes"), "{err}");

    // Reverting the tracked edit restores cleanliness so update_branch succeeds.
    git(&paths.worktree, &["checkout", "--", skill_rel])?;
    assert!(!is_dirty(&cfg, &paths.worktree)?);
    let UpdateOutcome::Updated { files, .. } = update_branch(&cfg, &paths.worktree, "drover/issue-103", &pr_head)?
    else {
        return Err(anyhow!(
            "expected update_branch to succeed after reverting tracked edit"
        ));
    };
    assert!(files.is_empty(), "{files:?}");

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn git_worktree_manager_prepare_job_branch_facts_and_run_checks() -> Result<()> {
    use crate::drive::GitWorktreeManager;
    let (tmp, seed, work, cfg) = init_git_fixture("gwm-methods")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let head = push_change(&seed, "drover/issue-7", &base, "feat.txt", "feat\n")?;
    push_change(&seed, "staging", &base, "upstream.txt", "ahead\n")?;

    let wm = GitWorktreeManager { work_dir: work.clone() };
    let wt = wm.prepare("demo", &cfg, 7, "drover/issue-7")?;
    assert_eq!(wt, work.join("demo/issue-7"));
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, head);

    let job_wt = wm.prepare_job("demo", &cfg, "audit")?;
    assert_eq!(job_wt, work.join("demo/job-audit"));
    assert!(job_wt.join("upstream.txt").exists());

    let facts = wm.branch_facts("demo", &cfg, std::slice::from_ref(&head))?;
    let f = facts
        .get(&head)
        .ok_or_else(|| anyhow!("missing branch facts for {head}"))?;
    assert!(f.behind, "branch must be behind updated staging: {f:?}");
    assert_eq!(f.files, vec!["feat.txt".to_string()]);

    let env = BTreeMap::new();
    let (ok, out) = wm.run_checks(&wt, "printf 'gwm-pass-token'", &env)?;
    assert!(ok, "{out}");
    assert!(out.contains("gwm-pass-token"), "{out}");
    let (ok_fail, out_fail) = wm.run_checks(&wt, "printf 'gwm-fail-token' >&2; exit 1", &env)?;
    assert!(!ok_fail, "{out_fail}");
    assert!(out_fail.contains("gwm-fail-token"), "{out_fail}");

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn bug_154_damaged_worktree_recovery_requires_idleness_and_preserves_work() -> Result<()> {
    use crate::drive::GitWorktreeManager;
    use crate::model::LaneInfo;
    use crate::shed::FakeLaneRunner;

    let (tmp, seed, work, cfg) = init_git_fixture("bug-154")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let head = push_change(&seed, "drover/issue-154", &base, "a.txt", "pushed\n")?;
    let wm = GitWorktreeManager { work_dir: work.clone() };
    let wt = wm.prepare("demo", &cfg, 154, "drover/issue-154")?;

    // Corrupt `.git` with unsaved dirty work: bare `prepare` (no live lane check) MUST refuse.
    std::fs::write(wt.join("a.txt"), "unsaved-local")?;
    std::fs::remove_file(wt.join(".git"))?;
    assert!(wm.prepare("demo", &cfg, 154, "drover/issue-154").is_err());

    // Active lane on same issue or inside worktree MUST refuse repair.
    let lanes = FakeLaneRunner::new();
    lanes.with_state(|s| {
        s.lanes.insert(
            "drv-demo-154-impl".into(),
            LaneInfo {
                name: "drv-demo-154-impl".into(),
                repo: Some("demo".into()),
                issue: Some(154),
                cwd: wt.display().to_string(),
                state: "working".into(),
                ..LaneInfo::default()
            },
        );
    })?;
    assert!(wm
        .prepare_for_lane("demo", &cfg, 154, "drover/issue-154", &lanes)
        .is_err());

    // Once idle (reapable), every corruption shape recovers cleanly and preserves the dirty checkout.
    lanes.with_state(|s| {
        if let Some(l) = s.lanes.get_mut("drv-demo-154-impl") {
            l.state = "done".into();
        }
    })?;
    for broken in [None, Some("gitdir: ../missing\n"), Some("not-a-gitdir\n")] {
        if let Some(content) = broken {
            std::fs::write(wt.join(".git"), content)?;
        }
        let (repaired, saved) = wm.prepare_for_lane("demo", &cfg, 154, "drover/issue-154", &lanes)?;
        assert_eq!(repaired, wt);
        assert!(saved.is_some(), "expected saved recovery dir for {broken:?}");
        assert_eq!(git(&repaired, &["rev-parse", "HEAD"])?, head);
    }
    assert_eq!(
        std::fs::read_to_string(work.join("demo/recovered-154-1/checkout/a.txt"))?,
        "unsaved-local"
    );

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn git_worktree_manager_paths_lab_remote_head_and_delete_branch() -> Result<()> {
    use crate::drive::GitWorktreeManager;
    use std::collections::BTreeSet;

    let (tmp, seed, work, cfg) = init_git_fixture("gwm-extra")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let head = push_change(&seed, "drover/issue-9", &base, "b.txt", "feat\n")?;
    let wm = GitWorktreeManager { work_dir: work.clone() };
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;

    assert_eq!(wm.issue_worktree("demo", &cfg, 9), Some(work.join("demo/issue-9")));
    assert!(wm.ratchet_lab(&cfg, &wt, BTreeSet::new()).is_some());
    assert_eq!(wm.remote_head("demo", &cfg, "drover/issue-9")?, Some(head));
    assert_eq!(wm.remote_head("demo", &cfg, "drover/missing-branch")?, None);

    wm.delete_branch("demo", &cfg, "drover/issue-9")?;
    assert_eq!(wm.remote_head("demo", &cfg, "drover/issue-9")?, None);

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}
