use super::notes::{LAST_FAILURE_HEAD_NOTE, LAST_FAILURE_NOTE};
use super::{IssueStage, QueueEntry, WorkflowState};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Starts the reason of a fix lane that goes on with uncommitted edits in the checkout.
pub const RECOVER: &str = "Resume the interrupted fix in place.";
/// Starts the reason of a fix lane that commits or removes the edits a check left in the checkout.
pub const SETTLE: &str = "Settle the uncommitted edits in the checkout.";
/// Starts the reason of a fix lane that pushes commits the last lane left in the checkout.
pub const PUBLISH: &str = "Publish the unpushed commits in place.";
const FINISH: &str = "Finish the interrupted fix. Resolve the prior findings and conflicts that are still open.";

/// The fix round Drover last started a lane for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixRound {
    pub head: String,
    /// Why the round began, never `RECOVER`, `SETTLE` or `PUBLISH`: those follow from the checkout each time a lane starts.
    pub reason: String,
    /// Drover stopped the lane for a stall or an account at its limit, so the round is not over.
    #[serde(default)]
    pub interrupted: bool,
    /// A fingerprint of the failed check or review at `head` that the round had to repair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

/// The rounds of a PR that `max_rounds` does not count.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewRounds {
    /// Failed reviews without a fix round of Drover, claimed reviews without a verdict, and rounds the owner granted.
    pub free: u32,
    /// The rounds in `free` that the owner granted.
    #[serde(skip_serializing_if = "super::is_default")]
    pub granted: u32,
    /// The head of the last failed review, until Drover starts a fix round or a review passes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unanswered: Option<String>,
    /// Lets the next lane go on with the round of a fix lane that Drover stopped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<FixRound>,
}

impl QueueEntry {
    /// All rounds of the PR, also those `max_rounds` does not count.
    pub fn all_rounds(&self) -> u32 {
        self.round.saturating_add(self.workflow.review_rounds.free)
    }

    /// The fix rounds Drover spent on the PR, also those the owner granted.
    pub fn fix_rounds(&self) -> u32 {
        self.round.saturating_add(self.workflow.review_rounds.granted)
    }

    /// The number of the PR's next review, from 1.
    pub fn review_round(&self) -> u32 {
        self.all_rounds().saturating_add(1)
    }

    pub fn review_failed(&mut self) {
        self.add_free_round();
        self.workflow.review_rounds.unanswered.clone_from(&self.head_sha);
    }

    /// Count a round of the PR that `max_rounds` leaves out.
    pub fn add_free_round(&mut self) {
        let rounds = &mut self.workflow.review_rounds;
        rounds.free = rounds.free.saturating_add(1);
    }

    pub fn review_passed(&mut self) {
        self.workflow.review_rounds.unanswered = None;
    }

    /// Start fix round `round` at `head`. It takes the place of a failed review at the same head.
    pub fn start_round(&mut self, round: u32, head: &str, reason: &str) {
        let failure = self.failure_at(head);
        let rounds = &mut self.workflow.review_rounds;
        if rounds.unanswered.take().is_some_and(|h| h.eq_ignore_ascii_case(head)) {
            rounds.free = rounds.free.saturating_sub(1);
        }
        let before = rounds.fix.take();
        let same = |fix: &FixRound| self.round == round && fix.head.eq_ignore_ascii_case(head);
        let reason = if [RECOVER, SETTLE, PUBLISH].iter().any(|from| reason.starts_with(from)) {
            before.filter(same).map_or_else(|| FINISH.into(), |fix| fix.reason)
        } else {
            reason.into()
        };
        rounds.fix = Some(FixRound {
            head: head.into(),
            reason,
            interrupted: false,
            failure,
        });
        self.round = round;
        self.workflow.start_fix_round();
    }

    /// Drover stops the lane of this entry itself. A fix round it was in goes on with the next lane.
    pub fn interrupt_fix(&mut self) {
        if self.stage == IssueStage::Fix && !self.has_claim() {
            if let Some(fix) = self.workflow.review_rounds.fix.as_mut() {
                fix.interrupted = true;
            }
        }
    }

    /// Somebody else took over the issue, so no later lane goes on with the fix round from before.
    pub fn forget_fix(&mut self) {
        self.workflow.review_rounds.fix = None;
    }

