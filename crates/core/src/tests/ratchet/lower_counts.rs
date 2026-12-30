use super::{acted, demo_service_with, events, finish, set_pr_head, RatchetWorktree};
use crate::config::RepoConfig;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{CheckState, HostPr};
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Context, Result};
use serde_json::json;
use std::sync::Arc;

fn asked(name: &str) -> Result<(DroverService, FakeHost, Arc<FakeLaneRunner>, HostPr)> {
    let wt = Arc::new(RatchetWorktree::new(name, &[("kani-proofs", 27.0, 24.0)])?);
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let issue = crate::tests::queued(&svc, &host, "remove an unused law", "")?;
    svc.drive_now(Some("demo"), "test")?;
    let body = format!("Fixes #{}", issue.number);
    let pr = host.create_pr("remove it", &body, "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(
        acted(&reports, "asked the owner about lower counts (kani-proofs 27 → 24)"),
        "{reports:?}"
    );
    assert!(
        svc.drive_now(Some("demo"), "test")?
            .iter()
            .all(|r| r.actions.is_empty()),
        "it waits"
    );
    Ok((svc, host, lanes, pr))
}

fn answer(svc: &DroverService, answer: &str) -> Result<()> {
    let ask = svc
        .list_asks(Some("demo"), true)?
        .into_iter()
        .next()
        .context("no question")?;
    svc.answer_ask(&ask.id, answer, "owner")?;
    Ok(())
}

#[test]
fn issue_569_an_approved_drop_goes_on_to_review_and_merges() -> Result<()> {
    let (svc, _host, lanes, _pr) = asked("counts-yes")?;
    answer(&svc, "approve")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
    finish(&lanes, "drv-demo-1-review", "VERDICT: PASS")?;
    let merged = acted(&svc.drive_now(Some("demo"), "test")?, "merged PR")
        || acted(&svc.drive_now(Some("demo"), "test")?, "merged PR");
    assert!(merged);
    assert_eq!(events(&svc, "checks-pass")?.len(), 1, "no second check is needed");
    assert_eq!(events(&svc, "ratchet-recount")?.len(), 1);
    assert_eq!(svc.list_asks(Some("demo"), false)?.len(), 1);
    Ok(())
}

#[test]
fn issue_569_a_rejected_drop_comes_back_as_a_fix_round() -> Result<()> {
    let (svc, _host, _lanes, _pr) = asked("counts-no")?;
    answer(&svc, "reject")?;
    let failed = events(&svc, "checks-fail")?;
    let tail = failed.first().map_or_default(|e| e["tail"].to_string());
    assert!(tail.contains("kani-proofs 27 → 24: the owner said no"), "{tail}");
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spawned fix round 1"), "{reports:?}");
    Ok(())
}

#[test]
fn issue_569_a_no_that_the_host_did_not_take_still_starts_a_fix_round() -> Result<()> {
    let (svc, host, _lanes, pr) = asked("counts-no-host")?;
    let posted = |host: &FakeHost| host.with_state(|s| s.checks.get(&pr.head_sha).copied());
    host.with_state(|s| s.fail_commit_status = true)?;
    answer(&svc, "reject")?;
    assert_eq!(
        posted(&host)?,
        Some(CheckState::Pass),
        "the old green status is still there"
    );
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spawned fix round 1"), "{reports:?}");
    assert!(acted(&reports, "failed to post the owner's no"), "{reports:?}");
    assert_eq!(posted(&host)?, Some(CheckState::Pass));
    host.with_state(|s| s.fail_commit_status = false)?;
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(
        posted(&host)?,
        Some(CheckState::Fail),
        "it is posted once the host is back"
    );
    Ok(())
}

#[test]
fn issue_569_a_commit_checked_for_another_issue_gets_its_own_check_and_question() -> Result<()> {
    let (svc, host, lanes, old) = asked("counts-moved")?;
    let issue = crate::tests::queued(&svc, &host, "the right issue", "")?.number;
    host.with_state(|s| s.prs.get_mut(&old.number).map(|pr| pr.state = "closed".into()))?;
    svc.drive_now(Some("demo"), "test")?;
    let (body, branch) = (format!("Fixes #{issue}"), format!("drover/issue-{issue}"));
    let pr = host.create_pr("remove it", &body, &branch, "staging")?;
    set_pr_head(&host, pr.number, &old.head_sha)?;
    finish(&lanes, &format!("drv-demo-{issue}-impl"), "done")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "asked the owner about lower counts"), "{reports:?}");
    assert!(!acted(&reports, "spawned review"), "{reports:?}");
    let asks = svc.list_asks(Some("demo"), true)?;
    let ask = asks.iter().find(|a| a.issue == Some(issue)).context("no question")?;
    svc.answer_ask(&ask.id, "approve", "owner")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
    finish(&lanes, &format!("drv-demo-{issue}-review"), "VERDICT: PASS")?;
    let merged = acted(&svc.drive_now(Some("demo"), "test")?, "merged PR")
        || acted(&svc.drive_now(Some("demo"), "test")?, "merged PR");
    assert!(merged);
    assert_eq!(events(&svc, "checks-pass")?.len(), 2, "one check for each issue");
    Ok(())
}

#[test]
fn issue_569_any_other_answer_asks_again() -> Result<()> {
    let (svc, host, _lanes, pr) = asked("counts-text")?;
    answer(&svc, "why do they go?")?;
    assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 1);
    answer(&svc, "approve")?;
    set_pr_head(&host, pr.number, &"b".repeat(40))?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "checks passed"), "{reports:?}");
    let open = svc.list_asks(Some("demo"), true)?.len();
    assert_eq!(open, 0, "a new commit with the same count needs no answer");
    Ok(())
}

#[test]
fn issue_569_the_job_shows_no_held_value_until_the_next_count() -> Result<()> {
    let wt = Arc::new(RatchetWorktree::new("counts-held", &[])?);
    let (svc, _host, _lanes) = demo_service_with(RepoConfig::default(), wt)?;
    let mut shown = Vec::new();
    for (kind, value) in [
        ("ratchet-seeded", 30.0),
        ("ratchet-recount", 0.0),
        ("ratchet-seeded", 15.0),
    ] {
        let data = json!({"job": "invariants", "metric": "kani-proofs", "value": value, "unit": "proofs"});
        svc.append_event("demo", None, kind, "test", &data)?;
        let jobs = svc.list_jobs_status(Some("demo")).map_err(|e| anyhow!("{e:?}"))?;
        let job = jobs.iter().find(|j| j.job == "invariants").context("no job")?;
        shown.push(job.metrics.iter().map(|m| m.value).collect::<Vec<_>>());
    }
    assert_eq!(shown, [vec![30.0], vec![], vec![15.0]]);
    Ok(())
}
