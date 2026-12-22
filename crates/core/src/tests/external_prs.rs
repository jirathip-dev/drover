//! Outside-agent PR visibility in `/api/v1/status`, draft PR state/ready action,
//! auto-adopt on `Closes #N`, `--from-pr`, and worktree checkout from `origin/<head_branch>` (drover#122).

use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::drive::{
    closing_issues, findings_section, is_auto_adopt_eligible, WorktreeManager, LAST_FAILURE_HEAD_NOTE,
    LAST_FAILURE_NOTE,
};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{
    adopt_pr_option, parse_adopt_pr_answer, IssueStage, StageVerdict, UpdateConflict, START_FRESH_PR_OPTION,
};
use crate::service::DroverService;
use crate::shed::{FakeLaneRunner, LaneRunner};
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct RecordingWorktree {
    prepared: Mutex<Vec<(String, u64, String)>>,
    checks_pass: bool,
    fail_prepare_issue: Mutex<Option<u64>>,
}

impl RecordingWorktree {
    fn new() -> Self {
        Self {
            prepared: Mutex::new(Vec::new()),
            checks_pass: true,
            fail_prepare_issue: Mutex::new(None),
        }
    }

    fn prepared_branches(&self) -> Vec<(String, u64, String)> {
        self.prepared.lock().map_or_default(|g| g.clone())
    }

    fn set_fail_prepare_issue(&self, issue: Option<u64>) {
        if let Ok(mut g) = self.fail_prepare_issue.lock() {
            *g = issue;
        }
    }
}

impl WorktreeManager for RecordingWorktree {
    fn prepare(&self, repo: &str, _: &RepoConfig, issue: u64, branch: &str) -> Result<PathBuf> {
        if self.fail_prepare_issue.lock().ok().and_then(|g| *g) == Some(issue) {
            return Err(anyhow!("simulated prepare failure for {repo}#{issue}"));
        }
        if let Ok(mut g) = self.prepared.lock() {
            g.push((repo.to_string(), issue, branch.to_string()));
        }
        Ok(PathBuf::from(format!("/tmp/test-wt/{repo}/issue-{issue}")))
    }

    fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((self.checks_pass, "ok".into()))
    }

    fn prepare_job(&self, repo: &str, _: &RepoConfig, job: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/test-wt/{repo}/job-{job}")))
    }
}

struct FailingListPrsHost;

impl RepoHost for FailingListPrsHost {
    fn provider_name(&self) -> &'static str {
        "fake"
    }
    fn list_issues(&self, _: bool) -> Result<Vec<crate::model::HostIssue>> {
        Ok(Vec::new())
    }
    fn get_issue(&self, _: u64) -> Result<crate::model::HostIssue> {
        Err(anyhow!("host unreachable"))
    }
    fn create_issue(&self, _: &str, _: &str, _: &[String]) -> Result<crate::model::HostIssue> {
        Err(anyhow!("host unreachable"))
    }
    fn comment_issue(&self, _: u64, _: &str) -> Result<()> {
        Err(anyhow!("host unreachable"))
    }
    fn edit_issue_body(&self, _: u64, _: &str) -> Result<()> {
        Err(anyhow!("host unreachable"))
    }
    fn close_issue(&self, _: u64) -> Result<()> {
        Err(anyhow!("host unreachable"))
    }
    fn add_labels(&self, _: u64, _: &[String]) -> Result<()> {
        Err(anyhow!("host unreachable"))
    }
    fn list_prs(&self, _: bool) -> Result<Vec<crate::model::HostPr>> {
        Err(anyhow!("host 503"))
    }
    fn get_pr(&self, _: u64) -> Result<crate::model::HostPr> {
        Err(anyhow!("host 503"))
    }
    fn create_pr(&self, _: &str, _: &str, _: &str, _: &str) -> Result<crate::model::HostPr> {
        Err(anyhow!("host 503"))
    }
    fn edit_pr(&self, _: u64, _: Option<&str>, _: Option<&str>) -> Result<()> {
        Err(anyhow!("host 503"))
    }
    fn mark_pr_ready(&self, _: u64) -> Result<()> {
        Err(anyhow!("host 503"))
    }
    fn pr_diff(&self, _: u64) -> Result<String> {
        Err(anyhow!("host 503"))
    }
    fn pr_checks(&self, _: &crate::model::HostPr) -> Result<crate::model::CheckState> {
        Err(anyhow!("host 503"))
    }
    fn post_commit_status(&self, _: &str, _: &str, _: &str, _: &str) -> Result<()> {
        Err(anyhow!("host 503"))
    }
    fn merge_pr(&self, _: &crate::model::PendingMerge, _: &drover_laws::merge::MayMerge) -> Result<()> {
        Err(anyhow!("host 503"))
    }
}

fn harness(
    provider: ProviderKind,
    slug: &str,
) -> Result<(DroverService, FakeHost, Arc<FakeLaneRunner>, Arc<RecordingWorktree>)> {
    let mut cfg = Config::default();
    cfg.repo.insert(
        "demo".into(),
        RepoConfig {
            provider,
            slug: slug.into(),
            integration: "staging".into(),
            check_cmd: Some("true".into()),
            max_in_flight: 4,
            ..RepoConfig::default()
        },
    );
    let host = FakeHost::new();
    let host_for_factory = host.clone();
    let lanes = Arc::new(FakeLaneRunner::new());
    let worktrees = Arc::new(RecordingWorktree::new());
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        lanes.clone(),
        worktrees.clone(),
        Arc::new(move |_| Ok(Box::new(host_for_factory.clone()))),
    );
    Ok((svc, host, lanes, worktrees))
}

#[test]
fn closing_issues_parses_keywords_case_insensitively_and_enforces_word_boundaries() {
    assert_eq!(closing_issues("Closes #42"), vec![42]);
    assert_eq!(closing_issues("closes: #42"), vec![42]);
    assert_eq!(
        closing_issues("Work in progress.\nFixes #7, resolves #8 and FIXED #9.\nClose #10, resolved: #11"),
        vec![7, 8, 9, 10, 11]
    );
    // Deduplicates repeated mentions.
    assert_eq!(closing_issues("Fixes #42\nCloses #42"), vec![42]);
    // Word-boundary rejections and non-closing references.
    assert_eq!(closing_issues("Related #42 and See #7"), Vec::<u64>::new());
    assert_eq!(closing_issues("unfixes #42"), Vec::<u64>::new());
    assert_eq!(closing_issues("Fixes a#42"), Vec::<u64>::new());
    assert_eq!(closing_issues("Fixes #0"), Vec::<u64>::new());
    assert_eq!(closing_issues("Fixes #420"), vec![420]);
    assert!(!closing_issues("Fixes #420").contains(&42));
}

#[test]
fn adopt_pr_answer_parser_handles_adopt_fresh_and_other() {
    let opt = adopt_pr_option(17, "t3/fix-42");
    assert_eq!(opt, "Adopt PR #17 (t3/fix-42)");
    assert_eq!(parse_adopt_pr_answer(&opt), Some((17, Some("t3/fix-42".into()))));
    assert_eq!(parse_adopt_pr_answer("Adopt PR #9"), Some((9, None)));
    assert_eq!(parse_adopt_pr_answer(START_FRESH_PR_OPTION), None);
    assert_eq!(parse_adopt_pr_answer("Park issue"), None);
    assert_eq!(parse_adopt_pr_answer("Adopt PR #0"), None);
}

fn two_repo_status_harness() -> Result<(DroverService, FakeHost, FakeHost)> {
    let mut cfg = Config::default();
    cfg.repo.insert(
        "demo".into(),
        RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "demo".into(),
            integration: "staging".into(),
            ..RepoConfig::default()
        },
    );
    cfg.repo.insert(
        "paused".into(),
        RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "paused".into(),
            integration: "staging".into(),
            paused: true,
            ..RepoConfig::default()
        },
    );
    let demo_host = FakeHost::new();
    let paused_host = FakeHost::new();
    let (d_clone, p_clone) = (demo_host.clone(), paused_host.clone());
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(RecordingWorktree::new()),
        Arc::new(move |rcfg| {
            if rcfg.slug == "paused" {
                Ok(Box::new(p_clone.clone()))
            } else {
                Ok(Box::new(d_clone.clone()))
            }
        }),
    );
    Ok((svc, demo_host, paused_host))
}

#[test]
fn status_surfaces_external_prs_for_active_repos_only() -> Result<()> {
    let (svc, demo_host, paused_host) = two_repo_status_harness()?;
    let i1 = demo_host.create_issue("Tracked issue", "", &[])?;
    let i2 = demo_host.create_issue("Untracked outside issue", "", &[])?;
    let pr_tracked = demo_host.create_pr("Adopted branch PR", "Fixes #1", "ext/adopted-1", "staging")?;
    svc.queue_add_from_pr("demo", i1.number, pr_tracked.number, "test")?;

    let pr_ext_draft = demo_host.create_pr("T3 work", "WIP\n\nCloses #2", "t3/fix-2", "staging")?;
    demo_host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr_ext_draft.number) {
            p.draft = true;
            p.author = Some("t3-code".into());
            p.updated_at = 1_700_000_123;
        }
    })?;
    let pr_ext_ready = demo_host.create_pr("Codex cleanup", "Small tidy", "codex/cleanup", "staging")?;
    demo_host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr_ext_ready.number) {
            p.author = Some("codex".into());
            p.updated_at = 1_700_000_456;
        }
    })?;
    let pr_closed = demo_host.create_pr("Closed PR", "Fixes #2", "ext/old", "staging")?;
    demo_host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr_closed.number) {
            p.state = "closed".into();
        }
    })?;
    let _ = paused_host.create_pr("Paused PR", "", "ext/paused", "staging")?;

    let snap = svc.status()?;
    let demo_repo = snap
        .repos
        .iter()
        .find(|r| r.name == "demo")
        .ok_or_else(|| anyhow!("missing demo repo"))?;
    let paused_repo = snap
        .repos
        .iter()
        .find(|r| r.name == "paused")
        .ok_or_else(|| anyhow!("missing paused repo"))?;
    assert_eq!(paused_repo.external_prs, Vec::new());
    assert_eq!(demo_repo.external_prs.len(), 2, "{:?}", demo_repo.external_prs);
    let ext0 = demo_repo.external_prs.first().ok_or_else(|| anyhow!("missing ext0"))?;
    assert_eq!(ext0.number, pr_ext_draft.number);
    assert_eq!(ext0.head_branch, "t3/fix-2");
    assert!(ext0.draft);
    assert_eq!(ext0.issue, Some(i2.number));
    assert_eq!(ext0.author.as_deref(), Some("t3-code"));
    assert_eq!(ext0.updated_at, 1_700_000_123);
    let ext1 = demo_repo.external_prs.get(1).ok_or_else(|| anyhow!("missing ext1"))?;
    assert_eq!(ext1.number, pr_ext_ready.number);
    assert!(!ext1.draft);
    assert_eq!(ext1.issue, None);
    Ok(())
}

