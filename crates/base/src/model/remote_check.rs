use serde::{Deserialize, Serialize};

/// Why a check runner is left out for one PR head, and until when (unix seconds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerSkip {
    pub runner: crate::config::runners::RunnerName,
    pub head: String,
    pub until: i64,
    pub why: String,
    /// The runner's adapter keeps the check on this host. The runner did not fail.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub here: bool,
    /// Not yet on the queue entry in the database.
    #[serde(skip)]
    pub unsaved: bool,
}

impl RunnerSkip {
    pub fn new(runner: crate::config::runners::RunnerName, head: &str, until: i64, why: String) -> Self {
        Self {
            runner,
            head: head.into(),
            until,
            why,
            here: false,
            unsaved: true,
        }
    }

    #[must_use]
    pub fn kept_here(self) -> Self {
        Self { here: true, ..self }
    }

    /// Leaves the runner out for `head`, in place of what was known about it, and forgets what no longer counts.
    pub fn note(self, skips: &mut Vec<Self>, now: i64) {
        skips.retain(|s| s.head == self.head && s.until > now && s.runner != self.runner);
        skips.push(self);
    }

    pub fn holds(&self, runner: crate::config::runners::RunnerName, head: &str, now: i64) -> bool {
        self.runner == runner && self.counts(head, now)
    }

    pub fn counts(&self, head: &str, now: i64) -> bool {
        self.head == head && self.until > now
    }
}

impl super::WorkflowState {
    pub fn forget_runners(&mut self) {
        self.runner_skips.clear();
        self.remote_pass = None;
    }
}

/// The gates a remote runner passed at one PR head, body and base, and those it could not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePass {
    pub runner: crate::config::runners::RunnerName,
    pub machine: String,
    pub head: String,
    pub base: String,
    pub body_digest: String,
    pub passed: Vec<String>,
    /// Gates that already passed on this host.
    pub here: Vec<String>,
    /// Gates still to run on this host.
    pub left: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::RunnerSkip;
    use crate::config::runners::RunnerName;
    use crate::model::WorkflowState;
    use anyhow::{Error, Result};
    use serde_json::json;

    #[test]
    fn an_older_drover_never_meets_a_runner_name_it_does_not_know() -> Result<()> {
        let own = RunnerName::try_from("nimbus".to_string()).map_err(Error::msg)?;
        let pass = json!({"runner": own, "machine": "m", "head": "h", "base": "staging", "body_digest": "d",
            "passed": [], "here": [], "left": []});
        let mut state = WorkflowState {
            remote_pass: Some(serde_json::from_value(pass)?),
            ..WorkflowState::default()
        };
        RunnerSkip::new(own, "h", 9, "no machine".into()).note(&mut state.runner_skips, 1);
        let saved = serde_json::to_value(&state)?;
        assert!(saved.get("runner_skips").is_none() && saved.get("remote_pass").is_none());
        let read: WorkflowState = serde_json::from_value(saved)?;
        assert_eq!(read.remote_pass, state.remote_pass);
        assert!(read.runner_skips.iter().any(|s| s.holds(own, "h", 5)));
        let old = json!({"runner_skips": [{"runner": "runners", "head": "h", "until": 9, "why": "w"}]});
        let read: WorkflowState = serde_json::from_value(old)?;
        assert!(read.runner_skips.iter().any(|s| s.holds(RunnerName::Runners, "h", 5)));
        Ok(())
    }
}
