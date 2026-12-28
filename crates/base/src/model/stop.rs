use super::{IssueStage, QueueEntry};
use serde::{Deserialize, Serialize};

/// A cloud lane that Drover tried to close and still tracks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudUnclosed {
    /// Why the last try failed.
    pub note: String,
    /// Drover ended the lane in the middle of its work, so its commits are not a finished result.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
}

/// The `reason` of a `lane-ended` event: the lane made no output, or its account was at its limit.
pub const STALLED: &str = "stalled";
pub const RATE_LIMITED: &str = "rate-limited";

/// A lane Drover decided to close, saved before it asks Shed and kept until the lane is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneStop {
    pub lane: String,
    pub cwd: String,
    pub why: StopReason,
}

/// Why Drover closes a lane. New lanes of `provider` then start on `to`, and an unused lane gives its issue back to `stage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum StopReason {
    Stalled {
        silent_secs: i64,
        respawns: u32,
        escalate: bool,
    },
    RateLimited {
        provider: String,
        from: Option<String>,
        to: String,
    },
    Unused {
        stage: IssueStage,
        waiting: Option<String>,
    },
}

impl QueueEntry {
    /// The stop of the tracked lane that Shed has not finished yet.
    pub fn stopping(&self) -> Option<&LaneStop> {
        self.workflow
            .stopping
            .as_ref()
            .filter(|stop| self.lane.as_ref() == Some(&stop.lane))
    }

    /// The unused lane is gone. An issue that moved on since keeps its stage.
    pub fn give_back(&mut self, stage: IssueStage, waiting: Option<String>) {
        self.lane = None;
        if self.stage.is_in_flight() || self.stage == stage {
            self.stage = stage;
            self.waiting = waiting;
        }
        self.yield_to_claim();
    }
}

#[cfg(test)]
mod tests {
    use super::{LaneStop, StopReason};
    use crate::model::tests::queued_entry;
    use crate::model::{IssueStage, QueueEntry};

    #[test]
    fn a_saved_stop_counts_only_for_the_tracked_lane_and_ends_with_the_next_one() -> serde_json::Result<()> {
        let mut entry = queued_entry(&[])?;
        for why in [
            StopReason::Stalled {
                silent_secs: 1300,
                respawns: 2,
                escalate: true,
            },
            StopReason::RateLimited {
                provider: "claude".into(),
                from: None,
                to: "bob".into(),
            },
            StopReason::Unused {
                stage: IssueStage::Checking,
                waiting: Some("disk".into()),
            },
        ] {
            entry.workflow.stopping = Some(LaneStop {
                lane: "fix".into(),
                cwd: "/tmp/x".into(),
                why,
            });
            entry.lane = Some("review".into());
            assert_eq!(entry.stopping(), None);
            entry.lane = Some("fix".into());
            let saved: QueueEntry = serde_json::from_value(serde_json::to_value(&entry)?)?;
            assert_eq!(saved.stopping(), entry.workflow.stopping.as_ref());
        }
        entry.workflow.lane_started(false);
        assert_eq!(entry.stopping(), None);
        Ok(())
    }

    #[test]
    fn an_unused_lane_gives_the_issue_back_unless_it_was_parked_since() -> serde_json::Result<()> {
        for (now, after) in [
            (IssueStage::Fix, IssueStage::Checking),
            (IssueStage::Parked, IssueStage::Parked),
        ] {
            let mut entry = queued_entry(&[])?;
            (entry.stage, entry.lane) = (now, Some("fix".into()));
            entry.give_back(IssueStage::Checking, None);
            assert_eq!((entry.stage, entry.lane), (after, None));
        }
        Ok(())
    }
}
