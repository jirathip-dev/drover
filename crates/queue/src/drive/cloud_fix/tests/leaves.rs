use super::rig::Rig;
use crate::cloud::runs::NoLane;
use crate::config::RepoConfig;
use crate::disk::old_copies::OldCopies;
use crate::drive::lookup::tests::{acted, tells};
use crate::model::IssueStage;
use crate::shed::LaneRunner;
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use anyhow::{Context, Result};
use drover_checks::test_support::git;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

pub(super) struct Trees<'a> {
    pub git: &'a GitWorktreeManager,
    pub cleared: AtomicUsize,
    pub on_root: &'a (dyn Fn() + Sync),
}

impl WorktreeManager for Trees<'_> {
    fn prepare(&self, repo: &str, cfg: &RepoConfig, issue: u64, branch: &str) -> Result<PathBuf> {
        self.git.prepare(repo, cfg, issue, branch)
    }
    fn run_checks(&self, cwd: &Path, cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        self.git.run_checks(cwd, cmd, env)
    }
    fn prepare_job(&self, repo: &str, cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
        self.git.prepare_job(repo, cfg, job)
    }
    fn root(&self) -> Option<&Path> {
        (self.on_root)();
        self.git.root()
    }
    fn clear_old_copies(&self, _: &str, _: u64, _: &dyn LaneRunner) -> Option<OldCopies> {
        self.cleared.fetch_add(1, Ordering::Relaxed);
        None
    }
}

#[track_caller]
fn stays_here(rig: &Rig, told: &str) -> Result<()> {
    rig.tick("spawned fix round 1")?;
    assert_eq!((rig.ran()?, rig.asked()?), (vec![false], 0), "{told}");
    let why = rig.event("cloud-fallback")?.data["reason"].to_string();
    assert!(why.contains(told) && !why.contains("SecretClient"), "{why}");
    Ok(())
}

#[test]
fn a_folder_that_moved_while_shed_started_the_lane_gets_no_prompt() -> Result<()> {
    let rig = Rig::new("moved-folder", "checks")?;
    rig.vms.with_state(|s| s.runs.moves_folder = true)?;
    rig.tick("gets no prompt")?;
    rig.tick("spawned fix round 1")?;
    assert_eq!((rig.ran()?, rig.asked()?), (vec![false], 1));
    assert_eq!(rig.clouds()?, (0, 0));
    let format = "--format=%(refname) %(subject)";
    let kept = git(&rig.clone, &["for-each-ref", format, "refs/drover/cloud"])?;
    let is_late = |line: &str| line.contains("/pin/") && line.ends_with(" late");
    assert!(kept.lines().any(is_late), "nobody expected it: {kept}");
    Ok(())
}

#[test]
fn a_folder_that_changed_after_the_scan_is_not_sent() -> Result<()> {
    let rig = Rig::new("changed", "checks")?;
    rig.checkout_runs("[ -e ../once ] || { touch ../once; echo more > file; }; cat")?;
    stays_here(&rig, "not committed")
}

fn a_private_name_in_the_configured_author_keeps_the_fix_here(key: &str, value: &str) -> Result<()> {
    let rig = Rig::new(&format!("author-{}", key.len()), "checks")?;
    rig.checkout()?;
    git(&rig.clone, &["config", key, value])?;
    stays_here(&rig, "Git name or email")?;
    Ok(())
}

fn a_failed_batch_with_a_conflict_stays_here(mergeable: bool) -> Result<()> {
    let rig = Rig::new(&format!("batch-{mergeable}"), "checks")?;
    let mark = serde_json::from_value(serde_json::json!({"head": rig.published()?, "failed": "b1"}))?;
    rig.change(|e| e.workflow.batch_mark = Some(mark))?;
    rig.mergeable(mergeable)?;
    rig.tick("spawned fix round 1 (checks failed in batch b1)")?;
    assert_eq!(rig.ran()?, [mergeable]);
    Ok(())
}

