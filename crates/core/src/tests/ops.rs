mod private_names;

use super::{acted, demo_service, finish};
use crate::config::RepoConfig;
use crate::host::RepoHost;
use crate::model::IssueStage;
use crate::triage::CloseWhy;
use crate::waiting::WaitKind;
use anyhow::Result;
use drover_store::test_support::lend;

fn err_text<T>(r: Result<T>) -> String {
    r.err().map_or_else(String::new, |e| format!("{e:#}"))
}

fn ready_to_merge() -> Result<(
    crate::service::DroverService,
    crate::host::fake::FakeHost,
    std::sync::Arc<crate::shed::FakeLaneRunner>,
)> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    crate::tests::queued(&svc, &host, "Add widget", "Please add a widget")?;
    svc.drive_now(Some("demo"), "test")?;
    host.create_pr("Add widget", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
    finish(&lanes, "drv-demo-1-review", "Looks great!\nVERDICT: PASS")?;
    Ok((svc, host, lanes))
}

#[test]
fn land_pause_holds_only_the_merge_until_resumed() -> Result<()> {
    let (svc, host, _lanes) = ready_to_merge()?;
    let holds = svc.land_set_paused(None, true, "release freeze", "test")?;
    assert_eq!(holds.first().map(|h| h.scope.as_str()), Some("*"));

    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(!acted(&reports, "merged PR"), "{reports:?}");
    assert!(host.with_state(|s| s.merged_prs.is_empty())?);
    let rows = svc.waiting(Some("demo"))?;
    let row = rows.first();
    assert_eq!(row.map(|r| r.kind), Some(WaitKind::LandPaused), "{rows:?}");
    assert!(row.is_some_and(|r| r.why.contains("release freeze") && r.who == "owner"));
    assert_eq!(row.and_then(|r| r.next.clone()).as_deref(), Some("drover land resume"));

    assert!(
        svc.land_set_paused(Some("nope"), true, "", "test").is_err(),
        "unknown repo"
    );
    assert_eq!(svc.land_set_paused(None, false, "", "test")?, vec![]);
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "merged PR"));
    let kinds: Vec<String> = svc.recent_events(None, 50)?.into_iter().map(|e| e.kind).collect();
    assert!(kinds.iter().any(|k| k == "land-paused") && kinds.iter().any(|k| k == "land-resumed"));
    Ok(())
}

#[test]
fn repo_land_hold_is_reported_and_waits_for_its_own_resume() -> Result<()> {
    let (svc, host, _lanes) = ready_to_merge()?;
    svc.land_set_paused(Some("demo"), true, "", "test")?;
    svc.drive_now(Some("demo"), "test")?;
    assert!(host.with_state(|s| s.merged_prs.is_empty())?);
    let row = svc.waiting(None)?.into_iter().next();
    assert_eq!(row.and_then(|r| r.next).as_deref(), Some("drover land resume demo"));
    svc.land_set_paused(Some("demo"), false, "", "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "merged PR"));
    Ok(())
}

#[test]
fn queue_add_refuses_pr_numbers_and_missing_issues() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Real", "", &[])?;
    let pr = host.create_pr("A PR", "", "drover/issue-1", "staging")?;
    let err = err_text(svc.queue_add("demo", pr.number, "test"));
    assert!(err.contains("is a pull request"), "{err}");
    let err = err_text(svc.queue_add("demo", 999, "test"));
    assert!(err.contains("no such issue"), "{err}");
    assert!(svc.queue_list(Some("demo"), true)?.is_empty(), "nothing was queued");
    let entry = svc.queue_add("demo", issue.number, "test")?;
    assert_eq!(entry.title.as_deref(), Some("Real"));
    Ok(())
}

