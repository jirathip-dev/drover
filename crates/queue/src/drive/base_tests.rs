use super::checks::repeat::tests::Rig;
use super::checks::{is_errored, Check, Held, Ran, Watch, RUNNING};
use crate::check_runner::Runner;
use crate::config::runners::{RunnerConfig, RunnerName};
use crate::config::RepoConfig;
use crate::db::{Store, StoreAccess};
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{CheckState, IssueStage, QueueEntry};
use crate::needs::{self, Need};
use crate::process::running::Unsettled;
use crate::scratch::ScratchDir;
use crate::shed::FakeLaneRunner;
use crate::test_support::{drive_demo, sample_entry};
use crate::worktree::manager::WorktreeManager;
use crate::worktree::{BaseMissing, Bounds};
use anyhow::{anyhow, bail, Context, Result};
use drover_checks::test_support::git;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const BASE: &str = "refs/remotes/origin/staging";

pub(in crate::drive) fn without_base() -> Result<(Rig, PathBuf)> {
    let rig = Rig::new(&[])?;
    let origin = rig.cwd.with_file_name("origin.git");
    let at = origin.display().to_string();
    git(&rig.cwd, &["clone", "-q", "--bare", ".", &at])?;
    git(&rig.cwd, &["remote", "add", "origin", &at])?;
    git(&rig.cwd, &["update-ref", "-d", BASE])?;
    Ok((rig, origin))
}

fn check(rig: &Rig, name: RunnerName) -> Result<Check> {
    let mut entry = sample_entry(1, IssueStage::Checking);
    (entry.pr_number, entry.waiting) = (Some(10), Some(RUNNING.into()));
    entry.head_sha = Some(rig.head.clone());
    rig.store.queue_upsert(&entry)?;
    let settings = RunnerConfig {
        bin: Some(rig.cwd.with_file_name("runners")),
        timeout_secs: Some(600),
        ..RunnerConfig::default()
    };
    Ok(Check {
        entry,
        pr: 10,
        head: rig.head.clone(),
        branch: "drover/issue-1".into(),
        cwd: rig.cwd.clone(),
        body: "Fixes #1".into(),
        refused: Vec::new(),
        command: rig.command(),
        overflow: false,
        retry: false,
        runner: Runner { name, settings },
    })
}

fn run(rig: &Rig, check: &Check) -> Result<Ran> {
    let watch = Watch {
        slot: None,
        stop: &|| false,
        outdated: None,
    };
    let store = StoreAccess::Direct(&rig.store);
    check.run(&rig.cfg, store, &rig.trees, "test", Duration::ZERO, &watch)
}

fn why(ran: &Ran) -> &str {
    match ran {
        Ran::Held(Held::NotRun(why)) => why,
        _ => "no skip",
    }
}

fn saved(rig: &Rig) -> Result<QueueEntry> {
    rig.store.queue_get("demo", 1)?.context("no entry")
}

#[test]
fn issue_439_a_check_brings_a_missing_base_back_and_runs() -> Result<()> {
    for name in [RunnerName::Local, RunnerName::Runners] {
        let (rig, _) = without_base()?;
        assert!(matches!(run(&rig, &check(&rig, name)?)?, Ran::Done(_)), "{name:?}");
        assert_eq!(
            git(&rig.cwd, &["rev-parse", BASE])?,
            git(&rig.cwd, &["rev-parse", "staging"])?
        );
        assert!(!rig.log()?.is_empty(), "{name:?}");
    }
    Ok(())
}

#[test]
fn issue_439_a_check_without_a_base_is_an_error_and_no_failed_head() -> Result<()> {
    for name in [RunnerName::Local, RunnerName::Runners] {
        let (rig, origin) = without_base()?;
        std::fs::remove_dir_all(origin)?;
        let check = check(&rig, name)?;
        let err = run(&rig, &check).err().ok_or_else(|| anyhow!("{name:?}: a verdict"))?;
        assert!(format!("{err:#}").contains("`origin/staging` is missing"), "{err:#}");
        assert!(rig.log().is_err(), "{name:?}: a gate ran");
        let store = StoreAccess::Direct(&rig.store);
        assert!(check.marker().record_error(store, &format!("{err:#}"))?);
        let entry = saved(&rig)?;
        assert!(is_errored(&entry), "{:?}", entry.waiting);
        assert_eq!((entry.failed_heads.len(), entry.round), (0, 0));
    }
    Ok(())
}

