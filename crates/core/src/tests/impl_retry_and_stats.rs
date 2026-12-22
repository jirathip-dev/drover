//! Pre-PR impl retry separation/backoff and `DashboardStats.rate_limited` matching (#104).

use super::{acted, demo_service, demo_service_with, finish, sample_entry, DummyWorktree};
use crate::config::RepoConfig;
use crate::db::Store;
use crate::drive::{impl_retry_backoff_secs, IMPL_FAST_EXIT_SECS};
use crate::flow::{decide, FlowAction, IssueFacts};
use crate::host::RepoHost;
use crate::model::{CheckState, IssueStage, LaneInfo, QueueEntry};
use crate::service::{is_rate_limit_waiting, DroverService};
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use std::collections::HashSet;
use std::sync::Arc;

fn entry(svc: &DroverService, issue: u64) -> Result<QueueEntry> {
    svc.with_store_ro(|s| s.queue_get("demo", issue))??
        .ok_or_else(|| anyhow!("#{issue} missing"))
}

fn update_entry(svc: &DroverService, issue: u64, f: impl FnOnce(&mut QueueEntry)) -> Result<()> {
    svc.with_store_ro(|s| {
        let mut e = s.queue_get("demo", issue)?.ok_or_else(|| anyhow!("#{issue} missing"))?;
        f(&mut e);
        s.queue_upsert(&e)
    })?
}

fn impl_spawns(lanes: &FakeLaneRunner) -> Result<usize> {
    lanes.with_state(|s| s.spawned.iter().filter(|l| l.role == "impl").count())
}

fn assert_retry_after_window(
    retry_after: Option<i64>,
    before_ts: i64,
    after_ts: i64,
    expected_delay: i64,
    label: &str,
) -> Result<()> {
    let actual = retry_after.ok_or_else(|| anyhow!("{label}: missing impl_retry_after"))?;
    let lo = before_ts + expected_delay;
    let hi = after_ts + expected_delay;
    assert!(
        (lo..=hi).contains(&actual),
        "{label}: expected impl_retry_after in {lo}..={hi}, got {actual}"
    );
    Ok(())
}

#[test]
fn impl_retry_backoff_schedule_and_fast_exit_threshold() {
    assert_eq!(impl_retry_backoff_secs(0, Some(0)), None);
    assert_eq!(impl_retry_backoff_secs(1, Some(5)), Some(30));
    assert_eq!(impl_retry_backoff_secs(2, Some(30)), Some(60));
    assert_eq!(impl_retry_backoff_secs(3, Some(119)), Some(120));
    assert_eq!(impl_retry_backoff_secs(4, Some(10)), Some(300));
    assert_eq!(impl_retry_backoff_secs(9, None), Some(300));
    assert_eq!(impl_retry_backoff_secs(1, Some(IMPL_FAST_EXIT_SECS)), None);
    assert_eq!(impl_retry_backoff_secs(3, Some(IMPL_FAST_EXIT_SECS + 60)), None);
}

#[test]
fn decide_waits_during_impl_retry_backoff_and_spawns_once_elapsed() {
    let mut e = sample_entry(1, IssueStage::Impl);
    e.workflow.impl_retry_after = Some(1000);
    let make = |now: i64| IssueFacts {
        entry: e.clone(),
        pr: None,
        checks: CheckState::None,
        lane_live: false,
        open_ask: false,
        integration: "staging".into(),
        max_rounds: 3,
        pre_impl: None,
        verify: false,
        behind: false,
        overlap: None,
        now,
    };
    assert_eq!(
        decide(&make(970), true, &HashSet::new()),
        FlowAction::Wait {
            reason: "impl retry backoff (30s remaining)".into()
        }
    );
    assert_eq!(decide(&make(1000), true, &HashSet::new()), FlowAction::SpawnImpl);
}

