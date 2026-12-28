use super::GatedHarness;
use crate::config::{Config, OnTimeout};
use crate::host::RepoHost;
use crate::model::{EventRecord, SelfUpdateState, SelfUpdateStatus};
use crate::self_update::staged_path;
use crate::self_update::tests::{asset, line, Fake, NEW, OLD};
use crate::service::update::Updater;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

const BUILD: &str = "build-2222222";
const NEWER: &str = "3333333333333333333333333333333333333333";
const START: i64 = 1_798_000_000;

struct Bed {
    h: GatedHarness,
    cfg: Config,
    exe: PathBuf,
    world: Fake,
}

impl Bed {
    fn new(tag: &str, on_timeout: OnTimeout) -> Result<Self> {
        let mut cfg = Config::default();
        cfg.self_update.auto = true;
        cfg.self_update.on_timeout = on_timeout;
        let h = GatedHarness::build(tag, cfg, None, Some("drive.lock"))?;
        let mut cfg = (*h.svc.read_cfg()?).clone();
        cfg.state_db.clone_from(&h.db);
        let exe = h.dir.join("drover");
        std::fs::write(&exe, line(OLD))?;
        let mut world = Fake::new();
        world.publish(BUILD, asset(), line(NEW).as_bytes(), None);
        world.finish = Some((cfg.clone(), exe.clone()));
        world.drive_lock = Some(h.dir.join("drive.lock"));
        Ok(Self { h, cfg, exe, world })
    }

    fn step(&self, after: i64) -> Duration {
        let up = Updater {
            world: &self.world,
            cfg: &self.cfg,
            exe: &self.exe,
            turn: Duration::ZERO,
        };
        self.h.svc.self_update_step(&up, START + after)
    }

    fn status(&self) -> Result<Option<SelfUpdateStatus>> {
        Ok(self.h.svc.status()?.self_update)
    }

    fn state(&self) -> Result<Option<SelfUpdateState>> {
        Ok(self.status()?.map(|s| s.state))
    }

    fn detail(&self) -> Result<String> {
        Ok(self.status()?.and_then(|s| s.detail).unwrap_or_default())
    }

    fn live(&self) -> Result<String> {
        Ok(std::fs::read_to_string(&self.exe)?)
    }

    fn events(&self) -> Result<Vec<EventRecord>> {
        let mut events = self.h.svc.recent_events(Some("drover"), 50)?;
        events.retain(|e| e.kind.starts_with("self-update-"));
        events.sort_by_key(|e| e.seq);
        Ok(events)
    }

    fn kinds(&self) -> Result<Vec<String>> {
        Ok(self.events()?.into_iter().map(|e| e.kind).collect())
    }
}

#[test]
fn a_running_check_finishes_and_counts_and_no_new_one_starts_while_an_update_waits() -> Result<()> {
    let b = Bed::new("update-wait", OnTimeout::Later)?;
    let [first, second] = b.h.ready_two_issues_for_checks()?;
    let done = b.h.start_worker()?;

    assert_eq!(b.step(0), Duration::from_secs(5));
    let status = b.status()?.context("no update in the status")?;
    assert_eq!(status.state, SelfUpdateState::Waiting);
    assert_eq!(
        (status.build.as_deref(), status.sha.as_deref()),
        (Some(BUILD), Some(NEW))
    );
    assert_eq!((status.since, status.until), (START, Some(START + 7200)));
    let running: Vec<_> = status.checks.iter().map(|c| (c.repo.as_str(), c.issue)).collect();
    assert_eq!(running, [("demo", first)]);

    let lane = b.h.host.create_issue("Third", "new work", &[])?.number;
    b.h.svc.queue_add("demo", lane, "test")?;
    for tick in 1..4 {
        b.h.svc.drive_daemon(None, "tick")?;
        b.step(tick);
    }
    assert_eq!(b.h.started(second)?, 0);
    assert!(b
        .h
        .waiting(second)?
        .contains("waiting for Drover to update to build-2222222"));
    let queue = b.h.svc.queue_list(Some("demo"), false)?;
    assert!(queue.iter().any(|q| q.issue == lane && q.lane.is_some()));
    assert_eq!((b.world.handed.get(), b.live()?), (0, line(OLD)));

    b.h.finish_worker(&done)?;
    b.h.svc.drive_daemon(None, "tick")?;
    assert_eq!(b.h.started(second)?, 0);
    assert_eq!(b.h.host.with_state(|s| s.checks.len())?, 1);
    let passed = b.h.svc.recent_events(Some("demo"), 200)?;
    assert!(passed.iter().any(|e| e.kind == "checks-pass" && e.issue == Some(first)));
    let reviewed = |l: &crate::shed::SpawnSpec| l.role == "review" && l.issue == first;
    assert!(b.h.lanes.with_state(|s| s.spawned.iter().any(reviewed))?);

    b.step(10);
    assert_eq!((b.world.handed.get(), b.world.restarts.get()), (1, 1));
    assert_eq!(b.live()?, line(NEW));
    assert_eq!(
        b.kinds()?,
        ["self-update-waiting", "self-update-started", "self-update-done"]
    );
    let events = b.events()?;
    let waited: Vec<_> = events
        .iter()
        .filter_map(|e| e.data.pointer("/checks/0/issue"))
        .collect();
    assert_eq!(waited, [&json!(first)]);
    let last = events.last().context("no event")?;
    assert_eq!(last.data, json!({"build": BUILD, "sha": NEW, "from": "build-1111111"}));
    b.step(20);
    assert_eq!(b.state()?, None);
    assert!(!staged_path(&b.exe).exists());

    b.h.daemon_tick()?;
    assert_eq!(b.h.started(second)?, 1);
    Ok(())
}

