//! Pure `drive` helpers the `rust/mutants` gate found unchecked (#5).

use super::{
    clear_findings, diff_excerpt, findings_section, follow_through_pending, land_hold_wait_reason, match_pr_for_issue,
    record_failed_head, record_findings,
};
use crate::host::fake::FakeHost;
use crate::model::{HostPr, IssueStage, LandHold, QueueEntry, WorkflowState, FLEET_SCOPE};
use crate::rethink::FOLLOW_THROUGH_PENDING;

fn entry(stage: IssueStage) -> QueueEntry {
    QueueEntry {
        repo: "demo".into(),
        issue: 12,
        position: 12,
        stage,
        round: 0,
        blocked_by: vec![],
        lane: None,
        pr_number: None,
        pr_url: None,
        pr_draft: false,
        issue_url: None,
        title: None,
        head_sha: None,
        failed_heads: vec![],
        last_verdict: None,
        waiting: None,
        updated_at: 0,
        workflow: WorkflowState::default(),
    }
}

fn unowned_pr(title: &str) -> HostPr {
    HostPr {
        number: 90,
        issue: None,
        title: title.into(),
        body: String::new(),
        state: "open".into(),
        head_branch: "misc".into(),
        head_sha: "9".repeat(40),
        base_branch: "staging".into(),
        same_repo: true,
        mergeable: true,
        draft: false,
        author: None,
        updated_at: 0,
        url: "https://anvil.local/prs/90".into(),
    }
}

fn title_matches(title: &str) -> bool {
    match_pr_for_issue(12, &[unowned_pr(title)]).is_some()
}

#[test]
fn a_title_matches_only_a_word_bounded_issue_token() {
    for title in ["#12 first", "Fix #12", "Fix #12: gadget", "(#12)", "Fix #123 and #12"] {
        assert!(title_matches(title), "{title}");
    }
    for title in ["Fix #123", "Fix a#12", "Fix 9#12", "Fix #1", "no issue"] {
        assert!(!title_matches(title), "{title}");
    }
}

#[test]
fn a_failed_head_is_recorded_once_and_never_empty() {
    let mut e = entry(IssueStage::Fix);
    let head = "a".repeat(40);
    record_failed_head(&mut e, &head);
    record_failed_head(&mut e, &head.to_ascii_uppercase());
    record_failed_head(&mut e, "");
    assert_eq!(e.failed_heads, vec![head]);
}

#[test]
fn cleared_findings_are_left_out_of_the_next_fix_prompt() {
    let mut e = entry(IssueStage::Fix);
    let head = "b".repeat(40);
    record_findings(&mut e, Some(&head), "the gadget is broken");
    assert!(findings_section(&e, &head).contains("the gadget is broken"));
    clear_findings(&mut e);
    assert_eq!(findings_section(&e, &head), "");
    assert_eq!(e.workflow.notes.len(), 0);
}

#[test]
fn a_land_hold_names_its_scope() {
    let hold = |scope: &str, reason: &str| LandHold {
        scope: scope.into(),
        reason: reason.into(),
        actor: "owner".into(),
        since: 0,
    };
    assert_eq!(
        land_hold_wait_reason(&hold(FLEET_SCOPE, "")),
        "landing paused fleet-wide"
    );
    assert_eq!(
        land_hold_wait_reason(&hold("demo", " release ")),
        "landing paused for this repo: release"
    );
}

#[test]
fn follow_through_is_pending_only_on_a_merged_issue_marked_for_it() {
    let mut merged = entry(IssueStage::Merged);
    assert!(!follow_through_pending(&merged));
    merged.waiting = Some(FOLLOW_THROUGH_PENDING.into());
    assert!(follow_through_pending(&merged));
    let mut queued = entry(IssueStage::Queued);
    queued.waiting = Some(FOLLOW_THROUGH_PENDING.into());
    assert!(!follow_through_pending(&queued));
}

#[test]
fn a_diff_excerpt_is_the_prs_diff() {
    let excerpt = diff_excerpt(&FakeHost::new(), 7);
    assert!(excerpt.starts_with("diff --git"), "{excerpt}");
    assert!(excerpt.contains("pr #7"), "{excerpt}");
}