#[test]
fn pre_pr_impl_crashes_backoff_escalate_reset_on_retry_and_never_exhaust_fix_rounds() -> Result<()> {
    let (svc, host, lanes) = demo_service_with(
        RepoConfig {
            max_rounds: 3,
            ..RepoConfig::default()
        },
        Arc::new(DummyWorktree { checks_ok: false }),
    )?;
    let issue = host.create_issue("Build feature", "AC: works", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));

    // Attempt 1 exits quickly without a PR: impl_attempts = 1, round stays 0, 30s backoff blocks immediate respawn.
    finish(&lanes, "drv-demo-1-impl", "No space left on device")?;
    let before1 = Store::now_ts();
    let r1 = svc.drive_now(Some("demo"), "test")?;
    let after1 = Store::now_ts();
    assert!(acted(&r1, "backing off 30s"), "{r1:?}");
    assert!(!acted(&r1, "spawned impl lane"), "{r1:?}");
    let e1 = entry(&svc, issue.number)?;
    assert_eq!((e1.round, e1.workflow.impl_attempts), (0, 1));
    assert_retry_after_window(e1.workflow.impl_retry_after, before1, after1, 30, "attempt 1")?;
    assert_eq!(impl_spawns(&lanes)?, 1);

    // Another tick during backoff still waits.
    assert!(!acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    assert_eq!(impl_spawns(&lanes)?, 1);

    // Expire backoff -> attempt 2 spawns and crashes quickly -> 60s backoff.
    update_entry(&svc, issue.number, |e| e.workflow.impl_retry_after = Some(0))?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    finish(&lanes, "drv-demo-1-impl", "No space left on device")?;
    let before2 = Store::now_ts();
    let r2 = svc.drive_now(Some("demo"), "test")?;
    let after2 = Store::now_ts();
    assert!(acted(&r2, "backing off 60s"), "{r2:?}");
    let e2 = entry(&svc, issue.number)?;
    assert_eq!((e2.round, e2.workflow.impl_attempts), (0, 2));
    assert_retry_after_window(e2.workflow.impl_retry_after, before2, after2, 60, "attempt 2")?;

    // Expire backoff -> attempt 3 spawns and crashes quickly -> escalates owner ask, round still 0.
    update_entry(&svc, issue.number, |e| e.workflow.impl_retry_after = Some(0))?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    finish(&lanes, "drv-demo-1-impl", "No space left on device")?;
    svc.drive_now(Some("demo"), "test")?;
    let e3 = entry(&svc, issue.number)?;
    assert_eq!(e3.stage, IssueStage::WaitingAsk);
    assert_eq!((e3.round, e3.workflow.impl_attempts), (0, 3));
    assert_eq!(e3.workflow.impl_retry_after, None);

    // Owner picks "Retry impl lane": impl_attempts resets to 0, then impl opens a PR and fails checks.
    let ask = svc
        .list_asks(Some("demo"), true)?
        .into_iter()
        .find(|a| a.issue == Some(issue.number))
        .ok_or_else(|| anyhow!("missing impl escalation ask"))?;
    svc.answer_ask(&ask.id, "Retry impl lane", "owner")?;
    let after_retry = entry(&svc, issue.number)?;
    assert_eq!(after_retry.stage, IssueStage::Queued);
    assert_eq!((after_retry.round, after_retry.workflow.impl_attempts), (0, 0));

    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    host.create_pr("Build feature", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks failed"));
    // First post-PR checks-fail gets fix round 1 instead of escalating immediately.
    let fix = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&fix, "spawned fix round 1"), "{fix:?}");
    assert_eq!(entry(&svc, issue.number)?.round, 1);
    Ok(())
}

