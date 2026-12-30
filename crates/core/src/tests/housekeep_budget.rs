use super::housekeep::{budget_service, disk_fixture, fake_now, managed_worktree, set_mtime, set_tree_mtime, sh_git};
use super::DummyWorktree;
use crate::config::Config;
use crate::db::Store;
use crate::disk::evict::{sweep_leftovers, Candidate, Eviction, Trash, Verdict};
use crate::disk::usage::dir_size_bytes;
use crate::host::fake::FakeHost;
use crate::lockfile::{self, LockGuard};
use crate::ops::StopReason;
use crate::scratch::ScratchDir;
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const MIB: u64 = 1 << 20;

fn fixture(tmp: &Path, issues: u64) -> Result<(Config, Store, Vec<PathBuf>)> {
    let mut cfg = disk_fixture(tmp);
    cfg.min_free_disk_gb = Some(0);
    let store = Store::open_memory()?;
    let mut checkouts = Vec::new();
    for n in 1..=issues {
        let wt = managed_worktree(&cfg.work_dir, "demo", &format!("issue-{n}"))?;
        std::fs::create_dir_all(wt.join("target"))?;
        std::fs::write(wt.join("target/payload"), vec![0_u8; 1 << 20])?;
        set_mtime(&wt, fake_now() + Duration::from_secs(n))?;
        store.queue_add("demo", n, None, None, "test")?;
        checkouts.push(wt);
    }
    Ok((cfg, store, checkouts))
}

fn last_event(svc: &DroverService) -> Result<serde_json::Value> {
    let events = svc.list_events(Some("drover"), None, &["housekeep".into()], 1)?;
    Ok(events
        .first()
        .ok_or_else(|| anyhow!("no housekeep event"))?
        .data
        .clone())
}

fn occupy(path: &Path) -> Result<Option<LockGuard>> {
    lockfile::try_acquire(path)
}

#[test]
fn a_contended_pass_waits_afresh_each_turn_until_the_budget_is_met() -> Result<()> {
    let tmp = ScratchDir::new("budget-contended")?;
    let (mut cfg, store, checkouts) = fixture(&tmp, 6)?;
    cfg.drive_lock_wait_ms = 0;
    let budget = dir_size_bytes(&cfg.work_dir) - 9 * MIB / 2;
    let lock = tmp.join("drive.lock");
    let svc = budget_service(cfg, store).with_drive_lock_for_test(lock.clone());
    let holder = RefCell::new(None);
    let turns = RefCell::new(Vec::new());
    let report = svc.housekeep_with_lock_wait_for_test(
        budget,
        |file, wait| {
            if holder.borrow().is_some() {
                assert!(lockfile::try_once(file)?.is_none(), "another holder has the lock");
                turns.borrow_mut().push(wait);
                holder.take();
            }
            lockfile::lock_within(file, wait)
        },
        &mut |_| {
            if holder.borrow().is_none() {
                holder.replace(occupy(&lock).ok().flatten());
            }
        },
    )?;
    assert_eq!(turns.take(), [Duration::from_secs(1); 5], "one full wait per turn");
    assert_eq!(report.removed_worktrees.len(), 5, "{report:?}");
    assert!(report.bytes_after <= budget);
    assert_eq!(report.stop, Some(StopReason::BudgetMet));
    let left: Vec<_> = checkouts.iter().filter(|wt| wt.exists()).collect();
    assert_eq!(left, checkouts.last().into_iter().collect::<Vec<_>>());
    let event = last_event(&svc)?;
    assert_eq!(event["outcome"], "reclaimed");
    assert_eq!(event["stop"], "budget-met");
    Ok(())
}

