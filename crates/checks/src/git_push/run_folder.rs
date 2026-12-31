use super::fix_git::FixGit;
use crate::config::RepoConfig;
use crate::model::cloud::run::CloudRun;
use crate::model::{is_forbidden_head_branch, LaneInfo};
use crate::process::path_eq_or_inside;
use crate::shed::is_reapable_lane_state;
use crate::worktree::configure_lane_hygiene;
use anyhow::{ensure, Context, Result};
use std::path::{Path, PathBuf};

/// The clone of `repo` that all its checkouts share.
pub fn clone_dir(work_dir: &Path, repo: &str) -> PathBuf {
    work_dir.join(repo).join("repo.git")
}

/// The folder and the local branch of cloud fix `id`. No job, issue or PR has such names.
pub fn names(clone: &Path, id: &str) -> (PathBuf, String) {
    let folder = clone.with_file_name(format!("cloud-fix-{id}"));
    (folder, format!("drover-cloud/{id}"))
}

fn refs(id: &str) -> String {
    format!("refs/drover/cloud/{id}")
}

/// The ref that holds the integration branch as cloud fix `id` got it.
pub fn upstream_ref(id: &str) -> String {
    format!("{}/upstream", refs(id))
}

/// The PR that a cloud fix wants to start from.
pub struct Start<'a> {
    pub issue: u64,
    pub branch: &'a str,
    pub head: &'a str,
}

impl Start<'_> {
    /// The clone and the tip of the integration branch, if the start is exact: nothing here is newer than the PR's head.
    pub fn check(&self, work_dir: &Path, repo: &str, cfg: &RepoConfig) -> Result<(PathBuf, String)> {
        let (branch, head) = (self.branch, self.head);
        ensure!(
            !is_forbidden_head_branch(branch, &cfg.integration),
            "`{branch}` is not a branch that Drover pushes to"
        );
        let clone = clone_dir(work_dir, repo);
        ensure!(clone.exists(), "there is no clone of {repo} on this host yet");
        let git = FixGit { cfg, clone: &clone };
        let remote = |name: &str| format!("refs/remotes/origin/{name}");
        let spec = |name: &str| format!("+refs/heads/{name}:{}", remote(name));
        let (ours, theirs) = (spec(branch), spec(&cfg.integration));
        git.run(&["fetch", "--no-tags", &git.address()?, &ours, &theirs])?;
        let at = |name: &str| git.run(&["rev-parse", "--verify", &remote(name)]);
        let now = at(branch)?;
        ensure!(
            now.eq_ignore_ascii_case(head),
            "`{branch}` is at {now} and not at {head}"
        );
        self.nothing_newer(git)?;
        let upstream = at(&cfg.integration)?;
        Ok((clone, upstream))
    }

    fn nothing_newer(&self, git: FixGit<'_>) -> Result<()> {
        if let Some(tip) = git.at(&format!("refs/heads/{}", self.branch))? {
            let has_all = git.has(self.head, &tip)?;
            ensure!(
                has_all,
                "the local branch `{}` has commits that the PR lacks",
                self.branch
            );
        }
        let checkout = git.clone.with_file_name(format!("issue-{}", self.issue));
        let Some(tip) = git.head(&checkout)? else {
            return Ok(());
        };
        let at = checkout.display();
        ensure!(
            git.has(self.head, &tip)?,
            "the checkout at {at} has commits that the PR lacks"
        );
        git.ensure_clean(&checkout)
    }
}

/// The folder, the local branch and the refs of one cloud fix. Nothing else uses them.
pub struct RunFolder<'a> {
    pub git: FixGit<'a>,
    pub run: &'a CloudRun,
}