#[test]
fn slow_impl_exit_without_pr_respawns_without_backoff() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_rounds: 3,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Long run", "AC: works", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));

    // Simulate a lane that ran longer than IMPL_FAST_EXIT_SECS before exiting without a PR.
    update_entry(&svc, issue.number, |e| {
        e.workflow.impl_started_at = e
            .workflow
            .impl_started_at
            .map(|t| t.saturating_sub(IMPL_FAST_EXIT_SECS + 10));
    })?;
    finish(&lanes, "drv-demo-1-impl", "timed out")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&reports, "backing off"), "{reports:?}");
    assert!(acted(&reports, "spawned impl lane"), "{reports:?}");
    let after = entry(&svc, issue.number)?;
    assert_eq!((after.round, after.workflow.impl_attempts), (0, 1));
    assert_eq!(after.workflow.impl_retry_after, None);
    Ok(())
}

#[test]
fn pre_inflated_round_resets_when_open_pr_is_first_observed_even_on_wait_tick() -> Result<()> {
    let (svc, host, lanes) = demo_service_with(
        RepoConfig {
            max_rounds: 3,
            ..RepoConfig::default()
        },
        Arc::new(DummyWorktree { checks_ok: false }),
    )?;
    let issue = host.create_issue("Legacy inflated", "AC: works", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));

    // Simulate a pre-upgrade row whose `round` was inflated to 20 before any PR existed.
    update_entry(&svc, issue.number, |e| {
        e.round = 20;
        e.workflow.impl_attempts = 5;
    })?;
    let pr = host.create_pr("Legacy inflated", "Fixes #1", "drover/issue-1", "staging")?;
    // First tick observing the PR hits `FlowAction::Wait` (lane still live).
    svc.drive_now(Some("demo"), "test")?;
    let observed = entry(&svc, issue.number)?;
    assert_eq!(observed.pr_number, Some(pr.number));
    assert_eq!((observed.round, observed.workflow.impl_attempts), (0, 0));

    // Once impl finishes and checks fail, it spawns fix round 1 instead of escalating "after 20 rounds".
    finish(&lanes, "drv-demo-1-impl", "done")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks failed"));
    let fix = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&fix, "spawned fix round 1"), "{fix:?}");
    assert_eq!(entry(&svc, issue.number)?.round, 1);
    Ok(())
}

#[test]
fn hand_made_retry_impl_ask_does_not_reset_impl_attempts() -> Result<()> {
    let store = Store::open_memory()?;
    let mut e = sample_entry(10, IssueStage::WaitingAsk);
    e.workflow.impl_attempts = 3;
    store.queue_upsert(&e)?;
    let opts = vec!["Retry impl lane".into(), "Park issue".into()];
    let manual = store.create_ask("demo", Some(10), "owner", "Manual", &opts, "owner")?;
    store.answer_ask(&manual.id, "Retry impl lane", "owner")?;
    let after = store.queue_get("demo", 10)?.ok_or_else(|| anyhow!("missing entry"))?;
    assert_eq!(after.workflow.impl_attempts, 3);
    Ok(())
}

