use super::{acct, acted, entry, pinned, Rig};
use crate::config::ProviderKind;
use crate::model::{IssueStage, QueueEntry};
use anyhow::Result;

const NO_VM: &str = "cloud VM start failed: 2 cloud machine(s) in use, limit is 2";

fn list(rig: &Rig, free: bool) -> Result<()> {
    let state = if free { "signed_in" } else { "at_limit" };
    let rows = vec![acct("work", "at_limit"), acct("bob", state)];
    rig.lanes.with_state(|s| s.accounts.insert("claude".into(), rows))?;
    Ok(())
}

fn waits_for_room(held: &QueueEntry) -> bool {
    let why = held.waiting.as_deref().unwrap_or_default();
    held.stage == IssueStage::Queued && held.lane.is_none() && why.starts_with("no account has room for claude lanes")
}

#[test]
fn a_cloud_lane_whose_account_shed_picks_starts_although_drovers_accounts_are_full() -> Result<()> {
    let rig = Rig::new("room-unpinned", ProviderKind::Anvil, true, |_| {})?;
    rig.svc.with_store(|s| s.set_active_account("claude", "work"))?;
    list(&rig, false)?;
    rig.queue("AC: notes")?;
    rig.tick()?;
    assert_eq!(rig.in_cloud()?.len(), 1);
    assert_eq!(rig.events("account-rotated")?.len(), 0);
    Ok(())
}

#[test]
fn a_cloud_lane_with_a_pinned_account_waits_or_starts_on_the_next_one() -> Result<()> {
    let rig = pinned("room-pinned")?;
    list(&rig, false)?;
    rig.tick()?;
    assert_eq!(rig.in_cloud()?.len(), 0);
    assert!(waits_for_room(&entry(&rig.svc, 1)?));
    assert!(!entry(&rig.svc, 1)?.workflow.cloud_tried);
    list(&rig, true)?;
    rig.tick()?;
    let started = rig.in_cloud()?;
    assert_eq!(started.first().and_then(|(s, _)| s.account.as_deref()), Some("bob"));
    Ok(())
}

#[test]
fn a_cloud_lane_that_may_not_fall_back_for_lack_of_room_waits() -> Result<()> {
    for (error, tries, tag) in [("no VM", 1, "room-outage"), (NO_VM, 3, "room-vm-limit")] {
        let rig = Rig::new(tag, ProviderKind::Anvil, true, |_| {})?;
        rig.svc.with_store(|s| s.set_active_account("claude", "work"))?;
        list(&rig, false)?;
        rig.lanes.with_state(|s| s.cloud_error = Some(error.into()))?;
        rig.queue("AC: notes")?;
        for _ in 0..3 {
            let told = rig.tick()?;
            assert!(!acted(&told, "spawned"), "{told:?}");
            let held = entry(&rig.svc, 1)?;
            assert!(waits_for_room(&held), "{tag}: {held:?}");
        }
        assert_eq!(rig.lanes.with_state(|s| s.cloud_asked.len())?, tries, "{tag}");
        assert_eq!(rig.events("drive-error")?.len(), 0);
        list(&rig, true)?;
        rig.tick()?;
        assert_eq!(rig.last()?.account.as_deref(), Some("bob"), "{tag}");
    }
    Ok(())
}
