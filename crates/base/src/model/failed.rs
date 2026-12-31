use super::WorkflowState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What a red check names: its failed gates, and by gate the failed tests of those that run the whole suite.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failed {
    #[serde(default, rename = "failed_gates")]
    pub gates: Vec<String>,
    #[serde(default, rename = "failed_tests", skip_serializing_if = "BTreeMap::is_empty")]
    pub tests: BTreeMap<String, Vec<String>>,
}

impl Failed {
    pub fn new(gates: Vec<String>, tests: BTreeMap<String, Vec<String>>) -> Self {
        Self { gates, tests }
    }
}

impl From<Vec<String>> for Failed {
    fn from(gates: Vec<String>) -> Self {
        Self::new(gates, BTreeMap::new())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedCheck {
    pub pr: u64,
    pub gates: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tests: BTreeMap<String, Vec<String>>,
    pub fix_rounds: u32,
    pub(super) round_counted: bool,
}

impl WorkflowState {
    pub fn record_failed_check(&mut self, pr: u64, round: u32, seen: &Failed) {
        let mut failed = self.failed_check.take().filter(|f| f.pr == pr).unwrap_or_default();
        failed.pr = pr;
        failed.gates.clone_from(&seen.gates);
        failed.tests.clone_from(&seen.tests);
        if round > 0 && !failed.round_counted {
            failed.fix_rounds = failed.fix_rounds.saturating_add(1);
            failed.round_counted = true;
        }
        self.failed_check = Some(failed);
    }
}

#[cfg(test)]
mod tests {
    use super::{Failed, FailedCheck};

    #[test]
    fn a_failure_saved_before_failed_tests_were_kept_still_loads() -> serde_json::Result<()> {
        let old: Failed = serde_json::from_str(r#"{"failed_gates":["rust/test"]}"#)?;
        assert_eq!(old, vec!["rust/test".to_string()].into());
        let old = r#"{"pr":7,"gates":["rust/test"],"fix_rounds":1,"round_counted":true}"#;
        assert!(serde_json::from_str::<FailedCheck>(old)?.tests.is_empty());
        Ok(())
    }
}
