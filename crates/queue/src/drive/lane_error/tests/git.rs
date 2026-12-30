use super::*;
use crate::db::StoreAccess;
use crate::drive::{drive_repo_with_context, DriveTurn};
use crate::liveness::LaneAccounts;
use crate::scratch::ScratchDir;
use crate::spike::Fleet;
use crate::waiting::WaitKind;
use crate::worktree::manager::GitWorktreeManager;
use drover_checks::test_support::{git, init_git_fixture, push_change};

struct GitRig {
    tmp: ScratchDir,
    seed: PathBuf,
    trees: GitWorktreeManager,
    cfg: RepoConfig,
    store: Store,
    host: FakeHost,
    lanes: FakeLaneRunner,
}

impl GitRig {
    fn new(tag: &str) -> Result<Self> {
        let (tmp, seed, work_dir, fixture) = init_git_fixture(tag)?;
        push_change(&seed, "staging", "", "a.txt", "base\n")?;
        let cfg = RepoConfig {
            max_in_flight: 99,
            ..fixture
        };
        let (store, host, lanes) = (Store::open_memory()?, FakeHost::new(), FakeLaneRunner::new());
        for issue in [1, 2] {
            store.queue_add("demo", issue, None, None, "t")?;
        }
        Ok(Self {
            tmp,
            seed,
            trees: GitWorktreeManager { work_dir },
            cfg,
            store,
            host,
            lanes,
        })
    }

    fn drive(&self) -> Result<crate::drive::DriveReport> {
        drive_demo(&self.cfg, &self.store, &self.host, &self.lanes, &self.trees)
    }

    fn behind_pr(&self) -> Result<()> {
        self.pr()?;
        push_change(&self.seed, "staging", "staging", "c.txt", "newer\n")?;
        Ok(())
    }

    fn pr(&self) -> Result<()> {
        let base = push_change(&self.seed, "drover/issue-1", "staging", "b.txt", "one\n")?;
        add_pr(&self.store, &self.host, 1, CheckState::Pass, None)?;
        let mut pr = entry(&self.store, 1)?;
        let old = pr.head_sha.replace(base.clone()).unwrap_or_default();
        self.store.queue_upsert(&pr)?;
        self.host.with_state(|s| {
            s.checks.remove(&old);
            s.checks.insert(base.clone(), CheckState::Pass);
            if let Some(pr) = s.prs.get_mut(&10) {
                pr.head_sha.clone_from(&base);
            }
        })
    }
}

fn left_behind(lanes: &FakeLaneRunner) -> Result<()> {
    let lane = LaneInfo {
        name: "drv-demo-1-review".into(),
        repo: Some("demo".into()),
        issue: Some(1),
        state: "running".into(),
        ..LaneInfo::default()
    };
    lanes.with_state(|s| s.lanes.insert(lane.name.clone(), lane))?;
    Ok(())
}

#[test]
fn issue_360_a_lane_that_fails_here_after_no_vm_was_free_shows_its_own_error() -> Result<()> {
    let (git, rig) = (GitRig::new("lane-error-cloud")?, Rig::failing(LaneStep::Lane));
    rig.lanes.with_state(|s| s.cloud_max = Some(0))?;
    let mut turn = DriveTurn {
        cloud: true,
        ..DriveTurn::default()
    };
    let report = drive_repo_with_context(
        "demo",
        &git.cfg,
        StoreAccess::Direct(&git.store),
        &git.host,
        &rig,
        &git.trees,
        "t",
        &[],
        None,
        LaneAccounts::default(),
        &mut turn,
        None,
        &mut || None,
        &mut Vec::new(),
        None,
        Fleet::default(),
    )?;
    assert!(report.is_some_and(|r| r.lane_failed));
    assert_eq!(rig.lanes.with_state(|s| s.cloud_asked.clone())?, ["drv-demo-1-impl"]);
    let held = entry(&git.store, 1)?;
    assert!(held.waiting.as_deref().is_some_and(|w| w.contains(GONE)), "{held:?}");
    assert_eq!(entry(&git.store, 2)?.stage, IssueStage::Impl);
    Ok(())
}

#[test]
fn issue_360_a_checkout_a_live_lane_uses_is_a_wait_and_not_an_error() -> Result<()> {
    let rig = GitRig::new("lane-error-wait")?;
    left_behind(&rig.lanes)?;
    let reason = "worktree creation deferred while drv-demo-1-review is active";
    for _ in 0..2 {
        assert!(!rig.drive()?.lane_failed);
        let held = entry(&rig.store, 1)?;
        assert_eq!(
            (held.stage, held.waiting.as_deref()),
            (IssueStage::Queued, Some(reason))
        );
        assert!(held.workflow.lane_errors.is_empty());
        let entries = [held.clone()];
        let facts = RepoFacts {
            repo: "demo",
            entries: &entries,
            effective_cap: 1,
            ..RepoFacts::default()
        };
        let row = explain(&held, &facts).ok_or_else(|| anyhow!("no row"))?;
        assert_eq!((row.kind, row.why.as_str()), (WaitKind::Other, reason));
    }
    assert_eq!(entry(&rig.store, 2)?.stage, IssueStage::Impl);
    assert_eq!(errors(&rig.store)?, []);

    rig.lanes.with_state(|s| s.lanes.remove("drv-demo-1-review"))?;
    rig.drive()?;
    assert_eq!(entry(&rig.store, 1)?.stage, IssueStage::Impl);
    Ok(())
}

