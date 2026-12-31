use super::{test_repo_cfg, GatedHarness};
use crate::config::{Config, RepoConfig};
use crate::drive::GitWorktreeManager;
use crate::host::RepoHost;
use crate::model::{CheckState, QueueEntry};
use crate::tests::update::{git, init_git_fixture, push_change};
use crate::tests::{demo_service_with, entry, finish, set_pr_head};
use anyhow::{Context, Result};
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::sync::Arc;

impl GatedHarness {
    fn entry(&self, issue: u64) -> Result<QueueEntry> {
        let all = self.svc.queue_list(Some("demo"), true)?;
        all.into_iter().find(|e| e.issue == issue).context("not queued")
    }

    fn told(&self, kind: &str) -> Result<Vec<Value>> {
        let all = self.svc.recent_events(Some("demo"), 200)?.into_iter();
        Ok(all.filter(|e| e.kind == kind).map(|e| e.data).collect())
    }

    fn pause(&self, paused: bool) -> Result<()> {
        let mut cfg = (*self.svc.read_cfg()?).clone();
        cfg.repo.values_mut().for_each(|r| r.paused = paused);
        self.svc.replace_config(cfg)
    }

    fn change(&self, change: impl Fn(&mut RepoConfig)) -> Result<()> {
        let mut cfg = (*self.svc.read_cfg()?).clone();
        cfg.repo.values_mut().for_each(change);
        self.svc.replace_config(cfg)
    }

    fn roles(&self) -> Result<Vec<String>> {
        self.lanes
            .with_state(|s| s.spawned.iter().map(|l| l.role.clone()).collect())
    }
}

#[test]
fn issue_529_a_claim_during_a_check_keeps_its_result_and_after_it_no_second_check_starts() -> Result<()> {
    for (failed, kind, next) in [(false, "checks-pass", "review"), (true, "checks-fail", "fix")] {
        let h = GatedHarness::new(&format!("claimed-{failed}"), Config::default(), None)?;
        let issue = h.ready_issue_one_for_checks()?;
        h.gate.fail.store(failed, Ordering::SeqCst);
        let done = h.start_worker()?;
        h.svc.queue_claim("demo", issue, "alice", Some(3600), true, "test")?;
        let wait = h.entry(issue)?.waiting;
        h.finish_worker(&done)?;
        assert_eq!((h.told(kind)?.len(), h.told("checks-unsaved")?.len()), (1, 0), "{kind}");
        h.daemon_tick()?;
        let kept = h.entry(issue)?;
        assert_eq!((kept.claimed_by.as_deref(), kept.waiting), (Some("alice"), wait));
        assert_eq!(h.roles()?, ["impl"], "{kind}: nothing starts under a claim");

        h.svc.queue_unclaim("demo", issue, Some("alice"), false, "test")?;
        h.daemon_tick()?;
        assert_eq!(h.roles()?, ["impl", next]);
        assert_eq!(h.started(issue)?, 1, "{kind}: one check");
    }
    Ok(())
}

#[test]
fn issue_512_a_pause_during_a_check_keeps_its_result_for_after_the_pause() -> Result<()> {
    for (failed, kind, next) in [(false, "checks-pass", "review"), (true, "checks-fail", "fix")] {
        let h = GatedHarness::new(&format!("paused-{failed}"), Config::default(), None)?;
        let issue = h.ready_issue_one_for_checks()?;
        h.gate.fail.store(failed, Ordering::SeqCst);
        let done = h.start_worker()?;
        h.pause(true)?;
        h.finish_worker(&done)?;
        assert_eq!((h.told(kind)?.len(), h.told("checks-stale")?.len()), (1, 0), "{kind}");
        h.daemon_tick()?;
        assert_eq!(h.roles()?, ["impl"], "{kind}: nothing starts during the pause");

        h.pause(false)?;
        h.daemon_tick()?;
        assert_eq!(h.roles()?, ["impl", next]);
        assert_eq!(h.started(issue)?, 1, "{kind}: one check");
    }
    Ok(())
}

