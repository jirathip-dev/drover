use super::demo_service;
use crate::config::RepoConfig;
use crate::db::Store;
use crate::drive::claim::{merged_pr_reason, open_pr_reason};
use crate::host::RepoHost;
use crate::model::{claim_wait_reason, parse_claim_ttl, IssueStage, QueueEntry, DEFAULT_CLAIM_TTL_SECS};
use crate::service::DroverService;
use crate::shed::LaneRunner;
use crate::waiting::WaitKind;
use anyhow::{anyhow, Result};

fn open_issue_pr(
    host: &crate::host::fake::FakeHost,
    issue: u64,
    title: &str,
    head: &str,
) -> Result<crate::model::HostPr> {
    let pr = host.create_pr(title, &format!("Closes #{issue}"), head, "staging")?;
    host.with_state(|s| {
        if let Some(p) = s.prs.get_mut(&pr.number) {
            p.issue = Some(issue);
        }
    })?;
    host.get_pr(pr.number)
}

pub(super) fn entry(svc: &DroverService, issue: u64) -> Result<QueueEntry> {
    svc.with_store_ro(|s| s.queue_get("demo", issue))??
        .ok_or_else(|| anyhow!("missing entry #{issue}"))
}

pub(super) fn expire(svc: &DroverService, issue: u64) -> Result<()> {
    let mut e = entry(svc, issue)?;
    e.claimed_until = Some(Store::now_ts() - 10);
    svc.with_store_ro(|s| s.queue_upsert(&e))?
}

#[test]
fn parse_claim_ttl_accepts_durations_and_refuses_zero() -> Result<()> {
    assert_eq!(parse_claim_ttl("4h")?, DEFAULT_CLAIM_TTL_SECS);
    assert_eq!(parse_claim_ttl("30m")?, 1800);
    assert_eq!(parse_claim_ttl("3600s")?, 3600);
    assert_eq!(parse_claim_ttl("90")?, 90);
    assert!(parse_claim_ttl("0").is_err());
    assert!(parse_claim_ttl("0h").is_err());
    assert!(parse_claim_ttl("nope").is_err());
    Ok(())
}

#[test]
fn claiming_queued_and_unqueued_issues_prevents_drive_from_spawning_lanes() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let i1 = host.create_issue("Unqueued issue", "body", &[])?;
    let i2 = host.create_issue("Queued issue", "body", &[])?;

    let c1 = svc.queue_claim("demo", i1.number, "t3-code", None, false, "cli")?;
    assert_eq!(c1.stage, IssueStage::Queued);
    assert_eq!(c1.claimed_by.as_deref(), Some("t3-code"));
    let until1 = c1.claimed_until.ok_or_else(|| anyhow!("missing claimed_until"))?;
    assert!(until1 > Store::now_ts() + 14_000);
    assert_eq!(
        c1.waiting.as_deref(),
        Some(claim_wait_reason("t3-code", until1).as_str())
    );

    svc.queue_add("demo", i2.number, "cli")?;
    let c2 = svc.queue_claim("demo", i2.number, "claude", Some(1800), false, "cli")?;
    assert_eq!(c2.claimed_by.as_deref(), Some("claude"));

    let waiting = svc.waiting(Some("demo"))?;
    assert_eq!(waiting.len(), 2);
    assert!(waiting.iter().all(|w| w.kind == WaitKind::Claimed));

    svc.drive_now(Some("demo"), "daemon")?;
    assert_eq!(lanes.list_lanes(None)?, Vec::<crate::model::LaneInfo>::new());

    let evs = svc.recent_events(Some("demo"), 20)?;
    assert!(evs.iter().any(|e| {
        e.kind == "claimed"
            && e.issue == Some(i1.number)
            && e.data.get("claimed_by").and_then(|v| v.as_str()) == Some("t3-code")
            && e.data.get("claimed_until").and_then(serde_json::Value::as_i64) == Some(until1)
    }));

    let released = svc.queue_unclaim("demo", i1.number, Some("t3-code"), false, "cli")?;
    assert_eq!(released.stage, IssueStage::Queued);
    assert_eq!(released.claimed_by, None);
    assert_eq!(released.claimed_until, None);
    assert_eq!(released.waiting, None);

    svc.drive_now(Some("demo"), "daemon")?;
    let active = lanes.list_lanes(None)?;
    assert_eq!(active.len(), 1);
    assert_eq!(active.first().and_then(|l| l.issue), Some(i1.number));
    Ok(())
}

