use super::rig::{at, whole, Rig};
use super::{DONE, NEW_TEXT};
use crate::drive::lookup::tests::tells;
use crate::model::cloud::run::{CloudEnd, Step};
use crate::shed::fake_runs::FakeEnd;
use anyhow::{Context, Result};
use drover_checks::test_support::git;

#[test]
fn what_the_note_did_not_know_never_becomes_good_later() -> Result<()> {
    let rig = Rig::started("unknown")?;
    let (head, made) = (rig.published()?, rig.commit("file", "from the VM")?);
    rig.vms
        .with_state(|s| (s.runs.end, s.runs.fail_remove) = (FakeEnd::Unsaid, true))?;
    rig.ends(NEW_TEXT)?;
    rig.time_is_over()?;
    rig.tick("has not removed cloud lane")?;
    rig.vms.with_state(|s| s.runs.fail_remove = false)?;
    rig.shed_says(whole(&made))?;
    rig.tick("Drover pushed nothing")?;
    assert_eq!((rig.published()?, rig.ran()?), (head, vec![true, false]));
    Ok(())
}

#[test]
fn the_note_waits_while_shed_still_copies_and_every_copy_is_kept() -> Result<()> {
    let rig = Rig::started("pending")?;
    let first = rig.commit("file", "from the VM")?;
    rig.shed_says(CloudEnd::default())?;
    rig.ends(NEW_TEXT)?;
    rig.tick("still copies the commits")?;
    rig.is_quiet()?;
    let run = rig.run()?;
    assert!(run.step == Step::Stopped && run.folder.exists());
    assert!(rig.entry()?.waiting.context("no reason")?.contains("still copies"));
    let last = rig.commit("later", "from the VM")?;
    rig.shed_says(whole(&last))?;
    rig.tick("`issue-1` has its commits")?;
    assert_eq!(rig.published()?, last);
    rig.has_ref(&first)?;
    rig.has_ref(&last).map(drop)
}

fn an_answer_that_can_not_be_read_is_tried_again_until_the_machine_is_over(heals: bool) -> Result<()> {
    let rig = Rig::started(&format!("unread-{heals}"))?;
    let (head, made) = (rig.published()?, rig.commit("file", "from the VM")?);
    rig.ends(NEW_TEXT)?;
    rig.vms.with_state(|s| s.fail_read = true)?;
    rig.tick("does not give the last answer")?;
    rig.is_quiet()?;
    assert!(rig.is_out()? && rig.published()? == head);
    if heals {
        rig.vms.with_state(|s| s.fail_read = false)?;
        rig.drive()?;
        assert_eq!(rig.shown()?, (made, DONE.into()));
        return Ok(());
    }
    rig.time_is_over()?;
    rig.tick("last answer could not be read: fake lane read failed")?;
    assert_eq!(rig.published()?, head);
    Ok(())
}

#[test]
fn a_lane_with_our_name_and_another_id_is_never_touched() -> Result<()> {
    let rig = Rig::started("stranger")?;
    let lane = rig.lane()?;
    rig.vms.with_state(|s| {
        s.runs.strangers.insert(lane.clone());
        s.lanes.get_mut(&lane).map(|stranger| stranger.issue = Some(9))
    })?;
    rig.tick("the lane is gone from Shed")?;
    let left = rig
        .vms
        .with_state(|s| (s.lanes.contains_key(&lane), s.runs.ended.len()))?;
    assert_eq!((left, rig.ran()?), ((true, 0), vec![true, false]));
    rig.drive()?;
    let told = rig.store.events_of_kinds("demo", &["cloud-late-closed"])?;
    assert!(told.is_empty(), "nobody closed it: {told:?}");
    Ok(())
}

#[test]
fn a_silent_shed_is_told_once_and_nothing_else_starts() -> Result<()> {
    let rig = Rig::started("silent-shed")?;
    rig.vms.with_state(|s| s.runs.fail_look = true)?;
    rig.tick("Shed does not answer about cloud lane")?;
    rig.is_quiet()?;
    rig.vms.with_state(|s| s.runs.fail_look = false)?;
    rig.drive()?;
    assert_eq!(rig.entry()?.waiting.as_deref(), Some("checks failed"));
    assert_eq!(rig.ran()?, [true]);
    Ok(())
}