#[test]
fn status_tracks_draft_pr_and_mark_pr_ready_clears_it() -> Result<()> {
    let (svc, demo_host, _, _) = harness(ProviderKind::Anvil, "demo")?;
    let i1 = demo_host.create_issue("Tracked draft issue", "", &[])?;
    let pr_tracked = demo_host.create_pr("Draft tracked", "Fixes #1", "drover/issue-1", "staging")?;
    demo_host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr_tracked.number) {
            p.draft = true;
            p.issue = Some(i1.number);
        }
    })?;
    svc.queue_add_from_pr("demo", i1.number, pr_tracked.number, "test")?;

    let snap = svc.status()?;
    let q1 = snap
        .queue_items
        .iter()
        .find(|q| q.repo == "demo" && q.issue == i1.number)
        .ok_or_else(|| anyhow!("missing queued issue #1"))?;
    assert!(q1.pr_draft);
    assert_eq!(
        q1.waiting.as_deref(),
        Some(format!("PR #{} is draft", pr_tracked.number).as_str())
    );

    svc.mark_pr_ready("demo", pr_tracked.number, "owner")?;
    assert_eq!(
        demo_host.with_state(|s| s.marked_ready.clone())?,
        vec![pr_tracked.number]
    );
    assert!(!demo_host.get_pr(pr_tracked.number)?.draft);

    let after = svc.status()?;
    let q1_after = after
        .queue_items
        .iter()
        .find(|q| q.repo == "demo" && q.issue == i1.number)
        .ok_or_else(|| anyhow!("missing queued issue #1 after ready"))?;
    assert!(!q1_after.pr_draft);
    assert_eq!(q1_after.waiting, None);
    let events = svc.recent_events(Some("demo"), 20)?;
    assert!(events.iter().any(|e| e.kind == "pr-ready"));
    Ok(())
}

#[test]
fn status_survives_host_list_prs_failure_gracefully() -> Result<()> {
    let mut cfg = Config::default();
    cfg.repo.insert(
        "broken".into(),
        RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "broken".into(),
            ..RepoConfig::default()
        },
    );
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(RecordingWorktree::new()),
        Arc::new(|_| Ok(Box::new(FailingListPrsHost))),
    );
    let snap = svc.status()?;
    let broken = snap.repos.first().ok_or_else(|| anyhow!("missing broken repo"))?;
    assert_eq!(broken.external_prs, Vec::new());
    Ok(())
}

#[test]
fn auto_adopt_adopts_single_matching_pr_on_closes_and_prepares_head_branch() -> Result<()> {
    let (svc, host, lanes, worktrees) = harness(ProviderKind::Anvil, "demo")?;
    let issue = host.create_issue("Add feature", "Details", &[])?;
    svc.queue_add("demo", issue.number, "owner")?;

    // Outside agent opens PR on its own branch linking via `Closes #1` in body.
    let pr = host.create_pr("Implement feature", "Done by T3\n\nCloses #1", "t3/issue-1", "staging")?;

    let reports = svc.drive_now(Some("demo"), "test")?;
    let actions: Vec<String> = reports.into_iter().flat_map(|r| r.actions).collect();
    assert!(
        actions
            .iter()
            .any(|a| a.contains(&format!("adopted PR #{} (`t3/issue-1`)", pr.number))),
        "{actions:?}"
    );
    // No duplicate impl lane was spawned.
    assert!(
        !lanes
            .list_lanes(Some("demo"))?
            .iter()
            .any(|l| l.role.as_deref() == Some("impl")),
        "{:?}",
        lanes.list_lanes(Some("demo"))?
    );
    // Worktree was prepared using the adopted head_branch, not drover/issue-1.
    assert!(
        worktrees
            .prepared_branches()
            .contains(&("demo".into(), issue.number, "t3/issue-1".into())),
        "{:?}",
        worktrees.prepared_branches()
    );

    let entry = svc
        .queue_list(Some("demo"), false)?
        .into_iter()
        .find(|e| e.issue == issue.number)
        .ok_or_else(|| anyhow!("missing entry"))?;
    assert_eq!(entry.pr_number, Some(pr.number));
    assert_eq!(entry.workflow.pr_head_branch.as_deref(), Some("t3/issue-1"));

    let events = svc.recent_events(Some("demo"), 20)?;
    assert!(events.iter().any(|e| {
        e.kind == "pr-adopted"
            && e.issue == Some(issue.number)
            && e.data.get("head_branch").and_then(|v| v.as_str()) == Some("t3/issue-1")
    }));
    // Adopted PR is no longer reported as external.
    let snap = svc.status()?;
    assert!(snap.repos.first().is_some_and(|r| r.external_prs.is_empty()));
    Ok(())
}

fn find_queue_entry(svc: &DroverService, issue: u64) -> Result<crate::model::QueueEntry> {
    svc.queue_list(Some("demo"), false)?
        .into_iter()
        .find(|e| e.issue == issue)
        .ok_or_else(|| anyhow!("missing queue entry for issue #{issue}"))
}

#[test]
fn auto_adopt_ignores_base_mismatch_pr_and_spawns_normal_impl() -> Result<()> {
    let (svc, host, lanes, _) = harness(ProviderKind::Anvil, "demo")?;
    let issue = host.create_issue("Fix staging bug", "", &[])?;
    svc.queue_add("demo", issue.number, "owner")?;

    // PR links #1 but targets `main` instead of `staging` -> must NOT be auto-adopted.
    let pr = host.create_pr("Wrong base", "Fixes #1", "ext/wrong-base", "main")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.issue = Some(issue.number);
        }
    })?;

    let _ = svc.drive_now(Some("demo"), "test")?;
    let live = lanes.list_lanes(Some("demo"))?;
    assert_eq!(live.len(), 1);
    assert_eq!(live.first().map(|l| l.name.as_str()), Some("drv-demo-1-impl"));

    let entry = find_queue_entry(&svc, issue.number)?;
    assert_eq!(entry.pr_number, None);
    assert_eq!(entry.stage, IssueStage::Impl);

    // Second drive tick after impl starts must STILL refuse the wrong-base PR.
    let _ = svc.drive_now(Some("demo"), "test")?;
    let entry2 = find_queue_entry(&svc, issue.number)?;
    assert_eq!(entry2.pr_number, None);
    assert_eq!(entry2.stage, IssueStage::Impl);

    // The wrong-base PR remains visible in external_prs.
    let snap = svc.status()?;
    let ext = &snap.repos.first().ok_or_else(|| anyhow!("missing repo"))?.external_prs;
    assert_eq!(ext.len(), 1);
    assert_eq!(ext.first().map(|p| p.number), Some(pr.number));
    Ok(())
}

#[test]
fn auto_adopt_draft_pr_eligibility_respects_provider_and_author() -> Result<()> {
    // 1. On GitHub, a draft PR by a stranger is NOT auto-adopted (even with pr.issue set, across ticks).
    let (svc_gh, host_gh, lanes_gh, _) = harness(ProviderKind::Github, "jirathip-dev/demo")?;
    let i1 = host_gh.create_issue("GitHub issue", "", &[])?;
    svc_gh.queue_add("demo", i1.number, "owner")?;
    let stranger_draft = host_gh.create_pr("Stranger WIP #1", "Closes #1", "ext/stranger-wip", "staging")?;
    host_gh.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&stranger_draft.number) {
            p.draft = true;
            p.issue = Some(i1.number);
            p.author = Some("random-fork-user".into());
        }
    })?;
    let _ = svc_gh.drive_now(Some("demo"), "test")?;
    assert_eq!(
        lanes_gh.list_lanes(Some("demo"))?.first().map(|l| l.name.as_str()),
        Some("drv-demo-1-impl")
    );
    // Second tick after impl starts must still ignore the ineligible stranger draft.
    let _ = svc_gh.drive_now(Some("demo"), "test")?;
    assert_eq!(find_queue_entry(&svc_gh, i1.number)?.pr_number, None);
    let snap_gh = svc_gh.status()?;
    assert_eq!(
        snap_gh
            .repos
            .first()
            .and_then(|r| r.external_prs.first())
            .map(|p| p.number),
        Some(stranger_draft.number)
    );

    // 2. On GitHub, a draft PR authored by the repo owner IS auto-adopted and waits as draft.
    let i2 = host_gh.create_issue("Owner draft issue", "", &[])?;
    svc_gh.queue_add("demo", i2.number, "owner")?;
    let owner_draft = host_gh.create_pr("Owner WIP", &format!("Closes #{}", i2.number), "owner/wip-2", "staging")?;
    host_gh.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&owner_draft.number) {
            p.draft = true;
            p.author = Some("jirathip-dev".into());
        }
    })?;
    let _ = svc_gh.drive_now(Some("demo"), "test")?;
    let e2 = find_queue_entry(&svc_gh, i2.number)?;
    assert_eq!(e2.pr_number, Some(owner_draft.number));
    assert!(e2.pr_draft);
    assert_eq!(
        e2.waiting.as_deref(),
        Some(format!("PR #{} is draft", owner_draft.number).as_str())
    );
    Ok(())
}

