use super::rig::Rig;
use super::{DONE, NEW_TEXT};
use crate::db::Store;
use crate::drive::lookup::tests::{acted, tells};
use crate::host::fake::FakeState;
use crate::host::RepoHost;
use crate::model::cloud::run::Step;
use anyhow::{Context, Result};
use drover_checks::test_support::{git, git_hook, push_change};
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

fn a_result_waits_for_a_silent_host_and_is_published_once_it_answers(case: &str) -> Result<()> {
    let rig = Rig::started(&format!("silent-{case}"))?;
    let (head, made) = (rig.published()?, rig.commit("file", "from the VM")?);
    let (origin, no_answer) = (rig.tmp.join("origin.git"), "mv \"$PWD\" \"${PWD%/*}/away.git\"; exit 1");
    match case {
        "api" => rig.host.with_state(|s| s.fail_get_pr.extend([rig.pr]))?,
        "git" => rig.git_answers(false)?,
        "push" => git_hook(&origin, "pre-receive", no_answer)?,
        _ => rig.host.with_state(|s| s.busy_update_pr = 9)?,
    }
    rig.ends(NEW_TEXT)?;
    rig.tick("the host does not answer about PR #2")?;
    assert!(!acted(&rig.drive()?, "does not answer"), "told once");
    let waiting = rig.entry()?.waiting.context("no reason")?;
    assert!(waiting.contains("the host does not answer"), "{waiting}");
    assert_eq!((rig.ran()?, rig.is_out()?), (vec![true], true));
    rig.host.with_state(|s| s.fail_get_pr.clear())?;
    rig.host.with_state(|s| s.busy_update_pr = 0)?;
    rig.git_answers(true)?;
    if case == "push" {
        git_hook(&origin, "pre-receive", "exit 0")?;
    }
    assert_eq!(rig.published()?, head);
    rig.tick("`issue-1` has its commits")?;
    assert_eq!(rig.shown()?, (made, DONE.into()));
    assert_eq!((rig.ran()?, rig.entry()?.workflow.fixes_here), (vec![true], None));
    Ok(())
}

#[test]
fn a_push_that_arrived_counts_whatever_git_says() -> Result<()> {
    let rig = Rig::started("push-misleads")?;
    let made = rig.commit("file", "from the VM")?;
    let misleading = "echo 'notice: [rejected] other-branch' >&2; kill -9 $PPID";
    git_hook(&rig.tmp.join("origin.git"), "post-receive", misleading)?;
    rig.ends("Done.")?;
    rig.tick("`issue-1` has its commits")?;
    assert_eq!((rig.published()?, rig.landed()?), (made, Some(true)));
    Ok(())
}

fn a_result_that_the_branch_already_has_is_done_and_changes_nothing(more: bool) -> Result<()> {
    let rig = Rig::started(&format!("landed-{more}"))?;
    let made = rig.commit("file", "from the VM")?;
    let folder = rig.run()?.folder;
    git(&folder, &["push", "-q", "origin", "HEAD:refs/heads/issue-1"])?;
    let seed = rig.tmp.join("seed");
    git(&seed, &["fetch", "-q", "origin"])?;
    let mut want = made;
    if more {
        want = push_change(&seed, "issue-1", &want, "other", "theirs")?;
    }
    rig.ends(NEW_TEXT)?;
    rig.drive()?;
    assert_eq!((rig.shown()?, rig.landed()?), ((want, "Fixes #1".into()), Some(true)));
    assert_eq!(rig.entry()?.workflow.fixes_here, None);
    Ok(())
}

fn a_text_that_somebody_changed_meanwhile_stays_and_only_commits_go(commits: bool, theirs: &str) -> Result<()> {
    let rig = Rig::started(&format!("text-{commits}-{}", theirs.len()))?;
    let mut want = rig.published()?;
    if commits {
        want = rig.commit("file", "from the VM")?;
    }
    rig.host.edit_pr(rig.pr, None, Some(theirs))?;
    rig.ends(NEW_TEXT)?;
    tells(&rig.drive()?, &["somebody changed the PR's text"]);
    assert_eq!(rig.shown()?, (want, theirs.into()));
    let ran = if commits { vec![true] } else { vec![true, false] };
    assert_eq!((rig.ran()?, rig.entry()?.workflow.fixes_here), (ran, None));
    Ok(())
}