#[test]
fn duplicate_claim_by_different_actor_refused_and_same_actor_renews() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Claim lease test", "body", &[])?;

    assert!(svc
        .queue_claim("demo", issue.number, "  ", Some(60), false, "cli")
        .is_err());
    assert!(svc
        .queue_claim("demo", issue.number, "alice", Some(0), false, "cli")
        .is_err());

    let first = svc.queue_claim("demo", issue.number, "alice", Some(60), false, "cli")?;
    let first_until = first.claimed_until.ok_or_else(|| anyhow!("missing claimed_until"))?;

    let dup = svc.queue_claim("demo", issue.number, "bob", Some(600), false, "cli");
    assert!(dup.is_err());

    let wrong_unclaim = svc.queue_unclaim("demo", issue.number, Some("bob"), false, "cli");
    assert!(wrong_unclaim.is_err());

    let renewed = svc.queue_claim("demo", issue.number, "alice", Some(3600), false, "cli")?;
    let renewed_until = renewed.claimed_until.ok_or_else(|| anyhow!("missing claimed_until"))?;
    assert!(renewed_until > first_until);
    assert_eq!(renewed.claimed_by.as_deref(), Some("alice"));

    let forced = svc.queue_claim("demo", issue.number, "bob", Some(600), true, "cli")?;
    assert_eq!(forced.claimed_by.as_deref(), Some("bob"));

    let forced_unclaim = svc.queue_unclaim("demo", issue.number, Some("alice"), true, "cli")?;
    assert_eq!(forced_unclaim.claimed_by, None);
    assert_eq!(forced_unclaim.claimed_until, None);
    assert!(svc.queue_unclaim("demo", issue.number, None, false, "cli").is_err());
    Ok(())
}

#[test]
fn claiming_issue_with_active_lane_or_open_pr_refused_without_force() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let i1 = host.create_issue("Active lane issue", "body", &[])?;
    let i2 = host.create_issue("Open PR issue", "body", &[])?;
    let pr2 = open_issue_pr(&host, i2.number, "Fix open PR issue", "drover/issue-2")?;

    svc.queue_add("demo", i1.number, "cli")?;
    svc.drive_now(Some("demo"), "daemon")?;
    assert_eq!(lanes.list_lanes(None)?.len(), 1);

    let err_lane = svc.queue_claim("demo", i1.number, "t3-code", Some(600), false, "cli");
    assert!(err_lane.is_err());

    let err_pr = svc.queue_claim("demo", i2.number, "t3-code", Some(600), false, "cli");
    assert!(err_pr.is_err(), "expected open PR #{} to block claim", pr2.number);

    let forced_pr = svc.queue_claim("demo", i2.number, "t3-code", Some(600), true, "cli")?;
    assert_eq!(forced_pr.claimed_by.as_deref(), Some("t3-code"));
    Ok(())
}

