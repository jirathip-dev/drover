use serde::{Deserialize, Serialize};

/// Bundling small related issues into one issue and one PR.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleConfig {
    /// Let the scheduled `triage` job bundle 2 to 5 queued issues of one area by itself (default: off).
    #[serde(default)]
    pub auto_bundle: bool,
    /// Most changed lines a bundle's PR may have before it goes back to a fix round (default: 800; `0` disables).
    #[serde(default = "default_bundle_max_lines")]
    pub bundle_max_lines: usize,
    /// Finished PRs waiting for a check or review at which no new bundle is filed (default: 3; `0` disables).
    #[serde(default = "default_bundle_max_waiting")]
    pub bundle_max_waiting: usize,
    /// Words that keep an issue out of every bundle when its title or a label has them, such as `security`.
    #[serde(default = "default_bundle_never")]
    pub bundle_never: Vec<String>,
}

impl Default for BundleConfig {
    fn default() -> Self {
        Self {
            auto_bundle: false,
            bundle_max_lines: default_bundle_max_lines(),
            bundle_max_waiting: default_bundle_max_waiting(),
            bundle_never: default_bundle_never(),
        }
    }
}

fn default_bundle_max_lines() -> usize {
    800
}

fn default_bundle_max_waiting() -> usize {
    3
}

fn default_bundle_never() -> Vec<String> {
    [
        "security",
        "vulnerability",
        "cve",
        "secret",
        "secrets",
        "production",
        "prod",
        "deploy",
        "rollout",
        "design first",
        "plan first",
    ]
    .map(String::from)
    .to_vec()
}
