use crate::db::Store;
use crate::flow::{decide, FlowAction, IssueFacts};
use crate::model::{CheckState, HostPr, IssueStage, QueueEntry, StageVerdict};
use crate::test_support::{green_pr, sample_entry};
use anyhow::Result;
use std::collections::HashSet;

fn decided(entry: QueueEntry, pr: HostPr, integration: &str, verify: bool) -> FlowAction {
    let facts = IssueFacts {
        entry,
        pr: Some(pr),
        checks: CheckState::Pass,
        lane_live: false,
        open_ask: false,
        integration: integration.into(),
        max_rounds: 3,
        pre_impl: None,
        verify,
        behind: false,
        overlap: None,
        review_first: false,
        now: 0,
    };
    decide(&facts, true, &HashSet::new())
}

#[test]
fn laws_refuse_main_target_even_when_reviewed_and_green() {
    let sha = "1".repeat(40);
    let mut entry = sample_entry(5, IssueStage::Review);
    entry.head_sha = Some(sha.clone());
    entry.last_verdict = Some("PASS".into());

    let pr = HostPr {
        number: 50,
        issue: Some(5),
        title: "Fix #5".into(),
        body: String::new(),
        state: "open".into(),
        head_branch: "drover/issue-5".into(),
        head_sha: sha,
        base_branch: "main".into(),
        same_repo: true,
        mergeable: true,
        draft: false,
        author: None,
        url: "https://example/50".into(),
        ..HostPr::default()
    };

    let action = decided(entry, pr, "main", false);
    assert!(matches!(action, FlowAction::Wait { .. }));
}

fn failed_review_escalation_options() -> Result<Vec<String>> {
    let sha = "7".repeat(40);
    let mut entry = sample_entry(7, IssueStage::Review);
    entry.round = 3;
    entry.pr_number = Some(70);
    entry.head_sha = Some(sha.clone());
    entry.last_verdict = Some("FAIL".into());
    let action = decided(entry, green_pr(&sha), "staging", false);
    match action {
        FlowAction::EscalateAsk { options, .. } => Ok(options),
        other => Err(anyhow::anyhow!("expected an escalation, got {other:?}")),
    }
}

#[test]
fn escalation_park_option_parks_the_issue() -> Result<()> {
    let options = failed_review_escalation_options()?;
    let park = options
        .iter()
        .position(|o| o.to_ascii_lowercase().starts_with("park"))
        .ok_or_else(|| anyhow::anyhow!("escalation offers no park option: {options:?}"))?;
    let store = Store::open_memory()?;
    for (issue, answer) in [
        (3, options.get(park).cloned().unwrap_or_default()),
        (2, (park + 1).to_string()),
    ] {
        store.queue_upsert(&sample_entry(issue, IssueStage::WaitingAsk))?;
        let ask = store.create_ask("demo", Some(issue), "escalate", "Failed review", &options, "drover")?;
        store.answer_ask(&ask.id, &answer, "owner")?;
        assert_eq!(
            store.queue_get("demo", issue)?.map(|e| e.stage),
            Some(IssueStage::Parked),
            "answer {answer:?} should park"
        );
    }
    Ok(())
}

#[test]
fn one_more_round_answer_grants_a_fix_round() -> Result<()> {
    let sha = "7".repeat(40);
    let options = failed_review_escalation_options()?;
    let store = Store::open_memory()?;
    let mut entry = sample_entry(7, IssueStage::WaitingAsk);
    entry.round = 3;
    entry.pr_number = Some(70);
    entry.head_sha = Some(sha.clone());
    entry.last_verdict = Some("FAIL".into());
    store.queue_upsert(&entry)?;
    let ask = store.open_or_reuse_ask("demo", Some(7), "escalate", "Failed review", &options, "drover")?;
    store.answer_ask(&ask.id, "1", "owner")?;
    let requeued = store
        .queue_get("demo", 7)?
        .ok_or_else(|| anyhow::anyhow!("queue row missing"))?;
    assert_eq!(requeued.stage, IssueStage::Queued);
    assert_eq!(requeued.round, 2);
    let action = decided(requeued, green_pr(&sha), "staging", false);
    assert!(
        matches!(action, FlowAction::SpawnFix { next_round: 3, .. }),
        "expected fix round 3, got {action:?}"
    );

    let mut manual = sample_entry(8, IssueStage::WaitingAsk);
    manual.round = 3;
    store.queue_upsert(&manual)?;
    let hand_made = store.create_ask("demo", Some(8), "escalate", "Owner question", &options, "owner")?;
    store.answer_ask(&hand_made.id, "1", "owner")?;
    assert_eq!(store.queue_get("demo", 8)?.map(|e| e.round), Some(3));
    Ok(())
}

fn decide_reviewed(verify_role: bool, verify: Option<StageVerdict>) -> FlowAction {
    let sha = "7".repeat(40);
    let mut entry = sample_entry(7, IssueStage::Review);
    entry.pr_number = Some(70);
    entry.head_sha = Some(sha.clone());
    entry.last_verdict = Some("PASS".into());
    entry.workflow.verify = verify;
    decided(entry, green_pr(&sha), "staging", verify_role)
}

#[test]
fn verify_role_requires_second_laws_stage_before_merge() -> Result<()> {
    let sha = "7".repeat(40);
    assert!(matches!(decide_reviewed(false, None), FlowAction::Merge { .. }));
    assert!(matches!(decide_reviewed(true, None), FlowAction::SpawnVerify { .. }));
    let old = StageVerdict {
        sha: "8".repeat(40),
        pass: true,
    };
    assert!(matches!(
        decide_reviewed(true, Some(old)),
        FlowAction::SpawnVerify { .. }
    ));
    let fail = StageVerdict {
        sha: sha.clone(),
        pass: false,
    };
    assert!(matches!(
        decide_reviewed(true, Some(fail)),
        FlowAction::SpawnFix { ref reason, .. } if reason == "verify failed"
    ));
    let pass = StageVerdict {
        sha: sha.clone(),
        pass: true,
    };
    let FlowAction::Merge { grant, .. } = decide_reviewed(true, Some(pass)) else {
        return Err(anyhow::anyhow!("expected merge after review + verify PASS"));
    };
    assert_eq!(grant.head().to_string(), sha);
    Ok(())
}