#[test]
fn vanished_impl_lane_records_attempt_backs_off_and_escalates_at_max_rounds() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_rounds: 3,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Vanished impl", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));

    // Attempt 1 disappears from Shed: records attempt 1, applies 30s backoff, and does not immediately respawn.
    lanes.with_state(|s| s.lanes.clear())?;
    let before1 = Store::now_ts();
    let r1 = svc.drive_now(Some("demo"), "test")?;
    let after1 = Store::now_ts();
    assert!(acted(&r1, "backing off 30s"), "{r1:?}");
    assert!(!acted(&r1, "spawned impl lane"), "{r1:?}");
    let e1 = entry(&svc, issue.number)?;
    assert_eq!((impl_spawns(&lanes)?, e1.round, e1.workflow.impl_attempts), (1, 0, 1));
    assert_eq!(e1.lane, None);
    assert_retry_after_window(e1.workflow.impl_retry_after, before1, after1, 30, "vanished 1")?;

    // Expire backoff -> attempt 2 spawns and vanishes -> 60s backoff.
    update_entry(&svc, issue.number, |e| e.workflow.impl_retry_after = Some(0))?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    lanes.with_state(|s| s.lanes.clear())?;
    let before2 = Store::now_ts();
    let r2 = svc.drive_now(Some("demo"), "test")?;
    let after2 = Store::now_ts();
    assert!(acted(&r2, "backing off 60s"), "{r2:?}");
    let e2 = entry(&svc, issue.number)?;
    assert_eq!((impl_spawns(&lanes)?, e2.round, e2.workflow.impl_attempts), (2, 0, 2));
    assert_retry_after_window(e2.workflow.impl_retry_after, before2, after2, 60, "vanished 2")?;

    // Expire backoff -> attempt 3 spawns and vanishes -> escalates owner ask, round still 0.
    update_entry(&svc, issue.number, |e| e.workflow.impl_retry_after = Some(0))?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    lanes.with_state(|s| s.lanes.clear())?;
    svc.drive_now(Some("demo"), "test")?;
    let e3 = entry(&svc, issue.number)?;
    assert_eq!(e3.stage, IssueStage::WaitingAsk);
    assert_eq!((impl_spawns(&lanes)?, e3.round, e3.workflow.impl_attempts), (3, 0, 3));
    assert_eq!(e3.workflow.impl_retry_after, None);
    Ok(())
}

#[test]
fn shed_listing_failure_keeps_tracked_impl_lane_without_counting_attempt_or_respawning() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_rounds: 3,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Shed outage", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));

    // Transient Shed listing failure must not clear the tracked lane, count a retry, apply backoff, or respawn.
    lanes.with_state(|s| s.fail_list = true)?;
    let outage = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&outage, "lane listing failed"), "{outage:?}");
    assert!(!acted(&outage, "spawned impl lane"), "{outage:?}");
    assert!(!acted(&outage, "backing off"), "{outage:?}");
    let during = entry(&svc, issue.number)?;
    assert_eq!(during.lane.as_deref(), Some("drv-demo-1-impl"));
    assert_eq!(
        (
            impl_spawns(&lanes)?,
            during.workflow.impl_attempts,
            during.workflow.impl_retry_after
        ),
        (1, 0, None)
    );

    // Once Shed recovers and the lane is still live, it stays untouched.
    lanes.with_state(|s| s.fail_list = false)?;
    let recovered = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&recovered, "spawned impl lane"), "{recovered:?}");
    let after = entry(&svc, issue.number)?;
    assert_eq!(after.lane.as_deref(), Some("drv-demo-1-impl"));
    assert_eq!((impl_spawns(&lanes)?, after.workflow.impl_attempts), (1, 0));
    Ok(())
}

#[test]
fn vanished_impl_lane_with_open_pr_clears_retry_without_counting_attempt() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_rounds: 3,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Opened PR then vanished", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));

    host.create_pr("Opened PR then vanished", "Fixes #1", "drover/issue-1", "staging")?;
    lanes.with_state(|s| s.lanes.clear())?;
    svc.drive_now(Some("demo"), "test")?;
    let after = entry(&svc, issue.number)?;
    assert_eq!(after.workflow.impl_attempts, 0);
    assert_eq!(after.workflow.impl_retry_after, None);
    assert!(after.pr_number.is_some());
    Ok(())
}

#[test]
fn missing_impl_lane_refreshes_prs_when_pr_appears_between_lookups() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_rounds: 3,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Raced PR", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));

    // Place the issue at `max_rounds - 1` so counting a stale missing-lane failure would open an owner ask.
    update_entry(&svc, issue.number, |e| {
        e.workflow.impl_attempts = 2;
    })?;

    // Simulate the impl opening its PR and disappearing *after* the initial `host.list_prs` and *before* Shed's
    // `list_lanes` returns.
    let pr_host = host.clone();
    let pr_lanes = lanes.clone();
    let issue_num = issue.number;
    lanes.on_next_list(move || {
        pr_host.create_pr(
            "Raced PR",
            &format!("Fixes #{issue_num}"),
            &format!("drover/issue-{issue_num}"),
            "staging",
        )?;
        pr_lanes.with_state(|s| s.lanes.clear())
    })?;

    svc.drive_now(Some("demo"), "test")?;
    let after = entry(&svc, issue.number)?;
    assert_ne!(after.stage, IssueStage::WaitingAsk);
    let open_asks = svc.list_asks(Some("demo"), true)?;
    assert_eq!(open_asks.len(), 0, "unexpected open asks: {open_asks:?}");
    assert!(after.pr_number.is_some());
    assert_eq!(after.workflow.impl_attempts, 0);
    assert_eq!(after.workflow.impl_retry_after, None);
    Ok(())
}

