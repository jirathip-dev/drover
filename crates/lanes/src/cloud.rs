use crate::config::cloud::MASK;
use crate::config::RepoConfig;
use crate::db::StoreAccess;
use crate::model::{LaneInfo, QueueEntry};
use crate::shed::cloud_runs::is_vm_limit;
use crate::shed::{spawn_recorded, LaneRunner, SpawnSpec};
use anyhow::{anyhow, ensure, Context, Error, Result};
use drover_leakscan::{scan_commits, scan_labeled_texts};
use std::collections::BTreeMap;
use std::ops::Deref;
use std::path::Path;

pub mod close;
pub mod loan;
pub mod runs;

const ROLES: [&str; 1] = ["impl"];
const BODY_START: &str = "DROVER PR BODY START";
const BODY_END: &str = "DROVER PR BODY END";
const BODY_FILE: &str = "/tmp/drover-pr-body.md";
const TEMPLATE_MARK: &str = "[REPLACE:";
pub const FULL_WAIT: &str = "cloud VMs and heavy build slots busy";

pub fn fits(role: &str, cfg: &RepoConfig, entry: &QueueEntry) -> bool {
    let past = &entry.workflow;
    let first_try = !past.cloud_tried && past.impl_attempts == 0 && past.stall_retry.is_none();
    ROLES.contains(&role) && cfg.mcp.is_empty() && first_try
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Miss {
    MayNotLeave,
    NoFreeVm,
    NotStarted,
}

impl Miss {
    pub fn ends_tries(self) -> bool {
        self != Self::MayNotLeave
    }
}

pub struct CloudPrompt<'a> {
    pub text: String,
    pub may_fall_back: bool,
    pub miss: &'a mut Option<Miss>,
}

impl CloudPrompt<'_> {
    pub fn start(
        self,
        lanes: &dyn LaneRunner,
        (store, actor): (StoreAccess<'_>, &str),
        cfg: &RepoConfig,
        spec: &SpawnSpec,
    ) -> Option<(Miss, String)> {
        let (miss, why) = start(lanes, (store, actor), cfg, spec, self.text).err()?;
        *self.miss = Some(miss);
        Some((miss, cfg.scrub(&format!("{why:#}"))))
    }
}

fn start(
    lanes: &dyn LaneRunner,
    (store, actor): (StoreAccess<'_>, &str),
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
    let (of, issue) = ((spec.repo.as_str(), Some(cfg)), Some(spec.issue));
    match spawn_recorded(lanes, store, of, issue, (&there, Some(&upstream(cfg))), actor) {
        Ok(_) => Ok(()),
        Err(why) if is_vm_limit(&why) => Err((Miss::NoFreeVm, why)),
        Err(why) => Err((Miss::NotStarted, why)),
    }
}

pub(crate) fn upstream(cfg: &RepoConfig) -> String {
    format!("refs/remotes/origin/{}", cfg.integration)
}

/// Fails if the prompt of a cloud fix, a commit of `from` that `upstream` lacks or the author that Shed takes from the folder may not leave this host.
pub fn fix_may_leave(cfg: &RepoConfig, folder: &Path, prompt: &str, (from, upstream): (&str, &str)) -> Result<()> {
    for key in ["user.name", "user.email"] {
        let set = crate::git::out(folder, &["config", "--default", "", "--get", key])?;
        may_say(cfg, "configured Git name or email", &set)?;
    }
    ensure!(
        !prompt.contains(MASK),
        "Drover replaced a private name in the prompt with `{MASK}`"
    );
    revs_may_leave(cfg, folder, prompt, [from, "--not", upstream])
}

pub(crate) fn may_leave(cfg: &RepoConfig, cwd: &Path, prompt: &str) -> Result<()> {
    revs_may_leave(cfg, cwd, prompt, ["HEAD", "--not", &upstream(cfg)])
}

fn revs_may_leave(cfg: &RepoConfig, cwd: &Path, prompt: &str, revs: [&str; 3]) -> Result<()> {
    let names = cfg.all_private_names()?;
    may_say(cfg, "prompt", prompt)?;
    let sent = scan_commits(cwd, &revs, &names).context("scanning the unmerged commits")?;
    ensure!(sent.is_clean(), "the leak scan found {}", sent.summary());
    let show = ["log", "-c", "-p", "--text", "--no-ext-diff", "--no-textconv"];
    let args = [&show[..], &["--format=%an%n%ae%n%cn%n%ce%n%B"], &revs[..], &["--"]].concat();
    let sent = crate::git::raw(cwd, &args).context("reading the unmerged commits")?;
    ensure!(
        !cfg.holds_private_name(&sent)?,
        "an unmerged commit on this branch holds a private name"
    );
    Ok(())
}

fn may_say(cfg: &RepoConfig, what: &str, text: &str) -> Result<()> {
    let said = scan_labeled_texts([(what, text)], &cfg.all_private_names()?);
    ensure!(said.is_clean(), "the leak scan found {}", said.summary());
    ensure!(!cfg.holds_private_name(text)?, "the {what} holds a private name");
    Ok(())
}

/// A text that may reach a running lane. Only `tell` makes one, so no text gets to a lane unchecked.
pub struct Cleared<'a>(&'a str);