#[test]
fn issue_360_an_update_waits_for_the_lane_in_its_checkout_without_an_error() -> Result<()> {
    for (checked_out, reason) in [
        (false, "worktree creation deferred while drv-demo-1-review is active"),
        (true, "checkout in use by drv-demo-1-review"),
    ] {
        let rig = GitRig::new("lane-error-update")?;
        rig.behind_pr()?;
        if checked_out {
            rig.trees.prepare("demo", &rig.cfg, 1, "drover/issue-1")?;
        }
        left_behind(&rig.lanes)?;
        rig.drive()?;
        assert_eq!(entry(&rig.store, 1)?.waiting.as_deref(), Some(reason));
        let told = ["update-failed", "update-blocked", "drive-error"];
        assert_eq!(rig.store.events_of_kinds("demo", &told)?, []);
        assert_eq!(entry(&rig.store, 2)?.stage, IssueStage::Impl);
    }
    Ok(())
}

#[test]
fn issue_360_a_wait_for_a_lane_does_not_reopen_an_issue_closed_meanwhile() -> Result<()> {
    let git = GitRig::new("lane-error-closed")?;
    let db = git.tmp.join("state.db");
    let store = Store::open(&db)?;
    store.queue_add("demo", 1, None, None, "t")?;
    let rig = Rig {
        closes_in: Some(db),
        ..Rig::default()
    };
    left_behind(&rig.lanes)?;
    drive_demo(&git.cfg, &store, &git.host, &rig, &git.trees)?;
    let closed = entry(&store, 1)?;
    assert_eq!((closed.stage, closed.waiting), (IssueStage::Closed, None));
    Ok(())
}

#[test]
fn issue_360_an_update_ends_the_pass_when_lanes_cannot_be_listed() -> Result<()> {
    for (checked_out, stopped) in [(false, false), (true, false), (true, true)] {
        let rig = GitRig::new("lane-error-update-list")?;
        rig.behind_pr()?;
        if checked_out {
            let cwd = rig.trees.prepare("demo", &rig.cfg, 1, "drover/issue-1")?;
            if stopped {
                let mark = git(&cwd, &["rev-parse", "--git-path", "drover-resolve"])?;
                std::fs::write(cwd.join(mark), git(&cwd, &["rev-parse", "HEAD"])?)?;
            }
        }
        let mut other = entry(&rig.store, 2)?;
        other.stage = IssueStage::Parked;
        rig.store.queue_upsert(&other)?;
        rig.lanes.with_state(|s| s.fail_list = true)?;
        let err = rig.drive().err().ok_or_else(|| anyhow!("the pass went on"))?;
        assert!(format!("{err:#}").contains("fake lane listing failed"), "{err:#}");
        let held = entry(&rig.store, 1)?;
        assert!(
            held.workflow.lane_errors.is_empty() && held.waiting.is_none(),
            "{held:?}"
        );
        let told = rig.store.events_of_kinds("demo", &["update-failed", "drive-error"])?;
        assert_eq!(told, []);
    }
    Ok(())
}

#[test]
fn issue_360_unpushed_work_ends_the_pass_when_lanes_cannot_be_listed() -> Result<()> {
    let rig = GitRig::new("lane-error-unpushed")?;
    rig.pr()?;
    let mut reviewed = entry(&rig.store, 1)?;
    reviewed.last_verdict = Some("PASS".into());
    rig.store.queue_upsert(&reviewed)?;
    let cwd = rig.trees.prepare("demo", &rig.cfg, 1, "drover/issue-1")?;
    std::fs::write(cwd.join("d.txt"), "not pushed\n")?;
    git(&cwd, &["add", "d.txt"])?;
    git(
        &cwd,
        &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "work"],
    )?;
    rig.lanes.with_state(|s| s.fail_list = true)?;
    let err = rig.drive().err().ok_or_else(|| anyhow!("the pass went on"))?;
    assert!(format!("{err:#}").contains("fake lane listing failed"), "{err:#}");
    assert_eq!(entry(&rig.store, 1)?.lane, None);
    assert_eq!(rig.host.with_state(|s| s.merge_calls)?, 0);
    Ok(())
}

#[test]
fn issue_360_an_error_of_the_whole_repo_still_ends_the_pass() -> Result<()> {
    let rig = GitRig::new("lane-error-repo")?;
    let untouched = |why: &str| -> Result<()> {
        let err = rig.drive().err().ok_or_else(|| anyhow!("the pass went on"))?;
        assert!(format!("{err:#}").contains(why), "{err:#}");
        for issue in [1, 2] {
            let held = entry(&rig.store, issue)?;
            assert_eq!((held.stage, held.workflow.lane_errors.len()), (IssueStage::Queued, 0));
        }
        assert_eq!(errors(&rig.store)?, []);
        Ok(())
    };
    rig.lanes.with_state(|s| s.fail_list = true)?;
    untouched("fake lane listing failed")?;
    rig.lanes.with_state(|s| s.fail_list = false)?;

    rig.host.with_state(|s| s.fail_list_prs = true)?;
    untouched("")?;
    rig.host.with_state(|s| s.fail_list_prs = false)?;

    let bare = rig.trees.work_dir.join("demo/repo.git");
    drop(std::fs::remove_dir_all(&bare));
    let origin = rig.tmp.join("origin.git");
    std::fs::rename(&origin, rig.tmp.join("away.git"))?;
    untouched("")?;
    std::fs::rename(rig.tmp.join("away.git"), &origin)?;

    rig.drive()?;
    assert_eq!(entry(&rig.store, 1)?.stage, IssueStage::Impl);
    Ok(())
}
