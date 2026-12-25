use crate::config::{Config, RepoConfig};
use crate::model::QueueEntry;
use crate::shed::{is_vm_limit, LaneRunner, SpawnSpec};
use anyhow::{ensure, Context, Error, Result};
use drover_leakscan::{scan_commits, scan_labeled_texts};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

pub(crate) mod close;

const ROLES: [&str; 1] = ["impl"];
const BODY_START: &str = "DROVER PR BODY START";
const BODY_END: &str = "DROVER PR BODY END";
const BODY_FILE: &str = "/tmp/drover-pr-body.md";
const TEMPLATE_MARK: &str = "[REPLACE:";
pub(crate) const FULL_WAIT: &str = "cloud VMs and heavy build slots busy";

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
}

impl Default for CloudConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            repos: Vec::new(),
            vm_ttl_mins: 120,
        }
    }
}

impl CloudConfig {
    pub(crate) fn is_unset(&self) -> bool {
        *self == Self::default()
    }

    pub(crate) fn vm_ttl(&self) -> Duration {
        Duration::from_secs(self.vm_ttl_mins.saturating_mul(60))
    }

    pub(crate) fn allows(&self, repo: &str) -> bool {
        self.enabled && self.repos.iter().any(|r| r == repo)
    }
}

pub(crate) fn validate(cfg: &Config) -> Result<()> {
    if let Some(name) = cfg.cloud.repos.iter().find(|r| !cfg.repo.contains_key(*r)) {
        anyhow::bail!("cloud.repos names `{name}`, which is not an attached repo");
    }
    Ok(())
}

pub(crate) fn fits(role: &str, cfg: &RepoConfig, entry: &QueueEntry) -> bool {
    let past = &entry.workflow;
    let first_try = !past.cloud_tried && past.impl_attempts == 0 && past.stall_retry.is_none();
    ROLES.contains(&role) && cfg.mcp.is_empty() && first_try
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Miss {
    MayNotLeave,
    NoFreeVm,
    NotStarted,
}

impl Miss {
    pub(crate) fn ends_tries(self) -> bool {
        self != Self::MayNotLeave
    }
}

pub(crate) struct CloudPrompt<'a> {
    pub(crate) text: String,
    pub(crate) may_fall_back: bool,
    pub(crate) miss: &'a mut Option<Miss>,
}

impl CloudPrompt<'_> {
    pub(crate) fn start(self, lanes: &dyn LaneRunner, cfg: &RepoConfig, spec: &SpawnSpec) -> Option<(Miss, String)> {
        let (miss, why) = start(lanes, cfg, spec, self.text).err()?;
        *self.miss = Some(miss);
        Some((miss, cfg.scrub(&format!("{why:#}"))))
    }
}

fn start(
    lanes: &dyn LaneRunner,
    cfg: &RepoConfig,
    spec: &SpawnSpec,
    prompt: String,
) -> std::result::Result<(), (Miss, Error)> {
    may_leave(cfg, &spec.cwd, &prompt).map_err(|why| (Miss::MayNotLeave, why))?;
    let there = SpawnSpec {
        prompt,
        account: cfg.account.as_ref().and(spec.account.clone()),
        env: BTreeMap::new(),
        ..spec.clone()
    };
    match lanes.spawn_cloud_lane(&there, &upstream(cfg)) {
        Ok(_) => Ok(()),
        Err(why) if is_vm_limit(&why) => Err((Miss::NoFreeVm, why)),
        Err(why) => Err((Miss::NotStarted, why)),
    }
}

pub(crate) fn upstream(cfg: &RepoConfig) -> String {
    format!("refs/remotes/origin/{}", cfg.integration)
}

pub(crate) fn may_leave(cfg: &RepoConfig, cwd: &Path, prompt: &str) -> Result<()> {
    let said = scan_labeled_texts([("prompt", prompt)], &cfg.private_names);
    ensure!(said.is_clean(), "the leak scan found {}", said.summary());
    ensure!(!cfg.holds_private_name(prompt), "the prompt holds a private name");

    let base = upstream(cfg);
    let revs = ["HEAD", "--not", base.as_str()];
    let sent = scan_commits(cwd, &revs, &cfg.private_names).context("scanning the unmerged commits")?;
    ensure!(sent.is_clean(), "the leak scan found {}", sent.summary());
    let show = ["log", "-c", "-p", "--text", "--no-ext-diff", "--no-textconv"];
    let args = [&show[..], &["--format=%an%n%ae%n%cn%n%ce%n%B"], &revs[..], &["--"]].concat();
    let sent = crate::git::raw(cwd, &args).context("reading the unmerged commits")?;
    ensure!(
        !cfg.holds_private_name(&sent),
        "an unmerged commit on this branch holds a private name"
    );
    Ok(())
}

pub(crate) fn howto(body_rules: Option<&str>, branch: &str, integration: &str, issue: u64) -> String {
    let rules = body_rules.map_or_default(|r| {
        let outside = r.replace(crate::needs::path(crate::needs::Need::PrBody), BODY_FILE);
        format!("{outside}\nThat file does not leave this machine either.\n")
    });
    format!(
        "You are on a throwaway cloud machine that is deleted after your turn:\n\
         - Commit all finished work on `{branch}`. Only commits leave this machine.\n\
         - There is no Git remote and no login for the repo's host. Do NOT run `git push` or open a PR: when your turn \
         ends, Drover leak-scans your commits, pushes `{branch}` and opens the PR targeting `{integration}`.\n\
         - `origin/{integration}` is here to compare with, as it was when you started. It cannot be fetched again.\n\
         - Tools of the owner's machines, such as macOS builds, are not here. Say in the PR body what you could not run.\n\
         When finished, run tests and commit.\n{rules}\
         End your final message with the whole PR body, including `Fixes #{issue}`, between a line that is only \
         `{BODY_START}` and a line that is only `{BODY_END}`. Drover uses it as the PR's body."
    )
}

pub(crate) fn read_pr_body(lanes: &dyn LaneRunner, lane: &str, cfg: &RepoConfig, text: Option<&str>) -> Option<String> {
    let messages = lanes.lane_messages(lane).unwrap_or_default();
    let said = messages.iter().rev().find_map(|m| pr_body(&cfg.scrub(m)));
    said.or_else(|| text.and_then(pr_body))
}

fn pr_body(out: &str) -> Option<String> {
    let lines: Vec<&str> = out.lines().collect();
    let start = lines.iter().rposition(|l| l.trim_end().ends_with(BODY_START))?;
    let after = lines.get(start.checked_add(1)?..)?;
    let end = after.iter().position(|l| l.trim_start().starts_with(BODY_END))?;
    let body = after.get(..end)?.join("\n").trim().to_string();
    (!body.is_empty() && !body.contains(TEMPLATE_MARK)).then_some(body)
}

#[cfg(test)]
mod tests;
