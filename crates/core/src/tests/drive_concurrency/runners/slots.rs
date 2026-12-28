use super::super::GatedHarness;
use super::Rig;
use crate::check_runner::{RUNNER_WAIT, WORKER_WAIT};
use crate::config::Config;
use crate::drive::checks::ERROR_WAIT;
use crate::service::DroverService;
use anyhow::Result;
use std::fs::File;
use std::path::Path;

pub(super) fn busy_host(dir: &Path) -> Result<File> {
    let slot = crate::lockfile::open(&dir.join("state.ci.lock"))?;
    slot.try_lock()?;
    slot.set_len(0)?;
    let claim = serde_json::json!({
        "repo": "elsewhere", "issue": 900, "pr": 900, "branch": "b", "head": "h", "heavy": false, "overflow": false,
    });
    serde_json::to_writer(&slot, &claim)?;
    Ok(slot)
}

pub(super) fn slots(svc: &DroverService) -> Result<Vec<(String, usize, usize)>> {
    let row = |s: crate::model::CheckSlots| (s.runs_on.name, s.active, s.waiting);
    Ok(svc.status()?.check_slots.into_iter().map(row).collect())
}

pub(super) fn row(name: &str, active: usize, waiting: usize) -> (String, usize, usize) {
    (name.into(), active, waiting)
}

#[test]
fn a_pr_whose_remote_runner_failed_waits_for_the_busy_host_only() -> Result<()> {
    let r = Rig::new("slots-fallback", "unavailable", |_| {})?;
    let (issue, _) = r.pr("evidence")?;
    r.tick()?;
    assert_eq!(r.entry(issue)?.workflow.runner_skips.len(), 1);
    let host = busy_host(&r.dir)?;
    r.tick()?;
    let unfinished = crate::lockfile::try_acquire(&r.dir.join("state.ci-runners-1.lock"))?;
    assert_eq!(slots(&r.svc)?, [row("Host", 1, 1), row("runners", 0, 0)]);
    drop(unfinished);
    let machine = r.busy_machine(900, "h")?;
    r.tick()?;
    assert_eq!(slots(&r.svc)?, [row("Host", 1, 1), row("runners", 1, 0)]);
    r.host
        .with_state(|s| s.prs.values_mut().for_each(|pr| pr.draft = true))?;
    assert_eq!(slots(&r.another()?)?, [row("Host", 1, 0), row("runners", 1, 0)]);
    r.host
        .with_state(|s| s.prs.values_mut().for_each(|pr| pr.draft = false))?;
    drop((host, machine));
    assert_eq!(
        slots(&r.svc)?,
        [row("Host", 0, 0), row("runners", 0, 0)],
        "a free slot shows before the next drive"
    );
    r.tick()?;
    assert_eq!(slots(&r.svc)?, [row("Host", 0, 0), row("runners", 0, 0)]);
    Ok(())
}

#[test]
fn a_pr_that_may_use_each_busy_runner_counts_once_at_the_first() -> Result<()> {
    let gate = "./.gatekeeper/run check";
    for (command, waiting) in [(gate, [0, 1]), ("", [0, 1]), (" ", [0, 1]), ("true", [1, 0])] {
        let r = Rig::new("slots-command", "pass", |cfg| {
            cfg.repo
                .values_mut()
                .for_each(|repo| repo.check_cmd = Some(command.into()));
        })?;
        let (issue, _) = r.pr("evidence")?;
        let (_host, machine) = (busy_host(&r.dir)?, r.busy_machine(900, "h")?);
        r.tick()?;
        let reason = [WORKER_WAIT, RUNNER_WAIT][waiting[1]];
        assert!(r.waiting(issue)?.contains(reason), "{command}");
        assert_eq!(
            slots(&r.svc)?,
            [row("Host", 1, waiting[0]), row("runners", 1, waiting[1])],
            "{command}"
        );
        let need = r.entry(issue)?.workflow.slot_wait;
        assert_eq!(need.map(|n| n.plain_gate), Some(waiting[1] == 1));
        drop(machine);
        assert_eq!(slots(&r.svc)?, [row("Host", 1, waiting[0]), row("runners", 0, 0)]);
        r.tick()?;
        let went = std::fs::read_to_string(r.ctl.join("log"))?.contains("remote head=");
        assert_eq!(went, waiting[1] == 1, "`{command}` on the free runner");
    }
    Ok(())
}

#[test]
fn a_failed_check_that_waits_to_be_retried_counts_and_keeps_its_error() -> Result<()> {
    let h = GatedHarness::new("slots-retry", Config::default(), None)?;
    let issue = h.ready_issue_one_for_checks()?;
    h.gate.break_only(&[issue])?;
    h.daemon_tick()?;
    let error = h.waiting(issue)?;
    assert!(
        error.starts_with(ERROR_WAIT) && error.contains("unavailable"),
        "{error}"
    );
    assert_eq!(slots(&h.svc)?, [row("Host", 0, 0)]);
    let host = busy_host(&h.dir)?;
    h.daemon_tick()?;
    assert_eq!((h.waiting(issue)?, h.started(issue)?), (error, 1));
    assert_eq!(slots(&h.svc)?, [row("Host", 1, 1)]);
    drop(host);
    h.daemon_tick()?;
    assert_eq!(h.started(issue)?, 2);
    assert!(h.waiting(issue)?.starts_with(ERROR_WAIT));
    assert_eq!(slots(&h.svc)?, [row("Host", 0, 0)]);
    Ok(())
}

#[test]
fn a_manual_check_that_cannot_run_shows_its_error_and_frees_the_slot() -> Result<()> {
    let h = GatedHarness::new("slots-manual-error", Config::default(), None)?;
    let issue = h.ready_issue_one_for_checks()?;
    h.gate.break_only(&[issue])?;
    h.svc.drive_now(Some("demo"), "test")?;
    let shown = h.waiting(issue)?;
    assert!(
        shown.starts_with(ERROR_WAIT) && shown.contains("unavailable"),
        "{shown}"
    );
    assert_eq!(slots(&h.svc)?, [row("Host", 0, 0)]);
    h.gate.break_only(&[])?;
    h.svc.drive_now(Some("demo"), "test")?;
    assert_eq!(h.host.with_state(|s| s.checks.len())?, 1);
    Ok(())
}
