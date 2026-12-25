use super::{acted, demo_service_with, finish, green_pr, sample_entry, set_pr_head};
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

mod resolve;

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

fn updated_to(head: &str, files: &[&str]) -> UpdateOutcome {
    UpdateOutcome::Updated {
        head: head.into(),
        files: strings(files),
        rebuilt: Vec::new(),
    }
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
    assert_eq!(find_overlap(&early, &entries, &files, &none), None);
    let disjoint = touched(&[(5, &["src/a.rs"]), (2, &["src/z.rs"])]);
    assert_eq!(find_overlap(&me, &entries, &disjoint, &none), None);
    assert_eq!(
        find_overlap(&me, &entries, &touched(&[(2, &["src/a.rs"])]), &none),
        None
    );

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
    for until in [i64::MAX, 1] {
        let mut claimed = early.clone();
        claimed.claimed_by = Some("t3-code".into());
        claimed.claimed_until = Some(until);
        assert_eq!(
            find_overlap(&me, &[me.clone(), claimed], &files, &none),
            None,
            "{until}"
        );
    }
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
                review_first: false,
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
    for checks in [CheckState::None, CheckState::Pass] {
        let case = Case {
            checks,
            behind: true,
            ..Case::new('a')
        };
        assert_eq!(case.decide(), update, "{checks:?}");
    }
    let fresh = Case {
        checks: CheckState::None,
        ..Case::new('a')
    };
    assert!(matches!(fresh.decide(), FlowAction::RunChecks { .. }));
    assert!(matches!(Case::new('a').decide(), FlowAction::SpawnReview { .. }));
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
    let done = Case {
        behind: true,
        ..Case::new('a')
    }
    .reviewed(true);
    assert!(matches!(done.decide(), FlowAction::Merge { .. }));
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
        extra: Vec::new(),
    });
    let FlowAction::SpawnFix { reason, next_round, .. } = case.decide() else {
        return Err(anyhow!("expected fix"));
    };
    assert_eq!(next_round, 1);
    assert_eq!(reason, "merging origin/staging conflicts in src/a.rs, Cargo.lock");
    if let Some(conflict) = case.entry.workflow.update_conflict.as_mut() {
        conflict.extra = (1..=14).map(|n| format!("x{n}")).collect();
    }
    let FlowAction::SpawnFix { reason, .. } = case.decide() else {
        return Err(anyhow!("expected fix"));
    };
    assert!(
        reason.contains("outside the conflict: x1, ") && reason.ends_with("x12 and 2 more"),
        "{reason}"
    );
    case.entry.round = 3;
    assert!(matches!(case.decide(), FlowAction::EscalateAsk { .. }));
    let mut moved = Case::new('b');
    moved.entry.workflow.update_conflict = case.entry.workflow.update_conflict.clone();
    assert!(matches!(moved.decide(), FlowAction::SpawnReview { .. }));
    Ok(())
}

#[test]
fn verify_runs_at_the_reviewed_head_without_an_update() -> Result<()> {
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

    let new_head = sha('e');
    wt.set_behind(&pr.head_sha, true)?;
    wt.set_outcome(updated_to(&new_head, &["src/lib.rs"]))?;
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

    set_pr_head(&host, pr.number, &new_head)?;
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
        refused: None,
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

#[test]
fn conflict_repair_stalls_reach_the_limit_across_later_drive_ticks() -> Result<()> {
    const FIX: &str = "drv-demo-1-fix";
    let wt = Arc::new(ScriptedWorktree::default());
    let cfg = RepoConfig {
        max_rounds: 2,
        ..RepoConfig::default()
    };
    let (svc, host, lanes) = demo_service_with(cfg, wt.clone())?;
    let tick = || svc.drive_now(Some("demo"), "test");
    let issue = host.create_issue("Conflicting", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    tick()?;
    let pr = host.create_pr("Add widget", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    wt.set_behind(&pr.head_sha, true)?;
    wt.set_outcome(UpdateOutcome::Conflict {
        files: strings(&["src/lib.rs"]),
        refused: None,
    })?;
    assert!(acted(&tick()?, "update-conflict"));
    for attempt in 1..=2 {
        let start = tick()?;
        assert!(acted(&start, "spawned fix"), "{start:?}");
        tick()?;
        svc.with_store_ro(|s| s.lane_watch_backdate(FIX, 1300))??;
        let nudge = tick()?;
        assert!(acted(&nudge, "nudged"), "{nudge:?}");
        svc.with_store_ro(|s| s.lane_watch_backdate(FIX, 1300))??;
        let stopped = tick()?;
        assert!(
            acted(&stopped, &format!("closed for respawn {attempt}/2")),
            "{stopped:?}"
        );
        assert!(acted(&stopped, "update-conflict"), "{stopped:?}");
        assert!(!acted(&stopped, "spawned fix"), "{stopped:?}");
    }
    let limited = tick()?;
    assert!(acted(&limited, "escalated ask"), "{limited:?}");
    assert!(!acted(&limited, "spawned fix"));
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
fn bug_333_a_claimed_pr_never_holds_the_review_of_a_later_one() -> Result<()> {
    for expired in [false, true] {
        let wt = Arc::new(ScriptedWorktree::default());
        let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt.clone())?;
        seed_shared_file(&svc, &host, &lanes, &wt)?;
        svc.drive_now(Some("demo"), "test")?;
        svc.queue_claim("demo", 1, "t3-code", None, true, "test")?;
        if expired {
            super::claims::expire(&svc, 1)?;
        }
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "spawned review lane drv-demo-2-review"), "{expired}");
        assert!(!acted(&reports, "drv-demo-1-review"), "{expired}");
        let held = super::claims::entry(&svc, 1)?;
        assert_eq!(held.claimed_by.as_deref(), Some("t3-code"), "{expired}");
    }
    Ok(())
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
    wt.set_outcome(updated_to(&updated, &[]))?;
    wt.compatible
        .lock()
        .map_err(|_| anyhow!("poisoned"))?
        .insert((first.head_sha, second.head_sha.clone()));
    let tick = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&tick, "pure-update"));
    assert!(!acted(&tick, "drv-demo-2-review"));
    assert!(wt.probes.lock().map_err(|_| anyhow!("poisoned"))?.is_empty());
    set_pr_head(&host, first.number, &updated)?;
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

pub(super) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    git_env(dir, args, &[])
}

