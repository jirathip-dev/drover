use super::{head, place, turn, Rig, Tree, AHEAD};
use crate::db::Store;
use crate::drive::merge_turn::update_failed;
use crate::drive::stuck_merge::MERGE_TRIES;
use crate::drive::sync_matched_pr_metadata;
use crate::host::RepoHost;
use crate::model::{CheckState, HostPr, IssueStage, MergeRetry, RETRY_STUCK_MERGE_OPTION};
use crate::test_support::green_pr;
use anyhow::{anyhow, Result};

fn replace_pr(rig: &Rig, checks: CheckState) -> Result<()> {
    let sha = head(11, 0);
    let pr = HostPr {
        number: 11,
        issue: Some(1),
        body: "Fixes #1".into(),
        head_branch: "drover/issue-1".into(),
        ..green_pr(&sha)
    };
    rig.tree.host.with_state(|s| {
        if let Some(old) = s.prs.get_mut(&10) {
            old.state = "closed".into();
        }
        s.checks.insert(sha, checks);
        s.prs.insert(pr.number, pr);
    })
}

fn retry(rig: &Rig, tries: u32, retry_at: i64, update_error: Option<&str>) -> Result<MergeRetry> {
    Ok(MergeRetry {
        pr: 10,
        head: rig.entry(1)?.head_sha.ok_or_else(|| anyhow!("no head"))?,
        tries,
        retry_at,
        reason: "the host said no".into(),
        unconfirmed: false,
        refresh: false,
        update_error: update_error.map(String::from),
        fix: false,
    })
}

fn ready_with_retry(tries: u32, retry_at: i64, update_error: Option<&str>) -> Result<Rig> {
    let rig = Rig::new(Tree::default())?;
    rig.ready(1)?;
    let failed = retry(&rig, tries, retry_at, update_error)?;
    rig.edit(1, |e| {
        e.workflow.merge_turn = Some(turn(1));
        e.workflow.merge_retry = Some(failed);
    })?;
    Ok(rig)
}

#[test]
fn bug_381_a_replacement_pr_does_not_get_the_turn_of_the_closed_one() -> Result<()> {
    for ci in [false, true] {
        let mut rig = Rig::repeating(Tree::default())?;
        assert_eq!(place(&rig.entry(1)?), Some(1));
        if ci {
            rig.cfg.check_cmd = None;
        }
        replace_pr(&rig, if ci { CheckState::Pending } else { CheckState::None })?;
        rig.drive()?;
        let replaced = rig.entry(1)?;
        assert_eq!(
            (replaced.pr_number, place(&replaced)),
            (Some(11), None),
            "host CI: {ci}"
        );
        rig.ready(3)?;
        rig.drive()?;
        assert_eq!(rig.landed()?, [3], "host CI: {ci}");
    }
    Ok(())
}

#[test]
fn bug_381_a_closed_pr_without_a_replacement_gives_up_its_turn() -> Result<()> {
    let rig = Rig::repeating(Tree::default())?;
    rig.edit(1, |e| e.blocked_by = vec![99])?;
    rig.tree.host.with_state(|s| {
        if let Some(old) = s.prs.get_mut(&10) {
            old.state = "closed".into();
        }
    })?;
    rig.drive()?;
    let detached = rig.entry(1)?;
    assert_eq!((detached.pr_number, place(&detached)), (None, None));
    Ok(())
}

#[test]
fn bug_381_an_owner_retry_goes_behind_the_turns_taken_before_the_answer() -> Result<()> {
    let rig = ready_with_retry(MERGE_TRIES, 0, None)?;
    rig.checked(3)?;
    rig.edit(3, |e| e.workflow.merge_turn = Some(turn(2)))?;
    rig.drive()?;
    let asked = rig.entry(1)?;
    assert_eq!((asked.stage, place(&asked)), (IssueStage::WaitingAsk, None));

    let asks = rig.store.list_asks(Some("demo"), true)?;
    let ask = asks.first().ok_or_else(|| anyhow!("no ask"))?;
    rig.store.answer_ask(&ask.id, RETRY_STUCK_MERGE_OPTION, "owner")?;
    rig.drive()?;
    let retried = rig.entry(1)?;
    assert_eq!(rig.landed()?, Vec::<u64>::new());
    assert_eq!(
        retried.waiting.as_deref(),
        Some("ready, merges after PR #30 (issue #3), which is ahead in line")
    );
    assert_eq!(place(&retried), Some(3));
    Ok(())
}