#[test]
fn a_commit_that_git_can_not_pin_holds_everything_up() -> Result<()> {
    let rig = Rig::started("no-pin")?;
    let (head, made) = (rig.published()?, rig.commit("file", "from the VM")?);
    let run = rig.run()?;
    let lock = rig.clone.join(format!("refs/drover/cloud/{}/pin/{made}.lock", run.id));
    std::fs::create_dir_all(lock.parent().context("no folder")?)?;
    std::fs::write(&lock, "")?;
    rig.ends(NEW_TEXT)?;
    rig.tick("Git does not keep the commits of a cloud fix")?;
    rig.is_quiet()?;
    let is_listed = rig.vms.with_state(|s| s.lanes.contains_key(&run.lane))?;
    assert_eq!((is_listed, run.folder.exists(), rig.published()?), (true, true, head));
    assert_eq!((rig.run()?.step, rig.is_out()?), (Step::Stopped, true));
    std::fs::remove_file(&lock)?;
    rig.tick("`issue-1` has its commits")?;
    assert_eq!(rig.published()?, made);
    rig.has_ref(&made).map(drop)
}

fn only_in_shed(rig: &Rig) -> Result<(String, CloudEnd)> {
    let made = rig.commit("file", "from the VM")?;
    git(&rig.run()?.folder, &["reset", "-q", "--hard", "HEAD~1"])?;
    git(&rig.clone, &["update-ref", "refs/shed-cloud/kept", &made])?;
    let end = CloudEnd {
        head: Some(made.clone()),
        kept: Some("refs/shed-cloud/kept".into()),
        gone: true,
        ..CloudEnd::default()
    };
    Ok((made, end))
}

fn what_shed_names_is_pinned_before_anything_else_happens(looks: bool) -> Result<()> {
    let rig = Rig::started(&format!("pinned-{looks}"))?;
    let (made, end) = only_in_shed(&rig)?;
    rig.ends("Done.")?;
    if looks {
        let (gone, kept) = (false, None);
        rig.shed_says(CloudEnd { gone, kept, ..end })?;
        rig.vms.with_state(|s| s.runs.fail_stop = true)?;
        rig.tick("Shed has not stopped cloud lane")?;
        rig.has_ref(&made)?;
        rig.vms
            .with_state(|s| (s.runs.fail_stop, s.runs.end) = (false, FakeEnd::Whole))?;
    } else {
        rig.shed_says(end)?;
        rig.stops_before(&at(Step::Stopped))?;
    }
    rig.drive()?;
    assert!(!rig.is_out()?);
    rig.kept(&made)?;
    Ok(())
}

fn after_the_note_only_the_pins_and_the_note_decide(stop: bool) -> Result<()> {
    let rig = Rig::started(&format!("after-note-{stop}"))?;
    let made = rig.commit("file", "from the VM")?;
    let folder = rig.run()?.folder;
    rig.ends(NEW_TEXT)?;
    rig.vms.with_state(|s| s.runs.forgets_end = !stop)?;
    if stop {
        rig.stops_before("json_extract(NEW.data, '$.removed') = 1")?;
        assert!(rig.vms.with_state(|s| s.lanes.is_empty())?);
    }
    rig.tick("`issue-1` has its commits")?;
    assert_eq!((rig.published()?, folder.exists()), (made, false));
    Ok(())
}

#[test]
fn a_shed_that_never_reports_the_end_gets_nothing_published() -> Result<()> {
    let rig = Rig::started("silent-end")?;
    let (head, made) = (rig.published()?, rig.commit("file", "from the VM")?);
    rig.vms.with_state(|s| s.runs.end = FakeEnd::Unsaid)?;
    rig.ends(NEW_TEXT)?;
    rig.tick("still copies the commits")?;
    rig.is_quiet()?;
    rig.time_is_over()?;
    let done = rig.drive()?;
    tells(&done, &["Drover pushed nothing", "spawned fix round 1 (checks failed)"]);
    assert_eq!(rig.shown()?, (head, "Fixes #1".into()));
    rig.kept(&made)?;
    rig.goes_on(false)
}

drover_checks::cases! {
    an_answer_that_can_not_be_read_is_tried_again_until_the_machine_is_over {
        heals: true; never: false;
    }
    what_shed_names_is_pinned_before_anything_else_happens {
        at_a_look: true; at_the_end: false;
    }
    after_the_note_only_the_pins_and_the_note_decide {
        forgotten: false; stopped: true;
    }
}