#[test]
fn auto_adopt_multiple_matches_opens_ask_and_adopts_chosen_pr() -> Result<()> {
    let (svc, host, lanes, _) = harness(ProviderKind::Anvil, "demo")?;
    let issue = host.create_issue("Two attempts", "", &[])?;
    svc.queue_add("demo", issue.number, "owner")?;
    let pr_a = host.create_pr("Attempt A", "Closes #1", "t3/try-a", "staging")?;
    let pr_b = host.create_pr("Attempt B", "Fixes #1", "codex/try-b", "staging")?;

    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(lanes.list_lanes(Some("demo"))?, Vec::new());
    let asks = svc.list_asks(Some("demo"), true)?;
    assert_eq!(asks.len(), 1);
    let ask = asks.first().ok_or_else(|| anyhow!("missing ask"))?;
    assert_eq!(ask.kind, "pr-adopt");
    assert_eq!(
        ask.options.first().map(String::as_str),
        Some(adopt_pr_option(pr_a.number, "t3/try-a").as_str())
    );
    assert_eq!(
        ask.options.get(1).map(String::as_str),
        Some(adopt_pr_option(pr_b.number, "codex/try-b").as_str())
    );
    assert_eq!(ask.options.get(2).map(String::as_str), Some(START_FRESH_PR_OPTION));

    svc.answer_ask(&ask.id, "2", "owner")?;
    let entry = find_queue_entry(&svc, issue.number)?;
    assert_eq!(entry.pr_number, Some(pr_b.number));
    assert_eq!(entry.workflow.pr_head_branch.as_deref(), Some("codex/try-b"));

    let reports = svc.drive_now(Some("demo"), "test")?;
    let actions: Vec<String> = reports.into_iter().flat_map(|r| r.actions).collect();
    assert!(
        actions
            .iter()
            .any(|a| a.contains(&format!("PR #{} checks passed", pr_b.number))),
        "{actions:?}"
    );
    Ok(())
}

#[test]
fn auto_adopt_multiple_matches_start_fresh_spawns_impl() -> Result<()> {
    let (svc, host, lanes, _) = harness(ProviderKind::Anvil, "demo")?;
    let issue = host.create_issue("Start fresh case", "", &[])?;
    svc.queue_add("demo", issue.number, "owner")?;
    let pr1 = host.create_pr("Try 1 #1", "Closes #1", "t3/fresh-1", "staging")?;
    let pr2 = host.create_pr("Try 2 #1", "Resolves #1", "codex/fresh-2", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr1.number) {
            p.issue = Some(issue.number);
        }
    })?;

    let _ = svc.drive_now(Some("demo"), "test")?;
    let ask = svc
        .list_asks(Some("demo"), true)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("missing ask"))?;
    svc.answer_ask(&ask.id, START_FRESH_PR_OPTION, "owner")?;
    let queued = find_queue_entry(&svc, issue.number)?;
    assert!(queued.workflow.skip_auto_adopt);
    assert_eq!(queued.workflow.declined_prs, vec![pr1.number, pr2.number]);

    let _ = svc.drive_now(Some("demo"), "test")?;
    let spawned = lanes.list_lanes(Some("demo"))?;
    assert_eq!(spawned.len(), 1);
    assert_eq!(spawned.first().map(|l| l.name.as_str()), Some("drv-demo-1-impl"));
    let entry = find_queue_entry(&svc, issue.number)?;
    assert_eq!(entry.stage, IssueStage::Impl);
    assert_eq!(entry.pr_number, None);

    // Second drive tick after impl starts must NOT re-adopt either declined PR.
    let _ = svc.drive_now(Some("demo"), "test")?;
    let entry2 = find_queue_entry(&svc, issue.number)?;
    assert_eq!(entry2.pr_number, None);
    assert!(entry2.workflow.skip_auto_adopt);

    // Once impl finishes and opens a fresh PR on `drover/issue-1`, drover tracks that new PR.
    let fresh_pr = host.create_pr("Fresh impl", "Fixes #1", "drover/issue-1", "staging")?;
    lanes.finish_lane("drv-demo-1-impl", 0, "done")?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    let entry3 = find_queue_entry(&svc, issue.number)?;
    assert_eq!(entry3.pr_number, Some(fresh_pr.number));
    Ok(())
}

#[test]
fn queue_add_from_pr_adopts_open_pr_and_refuses_invalid_cases() -> Result<()> {
    let (svc, host, _, _) = harness(ProviderKind::Anvil, "demo")?;
    let i1 = host.create_issue("Primary issue", "", &[])?;
    let i2 = host.create_issue("Second issue", "", &[])?;

    // 1. Refuses BASE_MISMATCH.
    let pr_main = host.create_pr("Wrong base", "", "ext/main-pr", "main")?;
    let err = svc
        .queue_add_from_pr("demo", i1.number, pr_main.number, "cli")
        .err()
        .ok_or_else(|| anyhow!("expected BASE_MISMATCH"))?;
    assert!(err.to_string().contains("BASE_MISMATCH"), "{err:#}");

    // 2. Refuses closed PR.
    let pr_closed = host.create_pr("Closed PR", "", "ext/closed", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr_closed.number) {
            p.state = "closed".into();
        }
    })?;
    assert!(svc
        .queue_add_from_pr("demo", i1.number, pr_closed.number, "cli")
        .is_err());

    // 3. Refuses PR linked to a different issue.
    let pr_foreign = host.create_pr("Foreign PR", "", "ext/foreign", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr_foreign.number) {
            p.issue = Some(i2.number);
        }
    })?;
    assert!(svc
        .queue_add_from_pr("demo", i1.number, pr_foreign.number, "cli")
        .is_err());

    // 4. Refuses spike branch.
    let pr_spike = host.create_pr("Spike PR", "", "wip/spike-1-test", "staging")?;
    assert!(svc
        .queue_add_from_pr("demo", i1.number, pr_spike.number, "cli")
        .is_err());

    // 5. Adopts valid open draft PR targeting staging.
    let pr_ok = host.create_pr("Claude PR", "Draft impl", "claude/feat-1", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr_ok.number) {
            p.draft = true;
        }
    })?;
    let entry = svc.queue_add_from_pr("demo", i1.number, pr_ok.number, "cli")?;
    assert_eq!(entry.pr_number, Some(pr_ok.number));
    assert!(entry.pr_draft);
    assert_eq!(entry.workflow.pr_head_branch.as_deref(), Some("claude/feat-1"));
    assert_eq!(
        entry.waiting.as_deref(),
        Some(format!("PR #{} is draft", pr_ok.number).as_str())
    );

    // 6. Refuses adopting the same PR for a second issue.
    assert!(svc.queue_add_from_pr("demo", i2.number, pr_ok.number, "cli").is_err());
    Ok(())
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", super::test_git_config())
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Drover Test",
            "-c",
            "user.email=test@drover.local",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn init_bare_staging_origin(prefix: &str) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf)> {
    static TPL: std::sync::OnceLock<std::result::Result<(PathBuf, PathBuf), String>> = std::sync::OnceLock::new();
    let (tpl_origin, tpl_seed) = TPL
        .get_or_init(|| {
            let build = || -> Result<(PathBuf, PathBuf)> {
                let tpl = std::env::temp_dir().join(format!("drover-ext-pr-tpl-{}", std::process::id()));
                drop(std::fs::remove_dir_all(&tpl));
                let origin = tpl.join("origin.git");
                let seed = tpl.join("seed");
                std::fs::create_dir_all(&origin)?;
                std::fs::create_dir_all(&seed)?;
                run_git(&origin, &["init", "--bare", "-q"])?;
                run_git(&seed, &["init", "-q", "-b", "staging"])?;
                run_git(&seed, &["remote", "add", "origin", &origin.to_string_lossy()])?;
                std::fs::write(seed.join("README.md"), "base\n")?;
                run_git(&seed, &["add", "README.md"])?;
                run_git(&seed, &["commit", "-q", "-m", "base"])?;
                run_git(&seed, &["push", "-q", "origin", "staging"])?;
                Ok((origin, seed))
            };
            build().map_err(|e| format!("{e:#}"))
        })
        .as_ref()
        .map_err(|e| anyhow!("{e}"))?;

    let tmp = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let origin = tmp.join("origin.git");
    let seed = tmp.join("seed");
    let work = tmp.join("work");
    super::copy_dir_all(tpl_origin, &origin)?;
    super::copy_dir_all(tpl_seed, &seed)?;
    std::fs::create_dir_all(&work)?;
    let cfg_path = seed.join(".git/config");
    let cfg_text = std::fs::read_to_string(&cfg_path)?;
    std::fs::write(
        &cfg_path,
        cfg_text.replace(&tpl_origin.to_string_lossy().into_owned(), &origin.to_string_lossy()),
    )?;
    Ok((tmp, origin, seed, work))
}

