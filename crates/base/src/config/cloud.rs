use super::Config;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// What Drover writes in place of a private name. A fix whose prompt has it stays on this host.
pub const MASK: &str = "***";

/// `[cloud]`: which repos' lanes may run on a throwaway cloud VM that Shed makes, syncs and deletes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CloudConfig {
    /// Default off.
    pub enabled: bool,
    /// Repos whose code the owner lets a cloud VM see. Every other repo's lanes stay on this host.
    pub repos: Vec<String>,
    /// Repos whose fix lanes may run on a cloud VM too. A repo in `repos` alone keeps its fixes on this host.
    pub fix_repos: Vec<String>,
    /// Shed's own `[cloud] ttl_mins`. Drover stops waiting for a VM's commits once it must be gone.
    pub vm_ttl_mins: u64,
    /// The name of a lane's cloud VM in apps and status.
    pub label: String,
}

impl Default for CloudConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            repos: Vec::new(),
            fix_repos: Vec::new(),
            vm_ttl_mins: 120,
            label: "Cloud".into(),
        }
    }
}

impl CloudConfig {
    pub(crate) fn is_unset(&self) -> bool {
        *self == Self::default()
    }

    pub fn vm_ttl(&self) -> Duration {
        Duration::from_secs(self.vm_ttl_mins.saturating_mul(60))
    }

    pub fn allows(&self, repo: &str) -> MayUse {
        let lists = |repos: &[String]| self.enabled && repos.iter().any(|r| r == repo);
        MayUse {
            impls: lists(&self.repos),
            fixes: lists(&self.fix_repos),
            ttl_mins: self.vm_ttl_mins,
        }
    }
}

/// Which lanes of one repo may run on a cloud VM.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MayUse {
    pub impls: bool,
    pub fixes: bool,
    /// How long a VM stays up at most, by `vm_ttl_mins`.
    pub ttl_mins: u64,
}

impl MayUse {
    pub fn any(self) -> bool {
        self.impls || self.fixes
    }
}

pub fn validate(cfg: &Config) -> Result<()> {
    for (list, repos) in [("repos", &cfg.cloud.repos), ("fix_repos", &cfg.cloud.fix_repos)] {
        if let Some(name) = repos.iter().find(|r| !cfg.repo.contains_key(*r)) {
            anyhow::bail!("cloud.{list} names `{name}`, which is not an attached repo");
        }
    }
    super::runners::valid_label("cloud", &cfg.cloud.label)
}
