use super::rig::Rig;
use super::{DONE, NEW_TEXT};
use crate::drive::lookup::tests::claim;
use crate::host::RepoHost;
use crate::model::cloud::run::CloudEnd;
use crate::model::{IssueStage, PendingMerge};
use crate::shed::fake_runs::FakeEnd;
use crate::shed::LaneRunner;
use anyhow::{Context, Result};
use drover_store::test_support::stop_before;

#[test]
fn a_killed_cloud_fix_goes_on_here_once_shed_has_stopped_it() -> Result<()> {
    let rig = Rig::started("killed")?;
    let (head, made) = (rig.published()?, rig.commit("file", "half")?);
    rig.vms.with_state(|s| s.runs.fail_stop = true)?;
    rig.killed()?;
    rig.tick("Shed has not stopped cloud lane")?;
    rig.is_quiet()?;
    assert!(rig.is_out()? && rig.ran()? == [true]);
    rig.vms.with_state(|s| s.runs.fail_stop = false)?;
    rig.tick("spawned fix round 1 (checks failed)")?;
    assert_eq!((rig.ran()?, rig.published()?), (vec![true, false], head));
    rig.kept(&made)?;
    rig.goes_on(false)
}

fn a_stop_or_a_park_is_not_undone_by_a_later_unpark(live: bool) -> Result<()> {
    let rig = Rig::started(&format!("stop-{live}"))?;
    let (head, made) = (rig.published()?, rig.commit("file", "from the VM")?);
    rig.vms.with_state(|s| s.runs.fail_stop = true)?;
    if !live {
        rig.ends(NEW_TEXT)?;
    }
    assert!(rig.store.queue_stop_lane(&rig.lane()?, "owner")?.is_some());
    if live {
        rig.is_cut_off()?;
        rig.vms.stop_lane(&rig.run()?.lane)?;
    }
    rig.drive()?;
    assert!(rig.is_out()? && rig.entry()?.stage == IssueStage::Parked);
    rig.store.queue_set_parked("demo", 1, false, "owner")?;
    rig.vms.with_state(|s| s.runs.fail_stop = false)?;
    rig.tick("the owner stopped the lane or parked the issue")?;
    assert_eq!((rig.published()?, rig.asks()?), (head, 0));
    assert_eq!(rig.ran()?, [true, false]);
    rig.kept(&made)?;
    Ok(())
}

fn a_claimed_pr_gets_the_finished_work_of_a_cloud_fix_but_nothing_of_a_cut_off_one(cut: bool) -> Result<()> {
    let rig = Rig::started(&format!("claim-{cut}"))?;
    let head = rig.published()?;
    claim(&rig.store)?;
    let made = rig.commit("file", "from the VM")?;
    if cut {
        rig.is_cut_off()?;
    }
    rig.ends(NEW_TEXT)?;
    rig.drive()?;
    let want = if cut { (head, "Fixes #1") } else { (made.clone(), DONE) };
    assert_eq!(rig.shown()?, (want.0, want.1.into()));
    assert_eq!((rig.asks()?, rig.entry()?.lane, rig.ran()?), (0, None, vec![true]));
    if cut {
        rig.store.queue_unclaim_with_event("demo", 1, None, true, false, "t")?;
        rig.tick("spawned fix round")?;
        rig.kept(&made)?;
    }
    Ok(())
}

