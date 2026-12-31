use crate::db::Store;
use crate::model::notes::{LAST_FAILURE_HEAD_NOTE, LAST_FAILURE_NOTE};
use crate::model::rounds::{FixRound, ReviewRounds};
use crate::model::{IssueStage, MergeTurn, QueueEntry, WorkflowState};
use anyhow::Result;

const LEFT: &str = "issue left the queue";
const CHANGED: &str = "queue entry changed";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedPrState {
    pub pr_number: Option<u64>,
    pub pr_head_branch: Option<String>,
    pub head_sha: Option<String>,
    stage: IssueStage,
    merge_turn: Option<MergeTurn>,
    fix: Option<FixRound>,
}

impl ExpectedPrState {
    pub fn from_entry(entry: &QueueEntry) -> Self {
        Self {
            pr_number: entry.pr_number,
            pr_head_branch: entry.workflow.pr_head_branch.clone(),
            head_sha: entry.head_sha.clone(),
            stage: entry.stage,
            merge_turn: entry.workflow.merge_turn,
            fix: entry.workflow.review_rounds.fix.clone(),
        }
    }

    pub fn matches(&self, fresh: &QueueEntry) -> bool {
        self.pr_number == fresh.pr_number
            && self.pr_head_branch == fresh.workflow.pr_head_branch
            && self.head_sha == fresh.head_sha
    }

    pub(super) fn allows_spawn(&self, fresh: &QueueEntry) -> bool {
        self.matches(fresh) && self.fix == fresh.workflow.review_rounds.fix
    }

    pub(super) fn workflow_to_save(&self, fresh: &WorkflowState, entry: &WorkflowState) -> WorkflowState {
        let mut saved = entry.clone();
        if fresh.merge_turn.is_none() && saved.merge_turn == self.merge_turn {
            saved.merge_turn = None;
        }
        if fresh.review_rounds.fix.is_none() && saved.review_rounds.fix == self.fix {
            saved.review_rounds.fix = None;
        }
        saved
    }
}

impl Store {
    /// Run `save` for ended `lane` in one transaction, with the claim the issue has now. `None` if it was parked, or its lane or PR head changed.
    pub fn queue_end_lane<R>(
        &self,
        entry: &mut QueueEntry,
        lane: &str,
        save: impl FnOnce(&Self, &mut QueueEntry) -> Result<R>,
    ) -> Result<Option<R>> {
        let expected_pr = ExpectedPrState::from_entry(entry);
        self.in_immediate_tx(|s| {
            let fresh = s.queue_get(&entry.repo, entry.issue)?;
            let Some(fresh) = fresh.filter(|f| f.lane.as_deref() == Some(lane) && expected_pr.matches(f)) else {
                s.lane_watch_forget(lane)?;
                return Ok(None);
            };
            if (&entry.claimed_by, entry.claimed_until) != (&fresh.claimed_by, fresh.claimed_until) {
                entry.claimed_by.clone_from(&fresh.claimed_by);
                entry.claimed_until = fresh.claimed_until;
                entry.waiting.clone_from(&fresh.waiting);
            }
            if !s.drive_save_allowed(&fresh, entry, &expected_pr, false)? {
                s.lane_watch_forget(lane)?;
                return Ok(None);
            }
            save(s, entry).map(Some)
        })
    }

    /// Save the lane errors and the waiting reason of `entry`, with one event if `event` is set. `false` if its stage, lane or PR changed.
    pub fn queue_save_lane_error(
        &self,
        entry: &QueueEntry,
        expected: &ExpectedPrState,
        event: Option<&serde_json::Value>,
        actor: &str,
    ) -> Result<bool> {
        self.in_immediate_tx(|s| {
            let fresh = s.queue_get(&entry.repo, entry.issue)?;
            let same = |f: &QueueEntry| f.stage == expected.stage && f.lane == entry.lane && expected.matches(f);
            let Some(mut fresh) = fresh.filter(same) else {
                return Ok(false);
            };
            fresh.workflow.lane_errors.clone_from(&entry.workflow.lane_errors);
            if !fresh.is_claimed_at(Self::now_ts()) {
                fresh.waiting.clone_from(&entry.waiting);
            }
            fresh.updated_at = entry.updated_at;
            s.queue_upsert(&fresh)?;
            if let Some(data) = event {
                s.append_event(&entry.repo, Some(entry.issue), "drive-error", actor, data)?;
            }
            Ok(true)
        })
    }

