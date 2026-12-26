use super::{
    clear_findings, diff_excerpt, findings_section, follow_through_pending, land_hold_wait_reason, record_failed_head,
};
use crate::host::fake::FakeHost;
use crate::model::notes::record_findings;
use crate::model::{HostPr, IssueStage, LandHold, QueueEntry, WorkflowState, FLEET_SCOPE};
use crate::records::pr_match::match_pr_for_issue;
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
        claimed_by: None,
        claimed_until: None,
        batch: None,
        checks_alone: None,
        bundle: None,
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
        url: "https://anvil.local/prs/90".into(),
        ..HostPr::default()
    }
}

fn title_matches(title: &str) -> bool {
    match_pr_for_issue(12, "staging", &[unowned_pr(title)]).is_some()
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
    use crate::config::RepoConfig;
    use crate::db::Store;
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
            let ctx = lane_ctx(&cfg, &lanes, &store);
            let issue = &mut entry(IssueStage::Queued);
            ctx.spawn(issue, "impl", PathBuf::from("/tmp"), "build".into(), None, false)?;
            ctx.spawn(issue, "review", PathBuf::from("/tmp"), "review".into(), None, true)?;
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

    let cfg = RepoConfig::default();
    let got = MinimalWorktree.branch_facts("demo", &cfg, &["abc".into()])?;
    assert!(got.is_empty(), "{got:?}");
    assert_eq!(MinimalWorktree.checked_out_head(&cfg, Path::new("/tmp"))?, None);
    assert_eq!(MinimalWorktree.is_dirty(&cfg, Path::new("/tmp"))?, None);
    assert_eq!(MinimalWorktree.issue_worktree("demo", &cfg, 1), None);
    assert_eq!(MinimalWorktree.remote_head("demo", &cfg, "b")?, None);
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
        slots: None,
        cloud: false,
        trusted_authors: &[],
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
    fn remote_head(&self, _: &str, _: &crate::config::RepoConfig, branch: &str) -> anyhow::Result<Option<String>> {
        Ok(self.0.contains_key(branch).then(|| "a".repeat(40)))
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
    assert!(open_pr_facts("demo", &off, &entries, &prs, &[], &wt).is_empty());

    for (upd, ser) in [(true, false), (false, true)] {
        let cfg = RepoConfig {
            update_before_review: upd,
            serialize_overlaps: ser,
            ..RepoConfig::default()
        };
        let got = open_pr_facts("demo", &cfg, &entries, &prs, &[], &wt);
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
    let cfg = crate::config::RepoConfig::default();
    let queued = entry(IssueStage::Fix);
    let handoff = super::fix_check::handoff(&cfg, &queued, 1, "drover/issue-155", std::path::Path::new("/nowhere"));
    let gk_check = crate::needs::gatekeeper_check_cmd();
    let pr_body_flag = format!("--pr-body {}", crate::needs::path(crate::needs::Need::PrBody));
    for required in [
        "exact pushed HEAD",
        gk_check.as_str(),
        pr_body_flag.as_str(),
        "git rev-parse HEAD",
        "drover/issue-155",
        "origin/staging",
        super::FINISH_TURN,
    ] {
        assert!(handoff.contains(required), "missing {required} in {handoff}");
    }
}

fn light_handoff(check_cmd: &str, light: bool, queued: &QueueEntry) -> String {
    let cfg = crate::config::RepoConfig {
        check_cmd: Some(check_cmd.into()),
        light_fix_checks: light,
        ..Default::default()
    };
    super::fix_check::handoff(&cfg, queued, 7, "drover/issue-12", std::path::Path::new("/nowhere"))
}

#[test]
fn a_light_fix_check_names_the_failed_gates_and_leaves_the_full_run_out() {
    let wrapper = &crate::needs::gatekeeper_check_cmd();
    let body = crate::needs::path(crate::needs::Need::PrBody);
    let full = format!("{wrapper} --base origin/staging");
    let mut queued = entry(IssueStage::Fix);
    let off = light_handoff(wrapper, false, &queued);
    assert!(off.contains(&full) && !off.contains("--pack core"), "{off}");
    assert_eq!(light_handoff("just check", true, &queued), off, "no Gatekeeper");

    let unnamed = light_handoff(wrapper, true, &queued);
    assert!(unnamed.contains("No failed gate is on record"), "{unnamed}");
    assert!(!unnamed.contains("--gate"), "{unnamed}");

    let gates = ["core/pr-body".to_string(), "rust/test".to_string()];
    queued.workflow.record_failed_check(7, 1, &gates);
    assert_eq!(light_handoff(wrapper, false, &queued), off, "setting off");
    let named = light_handoff(wrapper, true, &queued);
    for tool in ["core/pr-body", "rust/test"].map(|g| format!("{wrapper} --gate '{g}' --base origin/staging")) {
        assert!(named.contains(&tool), "missing {tool} in {named}");
    }
    for light in [&unnamed, &named] {
        assert!(light.contains(&format!("{wrapper} --pack core --base origin/staging --pr-body {body}")));
        assert!(light.contains("Tests related to your change") && light.contains(super::FINISH_TURN));
        assert!(!light.contains(&full), "{light}");
    }
    assert!(light_handoff("gatekeeper check", true, &queued).contains("HEAD) gatekeeper check --pack core"));
}

#[test]
fn bug_337_a_fix_lane_is_never_told_to_push_when_drover_pushes() {
    let wrapper = crate::needs::gatekeeper_check_cmd();
    let mut queued = entry(IssueStage::Fix);
    for _ in 0..3 {
        queued.workflow.record_failed_check(7, 1, &["core/pr-body".to_string()]);
        queued.workflow.start_fix_round();
    }
    for light in [false, true] {
        for (provider, drover_push) in [
            (crate::model::ProviderKind::Github, None),
            (crate::model::ProviderKind::Azure, None),
            (crate::model::ProviderKind::Forgejo, Some(true)),
        ] {
            let mut cfg = crate::config::RepoConfig {
                provider,
                check_cmd: Some(wrapper.clone()),
                light_fix_checks: light,
                ..Default::default()
            };
            cfg.remote.drover_push = drover_push;
            let cwd = std::path::Path::new("/nowhere");
            let handoff = super::fix_check::handoff(&cfg, &queued, 7, "drover/issue-12", cwd);
            let ban = "(do NOT run `git push`: Drover will leak-scan and push `drover/issue-12` after you finish)";
            assert!(
                handoff.contains(ban) && handoff.contains(super::FINISH_TURN_NO_PUSH),
                "{handoff}"
            );
            assert!(!handoff.replace(ban, "").contains("push"), "{handoff}");
        }
    }
}

#[test]
fn the_full_check_returns_after_two_failed_fix_rounds_in_a_row() {
    let wrapper = crate::needs::gatekeeper_check_cmd();
    let ask = format!("run the full check once: `GATEKEEPER_HEAD=$(git rev-parse HEAD) {wrapper} --base");
    let asks_full = |queued: &QueueEntry| light_handoff(&wrapper, true, queued).contains(&ask);
    let mut queued = entry(IssueStage::Fix);
    let steps = [(0, false), (1, false), (1, false), (2, true), (3, true)];
    let mut last = 0;
    for (round, full) in steps {
        if round != last {
            queued.workflow.start_fix_round();
        }
        last = round;
        queued.workflow.record_failed_check(7, round, &[]);
        assert_eq!(asks_full(&queued), full, "round {round}");
    }
    queued.workflow.start_fix_round();
    queued.workflow.record_failed_check(8, 1, &[]);
    assert!(!asks_full(&queued), "another PR's failures do not count");
    queued.workflow.start_fix_round();
    queued.workflow.record_failed_check(7, 1, &[]);
    assert!(!asks_full(&queued), "a new PR starts over");
}

#[test]
fn mirror_targets_matches_anvil_integration_and_wildcard_only() {
    use crate::config::{MirrorConfig, ProviderKind, RepoConfig};
    let mirror = |url: &str, branch: &str, leak_check: bool| -> MirrorConfig {
        serde_json::from_value(serde_json::json!({"remote_url": url, "branch": branch, "leak_check": leak_check}))
            .unwrap()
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
    let batched = RepoConfig {
        batch_mirrors: true,
        ..anvil
    };
    assert_eq!(super::mirror_targets(&batched), Vec::new());
    let github = RepoConfig {
        provider: ProviderKind::Github,
        integration: "staging".into(),
        mirror: mirrors,
        ..RepoConfig::default()
    };
    assert_eq!(super::mirror_targets(&github), Vec::new());
}

#[test]
fn match_pr_for_issue_and_closing_issues_edges() {
    let mut closed = unowned_pr("Fix #12");
    closed.state = "closed".into();
    assert!(match_pr_for_issue(12, "staging", &[closed]).is_none());

    let mut fork = unowned_pr("Fix #12");
    fork.same_repo = false;
    assert!(match_pr_for_issue(12, "staging", &[fork]).is_none());

    assert!(match_pr_for_issue(12, "staging", &[unowned_pr("Fix #12")]).is_some());

    assert_eq!(crate::records::pr_match::closing_issues("fixes#12"), Vec::<u64>::new());
    assert_eq!(crate::records::pr_match::closing_issues("fixes 12"), Vec::<u64>::new());
    assert_eq!(crate::records::pr_match::closing_issues("fixes # "), Vec::<u64>::new());
    assert_eq!(
        crate::records::pr_match::closing_issues("Fixes #12 and closes: #13"),
        vec![12, 13]
    );
}

#[test]
fn is_pr_tracked_by_other_and_sync_snapshot_entry() {
    let mut pr = unowned_pr("unrelated");
    pr.number = 42;
    pr.head_branch = "feature/x".into();

    let mut same = entry(IssueStage::Impl);
    same.pr_number = Some(42);
    assert!(!super::is_pr_tracked_by_other(12, &pr, &[same]));

    let mut merged_other = entry(IssueStage::Merged);
    merged_other.issue = 99;
    merged_other.pr_number = Some(42);
    assert!(!super::is_pr_tracked_by_other(12, &pr, &[merged_other]));

    let mut by_num = entry(IssueStage::Review);
    by_num.issue = 99;
    by_num.pr_number = Some(42);
    assert!(super::is_pr_tracked_by_other(12, &pr, &[by_num]));

    let mut by_branch = entry(IssueStage::Review);
    by_branch.issue = 99;
    by_branch.workflow.pr_head_branch = Some("feature/x".into());
    assert!(super::is_pr_tracked_by_other(12, &pr, &[by_branch]));

    let mut other = entry(IssueStage::Queued);
    other.issue = 13;
    let mut snap = vec![entry(IssueStage::Queued), other];
    let mut updated = entry(IssueStage::Review);
    updated.pr_number = Some(77);
    super::sync_snapshot_entry(&mut snap, &updated);
    assert_eq!(snap[0].pr_number, Some(77));
    assert_eq!(snap[1].pr_number, None);
}

#[test]
fn match_eligible_pr_for_entry_and_auto_adopt_rules() {
    use crate::config::{ProviderKind, RepoConfig};

    let cfg = RepoConfig::default();
    let mut skip_entry = entry(IssueStage::Queued);
    skip_entry.workflow.skip_auto_adopt = true;
    let mut foreign_default = unowned_pr("Fix #12");
    foreign_default.number = 1;
    foreign_default.head_branch = "drover/issue-12".into();
    foreign_default.issue = Some(99);
    let mut wrong_branch = unowned_pr("Fix #12");
    wrong_branch.number = 2;
    wrong_branch.head_branch = "other/12".into();
    wrong_branch.issue = Some(12);
    assert!(super::match_eligible_pr_for_entry(
        &skip_entry,
        &cfg,
        &[foreign_default.clone(), wrong_branch.clone()],
        &[],
        &[]
    )
    .is_none());
    let mut own_default = foreign_default;
    own_default.issue = Some(12);
    assert_eq!(
        super::match_eligible_pr_for_entry(&skip_entry, &cfg, &[wrong_branch.clone(), own_default], &[], &[])
            .map(|p| p.number),
        Some(1)
    );

    let mut custom = entry(IssueStage::Queued);
    custom.workflow.impl_branch = Some("custom/b".into());
    let mut custom_foreign = unowned_pr("x");
    custom_foreign.number = 3;
    custom_foreign.head_branch = "custom/b".into();
    custom_foreign.issue = Some(99);
    assert!(super::match_eligible_pr_for_entry(&custom, &cfg, &[custom_foreign.clone()], &[], &[]).is_none());
    assert_eq!(
        super::match_eligible_pr_for_entry(&custom, &cfg, &[wrong_branch.clone()], &[], &[]).map(|p| p.number),
        Some(2)
    );
    let mut custom_unowned = custom_foreign;
    custom_unowned.issue = None;
    assert_eq!(
        super::match_eligible_pr_for_entry(&custom, &cfg, &[wrong_branch, custom_unowned], &[], &[]).map(|p| p.number),
        Some(3)
    );

    let mut anon_draft = unowned_pr("draft");
    anon_draft.draft = true;
    anon_draft.author = None;
    let anvil_cfg = RepoConfig {
        provider: ProviderKind::Anvil,
        ..RepoConfig::default()
    };
    let gh_cfg = RepoConfig {
        provider: ProviderKind::Github,
        ..RepoConfig::default()
    };
    assert!(super::is_auto_adopt_eligible(&anon_draft, &anvil_cfg));
    assert!(!super::is_auto_adopt_eligible(&anon_draft, &gh_cfg));
}

fn stub_wt_with_default_branch() -> StubWt {
    StubWt(std::collections::HashMap::from([(
        "drover/issue-12".into(),
        crate::worktree::BranchFacts {
            behind: false,
            files: vec![],
        },
    )]))
}

#[test]
fn resolve_impl_branch_checks_remote_and_prs() {
    use crate::config::RepoConfig;

    let cfg = RepoConfig::default();
    let wt = stub_wt_with_default_branch();

    let mut fresh = entry(IssueStage::Queued);
    fresh.workflow.skip_auto_adopt = true;
    assert_eq!(
        super::resolve_impl_branch("demo", &cfg, &wt, &fresh, None, &[], &[]),
        "drover/issue-12-fresh-2"
    );
    fresh.workflow.impl_attempts = 1;
    assert_eq!(
        super::resolve_impl_branch("demo", &cfg, &wt, &fresh, None, &[], &[]),
        "drover/issue-12"
    );

    let mut closed_pr = unowned_pr("old");
    closed_pr.number = 5;
    closed_pr.state = "closed".into();
    closed_pr.head_branch = "drover/issue-12".into();
    let mut e = entry(IssueStage::Queued);
    assert_eq!(
        super::resolve_impl_branch("demo", &cfg, &wt, &e, None, &[closed_pr.clone()], &[]),
        "drover/issue-12"
    );
    e.workflow.declined_prs.push(5);
    assert_eq!(
        super::resolve_impl_branch("demo", &cfg, &wt, &e, None, &[closed_pr.clone()], &[]),
        "drover/issue-12-fresh-2"
    );
    e.workflow.declined_prs.clear();
    let mut open_pr = closed_pr;
    open_pr.state = "open".into();
    assert_eq!(
        super::resolve_impl_branch("demo", &cfg, &wt, &e, None, &[open_pr], &[]),
        "drover/issue-12-fresh-2"
    );
}

#[test]
fn resolve_impl_branch_checks_active_entries_and_existing_branch() {
    use crate::config::RepoConfig;

    let cfg = RepoConfig::default();
    let wt = stub_wt_with_default_branch();
    let mut e = entry(IssueStage::Queued);

    let mut term = entry(IssueStage::Merged);
    term.issue = 99;
    term.workflow.pr_head_branch = Some("drover/issue-12".into());
    assert_eq!(
        super::resolve_impl_branch("demo", &cfg, &wt, &e, None, &[], &[term]),
        "drover/issue-12"
    );
    let mut active_pr_branch = entry(IssueStage::Impl);
    active_pr_branch.issue = 99;
    active_pr_branch.workflow.pr_head_branch = Some("drover/issue-12".into());
    assert_eq!(
        super::resolve_impl_branch("demo", &cfg, &wt, &e, None, &[], &[active_pr_branch]),
        "drover/issue-12-fresh-2"
    );
    let mut active_impl_branch = entry(IssueStage::Impl);
    active_impl_branch.issue = 99;
    active_impl_branch.workflow.impl_branch = Some("drover/issue-12".into());
    assert_eq!(
        super::resolve_impl_branch("demo", &cfg, &wt, &e, None, &[], &[active_impl_branch]),
        "drover/issue-12-fresh-2"
    );

    e.workflow.impl_branch = Some("drover/issue-12-fresh-2".into());
    assert_eq!(
        super::resolve_impl_branch("demo", &cfg, &wt, &e, None, &[], &[]),
        "drover/issue-12-fresh-2"
    );
    let mut occ = unowned_pr("occ");
    occ.head_branch = "drover/issue-12-fresh-2".into();
    assert_eq!(
        super::resolve_impl_branch("demo", &cfg, &wt, &e, None, &[occ], &[]),
        "drover/issue-12"
    );
}

#[test]
fn pr_snapshot_has_open_pr_and_impl_harvest_refresh() -> anyhow::Result<()> {
    use crate::config::RepoConfig;
    use std::collections::HashMap;

    let cfg = RepoConfig::default();
    let host = FakeHost::new();
    let mut closed = unowned_pr("Fix #12");
    closed.number = 50;
    closed.state = "closed".into();
    let mut open = unowned_pr("Fix #12");
    open.number = 51;
    open.head_branch = "drover/issue-12".into();
    open.issue = Some(12);
    host.with_state(|s| {
        s.prs.insert(50, closed.clone());
        s.prs.insert(51, open.clone());
        s.fail_get_pr.insert(52);
    })?;

    let mut snap = super::PrSnapshot {
        host: &host,
        cfg: &cfg,
        trusted_authors: &[],
        prs: vec![closed],
        failed_lookups: HashMap::new(),
        refreshed_after_lanes: false,
        pushed: Vec::new(),
    };

    let mut e = entry(IssueStage::Impl);
    e.pr_number = Some(50);
    assert!(!snap.has_open_pr(&e, &[])?);
    e.pr_number = Some(51);
    assert!(snap.has_open_pr(&e, &[])?);
    e.pr_number = Some(52);
    assert!(snap.has_open_pr(&e, &[]).is_err());
    e.stage = IssueStage::Fix;
    assert!(snap.has_open_pr(&e, &[])?);

    let mut snap2 = super::PrSnapshot {
        host: &host,
        cfg: &cfg,
        trusted_authors: &[],
        prs: Vec::new(),
        failed_lookups: HashMap::new(),
        refreshed_after_lanes: false,
        pushed: Vec::new(),
    };
    let mut fix_no_pr = entry(IssueStage::Fix);
    fix_no_pr.pr_number = None;
    assert!(!snap2.has_open_pr_for_impl_harvest(&fix_no_pr, &[])?);
    assert_eq!(host.with_state(|s| s.list_open_prs_calls)?, 0);

    let mut impl_no_pr = entry(IssueStage::Impl);
    assert!(snap2.has_open_pr_for_impl_harvest(&impl_no_pr, &[])?);
    assert_eq!(host.with_state(|s| s.list_open_prs_calls)?, 1);
    assert!(snap2.refreshed_after_lanes);

    snap2.prs.clear();
    impl_no_pr.issue = 999;
    assert!(!snap2.has_open_pr_for_impl_harvest(&impl_no_pr, &[])?);
    assert_eq!(host.with_state(|s| s.list_open_prs_calls)?, 1);
    Ok(())
}

#[test]
fn an_expired_claim_is_judged_on_a_fresh_pr_list_and_waits_out_failed_lookups() -> anyhow::Result<()> {
    use super::claim::{open_pr_reason, Expiry, ISSUE_CLOSED};
    use crate::host::RepoHost;
    let cfg = crate::config::RepoConfig::default();
    let host = FakeHost::new();
    let issue = host.create_issue("Claimed", "", &[])?.number;
    let mut e = entry(IssueStage::Queued);
    e.issue = issue;
    e.pr_number = None;
    let mut snap = super::PrSnapshot {
        host: &host,
        cfg: &cfg,
        trusted_authors: &[],
        prs: Vec::new(),
        failed_lookups: std::collections::HashMap::new(),
        refreshed_after_lanes: true,
        pushed: Vec::new(),
    };
    assert_eq!(snap.expiry(&e, false)?, Expiry::Release);
    host.with_state(|s| s.fail_get_issue.insert(issue))?;
    assert!(snap.expiry(&e, false).is_err());
    host.with_state(|s| s.fail_get_issue.clear())?;
    host.with_state(|s| s.fail_list_prs = true)?;
    assert!(snap.expiry(&e, false).is_err());
    host.with_state(|s| s.fail_list_prs = false)?;

    let late = host.create_pr("Late", &format!("Closes #{issue}"), "late", "staging")?;
    assert_eq!(snap.expiry(&e, false)?, Expiry::Hold(open_pr_reason(&late)));
    host.with_state(|s| s.prs.clear())?;
    snap.prs.clear();
    host.close_issue(issue)?;
    assert_eq!(snap.expiry(&e, false)?, Expiry::Settle);
    assert_eq!(snap.expiry(&e, true)?, Expiry::Hold(ISSUE_CLOSED.into()));
    Ok(())
}

#[test]
fn needs_branch_facts_and_ensure_entry_branch_facts_guards() {
    use crate::config::RepoConfig;
    use crate::worktree::BranchFacts;
    use std::collections::HashMap;

    let base = RepoConfig {
        update_before_review: false,
        serialize_overlaps: false,
        heavy: false,
        fast_path_max_bypasses: 0,
        fast_path_max_files: 0,
        ..RepoConfig::default()
    };
    assert!(!super::needs_branch_facts(&base));
    for (heavy, bypasses, files, want) in [
        (false, 2, 2, false),
        (true, 0, 1, false),
        (true, 1, 0, false),
        (true, 1, 1, true),
        (true, 2, 3, true),
    ] {
        let cfg = RepoConfig {
            heavy,
            fast_path_max_bypasses: bypasses,
            fast_path_max_files: files,
            ..base.clone()
        };
        assert_eq!(
            super::needs_branch_facts(&cfg),
            want,
            "h={heavy} b={bypasses} f={files}"
        );
    }

    let sha = "a".repeat(40);
    let mut pr = unowned_pr("Fix #12");
    pr.head_sha = sha.clone();
    let wt = StubWt(HashMap::from([(
        sha.clone(),
        BranchFacts {
            behind: true,
            files: vec!["x.rs".into()],
        },
    )]));
    let e = entry(IssueStage::Checking);
    let on = RepoConfig {
        update_before_review: true,
        ..base.clone()
    };
    let mut facts = HashMap::new();
    let mut files = HashMap::new();
    super::ensure_entry_branch_facts("demo", &on, &wt, &e, Some(&pr), true, &mut facts, &mut files);
    assert!(facts.is_empty());
    super::ensure_entry_branch_facts("demo", &base, &wt, &e, Some(&pr), false, &mut facts, &mut files);
    assert!(facts.is_empty());
    super::ensure_entry_branch_facts("demo", &on, &wt, &e, Some(&pr), false, &mut facts, &mut files);
    assert_eq!(files.get(&12).map(Vec::as_slice), Some(["x.rs".to_string()].as_slice()));
}

#[test]
fn first_impl_candidate_and_default_branch_pr_matching() {
    use crate::config::RepoConfig;
    use crate::model::SpikeState;

    let clean = entry(IssueStage::Queued);
    assert!(super::is_first_impl_candidate(&clean));
    for bad in [
        {
            let mut e = clean.clone();
            e.workflow.spike = Some(SpikeState::default());
            e
        },
        {
            let mut e = clean.clone();
            e.pr_number = Some(1);
            e
        },
        {
            let mut e = clean.clone();
            e.stage = IssueStage::Impl;
            e
        },
        {
            let mut e = clean.clone();
            e.round = 1;
            e
        },
        {
            let mut e = clean.clone();
            e.workflow.impl_attempts = 1;
            e
        },
        {
            let mut e = clean.clone();
            e.workflow.skip_auto_adopt = true;
            e
        },
    ] {
        assert!(!super::is_first_impl_candidate(&bad), "{bad:?}");
    }

    let cfg = RepoConfig::default();
    let mut foreign = unowned_pr("x");
    foreign.number = 10;
    foreign.head_branch = "drover/issue-12".into();
    foreign.issue = Some(99);
    assert!(super::match_default_branch_pr(&clean, &cfg, &[foreign.clone()], &[], "drover/issue-12", &[]).is_none());
    let mut mine = foreign;
    mine.issue = Some(12);
    assert_eq!(
        super::match_default_branch_pr(&clean, &cfg, &[mine], &[], "drover/issue-12", &[]).map(|p| p.number),
        Some(10)
    );
}

fn lane_ctx<'a>(
    cfg: &'a crate::config::RepoConfig,
    lanes: &'a crate::shed::FakeLaneRunner,
    store: &'a crate::db::Store,
) -> super::LaneCtx<'a> {
    super::LaneCtx {
        repo_name: "demo",
        cfg,
        lanes,
        host_tools: &[],
        policy_file: None,
        store: crate::db::StoreAccess::Direct(store),
        accounts: crate::liveness::LaneAccounts::default(),
        slots: None,
        cloud: false,
        trusted_authors: &[],
    }
}

#[test]
fn resolve_first_impl_adoption_honors_ready_flag() -> anyhow::Result<()> {
    use crate::config::RepoConfig;
    use crate::db::{ExpectedPrState, Store};
    use crate::shed::FakeLaneRunner;

    let cfg = RepoConfig::default();
    let store = Store::open_memory()?;
    store.queue_add("demo", 12, None, None, "t")?;
    let mut e = store.queue_get("demo", 12)?.unwrap();
    let lanes = FakeLaneRunner::new();
    let ctx = lane_ctx(&cfg, &lanes, &store);
    let mut ext = unowned_pr("ext");
    ext.number = 70;
    ext.head_branch = "feat/ext-12".into();
    ext.issue = Some(12);
    let mut expected_pr = ExpectedPrState::from_entry(&e);
    let mut snap = vec![e.clone()];
    let mut in_flight = 1usize;
    let mut had_pr = false;
    let mut report = super::DriveReport::default();
    let mut asks = Vec::new();
    let not_ready = super::resolve_first_impl_adoption(
        &ctx,
        &mut e,
        &mut expected_pr,
        &[ext.clone()],
        &mut snap,
        false,
        &mut in_flight,
        &mut had_pr,
        "t",
        &mut report,
        &mut asks,
    )?;
    assert!(matches!(not_ready, super::FirstImplAdoption::None));
    assert_eq!(in_flight, 1);

    let adopted = super::resolve_first_impl_adoption(
        &ctx,
        &mut e,
        &mut expected_pr,
        &[ext],
        &mut snap,
        true,
        &mut in_flight,
        &mut had_pr,
        "t",
        &mut report,
        &mut asks,
    )?;
    assert!(matches!(adopted, super::FirstImplAdoption::Matched(_)));
    assert_eq!(in_flight, 2);
    assert!(had_pr);
    Ok(())
}

#[test]
fn heavy_tick_tracker_and_planned_matched_pr() {
    use crate::config::RepoConfig;

    let mut tracker = super::HeavyTickTracker::default();
    let mut e_before = entry(IssueStage::Queued);
    e_before.position = 10;
    e_before.issue = 1;
    let mut e_same = entry(IssueStage::Queued);
    e_same.position = 10;
    e_same.issue = 2;
    let mut e_after = entry(IssueStage::Queued);
    e_after.position = 10;
    e_after.issue = 3;
    assert!(!tracker.bypassed_by_check(&e_before));
    assert!(!tracker.bypassed_by_build(&e_before));
    tracker.record_fast_check(&e_same);
    tracker.record_fast_build(&e_same);
    assert!(tracker.bypassed_by_check(&e_before));
    assert!(!tracker.bypassed_by_check(&e_same));
    assert!(!tracker.bypassed_by_check(&e_after));
    assert!(tracker.bypassed_by_build(&e_before));
    assert!(!tracker.bypassed_by_build(&e_same));
    assert!(!tracker.bypassed_by_build(&e_after));

    let cfg = RepoConfig::default();
    let mut def_pr = unowned_pr("Fix #12");
    def_pr.number = 11;
    def_pr.head_branch = "drover/issue-12".into();
    def_pr.issue = Some(12);
    let mut ext_pr = unowned_pr("Fix #12");
    ext_pr.number = 12;
    ext_pr.head_branch = "feat/ext".into();
    ext_pr.issue = Some(12);
    let q = entry(IssueStage::Queued);
    assert_eq!(
        super::planned_matched_pr(&q, &cfg, &[def_pr.clone()], &[], &[]).map(|p| p.number),
        Some(11)
    );
    assert!(super::planned_matched_pr(&q, &cfg, &[ext_pr.clone()], &[], &[]).is_none());
    assert!(super::planned_matched_pr(&q, &cfg, &[def_pr.clone(), ext_pr], &[], &[]).is_none());
    let mut unlinked_def = def_pr;
    unlinked_def.issue = None;
    unlinked_def.title = "plain".into();
    assert_eq!(
        super::planned_matched_pr(&q, &cfg, &[unlinked_def], &[], &[]).map(|p| p.number),
        Some(11)
    );
}

#[test]
fn is_lane_live_and_open_ready_same_repo_pr() {
    use crate::model::LaneInfo;
    use std::collections::HashMap;

    let mut lane_map = HashMap::new();
    lane_map.insert(
        "live".into(),
        LaneInfo {
            name: "live".into(),
            state: "running".into(),
            ..LaneInfo::default()
        },
    );
    lane_map.insert(
        "done".into(),
        LaneInfo {
            name: "done".into(),
            state: "done".into(),
            ..LaneInfo::default()
        },
    );
    let mut with_lane = entry(IssueStage::Impl);
    with_lane.lane = Some("done".into());
    assert!(super::is_lane_live_for_entry(&with_lane, false, &lane_map));
    assert!(!super::is_lane_live_for_entry(&with_lane, true, &lane_map));
    with_lane.lane = Some("live".into());
    assert!(super::is_lane_live_for_entry(&with_lane, true, &lane_map));

    let def_pr = unowned_pr("Fix #12");
    let mut draft_pr = def_pr.clone();
    draft_pr.draft = true;
    let mut fork_pr = def_pr.clone();
    fork_pr.same_repo = false;
    let mut closed_pr = def_pr.clone();
    closed_pr.state = "closed".into();
    assert!(super::is_open_ready_same_repo_pr(&def_pr));
    assert!(!super::is_open_ready_same_repo_pr(&draft_pr));
    assert!(!super::is_open_ready_same_repo_pr(&fork_pr));
    assert!(!super::is_open_ready_same_repo_pr(&closed_pr));
}

fn classify_heavy_case(
    host: &FakeHost,
    target: &QueueEntry,
    cfg: &crate::config::RepoConfig,
    prs: &[HostPr],
    asked: &std::collections::HashSet<u64>,
    in_flight: usize,
) -> crate::dispatch::DispatchClass {
    use crate::model::LaneInfo;
    use std::collections::{HashMap, HashSet};
    let lane_map = HashMap::from([(
        "live".into(),
        LaneInfo {
            name: "live".into(),
            state: "running".into(),
            ..LaneInfo::default()
        },
    )]);
    let (empty_done, empty_facts) = (HashSet::new(), HashMap::new());
    let small_files = HashMap::from([(12u64, vec!["a.rs".into()])]);
    let plan = super::HeavyPlanCtx {
        worktrees: &StubWt(HashMap::new()),
        cfg,
        host,
        snapshot_entries: &[],
        prs,
        lane_by_name: &lane_map,
        lanes_known: true,
        asked,
        done_issues: &empty_done,
        pr_facts: &empty_facts,
        pr_files: &small_files,
        trusted_authors: &[],
        verify_enabled: false,
        in_flight,
        effective_cap: 2,
        now: 100,
    };
    super::classify_entry_for_heavy_plan(target, &plan)
}

#[test]
fn classify_entry_for_heavy_plan_guards() -> anyhow::Result<()> {
    use crate::config::RepoConfig;
    use crate::dispatch::DispatchClass;
    use std::collections::HashSet;

    let (cfg, host, empty_asked) = (RepoConfig::default(), FakeHost::new(), HashSet::new());
    let mut def_pr = unowned_pr("Fix #12");
    (def_pr.number, def_pr.head_branch, def_pr.issue) = (11, "drover/issue-12".into(), Some(12));
    let mut draft_pr = def_pr.clone();
    draft_pr.draft = true;
    let prs = vec![def_pr];
    let (q, mut blocked, mut live) = (
        entry(IssueStage::Queued),
        entry(IssueStage::Queued),
        entry(IssueStage::Impl),
    );
    (blocked.blocked_by, live.lane) = (vec![99], Some("live".into()));
    assert_eq!(
        classify_heavy_case(&host, &entry(IssueStage::Parked), &cfg, &prs, &empty_asked, 0),
        DispatchClass::NonHeavy
    );
    assert_eq!(
        classify_heavy_case(&host, &q, &cfg, &prs, &HashSet::from([12u64]), 0),
        DispatchClass::NonHeavy
    );
    assert_eq!(
        classify_heavy_case(&host, &blocked, &cfg, &prs, &empty_asked, 0),
        DispatchClass::NonHeavy
    );
    assert_eq!(
        classify_heavy_case(&host, &live, &cfg, &prs, &empty_asked, 0),
        DispatchClass::NonHeavy
    );
    assert_eq!(host.with_state(|s| s.pr_checks_calls)?, 0);
    let calls_before = host.with_state(|s| s.pr_checks_calls)?;
    assert_eq!(
        classify_heavy_case(&host, &q, &cfg, &[draft_pr], &empty_asked, 0),
        DispatchClass::NonHeavy
    );
    assert_eq!(host.with_state(|s| s.pr_checks_calls)?, calls_before);
    Ok(())
}

#[test]
fn classify_entry_for_heavy_plan_classes() -> anyhow::Result<()> {
    use crate::config::RepoConfig;
    use crate::dispatch::DispatchClass;
    use crate::model::CheckState;
    use std::collections::HashSet;

    let (cfg, host, empty_asked) = (RepoConfig::default(), FakeHost::new(), HashSet::new());
    let mut def_pr = unowned_pr("Fix #12");
    (def_pr.number, def_pr.head_branch, def_pr.issue) = (11, "drover/issue-12".into(), Some(12));
    host.with_state(|s| s.checks.insert(def_pr.head_sha.clone(), CheckState::None))?;
    let (prs, q) = (vec![def_pr], entry(IssueStage::Queued));
    assert_eq!(
        classify_heavy_case(&host, &q, &cfg, &prs, &empty_asked, 0),
        DispatchClass::FastCheck
    );
    assert_eq!(
        classify_heavy_case(&host, &q, &cfg, &[], &empty_asked, 1),
        DispatchClass::DeferrableBuild
    );
    assert_eq!(
        classify_heavy_case(&host, &q, &cfg, &[], &empty_asked, 2),
        DispatchClass::NonHeavy
    );
    let paused = RepoConfig { paused: true, ..cfg };
    assert_eq!(
        classify_heavy_case(&host, &q, &paused, &[], &empty_asked, 0),
        DispatchClass::NonHeavy
    );
    Ok(())
}

#[test]
fn sync_matched_pr_metadata_invalidation_rules() {
    use crate::model::{StageVerdict, UpdateConflict};

    let (sha1, sha2) = ("1".repeat(40), "2".repeat(40));
    let (mut pr1, mut pr2, mut pr3) = (unowned_pr("p1"), unowned_pr("p2"), unowned_pr("p3"));
    (pr1.number, pr1.head_sha) = (10, sha1.clone());
    (pr2.number, pr2.head_sha) = (10, sha2);
    (pr3.number, pr3.head_sha) = (11, sha1.clone());

    let mut e = entry(IssueStage::Review);
    (e.pr_number, e.head_sha, e.last_verdict) = (Some(10), Some(sha1.clone()), Some("PASS".into()));
    e.workflow.verify = Some(StageVerdict {
        sha: sha1.clone(),
        pass: true,
    });
    e.workflow.update_conflict = Some(UpdateConflict {
        head: sha1.clone(),
        files: vec!["a.rs".into()],
        extra: Vec::new(),
    });
    record_findings(&mut e, Some(&sha1), "note");

    let mut live_same_pr = e.clone();
    let (opened, changed) = super::sync_matched_pr_metadata(&mut live_same_pr, &pr2, true);
    assert!(!opened && !changed);
    assert_eq!(live_same_pr.last_verdict.as_deref(), Some("PASS"));
    assert!(live_same_pr.workflow.verify.is_some());
    assert_ne!(findings_section(&live_same_pr, &sha1), "");
    assert!(live_same_pr.workflow.update_conflict.is_none());

    let mut dead_same_pr = e.clone();
    super::sync_matched_pr_metadata(&mut dead_same_pr, &pr2, false);
    assert!(dead_same_pr.last_verdict.is_none());
    assert!(dead_same_pr.workflow.verify.is_none());
    assert_eq!(findings_section(&dead_same_pr, &sha1), "");

    let mut same_head = e.clone();
    super::sync_matched_pr_metadata(&mut same_head, &pr1, false);
    assert!(same_head.workflow.update_conflict.is_some());
    assert_eq!(same_head.last_verdict.as_deref(), Some("PASS"));

    let mut changed_pr = e.clone();
    let (_, pr_changed) = super::sync_matched_pr_metadata(&mut changed_pr, &pr3, true);
    assert!(pr_changed);
    assert!(changed_pr.last_verdict.is_none());
    assert_eq!(findings_section(&changed_pr, &sha1), "");
    assert!(changed_pr.workflow.update_conflict.is_none());

    let mut no_head = e;
    no_head.head_sha = None;
    super::sync_matched_pr_metadata(&mut no_head, &pr1, false);
    assert!(no_head.last_verdict.is_none());
}

#[test]
fn harvest_tail_lines_kind_and_verify_har_triggers() {
    use crate::model::LaneInfo;

    assert_eq!(super::harvest_tail_lines(IssueStage::Design, false), 400);
    assert_eq!(super::harvest_tail_lines(IssueStage::Impl, false), 120);
    assert_eq!(super::harvest_tail_lines(IssueStage::Impl, true), 400);
    assert_eq!(super::harvest_kind(IssueStage::Spike, true), super::HarvestKind::Spike);
    assert_eq!(super::harvest_kind(IssueStage::Spike, false), super::HarvestKind::Other);
    assert_eq!(
        super::harvest_kind(IssueStage::Checking, true),
        super::HarvestKind::Other
    );
    assert_eq!(
        super::harvest_kind(IssueStage::Review, false),
        super::HarvestKind::Verdict
    );
    assert_eq!(
        super::harvest_kind(IssueStage::Design, false),
        super::HarvestKind::PreImpl
    );
    assert_eq!(
        super::harvest_kind(IssueStage::Impl, false),
        super::HarvestKind::ImplOrFix
    );
    assert_eq!(
        super::harvest_kind(IssueStage::Fix, false),
        super::HarvestKind::ImplOrFix
    );

    let plain = LaneInfo::default();
    let verify = LaneInfo {
        role: Some("verify".into()),
        ..LaneInfo::default()
    };
    assert!(super::should_harvest_verify_hars(IssueStage::Verify, &plain, "d-1-r"));
    assert!(super::should_harvest_verify_hars(IssueStage::Review, &verify, "d-1-r"));
    assert!(!super::should_harvest_verify_hars(IssueStage::Review, &plain, "d-1-r"));
    assert!(!super::should_harvest_verify_hars(
        IssueStage::Impl,
        &verify,
        "d-1-verify"
    ));
    assert!(super::should_harvest_verify_hars(
        IssueStage::Checking,
        &verify,
        "d-1-o"
    ));
    assert!(super::should_harvest_verify_hars(
        IssueStage::Checking,
        &plain,
        "d-1-verify"
    ));
    assert!(!super::should_harvest_verify_hars(
        IssueStage::Checking,
        &plain,
        "d-1-o"
    ));
}

#[test]
fn count_in_flight_and_tracked_pr_to_hydrate() {
    use std::collections::HashSet;

    let mut merged_with_pr = entry(IssueStage::Merged);
    merged_with_pr.pr_number = Some(1);
    let mut queued_with_pr = entry(IssueStage::Queued);
    queued_with_pr.pr_number = Some(2);
    assert_eq!(super::count_in_flight(std::slice::from_ref(&queued_with_pr)), 1);
    assert_eq!(super::count_in_flight(std::slice::from_ref(&merged_with_pr)), 0);
    assert_eq!(
        super::count_in_flight(&[
            merged_with_pr.clone(),
            queued_with_pr.clone(),
            entry(IssueStage::Queued),
            entry(IssueStage::Impl),
        ]),
        2
    );
    let (asked, no_asked) = (HashSet::from([12u64]), HashSet::new());
    let mut parked_with_pr = entry(IssueStage::Parked);
    parked_with_pr.pr_number = Some(3);
    assert_eq!(super::tracked_pr_to_hydrate(&merged_with_pr, &no_asked), None);
    assert_eq!(super::tracked_pr_to_hydrate(&parked_with_pr, &no_asked), None);
    assert_eq!(super::tracked_pr_to_hydrate(&queued_with_pr, &asked), None);
    assert_eq!(
        super::tracked_pr_to_hydrate(&entry(IssueStage::Queued), &no_asked),
        None
    );
    assert_eq!(super::tracked_pr_to_hydrate(&queued_with_pr, &no_asked), Some(2));
}

#[test]
fn is_ready_for_first_impl_truth_table() {
    use crate::heavy::HeavySlots;
    use std::collections::HashSet;

    let (mut free_slots, mut full_slots) = (HeavySlots::default(), HeavySlots::default());
    (free_slots.active, free_slots.max) = (0, 1);
    (full_slots.active, full_slots.max) = (1, 1);
    let (q, no_asked) = (entry(IssueStage::Queued), HashSet::new());
    let mut blocked = q.clone();
    blocked.blocked_by = vec![99];
    let cases = [
        (false, false, Some(&free_slots), true, &q, true),
        (true, false, Some(&free_slots), true, &q, false),
        (false, true, Some(&free_slots), true, &q, false),
        (false, false, Some(&full_slots), true, &q, false),
        (false, false, Some(&free_slots), false, &q, false),
        (false, false, Some(&free_slots), true, &blocked, false),
    ];
    for (hold, live, heavy, can_start, item, want) in cases {
        assert_eq!(
            super::is_ready_for_first_impl(hold, live, heavy, can_start, item, &no_asked),
            want
        );
    }
}

#[test]
fn heavy_fast_path_and_build_gate_helpers() {
    use crate::flow::FlowAction;
    use crate::heavy::HeavySlots;
    use std::collections::{HashMap, HashSet};

    let (mut free_slots, mut full_slots) = (HeavySlots::default(), HeavySlots::default());
    (free_slots.active, free_slots.max) = (0, 1);
    (full_slots.active, full_slots.max) = (1, 1);
    let (q, no_asked) = (entry(IssueStage::Queued), HashSet::new());
    let pr1 = unowned_pr("p1");
    let files = HashMap::from([(12u64, vec!["a.rs".into()])]);

    assert!(super::is_heavy_fast_path_pr(
        Some(&free_slots),
        Some(&pr1),
        &q,
        &[],
        &files,
        &no_asked,
        false,
        3
    ));
    assert!(!super::is_heavy_fast_path_pr(
        None,
        Some(&pr1),
        &q,
        &[],
        &files,
        &no_asked,
        false,
        3
    ));
    assert!(!super::is_heavy_fast_path_pr(
        Some(&free_slots),
        Some(&pr1),
        &q,
        &[],
        &files,
        &no_asked,
        true,
        3
    ));
    assert!(super::is_gated_by_heavy_build(
        Some(&full_slots),
        &FlowAction::SpawnImpl
    ));
    assert!(!super::is_gated_by_heavy_build(
        Some(&free_slots),
        &FlowAction::SpawnImpl
    ));
    assert!(!super::is_gated_by_heavy_build(
        Some(&full_slots),
        &FlowAction::Wait { reason: "x".into() }
    ));
}

#[test]
fn repair_grants_count_once_for_the_first_deferred_implementation() {
    let mut tracker = super::HeavyTickTracker {
        repairs_since_impl: 2,
        ..Default::default()
    };
    let mut first = entry(IssueStage::Queued);
    first.workflow.heavy_bypasses = 1;
    super::update_wait_heavy_bypasses(&mut first, false, crate::heavy::HEAVY_WAIT, &mut tracker, true);
    assert_eq!(tracker.repairs_since_impl, 2);
    super::update_wait_heavy_bypasses(&mut first, true, crate::heavy::HEAVY_WAIT, &mut tracker, true);
    assert_eq!(first.workflow.heavy_bypasses, 3);
    let mut second = entry(IssueStage::Queued);
    super::update_wait_heavy_bypasses(&mut second, true, crate::heavy::HEAVY_WAIT, &mut tracker, true);
    assert_eq!(second.workflow.heavy_bypasses, 0);
    tracker.repairs_since_impl = 3;
    first.workflow.heavy_bypasses = u32::MAX - 1;
    super::update_wait_heavy_bypasses(&mut first, true, crate::heavy::HEAVY_WAIT, &mut tracker, true);
    assert_eq!(first.workflow.heavy_bypasses, u32::MAX);
}

#[test]
fn wait_heavy_bypasses_state_changed_and_open_ask_helpers() {
    use crate::db::ExpectedPrState;

    let mut tracker = super::HeavyTickTracker::default();
    let mut later = entry(IssueStage::Queued);
    (later.position, later.issue) = (99, 99);
    tracker.record_fast_build(&later);
    let mut wb = entry(IssueStage::Queued);
    wb.workflow.heavy_bypasses = 2;
    super::update_wait_heavy_bypasses(&mut wb, true, crate::heavy::HEAVY_WAIT, &mut tracker, false);
    assert_eq!(wb.workflow.heavy_bypasses, 3);
    super::update_wait_heavy_bypasses(&mut wb, false, crate::heavy::HEAVY_WAIT, &mut tracker, false);
    assert_eq!(wb.workflow.heavy_bypasses, 3);
    super::update_wait_heavy_bypasses(&mut wb, false, "other", &mut tracker, false);
    assert_eq!(wb.workflow.heavy_bypasses, 0);

    let mut ws = entry(IssueStage::Queued);
    (ws.pr_number, ws.waiting) = (Some(10), Some("w".into()));
    let exp = ExpectedPrState::from_entry(&ws);
    assert!(!super::wait_state_changed(&ws, &exp, "w", false, false, 0));
    assert!(super::wait_state_changed(&ws, &exp, "w", true, false, 0));
    ws.pr_number = Some(11);
    assert!(super::wait_state_changed(&ws, &exp, "w", false, false, 0));
    ws.pr_number = Some(10);
    assert!(super::wait_state_changed(&ws, &exp, "other", false, false, 0));
    assert!(super::wait_state_changed(&ws, &exp, "w", false, true, 0));
    assert!(super::wait_state_changed(&ws, &exp, "w", false, false, 1));
    assert!(super::wait_requires_open_ask(true, "waiting on owner ask"));
    assert!(!super::wait_requires_open_ask(true, "parked"));
    assert!(!super::wait_requires_open_ask(false, "waiting on owner ask"));
}

#[test]
fn impl_branch_persistence_and_heavy_fast_check() {
    let (q, pr1) = (entry(IssueStage::Queued), unowned_pr("p1"));
    let mut later = entry(IssueStage::Queued);
    (later.position, later.issue) = (99, 99);

    assert!(!super::should_persist_impl_branch(None, &q, "drover/issue-12"));
    assert!(super::should_persist_impl_branch(None, &q, "drover/issue-12-fresh-2"));
    let mut with_impl_b = q.clone();
    with_impl_b.workflow.impl_branch = Some("drover/issue-12".into());
    assert!(super::should_persist_impl_branch(None, &with_impl_b, "drover/issue-12"));
    assert!(!super::should_persist_impl_branch(
        Some(&pr1),
        &q,
        "drover/issue-12-fresh-2"
    ));
    let mut with_pr_b = q.clone();
    with_pr_b.workflow.pr_head_branch = Some("b".into());
    assert!(!super::should_persist_impl_branch(
        None,
        &with_pr_b,
        "drover/issue-12-fresh-2"
    ));

    let mut check_tracker = super::HeavyTickTracker::default();
    super::record_heavy_fast_check(&mut check_tracker, false, &later);
    assert!(!check_tracker.bypassed_by_check(&q));
    super::record_heavy_fast_check(&mut check_tracker, true, &later);
    assert!(check_tracker.bypassed_by_check(&q));
}

#[test]
fn pre_merge_aborted_truth_table() {
    use crate::db::ExpectedPrState;
    use std::collections::HashSet;

    let (sha1, sha2, no_asked) = ("1".repeat(40), "2".repeat(40), HashSet::new());
    let mut fresh = entry(IssueStage::Review);
    (fresh.pr_number, fresh.workflow.pr_head_branch, fresh.head_sha) =
        (Some(10), Some("drover/issue-12".into()), Some(sha1.clone()));
    let exp_m = ExpectedPrState::from_entry(&fresh);
    let mut wrong_branch = fresh.clone();
    wrong_branch.workflow.pr_head_branch = Some("other".into());
    let mut blocked_m = fresh.clone();
    blocked_m.blocked_by = vec![77];

    let cases = [
        (&fresh, IssueStage::Review, 10, sha1.as_str(), false, false),
        (&fresh, IssueStage::Verify, 10, sha1.as_str(), false, true),
        (&fresh, IssueStage::Review, 11, sha1.as_str(), false, true),
        (&wrong_branch, IssueStage::Review, 10, sha1.as_str(), false, true),
        (&fresh, IssueStage::Review, 10, sha2.as_str(), false, true),
        (&fresh, IssueStage::Review, 10, sha1.as_str(), true, true),
        (&blocked_m, IssueStage::Review, 10, sha1.as_str(), false, true),
    ];
    for (item, stage, pr_num, sha, open_ask, want) in cases {
        assert_eq!(
            super::pre_merge_aborted(item, stage, pr_num, &exp_m, sha, open_ask, &no_asked),
            want
        );
    }
}

struct FailSecondListHost {
    inner: FakeHost,
    list_calls: std::sync::atomic::AtomicUsize,
}

impl crate::host::RepoHost for FailSecondListHost {
    fn provider_name(&self) -> &'static str {
        self.inner.provider_name()
    }
    fn list_issues(&self, open_only: bool) -> anyhow::Result<Vec<crate::model::HostIssue>> {
        self.inner.list_issues(open_only)
    }
    fn get_issue(&self, number: u64) -> anyhow::Result<crate::model::HostIssue> {
        self.inner.get_issue(number)
    }
    fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> anyhow::Result<crate::model::HostIssue> {
        self.inner.create_issue(title, body, labels)
    }
    fn comment_issue(&self, number: u64, body: &str) -> anyhow::Result<()> {
        self.inner.comment_issue(number, body)
    }
    fn edit_issue_body(&self, number: u64, body: &str) -> anyhow::Result<()> {
        self.inner.edit_issue_body(number, body)
    }
    fn close_issue(&self, number: u64) -> anyhow::Result<()> {
        self.inner.close_issue(number)
    }
    fn add_labels(&self, number: u64, labels: &[String]) -> anyhow::Result<()> {
        self.inner.add_labels(number, labels)
    }
    fn list_prs(&self, open_only: bool) -> anyhow::Result<Vec<HostPr>> {
        if self.list_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1 {
            anyhow::bail!("host unavailable on refresh");
        }
        self.inner.list_prs(open_only)
    }
    fn get_pr(&self, number: u64) -> anyhow::Result<HostPr> {
        self.inner.get_pr(number)
    }
    fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> anyhow::Result<HostPr> {
        self.inner.create_pr(title, body, head, base)
    }
    fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> anyhow::Result<()> {
        self.inner.edit_pr(pr_number, title, body)
    }
    fn mark_pr_ready(&self, pr_number: u64) -> anyhow::Result<()> {
        self.inner.mark_pr_ready(pr_number)
    }
    fn pr_diff(&self, number: u64) -> anyhow::Result<String> {
        self.inner.pr_diff(number)
    }
    fn pr_checks(&self, pr: &HostPr) -> anyhow::Result<crate::model::CheckState> {
        self.inner.pr_checks(pr)
    }
    fn post_commit_status(&self, sha: &str, state: &str, context: &str, description: &str) -> anyhow::Result<()> {
        self.inner.post_commit_status(sha, state, context, description)
    }
    fn merge_pr(
        &self,
        target: &crate::model::PendingMerge,
        grant: &drover_laws::merge::MayMerge,
    ) -> anyhow::Result<()> {
        self.inner.merge_pr(target, grant)
    }
}