impl RunFolder<'_> {
    fn name(&self, what: &str) -> String {
        format!("{}/{what}", refs(&self.run.id))
    }

    fn local_ref(&self) -> String {
        format!("refs/heads/{}", self.run.local_branch)
    }

    /// Fails if anything has a name of this run already.
    pub fn unused(&self) -> Result<()> {
        let folder = &self.run.folder;
        let taken = folder.symlink_metadata().is_ok();
        ensure!(!taken, "{} exists already", folder.display());
        for name in [self.local_ref(), refs(&self.run.id)] {
            ensure!(self.git.is_free(&name)?, "`{name}` exists already");
        }
        Ok(())
    }

    fn create(&self, name: &str, target: &str) -> Result<()> {
        self.git.run(&["update-ref", name, target, ""]).map(drop)
    }

    /// Make the folder at the PR's head, on a new branch, and hold both commits that are sent.
    pub fn make(&self) -> Result<()> {
        let run = self.run;
        self.create(&self.name("from"), &run.from)?;
        self.create(&upstream_ref(&run.id), &run.upstream)?;
        let (folder, branch) = (run.folder.to_string_lossy(), &run.local_branch);
        self.git
            .run(&["worktree", "add", "--no-track", "-b", branch, &folder, &run.from])?;
        configure_lane_hygiene(self.git.clone, &run.folder);
        Ok(())
    }

    fn pin_name(&self, commit: &str) -> String {
        self.name(&format!("pin/{commit}"))
    }

    fn hold(&self, name: &str, target: &str) -> Result<()> {
        if self.git.at(name)?.is_none() {
            self.create(name, target)?;
        }
        let now = self.git.at(name)?.unwrap_or_default();
        ensure!(now == target, "`{name}` holds {now} and not {target}");
        Ok(())
    }

    /// Give the folder's tip, and each of the `named` commits that is on this host, a ref that never moves. Tells the tip, if it can be read, and every such ref of this run.
    pub fn pin(&self, named: &[&str]) -> Result<(Option<String>, Vec<String>)> {
        let tip = self.git.head(&self.run.folder).ok().flatten();
        let mut find = vec!["rev-list", "--no-walk=unsorted", "--ignore-missing"];
        find.extend(named.iter().copied().chain(tip.as_deref()));
        let is_any = !named.is_empty() || tip.is_some();
        let known = is_any.then(|| self.git.run(&find)).transpose()?;
        for commit in known.iter().flat_map(|known| known.lines()) {
            self.hold(&self.pin_name(commit), commit)?;
        }
        let pins = self
            .git
            .run(&["for-each-ref", "--format=%(refname)", &self.name("pin")])?;
        Ok((tip, pins.lines().map(String::from).collect()))
    }

    /// Keep a proposed PR text under a ref of this run.
    pub fn keep_text(&self, text: &str) -> Result<String> {
        let file = self.git.clone.join(format!("cloud-fix-{}.txt", self.run.id));
        std::fs::write(&file, text)?;
        let args = ["hash-object", "-w", "--no-filters", &file.to_string_lossy()];
        let made = self.git.run(&args);
        std::fs::remove_file(&file)?;
        let name = self.name("text");
        self.hold(&name, &made?)?;
        Ok(name)
    }

    /// Remove the folder and its branch if they are still at `tip` and nobody uses them. An error says why they stay.
    pub fn tidy(&self, tip: Option<&str>, lanes: &[LaneInfo]) -> Result<()> {
        let (run, local) = (self.run, self.local_ref());
        let branch = self.git.at(&local)?;
        let exists = run.folder.symlink_metadata().is_ok();
        if exists || branch.is_some() {
            let tip = tip.context("nothing tells which commit they must be at")?;
            let pinned = || {
                self.git
                    .at(&self.pin_name(tip))
                    .is_ok_and(|at| at.as_deref() == Some(tip))
            };
            let untouched = !run.seen && tip == run.from;
            ensure!(untouched || pinned(), "{tip} has no ref that keeps it");
            if exists {
                self.is_unchanged(tip)?;
                self.has_no_lane(lanes)?;
                self.git.run(&["worktree", "remove", &run.folder.to_string_lossy()])?;
            }
            if branch.is_some() {
                let used = self.git.run(&["for-each-ref", "--format=%(worktreepath)", &local])?;
                ensure!(used.is_empty(), "`{}` is checked out in {used}", run.local_branch);
                self.git
                    .run(&["update-ref", "-d", &local, tip])
                    .with_context(|| format!("`{}` can not be removed at {tip}", run.local_branch))?;
            }
        }
        for (name, at) in [("from", &run.from), ("upstream", &run.upstream)] {
            let name = self.name(name);
            if self.git.at(&name)?.is_some() {
                self.git.run(&["update-ref", "-d", &name, at])?;
            }
        }
        Ok(())
    }

    /// Whether a ref here holds exactly `commit`.
    pub fn holds(&self, name: &str, commit: &str) -> Result<bool> {
        Ok(self.git.at(name)?.is_some_and(|at| at.eq_ignore_ascii_case(commit)))
    }

    /// Fails unless the folder is at `tip` on its own branch, without edits.
    pub fn is_unchanged(&self, tip: &str) -> Result<()> {
        let folder = &self.run.folder;
        let at = self.git.head(folder)?;
        ensure!(at.as_deref() == Some(tip), "the folder is not at {tip}");
        let on = self.git.run_in(folder, &["branch", "--show-current"])?;
        ensure!(on == self.run.local_branch, "another branch is checked out");
        self.git.ensure_clean(folder)
    }

    fn has_no_lane(&self, lanes: &[LaneInfo]) -> Result<()> {
        let folder = &self.run.folder;
        let inside = |lane: &&LaneInfo| !lane.cwd.is_empty() && path_eq_or_inside(Path::new(&lane.cwd), folder);
        if let Some(lane) = lanes.iter().filter(inside).find(|l| !is_reapable_lane_state(&l.state)) {
            anyhow::bail!("lane {} works in the folder", lane.name);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