#[test]
fn a_lock_that_never_frees_stops_the_pass_and_keeps_earlier_removals() -> Result<()> {
    let tmp = ScratchDir::new("budget-stuck")?;
    let (mut cfg, store, checkouts) = fixture(&tmp, 3)?;
    cfg.drive_lock_wait_ms = 0;
    let lock = tmp.join("drive.lock");
    let svc = budget_service(cfg, store).with_drive_lock_for_test(lock.clone());
    let (mut calls, mut held) = (0, None);
    let report = svc.housekeep_with_budget_for_test(
        "test",
        1,
        &mut |_| {
            calls += 1;
            if calls == 4 {
                held = occupy(&lock).ok().flatten();
            }
        },
        &mut |_| {},
    )?;
    assert!(held.is_some());
    assert_eq!(report.removed_worktrees.len(), 1, "{report:?}");
    assert_eq!(checkouts.iter().filter(|wt| wt.exists()).count(), 2);
    assert_eq!(report.stop, Some(StopReason::LockContention));
    let event = last_event(&svc)?;
    assert_eq!((&event["outcome"], &event["removed"]), (&"busy".into(), &1.into()));
    assert_eq!(event["stop"], "lock-contention");
    Ok(())
}

#[test]
fn checkouts_that_become_active_or_gain_work_mid_pass_are_kept_with_reasons() -> Result<()> {
    let tmp = ScratchDir::new("budget-midpass")?;
    let (cfg, store, checkouts) = fixture(&tmp, 4)?;
    let [idle, lane, dirty, unpushed] = checkouts.as_slice() else {
        return Err(anyhow!("four checkouts"));
    };
    let lanes = Arc::new(FakeLaneRunner::new());
    let svc = crate::tests::service_on(
        cfg,
        store,
        lanes.clone(),
        Arc::new(DummyWorktree { checks_ok: true }),
        &FakeHost::new(),
    )
    .with_drive_lock_for_test(tmp.join("drive.lock"));
    let report = svc.housekeep_with_budget_for_test(
        "test",
        1,
        &mut |path| {
            if path == idle {
                let (peer, cwd) = (lanes.clone(), lane.to_string_lossy().into_owned());
                let started = lanes.on_next_list(move || {
                    peer.with_state(|s| {
                        let info = crate::model::LaneInfo {
                            name: "manual".into(),
                            state: "running".into(),
                            cwd,
                            ..crate::model::LaneInfo::default()
                        };
                        s.lanes.insert("manual".into(), info);
                    })
                });
                assert!(started.is_ok());
            } else if path == dirty {
                assert!(std::fs::write(path.join("README.md"), "local").is_ok());
            } else if path == unpushed {
                assert!(sh_git(path, &["commit", "--allow-empty", "-m", "local"]).is_ok());
            }
        },
        &mut |_| {},
    )?;
    assert_eq!(report.removed_worktrees.len(), 1, "{report:?}");
    assert!(!idle.exists() && lane.exists() && dirty.exists() && unpushed.exists());
    assert_eq!(report.stop, Some(StopReason::NoSafeCandidates));
    let event = last_event(&svc)?;
    assert_eq!(event["outcome"], "held");
    assert_eq!(event["stop"], "no-safe-candidates");
    assert_eq!(event["in_use"], 1);
    assert_eq!(
        event["held_why"],
        serde_json::json!({"uncommitted changes": 1, "commit(s) not on origin": 1})
    );
    Ok(())
}

#[test]
fn an_unreadable_lane_inventory_is_its_own_stop_reason() -> Result<()> {
    let tmp = ScratchDir::new("budget-outage")?;
    let (cfg, store, checkouts) = fixture(&tmp, 1)?;
    let lanes = Arc::new(FakeLaneRunner::new());
    lanes.with_state(|s| s.fail_list = true)?;
    let svc = crate::tests::service_on(
        cfg,
        store,
        lanes,
        Arc::new(DummyWorktree { checks_ok: true }),
        &FakeHost::new(),
    );
    let report = svc.housekeep_with_budget_for_test("test", 1, &mut |_| {}, &mut |_| {})?;
    assert_eq!(report.stop, Some(StopReason::InventoryUnavailable));
    assert_eq!(last_event(&svc)?["stop"], "inventory-unavailable");
    assert!(checkouts.iter().all(|wt| wt.exists()));
    Ok(())
}