#[test]
fn issue_512_a_change_of_the_settings_during_a_pause_still_throws_the_result_away() -> Result<()> {
    let h = GatedHarness::new("paused-settings", Config::default(), None)?;
    h.ready_issue_one_for_checks()?;
    let done = h.start_worker()?;
    let mut cfg = (*h.svc.read_cfg()?).clone();
    cfg.repo
        .values_mut()
        .for_each(|r| (r.paused, r.max_rounds) = (true, r.max_rounds + 1));
    h.svc.replace_config(cfg)?;
    h.finish_worker(&done)?;
    let stale = h.told("checks-stale")?;
    assert_eq!((h.told("checks-pass")?.len(), stale.len()), (0, 1));
    assert_eq!(stale[0]["reason"], "settings changed");
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum Until {
    PauseEnds,
    ClaimEnds,
    HandedBack,
}

#[test]
fn issue_529_a_result_kept_through_a_claim_or_a_pause_does_not_count_for_another_text() -> Result<()> {
    for (failed, until) in [
        (false, Until::PauseEnds),
        (true, Until::PauseEnds),
        (false, Until::ClaimEnds),
        (true, Until::ClaimEnds),
        (false, Until::HandedBack),
        (true, Until::HandedBack),
    ] {
        let case = format!("{until:?}-{failed}");
        let h = GatedHarness::new(&format!("kept-{case}"), Config::default(), None)?;
        let issue = h.ready_issue_one_for_checks()?;
        h.gate.fail.store(failed, Ordering::SeqCst);
        let done = h.start_worker()?;
        if matches!(until, Until::PauseEnds) {
            h.pause(true)?;
        } else {
            h.svc.queue_claim("demo", issue, "alice", Some(3600), true, "test")?;
        }
        h.finish_worker(&done)?;
        h.edit_pr(|pr| pr.body.push_str(" more"))?;
        h.daemon_tick()?;
        assert_eq!(h.started(issue)?, 1, "{case}");

        match until {
            Until::PauseEnds => h.pause(false)?,
            Until::ClaimEnds => drop(h.svc.queue_unclaim("demo", issue, Some("alice"), false, "test")?),
            Until::HandedBack => {
                let pr = h.entry(issue)?.pr_number.context("no PR")?;
                h.svc.queue_add_from_pr("demo", issue, pr, "test")?;
            }
        }
        let done = h.start_worker()?;
        h.finish_worker(&done)?;
        assert_eq!((h.started(issue)?, h.roles()?), (2, vec!["impl".to_owned()]), "{case}");
        h.daemon_tick()?;
        assert_eq!(h.roles()?, ["impl", if failed { "fix" } else { "review" }], "{case}");
        assert_eq!(h.started(issue)?, 2, "{case}");
    }
    Ok(())
}

#[test]
fn issue_529_a_kept_result_counts_only_for_the_check_command_it_was_made_with() -> Result<()> {
    type Change = fn(&mut RepoConfig);
    let rounds: Change = |r| r.max_rounds += 1;
    let command: Change = |r| r.check_cmd = Some("another check".into());
    for (case, change, checks) in [("rounds", rounds, 1), ("command", command, 2)] {
        for failed in [false, true] {
            let case = format!("{case}-{failed}");
            let h = GatedHarness::new(&format!("kept-{case}"), Config::default(), None)?;
            let issue = h.ready_issue_one_for_checks()?;
            h.gate.fail.store(failed, Ordering::SeqCst);
            let done = h.start_worker()?;
            h.pause(true)?;
            h.finish_worker(&done)?;
            let mut cfg = (*h.svc.read_cfg()?).clone();
            cfg.repo.values_mut().for_each(change);
            h.svc.replace_config(cfg)?;
            h.pause(false)?;
            if checks == 2 {
                let done = h.start_worker()?;
                h.finish_worker(&done)?;
            }
            h.daemon_tick()?;
            assert_eq!(h.started(issue)?, checks, "{case}");
            assert_eq!(h.roles()?, ["impl", if failed { "fix" } else { "review" }], "{case}");
        }
    }
    Ok(())
}

#[test]
fn issue_529_a_kept_result_does_not_hold_up_a_repo_whose_check_command_was_taken_out() -> Result<()> {
    let h = GatedHarness::new("kept-no-command", Config::default(), None)?;
    h.ready_issue_one_for_checks()?;
    let done = h.start_worker()?;
    h.pause(true)?;
    h.finish_worker(&done)?;
    let mut cfg = (*h.svc.read_cfg()?).clone();
    cfg.repo.values_mut().for_each(|r| r.check_cmd = None);
    h.svc.replace_config(cfg)?;
    h.pause(false)?;
    h.daemon_tick()?;
    h.daemon_tick()?;
    assert_eq!(h.roles()?, ["impl", "review"]);
    Ok(())
}

#[test]
fn issue_529_a_pass_for_another_command_does_not_count_after_the_review_or_the_second_review() -> Result<()> {
    for verify in [false, true] {
        let mut cfg = Config::default();
        let mut repo = test_repo_cfg();
        if verify {
            repo.roles.push("verify".into());
        }
        cfg.repo.insert("demo".into(), repo);
        let h = GatedHarness::new(&format!("kept-reviewed-{verify}"), cfg, None)?;
        let issue = h.ready_issue_one_for_checks()?;
        let done = h.start_worker()?;
        h.pause(true)?;
        h.finish_worker(&done)?;
        h.change(|r| (r.check_cmd, r.batch_max, r.paused) = (Some("another check".into()), Some(2), false))?;
        h.gate.fail.store(true, Ordering::SeqCst);

        h.daemon_tick()?;
        let mut roles = vec!["impl", "review"];
        assert_eq!(
            (h.roles()?, h.started(issue)?),
            (roles.iter().map(ToString::to_string).collect(), 1)
        );
        finish(&h.lanes, "drv-demo-1-review", "VERDICT: PASS")?;
        h.daemon_tick()?;
        if verify {
            roles.push("verify");
            assert_eq!(
                (h.roles()?.last().map(String::as_str), h.started(issue)?),
                (Some("verify"), 1)
            );
            finish(&h.lanes, "drv-demo-1-verify", "VERDICT: PASS")?;
            h.daemon_tick()?;
        }
        h.daemon_tick()?;
        roles.push("fix");
        assert_eq!(
            (h.roles()?, h.started(issue)?),
            (roles.iter().map(ToString::to_string).collect(), 2)
        );
        assert_eq!(
            (h.told("merged")?.len(), h.told("checks-fail")?.len()),
            (0, 1),
            "{verify}"
        );
    }
    Ok(())
}

#[test]
fn issue_529_a_manual_check_posts_nothing_once_its_issue_was_handed_back_and_a_new_check_runs() -> Result<()> {
    for failed in [false, true] {
        let h = GatedHarness::new(&format!("manual-handed-back-{failed}"), Config::default(), None)?;
        let issue = h.ready_issue_one_for_checks()?;
        h.gate.fail.store(failed, Ordering::SeqCst);
        let drive = h.park_drive_in_checks()?;
        h.svc.queue_claim("demo", issue, "alice", Some(3600), true, "test")?;
        h.edit_pr(|pr| pr.body.push_str(" more"))?;
        let pr = h.entry(issue)?.pr_number.context("no PR")?;
        h.svc.queue_add_from_pr("demo", issue, pr, "test")?;
        h.release(drive)?;
        assert_eq!(h.told("checks-unsaved")?.len(), 1, "{failed}");
        assert!(
            h.host.with_state(|s| s.checks.is_empty())?,
            "{failed}: nothing is posted"
        );
        assert_eq!(h.roles()?, ["impl"], "{failed}");

        h.gate.fail.store(false, Ordering::SeqCst);
        h.svc.drive_now(Some("demo"), "test")?;
        h.svc.drive_now(Some("demo"), "test")?;
        assert_eq!((h.started(issue)?, h.told("checks-pass")?.len()), (2, 1), "{failed}");
        assert_eq!(h.roles()?, ["impl", "review"], "{failed}");
    }
    Ok(())
}

#[test]
fn daemon_check_does_not_publish_if_the_body_changes_at_the_same_head() -> Result<()> {
    let h = GatedHarness::new("body-ci", Config::default(), None)?;
    h.ready_issue_one_for_checks()?;
    let done = h.start_worker()?;
    h.host.with_state(|s| {
        for pr in s.prs.values_mut() {
            pr.body.push_str("\nNew evidence");
        }
    })?;
    h.finish_worker(&done)?;
    assert!(h.host.with_state(|s| s.checks.is_empty())?);
    Ok(())
}

#[test]
fn issue_589_a_check_that_edits_its_checkout_ends_with_a_lane_that_is_told_the_file() -> Result<()> {
    for (tag, exit, told, manual) in [
        ("edit-failed", 1, "law 7 broke", false),
        ("edit-passed", 0, "leaves the checkout clean", false),
        ("manual-failed", 1, "law 7 broke", true),
        ("manual-passed", 0, "leaves the checkout clean", true),
    ] {
        let (_tmp, seed, work_dir, cfg) = init_git_fixture(tag)?;
        let check = format!("grep -q new laws.txt && exit 0; echo new >>laws.txt; echo law 7 broke; exit {exit}");
        let base = push_change(&seed, "staging", "", "laws.txt", "old\n")?;
        let head = push_change(&seed, "issue-1", &base, "file", "ours")?;
        let wt = work_dir.join("demo/issue-1");
        let (svc, host, lanes) = demo_service_with(cfg, Arc::new(GitWorktreeManager { work_dir }))?;
        let mut cfg = (*svc.read_cfg()?).clone();
        cfg.repo.values_mut().for_each(|r| r.check_cmd = Some(check.clone()));
        svc.replace_config(cfg)?;
        crate::tests::queued(&svc, &host, "Laws", "AC")?;
        let pr = host.create_pr("Laws", "Closes #1", "issue-1", "staging")?;
        set_pr_head(&host, pr.number, &head)?;
        let svc = Arc::new(svc);
        let tick = || {
            if manual {
                return svc.drive_now(Some("demo"), "cli").map(drop);
            }
            svc.drive_daemon(None, "tick").map(|_| svc.wait_check_worker())
        };
        tick()?;
        let stale = "the check no longer counts: checkout changed (laws.txt)";
        let waiting = if exit == 1 { "checks failed" } else { stale };
        assert_eq!(entry(&svc, 1)?.waiting.as_deref(), Some(waiting));
        let failed = (exit == 1).then_some(CheckState::Fail);
        let posted = host.with_state(|s| s.checks.values().copied().collect::<Vec<_>>())?;
        assert_eq!(posted, Vec::from_iter(failed), "{tag}: a status only for a failure");
        let stale = svc
            .store_access()
            .with(|s| s.events_of_kinds("demo", &["checks-stale"]))?;
        assert_eq!(stale.len(), 1 - posted.len(), "{tag}: {stale:?}");

        tick()?;
        let prompt = lanes.with_state(|s| s.spawned.last().map(|l| l.prompt.clone()))?;
        let prompt = prompt.context("no lane")?;
        assert!(
            prompt.contains("Not committed: laws.txt.") && prompt.contains(told),
            "{prompt}"
        );
        assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, head);
        assert_eq!(std::fs::read_to_string(wt.join("laws.txt"))?, "old\nnew\n");

        git(&wt, &["commit", "-q", "--allow-empty", "-m", "more"])?;
        git(&wt, &["push", "-q", "origin", "HEAD:issue-1"])?;
        set_pr_head(&host, pr.number, &git(&wt, &["rev-parse", "HEAD"])?)?;
        finish(&lanes, "drv-demo-1-fix", "laws.txt is unclear")?;
        tick()?;
        let asks = svc.list_asks(Some("demo"), true)?;
        assert!(
            asks.iter().any(|a| a.question.contains("Uncommitted files: laws.txt.")),
            "{asks:?}"
        );
    }
    Ok(())
}
