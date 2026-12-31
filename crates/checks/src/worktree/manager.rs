use super::batch_tree;
use super::{
    branch_facts, ensure_job_worktree, prepare_issue, resolve::Prepared, run_check_command, update_branch,
    update_prepared, Bounds, BranchFacts, Change, Checkout, NothingLeft, UpdateOutcome,
};
use crate::config::RepoConfig;
use crate::disk::lane_paths;
use crate::disk::old_copies::{self, OldCopies};
use crate::model::LaneInfo;
use crate::shed::LaneRunner;
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A live lane still uses the checkout, so whatever needs it waits until that lane ends.
#[derive(Debug)]
pub struct Deferred(pub String);

impl Deferred {
    pub fn in_use(lane: &str) -> Self {
        Self(format!("checkout in use by {lane}"))
    }

    pub fn is_reason(waiting: &str) -> bool {
        let put_off = waiting.starts_with("worktree ") && waiting.contains(" deferred while ");
        waiting.starts_with("checkout in use by ") || put_off && waiting.ends_with(" is active")
    }
}

impl std::fmt::Display for Deferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Deferred {}

/// An error met at one issue that concerns every issue of the repo.
#[derive(Debug)]
pub struct RepoWide(String);

impl std::fmt::Display for RepoWide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RepoWide {}

pub fn repo_wide<T>(done: Result<T>) -> Result<T> {
    done.map_err(|err| RepoWide(format!("{err:#}")).into())
}

pub trait WorktreeManager: Send + Sync {
    fn prepare(&self, repo_name: &str, cfg: &RepoConfig, issue: u64, branch: &str) -> Result<PathBuf>;

    fn prepare_for_lane(
        &self,
        repo_name: &str,
        cfg: &RepoConfig,
        issue: u64,
        branch: &str,
        _lanes: &dyn LaneRunner,
    ) -> Result<(PathBuf, Option<PathBuf>)> {
        self.prepare(repo_name, cfg, issue, branch).map(|cwd| (cwd, None))
    }
    fn run_checks(&self, cwd: &Path, check_cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)>;

    fn run_checks_limited(
        &self,
        cwd: &Path,
        check_cmd: &str,
        env: &BTreeMap<String, String>,
        _lease: Option<&std::fs::File>,
        _bounds: &Bounds<'_>,
    ) -> Result<(bool, String)> {
        self.run_checks(cwd, check_cmd, env)
    }

    fn confirm_base(&self, _cfg: &RepoConfig, _cwd: &Path, _bounds: &Bounds<'_>) -> Result<()> {
        Ok(())
    }

    fn prepare_job(&self, repo_name: &str, cfg: &RepoConfig, job: &str) -> Result<PathBuf>;

    fn branch_facts(
        &self,
        _repo_name: &str,
        _cfg: &RepoConfig,
        _heads: &[String],
    ) -> Result<HashMap<String, BranchFacts>> {
        Ok(HashMap::new())
    }

    fn heads_merge_cleanly(&self, _repo_name: &str, _cfg: &RepoConfig, _earlier: &str, _later: &str) -> bool {
        false
    }

    fn conflicts_with_integration(&self, _repo_name: &str, _cfg: &RepoConfig, _head: &str) -> Result<bool> {
        Ok(false)
    }

    fn nothing_left(&self, _repo_name: &str, _cfg: &RepoConfig, _head: &str) -> Result<Option<NothingLeft>> {
        Ok(None)
    }

    fn changed_lines(&self, _repo_name: &str, _cfg: &RepoConfig, _head: &str) -> Result<Option<usize>> {
        Ok(None)
    }

    fn law_list_change(
        &self,
        _repo_name: &str,
        _cfg: &RepoConfig,
        _head: &str,
    ) -> Result<Option<crate::ratchet::invariants::LawListChange>> {
        Ok(None)
    }

    fn ratchet_lab(
        &self,
        _cfg: &RepoConfig,
        _cwd: &Path,
        _fixed_bugs: BTreeSet<u64>,
    ) -> Option<Box<dyn crate::ratchet::check::Lab>> {
        None
    }

    fn update(
        &self,
        _repo_name: &str,
        _cfg: &RepoConfig,
        _issue: u64,
        _branch: &str,
        _head: &str,
    ) -> Result<UpdateOutcome> {
        Ok(UpdateOutcome::UpToDate)
    }

    fn update_prepared(
        &self,
        repo_name: &str,
        cfg: &RepoConfig,
        issue: u64,
        update: &Prepared<'_>,
    ) -> Result<UpdateOutcome> {
        self.update(repo_name, cfg, issue, update.branch, update.head)
    }

    fn remote_head(&self, _repo_name: &str, _cfg: &RepoConfig, _branch: &str) -> Result<Option<String>> {
        Ok(None)
    }