#[test]
fn lane_spawn_forwards_effort_and_review_effort_with_fallback() -> anyhow::Result<()> {
    use super::LaneCtx;
    use crate::config::RepoConfig;
    use crate::db::Store;
    use crate::liveness::LaneAccounts;
    use crate::shed::FakeLaneRunner;
    use std::path::PathBuf;

    let spawn_pair =
        |effort: Option<&str>, review_effort: Option<&str>| -> anyhow::Result<(Option<String>, Option<String>)> {
            let cfg = RepoConfig {
                agent: "antigravity-acp".into(),
                model: Some("gemini-4-neon".into()),
                effort: effort.map(ToOwned::to_owned),
                review_effort: review_effort.map(ToOwned::to_owned),
                ..RepoConfig::default()
            };
            let lanes = FakeLaneRunner::new();
            let store = Store::open_memory()?;
            let ctx = LaneCtx {
                repo_name: "demo",
                cfg: &cfg,
                lanes: &lanes,
                host_tools: &[],
                policy_file: None,
                store: crate::db::StoreAccess::Direct(&store),
                accounts: LaneAccounts::default(),
            };
            ctx.spawn(85, "impl", PathBuf::from("/tmp"), "build".into(), false)?;
            ctx.spawn(85, "review", PathBuf::from("/tmp"), "review".into(), true)?;
            let spawned = lanes.with_state(|s| s.spawned.clone())?;
            let impl_effort = spawned.first().and_then(|sp| sp.effort.clone());
            let review_effort = spawned.get(1).and_then(|sp| sp.effort.clone());
            Ok((impl_effort, review_effort))
        };

    assert_eq!(
        spawn_pair(Some("high"), Some("medium"))?,
        (Some("high".into()), Some("medium".into())),
        "review_effort overrides effort for reviewer lanes"
    );
    assert_eq!(
        spawn_pair(Some("high"), None)?,
        (Some("high".into()), Some("high".into())),
        "reviewer lanes fall back to effort when review_effort is unset"
    );
    assert_eq!(
        spawn_pair(None, Some("low"))?,
        (None, Some("low".into())),
        "review_effort alone applies only to reviewer lanes"
    );
    assert_eq!(spawn_pair(None, None)?, (None, None));
    Ok(())
}

#[test]
fn record_new_in_flight_increments_only_for_non_in_flight_without_pr() {
    for (stage, had_pr, expected) in [
        (IssueStage::Queued, false, 2),
        (IssueStage::Queued, true, 1),
        (IssueStage::Impl, false, 1),
        (IssueStage::Impl, true, 1),
    ] {
        let mut count = 1;
        super::record_new_in_flight(&mut count, stage, had_pr);
        assert_eq!(count, expected, "stage={stage:?} had_pr={had_pr}");
    }
}

#[test]
fn default_worktree_manager_branch_facts_returns_empty_map() -> anyhow::Result<()> {
    use super::WorktreeManager;
    use crate::config::RepoConfig;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    struct MinimalWorktree;
    impl WorktreeManager for MinimalWorktree {
        fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> anyhow::Result<PathBuf> {
            Ok(PathBuf::from("/tmp"))
        }
        fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> anyhow::Result<(bool, String)> {
            Ok((true, String::new()))
        }
        fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> anyhow::Result<PathBuf> {
            Ok(PathBuf::from("/tmp"))
        }
    }

    let got = MinimalWorktree.branch_facts("demo", &RepoConfig::default(), &["abc".into()])?;
    assert!(got.is_empty(), "{got:?}");
    Ok(())
}