#[test]
fn amend_updates_the_issue_notes_the_live_lane_and_later_prompts() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Widget", "Make a widget.", &[])?;
    assert!(
        svc.amend("demo", issue.number, "use v2", false, "test").is_err(),
        "not queued yet"
    );
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));

    let rep = svc.amend("demo", issue.number, "Use the v2 API", false, "owner")?;
    assert_eq!(rep.lane_notified.as_deref(), Some("drv-demo-1-impl"));
    let sent = lanes.with_state(|s| s.sent.clone())?;
    assert!(sent
        .first()
        .is_some_and(|(lane, text)| lane == "drv-demo-1-impl" && text.contains("Use the v2 API")));
    let body = host.get_issue(issue.number)?.body;
    assert!(
        body.starts_with("Make a widget.\n\n## Amendments\n- **Amendment ("),
        "{body}"
    );
    assert!(body.contains("**: Use the v2 API"));
    let rep = svc.amend("demo", issue.number, "Use the v2 API", false, "owner")?;
    assert_eq!(host.get_issue(issue.number)?.body, body);
    assert_eq!(rep.notes.lines().count(), 1);

    let rep = svc.amend("demo", issue.number, "and log calls", false, "owner")?;
    assert_eq!(rep.notes.lines().count(), 2);
    let rep = svc.amend("demo", issue.number, "only log errors", true, "owner")?;
    assert_eq!(rep.notes.lines().count(), 1, "replace keeps only the new note");
    assert!(svc.amend("demo", issue.number, "two\nlines", false, "owner").is_err());

    host.create_pr("Widget", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    svc.drive_now(Some("demo"), "test")?;
    svc.drive_now(Some("demo"), "test")?;
    finish(&lanes, "drv-demo-1-review", "Missing tests.\nVERDICT: FAIL")?;
    svc.drive_now(Some("demo"), "test")?;
    let fix_prompt = lanes.with_state(|s| {
        s.spawned
            .iter()
            .rev()
            .find(|l| l.role == "fix")
            .map(|l| l.prompt.clone())
    })?;
    assert!(
        fix_prompt
            .as_deref()
            .is_some_and(|p| p.contains("## Owner amendments") && p.contains("only log errors")),
        "{fix_prompt:?}"
    );
    Ok(())
}

#[test]
fn triage_refuses_live_issues_and_closes_idle_ones() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let busy = host.create_issue("Busy", "", &[])?;
    let kept = host.create_issue("Kept", "", &["keep".into()])?;
    let idle = host.create_issue("Idle", "", &[])?;
    let dup_of = host.create_issue("Original", "", &[])?;
    svc.queue_add("demo", busy.number, "test")?;
    svc.drive_now(Some("demo"), "test")?;
    let asked = host.create_issue("Asked", "", &[])?;
    svc.create_ask("demo", Some(asked.number), "owner", "Which?", &[], "test")?;

    let refused = |n: u64| err_text(svc.triage_label("demo", n, &["stale?".into()], "test"));
    assert!(refused(busy.number).contains("live lane"));
    assert!(refused(kept.number).contains("`keep` label"));
    assert!(refused(asked.number).contains("open ask"));
    let pr_for = host.create_issue("Has PR", "", &[])?;
    host.create_pr("Has PR", "", &format!("drover/issue-{}", pr_for.number), "staging")?;
    assert!(refused(pr_for.number).contains("open PR"));

    svc.triage_label("demo", idle.number, &["stale?".into()], "test")?;
    assert!(host.get_issue(idle.number)?.labels.contains(&"stale?".to_string()));
    assert!(svc
        .triage_close("demo", idle.number, CloseWhy::Duplicate, "deadbeef", "test")
        .is_err());
    svc.triage_close(
        "demo",
        idle.number,
        CloseWhy::Duplicate,
        &format!("#{}", dup_of.number),
        "test",
    )?;
    assert_eq!(host.get_issue(idle.number)?.state, "closed");
    let comments = host.with_state(|s| s.comments.clone())?;
    assert!(comments
        .iter()
        .any(|(n, c)| *n == idle.number && c.starts_with("triage: duplicate: #4")));
    Ok(())
}

#[test]
fn triage_does_not_gather_an_issue_that_a_cloud_fix_has() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let stray = host.create_issue("follow-up: [bug] cache misses on restart", "", &[])?;
    svc.with_store(|s| lend(s, "demo", stray.number))?;
    assert!(err_text(svc.triage_gather("demo", "test")).contains("stays in the queue"));
    assert_eq!(host.get_issue(stray.number)?.state, "open");
    Ok(())
}

