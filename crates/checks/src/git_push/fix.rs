use super::fix_git::FixGit;
use super::scan_pr_text;
use anyhow::Result;
use drover_leakscan::scan_bare_commits;

/// The host's branch, seen from a cloud fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    pub at: String,
    /// It contains the new commits.
    pub has_result: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leak {
    pub found: String,
    /// It is in commits that the PR had before this fix.
    pub published: bool,
}

/// The commit `tip` that a cloud fix made on top of `from`, the head of `branch` at its start.
pub struct FixCommit<'a> {
    pub git: FixGit<'a>,
    pub branch: &'a str,
    pub from: &'a str,
    pub tip: &'a str,
    /// The integration branch as it was at the start.
    pub upstream: &'a str,
}

impl FixCommit<'_> {
    fn name(&self) -> String {
        format!("refs/heads/{}", self.branch)
    }

    /// The fix only added commits.
    pub fn only_adds(&self) -> Result<bool> {
        self.git.has(self.tip, self.from)
    }

    /// Scan every commit that the fix added, also merged ones, and its text. An error is not a clean scan.
    pub fn leak(&self, text: Option<&str>) -> Result<Option<Leak>> {
        let FixGit { cfg, clone } = self.git;
        let names = cfg.all_private_names()?;
        let scan = |tip: &str, not: &str| scan_bare_commits(clone, &[tip, "--not", not], &names);
        let mut found = scan(self.tip, self.from)?;
        found.extend(scan_pr_text(cfg, None, text)?);
        let before = scan(self.from, self.upstream)?;
        let published = !before.is_clean();
        found.extend(before);
        Ok((!found.is_clean()).then(|| Leak {
            found: found.summary(),
            published,
        }))
    }

    /// Ask the host for the branch. `None` if it has none, and an error if there is no clear answer.
    pub fn on_host(&self) -> Result<Option<Branch>> {
        let (host, name) = (self.git.address()?, self.name());
        let listed = self.git.run(&["ls-remote", &host, &name])?;
        let mut refs = listed.lines().filter_map(|line| line.split_once('\t'));
        let Some((at, _)) = refs.find(|(_, listed)| *listed == name) else {
            return Ok(None);
        };
        let is_same = |commit: &str| at.eq_ignore_ascii_case(commit);
        let mut has_result = false;
        if !is_same(self.from) {
            let spec = format!("+{name}:refs/remotes/origin/{}", self.branch);
            self.git.run(&["fetch", "--no-tags", &host, &spec])?;
            has_result = !self.tip.eq_ignore_ascii_case(self.from) && self.git.has(at, self.tip)?;
        }
        let at = at.to_string();
        Ok(Some(Branch { at, has_result }))
    }

    /// Send exactly `tip`, if the branch is still at `from`. Only the branch itself tells whether it arrived.
    pub fn push(&self) -> Result<()> {
        let lease = format!("--force-with-lease={}:{}", self.name(), self.from);
        let spec = format!("{}:{}", self.tip, self.name());
        self.git.run(&["push", &lease, &self.git.address()?, &spec]).map(drop)
    }
}

#[cfg(test)]
mod tests;