#[test]
fn lane_ctx_conventions_includes_rules_host_tools_and_policy() -> anyhow::Result<()> {
    use super::LaneCtx;
    use crate::config::{HostToolConfig, RepoConfig};
    use crate::db::Store;
    use crate::liveness::LaneAccounts;
    use crate::shed::FakeLaneRunner;

    let root = std::env::temp_dir().join(format!("drv-conv-test-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    let rules_path = root.join(crate::needs::path(crate::needs::Need::RulesMd));
    if let Some(parent) = rules_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&rules_path, "# Test Rules\n- Keep invariants\n")?;
    let policy = root.join("policy.md");
    std::fs::write(&policy, "# Fleet Policy Marker\n")?;

    let cfg = RepoConfig::default();
    let lanes = FakeLaneRunner::new();
    let store = Store::open_memory()?;
    let tools = [HostToolConfig {
        name: Some("shell".into()),
        bin: "sh".into(),
        detect: vec![],
        roles: vec![],
        fleets: vec![],
        hint: "Use sh for smoke checks".into(),
    }];
    let ctx = LaneCtx {
        repo_name: "demo",
        cfg: &cfg,
        lanes: &lanes,
        host_tools: &tools,
        policy_file: Some(&policy),
        store: crate::db::StoreAccess::Direct(&store),
        accounts: LaneAccounts::default(),
    };
    let text = ctx.conventions("impl", &root);
    drop(std::fs::remove_dir_all(&root));
    assert!(text.contains("# Test Rules"), "{text}");
    assert!(text.contains("Use sh for smoke checks"), "{text}");
    assert!(text.contains("# Fleet Policy Marker"), "{text}");
    Ok(())
}

struct StubWt(std::collections::HashMap<String, crate::worktree::BranchFacts>);

impl super::WorktreeManager for StubWt {
    fn prepare(&self, _: &str, _: &crate::config::RepoConfig, _: u64, _: &str) -> anyhow::Result<std::path::PathBuf> {
        Ok(std::path::PathBuf::from("/tmp"))
    }
    fn run_checks(
        &self,
        _: &std::path::Path,
        _: &str,
        _: &std::collections::BTreeMap<String, String>,
    ) -> anyhow::Result<(bool, String)> {
        Ok((true, String::new()))
    }
    fn prepare_job(&self, _: &str, _: &crate::config::RepoConfig, _: &str) -> anyhow::Result<std::path::PathBuf> {
        Ok(std::path::PathBuf::from("/tmp"))
    }
    fn branch_facts(
        &self,
        _: &str,
        _: &crate::config::RepoConfig,
        heads: &[String],
    ) -> anyhow::Result<std::collections::HashMap<String, crate::worktree::BranchFacts>> {
        Ok(heads
            .iter()
            .filter_map(|h| self.0.get(h).cloned().map(|f| (h.clone(), f)))
            .collect())
    }
}

#[test]
fn open_pr_facts_respects_config_flags_terminal_stages_and_pr_number() {
    use super::open_pr_facts;
    use crate::config::RepoConfig;
    use crate::worktree::BranchFacts;
    use std::collections::HashMap;

    let sha_a = "a".repeat(40);
    let sha_b = "b".repeat(40);
    let mut pr_a = unowned_pr("unrelated first");
    pr_a.number = 10;
    pr_a.head_sha = sha_a.clone();
    let mut pr_b = unowned_pr("unrelated second");
    pr_b.number = 20;
    pr_b.head_sha = sha_b.clone();
    let wt = StubWt(HashMap::from([
        (
            sha_a,
            BranchFacts {
                behind: false,
                files: vec!["a.rs".into()],
            },
        ),
        (
            sha_b.clone(),
            BranchFacts {
                behind: true,
                files: vec!["b.rs".into()],
            },
        ),
    ]));

    let mut active = entry(IssueStage::Checking);
    active.pr_number = Some(20);
    let mut merged = entry(IssueStage::Merged);
    merged.issue = 13;
    merged.pr_number = Some(10);
    let entries = [active, merged];
    let prs = [pr_a, pr_b];

    let off = RepoConfig {
        update_before_review: false,
        serialize_overlaps: false,
        ..RepoConfig::default()
    };
    assert!(open_pr_facts("demo", &off, &entries, &prs, &wt).is_empty());

    for (upd, ser) in [(true, false), (false, true)] {
        let cfg = RepoConfig {
            update_before_review: upd,
            serialize_overlaps: ser,
            ..RepoConfig::default()
        };
        let got = open_pr_facts("demo", &cfg, &entries, &prs, &wt);
        assert_eq!(got.len(), 1, "upd={upd} ser={ser} got={got:?}");
        assert_eq!(
            got.get(&12)
                .map(|(sha, f)| (sha.as_str(), f.behind, f.files.as_slice())),
            Some((sha_b.as_str(), true, ["b.rs".to_string()].as_slice()))
        );
        assert!(!got.contains_key(&13), "terminal entries must be excluded");
    }
}

#[test]
fn bug_155_review_guidance_convergence_threshold_and_fix_handoff_invariants() {
    for max_rounds in [3u32, 5, 12] {
        for round in 0..=15u32 {
            let g = super::review_guidance(round, max_rounds);
            assert!(g.contains(&format!("round {round}/{max_rounds}")), "{g}");
            assert!(
                g.contains("correctness, invariants, security, tests, and edge cases"),
                "{g}"
            );
            assert_eq!(g.contains("P0/P1"), round >= 5, "round={round} max={max_rounds}");
            assert_eq!(
                g.contains("follow-up recommendations"),
                round >= 5,
                "round={round} max={max_rounds}"
            );
        }
    }
    let handoff = super::fix_handoff("drover/issue-155", "staging");
    let gk_check = crate::needs::gatekeeper_check_cmd();
    let pr_body_flag = format!("--pr-body {}", crate::needs::path(crate::needs::Need::PrBody));
    for required in [
        "exact pushed HEAD",
        gk_check.as_str(),
        pr_body_flag.as_str(),
        "git rev-parse HEAD",
        "drover/issue-155",
        "origin/staging",
    ] {
        assert!(handoff.contains(required), "missing {required} in {handoff}");
    }
}

#[test]
fn mirror_targets_matches_anvil_integration_and_wildcard_only() {
    use crate::config::{MirrorConfig, ProviderKind, RepoConfig};
    let mirror = |url: &str, branch: &str, leak_check: bool| MirrorConfig {
        remote_url: url.into(),
        branch: branch.into(),
        leak_check,
        watch: None,
        nightly_workflow: None,
        publish_releases: false,
        releases_dir: None,
        prerelease_prefixes: Vec::new(),
    };
    let mirrors = vec![
        mirror("git@gh:org/repo-stg", "staging", true),
        mirror("git@gh:org/repo-all", "*", false),
        mirror("git@gh:org/repo-main", "main", true),
    ];
    let anvil = RepoConfig {
        provider: ProviderKind::Anvil,
        integration: "staging".into(),
        mirror: mirrors.clone(),
        ..RepoConfig::default()
    };
    assert_eq!(
        super::mirror_targets(&anvil),
        vec![
            ("git@gh:org/repo-stg", "staging", true),
            ("git@gh:org/repo-all", "staging", false),
        ]
    );
    let github = RepoConfig {
        provider: ProviderKind::Github,
        integration: "staging".into(),
        mirror: mirrors,
        ..RepoConfig::default()
    };
    assert_eq!(super::mirror_targets(&github), Vec::new());
}
