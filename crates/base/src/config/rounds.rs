use super::AutoAnswer;
use crate::heavy::commands::Turns;
use serde::{Deserialize, Serialize};

/// How the review and fix rounds of a PR go.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundsConfig {
    /// The review of a PR from which only P0 and P1 findings fail it (default: 5; `1` is the first review).
    #[serde(default = "default_blockers_only_from_round")]
    pub blockers_only_from_round: u32,
    /// Fix lanes of a Gatekeeper repo rerun the failed gates, the core gates and related tests, not the full check (default: off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub light_fix_checks: bool,
    /// Gates that run the whole test suite: with `light_fix_checks`, a fix lane runs only their failed tests, by name (default: none).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub whole_suite_gates: Vec<String>,
    /// Routine asks Drover may answer itself (`[[repo.<name>.auto_answer]]`), each up to its limit. Empty asks the owner everything.
    #[serde(default, rename = "auto_answer", skip_serializing_if = "Vec::is_empty")]
    pub auto_answers: Vec<AutoAnswer>,
    /// Where full checks on this host wait for their turn. Set when the config is read from its file, never written to it.
    #[serde(skip)]
    pub turns: Option<Turns>,
}

impl Default for RoundsConfig {
    fn default() -> Self {
        Self {
            blockers_only_from_round: default_blockers_only_from_round(),
            light_fix_checks: false,
            whole_suite_gates: Vec::new(),
            auto_answers: Vec::new(),
            turns: None,
        }
    }
}

impl RoundsConfig {
    /// The `whole_suite_gates` in force: none while `light_fix_checks` is off.
    pub fn heavy_gates(&self) -> &[String] {
        if self.light_fix_checks {
            &self.whole_suite_gates
        } else {
            &[]
        }
    }
}

fn default_blockers_only_from_round() -> u32 {
    5
}

pub(super) fn default_max_rounds() -> u32 {
    3
}

#[cfg(test)]
mod tests {
    use crate::config::RepoConfig;

    #[test]
    fn a_repo_sets_its_round_settings_beside_the_others() -> Result<(), toml::de::Error> {
        let repo = |set: &str| toml::from_str::<RepoConfig>(&format!("provider = \"anvil\"\nslug = \"demo\"\n{set}"));
        for unset in [repo("")?, RepoConfig::default()] {
            assert_eq!(unset.rounds.blockers_only_from_round, 5);
            assert!(!unset.rounds.light_fix_checks);
            assert_eq!(unset.rounds.whole_suite_gates, Vec::<String>::new());
        }
        assert_eq!(repo("blockers_only_from_round = 3")?.rounds.blockers_only_from_round, 3);
        assert!(repo("light_fix_checks = true")?.rounds.light_fix_checks);
        let suites = "whole_suite_gates = [\"rust/test\"]";
        let off = repo(suites)?.rounds;
        assert_eq!(off.whole_suite_gates, ["rust/test"]);
        assert_eq!(off.heavy_gates(), Vec::<String>::new());
        let on = repo(&format!("light_fix_checks = true\n{suites}"))?.rounds;
        assert_eq!(on.heavy_gates(), ["rust/test"]);
        Ok(())
    }
}