#[test]
fn claim_ttl_expiry_returns_to_queued_without_pr_and_holds_when_open_pr_exists() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        max_in_flight: 1,
        ..RepoConfig::default()
    })?;
    let i_no_pr = host.create_issue("Expired without PR", "body", &[])?;
    let i_with_pr = host.create_issue("Expired with PR", "body", &[])?;
    let open_pr = open_issue_pr(&host, i_with_pr.number, "Outside work", "issue-2")?;

    svc.queue_claim("demo", i_no_pr.number, "t3-code", Some(60), false, "cli")?;
    svc.queue_claim("demo", i_with_pr.number, "t3-code", Some(60), true, "cli")?;

    expire(&svc, i_no_pr.number)?;
    expire(&svc, i_with_pr.number)?;

    svc.drive_now(Some("demo"), "daemon")?;

    let e_no_pr = entry(&svc, i_no_pr.number)?;
    assert_eq!(e_no_pr.claimed_by, None);
    assert_eq!(e_no_pr.claimed_until, None);
    assert_eq!(e_no_pr.stage, IssueStage::Impl);

    let e_with_pr = entry(&svc, i_with_pr.number)?;
    assert_eq!(e_with_pr.claimed_by.as_deref(), Some("t3-code"));
    assert_eq!(e_with_pr.lane, None);
    assert_eq!(e_with_pr.waiting, Some(open_pr_reason(&open_pr)));

    let active = lanes.list_lanes(None)?;
    assert_eq!(active.len(), 1);
    assert_eq!(active.first().and_then(|l| l.issue), Some(i_no_pr.number));

    let evs = svc.recent_events(Some("demo"), 30)?;
    assert!(evs
        .iter()
        .any(|e| e.kind == "claim-expired" && e.issue == Some(i_no_pr.number)));
    assert!(!evs
        .iter()
        .any(|e| e.kind == "claim-expired" && e.issue == Some(i_with_pr.number)));
    Ok(())
}

#[test]
fn an_expired_claim_never_restarts_work_that_landed_outside() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Landed outside", "body", &[])?.number;
    svc.queue_claim("demo", issue, "t3-code", None, false, "cli")?;
    let pr = open_issue_pr(&host, issue, "Outside work", "outside")?.number;
    host.with_state(|s| s.prs.get_mut(&pr).map(|p| p.state = "merged".into()))?;
    expire(&svc, issue)?;

    svc.drive_now(Some("demo"), "daemon")?;
    let held = entry(&svc, issue)?;
    assert_eq!(held.waiting, Some(merged_pr_reason(pr)));
    assert_eq!(held.claimed_by.as_deref(), Some("t3-code"));
    assert!(svc.waiting(Some("demo"))?.iter().all(|w| w.kind == WaitKind::Claimed));

    let listed = host.with_state(|s| s.list_prs_calls)?;
    svc.drive_now(Some("demo"), "daemon")?;
    assert_eq!(entry(&svc, issue)?.waiting, Some(merged_pr_reason(pr)));
    assert_eq!(host.with_state(|s| s.list_prs_calls)?, listed);
    assert!(svc
        .waiting(Some("demo"))?
        .iter()
        .all(|w| w.next.as_deref().is_some_and(|c| c.ends_with("--force"))));

    host.close_issue(issue)?;
    svc.drive_now(Some("demo"), "daemon")?;
    let settled = entry(&svc, issue)?;
    assert_eq!((settled.stage, settled.claimed_by), (IssueStage::Closed, None));
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 0);
    let events = svc.recent_events(Some("demo"), 20)?;
    assert!(events
        .iter()
        .any(|e| e.kind == "claim-expired" && e.data.get("issue_closed") == Some(&true.into())));
    Ok(())
}

#[test]
fn a_fork_pr_holds_a_claim_and_a_tracked_draft_does_not_block_one() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let forked = host.create_issue("Fork work", "body", &[])?.number;
    let pr = open_issue_pr(&host, forked, "Outside work", "patch-1")?.number;
    host.with_state(|s| s.prs.get_mut(&pr).map(|p| p.same_repo = false))?;
    let refused = svc.queue_claim("demo", forked, "t3-code", None, false, "cli");
    assert!(refused.is_err_and(|e| e.to_string().contains(&format!("open PR #{pr}"))));
    svc.queue_claim("demo", forked, "t3-code", None, true, "cli")?;
    expire(&svc, forked)?;
    svc.drive_now(Some("demo"), "daemon")?;
    let held = entry(&svc, forked)?.waiting.unwrap_or_default();
    assert!(
        held.contains(&format!("open PR #{pr}")) && held.contains("fork"),
        "{held}"
    );
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 0);

    let drafted = host.create_issue("Draft work", "body", &[])?.number;
    let draft = open_issue_pr(&host, drafted, "Draft work", "draft-1")?.number;
    host.with_state(|s| s.prs.get_mut(&draft).map(|p| p.draft = true))?;
    svc.queue_add_from_pr("demo", drafted, draft, "cli")?;
    let claimed = svc.queue_claim("demo", drafted, "t3-code", None, false, "cli")?;
    assert_eq!((claimed.pr_number, claimed.pr_draft), (Some(draft), true));
    Ok(())
}