fn lose_the_base_during(rig: &Rig, name: RunnerName) -> Result<String> {
    let lose = format!("git -C '{}' update-ref -d {BASE}", rig.cwd.display());
    if name == RunnerName::Local {
        return Ok(format!("{} && {lose}", rig.command()));
    }
    let runners = rig.cwd.with_file_name("runners");
    let script = std::fs::read_to_string(&runners)?;
    std::fs::write(&runners, script.replace("code=$?", &format!("code=$?\n{lose}")))?;
    Ok(rig.command())
}

#[test]
fn issue_439_a_base_lost_during_the_command_comes_back_for_the_ratchet_part_or_is_an_error() -> Result<()> {
    for name in [RunnerName::Local, RunnerName::Runners] {
        let (rig, origin) = without_base()?;
        let command = lose_the_base_during(&rig, name)?;
        assert_eq!(rig.check(name, command.clone())?, CheckState::Pass, "{name:?}");
        git(&rig.cwd, &["rev-parse", "--verify", BASE])?;

        std::fs::remove_dir_all(origin)?;
        let runs = rig.log()?.len();
        let err = rig.check(name, command).err();
        let err = err.ok_or_else(|| anyhow!("{name:?}: a verdict"))?;
        assert!(format!("{err:#}").contains("`origin/staging` is missing"), "{err:#}");
        assert!(rig.log()?.len() > runs, "{name:?}: the command did not run");
        assert!(rig.events("checks-fail")?.is_empty(), "{name:?}");
    }
    Ok(())
}

#[test]
fn issue_439_a_slow_fetch_of_the_base_ends_at_the_runners_limit_and_skips_no_runner() -> Result<()> {
    for name in [RunnerName::Local, RunnerName::Runners] {
        let (rig, _) = without_base()?;
        git(
            &rig.cwd,
            &["config", "remote.origin.uploadpack", "sleep 60; git-upload-pack"],
        )?;
        let mut check = check(&rig, name)?;
        check.runner.settings.timeout_secs = Some(1);
        let err = run(&rig, &check).err().with_context(|| format!("{name:?}: a skip"))?;
        assert!(err.is::<BaseMissing>(), "{name:?}: {err:#}");
        assert!(format!("{err:#}").contains("was not confirmed"), "{name:?}: {err:#}");
        assert!(rig.log().is_err(), "{name:?}: a gate ran");
        errored_without_blame(&rig, &check, &err)?;
    }
    Ok(())
}

#[test]
fn issue_439_a_base_lost_during_hygiene_is_back_before_anything_is_sent() -> Result<()> {
    let (rig, origin) = without_base()?;
    let gatekeeper = rig.cwd.join(needs::path(Need::GatekeeperRun));
    let script = std::fs::read_to_string(&gatekeeper)?;
    let lose = format!("[ \"$only\" != core/hygiene ] || git update-ref -d {BASE}\nexit \"$code\"");
    std::fs::write(&gatekeeper, script.replace("exit \"$code\"", &lose))?;
    git(
        &rig.cwd,
        &["update-index", "--assume-unchanged", needs::path(Need::GatekeeperRun)],
    )?;
    let sent = run(&rig, &check(&rig, RunnerName::Runners)?)?;
    assert!(matches!(sent, Ran::Done(_)), "{}", why(&sent));
    assert_eq!(rig.log()?, ["here core/hygiene", "boat all"]);

    std::fs::remove_dir_all(origin)?;
    let err = run(&rig, &check(&rig, RunnerName::Runners)?).err().context("a skip")?;
    assert!(err.is::<BaseMissing>(), "{err:#}");
    assert_eq!(rig.log()?.last().map(String::as_str), Some("here core/hygiene"));
    Ok(())
}