#[test]
fn idle_drive_reports_the_polled_repository_and_its_configured_capacity() -> anyhow::Result<()> {
    let cfg = crate::config::RepoConfig {
        max_in_flight: 7,
        ..Default::default()
    };
    let report = crate::tests::drive_demo(
        &cfg,
        &crate::db::Store::open_memory()?,
        &crate::host::fake::FakeHost::new(),
        &crate::shed::FakeLaneRunner::new(),
        &StubWt(std::collections::HashMap::new()),
    )?;
    assert_eq!(report.repo, "demo");
    assert_eq!(report.effective_cap, 7);
    assert_eq!(report.actions, Vec::<String>::new());
    Ok(())
}

fn seed_done_lane(
    lanes: &crate::shed::FakeLaneRunner,
    name: &str,
    issue: u64,
    role: &str,
    tail: Option<&str>,
) -> anyhow::Result<()> {
    lanes.with_state(|s| {
        s.lanes.insert(
            name.into(),
            crate::model::LaneInfo {
                name: name.into(),
                repo: Some("demo".into()),
                issue: Some(issue),
                role: Some(role.into()),
                state: "done".into(),
                ..crate::model::LaneInfo::default()
            },
        );
        if let Some(t) = tail {
            s.tails.insert(name.into(), t.into());
        }
    })
}