impl Deref for Cleared<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        self.0
    }
}

/// Sends `text` to a running lane of `entry`. In a repo that `may_use_cloud`, every text is scanned first, as a cloud prompt is. Elsewhere only if Shed does not list the lane as one of this issue on this host.
pub fn tell(
    lanes: &dyn LaneRunner,
    (cfg, may_use_cloud): (&RepoConfig, bool),
    entry: &QueueEntry,
    lane: &str,
    text: &str,
) -> Result<()> {
    let own = |l: &LaneInfo| l.repo.as_ref() == Some(&entry.repo) && l.issue == Some(entry.issue);
    let here = |all: Vec<LaneInfo>| all.iter().any(|l| l.name == lane && !l.cloud && own(l));
    if may_use_cloud || !lanes.list_lanes(None).is_ok_and(here) {
        may_be_told(cfg, text).context("not sent, because a lane of this issue may run on a cloud machine")?;
    }
    lanes
        .send_lane(lane, &Cleared(text))
        .map_err(|why| without_names(cfg, &why))
}

/// Sends `text` to the lane of `entry`, if it has a live one. Gives the lane's name and whether the text was sent.
pub fn tell_live(
    lanes: &dyn LaneRunner,
    (cfg, may_use_cloud): (&RepoConfig, bool),
    entry: &QueueEntry,
    text: &str,
) -> Option<(String, Result<()>)> {
    let lane = entry.lane.clone()?;
    let live = |all: Vec<LaneInfo>| all.iter().any(|l| l.name == lane && l.is_live());
    let sent = match lanes.list_lanes(Some(&entry.repo)).map(live) {
        Ok(false) => return None,
        Ok(true) => tell(lanes, (cfg, may_use_cloud), entry, &lane, text),
        Err(why) => Err(without_names(cfg, &why).context("not sent, because Shed did not list its lanes")),
    };
    Some((lane, sent))
}

/// `text` as an event or an answer may show it: with `***` for a private name, and only `***` if it holds a secret.
#[must_use]
pub fn shown(cfg: &RepoConfig, text: &str) -> String {
    let masked = cfg.scrub(text);
    let secret = !scan_labeled_texts([("text", text)], &[]).is_clean();
    if secret || may_say(cfg, "text", &masked).is_err() {
        return MASK.into();
    }
    masked
}

fn without_names(cfg: &RepoConfig, why: &Error) -> Error {
    anyhow!(shown(cfg, &format!("{why:#}")))
}