#[test]
fn queue_add_from_pr_on_claimed_issue_clears_claim_and_enters_review_flow() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Handoff from external agent", "body", &[])?;

    let claimed = svc.queue_claim("demo", issue.number, "t3-code", Some(3600), false, "cli")?;
    assert_eq!(claimed.claimed_by.as_deref(), Some("t3-code"));

    let pr = open_issue_pr(&host, issue.number, "Implement handoff", "issue-1")?;

    let adopted = svc.queue_add_from_pr("demo", issue.number, pr.number, "cli")?;
    assert_eq!(adopted.claimed_by, None);
    assert_eq!(adopted.claimed_until, None);
    assert_eq!(adopted.waiting, None);
    assert_eq!(adopted.pr_number, Some(pr.number));
    assert_eq!(adopted.stage, IssueStage::Queued);

    let evs = svc.recent_events(Some("demo"), 20)?;
    assert!(evs.iter().any(|e| {
        e.kind == "unclaimed"
            && e.issue == Some(issue.number)
            && e.data.get("reason").and_then(|v| v.as_str()) == Some("from-pr")
    }));
    assert!(evs
        .iter()
        .any(|e| e.kind == "pr-adopted" && e.issue == Some(issue.number)));

    svc.drive_now(Some("demo"), "daemon")?;
    let after_check = entry(&svc, issue.number)?;
    assert_eq!(after_check.stage, IssueStage::Checking);
    assert_eq!(after_check.claimed_by, None);

    svc.drive_now(Some("demo"), "daemon")?;
    let after_review = entry(&svc, issue.number)?;
    assert_eq!(after_review.stage, IssueStage::Review);
    assert!(after_review.lane.as_deref().is_some_and(|l| l.contains("review")));
    Ok(())
}

#[test]
fn v1_sqlite_db_migrates_to_add_claim_columns() -> Result<()> {
    let path = std::env::temp_dir().join(format!("drover-claim-migrate-test-{}.db", std::process::id()));
    drop(std::fs::remove_file(&path));
    {
        let conn = rusqlite::Connection::open(&path)?;
        conn.execute_batch(
            "PRAGMA user_version = 1;
            CREATE TABLE queue_items (
                repo TEXT NOT NULL, issue INTEGER NOT NULL, position INTEGER NOT NULL,
                stage TEXT NOT NULL DEFAULT 'queued', round INTEGER NOT NULL DEFAULT 0,
                blocked_by TEXT NOT NULL DEFAULT '[]', lane TEXT, pr_number INTEGER, pr_url TEXT,
                pr_draft INTEGER NOT NULL DEFAULT 0, issue_url TEXT, title TEXT, head_sha TEXT,
                failed_heads TEXT NOT NULL DEFAULT '[]', last_verdict TEXT, waiting TEXT,
                updated_at INTEGER NOT NULL, workflow TEXT NOT NULL DEFAULT '{}',
                PRIMARY KEY (repo, issue)
            );
            INSERT INTO queue_items (repo, issue, position, updated_at) VALUES ('demo', 7, 10, 0);
            CREATE TABLE agent_keys (
                name TEXT PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL, revoked_at INTEGER
            );
            INSERT INTO agent_keys (name, token_hash, created_at) VALUES ('old', 'x', 0);",
        )?;
    }
    let store = Store::open(&path)?;
    let loaded = store.queue_get("demo", 7)?.ok_or_else(|| anyhow!("v1 row missing"))?;
    assert_eq!(loaded.claimed_by, None);
    assert_eq!(loaded.claimed_until, None);
    assert!(store.list_agent_keys()?.iter().all(|k| k.name == "old" && !k.read_only));
    assert_eq!(store.list_agent_keys()?.len(), 1);

    let (claimed, _) = store.queue_claim_with_event("demo", 7, None, None, "t3-code", Some(600), false, None, "cli")?;
    assert_eq!(claimed.claimed_by.as_deref(), Some("t3-code"));
    assert!(claimed.claimed_until.is_some());
    drop(store);
    drop(std::fs::remove_file(&path));
    Ok(())
}