#[test]
fn worktree_checkout_from_adopted_head_branch_fast_forwards_push_cleanly() -> Result<()> {
    let (tmp, origin, seed, work) = init_bare_staging_origin("drover-adopt-wt")?;

    // Outside agent creates & pushes `ext/agent-42` off staging.
    run_git(&seed, &["checkout", "-q", "-b", "ext/agent-42"])?;
    std::fs::write(seed.join("outside.txt"), "from outside agent\n")?;
    run_git(&seed, &["add", "outside.txt"])?;
    run_git(&seed, &["commit", "-q", "-m", "outside agent commit"])?;
    let outside_sha = run_git(&seed, &["rev-parse", "HEAD"])?;
    run_git(&seed, &["push", "-q", "origin", "ext/agent-42"])?;

    let cfg = RepoConfig {
        provider: ProviderKind::Anvil,
        slug: "demo".into(),
        clone_url: Some(origin.to_string_lossy().into_owned()),
        integration: "staging".into(),
        ..RepoConfig::default()
    };

    // Drover builds the issue-42 worktree directly from `origin/ext/agent-42`.
    let paths = crate::worktree::ensure_issue_worktree(&work, "demo", &cfg, 42, "ext/agent-42")?;
    assert_eq!(
        run_git(&paths.worktree, &["rev-parse", "--abbrev-ref", "HEAD"])?,
        "ext/agent-42"
    );
    assert_eq!(run_git(&paths.worktree, &["rev-parse", "HEAD"])?, outside_sha);
    assert_eq!(
        std::fs::read_to_string(paths.worktree.join("outside.txt"))?,
        "from outside agent\n"
    );

    // Follow-up commit in Drover's worktree fast-forward pushes to `origin/ext/agent-42` cleanly (no --force).
    std::fs::write(paths.worktree.join("followup.txt"), "fix review\n")?;
    run_git(&paths.worktree, &["add", "followup.txt"])?;
    run_git(&paths.worktree, &["commit", "-q", "-m", "follow-up fix"])?;
    let followup_sha = run_git(&paths.worktree, &["rev-parse", "HEAD"])?;
    run_git(&paths.worktree, &["push", "-q", "origin", "ext/agent-42"])?;
    assert_eq!(
        run_git(&origin, &["rev-parse", "refs/heads/ext/agent-42"])?,
        followup_sha
    );

    // Re-running ensure_issue_worktree stays on `ext/agent-42` at the pushed head.
    let paths2 = crate::worktree::ensure_issue_worktree(&work, "demo", &cfg, 42, "ext/agent-42")?;
    assert_eq!(run_git(&paths2.worktree, &["rev-parse", "HEAD"])?, followup_sha);

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn adoption_rejects_active_review_and_invalidates_prior_verdict_on_replacement_pr() -> Result<()> {
    let (svc, host, lanes, _) = harness(ProviderKind::Anvil, "demo")?;
    let issue = host.create_issue("Reviewed issue", "", &[])?;
    let pr1 = host.create_pr("Initial PR", "Fixes #1", "ext/pr-1", "staging")?;
    let pr2 = host.create_pr("Replacement PR", "Fixes #1", "ext/pr-2", "staging")?;
    svc.queue_add_from_pr("demo", issue.number, pr1.number, "cli")?;

    // Drive PR #1 through checks and start an active review lane.
    let _ = svc.drive_now(Some("demo"), "test")?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert!(
        lanes
            .list_lanes(Some("demo"))?
            .iter()
            .any(|l| l.name == "drv-demo-1-review"),
        "{:?}",
        lanes.list_lanes(Some("demo"))?
    );

    // Adopting a replacement PR while review is active MUST be refused.
    let active_err = svc
        .queue_add_from_pr("demo", issue.number, pr2.number, "cli")
        .err()
        .ok_or_else(|| anyhow!("expected rejection during active review lane"))?;
    assert!(active_err.to_string().contains("active review lane"), "{active_err:#}");
    assert_eq!(find_queue_entry(&svc, issue.number)?.pr_number, Some(pr1.number));

    // Finish review with PASS while landing is paused so PR #1 stays reviewed at its old head.
    svc.land_set_paused(Some("demo"), true, "hold merge", "owner")?;
    lanes.finish_lane("drv-demo-1-review", 0, "VERDICT: PASS")?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    let reviewed = find_queue_entry(&svc, issue.number)?;
    assert_eq!(reviewed.stage, IssueStage::Review);
    assert_eq!(reviewed.last_verdict.as_deref(), Some("PASS"));
    assert_eq!(reviewed.head_sha.as_deref(), Some(pr1.head_sha.as_str()));
    assert_eq!(reviewed.lane, None);

    // Resume landing and pre-mark checks green on PR #2 so a leaked PASS would merge immediately.
    svc.land_set_paused(Some("demo"), false, "", "owner")?;
    host.post_commit_status(&pr2.head_sha, "success", "drover/checks", "green")?;

    // Adopting replacement PR #2 invalidates the old PASS and resets stage out of Review.
    let adopted = svc.queue_add_from_pr("demo", issue.number, pr2.number, "cli")?;
    assert_eq!(adopted.pr_number, Some(pr2.number));
    assert_eq!(adopted.head_sha.as_deref(), Some(pr2.head_sha.as_str()));
    assert_eq!(adopted.last_verdict, None);
    assert_eq!(adopted.stage, IssueStage::Queued);

    // Next drive tick MUST spawn a fresh review for PR #2 and MUST NOT merge it.
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(host.with_state(|s| s.merged_prs.clone())?, Vec::new());
    assert!(
        lanes
            .list_lanes(Some("demo"))?
            .iter()
            .any(|l| l.name == "drv-demo-1-review"),
        "expected fresh review lane for replacement PR"
    );
    Ok(())
}

#[test]
fn fork_pr_is_rejected_by_adoption_auto_adopt_and_decide() -> Result<()> {
    let (svc, host, lanes, _) = harness(ProviderKind::Github, "owner/demo")?;
    let issue = host.create_issue("Fork PR issue", "", &[])?;
    let fork_pr = host.create_pr("Fork fix #1", "Fixes #1", "ext/fork-fix", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&fork_pr.number) {
            p.same_repo = false;
            p.issue = Some(issue.number);
        }
    })?;

    // Explicit --from-pr adoption refuses fork PRs.
    let err = svc
        .queue_add_from_pr("demo", issue.number, fork_pr.number, "cli")
        .err()
        .ok_or_else(|| anyhow!("expected fork PR refusal"))?;
    assert!(err.to_string().contains("fork or unverified"), "{err:#}");

    // Auto-adopt ignores fork PRs on first tick AND on subsequent ticks after impl starts.
    svc.queue_add("demo", issue.number, "owner")?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(
        lanes.list_lanes(Some("demo"))?.first().map(|l| l.name.as_str()),
        Some("drv-demo-1-impl")
    );
    assert_eq!(find_queue_entry(&svc, issue.number)?.pr_number, None);

    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(find_queue_entry(&svc, issue.number)?.pr_number, None);

    // Direct flow decision also refuses any tracked fork PR before checks/review/merge.
    let live_fork = host.get_pr(fork_pr.number)?;
    let entry = find_queue_entry(&svc, issue.number)?;
    let action = crate::flow::decide(
        &crate::flow::IssueFacts {
            entry,
            pr: Some(live_fork),
            checks: crate::model::CheckState::None,
            lane_live: false,
            open_ask: false,
            integration: "staging".into(),
            max_rounds: 3,
            pre_impl: None,
            verify: false,
            behind: false,
            overlap: None,
            now: 0,
        },
        true,
        &std::collections::HashSet::new(),
    );
    match action {
        crate::flow::FlowAction::Wait { reason } => {
            assert!(reason.contains("fork or unverified"), "{reason}");
        }
        other => return Err(anyhow!("expected fork PR Wait refusal, got {other:?}")),
    }
    Ok(())
}

#[test]
fn run_checks_refuses_when_checked_out_head_mismatches_pr_head_sha() -> Result<()> {
    let (tmp, origin, _seed, work) = init_bare_staging_origin("drover-head-mismatch")?;

    let mut cfg = Config::default();
    cfg.repo.insert(
        "demo".into(),
        RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "demo".into(),
            clone_url: Some(origin.to_string_lossy().into_owned()),
            integration: "staging".into(),
            check_cmd: Some("true".into()),
            ..RepoConfig::default()
        },
    );
    let host = FakeHost::new();
    let host_factory = host.clone();
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(crate::drive::GitWorktreeManager { work_dir: work }),
        Arc::new(move |_| Ok(Box::new(host_factory.clone()))),
    );
    let issue = host.create_issue("Missing remote branch", "", &[])?;
    // Branch does not exist on `origin`, so worktree prep falls back to `origin/staging` with a different SHA.
    let pr = host.create_pr("Unpushed branch", "Fixes #1", "ext/missing-branch", "staging")?;
    svc.queue_add_from_pr("demo", issue.number, pr.number, "cli")?;

    let reports = svc.drive_now(Some("demo"), "test")?;
    let actions: Vec<String> = reports.into_iter().flat_map(|r| r.actions).collect();
    assert!(
        actions.iter().any(|a| a.contains("refused checks: worktree HEAD")),
        "{actions:?}"
    );
    assert!(
        host.with_state(|s| s.checks.clone())?.is_empty(),
        "must not post commit status against an unverified checkout"
    );
    let entry = find_queue_entry(&svc, issue.number)?;
    assert!(
        entry
            .waiting
            .as_deref()
            .is_some_and(|w| w.contains("refused checks: worktree HEAD")),
        "{:?}",
        entry.waiting
    );

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn auto_adopt_assigns_shared_pr_to_at_most_one_issue_in_single_tick() -> Result<()> {
    let (svc, host, lanes, _) = harness(ProviderKind::Anvil, "demo")?;
    let i1 = host.create_issue("Issue one", "", &[])?;
    let i2 = host.create_issue("Issue two", "", &[])?;
    svc.queue_add("demo", i1.number, "owner")?;
    svc.queue_add("demo", i2.number, "owner")?;

    // Single PR closes both #1 and #2 while two slots are available.
    let shared = host.create_pr("Shared fix", "Fixes #1\nCloses #2", "ext/shared-pr", "staging")?;
    let _ = svc.drive_now(Some("demo"), "test")?;

    let e1 = find_queue_entry(&svc, i1.number)?;
    let e2 = find_queue_entry(&svc, i2.number)?;
    assert_eq!(e1.pr_number, Some(shared.number));
    assert_eq!(e2.pr_number, None);
    assert_eq!(e2.stage, IssueStage::Impl);
    assert!(
        lanes
            .list_lanes(Some("demo"))?
            .iter()
            .any(|l| l.name == "drv-demo-2-impl"),
        "{:?}",
        lanes.list_lanes(Some("demo"))?
    );

    // Second tick must keep issue #2 from stealing issue #1's PR.
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(find_queue_entry(&svc, i2.number)?.pr_number, None);
    Ok(())
}

fn open_two_pr_adopt_ask() -> Result<(DroverService, FakeHost, u64, u64, u64, u64, String)> {
    let (svc, host, _, _) = harness(ProviderKind::Anvil, "demo")?;
    let i1 = host.create_issue("Primary issue", "", &[])?;
    let i2 = host.create_issue("Other issue", "", &[])?;
    svc.queue_add("demo", i1.number, "owner")?;
    let pr_a = host.create_pr("Attempt A", "Closes #1", "t3/try-a", "staging")?;
    let pr_b = host.create_pr("Attempt B", "Fixes #1", "codex/try-b", "staging")?;

    let _ = svc.drive_now(Some("demo"), "test")?;
    let ask = svc
        .list_asks(Some("demo"), true)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("missing pr-adopt ask"))?;
    Ok((svc, host, i1.number, i2.number, pr_a.number, pr_b.number, ask.id))
}