fn minimal_drive_cfg() -> crate::config::RepoConfig {
    crate::config::RepoConfig {
        update_before_review: false,
        serialize_overlaps: false,
        ..crate::config::RepoConfig::default()
    }
}

#[test]
fn drive_loop_preserves_impl_lane_on_refresh_outage() -> anyhow::Result<()> {
    use crate::db::Store;
    use crate::shed::FakeLaneRunner;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;

    let (cfg, wt) = (minimal_drive_cfg(), StubWt(HashMap::new()));
    let store = Store::open_memory()?;
    store.queue_add("demo", 1, None, None, "t")?;
    let mut e = store.queue_get("demo", 1)?.unwrap();
    (e.stage, e.lane) = (IssueStage::Impl, Some("demo-1-impl".into()));
    store.queue_upsert(&e)?;
    let lanes = FakeLaneRunner::new();
    seed_done_lane(&lanes, "demo-1-impl", 1, "impl", None)?;
    let host = FailSecondListHost {
        inner: FakeHost::new(),
        list_calls: AtomicUsize::new(0),
    };
    assert!(crate::tests::drive_demo(&cfg, &store, &host, &lanes, &wt).is_err());
    assert!(lanes.with_state(|s| s.lanes.contains_key("demo-1-impl"))?);
    Ok(())
}

