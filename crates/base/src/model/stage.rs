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
    pub const ALL: [Self; 2] = [Self::Design, Self::Architect];

    #[must_use]
    pub fn from_role(role: &str) -> Option<Self> {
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
    pub fn issue_stage(self) -> IssueStage {
        match self {
            Self::Design => IssueStage::Design,
            Self::Architect => IssueStage::Architect,
        }
    }
}

#[must_use]
pub fn stage_feedback_key(stage: PreImplStage) -> String {
    format!("{}-feedback", stage.as_str())
}

#[must_use]
pub fn unresolved_blockers<S: BuildHasher>(entry: &QueueEntry, done_issues: &HashSet<u64, S>) -> Vec<u64> {
    entry
        .blocked_by
        .iter()
        .copied()
        .filter(|b| !done_issues.contains(b))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{stage_feedback_key, unresolved_blockers, PreImplStage};
    use crate::model::tests::queued_entry;
    use crate::model::IssueStage;
    use std::collections::HashSet;

    #[test]
    fn a_role_names_its_pre_impl_stage_in_any_case() {
        assert_eq!(PreImplStage::from_role(" DESIGN "), Some(PreImplStage::Design));
        assert_eq!(PreImplStage::from_role("architect"), Some(PreImplStage::Architect));
        assert_eq!(PreImplStage::from_role("impl"), None);
    }

    #[test]
    fn a_pre_impl_stage_keeps_its_name_issue_stage_and_feedback_key() {
        let named = PreImplStage::ALL.map(|s| (s.as_str(), s.issue_stage(), stage_feedback_key(s)));
        assert_eq!(
            named,
            [
                ("design", IssueStage::Design, "design-feedback".to_string()),
                ("architect", IssueStage::Architect, "architect-feedback".to_string()),
            ]
        );
    }

    #[test]
    fn only_blockers_that_are_not_done_stay_unresolved() -> serde_json::Result<()> {
        let entry = queued_entry(&[3, 4, 5])?;
        assert_eq!(unresolved_blockers(&entry, &HashSet::from([4])), [3, 5]);
        assert_eq!(
            unresolved_blockers(&entry, &HashSet::from([3, 4, 5])),
            Vec::<u64>::new()
        );
        Ok(())
    }
}