#[test]
fn pr_adopt_ask_rejects_unoffered_and_invalid_live_prs() -> Result<()> {
    let (svc, host, i1, _i2, pr_a, _pr_b, ask_id) = open_two_pr_adopt_ask()?;

    // Reject arbitrary unoffered PR number and spoofed branch suffix on an offered PR.
    assert!(svc.answer_ask(&ask_id, "Adopt PR #999 (fake/branch)", "owner").is_err());
    assert!(svc
        .answer_ask(&ask_id, &format!("Adopt PR #{pr_a} (spoofed/branch)"), "owner")
        .is_err());

    // Reject when offered PR became closed.
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr_a) {
            p.state = "closed".into();
        }
    })?;
    assert!(svc.answer_ask(&ask_id, "1", "owner").is_err());

    // Reject when offered PR retargeted away from integration branch (`BASE_MISMATCH`).
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr_a) {
            p.state = "open".into();
            p.base_branch = "main".into();
        }
    })?;
    let base_err = svc
        .answer_ask(&ask_id, "1", "owner")
        .err()
        .ok_or_else(|| anyhow!("expected BASE_MISMATCH"))?;
    assert!(base_err.to_string().contains("BASE_MISMATCH"), "{base_err:#}");

    // Reject when offered PR is from a fork (`same_repo == false`).
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr_a) {
            p.base_branch = "staging".into();
            p.same_repo = false;
        }
    })?;
    assert!(svc.answer_ask(&ask_id, "1", "owner").is_err());

    assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 1);
    let still_waiting = find_queue_entry(&svc, i1)?;
    assert_eq!(still_waiting.stage, IssueStage::WaitingAsk);
    assert_eq!(still_waiting.pr_number, None);
    Ok(())
}

#[test]
fn pr_adopt_ask_rejects_claimed_pr_and_stores_live_host_fields() -> Result<()> {
    let (svc, host, i1, i2, pr_a, pr_b, ask_id) = open_two_pr_adopt_ask()?;

    // Reject when offered PR was already adopted by another issue.
    svc.queue_add_from_pr("demo", i2, pr_a, "cli")?;
    assert!(svc.answer_ask(&ask_id, "1", "owner").is_err());
    assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 1);
    assert_eq!(find_queue_entry(&svc, i1)?.pr_number, None);

    // Valid answer adopts PR #B using its live host head_sha and branch.
    let live_sha = "b".repeat(40);
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr_b) {
            p.head_sha.clone_from(&live_sha);
        }
    })?;
    svc.answer_ask(&ask_id, "2", "owner")?;
    let adopted = find_queue_entry(&svc, i1)?;
    assert_eq!(adopted.stage, IssueStage::Queued);
    assert_eq!(adopted.pr_number, Some(pr_b));
    assert_eq!(adopted.head_sha.as_deref(), Some(live_sha.as_str()));
    assert_eq!(adopted.workflow.pr_head_branch.as_deref(), Some("codex/try-b"));
    Ok(())
}

#[test]
fn older_adopted_pr_outside_list_page_is_fetched_by_number_and_waits_on_lookup_failure() -> Result<()> {
    let (svc, host, lanes, _) = harness(ProviderKind::Anvil, "demo")?;
    let i1 = host.create_issue("Older PR issue", "", &[])?;
    let i2 = host.create_issue("Lookup failure issue", "", &[])?;
    let older_pr = host.create_pr("Old PR", "Fixes #1", "ext/older-1", "staging")?;
    let missing_pr = host.create_pr("Flaky PR", "Fixes #2", "ext/flaky-2", "staging")?;
    svc.queue_add_from_pr("demo", i1.number, older_pr.number, "cli")?;
    svc.queue_add_from_pr("demo", i2.number, missing_pr.number, "cli")?;

    // Push two newer closed PRs and bound `list_prs` to 2; `list_open_prs` still discovers `older_pr`,
    // while marking `missing_pr` closed forces `get_pr` fallback and simulates a host lookup failure.
    let newer_a = host.create_pr("Newer A", "", "ext/newer-a", "staging")?;
    let newer_b = host.create_pr("Newer B", "", "ext/newer-b", "staging")?;
    host.with_state(|s| {
        s.list_prs_limit = Some(2);
        for num in [newer_a.number, newer_b.number, missing_pr.number] {
            if let Some(pr) = s.prs.get_mut(&num) {
                pr.state = "closed".into();
            }
        }
        s.fail_get_pr.insert(missing_pr.number);
    })?;

    let reports = svc.drive_now(Some("demo"), "test")?;
    let actions: Vec<String> = reports.into_iter().flat_map(|r| r.actions).collect();
    // Neither issue may spawn an impl lane!
    assert!(
        !lanes
            .list_lanes(Some("demo"))?
            .iter()
            .any(|l| l.role.as_deref() == Some("impl")),
        "{:?}",
        lanes.list_lanes(Some("demo"))?
    );
    // Older open PR behind newer closed PRs was discovered via `list_open_prs` and passed checks.
    assert!(
        actions
            .iter()
            .any(|a| a.contains(&format!("PR #{} checks passed", older_pr.number))),
        "{actions:?}"
    );
    // Missing non-open PR waited cleanly on `get_pr` lookup failure without clearing pr_number or spawning impl.
    let e2 = find_queue_entry(&svc, i2.number)?;
    assert_eq!(e2.pr_number, Some(missing_pr.number));
    assert_eq!(e2.stage, IssueStage::Queued);
    assert!(
        e2.waiting
            .as_deref()
            .is_some_and(|w| w.contains(&format!("PR #{} lookup failed", missing_pr.number))),
        "{:?}",
        e2.waiting
    );
    Ok(())
}

struct HookedPrepareWorktree {
    hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl HookedPrepareWorktree {
    fn new(hook: impl FnOnce() + Send + 'static) -> Self {
        Self {
            hook: Mutex::new(Some(Box::new(hook))),
        }
    }
}

impl WorktreeManager for HookedPrepareWorktree {
    fn prepare(&self, repo: &str, _: &RepoConfig, issue: u64, _: &str) -> Result<PathBuf> {
        if let Ok(mut guard) = self.hook.lock() {
            if let Some(f) = guard.take() {
                f();
            }
        }
        Ok(PathBuf::from(format!("/tmp/test-wt/{repo}/issue-{issue}")))
    }

    fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }

    fn prepare_job(&self, repo: &str, _: &RepoConfig, job: &str) -> Result<PathBuf> {
        Ok(PathBuf::from(format!("/tmp/test-wt/{repo}/job-{job}")))
    }
}

fn assert_stale_drive_guards_reject(
    svc: &DroverService,
    issue_num: u64,
    mut stale_entry: crate::model::QueueEntry,
    stale_expected: &crate::db::ExpectedPrState,
) -> Result<()> {
    stale_entry.waiting = Some("stale wait".into());
    svc.with_store_ro(|s| {
        assert!(!s.queue_save_drive_expected(&stale_entry, stale_expected)?);
        assert!(!s.queue_save_drive_wait(&stale_entry, IssueStage::Queued, stale_expected, false, false)?);
        let opts = ["Continue".to_string()];
        let pending = crate::db::PendingDriveAsk::Standard {
            kind: "owner",
            question: "stale ask?",
            options: &opts,
            waiting: Some("waiting"),
        };
        let ev = ("stale-event", serde_json::json!({}));
        assert!(s
            .queue_save_drive_with_ask_expected(&mut stale_entry, stale_expected, Some(pending), None, &[ev], "drive")?
            .is_none());
        assert!(s
            .queue_claim_spawn(
                "demo",
                issue_num,
                IssueStage::Queued,
                IssueStage::Impl,
                stale_expected,
                &std::collections::HashSet::new(),
            )?
            .is_none());
        stale_entry.stage = IssueStage::Queued;
        stale_entry.lane = Some("drv-demo-1-impl".into());
        assert!(!s.queue_commit_spawn(
            &stale_entry,
            stale_expected,
            Some(("spawn-impl", &serde_json::json!({}))),
            "drive"
        )?);
        Ok::<(), anyhow::Error>(())
    })??;
    Ok(())
}

#[test]
fn concurrent_adoption_during_impl_prep_aborts_stale_spawn_and_saves() -> Result<()> {
    let mut cfg = Config::default();
    cfg.repo.insert(
        "demo".into(),
        RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "demo".into(),
            integration: "staging".into(),
            check_cmd: Some("true".into()),
            max_in_flight: 4,
            ..RepoConfig::default()
        },
    );
    let host = FakeHost::new();
    let issue = host.create_issue("Concurrent adopt issue", "", &[])?;
    let pr = host.create_pr("Unlinked work", "WIP", "ext/adopted-mid-tick", "staging")?;
    let (pr_num, issue_num) = (pr.number, issue.number);

    let svc_slot: Arc<Mutex<Option<std::sync::Weak<DroverService>>>> = Arc::new(Mutex::new(None));
    let svc_slot_hook = svc_slot.clone();
    let worktrees = Arc::new(HookedPrepareWorktree::new(move || {
        let svc = svc_slot_hook
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().and_then(std::sync::Weak::upgrade));
        if let Some(svc) = svc {
            drop(svc.queue_add_from_pr("demo", issue_num, pr_num, "owner"));
        }
    }));
    let lanes = Arc::new(FakeLaneRunner::new());
    let host_factory = host.clone();
    let svc = Arc::new(DroverService::with_components(
        cfg,
        Store::open_memory()?,
        lanes.clone(),
        worktrees,
        Arc::new(move |_| Ok(Box::new(host_factory.clone()))),
    ));
    if let Ok(mut guard) = svc_slot.lock() {
        *guard = Some(Arc::downgrade(&svc));
    }

    svc.queue_add("demo", issue_num, "owner")?;
    let stale_before = find_queue_entry(&svc, issue_num)?;
    let stale_expected = crate::db::ExpectedPrState::from_entry(&stale_before);

    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(lanes.list_lanes(Some("demo"))?, Vec::new());
    let after = find_queue_entry(&svc, issue_num)?;
    assert_eq!(after.stage, IssueStage::Queued);
    assert_eq!(after.pr_number, Some(pr.number));
    assert_eq!(after.workflow.pr_head_branch.as_deref(), Some("ext/adopted-mid-tick"));
    assert_eq!(after.head_sha.as_deref(), Some(pr.head_sha.as_str()));

    assert_stale_drive_guards_reject(&svc, issue_num, stale_before, &stale_expected)?;
    assert_eq!(svc.list_asks(Some("demo"), true)?, Vec::new());
    let final_entry = find_queue_entry(&svc, issue_num)?;
    assert_eq!(final_entry.pr_number, Some(pr.number));
    assert_eq!(final_entry.lane, None);
    Ok(())
}

