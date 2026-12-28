use super::{head, place, turn, Rig, Tree, AHEAD, PASS};
use crate::model::{CheckState, HostPr, IssueStage};
use anyhow::{anyhow, Result};

type Change = fn(&mut HostPr);

const FAIL: &str = "The parser drops a byte.\n\nVERDICT: FAIL";

fn change_pr(rig: &Rig, change: impl FnOnce(&mut HostPr)) -> Result<()> {
    rig.tree
        .host
        .with_state(|s| s.prs.get_mut(&10).map(change))?
        .ok_or_else(|| anyhow!("no PR"))
}

fn push_with_pending_ci(rig: &mut Rig) -> Result<()> {
    let pushed = head(1, 77);
    rig.cfg.check_cmd = None;
    rig.tree
        .host
        .with_state(|s| s.checks.insert(pushed.clone(), CheckState::Pending))?;
    change_pr(rig, |pr| pr.head_sha = pushed)
}

fn with_turn(tree: Tree) -> Result<Rig> {
    let rig = Rig::new(tree)?;
    rig.checked(1)?;
    rig.edit(1, |e| e.workflow.merge_turn = Some(turn(1)))?;
    Ok(rig)
}

fn ready_pr_lands_past_the_new_push(rig: &mut Rig) -> Result<()> {
    push_with_pending_ci(rig)?;
    rig.drive()?;
    let pushed = rig.entry(1)?;
    assert_eq!(pushed.waiting.as_deref(), Some("PR #10 checks pending"));
    assert_eq!(place(&pushed), None);
    rig.ready(3)?;
    rig.drive()?;
    assert_eq!(rig.landed()?, [3]);
    Ok(())
}

#[test]
fn bug_381_a_turn_holds_others_only_while_the_host_shows_a_pr_that_can_land() -> Result<()> {
    let changes: [(Change, bool); 5] = [
        (|_| {}, true),
        (|pr| pr.base_branch = "other".into(), false),
        (|pr| pr.mergeable = false, false),
        (|pr| pr.draft = true, false),
        (|pr| pr.same_repo = false, false),
    ];
    for (at, (change, held)) in changes.into_iter().enumerate() {
        for lane in [false, true] {
            let mut rig = with_turn(Tree::default())?;
            if lane {
                rig.drive()?;
                assert!(rig.entry(1)?.lane.is_some());
            } else {
                push_with_pending_ci(&mut rig)?;
            }
            change_pr(&rig, change)?;
            rig.ready(3)?;
            rig.drive()?;
            let landed = if held { vec![] } else { vec![3] };
            assert_eq!(rig.landed()?, landed, "change {at}, live lane: {lane}");
            if held {
                assert_eq!(rig.entry(3)?.waiting.as_deref(), Some(AHEAD));
            }
        }
    }
    Ok(())
}

#[test]
fn bug_381_a_failed_check_gives_up_the_turn_before_a_new_push() -> Result<()> {
    let mut rig = Rig::repeating(Tree {
        fails_when_merged: true,
        ..Tree::default()
    })?;
    assert_eq!(place(&rig.entry(1)?), Some(1));
    rig.drive()?;
    let failed = rig.entry(1)?;
    assert_eq!(
        (failed.stage, failed.waiting.as_deref(), place(&failed)),
        (IssueStage::Checking, Some("checks failed"), None)
    );
    ready_pr_lands_past_the_new_push(&mut rig)
}

#[test]
fn bug_381_an_update_conflict_gives_up_the_turn_before_a_new_push() -> Result<()> {
    let mut rig = with_turn(Tree {
        shares_a_file: true,
        ..Tree::default()
    })?;
    rig.staging_moves()?;
    rig.drive()?;
    let blocked = rig.entry(1)?;
    assert!(blocked.workflow.update_conflict.is_some());
    assert_eq!((blocked.stage, place(&blocked)), (IssueStage::Review, None));
    ready_pr_lands_past_the_new_push(&mut rig)
}

#[test]
fn bug_381_a_failed_review_gives_up_the_turn_in_the_pass_that_reads_it() -> Result<()> {
    for (review, kept) in [(PASS, Some(1)), (FAIL, None), ("VERDICT: FAIL", None)] {
        let mut rig = with_turn(Tree::default())?;
        rig.drive()?;
        rig.lanes.finish_lane("drv-demo-1-review", 0, review)?;
        rig.edit(1, |e| e.blocked_by = vec![99])?;
        rig.cfg.paused = true;
        rig.drive()?;
        let read = rig.entry(1)?;
        assert_eq!((read.lane.is_some(), place(&read)), (false, kept), "{review}");
    }
    Ok(())
}
