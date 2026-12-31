use super::RepoConfig;
use crate::model::events::ESCALATE_ASK_KIND;
use crate::model::{MERGE_ASK_KIND, ONE_MORE_ROUND_OPTION, REBASE_ROUND_OPTION, RETRY_STUCK_MERGE_OPTION};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

const ROUTINE: [(&str, &str); 3] = [
    (MERGE_ASK_KIND, RETRY_STUCK_MERGE_OPTION),
    (ESCALATE_ASK_KIND, ONE_MORE_ROUND_OPTION),
    (ESCALATE_ASK_KIND, REBASE_ROUND_OPTION),
];

/// An answer Drover may give itself instead of opening an ask. Only the pairs in `ROUTINE` ever count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoAnswer {
    pub kind: String,
    pub answer: String,
    /// How often Drover gives this answer for one PR before the owner is asked (default: 1).
    #[serde(default = "once")]
    pub limit: u32,
}

fn once() -> u32 {
    1
}

impl AutoAnswer {
    fn is_routine(&self) -> bool {
        ROUTINE.contains(&(self.kind.as_str(), self.answer.as_str()))
    }
}

impl RepoConfig {
    /// The rule that answers an ask of `kind` with one of the `offered` options.
    pub fn auto_answer(&self, kind: &str, offered: &[String]) -> Option<&AutoAnswer> {
        let fits = |rule: &&AutoAnswer| rule.is_routine() && rule.kind == kind && offered.contains(&rule.answer);
        self.rounds.auto_answers.iter().find(fits)
    }
}

pub(super) fn validate(name: &str, repo: &RepoConfig) -> Result<()> {
    for (at, rule) in repo.rounds.auto_answers.iter().enumerate() {
        let known = ROUTINE
            .map(|(kind, answer)| format!("`{kind}` with `{answer}`"))
            .join(", ");
        ensure!(
            rule.is_routine(),
            "repo.{name}.auto_answer: only the owner may answer `{}` with `{}`; a rule can be {known}",
            rule.kind,
            rule.answer
        );
        ensure!(rule.limit > 0, "repo.{name}.auto_answer: limit must be at least 1");
        let twice = |r: &AutoAnswer| (&r.kind, &r.answer) == (&rule.kind, &rule.answer);
        ensure!(
            !repo.rounds.auto_answers.iter().take(at).any(twice),
            "repo.{name}.auto_answer: `{}` with `{}` is listed twice",
            rule.kind,
            rule.answer
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ROUTINE, *};
    use crate::config::{Config, RepoConfig};

    fn rules(rules: &[(&str, &str, u32)]) -> Result<RepoConfig> {
        let head = "[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n".to_string();
        let text = rules.iter().fold(head, |text, (kind, answer, limit)| {
            format!("{text}[[repo.demo.auto_answer]]\nkind = \"{kind}\"\nanswer = \"{answer}\"\nlimit = {limit}\n")
        });
        let cfg: Config = toml::from_str(&text)?;
        let cfg: Config = toml::from_str(&toml::to_string_pretty(&cfg)?)?;
        cfg.checked()?.repo("demo").cloned()
    }

    #[test]
    fn no_config_lets_an_owner_decision_answer_itself() {
        for kind in [
            "law",
            "ratchet-removal",
            "deploy",
            "promote",
            "spend",
            "deps",
            "delete",
            "design",
            "architect",
            "ci-edit",
            "owner",
            "mirror-intake",
            "pr-adopt",
            "Escalate",
            "*",
            "",
        ] {
            for (_, answer) in ROUTINE {
                let said = rules(&[(kind, answer, 9)]).err().map(|e| format!("{e:#}"));
                assert!(said.is_some_and(|e| e.contains("only the owner")), "{kind}");
                let rule = AutoAnswer {
                    kind: kind.into(),
                    answer: answer.into(),
                    limit: 9,
                };
                let mut unchecked = RepoConfig::default();
                unchecked.rounds.auto_answers.push(rule);
                assert_eq!(unchecked.auto_answer(kind, &[answer.into()]), None, "{kind}");
            }
        }
        for wrong in [
            ("escalate", "Approve and continue", 1),
            ("merge-stuck", ROUTINE[0].1, 0),
        ] {
            assert!(rules(&[wrong]).is_err(), "{wrong:?}");
        }
        assert!(rules(&[("merge-stuck", ROUTINE[0].1, 1); 2]).is_err());
    }

    #[test]
    fn a_rule_counts_only_for_its_kind_and_an_offered_answer() -> Result<()> {
        let offered = [ONE_MORE_ROUND_OPTION.to_string(), "Park issue".into()];
        assert_eq!(rules(&[])?.auto_answer("escalate", &offered), None, "off by default");
        let repo = rules(&[("merge-stuck", ROUTINE[0].1, 1), ("escalate", ONE_MORE_ROUND_OPTION, 2)])?;
        assert_eq!(repo.auto_answer("escalate", &offered).map(|r| r.limit), Some(2));
        assert_eq!(repo.auto_answer("merge-stuck", &offered), None);
        assert_eq!(repo.auto_answer("escalate", &[REBASE_ROUND_OPTION.into()]), None);
        Ok(())
    }
}
