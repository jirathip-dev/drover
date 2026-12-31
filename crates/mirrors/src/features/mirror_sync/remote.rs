use crate::config::RepoConfig;
use crate::git::commit;
use crate::host::anvil_branch_sha;
use crate::process::run_group;
use crate::records::mirror::MirrorPush;
use anyhow::{ensure, Context, Result};
use std::process::Command;
use std::time::Duration;

const PUSH_LIMIT: Duration = Duration::from_mins(2);
const LOOK_LIMIT: Duration = Duration::from_secs(20);
const PROTOCOLS: &str = "https:http:ssh:file";

pub(super) trait Remote {
    fn head(&self, cfg: &RepoConfig, branch: &str) -> Result<Option<String>> {
        anvil_branch_sha(cfg, branch)
    }
    fn push(&self, cfg: &RepoConfig, push: &MirrorPush<'_>) -> Result<String>;
    fn tip(&self, cfg: &RepoConfig, remote: &str, branch: &str) -> Result<Option<String>>;
}

pub(super) struct Anvil;

impl Remote for Anvil {
    fn push(&self, cfg: &RepoConfig, push: &MirrorPush<'_>) -> Result<String> {
        crate::host::anvil_host(cfg)?
            .patient(PUSH_LIMIT)
            .trigger_mirror(push.remote, push.branch, push.leak_check)
    }

    fn tip(&self, cfg: &RepoConfig, remote: &str, branch: &str) -> Result<Option<String>> {
        remote_tip(&cfg.resolved_clone_url(), remote, branch, LOOK_LIMIT)
    }
}

pub(super) fn remote_tip(bare: &str, remote: &str, branch: &str, limit: Duration) -> Result<Option<String>> {
    let name = format!("refs/heads/{branch}");
    let mut git = Command::new("git");
    git.args(["--git-dir", bare, "ls-remote", "--", remote, &name])
        .env("GIT_ALLOW_PROTOCOL", PROTOCOLS)
        .env("GIT_TERMINAL_PROMPT", "0");
    let out = run_group(&mut git, limit).context("reading the mirror")?;
    ensure!(out.status.success(), "the mirror could not be read");
    let refs = String::from_utf8(out.stdout)?;
    let found = refs.lines().filter_map(|line| line.split_once('\t'));
    Ok(found
        .filter(|(sha, at)| *at == name && commit(sha))
        .map(|(sha, _)| sha.to_string())
        .next())
}

pub(super) fn is_bare_repo(cfg: &RepoConfig) -> bool {
    Command::new("git")
        .args([
            "--git-dir",
            &cfg.resolved_clone_url(),
            "rev-parse",
            "--is-bare-repository",
        ])
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"true")
}