fn set_impl_terminal(lanes: &FakeLaneRunner, state: &str, exit: Option<i32>, since: Option<i64>) -> Result<()> {
    lanes.with_state(|s| {
        if let Some(l) = s.lanes.get_mut("drv-demo-1-impl") {
            l.state = state.into();
            l.exit = exit;
            l.since = since;
        }
    })
}

#[test]
fn delayed_harvest_uses_terminal_timestamp_and_still_applies_crash_backoff() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_rounds: 5,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Delayed harvest crash", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));

    // Started 200s ago, crashed 5s after start (195s ago), harvested only now: must still apply 30s backoff.
    let started = Store::now_ts() - (IMPL_FAST_EXIT_SECS + 80);
    update_entry(&svc, issue.number, |e| e.workflow.impl_started_at = Some(started))?;
    set_impl_terminal(&lanes, "exited", Some(1), Some(started + 5))?;
    let before1 = Store::now_ts();
    let r1 = svc.drive_now(Some("demo"), "test")?;
    let after1 = Store::now_ts();
    assert!(acted(&r1, "backing off 30s"), "{r1:?}");
    assert!(!acted(&r1, "spawned impl lane"), "{r1:?}");
    let e1 = entry(&svc, issue.number)?;
    assert_eq!((impl_spawns(&lanes)?, e1.workflow.impl_attempts), (1, 1));
    assert_retry_after_window(e1.workflow.impl_retry_after, before1, after1, 30, "delayed 1")?;

    // Expire backoff -> attempt 2 finishes `done` 5s after start, harvested 200s later -> 60s backoff.
    update_entry(&svc, issue.number, |e| e.workflow.impl_retry_after = Some(0))?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    let started2 = Store::now_ts() - (IMPL_FAST_EXIT_SECS + 80);
    update_entry(&svc, issue.number, |e| e.workflow.impl_started_at = Some(started2))?;
    set_impl_terminal(&lanes, "done", None, Some(started2 + 5))?;
    let before2 = Store::now_ts();
    let r2 = svc.drive_now(Some("demo"), "test")?;
    let after2 = Store::now_ts();
    assert!(acted(&r2, "backing off 60s"), "{r2:?}");
    assert!(!acted(&r2, "spawned impl lane"), "{r2:?}");
    let e2 = entry(&svc, issue.number)?;
    assert_eq!((impl_spawns(&lanes)?, e2.workflow.impl_attempts), (2, 2));
    assert_retry_after_window(e2.workflow.impl_retry_after, before2, after2, 60, "delayed 2")?;
    Ok(())
}

fn assert_unknown_exit_backoff(
    svc: &DroverService,
    lanes: &FakeLaneRunner,
    issue: u64,
    label: &str,
    expected_spawns: usize,
    expected_delay: i64,
    mutate_lane: impl FnOnce(&FakeLaneRunner) -> Result<()>,
) -> Result<()> {
    update_entry(svc, issue, |e| e.workflow.impl_retry_after = Some(0))?;
    assert!(
        acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"),
        "spawn for {label}"
    );
    let old_start = Store::now_ts() - (IMPL_FAST_EXIT_SECS + 180);
    update_entry(svc, issue, |e| e.workflow.impl_started_at = Some(old_start))?;
    mutate_lane(lanes)?;
    let before = Store::now_ts();
    let report = svc.drive_now(Some("demo"), "test")?;
    let after_ts = Store::now_ts();
    assert!(
        acted(&report, &format!("backing off {expected_delay}s")),
        "{label}: {report:?}"
    );
    assert!(!acted(&report, "spawned impl lane"), "{label}: {report:?}");
    let after = entry(svc, issue)?;
    assert_eq!(impl_spawns(lanes)?, expected_spawns, "{label}");
    assert_retry_after_window(after.workflow.impl_retry_after, before, after_ts, expected_delay, label)?;
    Ok(())
}