    fn batch_tree(&self) -> Option<&dyn batch_tree::BatchTree> {
        None
    }

    fn issue_worktree(&self, _repo_name: &str, _cfg: &RepoConfig, _issue: u64) -> Option<PathBuf> {
        None
    }

    fn root(&self) -> Option<&Path> {
        None
    }

    fn clear_old_copies(&self, _repo_name: &str, _issue: u64, _lanes: &dyn LaneRunner) -> Option<OldCopies> {
        None
    }

    fn delete_branch(&self, _repo_name: &str, _cfg: &RepoConfig, _branch: &str) -> Result<()> {
        Ok(())
    }

    fn checked_out_head(&self, _cfg: &RepoConfig, _cwd: &Path) -> Result<Option<String>> {
        Ok(None)
    }

    fn checked_out_branch(&self, _cfg: &RepoConfig, _cwd: &Path) -> Result<Option<String>> {
        Ok(None)
    }

    fn is_dirty(&self, _cfg: &RepoConfig, _cwd: &Path) -> Result<Option<bool>> {
        Ok(None)
    }

    fn checkout_within(&self, cfg: &RepoConfig, cwd: &Path, _bounds: &Bounds<'_>) -> Result<Checkout> {
        Ok(Checkout {
            head: self.checked_out_head(cfg, cwd)?,
            branch: self.checked_out_branch(cfg, cwd)?,
            dirty: self.is_dirty(cfg, cwd)?,
            edited: Vec::new(),
        })
    }
}

pub struct GitWorktreeManager {
    pub work_dir: PathBuf,
}

pub(crate) fn lane_blocks_worktree_repair(lane: &LaneInfo, repo_name: &str, issue: u64, wt: &Path) -> bool {
    let same_issue = lane.repo.as_deref() == Some(repo_name) && lane.issue == Some(issue);
    let inside = !lane.cwd.is_empty() && crate::process::path_eq_or_inside(Path::new(&lane.cwd), wt);
    (same_issue || inside) && !crate::shed::is_reapable_lane_state(&lane.state)
}

impl WorktreeManager for GitWorktreeManager {
    fn prepare(&self, repo_name: &str, cfg: &RepoConfig, issue: u64, branch: &str) -> Result<PathBuf> {
        let (paths, _) = prepare_issue(&self.work_dir, repo_name, cfg, issue, branch, |_, change| {
            anyhow::ensure!(change != Change::Repair, "worktree repair requires a live lane check");
            Ok(())
        })?;
        Ok(paths.worktree)
    }

    fn prepare_for_lane(
        &self,
        repo_name: &str,
        cfg: &RepoConfig,
        issue: u64,
        branch: &str,
        lanes: &dyn LaneRunner,
    ) -> Result<(PathBuf, Option<PathBuf>)> {
        let (paths, saved) = prepare_issue(&self.work_dir, repo_name, cfg, issue, branch, |wt, change| {
            let what = match change {
                Change::Repair => "repair",
                Change::Move => "move",
                Change::Create => "creation",
            };
            for lane in repo_wide(lanes.list_lanes(None))? {
                if lane_blocks_worktree_repair(&lane, repo_name, issue, wt) {
                    return Err(Deferred(format!("worktree {what} deferred while {} is active", lane.name)).into());
                }
            }
            Ok(())
        })?;
        Ok((paths.worktree, saved))
    }

    fn batch_tree(&self) -> Option<&dyn batch_tree::BatchTree> {
        Some(self)
    }

    fn issue_worktree(&self, repo_name: &str, _cfg: &RepoConfig, issue: u64) -> Option<PathBuf> {
        Some(self.work_dir.join(repo_name).join(format!("issue-{issue}")))
    }

    fn root(&self) -> Option<&Path> {
        Some(&self.work_dir)
    }

    fn clear_old_copies(&self, repo_name: &str, issue: u64, lanes: &dyn LaneRunner) -> Option<OldCopies> {
        let wt = self.work_dir.join(repo_name).join(format!("issue-{issue}"));
        let live = || Some(lane_paths(&self.work_dir, lanes.list_lanes(None).ok()?.iter()));
        old_copies::clear(&self.work_dir, &wt, live, SystemTime::now())
    }

    fn run_checks(&self, cwd: &Path, check_cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        run_check_command(cwd, check_cmd, env)
    }

    fn run_checks_limited(
        &self,
        cwd: &Path,
        check_cmd: &str,
        env: &BTreeMap<String, String>,
        lease: Option<&std::fs::File>,
        bounds: &Bounds<'_>,
    ) -> Result<(bool, String)> {
        super::gate_abort::run_check(cwd, check_cmd, env, lease, bounds)
    }