fn git_env(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String> {
    let out = std::process::Command::new("git")
        .envs(envs.iter().copied())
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

pub(super) fn push_change(seed: &Path, branch: &str, from: &str, file: &str, content: &str) -> Result<String> {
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

pub(super) fn init_git_fixture(tag: &str) -> Result<(PathBuf, PathBuf, PathBuf, RepoConfig)> {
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

fn last_prompt(lanes: &crate::shed::FakeLaneRunner) -> Result<String> {
    lanes.with_state(|s| s.spawned.last().map_or_default(|lane| lane.prompt.clone()))
}

fn interrupt_fix(tag: &str) -> Result<Interrupted> {
    interrupt_fix_in(tag, &["file"], |_| {})
}

fn interrupt_fix_in(tag: &str, files: &[&str], tune: impl FnOnce(&mut RepoConfig)) -> Result<Interrupted> {
    use crate::drive::GitWorktreeManager;
    let (tmp, seed, work, mut cfg) = init_git_fixture(tag)?;
    tune(&mut cfg);
    let mut base = push_change(&seed, "staging", "", "crew", "pub mod b;\npub mod a;\n")?;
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
    set_pr_head(&host, pr.number, &head)?;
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
    let prompt = last_prompt(&lanes)?;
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
    running_editor(&lanes, &wt)?;
    assert!(acted(&tick()?, "update-failed"));
    assert!(resume(true).is_err());
    lanes.with_state(|s| s.lanes.clear())?;
    let other = wt.join("unrelated");
    std::fs::write(&other, "keep me")?;
    assert_eq!(resume(false)?.extra, ["unrelated"]);
    assert_eq!(std::fs::read_to_string(&other)?, "keep me");
    git(&wt, &["add", "unrelated"])?;
    assert_eq!(resume(false)?.extra, ["unrelated"]);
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
    let prompt = last_prompt(&lanes)?;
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
    set_pr_head(&host, pr.number, &head)?;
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

    let wt1 = ensure_issue_worktree(&work, "demo", &cfg, 1, "drover/issue-1")?.worktree;
    let UpdateOutcome::Updated { head, files, .. } = update_branch(&cfg, &wt1, "drover/issue-1", &clean)? else {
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

    let wt2 = ensure_issue_worktree(&work, "demo", &cfg, 2, "drover/issue-2")?.worktree;
    let got = update_branch(&cfg, &wt2, "drover/issue-2", &clash)?;
    assert_eq!(
        got,
        UpdateOutcome::Conflict {
            files: strings(&["a.txt"]),
            refused: None,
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

    let skill = paths.worktree.join("skills/system/run-workflow/SKILL.md");
    if let Some(parent) = skill.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&skill, "# run-workflow\n")?;

    assert!(
        !is_dirty(&cfg, &paths.worktree)?,
        "untracked skill file must be ignored"
    );
    let UpdateOutcome::Updated { head, files, .. } =
        update_branch(&cfg, &paths.worktree, "drover/issue-102", &pr_head)?
    else {
        return Err(anyhow!("expected clean update_branch with untracked skill file"));
    };
    assert!(files.is_empty(), "{files:?}");
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/drover/issue-102"])?, head);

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

    std::fs::write(paths.worktree.join(skill_rel), "tracked local edit\n")?;
    assert!(is_dirty(&cfg, &paths.worktree)?);
    let err = update_branch(&cfg, &paths.worktree, "drover/issue-103", &pr_head)
        .err()
        .ok_or_else(|| anyhow!("expected update_branch to reject dirty tracked skill file"))?;
    assert!(err.to_string().contains("uncommitted changes"), "{err}");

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

    std::fs::write(wt.join("a.txt"), "unsaved-local")?;
    std::fs::remove_file(wt.join(".git"))?;
    assert!(wm.prepare("demo", &cfg, 154, "drover/issue-154").is_err());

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

#[test]
fn protected_branches_are_never_updated_or_deleted() -> Result<()> {
    use crate::drive::GitWorktreeManager;
    use crate::worktree::update_branch;

    let (tmp, seed, work, cfg) = init_git_fixture("protected")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let wm = GitWorktreeManager { work_dir: work.clone() };
    for branch in ["main", "master", "promote/abc"] {
        push_change(&seed, branch, &base, "old.txt", branch)?;
    }
    push_change(&seed, "staging", &base, "new.txt", "unreviewed\n")?;
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;
    for branch in ["main", "master", "promote/abc", "staging"] {
        let before = wm
            .remote_head("demo", &cfg, branch)?
            .ok_or_else(|| anyhow!("missing {branch}"))?;
        let updated = update_branch(&cfg, &wt, branch, &before).err();
        assert!(updated.is_some_and(|e| e.to_string().contains("refused")), "{branch}");
        let deleted = wm.delete_branch("demo", &cfg, branch).err();
        assert!(deleted.is_some_and(|e| e.to_string().contains("refused")), "{branch}");
        assert_eq!(wm.remote_head("demo", &cfg, branch)?, Some(before), "{branch}");
    }
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

fn ended_dirty_fix(tag: &str) -> Result<Interrupted> {
    ended_dirty_fix_in(tag, |_| {})
}

fn ended_dirty_fix_in(tag: &str, tune: impl FnOnce(&mut RepoConfig)) -> Result<Interrupted> {
    let state = interrupt_fix_in(tag, &["file"], tune)?;
    git(&state.wt, &["merge", "--abort"])?;
    std::fs::write(state.wt.join("file"), "partially fixed")?;
    git(&state.wt, &["add", "file"])?;
    std::fs::write(state.wt.join("file"), "additional edits")?;
    std::fs::write(state.wt.join("notes"), "untracked")?;
    state.svc.with_store(|store| {
        let mut entry = store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("fixture missing"))?;
        crate::model::notes::record_findings(&mut entry, Some(&state.head), "the parser needs a bounds check");
        store.queue_upsert(&entry)
    })?;
    Ok(state)
}

#[test]
fn ended_fix_returns_local_edits_and_findings_to_a_registered_fix_lane() -> Result<()> {
    let Interrupted {
        tmp,
        wt,
        head,
        svc,
        lanes,
        ..
    } = ended_dirty_fix("dirty-fix")?;
    let index = git(&wt, &["ls-files", "--stage"])?;
    let tick = || svc.drive_now(Some("demo"), "test");
    let reports = tick()?;
    assert!(acted(&reports, "spawned fix round 2"), "{reports:?}");
    let prompt = last_prompt(&lanes)?;
    assert!(
        prompt.contains("the parser needs a bounds check") && prompt.contains("Preserve all existing edits"),
        "{prompt}"
    );
    assert!(
        prompt.contains("origin/staging") && prompt.contains("conflicts: file"),
        "{prompt}"
    );
    assert!(!acted(&tick()?, "spawned fix"));
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, head);
    assert_eq!(git(&wt, &["ls-files", "--stage"])?, index);
    assert_eq!(std::fs::read_to_string(wt.join("file"))?, "additional edits");
    assert_eq!(std::fs::read_to_string(wt.join("notes"))?, "untracked");
    let entries = svc.queue_list(Some("demo"), false)?;
    let entry = entries.first().ok_or_else(|| anyhow!("missing entry"))?;
    assert_eq!(entry.stage, IssueStage::Fix);
    assert!(entry.failed_heads.contains(&head) && entry.last_verdict.is_none() && entry.workflow.verify.is_none());
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn dirty_update_waits_once_for_a_live_owner_and_rechecks_changed_heads() -> Result<()> {
    let Interrupted {
        tmp,
        wt,
        head,
        tip,
        svc,
        host,
        lanes,
    } = ended_dirty_fix("dirty-busy")?;
    let other = crate::model::LaneInfo {
        name: "another".into(),
        state: "running".into(),
        cwd: wt.display().to_string(),
        ..Default::default()
    };
    lanes.with_state(|s| s.lanes.insert(other.name.clone(), other))?;
    let tick = || svc.drive_now(Some("demo"), "test");
    let blocked = || {
        svc.with_store(|store| {
            store.list_events(
                Some("demo"),
                None,
                &["update-blocked".into(), "update-failed".into()],
                20,
            )
        })
    };
    for _ in 0..3 {
        let reports = tick()?;
        assert!(
            !acted(&reports, "spawned fix") && !acted(&reports, "update-failed"),
            "{reports:?}"
        );
    }
    let events = blocked()?;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].kind, "update-blocked");
    assert!(events[0].data.to_string().contains("checkout in use"));
    lanes.with_state(|s| s.lanes.remove("another"))?;
    let set = |value: &str| {
        host.with_state(|s| {
            for pr in s.prs.values_mut() {
                pr.head_sha = value.to_string();
            }
        })
    };
    set(&tip)?;
    assert!(!acted(&tick()?, "spawned fix"));
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, head);
    assert_eq!(std::fs::read_to_string(wt.join("notes"))?, "untracked");
    set(&head)?;
    assert!(acted(&tick()?, "spawned fix round 2"));
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn unverified_local_changes_wait_until_clean_then_follow_normal_update() -> Result<()> {
    let Interrupted { tmp, wt, svc, .. } = ended_dirty_fix("dirty-clean")?;
    svc.with_store(|s| {
        s.append_event("demo", Some(1), "queued", "test", &serde_json::json!({}))?;
        Ok(())
    })?;
    let tick = || svc.drive_now(Some("demo"), "test");
    for _ in 0..2 {
        let reports = tick()?;
        assert!(
            !acted(&reports, "spawned fix") && !acted(&reports, "update-failed"),
            "{reports:?}"
        );
    }
    assert_eq!(std::fs::read_to_string(wt.join("notes"))?, "untracked");
    git(&wt, &["restore", "--staged", "--worktree", "file"])?;
    std::fs::remove_file(wt.join("notes"))?;
    let reports = tick()?;
    assert!(acted(&reports, "update-conflict"), "{reports:?}");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn owner_granted_dirty_retry_still_waits_for_a_live_checkout_owner() -> Result<()> {
    use crate::model::REBASE_ROUND_OPTION;
    let Interrupted {
        tmp,
        wt,
        svc,
        host,
        lanes,
        ..
    } = ended_dirty_fix_in("dirty-granted", |cfg| cfg.max_rounds = 1)?;
    let tick = || svc.drive_now(Some("demo"), "test");
    assert!(!acted(&tick()?, "spawned fix"));
    let asks = svc.list_asks(Some("demo"), true)?;
    let ask = asks.first().ok_or_else(|| anyhow!("missing escalation"))?;
    svc.answer_ask(&ask.id, REBASE_ROUND_OPTION, "owner")?;
    let entries = svc.queue_list(Some("demo"), false)?;
    assert_eq!(entries.first().map(|e| e.stage), Some(IssueStage::Queued));
    host.with_state(|s| s.prs.values_mut().for_each(|p| p.mergeable = false))?;
    let other = crate::model::LaneInfo {
        name: "another".into(),
        state: "running".into(),
        cwd: wt.display().to_string(),
        ..Default::default()
    };
    lanes.with_state(|s| s.lanes.insert(other.name.clone(), other))?;
    let reports = tick()?;
    assert!(!acted(&reports, "spawned fix"), "{reports:?}");
    assert_eq!(std::fs::read_to_string(wt.join("notes"))?, "untracked");
    lanes.with_state(|s| s.lanes.remove("another"))?;
    let reports = tick()?;
    assert!(acted(&reports, "spawned fix round 1"), "{reports:?}");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn dirty_checkout_that_cannot_be_inspected_never_gets_a_fix() -> Result<()> {
    let Interrupted { tmp, wt, svc, host, .. } = ended_dirty_fix("dirty-unreadable")?;
    host.with_state(|s| s.prs.values_mut().for_each(|p| p.mergeable = false))?;
    let index = wt.join(git(&wt, &["rev-parse", "--git-path", "index"])?.trim());
    let saved = std::fs::read(&index)?;
    std::fs::write(&index, "bad")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&reports, "spawned fix"), "{reports:?}");
    let waiting = waiting(&svc)?;
    assert!(waiting.starts_with("update blocked by local edits"), "{waiting}");
    std::fs::write(&index, saved)?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spawned fix round 2"), "{reports:?}");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

fn running_editor(lanes: &crate::shed::FakeLaneRunner, wt: &Path) -> Result<()> {
    let owner = crate::model::LaneInfo {
        name: "editor".into(),
        state: "running".into(),
        cwd: wt.display().to_string(),
        ..Default::default()
    };
    lanes.with_state(|s| s.lanes.insert(owner.name.clone(), owner))?;
    Ok(())
}

#[test]
fn committed_local_edits_survive_whether_the_editor_stays_leaves_or_mergeability_changes() -> Result<()> {
    for (tag, release, unmergeable) in [
        ("kept-active", false, false),
        ("kept-released", true, false),
        ("kept-unmergeable", true, true),
    ] {
        let Interrupted {
            tmp,
            wt,
            svc,
            host,
            lanes,
            ..
        } = ended_dirty_fix(tag)?;
        running_editor(&lanes, &wt)?;
        let tick = || svc.drive_now(Some("demo"), "test");
        assert!(!acted(&tick()?, "spawned fix"), "{tag}");
        git(&wt, &["add", "file", "notes"])?;
        let later = format!("@{} +0000", crate::db::Store::now_ts() + 3600);
        git_env(
            &wt,
            &["commit", "-q", "-m", "save staged work"],
            &[("GIT_COMMITTER_DATE", &later)],
        )?;
        let local = git(&wt, &["rev-parse", "HEAD"])?;
        if release {
            lanes.with_state(|s| s.lanes.remove("editor"))?;
        }
        if unmergeable {
            host.with_state(|s| s.prs.values_mut().for_each(|p| p.mergeable = false))?;
        }
        for _ in 0..2 {
            let reports = tick()?;
            assert!(!acted(&reports, "spawned fix"), "{tag} {reports:?}");
        }
        assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, local, "{tag}");
        assert_ne!(git(&wt, &["rev-parse", "refs/remotes/origin/issue-1"])?, local, "{tag}");
        assert_eq!(std::fs::read_to_string(wt.join("notes"))?, "untracked", "{tag}");
        let waiting = waiting(&svc)?;
        assert!(
            waiting.contains(if release {
                "local commits are not on the published head"
            } else {
                "checkout in use by editor"
            }),
            "{tag} {waiting}"
        );
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}

fn waiting(svc: &crate::DroverService) -> Result<String> {
    let entries = svc.queue_list(Some("demo"), false)?;
    Ok(entries.first().and_then(|e| e.waiting.clone()).unwrap_or_default())
}

#[test]
fn bug_290_clean_unpushed_commits_get_a_bounded_number_of_publish_lanes() -> Result<()> {
    let Interrupted {
        tmp, wt, svc, lanes, ..
    } = ended_dirty_fix_in("publish", |cfg| cfg.max_rounds = 9)?;
    git(&wt, &["add", "file", "notes"])?;
    git(&wt, &["commit", "-q", "-m", "finished but not pushed"])?;
    let local = git(&wt, &["rev-parse", "HEAD"])?;
    let tick = || svc.drive_now(Some("demo"), "test");
    for round in 2..5 {
        let reports = tick()?;
        assert!(acted(&reports, &format!("spawned fix round {round}")), "{reports:?}");
        let prompt = last_prompt(&lanes)?;
        assert!(
            prompt.contains("Publish the unpushed commits in place.") && prompt.contains("Never reset"),
            "{prompt}"
        );
        finish(&lanes, "drv-demo-1-fix", "still waiting for checks")?;
    }
    for _ in 0..2 {
        let reports = tick()?;
        assert!(!acted(&reports, "spawned fix"), "{reports:?}");
    }
    let reason = waiting(&svc)?;
    assert!(
        reason.starts_with("update blocked by local edits") && reason.contains("after 3 lanes"),
        "{reason}"
    );
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, local);
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn bug_290_dirty_or_diverged_unpushed_commits_wait_for_a_person() -> Result<()> {
    for (tag, diverge, expected) in [
        ("publish-dirty", false, "checkout or published head changed"),
        ("publish-diverged", true, "diverged from the PR head"),
    ] {
        let Interrupted { tmp, wt, svc, .. } = ended_dirty_fix(tag)?;
        git(&wt, &["add", "file", "notes"])?;
        if diverge {
            git(&wt, &["commit", "-q", "--amend", "-m", "rewritten"])?;
        } else {
            git(&wt, &["commit", "-q", "-m", "local work"])?;
            std::fs::write(wt.join("notes"), "more edits")?;
        }
        let state = || -> Result<[String; 2]> {
            Ok([git(&wt, &["rev-parse", "HEAD"])?, git(&wt, &["status", "--porcelain"])?])
        };
        let before = state()?;
        for _ in 0..2 {
            let reports = svc.drive_now(Some("demo"), "test")?;
            assert!(!acted(&reports, "spawned fix"), "{tag} {reports:?}");
        }
        assert_eq!(state()?, before, "{tag}");
        let reason = waiting(&svc)?;
        assert!(reason.contains(expected), "{tag} {reason}");
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}

#[test]
fn bug_290_impl_lane_that_opened_a_pr_gets_its_later_commits_published() -> Result<()> {
    use crate::drive::GitWorktreeManager;
    let (tmp, seed, work, cfg) = init_git_fixture("publish-impl")?;
    push_change(&seed, "staging", "", "file", "base")?;
    let wt = work.join("demo/issue-1");
    let (svc, host, lanes) = demo_service_with(cfg, Arc::new(GitWorktreeManager { work_dir: work }))?;
    let issue = host.create_issue("Build", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    let tick = || svc.drive_now(Some("demo"), "test");
    assert!(acted(&tick()?, "spawned impl lane"));
    let prompt = last_prompt(&lanes)?;
    assert!(prompt.contains("wait for every check in the foreground"), "{prompt}");
    git(&wt, &["commit", "-q", "--allow-empty", "-m", "pushed"])?;
    git(&wt, &["push", "-q", "origin", "HEAD:refs/heads/drover/issue-1"])?;
    let head = git(&wt, &["rev-parse", "HEAD"])?;
    git(
        &wt,
        &["update-ref", "refs/remotes/origin/drover/issue-1", head.as_str()],
    )?;
    let pr = host.create_pr("Build", "Closes #1", "drover/issue-1", "staging")?;
    set_pr_head(&host, pr.number, &head)?;
    git(&wt, &["commit", "-q", "--allow-empty", "-m", "not pushed"])?;
    let local = git(&wt, &["rev-parse", "HEAD"])?;
    finish(&lanes, "drv-demo-1-impl", "I'll push once the gates are green")?;
    let reports = tick()?;
    assert!(acted(&reports, "spawned fix round 1"), "{reports:?}");
    assert!(waiting(&svc)?.starts_with("Publish the unpushed commits in place."));
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, local);
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn dirty_checking_entry_never_gets_a_fix_when_mergeability_changes_under_an_editor() -> Result<()> {
    let Interrupted {
        tmp,
        wt,
        svc,
        host,
        lanes,
        ..
    } = ended_dirty_fix("dirty-checking")?;
    running_editor(&lanes, &wt)?;
    svc.with_store(|s| {
        let mut entry = s.queue_get("demo", 1)?.ok_or_else(|| anyhow!("fixture missing"))?;
        entry.stage = IssueStage::Checking;
        s.queue_upsert(&entry)
    })?;
    let tick = || svc.drive_now(Some("demo"), "test");
    assert!(!acted(&tick()?, "spawned fix"));
    let index = git(&wt, &["ls-files", "--stage"])?;
    host.with_state(|s| s.prs.values_mut().for_each(|p| p.mergeable = false))?;
    let reports = tick()?;
    assert!(!acted(&reports, "spawned fix"), "{reports:?}");
    assert_eq!(git(&wt, &["ls-files", "--stage"])?, index);
    assert_eq!(std::fs::read_to_string(wt.join("notes"))?, "untracked");
    let waiting = waiting(&svc)?;
    assert!(waiting.starts_with("update blocked by local edits"), "{waiting}");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn checkout_preparation_fast_forwards_an_ancestor_tip_but_keeps_unpushed_commits() -> Result<()> {
    use crate::drive::GitWorktreeManager;
    use crate::worktree::unpushed_commits;
    let (tmp, seed, work, cfg) = init_git_fixture("unpushed-tip")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let first = push_change(&seed, "drover/issue-9", &base, "b.txt", "one\n")?;
    let wm = GitWorktreeManager { work_dir: work.clone() };
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;
    assert!(!unpushed_commits(&cfg, &wt, "drover/issue-9")?);
    assert!(!unpushed_commits(&cfg, &wt, "drover/missing")?);
    let second = push_change(&seed, "drover/issue-9", "", "b.txt", "two\n")?;
    assert_ne!(first, second);
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, second);
    std::fs::write(wt.join("c.txt"), "local\n")?;
    git(&wt, &["add", "c.txt"])?;
    git(&wt, &["commit", "-q", "-m", "local work"])?;
    let local = git(&wt, &["rev-parse", "HEAD"])?;
    push_change(&seed, "drover/issue-9", "", "b.txt", "three\n")?;
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;
    assert!(unpushed_commits(&cfg, &wt, "drover/issue-9")?);
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, local);
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn live_editor_keeps_a_briefly_clean_checkout_or_a_detached_local_commit() -> Result<()> {
    for (tag, detached) in [("guard-clean", false), ("guard-detached", true)] {
        let Interrupted {
            tmp, wt, svc, lanes, ..
        } = ended_dirty_fix(tag)?;
        running_editor(&lanes, &wt)?;
        let tick = || svc.drive_now(Some("demo"), "test");
        assert!(!acted(&tick()?, "spawned fix"), "{tag}");
        if detached {
            git(&wt, &["switch", "--detach"])?;
            git(&wt, &["add", "file", "notes"])?;
            git(&wt, &["commit", "-q", "-m", "save detached work"])?;
        } else {
            git(&wt, &["restore", "--worktree", "--staged", "file"])?;
            std::fs::remove_file(wt.join("notes"))?;
        }
        let state = || -> Result<[String; 3]> {
            Ok([
                git(&wt, &["rev-parse", "HEAD"])?,
                git(&wt, &["branch", "--show-current"])?,
                git(&wt, &["status", "--porcelain"])?,
            ])
        };
        let before = state()?;
        let reports = tick()?;
        assert!(!acted(&reports, "spawned fix"), "{tag} {reports:?}");
        assert_eq!(state()?, before, "{tag}");
        let waiting = waiting(&svc)?;
        assert!(waiting.starts_with("update blocked by local edits"), "{tag} {waiting}");
        if detached {
            lanes.with_state(|s| s.lanes.remove("editor"))?;
            assert!(!acted(&tick()?, "spawned fix"), "{tag}");
            assert_eq!(state()?, before, "{tag}");
        }
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}

#[test]
fn pending_git_operations_block_updates_in_a_clean_worktree() -> Result<()> {
    check_pending_operations("op-clean", true)
}

#[test]
fn pending_git_operations_block_updates_in_a_dirty_worktree() -> Result<()> {
    check_pending_operations("op-dirty", false)
}

#[test]
fn pending_operation_reports_each_marker_in_a_linked_worktree() -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("drover-update-op-markers-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let (main, wt) = (tmp.join("main"), tmp.join("wt"));
    std::fs::create_dir_all(&main)?;
    git(&main, &["init", "-q", "-b", "staging"])?;
    git(&main, &["commit", "-q", "--allow-empty", "-m", "base"])?;
    git(
        &main,
        &["worktree", "add", "-q", "-b", "issue-1", &wt.to_string_lossy()],
    )?;
    let head = git(&wt, &["rev-parse", "HEAD"])?;
    let admin = PathBuf::from(git(&wt, &["rev-parse", "--absolute-git-dir"])?);
    let cfg = RepoConfig::default();
    assert_eq!(crate::worktree::pending_operation(&cfg, &wt)?, None);
    for marker in PENDING_MARKERS {
        let (token, directory) = plant_marker(&admin, marker, &head)?;
        assert_eq!(crate::worktree::pending_operation(&cfg, &wt)?, Some(marker), "{marker}");
        clear_marker(&token, directory, &head)?;
        assert_eq!(crate::worktree::pending_operation(&cfg, &wt)?, None, "{marker}");
    }
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

const PENDING_MARKERS: [&str; 7] = [
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-apply",
    "rebase-merge",
    "sequencer",
    "BISECT_START",
    "index.lock",
];

fn plant_marker(admin: &Path, marker: &str, head: &str) -> Result<(PathBuf, bool)> {
    let token = admin.join(marker);
    let directory = marker.starts_with("rebase") || marker == "sequencer";
    if directory {
        std::fs::create_dir(&token)?;
    } else {
        std::fs::write(&token, format!("{head}\n"))?;
    }
    Ok((token, directory))
}

fn clear_marker(token: &Path, directory: bool, head: &str) -> Result<()> {
    if directory {
        std::fs::remove_dir(token)?;
    } else {
        assert_eq!(std::fs::read_to_string(token)?, format!("{head}\n"), "{token:?}");
        std::fs::remove_file(token)?;
    }
    Ok(())
}

fn stale_pr_checkout(tag: &str) -> Result<(PathBuf, PathBuf, crate::DroverService, String)> {
    use crate::drive::GitWorktreeManager;
    let (tmp, seed, work, cfg) = init_git_fixture(tag)?;
    let base = push_change(&seed, "staging", "", "file", "base")?;
    let head = push_change(&seed, "issue-1", &base, "file", "ours")?;
    push_change(&seed, "staging", &base, "other", "theirs")?;
    let wt = GitWorktreeManager { work_dir: work.clone() }.prepare("demo", &cfg, 1, "issue-1")?;
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, head);
    let (svc, host, _) = demo_service_with(cfg, Arc::new(GitWorktreeManager { work_dir: work }))?;
    let issue = host.create_issue("Repair", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    let pr = host.create_pr("Repair", "Closes #1", "issue-1", "staging")?;
    set_pr_head(&host, pr.number, &head)?;
    Ok((tmp, wt, svc, head))
}

fn check_pending_operations(tag: &str, clean: bool) -> Result<()> {
    let (tmp, wt, svc, head) = stale_pr_checkout(tag)?;
    if !clean {
        std::fs::write(wt.join("file"), "partially fixed")?;
        git(&wt, &["add", "file"])?;
        std::fs::write(wt.join("file"), "additional edits")?;
        std::fs::write(wt.join("notes"), "untracked")?;
    }
    let admin = PathBuf::from(git(&wt, &["rev-parse", "--absolute-git-dir"])?);
    let index = git(&wt, &["ls-files", "--stage"])?;
    let contents = std::fs::read(wt.join("file"))?;
    for marker in PENDING_MARKERS {
        let (token, directory) = plant_marker(&admin, marker, &head)?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        for kind in ["spawned fix", "update-conflict", "update-failed", "pure-update"] {
            assert!(!acted(&reports, kind), "{marker} {reports:?}");
        }
        assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, head, "{marker}");
        let waiting = waiting_of(&svc, 1)?;
        assert!(
            waiting.starts_with("update blocked by local edits") && waiting.contains(&format!("({marker})")),
            "{marker} {waiting}"
        );
        clear_marker(&token, directory, &head)?;
        assert_eq!(std::fs::read(wt.join("file"))?, contents, "{marker}");
        if clean {
            assert!(!wt.join("notes").exists(), "{marker}");
        } else {
            assert_eq!(std::fs::read_to_string(wt.join("notes"))?, "untracked", "{marker}");
        }
        assert_eq!(git(&wt, &["ls-files", "--stage"])?, index, "{marker}");
    }
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

type Editor = Box<dyn Fn(&Path) -> Result<()> + Send + Sync>;

struct AfterPrepare(crate::drive::GitWorktreeManager, Editor);

fn commit_late(wt: &Path) -> Result<()> {
    std::fs::write(wt.join("late"), "editor")?;
    git(wt, &["add", "late"])?;
    git(wt, &["commit", "-q", "-m", "late local work"])?;
    Ok(())
}

impl WorktreeManager for AfterPrepare {
    fn prepare(&self, repo: &str, cfg: &RepoConfig, issue: u64, branch: &str) -> Result<PathBuf> {
        self.0.prepare(repo, cfg, issue, branch)
    }

    fn prepare_for_lane(
        &self,
        repo: &str,
        cfg: &RepoConfig,
        issue: u64,
        branch: &str,
        lanes: &dyn crate::shed::LaneRunner,
    ) -> Result<(PathBuf, Option<PathBuf>)> {
        let prepared = self.0.prepare_for_lane(repo, cfg, issue, branch, lanes)?;
        (self.1)(&prepared.0)?;
        Ok(prepared)
    }

    fn run_checks(&self, cwd: &Path, cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        self.0.run_checks(cwd, cmd, env)
    }

    fn prepare_job(&self, repo: &str, cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        self.0.prepare_job(repo, cfg, job)
    }

    fn branch_facts(&self, repo: &str, cfg: &RepoConfig, heads: &[String]) -> Result<HashMap<String, BranchFacts>> {
        self.0.branch_facts(repo, cfg, heads)
    }

    fn update_prepared(
        &self,
        repo: &str,
        cfg: &RepoConfig,
        issue: u64,
        update: &crate::worktree::resolve::Prepared<'_>,
    ) -> Result<UpdateOutcome> {
        self.0.update_prepared(repo, cfg, issue, update)
    }

    fn issue_worktree(&self, repo: &str, cfg: &RepoConfig, issue: u64) -> Option<PathBuf> {
        self.0.issue_worktree(repo, cfg, issue)
    }

    fn checked_out_head(&self, cfg: &RepoConfig, cwd: &Path) -> Result<Option<String>> {
        self.0.checked_out_head(cfg, cwd)
    }

    fn is_dirty(&self, cfg: &RepoConfig, cwd: &Path) -> Result<Option<bool>> {
        self.0.is_dirty(cfg, cwd)
    }
}

#[test]
fn a_commit_made_between_routing_and_the_update_is_never_reset_away() -> Result<()> {
    let (tmp, seed, work, cfg) = init_git_fixture("late-commit")?;
    let base = push_change(&seed, "staging", "", "base", "base")?;
    let head = push_change(&seed, "issue-1", &base, "change", "pr")?;
    push_change(&seed, "staging", &base, "base", "new base")?;
    let wt = work.join("demo/issue-1");
    let manager = AfterPrepare(
        crate::drive::GitWorktreeManager { work_dir: work },
        Box::new(commit_late),
    );
    let (svc, host, _lanes) = demo_service_with(cfg, Arc::new(manager))?;
    let issue = host.create_issue("Change", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    let pr = host.create_pr("Change", "Closes #1", "issue-1", "staging")?;
    set_pr_head(&host, pr.number, &head)?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "update-failed"), "{reports:?}");
    assert!(!acted(&reports, "pure-update"), "{reports:?}");
    assert_eq!(git(&wt, &["log", "-1", "--format=%s"])?, "late local work");
    assert_eq!(git(&wt, &["rev-parse", "HEAD~1"])?, head);
    assert_eq!(
        git(&seed, &["ls-remote", "origin", "refs/heads/issue-1"])?.get(..40),
        Some(head.as_str())
    );
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn an_editor_or_git_operation_arriving_during_fix_preparation_gets_no_fix() -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    for race in ["control", "untracked", "CHERRY_PICK_HEAD"] {
        let (tmp, seed, work, cfg) = init_git_fixture(&format!("fix-race-{}", race.len()))?;
        let base = push_change(&seed, "staging", "", "file", "base")?;
        let head = push_change(&seed, "issue-1", &base, "file", "ours")?;
        push_change(&seed, "staging", &base, "file", "theirs")?;
        let wt = work.join("demo/issue-1");
        let armed = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&armed);
        let editor: Editor = Box::new(move |wt: &Path| {
            if !trigger.load(Ordering::SeqCst) {
                return Ok(());
            }
            match race {
                "untracked" => std::fs::write(wt.join("editor-notes"), "x")?,
                "CHERRY_PICK_HEAD" => {
                    let dir = PathBuf::from(git(wt, &["rev-parse", "--absolute-git-dir"])?);
                    let sha = git(wt, &["rev-parse", "HEAD"])?;
                    std::fs::write(dir.join(race), format!("{sha}\n"))?;
                }
                _ => {}
            }
            Ok(())
        });
        let manager = AfterPrepare(crate::drive::GitWorktreeManager { work_dir: work }, editor);
        let (svc, host, _lanes) = demo_service_with(cfg, Arc::new(manager))?;
        let issue = host.create_issue("Race", "AC", &[])?;
        svc.queue_add("demo", issue.number, "test")?;
        let pr = host.create_pr("Race", "Closes #1", "issue-1", "staging")?;
        set_pr_head(&host, pr.number, &head)?;
        let tick = || svc.drive_now(Some("demo"), "test");
        assert!(acted(&tick()?, "update-conflict"), "{race}");
        armed.store(true, Ordering::SeqCst);
        let reports = tick()?;
        let waiting = waiting(&svc)?;
        if race == "control" {
            assert!(acted(&reports, "spawned fix round 1"), "{reports:?}");
        } else {
            assert!(!acted(&reports, "spawned fix"), "{race} {reports:?}");
            assert!(waiting.starts_with("refused fix"), "{race} {waiting}");
        }
        assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, head, "{race}");
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}

#[test]
fn preparation_never_moves_a_clean_checkout_under_a_live_editor() -> Result<()> {
    use crate::drive::GitWorktreeManager;
    use crate::shed::FakeLaneRunner;
    let (tmp, seed, work, cfg) = init_git_fixture("move-editor")?;
    let base = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let first = push_change(&seed, "drover/issue-9", &base, "b.txt", "one\n")?;
    let wm = GitWorktreeManager { work_dir: work };
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;
    let second = push_change(&seed, "drover/issue-9", "", "b.txt", "two\n")?;
    let lanes = FakeLaneRunner::new();
    running_editor(&lanes, &wt)?;
    let err = wm
        .prepare_for_lane("demo", &cfg, 9, "drover/issue-9", &lanes)
        .err()
        .ok_or_else(|| anyhow!("moved a checkout under a live editor"))?;
    assert!(err.to_string().contains("move deferred while editor"), "{err}");
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, first);
    lanes.with_state(|s| s.lanes.remove("editor"))?;
    let (wt, _) = wm.prepare_for_lane("demo", &cfg, 9, "drover/issue-9", &lanes)?;
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, second);
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn rebuilding_a_removed_checkout_refuses_an_unpublished_branch_tip_but_repairs_keep_a_backup() -> Result<()> {
    use crate::drive::GitWorktreeManager;
    use crate::shed::FakeLaneRunner;
    let (tmp, seed, work, cfg) = init_git_fixture("removed-tip")?;
    let start = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    push_change(&seed, "drover/issue-9", &start, "b.txt", "one\n")?;
    let wm = GitWorktreeManager { work_dir: work.clone() };
    let bare = work.join("demo/repo.git");
    let lanes = FakeLaneRunner::new();
    let wt = wm.prepare("demo", &cfg, 9, "drover/issue-9")?;
    std::fs::write(wt.join("c.txt"), "local\n")?;
    git(&wt, &["add", "c.txt"])?;
    git(&wt, &["commit", "-q", "-m", "local work"])?;
    let local = git(&wt, &["rev-parse", "HEAD"])?;
    let tip = || git(&bare, &["rev-parse", "refs/heads/drover/issue-9"]);
    std::fs::write(wt.join(".git"), "gitdir: ../missing\n")?;
    let (wt, saved) = wm.prepare_for_lane("demo", &cfg, 9, "drover/issue-9", &lanes)?;
    assert!(saved.is_some());
    assert_eq!(git(&bare, &["rev-parse", "refs/drover/recovered-9-1"])?, local);
    git(&wt, &["reset", "-q", "--hard", &local])?;
    git(&bare, &["worktree", "remove", "--force", &wt.display().to_string()])?;
    let err = wm
        .prepare_for_lane("demo", &cfg, 9, "drover/issue-9", &lanes)
        .err()
        .ok_or_else(|| anyhow!("rebuilt over an unpublished branch tip"))?;
    assert!(err.to_string().contains("commits no remote has"), "{err}");
    assert_eq!(tip()?, local);
    assert!(!wt.exists());
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn work_arriving_during_the_lane_lookup_is_rechecked_before_any_checkout_moves() -> Result<()> {
    use crate::worktree::{prepare_issue, Change};
    let branch = "drover/issue-9";
    let (tmp, seed, work, cfg) = init_git_fixture("lookup-race")?;
    let start = push_change(&seed, "staging", "", "a.txt", "base\n")?;
    let first = push_change(&seed, branch, &start, "b.txt", "one\n")?;
    let bare = work.join("demo/repo.git");
    let prepare = |hook: &dyn Fn(&Path, Change) -> Result<()>| {
        prepare_issue(&work, "demo", &cfg, 9, branch, |wt, change| hook(wt, change))
            .map(|(p, saved)| (p.worktree, saved))
    };
    let (wt, _) = prepare(&|_, _| Ok(()))?;
    std::fs::write(wt.join("c.txt"), "local\n")?;
    git(&wt, &["add", "c.txt"])?;
    git(&wt, &["commit", "-q", "-m", "local work"])?;
    let local = git(&wt, &["rev-parse", "HEAD"])?;
    git(&wt, &["reset", "-q", "--hard", &first])?;
    push_change(&seed, branch, "", "b.txt", "two\n")?;
    let (wt, _) = prepare(&|wt, change| {
        if change == Change::Move {
            std::fs::write(wt.join("d.txt"), "editor\n")?;
            git(wt, &["add", "d.txt"])?;
            git(wt, &["commit", "-q", "-m", "editor work"])?;
        }
        Ok(())
    })?;
    assert_eq!(git(&wt, &["log", "-1", "--format=%s"])?, "editor work");
    git(&wt, &["reset", "-q", "--hard", &first])?;
    let marker = PathBuf::from(git(&wt, &["rev-parse", "--absolute-git-dir"])?).join("CHERRY_PICK_HEAD");
    let (wt, _) = prepare(&|_, change| {
        if change == Change::Move {
            std::fs::write(&marker, format!("{local}\n"))?;
        }
        Ok(())
    })?;
    assert!(marker.exists());
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, first);
    std::fs::remove_file(&marker)?;
    let set_tip = |_: &Path, change: Change| -> Result<()> {
        if change == Change::Create {
            git(&bare, &["update-ref", &format!("refs/heads/{branch}"), &local])?;
        }
        Ok(())
    };
    std::fs::write(wt.join(".git"), "gitdir: ../missing\n")?;
    let err = prepare(&set_tip)
        .err()
        .ok_or_else(|| anyhow!("repair reset an unsaved tip"))?;
    assert!(err.to_string().contains("commits no remote has"), "{err}");
    assert_eq!(git(&bare, &["rev-parse", &format!("refs/heads/{branch}")])?, local);
    git(&bare, &["update-ref", &format!("refs/heads/{branch}"), &first])?;
    let err = prepare(&set_tip)
        .err()
        .ok_or_else(|| anyhow!("rebuild reset an unpublished tip"))?;
    assert!(err.to_string().contains("commits no remote has"), "{err}");
    assert_eq!(git(&bare, &["rev-parse", &format!("refs/heads/{branch}")])?, local);
    assert!(!wt.exists());
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn an_unrelated_repo_at_the_checkout_path_runs_no_git_status() -> Result<()> {
    let Interrupted { tmp, wt, svc, .. } = ended_dirty_fix("foreign-repo")?;
    std::fs::remove_dir_all(&wt)?;
    std::fs::create_dir_all(&wt)?;
    git(&wt, &["init", "-q"])?;
    let ran = tmp.join("fsmonitor-ran");
    let hook = tmp.join("fsmonitor.sh");
    std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", ran.display()))?;
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    git(&wt, &["config", "core.fsmonitor", &hook.display().to_string()])?;
    std::fs::write(wt.join("untracked"), "x")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&reports, "spawned fix"), "{reports:?}");
    assert!(!ran.exists(), "fsmonitor ran in an unrelated checkout");
    let waiting = waiting(&svc)?;
    assert!(
        waiting.starts_with("update blocked by local edits") && waiting.contains("unrelated checkout"),
        "{waiting}"
    );
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn a_damaged_pointer_on_an_ended_dirty_fix_is_saved_and_rebuilt() -> Result<()> {
    for (n, pointer) in ["gitdir: ../missing\n", "invalid\n"].into_iter().enumerate() {
        let Interrupted { tmp, wt, svc, head, .. } = ended_dirty_fix(&format!("damaged-{n}"))?;
        std::fs::write(wt.join(".git"), pointer)?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        let events = svc.recent_events(Some("demo"), 50)?;
        let repaired = events
            .iter()
            .find(|e| e.kind == "worktree-repaired")
            .ok_or_else(|| anyhow!("no repair for {pointer:?}: {reports:?}"))?;
        let saved = repaired
            .data
            .get("saved")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("no backup"))?;
        assert_eq!(std::fs::read_to_string(Path::new(saved).join("notes"))?, "untracked");
        assert_eq!(
            std::fs::read_to_string(Path::new(saved).join("file"))?,
            "additional edits"
        );
        git(&wt, &["merge-base", "--is-ancestor", &head, "HEAD"])?;
        let waiting = waiting(&svc)?;
        assert!(!waiting.starts_with("update blocked"), "{waiting}");
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}

fn waiting_of(svc: &crate::DroverService, issue: u64) -> Result<String> {
    let entries = svc.queue_list(Some("demo"), false)?;
    let entry = entries
        .iter()
        .find(|e| e.issue == issue)
        .ok_or_else(|| anyhow!("missing entry"))?;
    Ok(entry.waiting.clone().unwrap_or_default())
}

fn blocked_events(svc: &crate::DroverService, issue: u64) -> Result<Vec<crate::model::EventRecord>> {
    let kinds = ["update-blocked".into(), "update-failed".into()];
    let events = svc.with_store(|s| s.list_events(Some("demo"), None, &kinds, 50))?;
    Ok(events.into_iter().filter(|e| e.issue == Some(issue)).collect())
}

#[test]
fn another_git_operation_next_to_an_interrupted_merge_blocks_recovery() -> Result<()> {
    for marker in ["CHERRY_PICK_HEAD", "rebase-merge", "sequencer"] {
        let Interrupted {
            tmp,
            wt,
            head,
            tip,
            svc,
            ..
        } = interrupt_fix(&format!("mixed-{marker}"))?;
        let token = PathBuf::from(git(&wt, &["rev-parse", "--absolute-git-dir"])?).join(marker);
        if marker == "CHERRY_PICK_HEAD" {
            std::fs::write(&token, format!("{head}\n"))?;
        } else {
            std::fs::create_dir(&token)?;
        }
        for _ in 0..2 {
            let reports = svc.drive_now(Some("demo"), "test")?;
            for kind in ["conflict-resumed", "spawned fix", "update-failed"] {
                assert!(!acted(&reports, kind), "{marker} {reports:?}");
            }
        }
        let waiting = waiting_of(&svc, 1)?;
        assert!(
            waiting.starts_with("update blocked by local edits") && waiting.contains(marker),
            "{marker} {waiting}"
        );
        assert_eq!(blocked_events(&svc, 1)?.len(), 1, "{marker}");
        let err = svc
            .resume_conflict("demo", 1, true, "test")
            .err()
            .ok_or_else(|| anyhow!("{marker}: resumed next to another operation"))?;
        assert!(err.to_string().contains(marker), "{marker} {err}");
        assert!(token.exists(), "{marker}");
        assert_eq!(git(&wt, &["rev-parse", "MERGE_HEAD"])?, tip, "{marker}");
        assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, head, "{marker}");
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}

const CREW: &str = "pub mod a;\npub mod b;\n";

fn events_of(svc: &crate::DroverService, kind: &str) -> Result<Vec<crate::model::EventRecord>> {
    svc.with_store(|s| s.list_events(Some("demo"), None, &[kind.into()], 50))
}

fn open_question(svc: &crate::DroverService) -> Result<crate::model::AskRecord> {
    let mut asks = svc.list_asks(Some("demo"), true)?;
    assert_eq!(asks.len(), 1, "{asks:?}");
    asks.pop().ok_or_else(|| anyhow!("missing ask"))
}

#[test]
fn bug_305_an_extra_edit_next_to_an_interrupted_merge_goes_to_a_fix_lane_that_names_it() -> Result<()> {
    let Interrupted {
        tmp,
        wt,
        head,
        tip,
        svc,
        lanes,
        ..
    } = interrupt_fix("extra-edit")?;
    std::fs::write(wt.join("crew"), CREW)?;
    let index = git(&wt, &["ls-files", "--stage"])?;
    for _ in 0..4 {
        svc.drive_now(Some("demo"), "test")?;
    }
    assert_eq!(blocked_events(&svc, 1)?.len(), 0);
    let resumed = events_of(&svc, "conflict-resumed")?;
    assert_eq!(resumed.len(), 1, "{resumed:?}");
    assert_eq!(resumed[0].data["extra"], serde_json::json!(["crew"]));
    assert_eq!(events_of(&svc, "spawn-fix")?.len(), 2);
    let prompt = last_prompt(&lanes)?;
    assert!(
        prompt.contains("conflicts in file; also edited outside the conflict: crew"),
        "{prompt}"
    );
    finish(&lanes, "drv-demo-1-fix", "the crew edit is unclear")?;
    std::fs::write(wt.join("notes"), "new")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "conflict-resumed"), "{reports:?}");
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(
        acted(&reports, "also edited outside the conflict: crew, notes"),
        "{reports:?}"
    );
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, head);
    assert_eq!(git(&wt, &["rev-parse", "MERGE_HEAD"])?, tip);
    assert_eq!(git(&wt, &["ls-files", "--stage"])?, index);
    assert_eq!(std::fs::read_to_string(wt.join("crew"))?, CREW);
    assert_eq!(std::fs::read_to_string(wt.join("file"))?, "half resolved");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn bug_305_a_file_edited_after_the_merge_was_queued_is_named_to_the_fix_lane() -> Result<()> {
    let Interrupted {
        tmp, wt, svc, lanes, ..
    } = interrupt_fix("late-edit")?;
    let tick = || svc.drive_now(Some("demo"), "test");
    assert!(acted(&tick()?, "conflict-resumed"));
    std::fs::write(wt.join("crew"), CREW)?;
    assert!(!acted(&tick()?, "spawned fix"));
    let reports = tick()?;
    assert!(acted(&reports, "also edited outside the conflict: crew"), "{reports:?}");
    assert_eq!(events_of(&svc, "conflict-resumed")?.len(), 2);
    finish(&lanes, "drv-demo-1-fix", "stopped again")?;
    assert!(acted(&tick()?, "conflict-resumed"));
    assert_eq!(std::fs::read_to_string(wt.join("crew"))?, CREW);
    assert_eq!(std::fs::read_to_string(wt.join("file"))?, "half resolved");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn bug_305_the_owner_ask_names_the_extra_file_when_no_round_is_left() -> Result<()> {
    let Interrupted { tmp, wt, svc, .. } = interrupt_fix_in("extra-ask", &["file"], |cfg| cfg.max_rounds = 1)?;
    std::fs::write(wt.join("crew"), CREW)?;
    for _ in 0..4 {
        svc.drive_now(Some("demo"), "test")?;
    }
    let ask = open_question(&svc)?;
    assert!(ask.question.contains("crew"), "{}", ask.question);
    assert_eq!(blocked_events(&svc, 1)?.len(), 0);
    assert_eq!(std::fs::read_to_string(wt.join("crew"))?, CREW);
    assert_eq!(std::fs::read_to_string(wt.join("file"))?, "half resolved");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn bug_305_the_merge_resumes_once_the_extra_edit_is_gone() -> Result<()> {
    for queued in [false, true] {
        let Interrupted { tmp, wt, svc, .. } = interrupt_fix(&format!("extra-gone-{queued}"))?;
        let tick = || svc.drive_now(Some("demo"), "test");
        std::fs::write(wt.join("crew"), CREW)?;
        if queued {
            assert!(acted(&tick()?, "conflict-resumed"));
        }
        git(&wt, &["restore", "crew"])?;
        if !queued {
            assert!(acted(&tick()?, "conflict-resumed"));
        }
        let reports = tick()?;
        assert!(acted(&reports, "spawned fix round 2"), "{reports:?}");
        assert_eq!(acted(&reports, "crew"), queued, "{reports:?}");
        assert_eq!(std::fs::read_to_string(wt.join("file"))?, "half resolved");
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}

#[test]
fn bug_305_a_merge_that_cannot_be_verified_asks_the_owner_and_records_one_failure() -> Result<()> {
    use crate::model::RETRY_MERGE_OPTION;
    let Interrupted {
        tmp,
        wt,
        head,
        tip,
        svc,
        ..
    } = interrupt_fix("unverifiable")?;
    let tick = || svc.drive_now(Some("demo"), "test");
    let marker = wt.join(git(&wt, &["rev-parse", "--git-path", "MERGE_HEAD"])?);
    std::fs::write(&marker, format!("{head}\n"))?;
    for _ in 0..2 {
        for _ in 0..3 {
            assert!(!acted(&tick()?, "spawned fix"));
        }
        let ask = open_question(&svc)?;
        assert!(
            ask.question.contains("cannot resume") && ask.question.contains("issue-1"),
            "{}",
            ask.question
        );
        let events = blocked_events(&svc, 1)?;
        assert_eq!(events.len(), 1, "{events:?}");
        svc.answer_ask(&ask.id, RETRY_MERGE_OPTION, "owner")?;
    }
    assert_eq!(std::fs::read_to_string(wt.join("file"))?, "half resolved");
    std::fs::write(&marker, format!("{tip}\n"))?;
    let reports = tick()?;
    assert!(acted(&reports, "conflict-resumed"), "{reports:?}");
    let reports = tick()?;
    assert!(acted(&reports, "spawned fix round 2"), "{reports:?}");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

fn move_pr_head(state: &Interrupted) -> Result<String> {
    let moved = push_change(&state.tmp.join("seed"), "issue-1", &state.head, "newer", "pushed")?;
    publish_as_pr_head(state, &moved)?;
    Ok(moved)
}

fn publish_as_pr_head(state: &Interrupted, commit: &str) -> Result<()> {
    state.host.with_state(|s| {
        for pr in s.prs.values_mut() {
            pr.head_sha = commit.into();
        }
    })
}

fn merge_in_another_clone(state: &Interrupted) -> Result<String> {
    let seed = state.tmp.join("seed");
    git(&seed, &["checkout", "-q", "-B", "issue-1", &state.head])?;
    git(&seed, &["merge", "-q", "--no-edit", "-X", "ours", "origin/staging"])?;
    let merged = push_change(&seed, "issue-1", "", "file", "resolved elsewhere")?;
    publish_as_pr_head(state, &merged)?;
    Ok(merged)
}

fn push_as_pr_head(state: &Interrupted) -> Result<()> {
    git(&state.wt, &["push", "-q", "origin", "HEAD:refs/heads/issue-1"])?;
    publish_as_pr_head(state, &git(&state.wt, &["rev-parse", "HEAD"])?)
}

fn finish_merge_by_hand(state: &Interrupted, later: i64) -> Result<String> {
    std::fs::write(state.wt.join("file"), "resolved by hand")?;
    git(&state.wt, &["add", "file"])?;
    let later = format!("@{} +0000", crate::db::Store::now_ts() + later);
    git_env(
        &state.wt,
        &["commit", "-q", "--no-edit"],
        &[("GIT_COMMITTER_DATE", &later)],
    )?;
    git(&state.wt, &["rev-parse", "HEAD"])
}

fn asks_then_retries(state: &Interrupted, expected: &str) -> Result<()> {
    for _ in 0..4 {
        let reports = state.svc.drive_now(Some("demo"), "test")?;
        assert!(
            !acted(&reports, "refused") && !acted(&reports, "spawned"),
            "{reports:?}"
        );
    }
    let ask = open_question(&state.svc)?;
    assert!(ask.question.contains(expected), "{}", ask.question);
    assert!(ask.question.contains("issue-1"), "{}", ask.question);
    state
        .svc
        .answer_ask(&ask.id, crate::model::RETRY_MERGE_OPTION, "owner")?;
    Ok(())
}

fn moved_head_asks_until_the_merge_is_aborted(state: &Interrupted, moved: &str, next: &str) -> Result<()> {
    for _ in 0..2 {
        asks_then_retries(state, &format!("from {} to {moved}", state.head))?;
        assert_eq!(blocked_events(&state.svc, 1)?.len(), 1);
    }
    assert_eq!(git(&state.wt, &["rev-parse", "HEAD"])?, state.head);
    assert_eq!(git(&state.wt, &["rev-parse", "MERGE_HEAD"])?, state.tip);
    assert_eq!(std::fs::read_to_string(state.wt.join("file"))?, "half resolved");
    git(&state.wt, &["merge", "--abort"])?;
    let reports = state.svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, next), "{reports:?}");
    std::fs::remove_dir_all(&state.tmp)?;
    Ok(())
}

fn moved_head_behind_staging_asks(max_rounds: u32, mergeable: bool, next: &str) -> Result<()> {
    let tag = format!("moved-{max_rounds}-{mergeable}");
    let state = interrupt_fix_in(&tag, &["file"], |cfg| cfg.max_rounds = max_rounds)?;
    let moved = move_pr_head(&state)?;
    let set = |p: &mut crate::model::HostPr| p.mergeable = mergeable;
    state.host.with_state(|s| s.prs.values_mut().for_each(set))?;
    moved_head_asks_until_the_merge_is_aborted(&state, &moved, next)
}

#[test]
fn bug_305_a_moved_pr_head_asks_the_owner_when_the_pr_conflicts() -> Result<()> {
    moved_head_behind_staging_asks(3, false, "spawned fix round 2")
}

#[test]
fn bug_305_a_moved_pr_head_asks_the_owner_when_the_pr_is_mergeable() -> Result<()> {
    moved_head_behind_staging_asks(3, true, "update-conflict")
}

#[test]
fn bug_305_a_moved_pr_head_asks_the_owner_when_no_round_is_left() -> Result<()> {
    moved_head_behind_staging_asks(1, false, "escalated ask")
}

#[test]
fn bug_305_a_moved_pr_head_that_contains_staging_asks_before_checks_or_review() -> Result<()> {
    for (batch_max, next) in [(None, "PR #2 checks"), (Some(2), "spawned review")] {
        let tag = format!("moved-current-{batch_max:?}");
        let state = interrupt_fix_in(&tag, &["file"], |cfg| cfg.batch_max = batch_max)?;
        let merged = merge_in_another_clone(&state)?;
        moved_head_asks_until_the_merge_is_aborted(&state, &merged, next)?;
    }
    Ok(())
}

fn unpushed_finish_asks_until_it_is_pushed(moved: &str, blocked: &str, next: &str) -> Result<()> {
    let state = interrupt_fix(&format!("finished-{moved}"))?;
    let marker = git(&state.wt, &["rev-parse", "--git-path", "MERGE_HEAD"])?;
    let marker = state.wt.join(marker);
    match moved {
        "no" => std::fs::write(&marker, format!("{}\n", state.head))?,
        "behind" => drop(move_pr_head(&state)?),
        _ => drop(merge_in_another_clone(&state)?),
    }
    asks_then_retries(&state, "push it to issue-1, or abort it")?;
    std::fs::write(&marker, format!("{}\n", state.tip))?;
    let finished = finish_merge_by_hand(&state, 600)?;
    running_editor(&state.lanes, &state.wt)?;
    for _ in 0..2 {
        state.svc.drive_now(Some("demo"), "test")?;
    }
    assert_eq!(state.svc.list_asks(Some("demo"), true)?.len(), 0);
    state.lanes.with_state(|s| s.lanes.clear())?;
    for _ in 0..2 {
        asks_then_retries(&state, blocked)?;
    }
    assert_eq!(git(&state.wt, &["rev-parse", "HEAD"])?, finished);
    if moved != "no" {
        git(&state.wt, &["merge", "-q", "--no-edit", "-X", "ours", "origin/issue-1"])?;
    }
    push_as_pr_head(&state)?;
    let reports = state.svc.drive_now(Some("demo"), "test")?;
    assert_eq!(state.svc.list_asks(Some("demo"), true)?.len(), 0);
    assert!(acted(&reports, next), "{reports:?}");
    std::fs::remove_dir_all(&state.tmp)?;
    Ok(())
}

#[test]
fn bug_305_an_unpushed_finished_merge_asks_again_when_the_pr_head_did_not_move() -> Result<()> {
    unpushed_finish_asks_until_it_is_pushed("no", "they are newer than the last lane", "pure-update")
}

#[test]
fn bug_305_an_unpushed_finished_merge_asks_again_when_the_pr_head_is_behind_staging() -> Result<()> {
    unpushed_finish_asks_until_it_is_pushed("behind", "the branch diverged from the PR head", "pure-update")
}

#[test]
fn bug_305_an_unpushed_finished_merge_asks_again_when_the_pr_head_contains_staging() -> Result<()> {
    unpushed_finish_asks_until_it_is_pushed("current", "local commits are not on the published head", "PR #2 checks")
}

fn leftover_edit_asks(tag: &str, batch_max: Option<usize>, lane: &[&str], next: &str) -> Result<()> {
    let state = interrupt_fix_in(tag, &["file"], |cfg| cfg.batch_max = batch_max)?;
    let (wt, tick) = (&state.wt, || state.svc.drive_now(Some("demo"), "test"));
    if !lane.contains(&"edits crew") {
        std::fs::write(wt.join("crew"), CREW)?;
    }
    assert!(acted(&tick()?, "conflict-resumed"));
    assert!(acted(&tick()?, "spawned fix round 2"));
    assert!(last_prompt(&state.lanes)?.contains("name the file in your final message"));
    std::fs::write(wt.join("crew"), CREW)?;
    let mut head = finish_merge_by_hand(&state, 0)?;
    if lane.contains(&"takes staging") {
        git(wt, &["pull", "-q", "--no-rebase", "--no-edit", "origin", "staging"])?;
        head = git(wt, &["rev-parse", "HEAD"])?;
    }
    if lane.contains(&"pushes") {
        push_as_pr_head(&state)?;
    }
    finish(&state.lanes, "drv-demo-1-fix", "done; crew does not belong")?;
    running_editor(&state.lanes, wt)?;
    tick()?;
    assert_eq!(state.svc.list_asks(Some("demo"), false)?.len(), 0);
    state.lanes.with_state(|s| s.lanes.clear())?;
    for since in ["left edits", "after your last answer"] {
        asks_then_retries(&state, " Uncommitted files: crew.")?;
        let asks = state.svc.list_asks(Some("demo"), false)?;
        assert!(asks.iter().any(|ask| ask.question.contains(since)), "{asks:?}");
    }
    assert_eq!(git(wt, &["rev-parse", "HEAD"])?, head);
    assert_eq!(std::fs::read_to_string(wt.join("crew"))?, CREW);
    git(wt, &["restore", "crew"])?;
    let reports = tick()?;
    assert!(acted(&reports, next), "{reports:?}");
    std::fs::remove_dir_all(&state.tmp)?;
    Ok(())
}

#[test]
fn bug_305_an_edit_left_after_a_pushed_merge_asks_when_the_head_is_behind_staging() -> Result<()> {
    leftover_edit_asks("left-behind", None, &["pushes"], "pure-update")
}

#[test]
fn bug_305_an_edit_left_after_a_pushed_merge_asks_when_the_batched_head_is_behind_staging() -> Result<()> {
    leftover_edit_asks("left-behind-batch", Some(2), &["pushes"], "pure-update")
}

#[test]
fn bug_305_an_edit_left_after_a_pushed_merge_asks_before_checks_when_the_head_contains_staging() -> Result<()> {
    leftover_edit_asks("left-current", None, &["takes staging", "pushes"], "PR #2 checks")
}

#[test]
fn bug_305_an_edit_left_after_a_pushed_merge_asks_before_review_when_the_head_contains_staging() -> Result<()> {
    leftover_edit_asks("left-batch", Some(2), &["takes staging", "pushes"], "spawned review")
}

#[test]
fn bug_305_an_edit_made_by_the_resumed_lane_itself_asks_after_the_push() -> Result<()> {
    leftover_edit_asks("left-by-lane", None, &["edits crew", "pushes"], "pure-update")
}

#[test]
fn bug_305_an_edit_left_after_an_unpushed_merge_asks_then_the_merge_is_published() -> Result<()> {
    leftover_edit_asks("left-unpushed", None, &[], "spawned fix round 3")
}

#[test]
fn bug_305_an_interrupted_merge_asks_before_checks_when_staging_was_rewound() -> Result<()> {
    let state = interrupt_fix("rewound")?;
    let seed = state.tmp.join("seed");
    let base = git(&seed, &["merge-base", &state.head, &state.tip])?;
    git(
        &seed,
        &["push", "-q", "-f", "origin", &format!("{base}:refs/heads/staging")],
    )?;
    asks_then_retries(&state, "cannot resume")?;
    assert_eq!(git(&state.wt, &["rev-parse", "MERGE_HEAD"])?, state.tip);
    std::fs::remove_dir_all(&state.tmp)?;
    Ok(())
}

#[test]
fn bug_305_a_live_editor_delays_the_ask_about_a_moved_pr_head() -> Result<()> {
    let state = interrupt_fix("moved-editor")?;
    move_pr_head(&state)?;
    running_editor(&state.lanes, &state.wt)?;
    for _ in 0..3 {
        state.svc.drive_now(Some("demo"), "test")?;
    }
    assert_eq!(state.svc.list_asks(Some("demo"), true)?.len(), 0);
    assert_eq!(blocked_events(&state.svc, 1)?.len(), 1);
    state.lanes.with_state(|s| s.lanes.clear())?;
    asks_then_retries(&state, "PR head moved")?;
    std::fs::remove_dir_all(&state.tmp)?;
    Ok(())
}

#[test]
fn bug_305_a_live_editor_in_an_interrupted_merge_is_recorded_once_without_an_ask() -> Result<()> {
    let Interrupted {
        tmp, wt, svc, lanes, ..
    } = interrupt_fix("merge-editor")?;
    let tick = || svc.drive_now(Some("demo"), "test");
    running_editor(&lanes, &wt)?;
    for _ in 0..3 {
        assert!(!acted(&tick()?, "conflict-resumed"));
    }
    let events = blocked_events(&svc, 1)?;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 0);
    lanes.with_state(|s| s.lanes.clear())?;
    assert!(acted(&tick()?, "conflict-resumed"));
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn bug_305_an_escalation_is_kept_while_another_git_operation_blocks_the_merge() -> Result<()> {
    use crate::model::REBASE_ROUND_OPTION;
    let Interrupted {
        tmp,
        wt,
        head,
        svc,
        host,
        ..
    } = interrupt_fix_in("kept-ask", &["file"], |cfg| cfg.max_rounds = 1)?;
    host.with_state(|s| s.prs.values_mut().for_each(|p| p.mergeable = false))?;
    let tick = || svc.drive_now(Some("demo"), "test");
    let token = PathBuf::from(git(&wt, &["rev-parse", "--absolute-git-dir"])?).join("CHERRY_PICK_HEAD");
    std::fs::write(&token, format!("{head}\n"))?;
    tick()?;
    let ask = open_question(&svc)?;
    assert!(ask.question.contains("CHERRY_PICK_HEAD"), "{}", ask.question);
    std::fs::remove_file(&token)?;
    svc.answer_ask(&ask.id, REBASE_ROUND_OPTION, "owner")?;
    let reports = tick()?;
    assert!(acted(&reports, "conflict-resumed"), "{reports:?}");
    let reports = tick()?;
    assert!(acted(&reports, "spawned fix round 1"), "{reports:?}");
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn a_merge_left_by_an_in_place_recovery_waits_once_instead_of_failing_every_tick() -> Result<()> {
    let Interrupted {
        tmp, wt, svc, lanes, ..
    } = ended_dirty_fix("recovery-merge")?;
    let tick = || svc.drive_now(Some("demo"), "test");
    assert!(acted(&tick()?, "spawned fix round 2"));
    git(&wt, &["add", "-A"])?;
    git(&wt, &["commit", "-q", "-m", "keep recovered edits"])?;
    let local = git(&wt, &["rev-parse", "HEAD"])?;
    assert!(git(&wt, &["merge", "--no-edit", "origin/staging"]).is_err());
    let parent = git(&wt, &["rev-parse", "MERGE_HEAD"])?;
    finish(&lanes, "drv-demo-1-fix", "interrupted recovery")?;
    for _ in 0..3 {
        let reports = tick()?;
        for kind in ["conflict-resumed", "spawned fix", "update-failed", "update-conflict"] {
            assert!(!acted(&reports, kind), "{reports:?}");
        }
    }
    let waiting = waiting_of(&svc, 1)?;
    assert!(waiting.contains("in-place recovery lane left a merge"), "{waiting}");
    let events = blocked_events(&svc, 1)?;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].kind, "update-blocked");
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, local);
    assert_eq!(git(&wt, &["rev-parse", "MERGE_HEAD"])?, parent);
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn a_removed_checkout_with_an_unpublished_branch_waits_without_stopping_other_issues() -> Result<()> {
    use crate::drive::GitWorktreeManager;
    let (tmp, seed, work, cfg) = init_git_fixture("missing-checkout")?;
    push_change(&seed, "staging", "", "one", "base")?;
    let base = push_change(&seed, "staging", "", "two", "base")?;
    let head1 = push_change(&seed, "issue-1", &base, "one", "ours")?;
    let head2 = push_change(&seed, "issue-2", &base, "two", "ours")?;
    push_change(&seed, "staging", &base, "one", "theirs")?;
    push_change(&seed, "staging", "", "two", "theirs")?;
    let wm = GitWorktreeManager { work_dir: work.clone() };
    let wt = wm.prepare("demo", &cfg, 1, "issue-1")?;
    std::fs::write(wt.join("local"), "unpublished")?;
    git(&wt, &["add", "local"])?;
    git(&wt, &["commit", "-q", "-m", "local work"])?;
    let local = git(&wt, &["rev-parse", "HEAD"])?;
    let mirror = work.join("demo/repo.git");
    git(&mirror, &["worktree", "remove", "--force", &wt.display().to_string()])?;
    let (svc, host, _lanes) = demo_service_with(cfg, Arc::new(wm))?;
    for (head, branch) in [(&head1, "issue-1"), (&head2, "issue-2")] {
        let issue = host.create_issue("Update", "AC", &[])?;
        svc.queue_add("demo", issue.number, "test")?;
        let pr = host.create_pr("Update", &format!("Closes #{}", issue.number), branch, "staging")?;
        set_pr_head(&host, pr.number, head)?;
    }
    let mut other_updated = false;
    for _ in 0..3 {
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(!acted(&reports, "demo#1: PR #2 update"), "{reports:?}");
        other_updated |= acted(&reports, "demo#3: PR #4 update-conflict");
    }
    assert!(other_updated);
    let waiting = waiting_of(&svc, 1)?;
    assert!(
        waiting.starts_with("update blocked by local edits") && waiting.contains("commits no remote has"),
        "{waiting}"
    );
    let events = blocked_events(&svc, 1)?;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].kind, "update-blocked");
    assert_eq!(git(&mirror, &["rev-parse", "refs/heads/issue-1"])?, local);
    assert!(!wt.exists());
    std::fs::remove_dir_all(tmp)?;
    Ok(())
}

#[test]
fn a_damaged_or_missing_pointer_after_an_in_place_recovery_is_saved_with_its_branch_tip() -> Result<()> {
    let cases = [
        (true, Some("invalid\n"), false),
        (true, None, true),
        (false, None, true),
    ];
    for (n, (recovered, pointer, commit)) in cases.into_iter().enumerate() {
        let tag = format!("pointer-{n}");
        let Interrupted {
            tmp, wt, svc, lanes, ..
        } = ended_dirty_fix(&tag)?;
        let tick = || svc.drive_now(Some("demo"), "test");
        if recovered {
            assert!(acted(&tick()?, "spawned fix round 2"), "{tag}");
            finish(&lanes, "drv-demo-1-fix", "ended")?;
        }
        let local = if commit {
            git(&wt, &["add", "-A"])?;
            git(&wt, &["commit", "-q", "-m", "local work"])?;
            Some(git(&wt, &["rev-parse", "HEAD"])?)
        } else {
            None
        };
        match pointer {
            Some(text) => std::fs::write(wt.join(".git"), text)?,
            None => std::fs::remove_file(wt.join(".git"))?,
        }
        let reports = tick()?;
        let events = svc.recent_events(Some("demo"), 50)?;
        let saved = events
            .iter()
            .find(|e| e.kind == "worktree-repaired")
            .and_then(|e| e.data.get("saved").and_then(|v| v.as_str()).map(PathBuf::from))
            .ok_or_else(|| anyhow!("{tag}: no repair backup: {reports:?}"))?;
        assert_eq!(std::fs::read_to_string(saved.join("notes"))?, "untracked", "{tag}");
        let waiting = waiting_of(&svc, 1)?;
        assert!(!waiting.contains("update blocked"), "{tag} {waiting}");
        assert!(!waiting.contains("left a merge"), "{tag} {waiting}");
        if let Some(local) = local {
            let name = saved
                .parent()
                .and_then(Path::file_name)
                .ok_or_else(|| anyhow!("{tag}: unnamed backup"))?;
            let bare = wt.with_file_name("repo.git");
            let pinned = git(
                &bare,
                &["rev-parse", &format!("refs/drover/{}", name.to_string_lossy())],
            )?;
            assert_eq!(pinned, local, "{tag}");
        }
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}
