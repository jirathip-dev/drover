use serde::{Deserialize, Serialize};

/// A ratchet job issue's playbook. `perf`: its PR's baseline is the `ratchet` check part's row (`NO_BASELINE` without one). `refactor`: behaviour kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Playbook {
    Perf,
    Refactor,
}

impl Playbook {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Perf => "perf",
            Self::Refactor => "refactor",
        }
    }
}
