use super::bare::fresh_bare;
use crate::config::RepoConfig;
use crate::git::git_with_auth;
use anyhow::{bail, ensure, Result};
use std::path::Path;
use std::process::{Command, Stdio};

/// The commit of the integration branch that brought a PR's work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landing {
    pub sha: String,
    pub title: String,
    /// False when a part of that work is missing on the integration branch now, for example after a revert.
    pub whole: bool,
}

/// Merging the PR would change nothing. `landing` is `None` when no single commit explains it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NothingLeft {
    /// The tip of the integration branch it was compared with.
    pub base: String,
    pub landing: Option<Landing>,
}

pub(super) fn merge_tree(dir: &Path, sides: &[&str]) -> Option<(i32, String)> {
    let git_dir = if dir.join(".git").exists() { ".git" } else { "." };
    let ours = sides.iter().find(|side| !side.starts_with('-'))?;
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_DIR", git_dir)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_ATTR_SOURCE", ours)
        .args(["merge-tree", "--write-tree"])
        .args(sides)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some((out.status.code()?, String::from_utf8_lossy(&out.stdout).into_owned()))
}

#[derive(PartialEq, Eq)]
enum Merge {
    Nothing,
    Changes,
    Conflicts,
}

struct Compared<'a> {
    cfg: &'a RepoConfig,
    bare: &'a Path,
}

impl Compared<'_> {
    fn git(&self, args: &[&str]) -> Result<String> {
        Ok(git_with_auth(self.cfg, args, Some(self.bare))?
            .trim_end_matches('\n')
            .to_string())
    }

    fn merged(&self, sides: &[&str]) -> Result<(bool, String)> {
        match merge_tree(self.bare, sides) {
            Some((code @ (0 | 1), out)) if !out.is_empty() => {
                Ok((code == 0, out.lines().next().unwrap_or_default().to_string()))
            }
            _ => bail!("git merge-tree could not compare {}", sides.join(" with ")),
        }
    }

    fn merge(&self, base: &str, head: &str) -> Result<Merge> {
        let (clean, merged) = self.merged(&[base, head])?;
        let tree = self.git(&["rev-parse", "--verify", &format!("{base}^{{tree}}")])?;
        Ok(match clean {
            true if merged == tree => Merge::Nothing,
            true => Merge::Changes,
            false => Merge::Conflicts,
        })
    }

    fn holds(&self, base: &str, head: &str) -> Result<bool> {
        Ok(self.merge(base, head)? == Merge::Nothing)
    }

    fn landing(&self, tip: &str, head: &str) -> Result<Option<Landing>> {
        let not_on_tip = format!("{tip}..{head}");
        let work = self.git(&["rev-list", "--topo-order", "--no-merges", "--max-count=1", &not_on_tip])?;
        if work.is_empty() {
            return Ok(None);
        }
        let own = format!("{tip}...{work}");
        let files = self.git(&["diff", "--name-only", "--no-renames", "-z", &own])?;
        let files: Vec<&str> = files.split_terminator('\0').collect();
        if files.is_empty() {
            return Ok(None);
        }
        let since = format!("{work}..{tip}");
        let mut args = vec!["--literal-pathspecs", "rev-list", "--first-parent", &since, "--"];
        args.extend(files);
        let mut landing = None;
        for commit in self.git(&args)?.lines() {
            if self.holds(commit, &work)? {
                landing = Some(commit.to_string());
            } else if landing.is_some() {
                break;
            }
        }
        let Some(sha) = landing else { return Ok(None) };
        let title = self.git(&["log", "-1", "--format=%s", &sha])?;
        let whole = self.merge(tip, &work)? != Merge::Changes;
        Ok(Some(Landing { sha, title, whole }))
    }
}

pub(super) fn nothing_left(
    work_dir: &Path,
    repo_name: &str,
    cfg: &RepoConfig,
    head: &str,
) -> Result<Option<NothingLeft>> {
    let valid = head.parse::<drover_laws::merge::Sha>().is_ok();
    ensure!(valid, "invalid commit `{head}`");
    let bare = fresh_bare(work_dir, repo_name, cfg)?;
    let compared = Compared { cfg, bare: &bare };
    let tip = format!("refs/remotes/origin/{}^{{commit}}", cfg.integration);
    let now = compared.git(&["rev-parse", "--verify", &tip])?;
    if !compared.holds(&now, head)? {
        return Ok(None);
    }
    let landing = compared.landing(&now, head).unwrap_or_default();
    Ok(Some(NothingLeft { base: now, landing }))
}
