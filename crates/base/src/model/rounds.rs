use super::{QueueEntry, WorkflowState};
use serde::{Deserialize, Serialize};

/// The rounds of a PR that `max_rounds` does not count.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewRounds {
    /// Failed reviews without a fix round of Drover, claimed reviews without a verdict, and rounds the owner granted.
    pub free: u32,
    /// The head of the last failed review, until Drover starts a fix round or a review passes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unanswered: Option<String>,
}

impl QueueEntry {
    /// All rounds of the PR, also those `max_rounds` does not count.
    pub fn all_rounds(&self) -> u32 {
        self.round.saturating_add(self.workflow.review_rounds.free)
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
    pub fn start_round(&mut self, round: u32, head: &str) {
        let rounds = &mut self.workflow.review_rounds;
        if rounds.unanswered.take().is_some_and(|h| h.eq_ignore_ascii_case(head)) {
            rounds.free = rounds.free.saturating_sub(1);
        }
        self.round = round;
        self.workflow.start_fix_round();
    }

    /// Give one round back to `max_rounds`. The PR keeps the rounds it had.
    pub fn grant_round(&mut self) {
        if self.round > 0 {
            self.round -= 1;
            self.add_free_round();
        }
    }

    pub fn reset_rounds(&mut self) {
        self.round = 0;
        self.workflow.review_rounds = ReviewRounds::default();
    }
}

impl WorkflowState {
    pub fn start_fix_round(&mut self) {
        self.merge_turn = None;
        if let Some(failed) = self.failed_check.as_mut() {
            failed.round_counted = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::model::tests::queued_entry;
    use crate::model::QueueEntry;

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
        entry.start_round(1, "AAA");
        assert_eq!((entry.round, entry.review_round()), (1, 2));

        failed_at(&mut entry, "bbb");
        assert_eq!((entry.round, entry.review_round()), (1, 3));
        entry.start_round(2, "ccc");
        assert_eq!(
            (entry.round, entry.review_round()),
            (2, 4),
            "repaired, then a check failed"
        );

        failed_at(&mut entry, "ddd");
        entry.review_passed();
        entry.start_round(3, "ddd");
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
        entry.start_round(3, "aaa");
        assert_eq!((entry.round, entry.review_round()), (3, 5));

        entry.reset_rounds();
        assert_eq!((entry.round, entry.review_round()), (0, 1));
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