#[test]
fn triage_digest_verbs_gather_promote_and_cap() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let stray = host.create_issue("follow-up: [bug] cache misses on restart", "", &[])?;
    let kept = host.create_issue("follow-up: [bug] keep me apart", "", &["keep".into()])?;
    let rep = svc.triage_gather("demo", "test")?;
    assert_eq!(rep.changed.len(), 1, "{rep:?}");
    assert!(rep
        .left
        .first()
        .is_some_and(|l| l.contains(&format!("#{}", kept.number))));
    assert_eq!(host.get_issue(stray.number)?.state, "closed");
    let digest = host
        .list_issues(true)?
        .into_iter()
        .find(|i| i.title == "follow-ups: demo")
        .ok_or_else(|| anyhow::anyhow!("no digest"))?;
    assert!(digest.body.contains(&format!(
        "- [ ] [bug] cache misses on restart (from #{}), ",
        stray.number
    )));

    host.edit_issue_body(
        digest.number,
        &format!(
            "{}- [ ] [bug] two\n- [ ] [bug] three\n- [ ] [wish] nicer colours\n",
            host.get_issue(digest.number)?.body
        ),
    )?;
    assert!(
        svc.triage_promote("demo", "nicer colours", "test").is_err(),
        "not a bug tag"
    );
    let rep = svc.triage_promote("demo", "cache misses", "test")?;
    assert!(rep.changed.first().is_some_and(|c| c.contains("filed and queued")));
    let queued: Vec<u64> = svc
        .queue_list(Some("demo"), false)?
        .into_iter()
        .map(|e| e.issue)
        .collect();
    assert_eq!(queued.len(), 1);
    let filed = queued.first().copied().unwrap_or_default();
    assert_eq!(host.get_issue(filed)?.title, "cache misses on restart (from #1)");
    assert!(host
        .get_issue(digest.number)?
        .body
        .contains(&format!("(promoted: #{filed})")));
    svc.triage_promote("demo", "[bug] two", "test")?;
    let err = err_text(svc.triage_promote("demo", "[bug] three", "test"));
    assert!(err.contains("cap 2"), "{err}");
    assert_eq!(
        svc.queue_list(Some("demo"), false)?.first().map(|e| e.stage),
        Some(IssueStage::Queued)
    );
    Ok(())
}

#[test]
fn queue_update_workflow_keeps_what_drive_wrote_after_an_earlier_read() -> Result<()> {
    let store = crate::db::Store::open_memory()?;
    store.queue_add("demo", 1, None, None, "test")?;
    let stale = store.queue_get("demo", 1)?.ok_or_else(|| anyhow::anyhow!("queued"))?;
    let mut moved = stale.clone();
    moved.stage = IssueStage::Review;
    moved.lane = Some("drv-demo-1-review".into());
    moved.pr_number = Some(7);
    store.queue_upsert(&moved)?;

    let lane = store.queue_update_workflow("demo", 1, |fresh, wf| {
        wf.notes.insert("owner".into(), "- note".into());
        Ok(fresh.lane.clone())
    })?;
    assert_eq!(
        lane.flatten().as_deref(),
        Some("drv-demo-1-review"),
        "sees the fresh entry"
    );
    let now = store
        .queue_get("demo", 1)?
        .ok_or_else(|| anyhow::anyhow!("still queued"))?;
    assert_eq!(now.stage, IssueStage::Review);
    assert_eq!(now.pr_number, Some(7));
    assert_eq!(now.workflow.notes.get("owner").map(String::as_str), Some("- note"));
    assert_eq!(
        store.queue_update_workflow("demo", 2, |_, _| Ok(()))?,
        None,
        "no entry, no write"
    );
    Ok(())
}

#[test]
fn waiting_refuses_when_shed_cannot_list_lanes() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    crate::tests::queued(&svc, &host, "Widget", "")?;
    svc.drive_now(Some("demo"), "test")?;
    lanes.with_state(|s| s.fail_list = true)?;
    let err = err_text(svc.waiting(Some("demo")));
    assert!(
        err.contains("can't list shed lanes"),
        "a live lane must not read as gone: {err}"
    );
    Ok(())
}

#[test]
fn queue_add_refuses_when_the_host_cannot_rule_out_a_pr() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let pr = host.create_pr("A PR", "", "drover/issue-1", "staging")?;
    host.with_state(|s| {
        s.fail_get_pr.insert(pr.number);
    })?;
    let err = err_text(svc.queue_add("demo", pr.number, "test"));
    assert!(
        err.contains("is a pull request"),
        "a failing get_pr doesn't hide the PR: {err}"
    );
    host.with_state(|s| s.fail_list_prs = true)?;
    let issue = host.create_issue("Real", "", &[])?;
    let err = err_text(svc.queue_add("demo", issue.number, "test"));
    assert!(err.contains("can't list PRs"), "{err}");
    assert!(svc.queue_list(Some("demo"), true)?.is_empty(), "nothing was queued");
    Ok(())
}

#[test]
fn triage_close_refuses_self_and_missing_evidence_refs() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let idle = host.create_issue("Idle", "", &[])?;
    let close = |ev: &str| err_text(svc.triage_close("demo", idle.number, CloseWhy::Duplicate, ev, "test"));
    assert!(close(&format!("#{}", idle.number)).contains("itself"));
    assert!(close("#999").contains("no issue or PR #999"));
    assert_eq!(host.get_issue(idle.number)?.state, "open");
    let pr = host.create_pr("Fix", "", "drover/issue-9", "staging")?;
    svc.triage_close(
        "demo",
        idle.number,
        CloseWhy::Superseded,
        &format!("#{}", pr.number),
        "test",
    )?;
    assert_eq!(host.get_issue(idle.number)?.state, "closed");
    Ok(())
}