#[test]
fn drive_loop_closes_review_lane_without_pr_refresh() -> anyhow::Result<()> {
    use crate::db::Store;
    use crate::shed::FakeLaneRunner;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;

    let (cfg, wt) = (minimal_drive_cfg(), StubWt(HashMap::new()));
    let store = Store::open_memory()?;
    store.queue_add("demo", 2, None, None, "t")?;
    let mut e = store.queue_get("demo", 2)?.unwrap();
    (e.stage, e.lane, e.head_sha) = (IssueStage::Review, Some("demo-2-review".into()), Some("a".repeat(40)));
    store.queue_upsert(&e)?;
    let lanes = FakeLaneRunner::new();
    seed_done_lane(&lanes, "demo-2-review", 2, "review", Some("VERDICT: PASS"))?;
    let host = FailSecondListHost {
        inner: FakeHost::new(),
        list_calls: AtomicUsize::new(0),
    };
    crate::tests::drive_demo(&cfg, &store, &host, &lanes, &wt)?;
    assert!(!lanes.with_state(|s| s.lanes.contains_key("demo-2-review"))?);
    Ok(())
}

#[test]
fn drive_loop_parked_pr_matches_own_number_and_merge_keeps_sibling_pr() -> anyhow::Result<()> {
    use crate::config::RepoConfig;
    use crate::db::Store;
    use crate::model::CheckState;
    use crate::shed::FakeLaneRunner;
    use std::collections::HashMap;

    let cfg = RepoConfig {
        update_before_review: false,
        serialize_overlaps: false,
        ..RepoConfig::default()
    };
    let wt = StubWt(HashMap::new());

    let store2 = Store::open_memory()?;
    store2.queue_add("demo", 20, None, None, "t")?;
    let mut parked = store2.queue_get("demo", 20)?.unwrap();
    (parked.stage, parked.pr_number) = (IssueStage::Parked, Some(20));
    store2.queue_upsert(&parked)?;
    let host2 = FakeHost::new();
    host2.with_state(|s| {
        let (mut p10, mut p20) = (unowned_pr("Fix #10"), unowned_pr("Fix #20"));
        (p10.number, p10.head_branch) = (10, "branch-10".into());
        (p20.number, p20.head_branch) = (20, "branch-20".into());
        s.prs.insert(10, p10);
        s.prs.insert(20, p20);
    })?;
    crate::tests::drive_demo(&cfg, &store2, &host2, &FakeLaneRunner::new(), &wt)?;
    let parked_after = store2.queue_get("demo", 20)?.unwrap();
    assert_eq!(parked_after.pr_number, Some(20));
    assert_eq!(parked_after.workflow.pr_head_branch.as_deref(), Some("branch-20"));

    let store3 = Store::open_memory()?;
    store3.queue_add("demo", 1, None, None, "t")?;
    store3.queue_add("demo", 2, None, None, "t")?;
    let (sha1, sha2) = ("a".repeat(40), "b".repeat(40));
    let mut ready = store3.queue_get("demo", 1)?.unwrap();
    ready.stage = IssueStage::Review;
    ready.pr_number = Some(10);
    ready.workflow.pr_head_branch = Some("drover/issue-1".into());
    (ready.head_sha, ready.last_verdict) = (Some(sha1.clone()), Some("PASS".into()));
    store3.queue_upsert(&ready)?;
    let host3 = FakeHost::new();
    host3.with_state(|s| {
        let (mut p10, mut p20) = (unowned_pr("Fix #1"), unowned_pr("Fix #2"));
        (p10.number, p10.issue, p10.head_branch, p10.head_sha) = (10, Some(1), "drover/issue-1".into(), sha1.clone());
        (p20.number, p20.issue, p20.head_branch, p20.head_sha) = (20, Some(2), "drover/issue-2".into(), sha2.clone());
        s.prs.insert(10, p10);
        s.prs.insert(20, p20);
        s.checks.insert(sha1, CheckState::Pass);
        s.checks.insert(sha2, CheckState::None);
    })?;
    crate::tests::drive_demo(&cfg, &store3, &host3, &FakeLaneRunner::new(), &wt)?;
    assert_eq!(store3.queue_get("demo", 1)?.unwrap().stage, IssueStage::Merged);
    assert_eq!(store3.queue_get("demo", 2)?.unwrap().pr_number, Some(20));
    Ok(())
}

