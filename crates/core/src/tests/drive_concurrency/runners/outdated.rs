use super::{fifo, set_pr_head, sh_git, CheckState, Measure, ProviderKind, Rig, RunnerName};
use crate::host::RepoHost;
use crate::model::IssueStage;
use crate::self_update::tests::{asset, line, Fake, NEW, OLD};
use crate::service::update::Updater;
use anyhow::{Context, Result};
use serde_json::json;
use std::fs::File;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

mod restart;

struct Running {
    r: Rig,
    issue: u64,
    head: String,
}

const LOOK: Duration = Duration::from_millis(20);

fn running(tag: &str, runner: RunnerName, gate: &str, measure: Measure) -> Result<(Running, File)> {
    looking(LOOK, tag, runner, gate, measure)
}

fn looking(every: Duration, tag: &str, runner: RunnerName, gate: &str, measure: Measure) -> Result<(Running, File)> {
    let mut r = Rig::measuring(tag, "pass", measure, |cfg| {
        cfg.repo.values_mut().for_each(|repo| repo.check_runners = vec![runner]);
    })?;
    r.cfg.state_db = r.dir.join("state.db");
    let svc = r.another()?.with_slot(|slot| slot.look_every = every);
    r.svc = Arc::new(svc.with_drive_lock_for_test(r.dir.join("drive.lock")));
    let path = r.ctl.join(gate);
    if !path.exists() {
        fifo(&path)?;
    }
    let (issue, head) = r.pr("evidence")?;
    r.start()?;
    let blocked = File::options().write(true).open(path)?;
    Ok((Running { r, issue, head }, blocked))
}

impl Rig {
    pub(super) fn fix_ended(&self, issue: u64) -> Result<()> {
        self.svc.with_store_ro(|s| {
            let mut fixed = s.queue_get("demo", issue)?.context("queued")?;
            (fixed.stage, fixed.round, fixed.waiting) = (IssueStage::Fix, 1, None);
            s.queue_upsert(&fixed)
        })?
    }
}

impl Running {
    fn push(&self) -> Result<String> {
        let wt = self.r.dir.join(format!("wt-{}", self.issue));
        sh_git(&wt, &["commit", "-q", "--allow-empty", "-m", "more"])?;
        let head = sh_git(&wt, &["rev-parse", "HEAD"])?;
        set_pr_head(&self.r.host, self.pr()?, &head)?;
        Ok(head)
    }

    fn block_the_look_at_the_checkout(&self) -> Result<()> {
        let repo = self.r.dir.join("repo");
        let at = |name: &str| self.r.ctl.join(name).display().to_string();
        let clean = format!(
            "echo >{}; read -r _ <{}; echo >{}; cat",
            at("filtering"),
            at("filter"),
            at("filtered")
        );
        fifo(&self.r.ctl.join("filter"))?;
        sh_git(&repo, &["config", "filter.slow.clean", &clean])?;
        let attributes = repo.join(".git/info/attributes");
        std::fs::create_dir_all(attributes.parent().context("no info folder")?)?;
        std::fs::write(attributes, "change-* filter=slow\n")?;
        let change = format!("wt-{0}/change-{0}", self.issue);
        std::fs::write(self.r.dir.join(change), "x")?;
        Ok(())
    }

    fn filter(&self, name: &str) -> bool {
        self.r.ctl.join(name).exists()
    }

    fn pr(&self) -> Result<u64> {
        self.r
            .host
            .with_state(|s| s.prs.keys().next().copied())?
            .context("no PR")
    }

    fn started(&self) -> Result<usize> {
        let all = self.r.svc.recent_events(Some("demo"), 200)?;
        Ok(all.iter().filter(|e| e.kind == "checks-started").count())
    }
}

#[test]
fn a_new_commit_ends_the_check_and_is_checked_next_without_a_repair_round() -> Result<()> {
    for (runner, gate, measure) in [
        (RunnerName::Local, "here", Measure::Nothing),
        (RunnerName::Runners, "list", Measure::Nothing),
        (RunnerName::Runners, "hygiene", Measure::Nothing),
        (RunnerName::Runners, "machine-wt-1", Measure::Nothing),
        (RunnerName::Local, "measure", Measure::Hangs),
    ] {
        let (run, _gate) = running(&format!("outdated-{gate}"), runner, gate, measure)?;
        let new = run.push()?;
        run.r.svc.wait_check_worker();
        let stale = json!({"pr": run.pr()?, "head_sha": run.head, "new_head_sha": new, "pr_state": "open", "reason": "new head"});
        assert_eq!(run.r.event("checks-stale")?.data, stale, "{gate}");
        let entry = run.r.entry(run.issue)?;
        assert_eq!((entry.round, entry.failed_heads.len()), (0, 0), "{gate}");
        std::fs::remove_file(run.r.ctl.join(gate))?;
        std::fs::write(run.r.ctl.join(gate), "1\n")?;
        run.r.tick()?;
        assert_eq!(run.r.event("checks-started")?.data["head_sha"], new, "{gate}");
        let ended = (run.r.state(&run.head)?, run.r.state(&new)?, run.started()?);
        assert_eq!(ended, (None, Some(CheckState::Pass), 2), "{gate}");
    }
    Ok(())
}

