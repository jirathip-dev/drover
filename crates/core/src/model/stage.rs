use super::{IssueStage, QueueEntry};
use std::collections::HashSet;
use std::hash::BuildHasher;

/// Optional stage that runs before the impl lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreImplStage {
    Design,
    Architect,
}

impl PreImplStage {
    pub(crate) const ALL: [Self; 2] = [Self::Design, Self::Architect];

    #[must_use]
    pub(crate) fn from_role(role: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|s| s.as_str().eq_ignore_ascii_case(role.trim()))
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Design => "design",
            Self::Architect => "architect",
        }
    }

    #[must_use]
    pub(crate) fn issue_stage(self) -> IssueStage {
        match self {
            Self::Design => IssueStage::Design,
            Self::Architect => IssueStage::Architect,
        }
    }
}

#[must_use]
pub(crate) fn stage_feedback_key(stage: PreImplStage) -> String {
    format!("{}-feedback", stage.as_str())
}

#[must_use]
pub(crate) fn unresolved_blockers<S: BuildHasher>(entry: &QueueEntry, done_issues: &HashSet<u64, S>) -> Vec<u64> {
    entry
        .blocked_by
        .iter()
        .copied()
        .filter(|b| !done_issues.contains(b))
        .collect()
}