#[test]
fn bug_381_any_open_ask_gives_up_the_turn() -> Result<()> {
    let rig = Rig::repeating(Tree::default())?;
    assert_eq!(place(&rig.entry(1)?), Some(1));
    rig.store
        .create_ask("demo", Some(1), "ci-edit", "May it?", &["Yes".into()], "test")?;
    rig.drive()?;
    assert_eq!(place(&rig.entry(1)?), None);
    Ok(())
}

#[test]
fn bug_381_a_failed_update_before_a_merge_retry_holds_nobody() -> Result<()> {
    let later = Store::now_ts() + 600;
    for (update_error, landed) in [(Some("no network"), vec![3]), (None, vec![])] {
        let rig = ready_with_retry(1, later, update_error)?;
        rig.drive()?;
        let note = retry(&rig, 1, later, update_error)?.note();
        assert_eq!(rig.entry(1)?.waiting, Some(note));
        rig.ready(3)?;
        rig.drive()?;
        assert_eq!(rig.landed()?, landed, "{update_error:?}");
        if update_error.is_none() {
            assert_eq!(rig.entry(3)?.waiting.as_deref(), Some(AHEAD));
        }
    }
    Ok(())
}

#[test]
fn bug_381_an_update_error_counts_only_for_the_head_the_host_shows_now() -> Result<()> {
    let rig = ready_with_retry(1, 0, Some("no network"))?;
    let mut failed = rig.entry(1)?;
    let mut pr = rig.tree.host.get_pr(10)?;
    assert!(update_failed(&failed, &pr));
    failed.head_sha = Some(head(1, 7));
    assert!(update_failed(&failed, &pr), "the stored head does not count");
    pr.number = 11;
    assert!(!update_failed(&failed, &pr));
    pr.number = 10;
    pr.head_sha = head(1, 7);
    assert!(!update_failed(&failed, &pr));
    Ok(())
}

#[test]
fn bug_381_adopting_another_pr_by_hand_gives_up_the_turn_and_the_same_pr_keeps_it() -> Result<()> {
    let rig = Rig::new(Tree::default())?;
    rig.ready(1)?;
    rig.edit(1, |e| e.workflow.merge_turn = Some(turn(1)))?;
    let same = rig.tree.host.with_state(|s| s.prs.get(&10).cloned())?;
    let same = same.ok_or_else(|| anyhow!("no PR"))?;
    let other = HostPr {
        number: 11,
        ..same.clone()
    };
    for (pr, kept) in [(same, Some(1)), (other, None)] {
        rig.store.queue_add_from_pr("demo", 1, None, None, &[], &pr, "owner")?;
        assert_eq!(place(&rig.entry(1)?), kept, "PR #{}", pr.number);
    }
    Ok(())
}

#[test]
fn bug_381_a_turn_belongs_to_one_pr_number_not_to_one_head() -> Result<()> {
    let rig = Rig::new(Tree::default())?;
    rig.ready(1)?;
    let mut entry = rig.entry(1)?;
    entry.workflow.merge_turn = Some(turn(1));
    let mut pr = HostPr {
        number: 10,
        ..green_pr(&head(1, 7))
    };
    sync_matched_pr_metadata(&mut entry, &pr, false);
    assert_eq!(place(&entry), Some(1));
    pr.number = 11;
    sync_matched_pr_metadata(&mut entry, &pr, false);
    assert_eq!(place(&entry), None);
    Ok(())
}
