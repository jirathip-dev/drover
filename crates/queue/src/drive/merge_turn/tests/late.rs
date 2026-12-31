use super::{head, place, turn, Rig, Tree, AHEAD};
use crate::ci_guard::apply_ci_edit_ask_answer;
use crate::config::ProviderKind;
use crate::db::Store;
use crate::drive::stuck_merge::MERGE_TRIES;
use crate::model::{AskRecord, CheckState, IssueStage, MergeRetry, RETRY_STUCK_MERGE_OPTION};
use anyhow::{anyhow, Result};

const BEHIND_3: &str = "ready, merges after PR #30 (issue #3), which is ahead in line";

fn on_host_ci() -> Result<Rig> {
    let mut rig = Rig::new(Tree::default())?;
    rig.cfg.check_cmd = None;
    rig.cfg.provider = ProviderKind::Github;
    rig.cfg.remote.required_checks = vec!["drover/checks".into()];
    Ok(rig)
}

fn retry(rig: &Rig, tries: u32, update_error: Option<&str>) -> Result<()> {
    let head = rig.entry(1)?.head_sha.ok_or_else(|| anyhow!("no head"))?;
    rig.edit(1, |e| {
        e.workflow.merge_retry = Some(MergeRetry {
            pr: 10,
            head,
            tries,
            retry_at: 0,
            reason: "the host said no".into(),
            unconfirmed: false,
            refresh: false,
            update_error: update_error.map(String::from),
            fix: false,
        });
    })
}

fn only_ask(rig: &Rig) -> Result<AskRecord> {
    let asks = rig.store.list_asks(Some("demo"), true)?;
    asks.into_iter().next().ok_or_else(|| anyhow!("no ask"))
}

#[test]
fn bug_381_a_failed_host_check_gives_up_the_turn_while_a_review_still_runs() -> Result<()> {
    for (checks, landed, kept) in [
        (CheckState::Pending, vec![], Some(1)),
        (CheckState::Fail, vec![3], None),
    ] {
        let rig = on_host_ci()?;
        rig.checked(1)?;
        rig.edit(1, |e| e.workflow.merge_turn = Some(turn(1)))?;
        rig.drive()?;
        assert!(rig.entry(1)?.lane.is_some());
        rig.tree.host.with_state(|s| s.checks.insert(head(1, 0), checks))?;
        rig.ready(3)?;
        rig.drive()?;
        let reviewed = rig.entry(1)?;
        assert_eq!(reviewed.waiting.as_deref(), Some("lane working (review)"));
        assert_eq!((rig.landed()?, place(&reviewed)), (landed, kept), "{checks:?}");
    }
    Ok(())
}

#[test]
fn bug_381_an_approval_answered_before_the_next_pass_does_not_keep_the_turn() -> Result<()> {
    let rig = on_host_ci()?;
    rig.ready(1)?;
    rig.checked(3)?;
    for (issue, place) in [(1, 1), (3, 2)] {
        rig.edit(issue, |e| e.workflow.merge_turn = Some(turn(place)))?;
    }
    rig.tree
        .host
        .with_state(|s| s.changed_files.insert(10, vec![".github/workflows/ci.yml".into()]))?;
    rig.drive()?;
    let asked = rig.entry(1)?;
    assert_eq!((asked.stage, place(&asked)), (IssueStage::Review, None));

    let answer = rig
        .store
        .answer_ask(&only_ask(&rig)?.id, "Approve CI file edits", "owner")?;
    apply_ci_edit_ask_answer(&rig.store, &answer, "owner")?;
    rig.drive()?;
    assert_eq!(rig.landed()?, Vec::<u64>::new());
    let approved = rig.entry(1)?;
    assert_eq!(
        (approved.waiting.as_deref(), place(&approved)),
        (Some(BEHIND_3), Some(3))
    );

    rig.pass_review(3)?;
    for _ in 0..3 {
        rig.drive()?;
    }
    assert_eq!(rig.landed()?, [3, 1]);
    Ok(())
}

#[test]
fn bug_381_an_update_error_of_an_older_head_does_not_free_the_turn_of_a_new_push() -> Result<()> {
    for (pushed, landed) in [(false, vec![3]), (true, vec![])] {
        let rig = on_host_ci()?;
        rig.checked(1)?;
        rig.edit(1, |e| e.workflow.merge_turn = Some(turn(1)))?;
        retry(&rig, 1, Some("no network"))?;
        if pushed {
            let new = head(1, 77);
            rig.tree.host.with_state(|s| {
                s.checks.insert(new.clone(), CheckState::Pending);
                if let Some(pr) = s.prs.get_mut(&10) {
                    pr.head_sha = new;
                }
            })?;
        }
        rig.ready(3)?;
        rig.drive()?;
        assert_eq!(rig.landed()?, landed, "new push: {pushed}");
        if pushed {
            let waits = rig.entry(1)?;
            assert_eq!(waits.waiting.as_deref(), Some("PR #10 checks pending"));
            assert_eq!(
                waits.head_sha,
                Some(head(1, 0)),
                "the stored head is still the older one"
            );
            assert_eq!(rig.entry(3)?.waiting.as_deref(), Some(AHEAD));
        }
    }
    Ok(())
}

#[test]
fn bug_381_an_owner_retry_keeps_its_new_turn_while_the_merge_is_tried_again() -> Result<()> {
    let rig = Rig::new(Tree::default())?;
    rig.ready(1)?;
    retry(&rig, MERGE_TRIES, None)?;
    rig.checked(3)?;
    for (issue, place) in [(1, 1), (3, 2)] {
        rig.edit(issue, |e| e.workflow.merge_turn = Some(turn(place)))?;
    }
    rig.drive()?;
    rig.store
        .answer_ask(&only_ask(&rig)?.id, RETRY_STUCK_MERGE_OPTION, "owner")?;
    rig.drive()?;
    let retried = rig.entry(1)?;
    assert_eq!((retried.stage, place(&retried)), (IssueStage::Queued, Some(3)));

    rig.edit(3, |e| e.stage = IssueStage::Parked)?;
    rig.tree
        .host
        .with_state(|s| s.refuse_merge = Some("the host said no".into()))?;
    rig.drive()?;
    rig.tree.host.with_state(|s| s.refuse_merge = None)?;
    let refused = rig.entry(1)?;
    let retry_at = refused.workflow.merge_retry.as_ref().map(|r| r.retry_at);
    assert!(retry_at.is_some_and(|at| at > Store::now_ts()));
    assert_eq!((refused.stage, place(&refused)), (IssueStage::Queued, Some(3)));

    rig.ready(4)?;
    rig.drive()?;
    assert_eq!(rig.landed()?, Vec::<u64>::new());
    assert_eq!(rig.entry(4)?.waiting.as_deref(), Some(AHEAD));
    Ok(())
}