struct RealGitHarness {
    tmp: PathBuf,
    seed: PathBuf,
    work: PathBuf,
    rcfg: RepoConfig,
    svc: DroverService,
    host: FakeHost,
    lanes: Arc<FakeLaneRunner>,
}

fn real_git_harness(
    prefix: &str,
    roles: Vec<String>,
    update_before_review: bool,
    serialize_overlaps: bool,
) -> Result<RealGitHarness> {
    let (tmp, origin, seed, work) = init_bare_staging_origin(prefix)?;
    let rcfg = RepoConfig {
        provider: ProviderKind::Anvil,
        slug: "demo".into(),
        clone_url: Some(origin.to_string_lossy().into_owned()),
        integration: "staging".into(),
        check_cmd: Some("true".into()),
        max_in_flight: 4,
        roles,
        update_before_review,
        serialize_overlaps,
        ..RepoConfig::default()
    };
    let mut cfg = Config::default();
    cfg.repo.insert("demo".into(), rcfg.clone());
    let host = FakeHost::new();
    let host_factory = host.clone();
    let lanes = Arc::new(FakeLaneRunner::new());
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        lanes.clone(),
        Arc::new(crate::drive::GitWorktreeManager { work_dir: work.clone() }),
        Arc::new(move |_| Ok(Box::new(host_factory.clone()))),
    );
    Ok(RealGitHarness {
        tmp,
        seed,
        work,
        rcfg,
        svc,
        host,
        lanes,
    })
}

fn push_commit(seed: &Path, branch: &str, base: Option<&str>, file: &str, content: &str, msg: &str) -> Result<String> {
    if let Some(start) = base {
        run_git(seed, &["checkout", "-q", "-B", branch, start])?;
    } else {
        run_git(seed, &["checkout", "-q", branch])?;
    }
    std::fs::write(seed.join(file), content)?;
    run_git(seed, &["add", file])?;
    run_git(seed, &["commit", "-q", "-m", msg])?;
    let sha = run_git(seed, &["rev-parse", "HEAD"])?;
    run_git(seed, &["push", "-q", "origin", branch])?;
    Ok(sha)
}

fn assert_waiting_contains(svc: &DroverService, issue: u64, needles: &[&str]) -> Result<()> {
    let entry = find_queue_entry(svc, issue)?;
    for needle in needles {
        assert!(
            entry.waiting.as_deref().is_some_and(|w| w.contains(needle)),
            "expected waiting to contain `{needle}`, got {:?}",
            entry.waiting
        );
    }
    Ok(())
}

fn verify_and_fix_checkout_refusal(h: &RealGitHarness, issue_num: u64, wt: &Path) -> Result<()> {
    std::fs::remove_file(wt.join("untracked.txt"))?;
    let _ = h.svc.drive_now(Some("demo"), "test")?; // checks pass
    let _ = h.svc.drive_now(Some("demo"), "test")?; // review spawns
    h.lanes.finish_lane("drv-demo-1-review", 0, "VERDICT: PASS")?;
    std::fs::write(wt.join("untracked.txt"), "dirty verify\n")?;
    let _ = h.svc.drive_now(Some("demo"), "test")?; // harvests PASS, refuses verify
    assert_eq!(h.lanes.list_lanes(Some("demo"))?, Vec::new());
    assert_waiting_contains(&h.svc, issue_num, &["refused verify:", "uncommitted changes"])?;

    std::fs::remove_file(wt.join("untracked.txt"))?;
    let _ = h.svc.drive_now(Some("demo"), "test")?; // verify spawns
    h.lanes.finish_lane("drv-demo-1-verify", 0, "VERDICT: FAIL")?;
    run_git(wt, &["checkout", "-q", "origin/staging"])?;
    std::fs::write(wt.join("README.md"), "dirty wrong head\n")?;
    // Any fix against a dirty checkout passes the ownership guard first (#238), which refuses it.
    let _ = h.svc.drive_now(Some("demo"), "test")?; // harvests FAIL, refuses fix
    assert_eq!(h.lanes.list_lanes(Some("demo"))?, Vec::new());
    assert_waiting_contains(&h.svc, issue_num, &["update blocked by local edits", "not an idle fix"])
}

#[test]
fn review_verify_checks_and_fix_refuse_wrong_or_dirty_checkout() -> Result<()> {
    let h = real_git_harness(
        "drover-checkout-guard",
        vec!["review".into(), "verify".into()],
        false,
        false,
    )?;
    let sha_a = push_commit(&h.seed, "ext/adopted-pr", Some("staging"), "feature.txt", "v1\n", "v1")?;

    let issue = h.host.create_issue("Guarded checkout issue", "Check clean HEAD", &[])?;
    let pr = h
        .host
        .create_pr("Adopted PR", "Fixes #1", "ext/adopted-pr", "staging")?;
    h.host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.head_sha.clone_from(&sha_a);
        }
    })?;
    h.host.post_commit_status(&sha_a, "success", "drover/checks", "green")?;
    h.svc.queue_add_from_pr("demo", issue.number, pr.number, "cli")?;

    // 1. Existing dirty worktree on `staging` prevents switching: review MUST be refused.
    let wt = crate::worktree::ensure_issue_worktree(&h.work, "demo", &h.rcfg, issue.number, "staging")?.worktree;
    std::fs::write(wt.join("README.md"), "dirty staging\n")?;
    let _ = h.svc.drive_now(Some("demo"), "test")?;
    assert_eq!(h.lanes.list_lanes(Some("demo"))?, Vec::new());
    assert_waiting_contains(&h.svc, issue.number, &["refused review: worktree HEAD"])?;

    // 2. Dirty worktree at exact `sha_a` MUST still refuse review.
    run_git(&wt, &["checkout", "--", "README.md"])?;
    let _ = crate::worktree::ensure_issue_worktree(&h.work, "demo", &h.rcfg, issue.number, "ext/adopted-pr")?;
    std::fs::write(wt.join("untracked.txt"), "dirty\n")?;
    let _ = h.svc.drive_now(Some("demo"), "test")?;
    assert_eq!(h.lanes.list_lanes(Some("demo"))?, Vec::new());
    assert_waiting_contains(&h.svc, issue.number, &["refused review:", "uncommitted changes"])?;

    // 3. Push commit B without checks; dirty worktree at exact `sha_b` MUST refuse local checks.
    let sha_b = push_commit(&h.seed, "ext/adopted-pr", None, "feature.txt", "v2\n", "v2")?;
    h.host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.head_sha.clone_from(&sha_b);
        }
    })?;
    std::fs::remove_file(wt.join("untracked.txt"))?;
    let _ = crate::worktree::ensure_issue_worktree(&h.work, "demo", &h.rcfg, issue.number, "ext/adopted-pr")?;
    std::fs::write(wt.join("untracked.txt"), "dirty checks\n")?;
    let _ = h.svc.drive_now(Some("demo"), "test")?;
    assert!(h.host.with_state(|s| !s.checks.contains_key(&sha_b))?);
    assert_waiting_contains(&h.svc, issue.number, &["refused checks:", "uncommitted changes"])?;

    verify_and_fix_checkout_refusal(&h, issue.number, &wt)?;
    drop(std::fs::remove_dir_all(&h.tmp));
    Ok(())
}

#[test]
fn start_fresh_allocates_distinct_branch_when_default_is_declined() -> Result<()> {
    let (svc, host, lanes, worktrees) = harness(ProviderKind::Anvil, "demo")?;
    let issue = host.create_issue("Declined default branch", "", &[])?;
    svc.queue_add("demo", issue.number, "owner")?;

    let pr_default = host.create_pr("Old default PR", "Fixes #1", "drover/issue-1", "staging")?;
    let pr_alt = host.create_pr("Alt PR", "Closes #1", "ext/alt-1", "staging")?;

    let _ = svc.drive_now(Some("demo"), "test")?;
    let ask = svc
        .list_asks(Some("demo"), true)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("expected pr-adopt ask"))?;
    svc.answer_ask(&ask.id, START_FRESH_PR_OPTION, "owner")?;

    let after_answer = find_queue_entry(&svc, issue.number)?;
    assert!(after_answer.workflow.skip_auto_adopt);
    assert_eq!(
        after_answer.workflow.impl_branch.as_deref(),
        Some("drover/issue-1-fresh-2")
    );
    assert!(after_answer.workflow.declined_prs.contains(&pr_default.number));
    assert!(after_answer.workflow.declined_prs.contains(&pr_alt.number));

    // Next tick spawns impl on the distinct fresh branch, never reusing `drover/issue-1`.
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(
        worktrees.prepared_branches(),
        vec![("demo".into(), issue.number, "drover/issue-1-fresh-2".into())]
    );
    let spawned = lanes
        .list_lanes(Some("demo"))?
        .into_iter()
        .find(|l| l.name == "drv-demo-1-impl")
        .ok_or_else(|| anyhow!("missing impl lane"))?;
    assert!(lanes.read_lane(&spawned.name, 50).is_ok(), "lane should be live");
    // Declined PR on `drover/issue-1` remains visible as an external PR while impl works on `-fresh-2`.
    let snap = svc.status()?;
    let demo = snap
        .repos
        .iter()
        .find(|r| r.name == "demo")
        .ok_or_else(|| anyhow!("missing demo repo"))?;
    assert!(
        demo.external_prs.iter().any(|p| p.number == pr_default.number),
        "{:?}",
        demo.external_prs
    );

    // Once impl opens a PR on `drover/issue-1-fresh-2`, subsequent drive matches and tracks it.
    let fresh_pr = host.create_pr("Fresh impl PR", "Fixes #1", "drover/issue-1-fresh-2", "staging")?;
    lanes.finish_lane("drv-demo-1-impl", 0, "done")?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    let tracked = find_queue_entry(&svc, issue.number)?;
    assert_eq!(tracked.pr_number, Some(fresh_pr.number));
    assert_eq!(
        tracked.workflow.pr_head_branch.as_deref(),
        Some("drover/issue-1-fresh-2")
    );
    Ok(())
}