#[test]
fn an_evicted_checkout_frees_its_name_and_branch_before_its_files_are_deleted() -> Result<()> {
    let tmp = ScratchDir::new("budget-trash")?;
    let (cfg, _store, checkouts) = fixture(&tmp, 1)?;
    let wt = checkouts.first().ok_or_else(|| anyhow!("one checkout"))?;
    sh_git(wt, &["switch", "-q", "-c", "drover/issue-1"])?;
    let base = cfg.work_dir.join("demo/repo.git");
    let candidate = Candidate {
        base: base.clone(),
        path: wt.clone(),
        kind: Eviction::Budget,
    };
    let before = dir_size_bytes(&cfg.work_dir);
    let mut trash = Trash::new(&cfg.work_dir);
    assert_eq!(candidate.discard(&mut trash), Verdict::Removed);
    assert!(!wt.exists());
    assert!(dir_size_bytes(&cfg.work_dir) > before - MIB, "nothing is deleted yet");
    sh_git(&base, &["worktree", "add", &wt.to_string_lossy(), "drover/issue-1"])?;
    drop(trash);
    assert!(dir_size_bytes(&cfg.work_dir) < before - MIB / 2);
    assert_eq!(sh_git(wt, &["status", "--porcelain"])?, "");
    Ok(())
}

#[test]
fn leftovers_of_an_interrupted_pass_are_swept_and_nothing_else() -> Result<()> {
    let tmp = ScratchDir::new("budget-leftovers")?;
    let outside = tmp.join("outside");
    let root = tmp.join("work");
    std::fs::create_dir_all(root.join(".drover-evicted-1-0/1/src"))?;
    std::fs::create_dir_all(root.join(".drover-reclaim-1-0"))?;
    std::fs::create_dir_all(outside.join("kept"))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, root.join(".drover-evicted-link"))?;
    sweep_leftovers(&root);
    assert!(!root.join(".drover-evicted-1-0").exists());
    assert!(root.join(".drover-reclaim-1-0").exists() && outside.join("kept").exists());
    Ok(())
}

fn build_output(wt: &Path) -> Result<PathBuf> {
    let profile = wt.join("target/debug");
    for dir in [".fingerprint", "deps", "build", "incremental"] {
        std::fs::create_dir_all(profile.join(dir))?;
    }
    std::fs::write(profile.join(".cargo-lock"), "")?;
    std::fs::write(profile.join("deps/libapp.rlib"), vec![0_u8; 4 << 20])?;
    std::fs::write(profile.join("app"), "binary")?;
    std::fs::create_dir_all(wt.join("target/gatekeeper"))?;
    std::fs::write(wt.join("target/gatekeeper/report.json"), "evidence")?;
    set_tree_mtime(&wt.join("target"), fake_now())?;
    Ok(profile)
}

#[test]
fn over_budget_idle_build_output_goes_first_and_keeps_work_and_reports() -> Result<()> {
    let tmp = ScratchDir::new("budget-output")?;
    let (cfg, store, checkouts) = fixture(&tmp, 3)?;
    let [dirty, unpushed, clean] = checkouts.as_slice() else {
        return Err(anyhow!("three checkouts"));
    };
    for wt in &checkouts {
        build_output(wt)?;
    }
    std::fs::write(dirty.join("README.md"), "local")?;
    sh_git(unpushed, &["commit", "--allow-empty", "-m", "local"])?;
    let budget = dir_size_bytes(&cfg.work_dir) - 11 * MIB;
    let svc = budget_service(cfg, store);
    let report = svc.housekeep_with_budget_for_test("test", budget, &mut |_| {}, &mut |_| {})?;
    assert_eq!(report.removed_build_output.len(), 3, "{report:?}");
    assert_eq!(report.removed_worktrees, Vec::<String>::new());
    assert_eq!(report.stop, Some(StopReason::BudgetMet));
    assert_eq!(last_event(&svc)?["removed_build_output"], 3);
    for wt in [dirty, unpushed, clean] {
        assert!(!wt.join("target/debug/deps").exists() && !wt.join("target/debug/.fingerprint").exists());
        for kept in ["target/gatekeeper/report.json", "target/payload", "target/debug/app"] {
            assert!(wt.join(kept).is_file(), "{kept}");
        }
    }
    assert_eq!(std::fs::read_to_string(dirty.join("README.md"))?, "local");
    assert_eq!(sh_git(unpushed, &["log", "-1", "--format=%s"])?.trim(), "local");
    Ok(())
}