fn sample_har_json(url: &str, size: u64) -> String {
    serde_json::json!({
        "log": {
            "version": "1.2",
            "entries": [{
                "startedDateTime": "2026-12-20T00:00:00.000Z",
                "time": 10.0,
                "request": { "method": "GET", "url": url, "headers": [], "queryString": [] },
                "response": { "status": 200, "headers": [], "content": { "size": size }, "bodySize": size }
            }]
        }
    })
    .to_string()
}

#[test]
fn lane_blocks_worktree_repair_truth_table() {
    use crate::model::LaneInfo;
    use std::path::Path;

    let mk = |repo: &str, issue: u64, cwd: &str, state: &str| LaneInfo {
        repo: Some(repo.into()),
        issue: Some(issue),
        cwd: cwd.into(),
        state: state.into(),
        ..LaneInfo::default()
    };
    let (wt, empty_wt) = (Path::new("/tmp/wt"), Path::new(""));
    let cases = [
        (mk("demo", 7, "/other", "working"), wt, true),
        (mk("other", 7, "/other", "working"), wt, false),
        (mk("demo", 8, "/other", "working"), wt, false),
        (mk("other", 8, "/tmp/wt/sub", "working"), wt, true),
        (mk("other", 8, "", "working"), empty_wt, false),
        (mk("demo", 7, "/tmp/wt", "done"), wt, false),
        (mk("other", 8, "/other", "working"), wt, false),
    ];
    for (lane, path, want) in cases {
        assert_eq!(super::lane_blocks_worktree_repair(&lane, "demo", 7, path), want);
    }
}