    /// Save what the check of an entry in `round` ended with, and leave a claim made meanwhile in place. Gives the reason if it cannot be saved.
    pub fn queue_end_check(
        &self,
        (repo, issue, round): (&str, u64, u32),
        expected: &ExpectedPrState,
        end: impl FnOnce(&mut QueueEntry),
    ) -> Result<Option<&'static str>> {
        self.in_immediate_tx(|s| {
            if let Some(why) = s.queue_check_refusal((repo, issue, round), expected)? {
                return Ok(Some(why));
            }
            let Some(fresh) = s.queue_get(repo, issue)? else {
                return Ok(Some(LEFT));
            };
            let mut entry = fresh.clone();
            end(&mut entry);
            entry.claimed_by.clone_from(&fresh.claimed_by);
            entry.claimed_until = fresh.claimed_until;
            if fresh.is_claimed_at(Self::now_ts()) {
                entry.waiting.clone_from(&fresh.waiting);
            }
            let saved = s.queue_save_drive_in_tx(&fresh, &entry, expected, false)?;
            Ok((!saved).then_some(CHANGED))
        })
    }

    /// Why the result of a check of an entry in `round` cannot be saved now, or `None` if it can.
    pub fn queue_check_refusal(
        &self,
        (repo, issue, round): (&str, u64, u32),
        expected: &ExpectedPrState,
    ) -> Result<Option<&'static str>> {
        let Some(fresh) = self.queue_get(repo, issue)? else {
            return Ok(Some(LEFT));
        };
        if fresh.stage == IssueStage::Parked {
            return Ok(Some("issue is parked"));
        }
        let waits = fresh.stage == IssueStage::Checking && fresh.lane.is_none() && fresh.round == round;
        Ok((!waits || !expected.matches(&fresh)).then_some(CHANGED))
    }

    pub(super) fn end_merge_turn(&self, repo: &str, issue: Option<u64>) -> Result<()> {
        let entry = issue.map(|n| self.queue_get(repo, n)).transpose()?.flatten();
        if let Some(mut entry) = entry.filter(|e| e.workflow.merge_turn.is_some()) {
            entry.workflow.merge_turn = None;
            self.queue_upsert(&entry)?;
        }
        Ok(())
    }
}