fn an_issue_that_is_over_on_the_host_ends_only_after_the_cloud_fix_and_starts_no_fix(case: &str) -> Result<()> {
    let rig = Rig::started(&case.replace(' ', "-"))?;
    let (state, end) = match case {
        "closed with an old claim" => ("closed", IssueStage::Closed),
        _ => ("merged", IssueStage::Merged),
    };
    let merge = PendingMerge::reviewed(&rig.host.get_pr(rig.pr)?);
    rig.host
        .with_state(|s| s.prs.values_mut().for_each(|p| p.state = state.into()))?;
    if case != "merged" {
        claim(&rig.store)?;
    }
    if case == "merged under a claim" {
        rig.change(|e| e.workflow.pending_merge = Some(merge))?;
    }
    let made = rig.commit("file", "half")?;
    rig.vms.with_state(|s| s.runs.fail_stop = true)?;
    rig.killed()?;
    if state == "closed" {
        rig.host.close_issue(1)?;
        rig.change(|e| e.claimed_until = Some(1))?;
    }
    rig.drive()?;
    assert!(rig.is_out()? && !rig.entry()?.stage.is_terminal(), "{case}");
    let refused = rig.store.queue_remove("demo", 1, "t").err().context("removed")?;
    assert!(refused.to_string().contains("stays in the queue"), "{refused}");
    rig.vms.with_state(|s| s.runs.fail_stop = false)?;
    rig.drive()?;
    assert_eq!((rig.is_out()?, rig.entry()?.stage), (false, end), "{case}");
    assert_eq!(rig.ran()?, [true], "{case}");
    rig.has_ref(&made)?;
    Ok(())
}

fn a_machine_that_may_still_be_up_is_recorded_once_also_without_the_host_or_in_a_pause(case: &str) -> Result<()> {
    let mut rig = Rig::started(&format!("machine-{}", case.len()))?;
    let lane = rig.lane()?;
    let (said, unsaid) = (FakeEnd::Is(CloudEnd::default()), FakeEnd::Unsaid);
    let end = if case == "paused" { unsaid } else { said };
    rig.vms.with_state(|s| (s.runs.fail_remove, s.runs.end) = (true, end))?;
    rig.ends("Done.")?;
    rig.may.ttl_mins = 30;
    if case == "stopped" {
        stop_before(&rig.store, Some(("events", "NEW.kind = 'cloud-machine-up'")))?;
        assert!(rig.drive().is_err());
        stop_before(&rig.store, None)?;
    }
    rig.paused(case == "paused");
    rig.host.with_state(|s| s.fail_list_prs = case == "silent host")?;
    for _ in 0..3 {
        drop(rig.drive());
    }
    let told = rig.event("cloud-machine-up")?.data;
    let names = [&told["lane"], &told["machine"]].map(|name| name.as_str());
    assert_eq!(
        (names, told["vm_ttl_mins"].as_u64()),
        ([Some(&*lane), Some("vm-1")], Some(120))
    );
    rig.vms.with_state(|s| s.runs.fail_remove = false)?;
    rig.time_is_over()?;
    drop(rig.drive());
    assert!(!rig.vms.with_state(|s| s.lanes.contains_key(&lane))?, "{case}");
    rig.event("cloud-machine-up")?;
    Ok(())
}

#[test]
fn a_fix_that_is_set_aside_waits_until_the_host_says_whether_its_pr_is_still_the_same() -> Result<()> {
    let rig = Rig::started("aside-silent")?;
    rig.git_answers(false)?;
    rig.host.with_state(|s| s.fail_get_pr.extend([rig.pr]))?;
    rig.ends("Done.")?;
    drop(rig.drive());
    assert!(rig.is_out()?);
    rig.git_answers(true)?;
    rig.host.with_state(|s| s.fail_get_pr.clear())?;
    rig.drive()?;
    assert_eq!((rig.ran()?, rig.entry()?.round), (vec![true, false], 1));
    Ok(())
}

drover_checks::cases! {
    a_stop_or_a_park_is_not_undone_by_a_later_unpark {
        live: true; ended: false;
    }
    a_claimed_pr_gets_the_finished_work_of_a_cloud_fix_but_nothing_of_a_cut_off_one {
        finished: false; cut_off: true;
    }
    an_issue_that_is_over_on_the_host_ends_only_after_the_cloud_fix_and_starts_no_fix {
        merged: "merged"; merged_under_a_claim: "merged under a claim";
        closed_with_an_old_claim: "closed with an old claim";
    }
    a_machine_that_may_still_be_up_is_recorded_once_also_without_the_host_or_in_a_pause {
        silent_host: "silent host"; paused: "paused"; stopped: "stopped";
    }
}
