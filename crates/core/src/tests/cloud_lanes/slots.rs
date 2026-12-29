use super::{acted, entry, finish, Rig};
use crate::cloud::FULL_WAIT;
use crate::config::{ProviderKind, RepoConfig};
use crate::heavy::HEAVY_WAIT;
use crate::host::RepoHost;
use crate::model::{IssueStage, LaneInfo};
use anyhow::Result;

pub(super) const BUSY: &str = "drv-app-9-impl";

pub(super) fn heavy(repo: &mut RepoConfig) {
    repo.heavy = true;
    repo.max_in_flight = 2;
}

pub(super) fn one_slot(rig: &Rig, listed: bool) -> Result<()> {
    let mut cfg = (*rig.svc.read_cfg()?).clone();
    cfg.max_heavy_in_flight = Some(1);
    let app = cfg.repo("demo")?.clone();
    cfg.repo.insert("app".into(), app);
    if !listed {
        cfg.cloud.repos = vec!["app".into()];
    }
    rig.svc.replace_config(cfg)?;
    Ok(())
}

pub(super) fn full(tag: &str, listed: bool) -> Result<Rig> {
    let rig = Rig::new(tag, ProviderKind::Anvil, true, heavy)?;
    one_slot(&rig, listed)?;
    let busy = LaneInfo {
        name: BUSY.into(),
        repo: Some("app".into()),
        issue: Some(9),
        role: Some("impl".into()),
        state: "running".into(),
        ..LaneInfo::default()
    };
    rig.lanes.with_state(|s| s.lanes.insert(BUSY.into(), busy))?;
    rig.queue("AC: notes")?;
    Ok(rig)
}

fn holders(rig: &Rig) -> Result<Vec<String>> {
    let heavy = rig.svc.status()?.heavy;
    assert_eq!(heavy.active, heavy.holders.len());
    Ok(heavy.holders.into_iter().map(|h| h.lane).collect())
}

pub(super) fn waits(rig: &Rig, issue: u64) -> Result<bool> {
    let entry = entry(&rig.svc, issue)?;
    Ok(entry.waiting.as_deref() == Some(HEAVY_WAIT) && entry.stage == IssueStage::Queued && entry.lane.is_none())
}

#[test]
fn cloud_lanes_start_while_the_heavy_slots_are_full_up_to_max_in_flight() -> Result<()> {
    let rig = full("slots", true)?;
    rig.queue("AC: more notes")?;
    rig.queue("AC: even more notes")?;
    for _ in 0..2 {
        rig.tick()?;
        assert_eq!(rig.in_cloud()?.len(), 2);
        assert_eq!(rig.lanes.with_state(|s| s.spawned.len())?, 2);
        assert_eq!(holders(&rig)?, [BUSY]);
    }
    let third = entry(&rig.svc, 3)?;
    assert_eq!(third.stage, IssueStage::Queued);
    assert_ne!(third.waiting.as_deref(), Some(HEAVY_WAIT));
    Ok(())
}

#[test]
fn a_repo_that_is_not_listed_still_waits_for_a_heavy_slot() -> Result<()> {
    let rig = full("slots-unlisted", false)?;
    rig.tick()?;
    assert!(waits(&rig, 1)?);
    assert_eq!(rig.lanes.with_state(|s| s.spawned.len())?, 0);
    Ok(())
}

#[test]
fn a_failed_cloud_start_waits_for_a_heavy_slot_before_it_runs_here() -> Result<()> {
    let rig = full("slots-fallback", true)?;
    rig.lanes.with_state(|s| s.cloud_error = Some("no VM".into()))?;
    for _ in 0..2 {
        rig.tick()?;
        assert!(waits(&rig, 1)?);
        assert_eq!(rig.lanes.with_state(|s| s.spawned.len())?, 0);
        let told = rig.events("cloud-fallback")?;
        assert_eq!(told.len(), 1, "one try only: {told:?}");
        let waiting = told.first().and_then(|e| e.data.get("waiting")?.as_str());
        assert_eq!(waiting, Some(HEAVY_WAIT));
    }

    rig.lanes.with_state(|s| s.cloud_error = None)?;
    finish(&rig.lanes, BUSY, "done")?;
    rig.tick()?;
    assert_eq!(rig.in_cloud()?.len(), 0);
    assert!(!rig.last()?.prompt.contains("throwaway cloud machine"));
    assert_eq!(holders(&rig)?, [super::LANE]);
    Ok(())
}

#[test]
fn a_fallback_that_runs_here_takes_the_slot_from_the_next_one() -> Result<()> {
    let rig = full("slots-taken", true)?;
    rig.queue("AC: more notes")?;
    finish(&rig.lanes, BUSY, "done")?;
    rig.lanes.with_state(|s| s.cloud_error = Some("no VM".into()))?;
    rig.tick()?;
    assert_eq!(holders(&rig)?, [super::LANE]);
    assert!(waits(&rig, 2)?);
    Ok(())
}