fn queue_green_body_only_issue(
    h: &RealGitHarness,
    issue_title: &str,
    pr_title: &str,
    keyword: &str,
    branch: &str,
    sha: &str,
) -> Result<(u64, u64)> {
    let issue = h.host.create_issue(issue_title, "", &[])?;
    h.svc.queue_add("demo", issue.number, "owner")?;
    let body = format!("{keyword} #{}", issue.number);
    let pr = h.host.create_pr(pr_title, &body, branch, "staging")?;
    h.host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.head_sha = sha.to_string();
            p.issue = None;
        }
    })?;
    h.host.post_commit_status(sha, "success", "drover/checks", "green")?;
    Ok((issue.number, pr.number))
}

#[test]
fn auto_adopt_body_only_pr_enforces_update_before_review_and_serialize_overlaps() -> Result<()> {
    let h = real_git_harness("drover-adopt-facts", Vec::new(), true, true)?;
    let sha1 = push_commit(
        &h.seed,
        "ext/body-only-1",
        Some("staging"),
        "shared.txt",
        "pr1\n",
        "pr 1",
    )?;
    let _ = push_commit(&h.seed, "staging", None, "staging.txt", "moved\n", "advance staging")?;

    // Part A: Body-only auto-adopted PR behind staging triggers `Update` in the same tick instead of review.
    let (i1, pr1) = queue_green_body_only_issue(
        &h,
        "First body-only issue",
        "Unrelated title",
        "Closes",
        "ext/body-only-1",
        &sha1,
    )?;
    let actions: Vec<String> = h
        .svc
        .drive_now(Some("demo"), "test")?
        .into_iter()
        .flat_map(|r| r.actions)
        .collect();
    assert!(
        actions.iter().any(|a| a.contains(&format!("PR #{pr1} pure-update"))),
        "{actions:?}"
    );
    assert_eq!(h.lanes.list_lanes(Some("demo"))?, Vec::new());
    let updated_sha1 = find_queue_entry(&h.svc, i1)?
        .head_sha
        .ok_or_else(|| anyhow!("missing updated head_sha after pure-update"))?;
    assert_ne!(updated_sha1, sha1);
    h.host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr1) {
            p.head_sha.clone_from(&updated_sha1);
        }
    })?;

    // Part B: Second body-only auto-adopted PR (up to date with staging) touches `shared.txt` -> waits on overlap.
    let sha2 = push_commit(
        &h.seed,
        "ext/body-only-2",
        Some("staging"),
        "shared.txt",
        "pr2\n",
        "pr 2",
    )?;
    let (i2, pr2) = queue_green_body_only_issue(
        &h,
        "Overlapping body-only issue",
        "Another unrelated title",
        "Resolves",
        "ext/body-only-2",
        &sha2,
    )?;
    let _ = h.svc.drive_now(Some("demo"), "test")?;
    assert_eq!(find_queue_entry(&h.svc, i2)?.pr_number, Some(pr2));
    assert_waiting_contains(&h.svc, i2, &["#1", "shared.txt"])?;
    assert!(!h.lanes.list_lanes(Some("demo"))?.iter().any(|l| l.issue == Some(i2)));

    drop(std::fs::remove_dir_all(&h.tmp));
    Ok(())
}

#[test]
fn older_open_pr_behind_closed_prs_is_discovered_by_auto_adopt_and_status() -> Result<()> {
    let (svc, host, lanes, _) = harness(ProviderKind::Anvil, "demo")?;
    let issue = host.create_issue("Older open PR issue", "", &[])?;
    svc.queue_add("demo", issue.number, "owner")?;

    let older_open = host.create_pr("Older work", "Closes #1", "ext/older-open", "staging")?;
    let older_unlinked = host.create_pr("Older external", "Misc", "ext/older-ext", "staging")?;
    let mut closed_nums = Vec::new();
    for idx in 1..=5 {
        let pr = host.create_pr(&format!("Closed {idx}"), "", &format!("ext/closed-{idx}"), "staging")?;
        closed_nums.push(pr.number);
    }
    host.with_state(|s| {
        s.list_prs_limit = Some(2);
        for num in closed_nums {
            if let Some(pr) = s.prs.get_mut(&num) {
                pr.state = "closed".into();
            }
        }
    })?;

    // Status uses `list_open_prs` and surfaces both older open PRs despite the `list_prs` cap.
    let snap = svc.status()?;
    let demo = snap
        .repos
        .iter()
        .find(|r| r.name == "demo")
        .ok_or_else(|| anyhow!("missing demo repo"))?;
    let ext_nums: Vec<u64> = demo.external_prs.iter().map(|p| p.number).collect();
    assert!(ext_nums.contains(&older_open.number), "{ext_nums:?}");
    assert!(ext_nums.contains(&older_unlinked.number), "{ext_nums:?}");

    // Drive uses `list_open_prs` and automatically adopts `older_open` without spawning a duplicate impl lane.
    let _ = svc.drive_now(Some("demo"), "test")?;
    let entry = find_queue_entry(&svc, issue.number)?;
    assert_eq!(entry.pr_number, Some(older_open.number));
    assert!(
        !lanes
            .list_lanes(Some("demo"))?
            .iter()
            .any(|l| l.role.as_deref() == Some("impl")),
        "{:?}",
        lanes.list_lanes(Some("demo"))?
    );
    Ok(())
}

#[test]
fn own_branch_draft_pr_by_non_owner_is_tracked_after_impl_harvest() -> Result<()> {
    let (svc, host, lanes, _) = harness(ProviderKind::Github, "some-org/demo")?;
    let issue = host.create_issue("Org draft PR issue", "", &[])?;
    svc.queue_add("demo", issue.number, "owner")?;

    // Tick 1: spawns impl lane on `drover/issue-1`.
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(
        lanes.list_lanes(Some("demo"))?.first().map(|l| l.name.as_str()),
        Some("drv-demo-1-impl")
    );

    // Impl lane opens a draft PR on drover's own branch authored by a human org member (`guy`), then finishes.
    let pr = host.create_pr("Implement #1", "Fixes #1", "drover/issue-1", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.draft = true;
            p.author = Some("guy".into());
        }
    })?;
    lanes.finish_lane("drv-demo-1-impl", 0, "opened draft PR")?;

    // Tick 2 & 3: harvest must recognize drover's own draft PR (no failed impl attempt or retry backoff).
    let _ = svc.drive_now(Some("demo"), "test")?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    let entry = find_queue_entry(&svc, issue.number)?;
    assert_eq!(entry.pr_number, Some(pr.number));
    assert!(entry.pr_draft);
    assert_eq!(entry.workflow.impl_attempts, 0);
    assert_eq!(
        entry.waiting.as_deref(),
        Some(format!("PR #{} is draft", pr.number).as_str())
    );
    assert!(
        lanes.list_lanes(Some("demo"))?.is_empty(),
        "must not respawn impl while own draft PR exists: {:?}",
        lanes.list_lanes(Some("demo"))?
    );

    // Once marked ready, the next drive tick advances normally.
    svc.mark_pr_ready("demo", pr.number, "owner")?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    let ready = find_queue_entry(&svc, issue.number)?;
    assert!(!ready.pr_draft);
    assert_eq!(ready.stage, IssueStage::Checking);
    Ok(())
}

#[test]
fn stored_fresh_impl_branch_draft_pr_by_non_owner_is_tracked_after_impl_harvest() -> Result<()> {
    let (svc, host, lanes, _) = harness(ProviderKind::Github, "some-org/demo")?;
    let issue = host.create_issue("Fresh branch draft PR issue", "", &[])?;
    svc.queue_add("demo", issue.number, "owner")?;

    let _pr_a = host.create_pr("Candidate A", "Fixes #1", "drover/issue-1", "staging")?;
    let _pr_b = host.create_pr("Candidate B", "Closes #1", "ext/candidate-b", "staging")?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    let ask = svc
        .list_asks(Some("demo"), true)?
        .into_iter()
        .find(|a| a.kind == "pr-adopt")
        .ok_or_else(|| anyhow!("missing pr-adopt ask"))?;
    let _ = svc.answer_ask(&ask.id, START_FRESH_PR_OPTION, "owner")?;

    // Tick spawns impl on the persisted fresh branch `drover/issue-1-fresh-2`.
    let _ = svc.drive_now(Some("demo"), "test")?;
    let fresh_branch = find_queue_entry(&svc, issue.number)?
        .workflow
        .impl_branch
        .ok_or_else(|| anyhow!("missing persisted impl_branch"))?;
    assert_eq!(fresh_branch, "drover/issue-1-fresh-2");

    // Fresh impl opens a draft PR authored by `guy` on `drover/issue-1-fresh-2` and finishes.
    let fresh_pr = host.create_pr("Fresh draft", "Fixes #1", &fresh_branch, "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&fresh_pr.number) {
            p.draft = true;
            p.author = Some("guy".into());
        }
    })?;
    lanes.finish_lane("drv-demo-1-impl", 0, "opened fresh draft PR")?;

    let _ = svc.drive_now(Some("demo"), "test")?;
    let entry = find_queue_entry(&svc, issue.number)?;
    assert_eq!(entry.pr_number, Some(fresh_pr.number));
    assert!(entry.pr_draft);
    assert_eq!(entry.workflow.impl_attempts, 0);
    assert_eq!(
        entry.waiting.as_deref(),
        Some(format!("PR #{} is draft", fresh_pr.number).as_str())
    );
    Ok(())
}