#[test]
fn unknown_exit_time_after_long_delay_applies_conservative_backoff() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_rounds: 6,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Unknown exit timestamps", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    let now = Store::now_ts();

    // Vanished lane (no LaneInfo at all): unknown exit time -> 30s backoff.
    assert_unknown_exit_backoff(&svc, &lanes, issue.number, "vanished", 1, 30, |l| {
        l.with_state(|s| s.lanes.clear())
    })?;
    // Lost in a Shed restart (`gone`, `exit: None`): `since` is discovery time, not exit -> 60s backoff.
    assert_unknown_exit_backoff(&svc, &lanes, issue.number, "lost-gone", 2, 60, |l| {
        set_impl_terminal(l, "gone", None, Some(now))
    })?;
    // Exited without a terminal timestamp (`since: None`) -> 120s backoff.
    assert_unknown_exit_backoff(&svc, &lanes, issue.number, "no-since", 3, 120, |l| {
        set_impl_terminal(l, "exited", Some(1), None)
    })?;
    // Hibernated (`asleep`): `since` records hibernation rather than turn completion -> 300s backoff.
    assert_unknown_exit_backoff(&svc, &lanes, issue.number, "asleep", 4, 300, |l| {
        set_impl_terminal(l, "asleep", None, Some(now))
    })?;
    Ok(())
}

#[test]
fn rate_limit_waiting_matcher_avoids_crates_substring_false_positives() {
    for non_rate_limit in [
        "held behind #1 (both PRs change crates/foo/src/lib.rs)",
        "held behind #42 (both PRs change Cargo.lock, crates/api/openapi/auth.txt); review waits until it lands",
        "held behind #1 (both PRs change crates/rate-limit/src/lib.rs); review waits until it lands",
        "held behind #1 (both PRs change rate-limit.md); review waits until it lands",
        "held behind #1 (both PRs change rate-limit); review waits until it lands",
        "held behind #1 (both PRs change rate limit.md); review waits until it lands",
        "merging origin/staging conflicts in rate-limit.md",
        "merging origin/staging conflicts in rate-limit",
        "refused: PR #5 comes from spike branch `wip/spike-rate-limit`, which is never merged",
        "rate-limit.md",
        "foo.rate-limit",
        "in-flight limit reached",
        "unlimited retries",
        "migrate database schema",
        "impl retry backoff (30s remaining)",
        "",
    ] {
        assert!(
            !is_rate_limit_waiting(non_rate_limit),
            "false positive on {non_rate_limit:?}"
        );
    }

    for rate_limit in [
        "rate-limited",
        "Rate-Limited",
        "lane is rate-limited on alice",
        "lane is rate-limited.",
        "waiting: rate limit exceeded",
        "hit API rate-limit (retry in 60s)",
        "hit API rate-limit.",
        "hit API rate-limit...",
        "rate_limited",
        "ratelimited",
    ] {
        assert!(is_rate_limit_waiting(rate_limit), "missed match on {rate_limit:?}");
    }
}

