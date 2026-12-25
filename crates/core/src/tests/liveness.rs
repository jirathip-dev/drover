use super::{acted, demo_service, DummyWorktree};
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::liveness::fingerprint;
use crate::model::{AccountInfo, IssueStage};
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::sync::Arc;

const LANE: &str = "drv-demo-1-impl";

pub(super) fn backdate(svc: &DroverService, secs: i64) -> Result<()> {
    svc.with_store_ro(|s| s.lane_watch_backdate(LANE, secs))?
}

fn progress(lanes: &FakeLaneRunner, tail: &str) -> Result<()> {
    lanes.with_state(|s| {
        s.tails.insert(LANE.into(), tail.into());
    })
}

fn stalled_actions(svc: &DroverService) -> Result<Vec<String>> {
    Ok(svc
        .recent_events(Some("demo"), 100)?
        .into_iter()
        .rev()
        .filter(|e| e.kind == "lane-stalled")
        .filter_map(|e| e.data.get("action").and_then(|a| a.as_str()).map(ToOwned::to_owned))
        .collect())
}

fn spawned(lanes: &FakeLaneRunner) -> Result<usize> {
    lanes.with_state(|s| s.spawned.len())
}

pub(super) fn acct(name: &str, state: &str) -> AccountInfo {
    AccountInfo {
        name: name.into(),
        state: state.into(),
        limited_until: None,
        used_pct: None,
        resets_at: None,
        max_used_pct: None,
        left_pct: None,
        windows: Vec::new(),
        ending: false,
        runs: 0,
    }
}

fn rate_limit(lanes: &FakeLaneRunner, account: &str) -> Result<()> {
    lanes.with_state(|s| {
        if let Some(l) = s.lanes.get_mut(LANE) {
            l.state = "rate-limited".into();
            l.account = Some(account.into());
        }
    })
}

#[test]
fn a_silent_lane_is_nudged_once_then_respawned_then_escalated() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_rounds: 1,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Quiet", "AC: done", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));

    let quiet = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&quiet, "silent"), "{quiet:?}");

    backdate(&svc, 1300)?;
    let nudged = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&nudged, "silent 1300s, nudged"), "{nudged:?}");
    assert_eq!(lanes.with_state(|s| s.sent.len())?, 1);
    assert_eq!(spawned(&lanes)?, 1);

    backdate(&svc, 1300)?;
    let respawned = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&respawned, "closed for respawn 1/1"), "{respawned:?}");
    assert!(acted(&respawned, "spawned impl lane"), "{respawned:?}");
    assert_eq!(spawned(&lanes)?, 2);

    svc.drive_now(Some("demo"), "test")?;
    backdate(&svc, 1300)?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "nudged"));
    backdate(&svc, 1300)?;
    let escalated = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&escalated, "escalated ask"), "{escalated:?}");
    assert_eq!(spawned(&lanes)?, 2, "no respawn past max_rounds");
    let entry = svc
        .with_store_ro(|s| s.queue_get("demo", issue.number))??
        .ok_or_else(|| anyhow!("entry gone"))?;
    assert_eq!(entry.stage, IssueStage::WaitingAsk);
    assert!(lanes.with_state(|s| s.lanes.is_empty())?, "stalled lane closed");
    assert_eq!(stalled_actions(&svc)?, vec!["nudge", "respawn", "nudge", "escalate"]);
    Ok(())
}

#[test]
fn bug_290_a_lane_waiting_on_its_background_task_is_not_nudged() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Quiet", "AC: done", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    svc.drive_now(Some("demo"), "test")?;
    let set_background = |background| {
        lanes.with_state(|s| {
            if let Some(lane) = s.lanes.get_mut(LANE) {
                lane.background = background;
            }
        })
    };
    set_background(true)?;
    backdate(&svc, 1300)?;
    let held = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&held, "silent"), "{held:?}");
    set_background(false)?;
    let resumed = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&resumed, "silent"), "the hold is not silence: {resumed:?}");
    backdate(&svc, 1300)?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "nudged"));
    Ok(())
}

#[test]
fn a_stall_timeout_of_zero_never_touches_a_lane() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        stall_timeout_secs: 0,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Quiet", "AC: done", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    backdate(&svc, 100_000)?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(stalled_actions(&svc)?, Vec::<String>::new());
    assert_eq!(lanes.with_state(|s| s.sent.len())?, 0);
    Ok(())
}