fn retry_state(e: &QueueEntry) -> (IssueStage, Option<&str>, u32, Option<i64>) {
    (
        e.stage,
        e.lane.as_deref(),
        e.workflow.impl_attempts,
        e.workflow.impl_retry_after,
    )
}

#[test]
fn bug_333_a_takeover_in_either_order_frees_the_slot_and_hands_off_without_an_ask() -> Result<()> {
    for claim_first in [false, true] {
        for exited in [false, true] {
            let case = format!("claim_first={claim_first} exited={exited}");
            let (svc, host, lanes) = demo_service(RepoConfig {
                max_in_flight: 1,
                max_rounds: 1,
                ..RepoConfig::default()
            })?;
            let taken = host.create_issue("Taken over", "body", &[])?.number;
            let next = host.create_issue("Next in line", "body", &[])?.number;
            svc.queue_add("demo", taken, "cli")?;
            svc.queue_add("demo", next, "cli")?;
            svc.drive_now(Some("demo"), "daemon")?;
            let lane = entry(&svc, taken)?.lane.ok_or_else(|| anyhow!("no lane: {case}"))?;
            let claim = || svc.queue_claim("demo", taken, "t3-code", None, true, "cli");
            if claim_first {
                claim()?;
                svc.drive_now(Some("demo"), "daemon")?;
                assert_eq!(entry(&svc, taken)?.lane.as_deref(), Some(lane.as_str()), "{case}");
            }
            if exited {
                lanes.finish_lane(&lane, 137, "killed")?;
            } else {
                lanes.kill_lane(&lane)?;
            }
            if !claim_first {
                claim()?;
            }

            svc.drive_now(Some("demo"), "daemon")?;
            let held = entry(&svc, taken)?;
            assert_eq!(retry_state(&held), (IssueStage::Queued, None, 0, None), "{case}");
            assert_eq!(held.claimed_by.as_deref(), Some("t3-code"), "{case}");
            assert_eq!(entry(&svc, next)?.stage, IssueStage::Impl, "{case}");
            assert!(svc.list_asks(Some("demo"), true)?.is_empty(), "{case}");

            let pr = open_issue_pr(&host, taken, "Outside work", "outside")?.number;
            svc.queue_add_from_pr("demo", taken, pr, "cli")?;
            svc.drive_now(Some("demo"), "daemon")?;
            assert_eq!(entry(&svc, taken)?.stage, IssueStage::Checking, "{case}");
        }
    }
    Ok(())
}