pub(super) fn sync_workflow(fresh: &mut WorkflowState, entry: &WorkflowState, reset_round: bool) -> bool {
    let mut changed = reset_round;
    if reset_round {
        fresh.clear_impl_retry();
        fresh.review_rounds = ReviewRounds::default();
    }
    if fresh.pr_head_branch != entry.pr_head_branch {
        fresh.pr_head_branch.clone_from(&entry.pr_head_branch);
        changed = true;
    }
    if fresh.verify.is_some() && entry.verify.is_none() {
        fresh.verify = None;
        changed = true;
    }
    if fresh.update_conflict.is_some() && entry.update_conflict.is_none() {
        fresh.update_conflict = None;
        changed = true;
    }
    if fresh.merge_turn.is_some() && entry.merge_turn.is_none() {
        fresh.merge_turn = None;
        changed = true;
    }
    for key in [LAST_FAILURE_NOTE, LAST_FAILURE_HEAD_NOTE] {
        if !entry.notes.contains_key(key) && fresh.notes.remove(key).is_some() {
            changed = true;
        }
    }
    if fresh.heavy_bypasses != entry.heavy_bypasses {
        fresh.heavy_bypasses = entry.heavy_bypasses;
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::ExpectedPrState;
    use crate::db::Store;
    use crate::model::{IssueStage, MergeTurn, QueueEntry};
    use crate::test_support::queue_entry;
    use anyhow::{anyhow, Result};

    fn queued(store: &Store) -> Result<QueueEntry> {
        store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("not queued"))
    }

    fn with_turns() -> Result<Store> {
        let store = Store::open_memory()?;
        for issue in [1, 2] {
            let mut entry = queue_entry("demo", issue, 1, IssueStage::Review);
            entry.workflow.merge_turn = Some(MergeTurn { place: issue, since: 1 });
            store.queue_upsert(&entry)?;
        }
        Ok(store)
    }

    #[test]
    fn bug_381_opening_an_ask_ends_only_the_merge_turn_of_its_issue() -> Result<()> {
        let store = with_turns()?;
        let before = queued(&store)?;
        store.create_ask("demo", None, "deploy", "Promote?", &[], "test")?;
        store.create_ask("other", Some(1), "ci-edit", "May it?", &[], "test")?;
        assert_eq!(queued(&store)?, before);

        store.create_ask("demo", Some(1), "ci-edit", "May it?", &[], "test")?;
        let mut ended = before;
        ended.workflow.merge_turn = None;
        assert_eq!(queued(&store)?, ended);
        let other = store.queue_get("demo", 2)?.and_then(|e| e.workflow.merge_turn);
        assert_eq!(other.map(|t| t.place), Some(2));
        Ok(())
    }

    #[test]
    fn bug_381_a_save_from_before_the_ask_does_not_bring_the_turn_back_but_a_new_turn_is_saved() -> Result<()> {
        let store = with_turns()?;
        let mut entry = queued(&store)?;
        let expected = ExpectedPrState::from_entry(&entry);
        store.create_ask("demo", Some(1), "ci-edit", "May it?", &[], "test")?;
        entry.waiting = Some("waiting for owner approval".into());
        assert!(store.queue_save_drive_expected(&entry, &expected)?);
        let saved = queued(&store)?;
        assert_eq!((&saved.waiting, saved.workflow.merge_turn), (&entry.waiting, None));

        let taken = Some(MergeTurn { place: 3, since: 2 });
        entry.workflow.merge_turn = taken;
        assert!(store.queue_save_drive_expected(&entry, &expected)?);
        assert_eq!(queued(&store)?.workflow.merge_turn, taken);
        Ok(())
    }

    #[test]
    fn issue_148_a_save_from_before_a_claim_does_not_bring_the_interrupted_fix_back() -> Result<()> {
        let store = Store::open_memory()?;
        let mut loaded = queue_entry("demo", 1, 1, IssueStage::Fix);
        loaded.start_round(1, "aaa", "checks failed");
        store.queue_upsert(&loaded)?;
        store.queue_claim_with_event("demo", 1, None, None, "alice", None, true, None, "t")?;
        store.queue_unclaim_with_event("demo", 1, None, true, false, "t")?;
        loaded.interrupt_fix();
        assert!(store.queue_save_drive(&loaded)?);
        assert_eq!(queued(&store)?.interrupted_fix("aaa"), None);

        let expected = ExpectedPrState::from_entry(&queued(&store)?);
        loaded.start_round(2, "aaa", "review failed");
        assert!(store.queue_save_drive_expected(&loaded, &expected)?);
        assert_eq!(queued(&store)?.workflow.review_rounds, loaded.workflow.review_rounds);
        Ok(())
    }

    #[test]
    fn issue_529_the_end_of_a_check_is_saved_only_while_the_entry_waits_for_it() -> Result<()> {
        type Change = fn(&mut QueueEntry);
        let changes: [(Option<&str>, Change); 6] = [
            (None, |_| ()),
            (Some("queue entry changed"), |e| e.stage = IssueStage::Fix),
            (Some("queue entry changed"), |e| e.lane = Some("rev".into())),
            (Some("queue entry changed"), |e| e.round += 1),
            (Some("queue entry changed"), |e| e.head_sha = Some("new".into())),
            (Some("issue is parked"), |e| e.stage = IssueStage::Parked),
        ];
        for (refused, change) in changes {
            let store = Store::open_memory()?;
            let checked = queue_entry("demo", 1, 1, IssueStage::Checking);
            let expected = ExpectedPrState::from_entry(&checked);
            let end = |s: &Store| {
                s.queue_end_check(("demo", 1, checked.round), &expected, |e| {
                    e.waiting = Some("checks failed".into());
                })
            };
            assert_eq!(end(&store)?, Some("issue left the queue"));
            let mut now = checked.clone();
            change(&mut now);
            store.queue_upsert(&now)?;
            let before = queued(&store)?;
            assert_eq!(end(&store)?, refused);
            assert_eq!(queued(&store)? == before, refused.is_some());
        }
        Ok(())
    }

    #[test]
    fn bug_454_the_end_of_a_lane_is_saved_with_the_claim_of_now_and_only_for_its_lane_and_head() -> Result<()> {
        let store = with_turns()?;
        let mut before = queued(&store)?;
        (before.lane, before.head_sha) = (Some("rev".into()), Some("aaa".into()));
        store.queue_upsert(&before)?;
        store.queue_claim_with_event("demo", 1, None, None, "alice", None, true, None, "t")?;
        let claimed = queued(&store)?;

        for (lane, head) in [("other", "aaa"), ("rev", "bbb")] {
            let mut entry = before.clone();
            entry.head_sha = Some(head.into());
            let saved = store.queue_end_lane(&mut entry, lane, |s, e| s.queue_save_drive(e))?;
            assert_eq!((saved, entry.claimed_by), (None, None), "{lane} {head}");
            assert_eq!(queued(&store)?, claimed, "{lane} {head}");
        }

        let mut entry = before;
        entry.lane = None;
        entry.add_free_round();
        let saved = store.queue_end_lane(&mut entry, "rev", |s, e| s.queue_save_drive(e))?;
        assert_eq!(saved, Some(true));
        let after = queued(&store)?;
        assert_eq!((after.review_round(), after.lane), (claimed.review_round() + 1, None));
        assert_eq!(
            (after.claimed_by, after.claimed_until, after.waiting),
            (claimed.claimed_by, claimed.claimed_until, claimed.waiting)
        );
        Ok(())
    }
}