#[test]
fn a_paused_repo_frees_the_machine_and_publishes_only_after_the_pause() -> Result<()> {
    let mut rig = Rig::started("paused")?;
    let head = rig.published()?;
    let made = rig.commit("file", "from the VM")?;
    rig.paused(true);
    rig.drive()?;
    assert!(rig.run()?.note.is_none(), "a running fix goes on");
    rig.ends(NEW_TEXT)?;
    for _ in 0..2 {
        rig.drive()?;
        assert!(rig.vms.with_state(|s| s.lanes.is_empty())?);
        assert_eq!(rig.run()?.tip.as_ref(), Some(&made));
        assert_eq!(rig.shown()?, (head.clone(), "Fixes #1".into()));
    }
    rig.paused(false);
    rig.drive()?;
    assert_eq!(rig.shown()?, (made, DONE.into()));
    Ok(())
}

fn a_text_alone_is_a_result_also_if_the_pr_has_it_already(there: bool, moved: bool) -> Result<()> {
    let rig = Rig::started(&format!("text-there-{there}-{moved}"))?;
    let text = if there { DONE } else { "Fixes #1" };
    rig.host.edit_pr(rig.pr, None, Some(text))?;
    if moved {
        push_change(&rig.tmp.join("seed"), "issue-1", &rig.published()?, "other", "theirs")?;
    }
    rig.ends(NEW_TEXT)?;
    rig.drive()?;
    let shown = (rig.landed()?, rig.body()?);
    assert_eq!(shown, (Some(!moved), DONE.into()), "it belongs to its head");
    Ok(())
}

static DB: Mutex<PathBuf> = Mutex::new(PathBuf::new());

fn the_owner_stops(_: &mut FakeState, _: u64) -> Result<()> {
    let store = Store::open(&DB.lock().unwrap_or_else(PoisonError::into_inner))?;
    match store.cloud_run_out("demo", 1)? {
        Some(run) if run.step == Step::Noted => store.stop_cloud_run(&run.lane).map(drop),
        _ => Ok(()),
    }
}

#[test]
fn a_stop_while_drover_looks_at_the_pr_keeps_the_result_from_it() -> Result<()> {
    for commits in [true, false] {
        let rig = Rig::started(&format!("stop-late-{commits}"))?;
        let head = rig.published()?;
        if commits {
            rig.commit("file", "from the VM")?;
        }
        *DB.lock().unwrap_or_else(PoisonError::into_inner) = rig.tmp.join("drover.db");
        rig.host.with_state(|s| s.on_get_pr = Some(the_owner_stops))?;
        rig.ends(if commits { "Done." } else { NEW_TEXT })?;
        rig.tick("the owner stopped the lane or parked the issue")?;
        assert_eq!((rig.shown()?, rig.landed()?), ((head, "Fixes #1".into()), Some(false)));
    }
    Ok(())
}

drover_checks::cases! {
    a_result_waits_for_a_silent_host_and_is_published_once_it_answers {
        api: "api"; busy: "busy"; git: "git"; push: "push";
    }
    a_result_that_the_branch_already_has_is_done_and_changes_nothing {
        alone: false; with_more: true;
    }
    a_text_that_somebody_changed_meanwhile_stays_and_only_commits_go {
        by_hand: true, "Fixes #1\n\nBy hand."; one_more_line: true, "Fixes #1\n";
        no_commits: false, "Fixes #1\n\nBy hand.";
    }
    a_text_alone_is_a_result_also_if_the_pr_has_it_already {
        there_and_moved: true, true; there: true, false; new: false, false;
    }
}
