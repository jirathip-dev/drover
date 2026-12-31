use crate::config::{Config, ProviderKind, RepoConfig, ScheduledJobConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{AccountInfo, IssueStage, QueueEntry};
use crate::service::DroverService;
use crate::tests::liveness::acct;
use crate::tests::{acted, finish, DummyWorktree};
use crate::waiting::WaitKind;
use anyhow::{anyhow, Result};
use drover_lanes::test_support::ShedWithLimits;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

const END: u64 = 4_102_444_800;

struct Rig {
    svc: DroverService,
    host: FakeHost,
    shed: Arc<ShedWithLimits>,
}

fn limited(name: &str) -> AccountInfo {
    AccountInfo {
        limited_until: Some(END),
        ..acct(name, "at_limit")
    }
}

fn free(name: &str) -> AccountInfo {
    acct(name, "signed_in")
}

impl Rig {
    fn new(listed: Vec<AccountInfo>, repo: RepoConfig) -> Result<Self> {
        let host = FakeHost::new();
        let shed = Arc::new(ShedWithLimits::default());
        let demo = RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            check_cmd: Some("cargo test".into()),
            ..repo
        };
        let cfg = Config {
            repo: BTreeMap::from([("demo".to_string(), demo)]),
            default_account: Some("alice".into()),
            accounts: vec!["alice".into(), "bob".into(), "work".into()],
            ..Config::default()
        };
        let worktrees = Arc::new(DummyWorktree { checks_ok: true });
        let svc = crate::tests::service_on(cfg, Store::open_memory()?, shed.clone(), worktrees, &host);
        svc.with_store(|s| s.set_active_account("claude", "work"))?;
        let rig = Self { svc, host, shed };
        rig.list(listed)?;
        Ok(rig)
    }

    fn list(&self, accounts: Vec<AccountInfo>) -> Result<()> {
        self.shed
            .inner
            .with_state(|s| s.accounts.insert("claude".into(), accounts))?;
        Ok(())
    }

    fn tick(&self) -> Result<Vec<crate::drive::DriveReport>> {
        self.svc.drive_now(Some("demo"), "test")
    }

    fn started_on(&self) -> Result<Vec<String>> {
        self.shed
            .inner
            .with_state(|s| s.spawned.iter().filter_map(|sp| sp.account.clone()).collect())
    }

    fn count(&self, kind: &str) -> Result<usize> {
        let events = self.svc.recent_events(Some("demo"), 200)?;
        Ok(events.iter().filter(|e| e.kind == kind).count())
    }

    fn entry(&self, issue: u64) -> Result<QueueEntry> {
        self.svc
            .with_store(|s| s.queue_get("demo", issue))?
            .ok_or_else(|| anyhow!("entry gone"))
    }

    fn assert_waits(&self, issue: u64) -> Result<()> {
        let rows = self.svc.waiting(Some("demo"))?;
        let row = rows
            .iter()
            .find(|r| r.issue == issue)
            .ok_or_else(|| anyhow!("#{issue} has no waiting row"))?;
        assert_eq!(row.kind, WaitKind::Other, "{row:?}");
        assert!(
            row.why
                .starts_with("no account has room for claude lanes: the first limit ends 2100-01-01"),
            "{row:?}"
        );
        assert_eq!(self.count("drive-error")?, 0);
        Ok(())
    }
}

#[test]
fn a_new_lane_skips_an_active_account_that_is_at_its_limit() -> Result<()> {
    let rig = Rig::new(vec![limited("work"), free("alice"), free("bob")], RepoConfig::default())?;
    crate::tests::queued(&rig.svc, &rig.host, "Fresh", "AC: done")?;
    assert!(acted(&rig.tick()?, "spawned impl lane"));
    assert_eq!(rig.started_on()?, ["alice"]);
    assert_eq!(rig.count("account-rotated")?, 1);
    let status = rig.svc.status()?;
    let active = status.accounts.iter().find(|a| a.provider == "claude");
    assert_eq!(active.and_then(|a| a.active.as_deref()), Some("alice"));
    Ok(())
}