#[test]
fn claim_and_spawn_rollback_clears_hars_only_for_verify_role() -> anyhow::Result<()> {
    use crate::db::{ExpectedPrState, Store};
    use crate::shed::FakeLaneRunner;
    use std::collections::HashSet;

    let tmp = std::env::temp_dir().join(format!("drover-claim-har-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let (cfg, store, lanes) = (minimal_drive_cfg(), Store::open_memory()?, FakeLaneRunner::new());
    let lctx = lane_ctx(&cfg, &lanes, &store);
    for (issue, role, target, expect_exists) in [
        (1, "verify", IssueStage::Verify, false),
        (2, "impl", IssueStage::Impl, true),
    ] {
        let cwd = tmp.join(format!("issue-{issue}"));
        let har_dir = crate::har::resolve_verify_har_dir(&cwd);
        std::fs::create_dir_all(&har_dir)?;
        let har_file = har_dir.join("after-spawn.har");
        store.queue_add("demo", issue, None, None, "t")?;
        let mut e = store.queue_get("demo", issue)?.unwrap();
        let req = super::SpawnRequest {
            expected_stage: IssueStage::Queued,
            target_stage: target,
            expected_pr: ExpectedPrState::from_entry(&e),
            role,
            cwd,
            prompt: "p".into(),
            cloud_prompt: None,
            reviewer: false,
            actor: "t",
        };
        let spawned = lctx.claim_and_spawn(
            &mut e,
            req,
            &HashSet::new(),
            |en| {
                drop(std::fs::write(&har_file, "{}"));
                en.stage = IssueStage::Parked;
            },
            |_| None,
        )?;
        assert_eq!(spawned, None);
        assert_eq!(har_file.exists(), expect_exists);
    }
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn pr_body_howto_and_misc_harvest_helpers() -> anyhow::Result<()> {
    use crate::host::RepoHost;
    use crate::model::LaneInfo;

    let howto = super::pr_body_howto();
    assert!(howto.contains(crate::needs::path(crate::needs::Need::PrBody)));
    assert!(howto.contains(super::pr_body::FAILED_BODY));

    let host = FakeHost::new();
    let i1 = host.create_issue("bug", "", &["bug".into()])?.number;
    let i2 = host.create_issue("plain", "", &[])?.number;
    let (mut d1, mut d2) = (serde_json::json!({}), serde_json::json!({}));
    super::attach_issue_labels(&host, i1, &mut d1);
    super::attach_issue_labels(&host, i2, &mut d2);
    assert_eq!(d1["labels"], serde_json::json!(["bug"]));
    assert!(d2.get("labels").is_none());

    let mut e = entry(IssueStage::Design);
    e.workflow.done = vec!["design".into()];
    super::apply_pre_impl_notes(&host, &mut e, "design", "notes");
    assert_eq!(e.workflow.done, vec!["design".to_string()]);
    super::apply_pre_impl_notes(&host, &mut e, "architect", "arch");
    assert_eq!(e.workflow.done, vec!["design".to_string(), "architect".to_string()]);

    let done_lane = LaneInfo {
        state: "done".into(),
        since: Some(42),
        exit: None,
        ..LaneInfo::default()
    };
    assert_eq!(super::impl_terminal_ts(&done_lane), Some(42));

    let cfg = minimal_drive_cfg();
    let mut pr = unowned_pr("unrelated");
    (pr.number, pr.head_branch, pr.issue) = (55, "custom".into(), None);
    let mut snap = super::PrSnapshot {
        host: &host,
        cfg: &cfg,
        trusted_authors: &[],
        prs: vec![pr],
        failed_lookups: std::collections::HashMap::new(),
        refreshed_after_lanes: true,
        pushed: Vec::new(),
    };
    let mut tracked = entry(IssueStage::Impl);
    tracked.pr_number = Some(55);
    assert!(snap.has_open_pr(&tracked, std::slice::from_ref(&tracked))?);
    Ok(())
}

#[test]
fn harvest_impl_or_fix_clears_retry_only_for_impl_with_open_pr() -> anyhow::Result<()> {
    use crate::db::{Store, StoreAccess};

    let (cfg, store, host) = (minimal_drive_cfg(), Store::open_memory()?, FakeHost::new());
    let mut pr = unowned_pr("Fix #1");
    (pr.number, pr.head_branch, pr.issue) = (55, "drover/issue-1".into(), Some(1));
    for (issue, stage, pr_num, want_attempts) in [
        (1, IssueStage::Impl, Some(55), 0),
        (2, IssueStage::Fix, Some(55), 2),
        (3, IssueStage::Fix, None, 2),
    ] {
        store.queue_add("demo", issue, None, None, "t")?;
        let mut e = store.queue_get("demo", issue)?.unwrap();
        (
            e.stage,
            e.pr_number,
            e.workflow.impl_attempts,
            e.workflow.impl_retry_after,
        ) = (stage, pr_num, 2, Some(999));
        store.queue_upsert(&e)?;
        let mut snap = super::PrSnapshot {
            host: &host,
            cfg: &cfg,
            trusted_authors: &[],
            prs: vec![pr.clone()],
            failed_lookups: std::collections::HashMap::new(),
            refreshed_after_lanes: true,
            pushed: Vec::new(),
        };
        let (mut report, mut asks) = (super::DriveReport::default(), Vec::new());
        super::harvest_impl_or_fix(
            StoreAccess::Direct(&store),
            "demo",
            "t",
            &mut e,
            "l",
            None,
            &mut snap,
            &[],
            3,
            &mut report,
            &mut asks,
        )?;
        assert_eq!(e.workflow.impl_attempts, want_attempts);
    }
    Ok(())
}

#[test]
fn harvest_missing_lane_scrubs_verify_hars_and_routes_fix_only() -> anyhow::Result<()> {
    use crate::db::{Store, StoreAccess};

    let tmp = std::env::temp_dir().join(format!("drover-missing-har-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let (cfg, store, host) = (minimal_drive_cfg(), Store::open_memory()?, FakeHost::new());
    let wt = super::GitWorktreeManager { work_dir: tmp.clone() };
    let cases = [
        (1, IssueStage::Verify, "demo-1-other", false, false),
        (2, IssueStage::Review, "demo-2-verify", false, false),
        (3, IssueStage::Review, "demo-3-review", true, false),
        (4, IssueStage::Fix, "demo-4-fix", true, true),
    ];
    for (issue, stage, lane_name, want_raw_secret, want_lane_ended) in cases {
        let cwd = tmp.join("demo").join(format!("issue-{issue}"));
        let har_dir = crate::har::resolve_verify_har_dir(&cwd);
        std::fs::create_dir_all(&har_dir)?;
        let har_file = har_dir.join("page.har");
        std::fs::write(&har_file, sample_har_json("https://app.example/auth?token=leaked", 10))?;
        store.queue_add("demo", issue, None, None, "t")?;
        let mut e = store.queue_get("demo", issue)?.unwrap();
        (e.stage, e.lane) = (stage, Some(lane_name.into()));
        store.queue_upsert(&e)?;
        let mut snap = super::PrSnapshot {
            host: &host,
            cfg: &cfg,
            trusted_authors: &[],
            prs: Vec::new(),
            failed_lookups: std::collections::HashMap::new(),
            refreshed_after_lanes: true,
            pushed: Vec::new(),
        };
        let (mut report, mut asks) = (super::DriveReport::default(), Vec::new());
        super::harvest_missing_lane(
            "demo",
            &cfg,
            StoreAccess::Direct(&store),
            &host,
            &wt,
            "t",
            &mut e,
            lane_name,
            &mut snap,
            &[],
            &mut report,
            &mut asks,
        )?;
        assert_eq!(std::fs::read_to_string(&har_file)?.contains("leaked"), want_raw_secret);
        let has_ended = store
            .recent_events(Some("demo"), 50)?
            .iter()
            .any(|ev| ev.issue == Some(issue) && ev.kind == "lane-ended");
        assert_eq!(has_ended, want_lane_ended);
    }
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn harvest_verify_hars_uses_speed_app_recipe() -> anyhow::Result<()> {
    use crate::db::{Store, StoreAccess};
    use crate::host::RepoHost;

    let tmp = std::env::temp_dir().join(format!("drover-har-recipe-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let ratchet_dir = tmp.join(crate::needs::path(crate::needs::Need::RatchetDir));
    std::fs::create_dir_all(&ratchet_dir)?;
    std::fs::write(
        ratchet_dir.join("speed-app.toml"),
        "[network]\ncapture = \"true\"\nslow_ms = 800\nunbounded_bytes = 10\n",
    )?;
    let har_dir = crate::har::resolve_verify_har_dir(&tmp);
    std::fs::create_dir_all(&har_dir)?;
    std::fs::write(
        har_dir.join("home.har"),
        sample_har_json("https://app.example/data", 50),
    )?;

    let (cfg, store, host) = (minimal_drive_cfg(), Store::open_memory()?, FakeHost::new());
    let mut report = super::DriveReport::default();
    super::harvest_verify_hars(
        "demo",
        &cfg,
        StoreAccess::Direct(&store),
        &host,
        &tmp,
        "t",
        &mut report,
        &mut Vec::new(),
    );
    assert_eq!(host.list_issues(true)?.len(), 1);
    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn a_held_public_finding_is_reported_and_asked_once() -> anyhow::Result<()> {
    use crate::config::{ProviderKind, RepoConfig};
    use crate::db::{Store, StoreAccess};

    let (store, host) = (Store::open_memory()?, FakeHost::new());
    let pub_cfg = RepoConfig {
        provider: ProviderKind::Github,
        slug: "org/pub".into(),
        ..RepoConfig::default()
    };
    let scrubbed = crate::har::scrub_json("home", &sample_har_json("https://app.example/auth?token=leaked", 10))?;
    let findings: Vec<_> = crate::har::findings(&[scrubbed], &crate::har::AnalysisConfig::default())
        .into_iter()
        .map(|f| (f, None))
        .collect();
    let (mut r1, mut r2) = (super::DriveReport::default(), super::DriveReport::default());
    let mut opened = Vec::new();
    let store = StoreAccess::Direct(&store);
    for report in [&mut r1, &mut r2] {
        super::file_har_findings_for_drive("pub", &pub_cfg, store, &host, &findings, "t", report, &mut opened);
    }
    assert!(r1
        .actions
        .iter()
        .any(|a| a.contains("held public security HAR finding")));
    assert!(!r2
        .actions
        .iter()
        .any(|a| a.contains("held public security HAR finding")));
    assert_eq!(
        opened.len(),
        findings.len(),
        "a held finding hands over its ask once: {opened:?}"
    );
    Ok(())
}

#[test]
fn pr_with_main_or_integration_head_branch_is_never_adopted_203() {
    let from = |head: &str| HostPr {
        head_branch: head.into(),
        body: "Closes #12".into(),
        ..unowned_pr("Fix #12")
    };
    let heads = ["main", "master", "staging", "promote/abc"];
    for head in heads {
        assert!(match_pr_for_issue(12, "staging", &[from(head)]).is_none(), "{head}");
    }
    let entry = crate::model::QueueEntry {
        repo: "demo".into(),
        issue: 12,
        position: 1,
        stage: crate::model::IssueStage::Queued,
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
        claimed_by: None,
        claimed_until: None,
        updated_at: 0,
        workflow: crate::model::WorkflowState::default(),
        batch: None,
        checks_alone: None,
        bundle: None,
    };
    let cfg = crate::config::RepoConfig::default();
    let adopted = |head: &str| super::auto_adopt_candidates(&entry, &cfg, &[from(head)], &[]).len();
    assert_eq!(
        adopted("fix/gadget"),
        1,
        "the PR differs from an adoptable one only in its head"
    );
    for head in heads {
        assert_eq!(adopted(head), 0, "{head}");
    }
}

fn check_run_pass(name: &str) -> crate::model::CheckRunInfo {
    crate::model::CheckRunInfo {
        name: name.into(),
        state: crate::model::CheckState::Pass,
        conclusion: Some("SUCCESS".into()),
        details_url: None,
    }
}

#[test]
fn foreign_green_status_does_not_skip_check_cmd_and_host_ci_fails_closed_on_none() -> anyhow::Result<()> {
    use crate::host::RepoHost;
    let host = FakeHost::new();
    let pr = host.create_pr("Fix #1", "Fixes #1", "drover/issue-1", "staging")?;
    host.with_state(|s| {
        s.check_runs
            .insert(pr.head_sha.clone(), vec![check_run_pass("foreign/ci")])
    })?;
    let mut e = entry(IssueStage::Impl);
    (e.issue, e.pr_number, e.pr_url, e.head_sha) =
        (1, Some(pr.number), Some(pr.url.clone()), Some(pr.head_sha.clone()));
    let local_cfg = crate::config::RepoConfig {
        provider: crate::config::ProviderKind::Anvil,
        check_cmd: Some("true".into()),
        ..crate::config::RepoConfig::default()
    };
    let wt = StubWt(std::collections::HashMap::new());
    assert_eq!(
        super::pr_body::status(&local_cfg, &host, &wt, &e, &pr, false),
        crate::model::CheckState::None
    );

    let gh_cfg = crate::config::RepoConfig {
        provider: crate::config::ProviderKind::Github,
        slug: "o/r".into(),
        remote: crate::config::RemoteHostConfig {
            required_checks: vec!["ci".into(), "lint".into()],
            ..crate::config::RemoteHostConfig::default()
        },
        ..crate::config::RepoConfig::default()
    };
    let gh_host = FakeHost::new();
    let gh_pr = gh_host.create_pr("Fix #2", "Fixes #2", "drover/issue-2", "staging")?;
    assert_eq!(
        super::pr_body::status(&gh_cfg, &gh_host, &wt, &e, &gh_pr, false),
        crate::model::CheckState::Pending
    );
    gh_host.with_state(|s| {
        s.check_runs.insert(
            gh_pr.head_sha.clone(),
            vec![check_run_pass("ci"), check_run_pass("lint")],
        )
    })?;
    assert_eq!(
        super::pr_body::status(&gh_cfg, &gh_host, &wt, &e, &gh_pr, false),
        crate::model::CheckState::Pass
    );
    Ok(())
}

#[test]
fn bug_202_only_drover_checks_can_pass_a_repo_without_a_configured_check_cmd() -> anyhow::Result<()> {
    use crate::host::RepoHost;
    use crate::model::CheckState::{Fail, None as Unchecked, Pass, Pending};
    let host = FakeHost::new();
    let pr = host.create_pr("Fix #12", "Fixes #12", "drover/issue-12", "staging")?;
    let wt = StubWt(std::collections::HashMap::new());
    let run = |name: &str, state| crate::model::CheckRunInfo {
        state,
        ..check_run_pass(name)
    };
    for provider in [crate::config::ProviderKind::Anvil, crate::config::ProviderKind::Forgejo] {
        let cfg = crate::config::RepoConfig {
            provider,
            check_cmd: None,
            ..crate::config::RepoConfig::default()
        };
        for (own, foreign, want) in [
            (Unchecked, Pass, Unchecked),
            (Unchecked, Pending, Unchecked),
            (Unchecked, Fail, Fail),
            (Pending, Pass, Pending),
            (Fail, Pass, Fail),
            (Pass, Pending, Pending),
            (Pass, Fail, Fail),
            (Pass, Pass, Pass),
        ] {
            let mut runs = vec![run("foreign/ci", foreign)];
            runs.extend((own != Unchecked).then(|| run("drover/checks", own)));
            host.with_state(|s| s.check_runs.insert(pr.head_sha.clone(), runs))?;
            let got = super::pr_body::status(&cfg, &host, &wt, &entry(IssueStage::Checking), &pr, false);
            assert_eq!(got, want, "own {own:?}, foreign {foreign:?}");
        }
    }
    Ok(())
}

#[test]
fn bug_337_a_refresh_keeps_waiting_for_a_pushed_head_until_the_host_shows_it() -> anyhow::Result<()> {
    let host = FakeHost::new();
    let cfg = crate::config::RepoConfig::default();
    let pr = crate::host::RepoHost::create_pr(&host, "Fix", "Fixes #12", "drover/issue-12", "staging")?;
    let mut snap = super::PrSnapshot {
        host: &host,
        cfg: &cfg,
        trusted_authors: &[],
        prs: vec![pr.clone()],
        failed_lookups: std::collections::HashMap::new(),
        refreshed_after_lanes: false,
        pushed: vec![(pr.number, "b".repeat(40))],
    };
    for _ in 0..2 {
        snap.refresh()?;
        assert!(snap.lookup_tracked_pr(pr.number).is_err());
    }
    host.with_state(|s| s.prs.values_mut().for_each(|p| p.head_sha = "b".repeat(40)))?;
    snap.refresh()?;
    assert!(snap.lookup_tracked_pr(pr.number).is_ok() && snap.pushed.is_empty());
    Ok(())
}