fn may_be_told(cfg: &RepoConfig, text: &str) -> Result<()> {
    ensure!(!text.contains(MASK), "the message holds masked text (`{MASK}`)");
    may_say(cfg, "message", text)
}

pub fn howto(body_rules: Option<&str>, branch: &str, integration: &str, issue: u64) -> String {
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

/// What the prompt of a cloud fix says about its PR and its machine.
pub struct FixHowto<'a> {
    pub body_rules: Option<&'a str>,
    pub pr: u64,
    /// The PR's text on the host.
    pub body: &'a str,
    /// What to run before the end.
    pub checks: &'a str,
    /// The PR's branch, and the branch that is checked out on the machine.
    pub branches: (&'a str, &'a str),
    /// The integration branch and its commit that is sent along.
    pub integration: (&'a str, &'a str),
}

impl FixHowto<'_> {
    /// The first lines of the prompt.
    pub fn first(&self) -> String {
        let (name, commit) = self.integration;
        format!(
            "Run this first. It makes `origin/{name}` the integration branch as it was when you started, and it cannot be \
             fetched again:\n`git update-ref refs/remotes/origin/{name} {commit}`\n\n"
        )
    }

    pub fn machine(&self) -> String {
        let (pr, body) = (self.pr, self.body);
        let (branch, local) = self.branches;
        let there = |text: &str| text.replace(crate::needs::path(crate::needs::Need::PrBody), BODY_FILE);
        let text = self.body_rules.map_or_else(
            || format!("PR #{pr} keeps its text. Give a new one only if your change makes it wrong."),
            |rules| {
                format!(
                    "The text of PR #{pr} must fit the new commits, so write a new one.\n{}",
                    there(rules)
                )
            },
        );
        format!(
            "You are on a throwaway cloud machine that is deleted after your turn:\n\
             - PR #{pr} exists already. Its branch is `{branch}`. On this machine its head is checked out on the branch \
             `{local}`, which is only for you. Do not switch to another branch and do not open another PR.\n\
             - Commit all finished work on top of that head. Only commits leave this machine. Never amend, rebase, squash \
             or reset commits that are there already: Drover only adds commits to a PR, so it would push nothing.\n\
             - There is no Git remote and no login for the repo's host. Do NOT run `git push`: when your turn ends, Drover \
             leak-scans your commits and pushes them to the PR.\n\
             - Files, logs and local addresses that the findings or notes above name are on another machine. What Drover \
             knows of them is in this prompt.\n\
             - Tools of the owner's machines, such as macOS builds, are not here. Say in your final message what you could \
             not run.\n\
             {}\n{text}\n\
             To replace the PR's text, end your final message with the whole new text, not only the change, between a line \
             that is only `{BODY_START}` and a line that is only `{BODY_END}`. Keep the issue link and the human summary. \
             `{BODY_FILE}` itself does not leave this machine.\n\n\
             ## The PR's text now\n{body}\n",
            there(self.checks)
        )
    }
}

pub fn read_pr_body(lanes: &dyn LaneRunner, lane: &str, cfg: &RepoConfig, text: Option<&str>) -> Option<String> {
    let messages = lanes.lane_messages(lane).unwrap_or_default();
    let said = messages.iter().rev().find_map(|m| pr_body(&cfg.scrub(m)));
    said.or_else(|| pr_body(&cfg.scrub(text?)))
}

/// The new PR text in a lane's message, exactly as the lane wrote it.
pub fn pr_body(out: &str) -> Option<String> {
    let lines: Vec<&str> = out.lines().collect();
    let start = lines.iter().rposition(|l| l.trim_end().ends_with(BODY_START))?;
    let after = lines.get(start.checked_add(1)?..)?;
    let end = after.iter().position(|l| l.trim_start().starts_with(BODY_END))?;
    let body = after.get(..end)?.join("\n").trim().to_string();
    (!body.is_empty() && !body.contains(TEMPLATE_MARK)).then_some(body)
}

#[cfg(test)]
pub(crate) mod tests;