#[test]
fn no_lane_starts_while_every_account_is_at_its_limit() -> Result<()> {
    let rig = Rig::new(
        vec![limited("work"), limited("alice"), limited("bob")],
        RepoConfig::default(),
    )?;
    crate::tests::queued(&rig.svc, &rig.host, "First", "AC: done")?;
    crate::tests::queued(&rig.svc, &rig.host, "Second", "AC: done")?;
    rig.tick()?;
    let held = rig.entry(1)?;
    for _ in 0..3 {
        rig.tick()?;
    }
    assert_eq!(rig.started_on()?, Vec::<String>::new());
    assert_eq!(rig.entry(1)?, held, "a wait that goes on is not written again");
    assert_eq!(held.stage, IssueStage::Queued);
    rig.assert_waits(1)?;
    assert_eq!(rig.count("account-rotated")?, 0);

    rig.list(vec![limited("work"), limited("alice"), free("bob")])?;
    assert!(acted(&rig.tick()?, "spawned impl lane"));
    assert_eq!(rig.started_on()?.first().map(String::as_str), Some("bob"));
    assert_eq!(rig.entry(1)?.waiting, None);
    Ok(())
}

#[test]
fn a_lane_starts_on_the_active_account_when_shed_cannot_list_accounts() -> Result<()> {
    let rig = Rig::new(vec![limited("work"), free("bob")], RepoConfig::default())?;
    rig.shed.list_fails.store(true, Ordering::Relaxed);
    crate::tests::queued(&rig.svc, &rig.host, "Fresh", "AC: done")?;
    rig.tick()?;
    assert_eq!(rig.started_on()?, ["work"]);
    assert_eq!(rig.count("account-rotated")?, 0);
    Ok(())
}

#[test]
fn a_start_that_shed_refuses_after_all_rotates_or_waits_without_an_error() -> Result<()> {
    let listed = || ["work", "alice", "bob"].map(free).to_vec();
    let rig = Rig::new(listed(), RepoConfig::default())?;
    rig.shed.refuse(&["work", "alice"]);
    crate::tests::queued(&rig.svc, &rig.host, "Fresh", "AC: done")?;
    rig.tick()?;
    assert_eq!(rig.started_on()?, ["bob"]);
    assert_eq!(rig.count("drive-error")?, 0);

    let rig = Rig::new(listed(), RepoConfig::default())?;
    rig.shed.refuse(&["work", "alice", "bob"]);
    crate::tests::queued(&rig.svc, &rig.host, "Fresh", "AC: done")?;
    rig.tick()?;
    let held = rig.entry(1)?;
    assert_eq!((held.stage, held.lane), (IssueStage::Queued, None));
    let why = held.waiting.unwrap_or_default();
    assert!(why.starts_with("no account has room for claude lanes"), "{why}");
    assert_eq!(rig.count("drive-error")?, 0);
    Ok(())
}

#[test]
fn review_and_fix_lanes_of_an_open_pr_wait_for_room_too() -> Result<()> {
    let rig = Rig::new(vec![limited("work"), limited("alice")], RepoConfig::default())?;
    crate::tests::queued(&rig.svc, &rig.host, "Has a PR", "AC: done")?;
    rig.host
        .create_pr("Has a PR", "Fixes #1", "drover/issue-1", "staging")?;
    for _ in 0..3 {
        rig.tick()?;
    }
    assert_eq!(rig.started_on()?, Vec::<String>::new());
    rig.assert_waits(1)?;

    rig.list(vec![free("work")])?;
    assert!(acted(&rig.tick()?, "spawned review"));
    finish(&rig.shed.inner, "drv-demo-1-review", "1. Broken.\nVERDICT: FAIL")?;
    rig.list(vec![limited("work"), limited("alice")])?;
    for _ in 0..3 {
        rig.tick()?;
    }
    assert_eq!(rig.started_on()?.len(), 1, "no fix lane");
    let held = rig.entry(1)?;
    rig.tick()?;
    assert_eq!(rig.entry(1)?, held, "a wait that goes on is not written again");
    rig.assert_waits(1)?;

    rig.list(vec![limited("work"), free("alice")])?;
    let fixed = rig.tick()?;
    assert!(
        acted(&fixed, "spawned fix round 1"),
        "{fixed:?} {:?} {:?}",
        rig.started_on()?,
        rig.entry(1)?
    );
    assert_eq!(rig.started_on()?.last().map(String::as_str), Some("alice"));
    Ok(())
}