    /// Why the fix round at `head` was started, if it goes on: in stage `Fix`, or if a cloud lane left it unfinished.
    pub fn interrupted_fix(&self, head: &str) -> Option<&str> {
        let fix = self.workflow.review_rounds.fix.as_ref()?;
        let cloud_failed = self.workflow.fixes_here.is_some();
        let in_round = self.stage == IssueStage::Fix || (self.stage == IssueStage::Queued && cloud_failed);
        let goes_on = in_round && fix.interrupted && fix.head.eq_ignore_ascii_case(head);
        goes_on.then_some(fix.reason.as_str())
    }

    fn failure_at(&self, head: &str) -> Option<String> {
        let notes = &self.workflow.notes;
        let here = notes.get(LAST_FAILURE_HEAD_NOTE)?.eq_ignore_ascii_case(head);
        here.then(|| notes.get(LAST_FAILURE_NOTE).map(|text| fingerprint(text)))?
    }

    /// The last fix round, if `head` is a later one and `reason` there is known to be another failure than the round had to repair.
    pub fn round_with_other_failure(&self, head: &str, reason: &str) -> Option<&FixRound> {
        let fix = self.workflow.review_rounds.fix.as_ref()?;
        let known = !fix.interrupted && fix.reason != FINISH && !fix.head.eq_ignore_ascii_case(head);
        let what = |reason| str::split(reason, " in batch ").next().unwrap_or_default();
        let other = if what(&fix.reason) == what(reason) {
            let texts = fix.failure.as_ref().zip(self.failure_at(head));
            what(reason).ends_with(" failed") && texts.is_some_and(|(before, now)| *before != now)
        } else {
            true
        };
        (known && other).then_some(fix)
    }

    /// Give one round back to `max_rounds`. The PR keeps the rounds it had.
    pub fn grant_round(&mut self) {
        if self.round > 0 {
            self.round -= 1;
            self.add_free_round();
            let rounds = &mut self.workflow.review_rounds;
            rounds.granted = rounds.granted.saturating_add(1);
        }
    }

    pub fn reset_rounds(&mut self) {
        self.round = 0;
        self.workflow.review_rounds = ReviewRounds::default();
    }
}

fn fingerprint(text: &str) -> String {
    let words: BTreeSet<&str> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !w.contains(|c: char| c.is_ascii_digit()))
        .collect();
    let bytes = words.iter().flat_map(|w| w.bytes().chain(*b" "));
    let hash = bytes.fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:016x}")
}