#[test]
fn issue_439_a_base_lost_while_planning_with_no_host_does_not_skip_the_runner() -> Result<()> {
    let (rig, origin) = without_base()?;
    std::fs::remove_dir_all(origin)?;
    git(&rig.cwd, &["update-ref", BASE, "staging"])?;
    rig.break_the_plan(&format!("git update-ref -d {BASE}"))?;
    let check = check(&rig, RunnerName::Runners)?;
    let err = run(&rig, &check).err().context("a skip")?;
    assert!(err.is::<BaseMissing>(), "{err:#}");
    assert!(rig.log().is_err(), "a gate ran");
    errored_without_blame(&rig, &check, &err)
}

#[test]
fn a_remote_check_that_can_not_be_written_down_here_skips_no_runner() -> Result<()> {
    let rig = Rig::new(&[])?;
    std::fs::write(rig.cwd.join(".git/drover-checks"), "")?;
    let check = check(&rig, RunnerName::Runners)?;
    let err = run(&rig, &check).err().context("a skip")?;
    assert!(err.is::<Unsettled>(), "{err:#}");
    assert!(rig.log().is_err(), "a gate ran");
    errored_without_blame(&rig, &check, &err)
}

fn errored_without_blame(rig: &Rig, check: &Check, err: &anyhow::Error) -> Result<()> {
    let store = StoreAccess::Direct(&rig.store);
    assert!(check.marker().record_error(store, &format!("{err:#}"))?);
    let entry = saved(rig)?;
    assert!(is_errored(&entry), "{:?}", entry.waiting);
    assert!(entry.workflow.runner_skips.is_empty() && entry.failed_heads.is_empty());
    Ok(())
}

struct NoBase {
    dir: ScratchDir,
    ran: Mutex<Vec<String>>,
}

impl WorktreeManager for NoBase {
    fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<PathBuf> {
        Ok(self.dir.to_path_buf())
    }
    fn issue_worktree(&self, _: &str, _: &RepoConfig, _: u64) -> Option<PathBuf> {
        Some(self.dir.to_path_buf())
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        Ok(self.dir.to_path_buf())
    }
    fn run_checks(&self, _: &Path, command: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        self.ran.lock().map_err(|_| anyhow!("poisoned"))?.push(command.into());
        Ok((true, String::new()))
    }
    fn confirm_base(&self, _: &RepoConfig, _: &Path, _: &Bounds<'_>) -> Result<()> {
        bail!("no base")
    }
}

#[test]
fn issue_439_a_missing_base_is_an_error_for_the_body_gate_and_starts_no_fix() -> Result<()> {
    let tree = NoBase {
        dir: ScratchDir::new("no-base")?,
        ran: Mutex::default(),
    };
    for need in [Need::GatekeeperConfig, Need::GatekeeperRun] {
        let path = tree.dir.join(needs::path(need));
        std::fs::create_dir_all(path.with_file_name(""))?;
        std::fs::write(path, "packs = [\"core\"]\n")?;
    }
    let host = FakeHost::new();
    let issue = host.create_issue("Widget", "body", &[])?.number;
    let pr = host.create_pr("Widget", "Fixes #1", "drover/issue-1", "staging")?;
    let store = Store::open_memory()?;
    let mut entry = sample_entry(issue, IssueStage::Checking);
    entry.pr_number = Some(pr.number);
    store.queue_upsert(&entry)?;
    let cfg = RepoConfig {
        check_cmd: Some("just check".into()),
        ..RepoConfig::default()
    };
    let err = drive_demo(&cfg, &store, &host, &FakeLaneRunner::new(), &tree).err();
    assert!(err.is_some_and(|err| format!("{err:#}").contains("no base")));
    let events = store.recent_events(Some("demo"), 100)?;
    let count = |kind: &str| events.iter().filter(|e| e.kind == kind).count();
    let seen = ["pr-body-gate-error", "pr-body-gate-fail", "checks-fail", "spawn-fix"].map(count);
    assert_eq!(seen, [1, 0, 0, 0]);
    assert!(tree.ran.lock().map_err(|_| anyhow!("poisoned"))?.is_empty());
    Ok(())
}