#[test]
fn new_output_keeps_a_lane_from_counting_as_silent() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Busy", "AC: done", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    backdate(&svc, 1300)?;
    lanes.with_state(|s| s.tails.insert(LANE.into(), "compiling...".into()))?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(stalled_actions(&svc)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn a_rate_limited_lane_moves_to_the_next_signed_in_account_shed_lists() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    lanes.with_state(|s| {
        s.accounts.insert(
            "claude".into(),
            vec![
                acct("alice", "at_limit"),
                acct("bob", "signed_in"),
                acct("old", "signed_out"),
            ],
        )
    })?;
    let issue = host.create_issue("Limited", "AC: done", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    rate_limit(&lanes, "alice")?;

    let rotated = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&rotated, "rotated claude to account bob"), "{rotated:?}");
    assert!(acted(&rotated, "spawned impl lane"), "{rotated:?}");
    let account = lanes.with_state(|s| s.spawned.last().and_then(|sp| sp.account.clone()))?;
    assert_eq!(account.as_deref(), Some("bob"));
    let event = svc
        .recent_events(Some("demo"), 50)?
        .into_iter()
        .find(|e| e.kind == "account-rotated")
        .ok_or_else(|| anyhow!("no account-rotated event"))?;
    assert_eq!(event.data.get("from").and_then(|v| v.as_str()), Some("alice"));
    assert_eq!(event.data.get("to").and_then(|v| v.as_str()), Some("bob"));

    let status = svc.status()?;
    let claude = status
        .accounts
        .iter()
        .find(|a| a.provider == "claude")
        .ok_or_else(|| anyhow!("no claude accounts in status"))?;
    assert_eq!(claude.active.as_deref(), Some("bob"));
    assert_eq!(claude.rotation, vec!["alice".to_string(), "bob".to_string()]);
    assert_eq!(claude.accounts.len(), 3);
    let json = serde_json::to_value(&status)?;
    assert_eq!(
        json.pointer("/accounts/0/accounts/0/state").and_then(|v| v.as_str()),
        Some("at_limit")
    );
    Ok(())
}

fn rotating_service() -> Result<(DroverService, FakeHost, Arc<FakeLaneRunner>)> {
    let host = FakeHost::new();
    let lanes = Arc::new(FakeLaneRunner::new());
    let mut repos = BTreeMap::new();
    repos.insert(
        "demo".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            check_cmd: Some("cargo test".into()),
            ..RepoConfig::default()
        },
    );
    let cfg = Config {
        repo: repos,
        default_account: Some("alice".into()),
        accounts: vec!["alice".into(), "bob".into(), "work".into()],
        ..Config::default()
    };
    let host_clone = host.clone();
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        lanes.clone(),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host_clone.clone()))),
    );
    Ok((svc, host, lanes))
}

#[test]
fn rotation_follows_the_configured_order_and_waits_when_no_account_has_headroom() -> Result<()> {
    let (svc, host, lanes) = rotating_service()?;
    let mut bob_full = acct("bob", "signed_in");
    bob_full.max_used_pct = Some(100);
    lanes.with_state(|s| {
        s.accounts.insert(
            "claude".into(),
            vec![acct("work", "signed_in"), acct("alice", "signed_in"), bob_full],
        )
    })?;
    let issue = host.create_issue("Limited", "AC: done", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(
        lanes
            .with_state(|s| s.spawned.last().and_then(|sp| sp.account.clone()))?
            .as_deref(),
        Some("alice"),
        "default_account first"
    );
    rate_limit(&lanes, "alice")?;
    assert!(acted(
        &svc.drive_now(Some("demo"), "test")?,
        "rotated claude to account work"
    ));

    lanes.with_state(|s| {
        s.accounts.insert(
            "claude".into(),
            vec![acct("alice", "at_limit"), acct("work", "at_limit")],
        )
    })?;
    rate_limit(&lanes, "work")?;
    let before = spawned(&lanes)?;
    let waited = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&waited, "rotated"), "{waited:?}");
    assert_eq!(spawned(&lanes)?, before);
    assert_eq!(stalled_actions(&svc)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn a_lane_that_answers_its_nudge_is_nudged_again_before_any_respawn() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Answers", "AC: done", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    backdate(&svc, 1300)?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "nudged"));

    progress(&lanes, "drover: no output from this lane")?;
    svc.drive_now(Some("demo"), "test")?;
    backdate(&svc, 1300)?;
    progress(&lanes, "compiling...")?;
    let working = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&working, "silent"), "{working:?}");

    backdate(&svc, 1300)?;
    let quiet_again = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&quiet_again, "nudged"), "{quiet_again:?}");
    assert_eq!(stalled_actions(&svc)?, vec!["nudge", "nudge"]);
    assert_eq!(spawned(&lanes)?, 1, "never respawned");
    Ok(())
}