    fn confirm_base(&self, cfg: &RepoConfig, cwd: &Path, bounds: &Bounds<'_>) -> Result<()> {
        super::bare::confirm_base(cfg, cwd, bounds)
    }

    fn prepare_job(&self, repo_name: &str, cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        Ok(ensure_job_worktree(&self.work_dir, repo_name, cfg, job)?.worktree)
    }

    fn branch_facts(
        &self,
        repo_name: &str,
        cfg: &RepoConfig,
        heads: &[String],
    ) -> Result<HashMap<String, BranchFacts>> {
        branch_facts(&self.work_dir, repo_name, cfg, heads)
    }

    fn heads_merge_cleanly(&self, repo_name: &str, cfg: &RepoConfig, earlier: &str, later: &str) -> bool {
        crate::worktree::heads_merge_cleanly(&self.work_dir, repo_name, cfg, earlier, later)
    }

    fn conflicts_with_integration(&self, repo_name: &str, cfg: &RepoConfig, head: &str) -> Result<bool> {
        crate::worktree::conflicts_with_integration(&self.work_dir, repo_name, cfg, head)
    }

    fn nothing_left(&self, repo_name: &str, cfg: &RepoConfig, head: &str) -> Result<Option<NothingLeft>> {
        super::landed::nothing_left(&self.work_dir, repo_name, cfg, head)
    }

    fn changed_lines(&self, repo_name: &str, cfg: &RepoConfig, head: &str) -> Result<Option<usize>> {
        crate::worktree::changed_lines(&self.work_dir, repo_name, cfg, head).map(Some)
    }

    fn law_list_change(
        &self,
        repo_name: &str,
        cfg: &RepoConfig,
        head: &str,
    ) -> Result<Option<crate::ratchet::invariants::LawListChange>> {
        crate::worktree::law_list_change(&self.work_dir, repo_name, cfg, head)
    }

    fn ratchet_lab(
        &self,
        cfg: &RepoConfig,
        cwd: &Path,
        fixed_bugs: BTreeSet<u64>,
    ) -> Option<Box<dyn crate::ratchet::check::Lab>> {
        Some(Box::new(
            crate::ratchet::lab::GitLab::new(
                cwd,
                &cfg.integration,
                cfg.ratchet.ratchet_measure_max_minutes,
                cfg.ratchet.ratchet_check_max_minutes,
            )
            .with_fixed_bugs(fixed_bugs)
            .for_repo(cfg),
        ))
    }

    fn update(&self, repo_name: &str, cfg: &RepoConfig, issue: u64, branch: &str, head: &str) -> Result<UpdateOutcome> {
        let cwd = self.prepare(repo_name, cfg, issue, branch)?;
        update_branch(cfg, &cwd, branch, head)
    }

    fn update_prepared(
        &self,
        _repo_name: &str,
        cfg: &RepoConfig,
        _issue: u64,
        update: &Prepared<'_>,
    ) -> Result<UpdateOutcome> {
        update_prepared(cfg, update)
    }

    fn remote_head(&self, repo_name: &str, cfg: &RepoConfig, branch: &str) -> Result<Option<String>> {
        crate::worktree::remote_head(&self.work_dir, repo_name, cfg, branch)
    }

    fn delete_branch(&self, repo_name: &str, cfg: &RepoConfig, branch: &str) -> Result<()> {
        crate::worktree::delete_remote_branch(&self.work_dir, repo_name, cfg, branch)
    }

    fn checked_out_head(&self, cfg: &RepoConfig, cwd: &Path) -> Result<Option<String>> {
        crate::worktree::checked_out_head(cfg, cwd).map(Some)
    }

    fn checked_out_branch(&self, cfg: &RepoConfig, cwd: &Path) -> Result<Option<String>> {
        super::checkout::checked_out_branch(cfg, cwd).map(Some)
    }

    fn is_dirty(&self, cfg: &RepoConfig, cwd: &Path) -> Result<Option<bool>> {
        crate::worktree::is_dirty(cfg, cwd).map(Some)
    }