#[test]
fn bug_333_a_claimed_lane_that_ends_never_costs_a_round_or_opens_an_ask() -> Result<()> {
    for (stage, tracked) in [
        (IssueStage::Design, false),
        (IssueStage::Review, true),
        (IssueStage::Verify, true),
    ] {
        let (svc, host, lanes) = demo_service(RepoConfig {
            max_rounds: 1,
            ..RepoConfig::default()
        })?;
        let issue = host.create_issue("Taken over", "body", &[])?.number;
        svc.queue_add("demo", issue, "cli")?;
        let mut e = entry(&svc, issue)?;
        if tracked {
            let pr = open_issue_pr(&host, issue, "Work", "drover/issue-1")?;
            e.pr_number = Some(pr.number);
            e.head_sha = Some(pr.head_sha);
        }
        e.stage = stage;
        let lane = format!("drv-demo-{issue}-{}", stage.as_str());
        e.lane = Some(lane.clone());
        svc.with_store(|s| s.queue_upsert(&e))?;
        lanes.with_state(|s| {
            s.lanes.insert(
                lane.clone(),
                crate::model::LaneInfo {
                    name: lane.clone(),
                    repo: Some("demo".into()),
                    issue: Some(issue),
                    role: Some(stage.as_str().into()),
                    state: "exited".into(),
                    ..crate::model::LaneInfo::default()
                },
            )
        })?;
        svc.queue_claim("demo", issue, "t3-code", None, true, "cli")?;

        svc.drive_now(Some("demo"), "daemon")?;
        let held = entry(&svc, issue)?;
        let expected = if tracked { stage } else { IssueStage::Queued };
        assert_eq!((held.stage, held.lane, held.round), (expected, None, 0));
        assert!(svc.list_asks(Some("demo"), true)?.is_empty(), "{}", stage.as_str());
    }
    Ok(())
}

#[test]
fn bug_333_a_merge_that_lands_during_a_claim_is_recorded_and_ends_the_claim() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let (issue, pr) = super::review_findings::ready_for_merge(&svc, &host, "Late merge")?;
    host.with_state(|s| s.defer_merge = Some("merge unconfirmed".into()))?;
    svc.drive_now(Some("demo"), "daemon")?;
    let before_claim = entry(&svc, issue)?;
    assert!(before_claim.workflow.pending_merge.is_some());
    svc.queue_claim("demo", issue, "t3-code", None, true, "cli")?;
    assert!(!svc.with_store(|s| s.queue_save_drive(&before_claim))?);

    svc.drive_now(Some("demo"), "daemon")?;
    assert_eq!(entry(&svc, issue)?.claimed_by.as_deref(), Some("t3-code"));
    host.with_state(|s| s.prs.get_mut(&pr.number).map(|p| p.state = "merged".into()))?;
    svc.drive_now(Some("demo"), "daemon")?;
    let merged = entry(&svc, issue)?;
    assert_eq!(
        (merged.stage, merged.claimed_by, merged.claimed_until),
        (IssueStage::Merged, None, None)
    );
    let events = svc.recent_events(Some("demo"), 50)?;
    assert_eq!(events.iter().filter(|e| e.kind == "merged").count(), 1);

    let (racing, _) = super::review_findings::ready_for_merge(&svc, &host, "Racing merge")?;
    let mut landed = entry(&svc, racing)?;
    svc.queue_claim("demo", racing, "t3-code", None, true, "cli")?;
    landed.stage = IssueStage::Merged;
    assert!(svc.with_store(|s| s.queue_save_drive(&landed))?);
    let landed = entry(&svc, racing)?;
    assert_eq!((landed.stage, landed.claimed_by), (IssueStage::Merged, None));
    Ok(())
}

fn refusal<T>(outcome: Result<T>) -> String {
    outcome.err().map_or_default(|e| format!("{e:#}"))
}

#[test]
fn bug_333_releasing_a_claim_on_landed_work_settles_it_and_starts_no_lane() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Landed outside", "body", &[])?.number;
    svc.queue_claim("demo", issue, "t3-code", None, false, "cli")?;
    let pr = open_issue_pr(&host, issue, "Outside work", "outside")?.number;
    host.with_state(|s| s.prs.get_mut(&pr).map(|p| p.state = "merged".into()))?;

    let refused = refusal(svc.queue_unclaim("demo", issue, Some("t3-code"), false, "cli"));
    assert!(
        refused.contains(&format!("merged PR #{pr}")) && refused.contains("--force"),
        "{refused}"
    );
    host.close_issue(issue)?;
    host.with_state(|s| s.fail_get_issue.insert(issue))?;
    let unread = refusal(svc.queue_unclaim("demo", issue, Some("t3-code"), true, "cli"));
    assert!(unread.contains("can't read the issue"), "{unread}");
    assert_eq!(entry(&svc, issue)?.claimed_by.as_deref(), Some("t3-code"));
    host.with_state(|s| s.fail_get_issue.clear())?;

    let released = svc.queue_unclaim("demo", issue, Some("t3-code"), false, "cli")?;
    assert_eq!((released.stage, released.claimed_by), (IssueStage::Closed, None));
    svc.drive_now(Some("demo"), "daemon")?;
    assert_eq!(entry(&svc, issue)?.stage, IssueStage::Closed);
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 0);
    let events = svc.recent_events(Some("demo"), 20)?;
    assert!(events
        .iter()
        .any(|e| e.kind == "unclaimed" && e.data.get("issue_closed") == Some(&true.into())));
    Ok(())
}

