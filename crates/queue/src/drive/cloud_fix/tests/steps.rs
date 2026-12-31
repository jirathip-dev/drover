use super::rig::{at, Rig};
use super::{DONE, NEW_TEXT};
use crate::model::cloud::run::{CloudEnd, Step};
use anyhow::{Context, Result};
use drover_checks::test_support::git;

fn goes_through(whole: bool, when: &str, starts: bool) -> Result<()> {
    let rig = Rig::new("steps", "checks")?;
    if starts {
        rig.stops_before(when)?;
    }
    rig.drive()?;
    let (head, made) = (rig.published()?, rig.commit("file", "from the VM")?);
    let (landed, end) = (whole, super::rig::whole(&made));
    rig.shed_says(CloudEnd { landed, ..end })?;
    rig.ends(NEW_TEXT)?;
    if !starts {
        rig.stops_before(when)?;
    }
    for _ in 0..3 {
        rig.drive()?;
    }
    let (want, text) = if whole { (made, DONE) } else { (head, "Fixes #1") };
    assert_eq!(rig.shown()?, (want, text.into()));
    let ran = if whole { vec![true] } else { vec![true, false] };
    assert_eq!((rig.ran()?, rig.landed()?, rig.is_out()?), (ran, Some(whole), false));
    let edits = rig.host.with_state(|s| s.pr_edits.len())?;
    assert_eq!((rig.clouds()?, edits), ((1, 0), usize::from(whole)));
    let kept = git(&rig.clone, &["for-each-ref", "refs/drover/cloud"])?.lines().count();
    assert_eq!(kept, if whole { 2 } else { 3 }, "the pins of both tips, and a text");
    let work = std::fs::read_dir(rig.clone.parent().context("no folder")?)?;
    let is_left = |item: &std::fs::DirEntry| item.file_name().to_string_lossy().starts_with("cloud-fix-");
    assert_eq!(work.flatten().filter(is_left).count(), 0);
    Ok(())
}

macro_rules! stops {
    ($($name:ident: $whole:literal, $starts:literal, $when:expr;)*) => {$(
        #[test]
        fn $name() -> Result<()> {
            goes_through($whole, &$when, $starts)
        }
    )*};
}

stops! {
    a_stop_before_shed_is_asked: true, true, at(Step::Asked);
    a_stop_before_a_good_end_is_saved: true, false, at(Step::Stopped);
    a_stop_before_a_good_end_is_noted: true, false, at(Step::Noted);
    a_stop_before_the_push: true, false, "NEW.data LIKE '%\"pushes\":1%'";
    a_stop_before_a_good_result_is_decided: true, false, at(Step::Decided);
    a_stop_before_the_end_of_a_good_result: true, false, "NEW.out = 0";
    a_stop_before_a_bad_end_is_saved: false, false, at(Step::Stopped);
    a_stop_before_a_bad_end_is_noted: false, false, at(Step::Noted);
    a_stop_before_a_bad_result_is_decided: false, false, at(Step::Decided);
    a_stop_before_the_end_of_a_bad_result: false, false, "NEW.out = 0";
}

#[test]
fn a_stop_before_the_prompt_asks_once_and_never_prompts() -> Result<()> {
    let early = Rig::new("steps-prompted", "checks")?;
    early.stops_before(&at(Step::Prompted))?;
    early.drive()?;
    assert_eq!((early.is_out()?, early.clouds()?), (false, (0, 0)));
    assert_eq!((early.ran()?, early.asked()?), (vec![false], 1));
    Ok(())
}

#[test]
fn a_stop_after_the_prompt_prompts_no_second_time() -> Result<()> {
    let rig = Rig::new("steps-running", "checks")?;
    rig.stops_before(&at(Step::Running))?;
    let first = rig.run()?.lane;
    rig.drive()?;
    assert_eq!((rig.ran()?, rig.run()?.lane), (vec![true, false], first));
    assert_eq!(rig.clouds()?, (1, 0));
    Ok(())
}

#[test]
fn a_folder_that_a_cut_off_start_left_is_never_used_and_stays_if_somebody_changed_it() -> Result<()> {
    let rig = Rig::new("half", "checks")?;
    rig.stops_before(&at(Step::Asked))?;
    let half = rig.store.cloud_run_out("demo", 1)?.context("no run")?.folder;
    assert!(half.exists());
    std::fs::write(half.join("file"), "mine")?;
    rig.tick("has edits that are not committed")?;
    assert_eq!(std::fs::read_to_string(half.join("file"))?, "mine");
    assert_ne!(rig.run()?.folder, half);
    assert_eq!(rig.ran()?, [true]);
    Ok(())
}