#[test]
fn a_build_that_fails_its_health_check_is_rolled_back_and_waits_for_a_newer_one() -> Result<()> {
    let mut b = Bed::new("update-rollback", OnTimeout::Later)?;
    b.world.healthy = false;
    b.step(0);
    assert_eq!((b.live()?, b.world.restarts.get()), (line(OLD), 2));
    for pass in 1..5 {
        assert_eq!(b.step(pass * 300), Duration::from_mins(5));
        assert_eq!(b.state()?, Some(SelfUpdateState::Failed));
    }
    assert_eq!((b.world.handed.get(), b.world.restarts.get()), (1, 2));
    assert_eq!(b.kinds()?, ["self-update-started", "self-update-rolled-back"]);
    assert!(b.detail()?.contains("rolled back to the old binary"));
    let issue = b.h.ready_issue_one_for_checks()?;
    b.h.daemon_tick()?;
    assert_eq!(b.h.started(issue)?, 1, "a failed update must not hold checks");

    b.world.healthy = true;
    b.world.heads.insert("drover".into(), NEWER.into());
    b.world.publish("build-3333333", asset(), line(NEWER).as_bytes(), None);
    b.step(3000);
    assert_eq!((b.world.handed.get(), b.live()?), (2, line(NEWER)));
    Ok(())
}

#[test]
fn an_update_nobody_finished_is_reported_and_not_tried_again() -> Result<()> {
    for (tag, no_helper, said) in [
        ("update-lost", false, "the update did not finish"),
        ("update-no-helper", true, "systemd-run: not found"),
    ] {
        let mut b = Bed::new(tag, OnTimeout::Later)?;
        (b.world.finish, b.world.no_helper) = (None, no_helper);
        b.step(0);
        for pass in 1..4 {
            b.step(pass * 300);
        }
        assert_eq!(b.world.handed.get(), 1);
        assert_eq!(b.kinds()?, ["self-update-started", "self-update-failed"]);
        assert_eq!(b.state()?, Some(SelfUpdateState::Failed));
        assert_eq!(b.detail()?, said);
    }
    Ok(())
}

#[test]
fn a_wait_that_takes_too_long_lets_checks_start_again_and_comes_back_later() -> Result<()> {
    let b = Bed::new("update-later", OnTimeout::Later)?;
    let [_, second] = b.h.ready_two_issues_for_checks()?;
    let done = b.h.start_worker()?;
    b.step(0);
    b.step(7199);
    assert_eq!(b.state()?, Some(SelfUpdateState::Waiting));
    assert_eq!(b.step(7200), Duration::from_mins(5));
    let status = b.status()?.context("no update in the status")?;
    assert_eq!(status.state, SelfUpdateState::Deferred);
    assert_eq!((status.until, status.checks.len()), (Some(START + 10_800), 0));
    let events = b.events()?;
    let deferred = events.last().context("no event")?;
    assert_eq!(deferred.kind, "self-update-deferred");
    assert_eq!(deferred.data.get("waited_secs"), Some(&json!(7200)));
    b.h.finish_worker(&done)?;
    b.h.daemon_tick()?;
    assert_eq!(b.h.started(second)?, 1);
    assert_eq!(b.step(10_790), Duration::from_secs(10));
    assert_eq!(b.world.handed.get(), 0);
    b.step(10_800);
    assert_eq!((b.world.handed.get(), b.live()?), (1, line(NEW)));
    Ok(())
}