    fn checkout_within(&self, cfg: &RepoConfig, cwd: &Path, bounds: &Bounds<'_>) -> Result<Checkout> {
        Checkout::read(cfg, cwd, bounds)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn lane_blocks_worktree_repair_truth_table() {
        use crate::model::LaneInfo;
        use std::path::Path;

        let mk = |repo: &str, issue: u64, cwd: &str, state: &str| LaneInfo {
            repo: Some(repo.into()),
            issue: Some(issue),
            cwd: cwd.into(),
            state: state.into(),
            ..LaneInfo::default()
        };
        let (wt, empty_wt) = (Path::new("/tmp/wt"), Path::new(""));
        let cases = [
            (mk("demo", 7, "/other", "working"), wt, true),
            (mk("other", 7, "/other", "working"), wt, false),
            (mk("demo", 8, "/other", "working"), wt, false),
            (mk("other", 8, "/tmp/wt/sub", "working"), wt, true),
            (mk("other", 8, "", "working"), empty_wt, false),
            (mk("demo", 7, "/tmp/wt", "done"), wt, false),
            (mk("other", 8, "/other", "working"), wt, false),
        ];
        for (lane, path, want) in cases {
            assert_eq!(super::lane_blocks_worktree_repair(&lane, "demo", 7, path), want);
        }
    }

    #[test]
    fn a_manager_without_bounded_reads_reports_its_own_checkout() -> anyhow::Result<()> {
        use super::{Bounds, Checkout, WorktreeManager};
        use crate::config::RepoConfig;
        use std::collections::BTreeMap;
        use std::path::{Path, PathBuf};

        struct Edited;
        impl WorktreeManager for Edited {
            fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> anyhow::Result<PathBuf> {
                anyhow::bail!("not used")
            }
            fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> anyhow::Result<(bool, String)> {
                anyhow::bail!("not used")
            }
            fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> anyhow::Result<PathBuf> {
                anyhow::bail!("not used")
            }
            fn checked_out_head(&self, _: &RepoConfig, _: &Path) -> anyhow::Result<Option<String>> {
                Ok(Some("abc".into()))
            }
            fn checked_out_branch(&self, _: &RepoConfig, _: &Path) -> anyhow::Result<Option<String>> {
                Ok(Some("drover/issue-7".into()))
            }
            fn is_dirty(&self, _: &RepoConfig, _: &Path) -> anyhow::Result<Option<bool>> {
                Ok(Some(true))
            }
        }

        let seen = Edited.checkout_within(&RepoConfig::default(), Path::new("/tmp"), &Bounds::default())?;
        let (head, branch, dirty) = (Some("abc".into()), Some("drover/issue-7".into()), Some(true));
        assert_eq!(
            seen,
            Checkout {
                head,
                branch,
                dirty,
                edited: Vec::new()
            }
        );
        Ok(())
    }

    #[test]
    fn default_worktree_manager_branch_facts_returns_empty_map() -> anyhow::Result<()> {
        use super::WorktreeManager;
        use crate::config::RepoConfig;
        use crate::shed::FakeLaneRunner;
        use std::collections::BTreeMap;
        use std::path::{Path, PathBuf};

        struct MinimalWorktree;
        impl WorktreeManager for MinimalWorktree {
            fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> anyhow::Result<PathBuf> {
                Ok(PathBuf::from("/tmp"))
            }
            fn run_checks(&self, _: &Path, cmd: &str, _: &BTreeMap<String, String>) -> anyhow::Result<(bool, String)> {
                Ok((true, format!("ran {cmd}")))
            }
            fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> anyhow::Result<PathBuf> {
                Ok(PathBuf::from("/tmp"))
            }
        }

        let cfg = RepoConfig::default();
        let got = MinimalWorktree.branch_facts("demo", &cfg, &["abc".into()])?;
        assert!(got.is_empty(), "{got:?}");
        assert_eq!(MinimalWorktree.checked_out_head(&cfg, Path::new("/tmp"))?, None);
        assert_eq!(MinimalWorktree.is_dirty(&cfg, Path::new("/tmp"))?, None);
        assert_eq!(MinimalWorktree.issue_worktree("demo", &cfg, 1), None);
        assert_eq!(MinimalWorktree.remote_head("demo", &cfg, "b")?, None);
        assert_eq!(MinimalWorktree.checked_out_branch(&cfg, Path::new("/tmp"))?, None);
        assert_eq!(MinimalWorktree.changed_lines("demo", &cfg, "abc")?, None);
        assert_eq!(
            MinimalWorktree.clear_old_copies("demo", 1, &FakeLaneRunner::new()),
            None
        );
        assert!(!MinimalWorktree.heads_merge_cleanly("demo", &cfg, "abc", "def"));
        assert_eq!(MinimalWorktree.nothing_left("demo", &cfg, "abc")?, None);
        assert!(!MinimalWorktree.conflicts_with_integration("demo", &cfg, "abc")?);
        let lane = MinimalWorktree.prepare_for_lane("demo", &cfg, 1, "b", &FakeLaneRunner::new())?;
        assert_eq!(lane, (PathBuf::from("/tmp"), None));
        let limited = MinimalWorktree.run_checks_limited(
            Path::new("/tmp"),
            "c",
            &BTreeMap::new(),
            None,
            &crate::worktree::Bounds::default(),
        )?;
        assert_eq!(limited, (true, "ran c".into()));
        Ok(())
    }
}
