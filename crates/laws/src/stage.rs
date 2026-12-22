//! Issue stage statechart classification: in-flight, terminal and held stages, and the fold's phase projection.

use crate::issue::Phase;

/// Where an issue stands in Drover's flow statechart (mirrors `drover_core::model::IssueStage` one to one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum Stage {
    Queued,
    Spike,
    Design,
    Architect,
    Impl,
    Checking,
    Review,
    Verify,
    Fix,
    ReadyToMerge,
    Merged,
    WaitingAsk,
    Parked,
    Closed,
}

impl Stage {
    /// Every stage, in statechart order.
    pub const ALL: [Self; 14] = [
        Self::Queued,
        Self::Spike,
        Self::Design,
        Self::Architect,
        Self::Impl,
        Self::Checking,
        Self::Review,
        Self::Verify,
        Self::Fix,
        Self::ReadyToMerge,
        Self::Merged,
        Self::WaitingAsk,
        Self::Parked,
        Self::Closed,
    ];

    /// Whether a lane or PR is actively working the issue (counts against the in-flight cap).
    #[must_use]
    pub fn is_in_flight(self) -> bool {
        matches!(
            self,
            Self::Spike
                | Self::Design
                | Self::Architect
                | Self::Impl
                | Self::Checking
                | Self::Review
                | Self::Verify
                | Self::Fix
                | Self::ReadyToMerge
        )
    }

    /// Whether the issue has ended (merged or closed).
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Merged | Self::Closed)
    }

    /// Whether the issue is held by the owner (parked or waiting on an ask).
    #[must_use]
    pub(crate) fn is_held(self) -> bool {
        matches!(self, Self::Parked | Self::WaitingAsk)
    }

    /// Whether an open PR in this stage can still land, so overlapping later PRs should wait for it.
    #[must_use]
    pub(crate) fn can_land(self) -> bool {
        !self.is_terminal() && !self.is_held()
    }

    /// The fold's phase of an issue in this stage.
    #[must_use]
    pub fn phase(self) -> Phase {
        match self {
            Self::Merged => Phase::Merged,
            Self::Closed => Phase::Closed,
            Self::Queued
            | Self::Spike
            | Self::Design
            | Self::Architect
            | Self::Impl
            | Self::Checking
            | Self::Review
            | Self::Verify
            | Self::Fix
            | Self::ReadyToMerge
            | Self::WaitingAsk
            | Self::Parked => Phase::Open,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issue::{admits, Class};

    #[test]
    fn classification_matches_the_statechart() {
        let in_flight = [
            Stage::Spike,
            Stage::Design,
            Stage::Architect,
            Stage::Impl,
            Stage::Checking,
            Stage::Review,
            Stage::Verify,
            Stage::Fix,
            Stage::ReadyToMerge,
        ];
        for s in Stage::ALL {
            assert_eq!(s.is_in_flight(), in_flight.contains(&s), "{s:?}");
            assert_eq!(s.is_terminal(), matches!(s, Stage::Merged | Stage::Closed), "{s:?}");
            assert_eq!(s.is_held(), matches!(s, Stage::Parked | Stage::WaitingAsk), "{s:?}");
            assert_eq!(s.can_land(), !s.is_terminal() && !s.is_held(), "{s:?}");
            assert!(!(s.is_in_flight() && s.is_terminal()), "{s:?}");
            assert_eq!(admits(s.phase(), Class::Other), !s.is_terminal(), "{s:?}");
        }
        assert!(!Stage::Queued.is_in_flight() && !Stage::Queued.is_terminal() && Stage::Queued.can_land());
        assert!(!Stage::Parked.can_land() && !Stage::WaitingAsk.can_land());
        assert!(!Stage::Merged.can_land() && !Stage::Closed.can_land());
        assert!(Stage::Review.can_land());
    }

    #[test]
    fn phase_projects_terminal_stages_only() {
        assert_eq!(Stage::Merged.phase(), Phase::Merged);
        assert_eq!(Stage::Closed.phase(), Phase::Closed);
        for s in Stage::ALL {
            if !s.is_terminal() {
                assert_eq!(s.phase(), Phase::Open, "{s:?}");
            }
        }
    }
}