#[test]
fn a_closed_pr_ends_its_check_and_nothing_new_starts() -> Result<()> {
    let (run, _gate) = running("outdated-closed", RunnerName::Local, "here", Measure::Nothing)?;
    let close = |pr: &mut crate::model::HostPr| pr.state = "closed".into();
    run.r.host.with_state(|s| s.prs.values_mut().for_each(close))?;
    run.r.svc.wait_check_worker();
    let stale = run.r.event("checks-stale")?.data;
    assert_eq!(
        (&stale["pr_state"], &stale["reason"]),
        (&json!("closed"), &json!("PR closed"))
    );
    assert_eq!(run.r.waiting(run.issue)?, "the check no longer counts: PR closed");
    run.r.tick()?;
    run.r.tick()?;
    assert_eq!((run.started()?, run.r.state(&run.head)?), (1, None));
    Ok(())
}

#[test]
fn issue_512_a_new_text_ends_the_check_and_during_a_pause_the_next_one_waits_for_its_end() -> Result<()> {
    for paused in [false, true] {
        let tag = format!("outdated-text-{paused}");
        let (run, _gate) = running(&tag, RunnerName::Local, "here", Measure::Nothing)?;
        let pause = |on: bool| -> Result<()> {
            let mut cfg = (*run.r.svc.read_cfg()?).clone();
            cfg.repo.values_mut().for_each(|repo| repo.paused = on);
            run.r.svc.replace_config(cfg)
        };
        pause(paused)?;
        let reword = |pr: &mut crate::model::HostPr| pr.body.push_str(" more");
        run.r.host.with_state(|s| s.prs.values_mut().for_each(reword))?;
        run.r.svc.wait_check_worker();
        assert_eq!(run.r.event("checks-stale")?.data["reason"], "text changed");
        let next = if paused {
            ", waiting for the end of the pause"
        } else {
            ""
        };
        let wait = format!("the check no longer counts: text changed{next}");
        assert_eq!(run.r.waiting(run.issue)?, wait);
        std::fs::remove_file(run.r.ctl.join("here"))?;
        if paused {
            run.r.tick()?;
            assert_eq!((run.started()?, run.r.waiting(run.issue)?), (1, wait));
            pause(false)?;
        }
        run.r.tick()?;
        assert_eq!((run.started()?, run.r.state(&run.head)?), (2, Some(CheckState::Pass)));
    }
    Ok(())
}

#[test]
fn a_waiting_self_update_does_not_wait_for_an_outdated_check() -> Result<()> {
    let (run, _gate) = running("outdated-update", RunnerName::Local, "here", Measure::Nothing)?;
    let exe = run.r.dir.join("drover");
    std::fs::write(&exe, line(OLD))?;
    let mut world = Fake::new();
    world.publish("build-2222222", asset(), line(NEW).as_bytes(), None);
    world.finish = Some((run.r.cfg.clone(), exe.clone()));
    let (cfg, turn) = (&run.r.cfg, Duration::ZERO);
    let (world, exe) = (&world, exe.as_path());
    let up = Updater { world, cfg, exe, turn };
    run.r.svc.self_update_step(&up, 1_798_000_000);
    assert_eq!(world.handed.get(), 0);
    run.push()?;
    run.r.svc.wait_check_worker();
    run.r.tick()?;
    assert_eq!(run.started()?, 1);
    run.r.svc.self_update_step(&up, 1_798_000_005);
    assert_eq!(world.handed.get(), 1);
    Ok(())
}

#[test]
fn a_new_commit_during_the_last_look_at_the_checkout_gets_no_verdict_for_the_old_one() -> Result<()> {
    let new = "b".repeat(40);
    for (tag, every, seen_while_blocked) in [("seen", LOOK, true), ("late", Duration::from_hours(1), false)] {
        let (run, mut gate) = looking(
            every,
            &format!("outdated-look-{tag}"),
            RunnerName::Local,
            "here",
            Measure::Nothing,
        )?;
        run.block_the_look_at_the_checkout()?;
        gate.write_all(b"go\n")?;
        let filtering = || Ok::<_, anyhow::Error>(run.filter("filtering").then_some(()));
        crate::lockfile::wait_within(Duration::from_secs(20), filtering)?.context("the filter never ran")?;
        let lock = crate::lockfile::try_acquire(&run.r.dir.join("drive.lock"))?;
        assert!(lock.is_some(), "{tag}: the look holds the drive lock");
        drop(lock);
        if !seen_while_blocked {
            let cached = run.r.host.get_pr(run.pr()?)?;
            run.r.host.with_state(|s| s.cached_prs.insert(cached.number, cached))?;
        }
        let cleared = || run.r.host.with_state(|s| s.cache_invalidations);
        let before = cleared()?;
        set_pr_head(&run.r.host, run.pr()?, &new)?;
        if !seen_while_blocked {
            File::options()
                .write(true)
                .open(run.r.ctl.join("filter"))?
                .write_all(b"go\n")?;
        }
        run.r.svc.wait_check_worker();
        assert_eq!(run.filter("filtered"), !seen_while_blocked, "{tag}");
        let stale = json!({"pr": run.pr()?, "head_sha": run.head, "new_head_sha": new, "pr_state": "open", "reason": "new head"});
        assert_eq!(run.r.event("checks-stale")?.data, stale, "{tag}");
        assert_eq!(run.r.state(&run.head)?, None, "{tag}");
        assert!(cleared()? > before, "{tag}: the next drive may read the old commit");
    }
    Ok(())
}

