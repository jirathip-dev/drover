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