#[test]
fn build_output_in_use_recent_locked_or_tracked_is_kept() -> Result<()> {
    let tmp = ScratchDir::new("budget-output-kept")?;
    let (cfg, store, checkouts) = fixture(&tmp, 4)?;
    let [lane, recent, locked, tracked] = checkouts.as_slice() else {
        return Err(anyhow!("four checkouts"));
    };
    for wt in &checkouts {
        build_output(wt)?;
        std::fs::write(wt.join("README.md"), "local")?;
    }
    std::fs::write(recent.join("target/debug/deps/fresh.o"), "new")?;
    let build = std::fs::File::open(locked.join("target/debug/.cargo-lock"))?;
    build.try_lock()?;
    sh_git(tracked, &["add", "-f", "target/debug/app"])?;
    let mut row = store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("queue row"))?;
    row.lane = Some("drv-demo-1-fix".into());
    assert!(store.queue_save_drive(&row)?);
    let svc = budget_service(cfg, store);
    let report = svc.housekeep_with_budget_for_test("test", 1, &mut |_| {}, &mut |_| {})?;
    assert_eq!(report.removed_build_output, Vec::<String>::new());
    for wt in [lane, recent, locked, tracked] {
        assert!(wt.join("target/debug/deps/libapp.rlib").is_file(), "{}", wt.display());
    }
    build.unlock()?;
    let report = svc.housekeep_with_budget_for_test("test", 1, &mut |_| {}, &mut |_| {})?;
    assert_eq!(report.removed_build_output, ["demo/issue-3/target/debug"]);
    Ok(())
}

#[test]
fn a_merged_folder_is_cleared_off_the_drive_lock_unless_a_lane_or_check_uses_it() -> Result<()> {
    let tmp = ScratchDir::new("budget-merged")?;
    let (mut cfg, _, checkouts) = fixture(&tmp, 3)?;
    cfg.state_db = tmp.join("state.db");
    let [idle, lane, checked] = checkouts.as_slice() else {
        return Err(anyhow!("three checkouts"));
    };
    let store = Store::open(&cfg.state_db)?;
    for (n, wt) in (1..).zip(&checkouts) {
        build_output(wt)?;
        store.queue_add("demo", n, None, None, "test")?;
        let mut row = store.queue_get("demo", n)?.ok_or_else(|| anyhow!("queue row"))?;
        row.stage = crate::model::IssueStage::Merged;
        store.queue_upsert(&row)?;
    }
    let lanes = Arc::new(FakeLaneRunner::new());
    drover_checks::test_support::running_editor(&lanes, &lane.join("src"))?;
    lanes.with_state(|s| s.fail_list = true)?;
    let check = lockfile::open(&tmp.join("state.ci.lock"))?;
    check.try_lock()?;
    let claim = serde_json::json!({
        "repo": "demo", "issue": 3, "pr": 30, "branch": "drover/issue-3", "head": "abc",
        "heavy": false, "overflow": false,
    });
    serde_json::to_writer(&check, &claim)?;
    let lock = tmp.join("drive.lock");
    let svc = crate::tests::service_on(
        cfg,
        store,
        lanes.clone(),
        Arc::new(DummyWorktree { checks_ok: true }),
        &FakeHost::new(),
    )
    .with_drive_lock_for_test(lock.clone());

    assert_eq!(svc.reclaim_merged_output("test")?, []);
    lanes.with_state(|s| s.fail_list = false)?;
    let mut free = Vec::new();
    let done = svc.reclaim_merged_with("test", &mut |path| {
        free.push((path.to_path_buf(), occupy(&lock).is_ok_and(|turn| turn.is_some())));
    })?;
    assert_eq!(
        free,
        [(idle.clone(), true)],
        "a drive can run before the files are deleted"
    );
    assert_eq!(done.iter().map(|c| c.issue).collect::<Vec<_>>(), [Some(1)]);
    assert!(!idle.join("target/debug/deps").exists());
    for wt in [lane, checked] {
        assert!(wt.join("target/debug/deps/libapp.rlib").is_file(), "{}", wt.display());
    }
    let events = svc.list_events(Some("demo"), None, &["disk-reclaimed".into()], 5)?;
    assert_eq!(events.iter().map(|e| e.issue).collect::<Vec<_>>(), [Some(1)]);
    Ok(())
}