struct Release {
    case: &'static str,
    state: &'static str,
    same_repo: bool,
    host_links: bool,
    roles: &'static [&'static str],
    prepare: fn(&mut QueueEntry),
    tracked_by_other: bool,
    refused: bool,
}

const RELEASE: Release = Release {
    case: "fresh entry",
    state: "open",
    same_repo: true,
    host_links: true,
    roles: &[],
    prepare: |_| {},
    tracked_by_other: false,
    refused: false,
};

fn failed_once(e: &mut QueueEntry) {
    e.workflow.impl_attempts = 1;
}

fn second_round(e: &mut QueueEntry) {
    e.round = 1;
}

fn wants_fresh_pr(e: &mut QueueEntry) {
    e.workflow.skip_auto_adopt = true;
}

fn spiked(e: &mut QueueEntry) {
    e.workflow.spike = Some(crate::model::SpikeState::default());
}

fn check_release(r: &Release) -> Result<()> {
    let case = format!("{} state={} host_links={}", r.case, r.state, r.host_links);
    let mut cfg = RepoConfig::default();
    for role in r.roles {
        cfg.roles.push((*role).into());
        cfg.role_labels.insert((*role).into(), vec!["*".into()]);
    }
    let (svc, host, lanes) = demo_service(cfg)?;
    let issue = host.create_issue("Outside work", "body", &[])?.number;
    let other = host.create_issue("Neighbour", "body", &[])?.number;
    svc.queue_claim("demo", issue, "t3-code", None, false, "cli")?;
    let mut claimed = entry(&svc, issue)?;
    (r.prepare)(&mut claimed);
    svc.with_store(|s| s.queue_upsert(&claimed))?;
    let pr = open_issue_pr(&host, issue, "Outside work", "outside")?.number;
    host.with_state(|s| {
        s.prs.get_mut(&pr).map(|p| {
            p.state = r.state.into();
            p.same_repo = r.same_repo;
            p.issue = p.issue.filter(|_| r.host_links);
        })
    })?;
    if r.tracked_by_other {
        svc.queue_add_from_pr("demo", other, pr, "cli")?;
    }

    let plain = svc.queue_unclaim("demo", issue, None, false, "cli");
    assert_eq!(plain.is_err(), r.refused, "{case}: {plain:?}");
    if r.refused {
        assert_eq!(entry(&svc, issue)?.claimed_by.as_deref(), Some("t3-code"), "{case}");
        let forced = svc.queue_unclaim("demo", issue, None, true, "cli")?;
        assert_eq!((forced.stage, forced.claimed_by), (IssueStage::Queued, None), "{case}");
    }
    svc.drive_now(Some("demo"), "daemon")?;
    let started = lanes.list_lanes(None)?.iter().any(|l| l.issue == Some(issue));
    assert_eq!(started, r.refused || r.state == "closed", "{case}");
    let adopted = (!started).then_some(pr);
    assert_eq!(entry(&svc, issue)?.pr_number, adopted, "{case}");
    Ok(())
}