impl WorkflowState {
    pub fn start_fix_round(&mut self) {
        self.merge_turn = None;
        self.merge_retry = self.merge_retry.take().filter(|r| !r.fix);
        if let Some(failed) = self.failed_check.as_mut() {
            failed.round_counted = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FINISH, PUBLISH, RECOVER, SETTLE};
    use crate::model::notes::record_findings;
    use crate::model::tests::queued_entry;
    use crate::model::{IssueStage, QueueEntry};

    fn failed_at(entry: &mut QueueEntry, head: &str) {
        entry.head_sha = Some(head.into());
        entry.review_failed();
    }

    #[test]
    fn bug_454_a_failed_review_is_one_round_whoever_repairs_it() -> serde_json::Result<()> {
        let mut entry = queued_entry(&[])?;
        assert_eq!(entry.review_round(), 1);
        failed_at(&mut entry, "aaa");
        assert_eq!((entry.round, entry.review_round()), (0, 2));
        entry.start_round(1, "AAA", "checks failed");
        assert_eq!((entry.round, entry.review_round()), (1, 2));

        failed_at(&mut entry, "bbb");
        assert_eq!((entry.round, entry.review_round()), (1, 3));
        entry.start_round(2, "ccc", "checks failed");
        assert_eq!(
            (entry.round, entry.review_round()),
            (2, 4),
            "repaired, then a check failed"
        );

        failed_at(&mut entry, "ddd");
        entry.review_passed();
        entry.start_round(3, "ddd", "checks failed");
        assert_eq!(
            (entry.round, entry.review_round()),
            (3, 6),
            "the later fix is a round of its own"
        );
        Ok(())
    }

    #[test]
    fn bug_454_a_granted_round_keeps_the_review_round_and_a_reset_clears_it() -> serde_json::Result<()> {
        let mut entry = queued_entry(&[])?;
        entry.grant_round();
        assert_eq!((entry.round, entry.review_round()), (0, 1), "nothing to give back");

        entry.round = 3;
        failed_at(&mut entry, "aaa");
        entry.grant_round();
        assert_eq!((entry.round, entry.review_round()), (2, 5));
        entry.start_round(3, "aaa", "checks failed");
        assert_eq!((entry.round, entry.review_round()), (3, 5));
        assert_eq!(entry.fix_rounds(), 4, "the failed review is none");

        entry.reset_rounds();
        assert_eq!((entry.round, entry.review_round(), entry.fix_rounds()), (0, 1, 0));
        Ok(())
    }

    #[test]
    fn only_a_fix_lane_that_drover_stopped_leaves_its_round_open() -> serde_json::Result<()> {
        let mut entry = queued_entry(&[])?;
        entry.stage = IssueStage::Fix;
        entry.interrupt_fix();
        assert_eq!(entry.interrupted_fix("aaa"), None, "a round from before this record");

        entry.start_round(2, "aaa", "review failed");
        assert_eq!(entry.interrupted_fix("aaa"), None, "the lane ended by itself");
        entry.interrupt_fix();
        assert_eq!(entry.interrupted_fix("AAA"), Some("review failed"));
        assert_eq!(entry.interrupted_fix("bbb"), None, "the lane pushed first");
        let saved: QueueEntry = serde_json::from_value(serde_json::to_value(&entry)?)?;
        assert_eq!(saved, entry);

        entry.stage = IssueStage::Review;
        assert_eq!(entry.interrupted_fix("aaa"), None);
        entry.stage = IssueStage::Fix;
        entry.start_round(2, "aaa", "review failed");
        assert_eq!((entry.round, entry.interrupted_fix("aaa")), (2, None));

        entry.claimed_by = Some("alice".into());
        entry.interrupt_fix();
        assert_eq!(entry.interrupted_fix("aaa"), None, "the claim takes over");
        Ok(())
    }

    #[test]
    fn a_round_keeps_the_reason_it_began_with_when_a_lane_only_goes_on_in_the_checkout() -> serde_json::Result<()> {
        let recover = format!("{RECOVER} Inspect git status.");
        let publish = format!("{PUBLISH} Review the log.");
        let mut entry = queued_entry(&[])?;
        entry.stage = IssueStage::Fix;
        entry.start_round(1, "aaa", "checks failed");
        for reason in [&recover, &publish, &recover] {
            entry.start_round(1, "AAA", reason);
            entry.interrupt_fix();
            assert_eq!(entry.interrupted_fix("aaa"), Some("checks failed"), "{reason}");
        }
        let settle = format!("{SETTLE} Not committed: laws.txt.");
        for (round, head, reason) in [(2, "aaa", &recover), (2, "bbb", &recover), (2, "aaa", &settle)] {
            entry.start_round(1, "aaa", "checks failed");
            entry.start_round(round, head, reason);
            entry.interrupt_fix();
            assert_eq!(entry.interrupted_fix(head), Some(FINISH), "{round} {head}");
        }
        entry.forget_fix();
        assert_eq!(entry.interrupted_fix("bbb"), None);
        Ok(())
    }

    #[test]
    fn a_failure_is_another_one_only_when_both_are_known_and_differ() -> serde_json::Result<()> {
        let slow = "check failed: parser drops a byte in 3.21s at 8f3e1";
        for (before, now, other) in [
            (
                ("checks failed", slow),
                ("checks failed", "check failed: lexer panics"),
                true,
            ),
            (
                ("checks failed", slow),
                ("checks failed", &slow.replace("3.21", "4.7")),
                false,
            ),
            (("checks failed", slow), ("checks failed in batch b1", slow), false),
            (("checks failed", slow), ("review failed", slow), true),
            (("checks failed", ""), ("checks failed", slow), false),
            (("conflicts in a.rs", slow), ("conflicts in a.rs", "other text"), false),
            (("conflicts in a.rs", ""), ("conflicts in b.rs", ""), true),
            ((RECOVER, slow), ("review failed", "other text"), false),
        ] {
            let mut entry = queued_entry(&[])?;
            record_findings(&mut entry, Some("aaa"), before.1);
            entry.start_round(1, "aaa", before.0);
            assert_eq!(entry.round_with_other_failure("AAA", now.0), None, "unchanged code");
            record_findings(&mut entry, Some("bbb"), now.1);
            assert_eq!(
                entry.round_with_other_failure("bbb", now.0).is_some(),
                other,
                "{before:?} {now:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn an_entry_saved_before_review_rounds_still_loads() -> serde_json::Result<()> {
        let mut saved = serde_json::to_value(queued_entry(&[])?)?;
        assert_eq!(saved["workflow"].get("review_rounds"), None, "left out while empty");
        saved["round"] = 4.into();
        let entry: QueueEntry = serde_json::from_value(saved)?;
        assert_eq!(entry.review_round(), 5);
        Ok(())
    }
}