#[test]
fn low_space_clears_merged_folders_off_the_drive_lock_before_drives_and_housekeeping() -> Result<()> {
    let tmp = ScratchDir::new("budget-low-space")?;
    let (mut cfg, _, checkouts) = fixture(&tmp, 1)?;
    cfg.state_db = tmp.join("state.db");
    cfg.drive_lock_wait_ms = 0;
    let wt = checkouts.first().ok_or_else(|| anyhow!("one checkout"))?;
    let store = Store::open(&cfg.state_db)?;
    store.queue_add("demo", 1, None, None, "test")?;
    let mut row = store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("queue row"))?;
    row.stage = crate::model::IssueStage::Merged;
    store.queue_upsert(&row)?;
    let lock = tmp.join("drive.lock");
    let deps = wt.join("target/debug/deps");
    build_output(wt)?;
    let roomy = budget_service(cfg.clone(), Store::open(&cfg.state_db)?).with_drive_lock_for_test(lock.clone());
    assert_eq!(roomy.make_room(None, "test", &mut |_| {})?, [], "enough space");
    cfg.min_free_disk_gb = Some(u64::MAX);
    let svc = budget_service(cfg, store).with_drive_lock_for_test(lock.clone());
    let busy = occupy(&lock)?.ok_or_else(|| anyhow!("lock is free"))?;
    assert!(svc.drive_now(None, "test").is_err());
    assert!(deps.join("libapp.rlib").is_file(), "a busy drive keeps the output");
    drop(busy);

    let Err(unknown) = svc.drive_now(Some("nope"), "test") else {
        return Err(anyhow!("an unknown repo was driven"));
    };
    assert_eq!(unknown.to_string(), "unknown repo `nope`");
    assert!(deps.join("libapp.rlib").is_file(), "a refused drive clears nothing");

    let mut free = Vec::new();
    let done = svc.make_room(None, "test", &mut |_| {
        free.push(occupy(&lock).is_ok_and(|turn| turn.is_some()));
    })?;
    assert_eq!((done.len(), free), (1, vec![true]), "deleted without the lock");
    build_output(wt)?;
    svc.drive_now(Some("demo"), "test")?;
    assert!(!deps.exists(), "a drive makes room first");
    build_output(wt)?;
    let report = svc.housekeep("test")?;
    assert_eq!(report.removed_caches, ["demo/issue-1/target/debug"]);
    Ok(())
}

#[test]
fn housekeeping_keeps_a_merged_checkout_while_a_file_in_it_is_open() -> Result<()> {
    let tmp = ScratchDir::new("budget-merged-open")?;
    let (mut cfg, store, checkouts) = fixture(&tmp, 1)?;
    cfg.min_free_disk_gb = Some(u64::MAX);
    let wt = checkouts.first().ok_or_else(|| anyhow!("one checkout"))?;
    let mut row = store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("queue row"))?;
    row.stage = crate::model::IssueStage::Merged;
    store.queue_upsert(&row)?;
    let library = build_output(wt)?.join("deps/libapp.rlib");
    let open = std::fs::File::open(&library)?;
    let svc = budget_service(cfg, store).with_drive_lock_for_test(tmp.join("drive.lock"));
    assert_eq!(svc.reclaim_merged_output("test")?, []);
    let kept = svc.housekeep_with_budget_for_test("test", 1, &mut |_| {}, &mut |_| {})?;
    assert!(library.is_file(), "{kept:?}");
    assert_eq!(kept.held.len(), 1, "{kept:?}");
    drop(open);
    let done = svc.housekeep("test")?;
    assert!(!wt.exists(), "{done:?}");
    Ok(())
}

fn running_check(tmp: &Path, store: &Store, issue: u64, slot: &str, runner: &str) -> Result<std::fs::File> {
    store.queue_add("demo", issue, None, None, "test")?;
    let check = lockfile::open(&tmp.join(format!("state.{slot}.lock")))?;
    check.try_lock()?;
    let claim = serde_json::json!({
        "repo": "demo", "issue": issue, "pr": issue, "branch": "b", "head": "abc",
        "heavy": false, "overflow": false, "runner": runner,
    });
    serde_json::to_writer(&check, &claim)?;
    Ok(check)
}

