use crate::config::RepoConfig;
use crate::git::git_until;
use crate::worktree::{dirty, origin_url, pending};
use anyhow::{anyhow, ensure, Context, Result};
use std::path::Path;
use std::time::Duration;

const LIMIT: Duration = Duration::from_mins(2);
const SETTINGS: [&str; 11] = [
    "core.hooksPath=/dev/null",
    "core.excludesFile=/dev/null",
    "core.fsmonitor=false",
    "status.showUntrackedFiles=all",
    "fetch.prune=false",
    "fetch.pruneTags=false",
    "push.followTags=false",
    "push.gpgSign=false",
    "push.pushOption=",
    "push.recurseSubmodules=no",
    "maintenance.auto=false",
];

/// Git for a cloud fix. The Git settings of this host change neither what a command does nor where it goes.
#[derive(Clone, Copy)]
pub struct FixGit<'a> {
    pub cfg: &'a RepoConfig,
    /// The clone that all checkouts of the repo share.
    pub clone: &'a Path,
}

impl FixGit<'_> {
    pub(super) fn address(&self) -> Result<String> {
        let to = origin_url(self.cfg)?;
        let rules = self.run(&["config", "--get-regexp", r"^url\..*\.(push)?insteadof$"])?;
        let own = |rule: &str| {
            rule.strip_prefix("url.")
                .is_some_and(|rule| rule.starts_with(&format!("{to}.")))
        };
        let is_moved = rules
            .lines()
            .any(|line| !own(line) && line.split_once(' ').is_some_and(|(_, from)| from == to));
        ensure!(
            !is_moved,
            "a `url.*.insteadOf` rule of this host replaces the address of the repo"
        );
        Ok(to)
    }

    pub(super) fn run(&self, args: &[&str]) -> Result<String> {
        self.run_in(self.clone, &[&["--git-dir=."], args].concat())
    }

    pub(super) fn run_in(&self, dir: &Path, args: &[&str]) -> Result<String> {
        self.run_within(LIMIT, dir, args)
    }

    pub(super) fn run_within(&self, limit: Duration, dir: &Path, args: &[&str]) -> Result<String> {
        let to = origin_url(self.cfg)?;
        let same = ["insteadOf", "pushInsteadOf"].map(|key| format!("url.{to}.{key}={to}"));
        let set = SETTINGS.into_iter().chain(same.iter().map(String::as_str));
        let set: Vec<&str> = set.flat_map(|one| ["-c", one]).collect();
        let out = git_until(self.cfg, &[&set, args].concat(), dir, limit, &|| false);
        let out = out.map_err(|err| anyhow!(format!("{err:#}").replacen(&format!("{} ", set.join(" ")), "", 1)))?;
        Ok(out.trim().to_string())
    }

    pub(super) fn at(&self, name: &str) -> Result<Option<String>> {
        let listed = self.run(&["for-each-ref", "--format=%(refname) %(objectname)", name])?;
        let mut refs = listed.lines().filter_map(|line| line.split_once(' '));
        Ok(refs.find(|(listed, _)| *listed == name).map(|(_, tip)| tip.to_string()))
    }

    pub(super) fn is_free(&self, name: &str) -> Result<bool> {
        Ok(self.run(&["for-each-ref", "--count=1", name])?.is_empty())
    }

    pub(super) fn has(&self, tip: &str, commit: &str) -> Result<bool> {
        let missing = self.run(&["rev-list", "--max-count=1", commit, "--not", tip])?;
        Ok(missing.is_empty())
    }

    pub(super) fn head(&self, at: &Path) -> Result<Option<String>> {
        if at.symlink_metadata().is_err() {
            return Ok(None);
        }
        let broken = || format!("the checkout at {} is broken", at.display());
        let asks = ["rev-parse", "--path-format=absolute", "--git-common-dir", "HEAD"];
        let said = self.run_in(at, &asks).with_context(broken)?;
        let (home, head) = said.split_once('\n').with_context(broken)?;
        ensure!(Path::new(home).canonicalize()? == self.clone.canonicalize()?, broken());
        Ok(Some(head.to_string()))
    }

    pub(super) fn ensure_clean(&self, at: &Path) -> Result<()> {
        let (git, place) = (|args: &[&str]| self.run_in(at, args), at.display());
        ensure!(!dirty(at, &git)?, "{place} has edits that are not committed");
        ensure!(
            pending(at, &git)?.is_none(),
            "a Git operation is not finished in {place}"
        );
        let listed = git(&["ls-files", "-v", "--", ":/"])?;
        let is_hidden = |line: &str| line.starts_with(|flag: char| flag == 'S' || flag.is_ascii_lowercase());
        ensure!(
            !listed.lines().any(is_hidden),
            "Git is told to overlook edits of some files in {place}"
        );
        Ok(())
    }
}