#[test]
fn bug_333_releasing_a_claim_beside_an_outside_pr_needs_force_unless_drover_adopts_it() -> Result<()> {
    for (state, same_repo, refused) in [
        ("open", true, false),
        ("open", false, true),
        ("merged", true, true),
        ("closed", true, false),
    ] {
        check_release(&Release {
            state,
            same_repo,
            refused,
            ..RELEASE
        })?;
    }
    for (case, prepare, host_links, refused) in [
        ("fresh entry", RELEASE.prepare, false, false),
        ("failed impl lane", failed_once, true, false),
        ("failed impl lane", failed_once, false, true),
        ("later round", second_round, true, false),
        ("later round", second_round, false, true),
        ("fresh PR wanted", wants_fresh_pr, true, true),
        ("fresh PR wanted", wants_fresh_pr, false, true),
        ("spike", spiked, true, true),
    ] {
        check_release(&Release {
            case,
            host_links,
            prepare,
            refused,
            ..RELEASE
        })?;
    }
    check_release(&Release {
        case: "tracked by another issue",
        host_links: false,
        tracked_by_other: true,
        refused: true,
        ..RELEASE
    })?;
    check_release(&Release {
        case: "design lane due first",
        roles: &["design"],
        refused: true,
        ..RELEASE
    })
}

#[test]
fn bug_333_an_expired_claim_beside_an_open_pr_points_at_the_handoff_not_at_a_second_lane() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Taken over", "body", &[])?.number;
    svc.queue_claim("demo", issue, "t3-code", None, false, "cli")?;
    let mut failed = entry(&svc, issue)?;
    failed_once(&mut failed);
    svc.with_store(|s| s.queue_upsert(&failed))?;
    let pr = host
        .create_pr("Outside work", &format!("Closes #{issue}"), "outside", "staging")?
        .number;
    expire(&svc, issue)?;
    svc.drive_now(Some("demo"), "daemon")?;
    let next: Vec<_> = svc.waiting(Some("demo"))?.into_iter().map(|w| w.next).collect();
    assert_eq!(next, [Some(format!("drover queue add demo {issue} --from-pr {pr}"))]);

    svc.queue_add_from_pr("demo", issue, pr, "cli")?;
    svc.drive_now(Some("demo"), "daemon")?;
    assert_eq!(entry(&svc, issue)?.pr_number, Some(pr));
    assert_eq!(lanes.with_state(|s| s.spawned.len())?, 0);
    Ok(())
}

#[test]
fn bug_333_releasing_a_claim_on_a_closed_issue_leaves_parked_and_tracked_work_alone() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let parked = host.create_issue("Parked", "body", &[])?.number;
    let tracked = host.create_issue("Tracked", "body", &[])?.number;
    svc.queue_add("demo", parked, "cli")?;
    svc.queue_set_parked("demo", parked, true, "cli")?;
    let pr = open_issue_pr(&host, tracked, "Tracked", "outside")?.number;
    svc.queue_add_from_pr("demo", tracked, pr, "cli")?;
    for issue in [parked, tracked] {
        svc.queue_claim("demo", issue, "t3-code", None, true, "cli")?;
        host.close_issue(issue)?;
        let before = entry(&svc, issue)?;
        let released = svc.queue_unclaim("demo", issue, None, false, "cli")?;
        assert_eq!(
            (released.stage, released.pr_number, released.claimed_by),
            (before.stage, before.pr_number, None)
        );
    }
    Ok(())
}

#[test]
fn bug_333_triage_leaves_an_actively_claimed_issue_alone() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("follow-up: [bug] taken", "body", &[])?.number;
    svc.queue_claim("demo", issue, "t3-code", None, false, "cli")?;
    let label = || svc.triage_label("demo", issue, &["bug".to_string()], "cli");
    let refused = refusal(label());
    assert!(refused.contains("claimed by t3-code"), "{refused}");
    let gathered = svc.triage_gather("demo", "cli")?;
    assert_eq!((gathered.changed.len(), gathered.left.len()), (0, 1), "{gathered:?}");
    expire(&svc, issue)?;
    label()?;
    Ok(())
}