#[test]
fn a_rebase_lane_waits_for_room_and_the_failed_merge_is_told_once() -> Result<()> {
    let rig = Rig::new(vec![free("work")], RepoConfig::default())?;
    crate::tests::queued(&rig.svc, &rig.host, "Has a PR", "AC: done")?;
    rig.host
        .create_pr("Has a PR", "Fixes #1", "drover/issue-1", "staging")?;
    for _ in 0..2 {
        rig.tick()?;
    }
    finish(&rig.shed.inner, "drv-demo-1-review", "VERDICT: PASS")?;
    rig.host.with_state(|s| s.fail_merge = Some("merge conflict".into()))?;
    rig.list(vec![limited("work"), limited("bob")])?;
    for _ in 0..4 {
        rig.tick()?;
    }
    assert_eq!(rig.count("merge-failed")?, 1);
    rig.assert_waits(1)?;
    rig.list(vec![limited("work"), free("bob")])?;
    for _ in 0..2 {
        rig.tick()?;
    }
    let last = rig.shed.inner.with_state(|s| s.spawned.last().cloned())?;
    let last = last.ok_or_else(|| anyhow!("no lane"))?;
    assert_eq!((last.role.as_str(), last.account.as_deref()), ("fix", Some("bob")));
    Ok(())
}

fn job_repo() -> RepoConfig {
    let job = ScheduledJobConfig {
        kind: "triage".into(),
        prompt: Some("Triage the backlog.".into()),
        ..ScheduledJobConfig::default()
    };
    RepoConfig {
        job: BTreeMap::from([("triage".to_string(), job)]),
        ..RepoConfig::default()
    }
}

#[test]
fn a_job_lane_skips_an_account_at_its_limit() -> Result<()> {
    let rig = Rig::new(vec![limited("work"), free("bob")], job_repo())?;
    let reports = rig.svc.run_due_jobs(false, Some("demo"), "test")?;
    assert!(reports.iter().any(|r| r.status == "spawned"), "{reports:?}");
    assert_eq!(rig.started_on()?, ["bob"]);
    assert_eq!(rig.count("account-rotated")?, 1);
    Ok(())
}

#[test]
fn a_job_without_an_account_waits_and_stays_due() -> Result<()> {
    for refused in [false, true] {
        let full = vec![limited("work"), limited("bob")];
        let listed = if refused { vec![free("work"), free("bob")] } else { full };
        let rig = Rig::new(listed, job_repo())?;
        rig.shed.refuse(&["work", "bob"]);
        for _ in 0..2 {
            let reports = rig.svc.run_due_jobs(false, Some("demo"), "test")?;
            let waits =
                |r: &crate::ops::JobRunReport| r.status == "deferred" && r.detail.contains("no account has room");
            assert!(reports.iter().any(waits), "{reports:?}");
        }
        assert_eq!(rig.count("job-triage")?, 0);
        rig.shed.refuse(&[]);
        rig.list(vec![free("work")])?;
        let reports = rig.svc.run_due_jobs(false, Some("demo"), "test")?;
        assert!(reports.iter().any(|r| r.status == "spawned"), "{reports:?}");
    }
    Ok(())
}