#[test]
fn nothing_else_starts_on_the_branch_of_a_cloud_fix_and_the_issue_says_why() -> Result<()> {
    let rig = Rig::started("same-branch")?;
    let next = rig.next_on_the_branch()?.issue;
    assert!(!acted(&rig.drive()?, "spawned"), "{:?}", rig.ran()?);
    rig.is_quiet()?;
    let waits = rig.store.queue_get("demo", next)?.context("no entry")?;
    let why = waits.waiting.context("no reason")?;
    assert!(why.contains(&rig.lane()?), "{why}");
    let folder = rig.wt.with_file_name(format!("issue-{next}"));
    assert!(!folder.exists() && waits.lane.is_none());

    rig.commit("file", "from the VM")?;
    rig.ends("Done.")?;
    rig.drive()?;
    rig.drive()?;
    let free = rig.store.queue_get("demo", next)?.context("no entry")?;
    assert_ne!(free.waiting, Some(why), "it goes on after the fix");
    Ok(())
}

fn only_a_fix_that_runs_here_clears_old_builds_in_the_normal_checkout(allowed: bool, here: bool) -> Result<()> {
    let mut rig = Rig::new(&format!("old-builds-{allowed}-{here}"), "checks")?;
    rig.may.fixes = allowed;
    rig.no_lane(here.then(|| NoLane::Refused("no".into())))?;
    let trees = Trees {
        git: &rig.trees,
        cleared: AtomicUsize::new(0),
        on_root: &|| (),
    };
    tells(&rig.drive_in(&trees)?, &["spawned fix round 1"]);
    let cleared = trees.cleared.into_inner();
    assert_eq!((rig.ran()?, cleared), (vec![!here], usize::from(here)));
    Ok(())
}

fn a_fix_or_a_rebase_waits_for_every_other_live_lane_on_the_issue_or_the_branch(case: &str, told: &str) -> Result<()> {
    let mut rig = Rig::new(&format!("other-lane-{case}"), "checks")?;
    if case == "rebase" {
        rig.failed("review", "")?;
        rig.change(|e| e.last_verdict = Some("PASS".into()))?;
        rig.mergeable(false)?;
    }
    let name = "drv-demo-9-design";
    if case == "stopped" {
        let mut other = rig.next_on_the_branch()?;
        (other.stage, other.lane) = (IssueStage::Design, Some(name.into()));
        rig.store.queue_upsert(&other)?;
        rig.store.queue_stop_lane(name, "owner")?.context("not stopped")?;
        rig.works(name, other.issue)?;
    } else if case != "silent" {
        let branch = if case == "issue" { "other" } else { "issue-1" };
        let started = serde_json::json!({"lane": name, "branch": branch});
        rig.store.append_event("demo", Some(9), "spawn-impl", "t", &started)?;
        rig.works(name, if case == "issue" { 1 } else { 9 })?;
    }
    rig.vms.with_state(|s| s.fail_list = case == "silent")?;
    rig.drive()?;
    let waiting = rig.entry()?.waiting.unwrap_or_default();
    assert!(waiting.contains(told), "{case}: {waiting}");
    assert_eq!((rig.ran()?, rig.is_out()?, rig.entry()?.round), (vec![], false, 0));
    rig.may.fixes = case != "off";
    rig.vms.with_state(|s| {
        s.fail_list = false;
        s.lanes.retain(|_, _| case == "off");
    })?;
    rig.tick("spawned fix round 1")?;
    assert_eq!(rig.ran()?, [!matches!(case, "off" | "rebase")], "{case}");
    Ok(())
}

drover_checks::cases! {
    a_private_name_in_the_configured_author_keeps_the_fix_here {
        name: "user.name", "SecretClient"; email: "user.email", "bob@secretclient.example.com";
    }
    a_failed_batch_with_a_conflict_stays_here {
        mergeable: true; conflict: false;
    }
    only_a_fix_that_runs_here_clears_old_builds_in_the_normal_checkout {
        goes: true, false; refused: true, true; off: false, true;
    }
    a_fix_or_a_rebase_waits_for_every_other_live_lane_on_the_issue_or_the_branch {
        issue: "issue", "drv-demo-9-design still works on"; branch: "branch", "drv-demo-9-design still works on";
        stopped: "stopped", "drv-demo-9-design still works on"; rebase: "rebase", "drv-demo-9-design still works on";
        off: "off", "drv-demo-9-design still works on"; silent: "silent", "Shed does not say which";
    }
}