#[test]
fn output_that_only_echoes_the_nudge_does_not_save_a_silent_lane() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Echo", "AC: done", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    backdate(&svc, 1300)?;
    svc.drive_now(Some("demo"), "test")?;
    progress(&lanes, "drover: no output from this lane")?;
    svc.drive_now(Some("demo"), "test")?;
    svc.with_store_ro(|s| s.lane_watch_backdate_silence(LANE, 1300))??;
    let respawned = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&respawned, "closed for respawn"), "{respawned:?}");
    Ok(())
}

#[test]
fn a_respawned_lane_that_recovers_gets_its_respawn_budget_back() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_rounds: 1,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Hiccups", "AC: done", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    for round in 0..2 {
        backdate(&svc, 1300)?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "nudged"), "round {round}");
        backdate(&svc, 1300)?;
        let respawned = svc.drive_now(Some("demo"), "test")?;
        assert!(
            acted(&respawned, "closed for respawn 1/1"),
            "round {round}: {respawned:?}"
        );
        svc.drive_now(Some("demo"), "test")?;
        backdate(&svc, 1300)?;
        progress(&lanes, &format!("round {round} done"))?;
        svc.drive_now(Some("demo"), "test")?;
    }
    assert_eq!(stalled_actions(&svc)?, vec!["nudge", "respawn", "nudge", "respawn"]);
    Ok(())
}

#[test]
fn delayed_admission_after_each_stall_escalates_after_two_replacements() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_rounds: 2,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Quiet", "AC: done", &[])?;
    let dependency = host.create_issue("Open", "AC: done", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    let tick = || svc.drive_now(Some("demo"), "test");
    assert!(acted(&tick()?, "spawned impl lane"));
    for attempt in 1..=3 {
        tick()?;
        backdate(&svc, 1300)?;
        assert!(acted(&tick()?, "nudged"));
        backdate(&svc, 1300)?;
        if attempt == 3 {
            let exhausted = tick()?;
            assert!(
                acted(&exhausted, "stalled after 2 respawn(s), escalated ask"),
                "{exhausted:?}"
            );
            break;
        }
        svc.queue_set_blockers("demo", issue.number, &[dependency.number], "owner")?;
        let stopped = tick()?;
        assert!(
            acted(&stopped, &format!("closed for respawn {attempt}/2")),
            "{stopped:?}"
        );
        assert!(lanes.with_state(|s| s.lanes.is_empty())?, "{stopped:?}");
        tick()?;
        assert!(lanes.with_state(|s| s.lanes.is_empty())?);
        svc.queue_set_blockers("demo", issue.number, &[], "owner")?;
        let restarted = tick()?;
        assert!(acted(&restarted, "spawned impl lane"), "{restarted:?}");
    }
    assert_eq!(spawned(&lanes)?, 3);
    assert_eq!(
        stalled_actions(&svc)?,
        vec!["nudge", "respawn", "nudge", "respawn", "nudge", "escalate"]
    );
    Ok(())
}

#[test]
fn a_stall_retry_only_transfers_to_the_matching_replacement() -> Result<()> {
    use crate::db::ExpectedPrState;
    use crate::model::StallRetry;
    const FIX: &str = "drv-demo-1-fix";
    for (lane, pr, head, budget) in [
        (FIX, 2, "original", 2),
        ("drv-demo-1-review", 2, "original", 0),
        (FIX, 3, "original", 0),
        (FIX, 2, "moved", 0),
    ] {
        let store = Store::open_memory()?;
        let mut entry = store.queue_add("demo", 1, None, None, "test")?;
        let original = ExpectedPrState::from_entry(&entry);
        entry.stage = IssueStage::Fix;
        entry.pr_number = Some(pr);
        entry.head_sha = Some(head.into());
        entry.workflow.stall_retry = Some(StallRetry {
            lane: FIX.into(),
            pr: Some(2),
            head: Some("original".into()),
            respawns: 2,
        });
        assert!(store.queue_save_drive_expected(&entry, &original)?);
        store.lane_watch_resume(FIX, entry.updated_at, 1)?;
        store.lane_watch_set(FIX, entry.updated_at, true)?;
        entry.lane = Some(lane.into());
        entry.workflow.stall_retry = None;
        assert!(!store.queue_commit_spawn(&entry, &original, None, "test")?);
        let matched = ExpectedPrState::from_entry(&entry);
        assert!(store.queue_commit_spawn(&entry, &matched, None, "test")?);
        let first = store.lane_watch_observe(lane, "first", entry.updated_at, 1200)?;
        assert_eq!(first.respawns, budget);
        assert!(!first.nudged);
        assert!(store
            .queue_get("demo", 1)?
            .is_some_and(|e| e.workflow.stall_retry.is_none()));
    }
    Ok(())
}

