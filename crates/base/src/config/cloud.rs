use super::Config;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// What Drover writes in place of a private name.
pub const MASK: &str = "***";

/// `[cloud]`: which repos' lanes may run on a throwaway cloud VM that Shed makes, syncs and deletes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CloudConfig {
    /// Default off.
    pub enabled: bool,
    /// Repos whose code the owner lets a cloud VM see. Every other repo's lanes stay on this host.
    pub repos: Vec<String>,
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

    pub fn allows(&self, repo: &str) -> bool {
        self.enabled && self.repos.iter().any(|r| r == repo)
    }
}

pub fn validate(cfg: &Config) -> Result<()> {
    if let Some(name) = cfg.cloud.repos.iter().find(|r| !cfg.repo.contains_key(*r)) {
        anyhow::bail!("cloud.repos names `{name}`, which is not an attached repo");
    }
    super::runners::valid_label("cloud", &cfg.cloud.label)
}
