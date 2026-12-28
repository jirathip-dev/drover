use crate::check_runner::Offers;
use crate::config::runners::{RunnerConfig, RunnerName};
use crate::config::{Config, RepoConfig};
use crate::db::Store;
use crate::disk::old_copies::OldCopies;
use crate::drive::{drive_repo_with_context, DriveTurn, Fleet, LaneAccounts, StoreAccess};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{CheckState, IssueStage};
use crate::needs::{self, Need};
use crate::scratch::ScratchDir;
use crate::shed::{FakeLaneRunner, LaneRunner};
use crate::test_support::{drive_demo, green_pr, sample_entry};
use crate::worktree::manager::WorktreeManager;
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

#[derive(Default)]
struct Tree {
    log: Mutex<Vec<String>>,
    gated: Option<ScratchDir>,
}

impl Tree {
    fn note(&self, what: String) {
        self.log.lock().unwrap_or_else(PoisonError::into_inner).push(what);
    }

    fn seen(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl WorktreeManager for Tree {
    fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<PathBuf> {
        Ok(self
            .gated
            .as_ref()
            .map_or_else(std::env::temp_dir, |dir| dir.to_path_buf()))
    }
    fn run_checks(&self, cwd: &Path, cmd: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        if cmd.contains("--gate") {
            self.note("body gate".into());
            let report = r#"{"jobs":[{"gates":[{"id":"core/pr-body","outcome":{"failed":{"exit":1}}}]}]}"#;
            std::fs::write(cwd.join("target/gatekeeper/report.json"), report)?;
            return Ok((false, "PR_BODY".into()));
        }
        self.note("check".into());
        Ok((true, String::new()))
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        Ok(std::env::temp_dir())
    }
    fn clear_old_copies(&self, repo: &str, issue: u64, lanes: &dyn LaneRunner) -> Option<OldCopies> {
        let running = lanes.list_lanes(None).map_or(0, |lanes| lanes.len());
        self.note(format!("clear {repo}#{issue} beside {running} lanes"));
        Some(OldCopies {
            copies: 3,
            profiles: vec!["demo/issue-7/target/debug".into()],
            bytes: 4096,
        })
    }
}

#[test]
fn old_copies_go_before_a_check_or_a_lane_starts_and_the_freed_space_is_recorded() -> Result<()> {
    let (store, host) = (Store::open_memory()?, FakeHost::new());
    let (lanes, tree) = (FakeLaneRunner::new(), Tree::default());
    let cfg = RepoConfig {
        check_cmd: Some("gate".into()),
        ..RepoConfig::default()
    };
    let cleared = || -> Result<usize> {
        let events = store.list_events(Some("demo"), None, &["disk-reclaimed".into()], 9)?;
        for event in &events {
            assert_eq!(event.issue, Some(7));
            assert_eq!(
                (&event.data["bytes"], &event.data["old_copies"]),
                (&4096.into(), &3.into())
            );
        }
        Ok(events.len())
    };
    for n in 1..=7 {
        host.create_issue(&format!("Change {n}"), "", &[])?;
    }
    store.queue_upsert(&sample_entry(7, IssueStage::Queued))?;

    drive_demo(&cfg, &store, &host, &lanes, &tree)?;
    assert_eq!(tree.seen(), ["clear demo#7 beside 0 lanes"]);
    assert_eq!((lanes.list_lanes(None)?.len(), cleared()?), (1, 1));

    drive_demo(&cfg, &store, &host, &lanes, &tree)?;
    assert_eq!(
        (tree.seen().len(), cleared()?),
        (0, 1),
        "a lane that runs is left alone"
    );

    let head = "a".repeat(40);
    lanes.close_lane("drv-demo-7-impl")?;
    host.with_state(|s| {
        s.checks.insert(head.clone(), CheckState::None);
        s.prs.insert(70, green_pr(&head));
    })?;
    let mut entry = sample_entry(7, IssueStage::Checking);
    entry.pr_number = Some(70);
    entry.head_sha = Some(head);
    store.queue_upsert(&entry)?;
    drive_demo(&cfg, &store, &host, &lanes, &tree)?;
    assert_eq!(tree.seen(), ["clear demo#7 beside 0 lanes", "check"]);
    assert_eq!(cleared()?, 2);
    Ok(())
}

fn gated_tree() -> Result<Tree> {
    let dir = ScratchDir::new("old-copies-body")?;
    for sub in ["target/gatekeeper", ".drover", ".gatekeeper"] {
        std::fs::create_dir_all(dir.join(sub))?;
    }
    std::fs::write(dir.join(needs::path(Need::GatekeeperConfig)), "packs = [\"core\"]\n")?;
    Ok(Tree {
        gated: Some(dir),
        ..Tree::default()
    })
}

fn turn_on(runner: RunnerName, cfg: &RepoConfig) -> DriveTurn {
    let settings = RunnerConfig {
        enabled: true,
        repos: vec!["demo".into()],
        ..RunnerConfig::default()
    };
    let machines = Config {
        check_runner: BTreeMap::from([(runner, settings)]),
        ..Config::default()
    };
    DriveTurn {
        offers: Offers::new(&machines, "demo", cfg, &[]),
        ..DriveTurn::default()
    }
}

#[test]
fn bug_462_a_body_lane_starts_after_the_cleanup_also_when_the_check_runs_elsewhere() -> Result<()> {
    for runner in [RunnerName::Runners, RunnerName::Local] {
        let (store, host, lanes) = (Store::open_memory()?, FakeHost::new(), FakeLaneRunner::new());
        let (tree, head) = (gated_tree()?, "a".repeat(40));
        let cfg = RepoConfig {
            check_cmd: Some(needs::gatekeeper_check_cmd()),
            check_runners: vec![runner],
            ..RepoConfig::default()
        };
        for n in 1..=7 {
            host.create_issue(&format!("Change {n}"), "", &[])?;
        }
        host.with_state(|s| {
            s.checks.insert(head.clone(), CheckState::None);
            s.prs.insert(70, green_pr(&head));
        })?;
        let mut entry = sample_entry(7, IssueStage::Checking);
        (entry.pr_number, entry.head_sha) = (Some(70), Some(head));
        store.queue_upsert(&entry)?;
        let mut turn = turn_on(runner, &cfg);
        for _ in 0..2 {
            drive_repo_with_context(
                "demo",
                &cfg,
                StoreAccess::Direct(&store),
                &host,
                &lanes,
                &tree,
                "daemon",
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
        }
        let mut seen = tree.seen();
        seen.sort();
        assert_eq!(seen, ["body gate", "clear demo#7 beside 0 lanes"], "{runner:?}");
        assert_eq!(lanes.list_lanes(None)?.len(), 1, "{runner:?}");
    }
    Ok(())
}