#[test]
fn delayed_replacement_gets_its_own_silence_clock_and_the_remaining_stall_budget() -> Result<()> {
    use crate::liveness::{stall_step, StallStep};
    let store = Store::open_memory()?;
    let now = Store::now_ts();
    store.lane_watch_resume(LANE, now - 4000, 2)?;
    let first = store.lane_watch_observe(LANE, "started", now, 1200)?;
    assert_eq!(first.respawns, 2);
    assert_eq!(stall_step(&first, now, 1200, 2), StallStep::Fine);
    let echo = store.lane_watch_observe(LANE, "echo", now + 1, 1200)?;
    assert_eq!(stall_step(&echo, now + 1300, 1200, 2), StallStep::Nudge);
    store.lane_watch_set(LANE, now + 1300, true)?;
    let quiet = store.lane_watch_observe(LANE, "echo", now + 2600, 1200)?;
    assert_eq!(stall_step(&quiet, now + 2600, 1200, 2), StallStep::Escalate);
    let recovered = store.lane_watch_observe(LANE, "work", now + 2700, 1200)?;
    assert_eq!(recovered.respawns, 0);
    assert!(!recovered.nudged);
    Ok(())
}

#[test]
fn a_lane_name_let_go_of_any_other_way_starts_a_fresh_watch() -> Result<()> {
    let store = Store::open_memory()?;
    let now = Store::now_ts();
    store.lane_watch_observe(LANE, &fingerprint("running", ""), now, 1200)?;
    store.lane_watch_set(LANE, now, true)?;
    store.lane_watch_resume(LANE, now, 1)?;
    store.lane_watch_set(LANE, now, true)?;
    store.lane_watch_prune()?;
    let fresh = store.lane_watch_observe(LANE, &fingerprint("running", ""), now, 1200)?;
    assert!(!fresh.nudged);
    assert_eq!(fresh.respawns, 0);
    Ok(())
}

#[test]
fn provider_of_matches_shed_account_providers() {
    use crate::shed::provider_of;

    assert_eq!(provider_of("claude"), "claude");
    assert_eq!(provider_of("claude-acp"), "claude");
    assert_eq!(provider_of("codex"), "codex");
    assert_eq!(provider_of("codex-acp"), "codex");
    assert_eq!(provider_of("antigravity"), "antigravity-acp");
    assert_eq!(provider_of("antigravity-acp"), "antigravity-acp");
    assert_eq!(provider_of("  antigravity-acp  "), "antigravity-acp");
    assert_eq!(provider_of("gemini"), "gemini");
}

fn acct_used(name: &str, state: &str, used_pct: Option<u32>) -> AccountInfo {
    let mut a = acct(name, state);
    a.max_used_pct = used_pct;
    a
}

fn assert_antigravity_rotated_event_and_status(svc: &DroverService) -> Result<()> {
    let event = svc
        .recent_events(Some("demo"), 50)?
        .into_iter()
        .find(|e| e.kind == "account-rotated")
        .ok_or_else(|| anyhow!("no account-rotated event"))?;
    assert_eq!(
        event.data.get("provider").and_then(|v| v.as_str()),
        Some("antigravity-acp")
    );
    assert_eq!(event.data.get("from").and_then(|v| v.as_str()), Some("work"));
    assert_eq!(event.data.get("to").and_then(|v| v.as_str()), Some("work-syn"));

    let status = svc.status()?;
    let ag = status
        .accounts
        .iter()
        .find(|a| a.provider == "antigravity-acp")
        .ok_or_else(|| anyhow!("no antigravity-acp accounts in status"))?;
    assert_eq!(ag.active.as_deref(), Some("work-syn"));
    assert_eq!(ag.rotation, vec!["work".to_string(), "work-syn".to_string()]);
    assert_eq!(ag.accounts.len(), 3);
    Ok(())
}

