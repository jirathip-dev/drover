use crate::config::{ProviderKind, RepoConfig};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

mod provider;
mod same_tree;
mod snapshot;
#[cfg(test)]
mod tests;
mod worker;

pub(crate) use same_tree::SameTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Github,
    Azure,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    #[serde(default)]
    pub enabled: bool,
    pub provider: Provider,
    pub project: String,
    #[serde(default)]
    pub publish_checks: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux: Option<Linux>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Linux {
    pub workflow: String,
    pub daily_limit: u8,
}

fn component(s: &str) -> bool {
    !s.is_empty()
        && !s.contains("..")
        && !s.ends_with('.')
        && !s.starts_with(['.', '-'])
        && s.len() <= 128
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn commit(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) && s.bytes().any(|b| b != b'0')
}

pub(crate) fn confirm_tip(expected: &str, actual: &str) -> Result<()> {
    ensure!(
        commit(expected) && expected == actual,
        "mirror moved during push, retry the current tip"
    );
    Ok(())
}

impl Route {
    fn matches(&self, url: &str) -> bool {
        let url = url.strip_suffix(".git").unwrap_or(url);
        self.provider.adapter().matches(&self.project, url)
    }

    fn remote<'a>(&self, cfg: &'a RepoConfig) -> Result<&'a str> {
        let mut mirrors = cfg
            .mirror
            .iter()
            .filter(|m| self.matches(&m.remote_url) && (m.branch == "*" || m.branch == cfg.integration));
        let mirror = mirrors
            .next()
            .context("outbound CI needs an existing integration mirror")?;
        ensure!(
            mirrors.next().is_none() && mirror.leak_check,
            "outbound CI needs exactly one leak-checked mirror"
        );
        Ok(&mirror.remote_url)
    }

    pub(crate) fn validate(&self, cfg: &RepoConfig) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        ensure!(
            cfg.provider == ProviderKind::Anvil && cfg.batch_mirrors,
            "outbound CI requires batched Anvil mirrors"
        );
        ensure!(
            self.publish_checks || self.linux.is_some(),
            "outbound CI needs an explicit operation"
        );
        ensure!(
            self.project.split('/').all(component) && self.provider.adapter().valid_project(&self.project),
            "invalid outbound project"
        );
        ensure!(
            component(&cfg.integration) && component(&cfg.slug),
            "invalid source or branch for outbound CI"
        );
        self.remote(cfg)?;
        if let Some(linux) = &self.linux {
            ensure!(
                cfg.integration != "main" && cfg.integration != "master",
                "Linux pilot only supports a separate integration branch"
            );
            ensure!(
                (1..=24).contains(&linux.daily_limit),
                "choose a Linux budget of 1 to 24 runs per day"
            );
            ensure!(
                component(&linux.workflow) && self.provider.adapter().workflow(&linux.workflow),
                "invalid Linux workflow or pipeline"
            );
        }
        Ok(())
    }
}