#[test]
fn status_caches_open_prs_reuses_drive_snapshot_and_invalidates_on_mutation() -> Result<()> {
    let (svc, host, _, _) = harness(ProviderKind::Github, "some-org/demo")?;
    let pr1 = host.create_pr("External draft", "WIP", "ext/draft-1", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr1.number) {
            p.draft = true;
        }
    })?;

    // Two consecutive status calls reuse the short-TTL cache (only 1 host `list_open_prs` call).
    let snap1 = svc.status()?;
    let snap2 = svc.status()?;
    assert_eq!(host.with_state(|s| s.list_open_prs_calls)?, 1);
    assert_eq!(snap1.repos.first().map(|r| r.external_prs.len()), Some(1));
    assert_eq!(snap2.repos.first().map(|r| r.external_prs.len()), Some(1));

    // A drive tick refreshes the cache directly; subsequent `status()` reuses that snapshot with 0 extra calls.
    let pr2 = host.create_pr("Second external", "", "ext/ready-2", "staging")?;
    let _ = svc.drive_now(Some("demo"), "test")?;
    assert_eq!(host.with_state(|s| s.list_open_prs_calls)?, 2);
    let snap3 = svc.status()?;
    assert_eq!(host.with_state(|s| s.list_open_prs_calls)?, 2);
    let ext_nums: Vec<u64> = snap3
        .repos
        .first()
        .map_or_default(|r| r.external_prs.iter().map(|p| p.number).collect());
    assert_eq!(ext_nums, vec![pr1.number, pr2.number]);

    // Mutating a PR via service invalidates the cache so the next `status()` reflects the live state.
    svc.mark_pr_ready("demo", pr1.number, "owner")?;
    let snap4 = svc.status()?;
    assert_eq!(host.with_state(|s| s.list_open_prs_calls)?, 3);
    let pr1_after = snap4
        .repos
        .first()
        .and_then(|r| r.external_prs.iter().find(|p| p.number == pr1.number))
        .ok_or_else(|| anyhow!("missing pr1 in status"))?;
    assert!(!pr1_after.draft);

    // Zero TTL (expired cache) always re-fetches from the host.
    let svc_no_cache = svc.with_open_prs_cache_ttl_for_test(Duration::ZERO);
    let _ = svc_no_cache.status()?;
    let _ = svc_no_cache.status()?;
    assert_eq!(host.with_state(|s| s.list_open_prs_calls)?, 5);
    Ok(())
}

fn seed_tracked_pr_with_stale_workflow() -> Result<(DroverService, FakeHost, u64, crate::model::HostPr)> {
    let mut cfg = Config::default();
    cfg.repo.insert(
        "demo".into(),
        RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "demo".into(),
            integration: "staging".into(),
            check_cmd: Some("true".into()),
            ..RepoConfig::default()
        },
    );
    let host = FakeHost::new();
    let issue = host.create_issue("Replaced PR issue", "", &[])?;
    let old_pr = host.create_pr("Old PR", "Fixes #1", "drover/issue-1", "staging")?;
    let store = Store::open_memory()?;
    let mut entry = store.queue_add_from_pr("demo", issue.number, Some(&issue.title), None, &[], &old_pr, "test")?;
    entry.workflow.verify = Some(StageVerdict {
        sha: old_pr.head_sha.clone(),
        pass: true,
    });
    entry.workflow.update_conflict = Some(UpdateConflict {
        head: old_pr.head_sha.clone(),
        files: vec!["src/lib.rs".into()],
    });
    entry
        .workflow
        .notes
        .insert(LAST_FAILURE_NOTE.into(), "stale failure from closed PR".into());
    entry
        .workflow
        .notes
        .insert(LAST_FAILURE_HEAD_NOTE.into(), old_pr.head_sha.clone());
    entry
        .workflow
        .notes
        .insert("architect".into(), "keep unrelated architect note".into());
    store.queue_save_drive(&entry)?;
    let host_clone = host.clone();
    let svc = DroverService::with_components(
        cfg,
        store,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(RecordingWorktree::new()),
        Arc::new(move |_| Ok(Box::new(host_clone.clone()))),
    );
    Ok((svc, host, issue.number, old_pr))
}

#[test]
fn closed_tracked_pr_replaced_during_wait_clears_stale_failure_notes() -> Result<()> {
    let (svc, host, issue_num, old_pr) = seed_tracked_pr_with_stale_workflow()?;

    // Close the old PR and open a replacement draft PR so the drive tick matches PR #2 and takes `FlowAction::Wait`.
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&old_pr.number) {
            p.state = "closed".into();
        }
    })?;
    let new_pr = host.create_pr("Replacement PR", "Fixes #1", "drover/issue-1", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&new_pr.number) {
            p.draft = true;
            p.head_sha = old_pr.head_sha.clone();
        }
    })?;

    let _ = svc.drive_now(Some("demo"), "test")?;
    let updated = find_queue_entry(&svc, issue_num)?;
    assert_eq!(updated.pr_number, Some(new_pr.number));
    assert!(updated.pr_draft);
    assert_eq!(updated.workflow.verify, None);
    assert_eq!(updated.workflow.update_conflict, None);
    assert_eq!(updated.workflow.notes.get(LAST_FAILURE_NOTE), None);
    assert_eq!(updated.workflow.notes.get(LAST_FAILURE_HEAD_NOTE), None);
    assert_eq!(
        updated.workflow.notes.get("architect").map(String::as_str),
        Some("keep unrelated architect note")
    );
    assert_eq!(findings_section(&updated, &new_pr.head_sha), "");
    Ok(())
}

#[test]
fn mark_pr_ready_errors_and_leaves_queue_untouched_when_host_keeps_pr_draft() -> Result<()> {
    let (svc, host, _, _) = harness(ProviderKind::Forgejo, "org/demo")?;
    let issue = host.create_issue("Draft PR issue", "", &[])?;
    let pr = host.create_pr("WIP: Draft PR", "Fixes #1", "ext/draft-1", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.draft = true;
        }
        s.ignore_mark_ready.insert(pr.number);
    })?;
    svc.queue_add_from_pr("demo", issue.number, pr.number, "cli")?;
    let _ = svc.drive_now(Some("demo"), "test")?;

    let Err(err) = svc.mark_pr_ready("demo", pr.number, "owner") else {
        anyhow::bail!("mark_pr_ready must fail when host leaves PR in draft");
    };
    assert!(err.to_string().contains("still a draft"), "{err:#}");

    let entry = find_queue_entry(&svc, issue.number)?;
    assert!(
        entry.pr_draft,
        "queue row must keep pr_draft=true when host did not clear draft"
    );
    assert_eq!(
        entry.waiting.as_deref(),
        Some(format!("PR #{} is draft", pr.number).as_str())
    );
    let events = svc.recent_events(Some("demo"), 20)?;
    assert!(
        !events.iter().any(|e| e.kind == "pr-marked-ready"),
        "must not emit pr-marked-ready when PR stayed draft: {events:?}"
    );
    Ok(())
}

#[test]
fn auto_adopt_draft_authors_respects_per_repo_config() {
    let make_draft = |author: &str| crate::model::HostPr {
        number: 1,
        issue: Some(1),
        title: "WIP: Draft".into(),
        body: "Fixes #1".into(),
        state: "open".into(),
        head_branch: "ext/1".into(),
        head_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        base_branch: "staging".into(),
        same_repo: true,
        mergeable: true,
        draft: true,
        url: String::new(),
        author: Some(author.into()),
        updated_at: 0,
    };

    let custom = RepoConfig {
        provider: ProviderKind::Github,
        slug: "my-org/demo".into(),
        agent: "codex".into(),
        auto_adopt_draft_authors: Some(vec!["Custom-Bot".into()]),
        ..RepoConfig::default()
    };
    assert!(is_auto_adopt_eligible(&make_draft("custom-bot"), &custom));
    assert!(is_auto_adopt_eligible(&make_draft("my-org"), &custom));
    assert!(is_auto_adopt_eligible(&make_draft("codex"), &custom));
    assert!(!is_auto_adopt_eligible(&make_draft("claude"), &custom));

    let empty = RepoConfig {
        auto_adopt_draft_authors: Some(Vec::new()),
        ..custom
    };
    assert!(!is_auto_adopt_eligible(&make_draft("custom-bot"), &empty));
    assert!(!is_auto_adopt_eligible(&make_draft("claude"), &empty));
    assert!(is_auto_adopt_eligible(&make_draft("my-org"), &empty));
    assert!(is_auto_adopt_eligible(&make_draft("codex"), &empty));
}

#[test]
fn auto_adopt_draft_does_not_prepare_worktree_or_abort_other_issues() -> Result<()> {
    let (svc, host, lanes, worktrees) = harness(ProviderKind::Github, "owner-org/demo")?;
    let i1 = host.create_issue("Issue with draft PR", "", &[])?;
    let i2 = host.create_issue("Second issue", "", &[])?;
    svc.queue_add("demo", i1.number, "owner")?;
    svc.queue_add("demo", i2.number, "owner")?;

    let draft_pr = host.create_pr("WIP: Draft", "Fixes #1", "ext/draft-1", "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&draft_pr.number) {
            p.draft = true;
            p.author = Some("owner-org".into());
        }
    })?;
    // Even if preparing i1's worktree would fail, adopting its draft PR must not call prepare or abort i2.
    worktrees.set_fail_prepare_issue(Some(i1.number));

    let _ = svc.drive_now(Some("demo"), "test")?;

    let e1 = find_queue_entry(&svc, i1.number)?;
    assert_eq!(e1.pr_number, Some(draft_pr.number));
    assert!(e1.pr_draft);
    assert_eq!(
        e1.waiting.as_deref(),
        Some(format!("PR #{} is draft", draft_pr.number).as_str())
    );
    assert!(
        !worktrees
            .prepared_branches()
            .iter()
            .any(|(_, issue, _)| *issue == i1.number),
        "draft adoption must not spuriously prepare worktree: {:?}",
        worktrees.prepared_branches()
    );
    assert!(
        lanes
            .list_lanes(Some("demo"))?
            .iter()
            .any(|l| l.name == format!("drv-demo-{}-impl", i2.number)),
        "second issue must still advance in the same drive tick: {:?}",
        lanes.list_lanes(Some("demo"))?
    );
    Ok(())
}