fn run_antigravity_rotation(configured_agent: &str) -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        agent: configured_agent.into(),
        model: Some("gemini-4-neon".into()),
        effort: Some("high".into()),
        account: Some("work".into()),
        ..RepoConfig::default()
    })?;
    let set_accounts = |rows: Vec<AccountInfo>| lanes.with_state(|s| s.accounts.insert("antigravity-acp".into(), rows));
    set_accounts(vec![
        acct("default", "signed_out"),
        acct_used("work", "signed_in", Some(100)),
        acct_used("work-syn", "signed_in", Some(83)),
    ])?;

    let issue = host.create_issue("Antigravity quota", "AC: done", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    let last_spawn = || -> Result<crate::shed::SpawnSpec> {
        lanes
            .with_state(|s| s.spawned.last().cloned())?
            .ok_or_else(|| anyhow!("no spawn"))
    };
    assert_eq!(last_spawn()?.account.as_deref(), Some("work"));
    assert_eq!(last_spawn()?.effort.as_deref(), Some("high"));

    rate_limit(&lanes, "work")?;
    let rotated = svc.drive_now(Some("demo"), "test")?;
    assert!(
        acted(&rotated, "rotated antigravity-acp to account work-syn"),
        "{rotated:?}"
    );
    assert_eq!(last_spawn()?.account.as_deref(), Some("work-syn"));
    assert_eq!(last_spawn()?.effort.as_deref(), Some("high"));
    assert_antigravity_rotated_event_and_status(&svc)?;

    set_accounts(vec![
        acct("default", "signed_out"),
        acct_used("work", "signed_in", Some(5)),
        acct("work-syn", "at_limit"),
    ])?;
    rate_limit(&lanes, "work-syn")?;
    let wrapped = svc.drive_now(Some("demo"), "test")?;
    assert!(
        acted(&wrapped, "rotated antigravity-acp to account work"),
        "{wrapped:?}"
    );
    assert_eq!(last_spawn()?.account.as_deref(), Some("work"));
    Ok(())
}

#[test]
fn antigravity_lanes_look_up_and_rotate_antigravity_acp_accounts() -> Result<()> {
    for configured_agent in ["antigravity-acp", "antigravity"] {
        run_antigravity_rotation(configured_agent)?;
    }
    Ok(())
}

#[test]
fn bug_333_a_silent_or_rate_limited_lane_on_a_claimed_issue_is_closed_without_an_ask() -> Result<()> {
    for limited in [false, true] {
        let (svc, host, lanes) = demo_service(RepoConfig {
            max_rounds: 1,
            ..RepoConfig::default()
        })?;
        let issue = host.create_issue("Quiet", "AC: done", &[])?.number;
        svc.queue_add("demo", issue, "test")?;
        svc.drive_now(Some("demo"), "test")?;
        svc.queue_claim("demo", issue, "t3-code", None, true, "test")?;
        if limited {
            lanes.with_state(|s| {
                s.accounts
                    .insert("claude".into(), vec![acct("a", "at_limit"), acct("b", "signed_in")])
            })?;
            rate_limit(&lanes, "a")?;
        } else {
            svc.drive_now(Some("demo"), "test")?;
            backdate(&svc, 1300)?;
            assert!(acted(&svc.drive_now(Some("demo"), "test")?, "nudged"));
            backdate(&svc, 1300)?;
        }
        let reports = svc.drive_now(Some("demo"), "test")?;
        let why = if limited {
            "rotated"
        } else {
            "on a claimed issue, closed"
        };
        assert!(acted(&reports, why), "{reports:?}");
        let entry = svc
            .with_store_ro(|s| s.queue_get("demo", issue))??
            .ok_or_else(|| anyhow!("entry gone"))?;
        assert_eq!(
            (entry.stage, entry.lane),
            (IssueStage::Queued, None),
            "limited={limited}"
        );
        assert!(svc.list_asks(Some("demo"), true)?.is_empty(), "limited={limited}");
        assert_eq!(spawned(&lanes)?, 1);
    }
    Ok(())
}