#[test]
fn a_wait_that_takes_too_long_can_restart_anyway() -> Result<()> {
    let b = Bed::new("update-restart", OnTimeout::Restart)?;
    let issue = b.h.ready_issue_one_for_checks()?;
    let done = b.h.start_worker()?;
    b.step(0);
    assert_eq!(b.world.handed.get(), 0);
    b.step(7200);
    assert_eq!((b.world.handed.get(), b.live()?), (1, line(NEW)));
    let events = b.events()?;
    let started = events.iter().find(|e| e.kind == "self-update-started");
    let cut = started.and_then(|e| e.data.pointer("/cut_off/0/issue"));
    assert_eq!(cut, Some(&json!(issue)));
    b.h.finish_worker(&done)
}

#[test]
fn an_older_build_a_foreign_server_or_an_unpublished_build_changes_nothing() -> Result<()> {
    let mut b = Bed::new("update-refused", OnTimeout::Later)?;
    b.world.newer = false;
    b.step(0);
    assert_eq!(b.state()?, Some(SelfUpdateState::Blocked));
    assert!(b.detail()?.contains("so it is not newer"), "{}", b.detail()?);
    let since = b.status()?.map(|s| s.since);
    b.step(300);
    assert_eq!(b.status()?.map(|s| s.since), since);

    (b.world.newer, b.world.serves) = (true, false);
    b.step(600);
    assert!(b.detail()?.contains("does not run this server"), "{}", b.detail()?);

    b.world.serves = true;
    b.world.heads.insert("drover".into(), NEWER.into());
    b.step(900);
    assert_eq!(b.state()?, None);

    std::fs::write(&b.exe, "drover 0.1.0 (unknown)\n")?;
    b.step(1200);
    assert!(b.detail()?.contains("names no commit"), "{}", b.detail()?);
    assert_eq!((b.world.handed.get(), b.kinds()?.len()), (0, 0));
    assert!(!staged_path(&b.exe).exists());
    Ok(())
}

#[test]
fn a_running_drive_or_another_update_is_waited_for() -> Result<()> {
    let b = Bed::new("update-drive", OnTimeout::Later)?;
    let other = crate::self_update::alone(&b.cfg)?;
    b.step(0);
    assert!(b.detail()?.contains("another self-update is running"));
    assert_eq!((b.world.handed.get(), b.kinds()?.len()), (0, 0));
    drop(other);

    let drive = crate::lockfile::try_acquire(&b.h.dir.join("drive.lock"))?.context("lock taken")?;
    b.step(300);
    assert_eq!(b.state()?, Some(SelfUpdateState::Waiting));
    assert_eq!(b.detail()?, "waiting for the current drive");
    assert_eq!((b.world.handed.get(), b.kinds()?.len()), (0, 0));
    drop(drive);
    b.step(305);
    assert_eq!((b.world.handed.get(), b.live()?), (1, line(NEW)));
    assert!(!b.world.drive_free.get(), "a drive could start during the restart");
    Ok(())
}

#[test]
fn without_the_setting_only_an_unsettled_leftover_holds_checks_and_the_status_has_no_new_field() -> Result<()> {
    let h = GatedHarness::new("update-off", Config::default(), None)?;
    assert!(!h.svc.read_cfg()?.self_update.auto);
    let [first, second] = h.ready_two_issues_for_checks()?;
    let left = "work/demo/repo.git/worktrees/i/drover-checks/2-0-gone/record";
    std::fs::create_dir_all(h.dir.join(left))?;
    h.daemon_tick()?;
    assert!(h.started(first)? == 0 && h.waiting(first)?.contains("nothing of an earlier check is left"));
    std::fs::remove_dir(h.dir.join(left))?;
    h.daemon_tick()?;
    h.daemon_tick()?;
    assert_eq!((h.started(first)?, h.started(second)?), (1, 1));
    let status: Value = serde_json::from_slice(&h.svc.status_json()?)?;
    assert!(status.get("queue_items").is_some() && status.get("self_update").is_none());
    assert_eq!(h.gate.calls.load(Ordering::SeqCst), 2);
    Ok(())
}