#[test]
fn triage_promote_and_gather_retry_without_duplicates() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let stray = host.create_issue("follow-up: [bug] flaky retry", "", &[])?;
    host.with_state(|s| {
        s.fail_close_issue.insert(stray.number);
    })?;
    assert!(
        svc.triage_gather("demo", "test").is_err(),
        "close fails after the digest edit"
    );
    host.with_state(|s| s.fail_close_issue.clear())?;
    svc.triage_gather("demo", "test")?;
    let digest = host
        .list_issues(true)?
        .into_iter()
        .find(|i| i.title == "follow-ups: demo")
        .ok_or_else(|| anyhow::anyhow!("no digest"))?;
    assert_eq!(digest.body.matches("flaky retry").count(), 1, "{}", digest.body);

    let before = host.list_all_issues()?.len();
    host.with_state(|s| {
        s.fail_edit_issue.insert(digest.number);
    })?;
    assert!(
        svc.triage_promote("demo", "flaky retry", "test").is_err(),
        "the tick fails"
    );
    host.with_state(|s| s.fail_edit_issue.clear())?;
    svc.triage_promote("demo", "flaky retry", "test")?;
    assert_eq!(
        host.list_all_issues()?.len(),
        before + 1,
        "one issue filed across both runs"
    );
    let queued: Vec<u64> = svc.queue_list(Some("demo"), false)?.iter().map(|e| e.issue).collect();
    assert_eq!(queued.len(), 1);
    let filed = queued.first().copied().unwrap_or_default();
    assert!(host
        .get_issue(digest.number)?
        .body
        .contains(&format!("(promoted: #{filed})")));
    Ok(())
}

#[test]
fn triage_close_refuses_a_closed_issue_and_leaves_no_note_when_the_close_fails() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let idle = host.create_issue("Idle", "", &[])?;
    let dup_of = host.create_issue("Original", "", &[])?;
    let ev = format!("#{}", dup_of.number);
    svc.with_store(|s| lend(s, "demo", dup_of.number))?;
    let by = format!("#{}", idle.number);
    let lent = svc.triage_close("demo", dup_of.number, CloseWhy::Done, &by, "test");
    assert!(err_text(lent).contains("stays in the queue"));
    assert_eq!(host.get_issue(dup_of.number)?.state, "open");
    host.with_state(|s| {
        s.fail_close_issue.insert(idle.number);
    })?;
    assert!(svc
        .triage_close("demo", idle.number, CloseWhy::Duplicate, &ev, "test")
        .is_err());
    let notes = |n: u64| -> Result<usize> {
        host.with_state(|s| {
            s.comments
                .iter()
                .filter(|(i, c)| *i == n && c.starts_with("triage:"))
                .count()
        })
    };
    assert_eq!(
        notes(idle.number)?,
        0,
        "no \"closed\" note on an issue that is still open"
    );
    host.with_state(|s| s.fail_close_issue.clear())?;
    svc.triage_close("demo", idle.number, CloseWhy::Duplicate, &ev, "test")?;
    assert_eq!(notes(idle.number)?, 1);
    let err = err_text(svc.triage_close("demo", idle.number, CloseWhy::Duplicate, &ev, "test"));
    assert!(err.contains("already closed"), "{err}");
    assert_eq!(notes(idle.number)?, 1, "no second note");
    Ok(())
}

#[test]
fn triage_promote_retry_reuses_a_closed_earlier_issue() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    host.create_issue("follow-up: [bug] once only", "", &[])?;
    svc.triage_gather("demo", "test")?;
    let digest = host
        .list_issues(true)?
        .into_iter()
        .find(|i| i.title == "follow-ups: demo")
        .ok_or_else(|| anyhow::anyhow!("no digest"))?;
    host.with_state(|s| {
        s.fail_edit_issue.insert(digest.number);
    })?;
    assert!(
        svc.triage_promote("demo", "once only", "test").is_err(),
        "the tick fails"
    );
    let filed = svc.queue_list(Some("demo"), false)?.first().map_or(0, |e| e.issue);
    host.close_issue(filed)?;
    svc.queue_remove("demo", filed, "test")?;
    host.with_state(|s| s.fail_edit_issue.clear())?;
    let before = host.list_all_issues()?.len();
    let rep = svc.triage_promote("demo", "once only", "test")?;
    assert_eq!(host.list_all_issues()?.len(), before, "no duplicate filed");
    assert!(rep.changed.first().is_some_and(|c| c.contains("not queued")), "{rep:?}");
    assert!(
        svc.queue_list(Some("demo"), false)?.is_empty(),
        "a closed issue is not requeued"
    );
    assert!(host
        .get_issue(digest.number)?
        .body
        .contains(&format!("(promoted: #{filed})")));
    Ok(())
}