#[test]
fn issue_529_a_claim_during_the_part_on_another_machine_keeps_that_part() -> Result<()> {
    for released in [false, true] {
        let tag = format!("outdated-claimed-{released}");
        let (run, mut gate) = running(&tag, RunnerName::Runners, "machine-wt-1", Measure::Nothing)?;
        run.r.mode("mac")?;
        run.r
            .svc
            .queue_claim("demo", run.issue, "alice", Some(3600), true, "test")?;
        let end_claim = || run.r.svc.queue_unclaim("demo", run.issue, Some("alice"), false, "test");
        if released {
            end_claim()?;
        }
        gate.write_all(b"1\n")?;
        run.r.svc.wait_check_worker();
        assert_eq!(run.r.event("checks-remote-pass")?.data["head_sha"], run.head);
        let waiting = run.r.waiting(run.issue)?;
        assert_eq!(waiting.starts_with("claimed by alice"), !released, "{waiting}");
        if !released {
            run.r.tick()?;
            assert_eq!(run.r.state(&run.head)?, None, "nothing starts under a claim");
            end_claim()?;
        }
        std::fs::remove_file(run.r.ctl.join("machine-wt-1"))?;
        run.r.tick()?;
        assert_eq!(run.r.state(&run.head)?, Some(CheckState::Pass));
        let log = run.r.log()?;
        let last = log.last().context("no command ran")?;
        assert!(
            last.starts_with("here") && last.ends_with("--gate swift/test"),
            "{log:?}"
        );
    }
    Ok(())
}

#[test]
fn issue_529_a_claim_during_a_manual_drive_keeps_the_part_from_another_machine() -> Result<()> {
    let r = Rig::new("manual-claimed", "mac", |_| {})?;
    let gate = r.ctl.join("machine-wt-1");
    fifo(&gate)?;
    let (issue, head) = r.pr("evidence")?;
    std::thread::scope(|scope| {
        let drive = scope.spawn(|| r.svc.drive_now(Some("demo"), "test"));
        let mut machine = File::options().write(true).open(&gate)?;
        r.svc.queue_claim("demo", issue, "alice", Some(3600), true, "test")?;
        machine.write_all(b"go\n")?;
        drop(machine);
        drive.join().map_err(|_| anyhow::anyhow!("the drive panicked"))?
    })?;
    assert_eq!(r.event("checks-remote-pass")?.data["head_sha"], head);
    let kept = r.entry(issue)?;
    assert_eq!((kept.claimed_by.as_deref(), r.state(&head)?), (Some("alice"), None));
    r.svc.queue_unclaim("demo", issue, Some("alice"), false, "test")?;
    r.svc.drive_now(Some("demo"), "test")?;
    assert_eq!((r.state(&head)?, r.count("runners")?), (Some(CheckState::Pass), 1));
    Ok(())
}

#[test]
fn issue_529_a_claim_during_a_split_retry_leaves_the_rest_of_it_to_run_and_no_second_fix() -> Result<()> {
    for claimed_late in [false, true] {
        let r = Rig::new(&format!("retry-claimed-{claimed_late}"), "red", |cfg| {
            cfg.repo
                .values_mut()
                .for_each(|repo| repo.provider = ProviderKind::Anvil);
        })?;
        let (issue, head) = r.pr("evidence")?;
        r.tick()?;
        assert_eq!(r.state(&head)?, Some(CheckState::Fail));
        r.fix_ended(issue)?;
        r.mode("mac")?;
        let gate = r.ctl.join("machine-wt-1");
        fifo(&gate)?;
        r.start()?;
        let claim = || r.svc.queue_claim("demo", issue, "alice", Some(3600), true, "test");
        if !claimed_late {
            claim()?;
        }
        let mut machine = File::options().read(true).write(true).open(&gate)?;
        machine.write_all(b"go\n")?;
        r.svc.wait_check_worker();
        if claimed_late {
            claim()?;
        }
        assert_eq!(r.event("checks-remote-pass")?.data["head_sha"], head);
        assert_eq!(r.state(&head)?, Some(CheckState::Fail), "the retry is not over");
        std::fs::remove_file(&gate)?;
        r.svc.queue_unclaim("demo", issue, Some("alice"), false, "test")?;
        r.tick()?;
        assert_eq!(r.state(&head)?, Some(CheckState::Pass), "{claimed_late}");
        assert_eq!((r.entry(issue)?.round, r.count("runners")?), (1, 2), "{claimed_late}");
        let last = r.log()?.pop().context("no command ran")?;
        assert!(last.ends_with("--gate swift/test"), "{claimed_late}: {last}");
    }
    Ok(())
}