#[test]
fn space_that_comes_back_during_the_wait_for_the_drive_lock_keeps_the_output() -> Result<()> {
    let tmp = ScratchDir::new("budget-recovered")?;
    let (mut cfg, _, checkouts) = fixture(&tmp, 1)?;
    cfg.state_db = tmp.join("state.db");
    let store = Store::open(&cfg.state_db)?;
    let _running = running_check(&tmp, &store, 1, "ci-runners-0", "runners")?;
    let wt = checkouts.first().ok_or_else(|| anyhow!("one checkout"))?;
    build_output(wt)?;
    let svc = budget_service(cfg, store).with_drive_lock_for_test(tmp.join("drive.lock"));
    let low = Cell::new(true);
    let turns = Cell::new(0);
    let pass = |recovers: bool| {
        low.set(true);
        let acquire = |file: &std::fs::File, wait| {
            turns.set(turns.get() + 1);
            low.set(!recovers);
            lockfile::lock_within(file, wait)
        };
        svc.clear_merged_for_test(acquire, &|_| low.get())
    };
    assert_eq!(pass(true)?, []);
    assert_eq!(turns.get(), 1, "the pass got as far as the drive lock");
    assert!(wt.join("target/debug/deps/libapp.rlib").is_file());
    assert_eq!(pass(false)?.len(), 1, "space that stays low clears it");
    assert!(!wt.join("target/debug/deps").exists());
    Ok(())
}

#[test]
fn low_space_clears_the_output_of_an_issue_checked_on_another_machine_not_of_one_checked_here() -> Result<()> {
    let tmp = ScratchDir::new("budget-elsewhere")?;
    let (mut cfg, _, checkouts) = fixture(&tmp, 2)?;
    cfg.state_db = tmp.join("state.db");
    cfg.min_free_disk_gb = Some(u64::MAX);
    let store = Store::open(&cfg.state_db)?;
    let _running = [
        running_check(&tmp, &store, 1, "ci-runners-0", "runners")?,
        running_check(&tmp, &store, 2, "ci", "local")?,
    ];
    for wt in &checkouts {
        build_output(wt)?;
    }
    let done = budget_service(cfg, store).reclaim_merged_output("test")?;
    let removed: Vec<_> = done.iter().flat_map(|c| &c.removed).collect();
    assert_eq!(removed, ["demo/issue-1/target/debug"]);
    let built = checkouts.iter().map(|wt| wt.join("target/debug/deps").exists());
    assert_eq!(built.collect::<Vec<_>>(), [false, true]);
    Ok(())
}

#[test]
fn a_scratch_folder_counts_towards_the_budget_and_is_named_when_space_stays_low() -> Result<()> {
    let tmp = ScratchDir::new("budget-scratch")?;
    let (mut cfg, store, checkouts) = fixture(&tmp, 1)?;
    let wt = checkouts.first().ok_or_else(|| anyhow!("one checkout"))?;
    let scratch = wt.with_file_name("scratch-issue-1");
    let build = |dir: &Path| -> Result<()> {
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join(".cargo-lock"), "")?;
        std::fs::write(dir.join("lib"), vec![0_u8; 2 << 20])?;
        set_tree_mtime(&scratch, fake_now())
    };
    build(&scratch.join("loom"))?;
    let budget = dir_size_bytes(&cfg.work_dir) - MIB;
    let run = |cfg: &Config, store| {
        budget_service(cfg.clone(), store).housekeep_with_budget_for_test("test", budget, &mut |_| {}, &mut |_| {})
    };
    let report = run(&cfg, store)?;
    assert_eq!(report.removed_build_output, ["demo/scratch-issue-1/loom"], "{report:?}");
    assert_eq!((report.stop, wt.exists()), (Some(StopReason::BudgetMet), true));

    build(&scratch.join("plush"))?;
    let open = std::fs::File::open(scratch.join("plush/lib"))?;
    cfg.min_free_disk_gb = Some(u64::MAX);
    let store = Store::open_memory()?;
    store.queue_add("demo", 1, None, None, "test")?;
    let svc = budget_service(cfg, store);
    let report = svc.housekeep("test")?;
    drop(open);
    assert!(report.disk_wait.is_some());
    let named = serde_json::json!([{"dir": "demo/scratch-issue-1/plush", "bytes": 2 << 20}]);
    assert_eq!(last_event(&svc)?["largest_scratch"], named);
    Ok(())
}