#[test]
fn triage_gather_makes_no_digest_for_protected_strays_and_reports_partial_work() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    host.create_issue("follow-up: [bug] keep me", "", &["keep".into()])?;
    let rep = svc.triage_gather("demo", "test")?;
    assert_eq!(rep.left.len(), 1, "{rep:?}");
    let digest_made = |h: &crate::host::fake::FakeHost| -> Result<bool> {
        Ok(h.list_all_issues()?.iter().any(|i| i.title == "follow-ups: demo"))
    };
    assert!(!digest_made(&host)?, "every stray protected: no digest");

    let first = host.create_issue("follow-up: [bug] one", "", &[])?;
    let second = host.create_issue("follow-up: [bug] two", "", &[])?;
    host.with_state(|s| {
        s.fail_close_issue.insert(second.number);
    })?;
    let err = err_text(svc.triage_gather("demo", "test"));
    assert!(err.contains(&format!("#{}: gathered", first.number)), "{err}");
    Ok(())
}

#[test]
fn triage_gather_leaves_a_renamed_repos_digest_and_numbered_tasks_alone() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let old = host.create_issue("follow-ups: oldname", "- [ ] [bug] a, 2026-01-01\n- [ ] [bug] b\n", &[])?;
    let task = host.create_issue("Follow-up #12: do X", "", &[])?;
    let rep = svc.triage_gather("demo", "test")?;
    assert!(rep.changed.is_empty(), "{rep:?}");
    assert_eq!(rep.left.len(), 1, "{rep:?}");
    assert!(rep.left.iter().any(|l| l.contains("`follow-ups: oldname`")), "{rep:?}");

    let stray = host.create_issue("follow-up: [bug] y", "", &[])?;
    let before = host.list_all_issues()?.len();
    let refusals = [
        err_text(svc.triage_gather("demo", "test")),
        err_text(svc.triage_age("demo", 30, "test")),
        err_text(svc.triage_dedupe("demo", "[bug] a", "[bug] b", "test")),
        err_text(svc.triage_promote("demo", "[bug] a", "test")),
    ];
    for err in refusals {
        let named = err.contains(&format!("#{} `follow-ups: oldname`", old.number));
        assert!(
            named && err.contains("retitle its digest to `follow-ups: demo`"),
            "{err}"
        );
    }
    assert_eq!(
        host.list_all_issues()?.len(),
        before,
        "no second digest, nothing promoted"
    );
    for n in [old.number, task.number, stray.number] {
        assert_eq!(host.get_issue(n)?.state, "open", "#{n}");
    }
    assert_eq!(host.get_issue(old.number)?.body, old.body);

    host.with_state(|s| {
        if let Some(i) = s.issues.get_mut(&old.number) {
            i.title = "follow-ups: demo".into();
        }
    })?;
    svc.triage_gather("demo", "test")?;
    let digest = host.get_issue(old.number)?;
    assert!(digest.body.starts_with(old.body.trim_end()), "{}", digest.body);
    assert!(digest.body.contains("- [ ] [bug] y (from #3), "), "{}", digest.body);
    assert_eq!(host.get_issue(stray.number)?.state, "closed");
    assert_eq!(host.get_issue(task.number)?.state, "open");
    assert_eq!(svc.triage_age("demo", 30, "test")?.changed.len(), 1);
    Ok(())
}

#[test]
fn triage_gather_leaves_a_stray_with_a_long_body() -> Result<()> {
    let (svc, host, _lanes) = demo_service(RepoConfig::default())?;
    let long = host.create_issue("follow-up: [bug] long", &"x".repeat(2049), &[])?;
    let short = host.create_issue("Follow-Up: [bug] short", &"x".repeat(2048), &[])?;
    let rep = svc.triage_gather("demo", "test")?;
    assert_eq!(rep.changed.len(), 1, "{rep:?}");
    assert!(rep.left.iter().any(|l| l.contains("2049 bytes")), "{rep:?}");
    assert_eq!(host.get_issue(long.number)?.state, "open");
    assert_eq!(host.get_issue(short.number)?.state, "closed");
    Ok(())
}
