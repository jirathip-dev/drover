use super::AutoAnswer;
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
    /// Routine asks Drover may answer itself (`[[repo.<name>.auto_answer]]`), each up to its limit. Empty asks the owner everything.
    #[serde(default, rename = "auto_answer", skip_serializing_if = "Vec::is_empty")]
    pub auto_answers: Vec<AutoAnswer>,
}

impl Default for RoundsConfig {
    fn default() -> Self {
        Self {
            blockers_only_from_round: default_blockers_only_from_round(),
            light_fix_checks: false,
            auto_answers: Vec::new(),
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
        }
        assert_eq!(repo("blockers_only_from_round = 3")?.rounds.blockers_only_from_round, 3);
        assert!(repo("light_fix_checks = true")?.rounds.light_fix_checks);
        Ok(())
    }
}