#[test]
fn a_cloud_lane_does_not_start_over_an_open_pr_while_the_slots_are_full() -> Result<()> {
    let rig = full("slots-adopt", true)?;
    let pr = rig.host.create_pr("Add notes", "Fixes #1", "notes", "staging")?;
    rig.tick()?;
    assert_eq!(entry(&rig.svc, 1)?.pr_number, Some(pr.number));
    assert_eq!(rig.in_cloud()?.len(), 0);
    Ok(())
}

fn backlog(tag: &str, issues: usize, cap: usize) -> Result<Rig> {
    let rig = full(tag, true)?;
    let mut cfg = (*rig.svc.read_cfg()?).clone();
    if let Some(demo) = cfg.repo.get_mut("demo") {
        demo.max_in_flight = cap;
    }
    rig.svc.replace_config(cfg)?;
    for _ in 1..issues {
        rig.queue("AC: more notes")?;
    }
    Ok(rig)
}

fn asked(rig: &Rig) -> Result<usize> {
    rig.lanes.with_state(|s| s.cloud_asked.len())
}

fn tried(rig: &Rig, issues: u64) -> Result<Vec<u64>> {
    let mut out = Vec::new();
    for issue in 1..=issues {
        if entry(&rig.svc, issue)?.workflow.cloud_tried {
            out.push(issue);
        }
    }
    Ok(out)
}

#[test]
fn a_failed_start_ends_the_cloud_tries_of_that_drive_and_keeps_the_backlog_eligible() -> Result<()> {
    let rig = backlog("slots-outage", 8, 2)?;
    rig.lanes.with_state(|s| s.cloud_error = Some("no VM".into()))?;
    let told = rig.tick()?;
    assert!(acted(&told, "could not go to a cloud VM"), "{told:?}");
    assert_eq!((asked(&rig)?, tried(&rig, 8)?), (1, vec![1]));
    for issue in 1..=8 {
        assert!(waits(&rig, issue)?, "issue {issue}");
    }

    rig.lanes.with_state(|s| s.cloud_error = None)?;
    rig.tick()?;
    assert_eq!(rig.in_cloud()?.len(), 2);
    assert_eq!(tried(&rig, 8)?, [1, 2, 3]);
    Ok(())
}

#[test]
fn a_vm_limit_below_max_in_flight_uses_up_no_try() -> Result<()> {
    let rig = backlog("slots-vm-limit", 6, 4)?;
    rig.lanes.with_state(|s| s.cloud_max = Some(2))?;
    for (drive, asks) in [(1, 3), (2, 4)] {
        let told = rig.tick()?;
        assert_eq!(acted(&told, FULL_WAIT), drive == 1, "told once: {told:?}");
        assert_eq!((rig.in_cloud()?.len(), asked(&rig)?), (2, asks));
        assert_eq!(tried(&rig, 6)?, [1, 2]);
        let third = entry(&rig.svc, 3)?;
        assert_eq!(
            (third.stage, third.waiting.as_deref()),
            (IssueStage::Queued, Some(FULL_WAIT))
        );
        assert!(waits(&rig, 4)? && waits(&rig, 6)?);
        assert_eq!(rig.events("cloud-fallback")?.len(), 0);
    }

    rig.lanes.with_state(|s| s.cloud_max = Some(3))?;
    rig.tick()?;
    assert_eq!((rig.in_cloud()?.len(), tried(&rig, 6)?), (3, vec![1, 2, 3]));

    finish(&rig.lanes, BUSY, "done")?;
    rig.tick()?;
    assert_eq!(rig.in_cloud()?.len(), 3);
    assert_eq!(
        holders(&rig)?,
        ["drv-demo-4-impl"],
        "without a free VM, a free slot is used"
    );
    Ok(())
}

#[test]
fn a_prompt_that_may_not_leave_does_not_stop_the_next_issue() -> Result<()> {
    let rig = full("slots-private", true)?;
    rig.queue("AC: more notes")?;
    rig.host.with_state(|s| {
        if let Some(issue) = s.issues.get_mut(&1) {
            issue.body = "for SecretClient".into();
        }
    })?;
    let told = rig.tick()?;
    assert!(acted(&told, "could not go to a cloud VM"), "{told:?}");
    assert!(waits(&rig, 1)? && entry(&rig.svc, 2)?.workflow.cloud_lane);
    assert_eq!((asked(&rig)?, rig.in_cloud()?.len()), (1, 1));
    Ok(())
}

#[test]
fn a_repo_without_heavy_builds_waits_for_one_failing_start_per_drive() -> Result<()> {
    let rig = Rig::new("slots-light", ProviderKind::Anvil, true, |r| r.max_in_flight = 3)?;
    for _ in 0..3 {
        rig.queue("AC: notes")?;
    }
    rig.lanes.with_state(|s| s.cloud_error = Some("timed out".into()))?;
    rig.tick()?;
    assert_eq!((asked(&rig)?, rig.lanes.with_state(|s| s.spawned.len())?), (1, 3));
    assert_eq!(rig.events("cloud-fallback")?.len(), 1);
    Ok(())
}