#[test]
fn dashboard_stats_rate_limited_ignores_crates_overlap_and_counts_real_rate_limits() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let i1 = host.create_issue("Overlap wait", "AC", &[])?;
    let i2 = host.create_issue("Text wait", "AC", &[])?;
    let i3 = host.create_issue("Live lane", "AC", &[])?;
    let i4 = host.create_issue("Overlap rate-limit filename", "AC", &[])?;
    for n in [i1.number, i2.number, i3.number, i4.number] {
        svc.queue_add("demo", n, "test")?;
    }

    update_entry(&svc, i1.number, |e| {
        e.waiting = Some("held behind #1 (both PRs change crates/foo/src/lib.rs)".into());
    })?;
    update_entry(&svc, i4.number, |e| {
        e.waiting = Some("held behind #1 (both PRs change rate-limit.md); review waits until it lands".into());
    })?;
    assert_eq!(svc.stats()?.rate_limited, 0);

    update_entry(&svc, i2.number, |e| {
        e.waiting = Some("waiting: rate-limited on alice".into());
    })?;
    update_entry(&svc, i3.number, |e| {
        e.stage = IssueStage::Impl;
        e.lane = Some("drv-demo-3-impl".into());
        e.waiting = Some("lane working (impl)".into());
    })?;
    lanes.with_state(|s| {
        s.lanes.insert(
            "drv-demo-3-impl".into(),
            LaneInfo {
                name: "drv-demo-3-impl".into(),
                repo: Some("demo".into()),
                issue: Some(i3.number),
                role: Some("impl".into()),
                state: "rate-limited".into(),
                ..LaneInfo::default()
            },
        );
    })?;

    assert_eq!(svc.stats()?.rate_limited, 2);
    Ok(())
}

#[test]
fn bug_104_impl_retry_backoff_separation_and_rate_limit_boundaries() {
    // Backoff invariants across the full (attempts, elapsed) domain.
    for elapsed in [
        None,
        Some(0),
        Some(1),
        Some(IMPL_FAST_EXIT_SECS - 1),
        Some(IMPL_FAST_EXIT_SECS),
        Some(IMPL_FAST_EXIT_SECS + 120),
    ] {
        assert_eq!(impl_retry_backoff_secs(0, elapsed), None);
        let mut prev = 0i64;
        for attempts in 1..=10u32 {
            let got = impl_retry_backoff_secs(attempts, elapsed);
            if elapsed.is_some_and(|e| e >= IMPL_FAST_EXIT_SECS) {
                assert_eq!(got, None, "attempts={attempts} elapsed={elapsed:?}");
            } else {
                assert!(got.is_some(), "attempts={attempts} elapsed={elapsed:?}");
                if let Some(secs) = got {
                    assert!(
                        secs >= prev && (30..=300).contains(&secs),
                        "attempts={attempts} secs={secs}"
                    );
                    if attempts >= 4 {
                        assert_eq!(secs, 300);
                    }
                    prev = secs;
                }
            }
        }
    }

    // False-positive class: file paths, extensions, merge conflicts, and ordinary words never match.
    for non_rl in [
        "held behind #1 (both PRs change crates/core/src/drive.rs)",
        "held behind #2 (both PRs change crates/cli/src/main.rs)",
        "held behind #3 (both PRs change rate-limit.md); review waits until it lands",
        "merging origin/staging conflicts in src/rate-limit.rs",
        "REFUSED: rate-limit check failed",
        "editing docs/rate_limit.md or rate-limit.1",
        "migrated database schema cleanly",
        "separate impl attempts from fix rounds",
        "checks failed in crates/server/src/lib.rs",
    ] {
        assert!(!is_rate_limit_waiting(non_rl), "false positive: {non_rl}");
    }

    // True-positive class: every word-bounded rate-limit phrase matches (including sentence punctuation).
    for rl in [
        "waiting: rate-limited on alice",
        "Rate limit exceeded; retry later",
        "provider is rate-limiting requests.",
        "hit rate_limit...",
        "account rate_limited (backoff)",
        "temporary ratelimit on upstream",
        "ratelimited",
    ] {
        assert!(is_rate_limit_waiting(rl), "missed rate limit: {rl}");
    }
}
