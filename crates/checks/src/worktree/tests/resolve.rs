use crate::process::running::Unsettled;
use crate::test_support::{git, push_change, strings, Clash, BRANCH, LOCK, REBUILD};
use crate::worktree::resolve::{left_at, recover, Prepared};
use crate::worktree::{ensure_issue_worktree, is_dirty, merge_parent, update_branch, update_prepared, UpdateOutcome};
use anyhow::{anyhow, Context, Result};
use std::time::Duration;

const COMMIT: &str = "git -c user.name=t -c user.email=t@t commit -qm mine";

#[test]
fn a_rebuilt_conflict_is_committed_and_pushed_as_a_merge() -> Result<()> {
    let mut clash = Clash::new("success", &["gen.txt"])?;
    let tip = git(&clash.seed, &["rev-parse", "staging"])?;
    let got = clash.update(&format!("{REBUILD}; echo rebuilt > list.txt; git add list.txt"))?;
    let UpdateOutcome::Updated { head, files, rebuilt } = got else {
        return Err(anyhow!("not merged: {got:?}"));
    };
    assert_eq!(
        (files, rebuilt),
        (strings(&["gen.txt"]), strings(&["gen.txt", "list.txt"]))
    );
    assert_eq!(clash.published()?, head);
    assert_eq!(
        git(&clash.wt, &["show", "-s", "--format=%P", "HEAD"])?,
        format!("{} {tip}", clash.head)
    );
    assert_eq!(
        git(&clash.wt, &["show", "-s", "--format=%B", "HEAD"])?,
        format!("Merge origin/staging into {BRANCH}")
    );
    assert_eq!(git(&clash.wt, &["show", "HEAD:gen.txt"])?, "rebuilt");
    assert!(!is_dirty(&clash.cfg, &clash.wt)? && left_at(&clash.wt).is_none());
    clash.head = head;
    ensure_issue_worktree(&clash.work, "demo", &clash.cfg, 1, BRANCH)?;
    assert_eq!(clash.update("exit 9")?, UpdateOutcome::UpToDate);
    assert_eq!(left_at(&clash.wt), None);
    Ok(())
}

#[test]
fn a_run_that_fails_or_leaves_the_conflict_open_is_refused() -> Result<()> {
    let mut clash = Clash::new("refused", &["gen.txt"])?;
    for (cmd, expected) in [
        (format!("{REBUILD}; echo oh no; exit 3"), "exited 3: oh no"),
        (format!("{REBUILD}; kill -9 $$"), "killed by a signal"),
        ("true".into(), "left unmerged paths: gen.txt"),
        ("git add gen.txt".into(), "left a conflict marker in gen.txt"),
        (
            "sed -i.bak '/^[<>]/d' gen.txt; rm gen.txt.bak; git add gen.txt".into(),
            "left a conflict marker in gen.txt",
        ),
    ] {
        clash.assert_refused(&cmd, &["gen.txt"], expected)?;
    }
    Ok(())
}

#[test]
fn a_run_that_touches_more_than_it_may_is_refused() -> Result<()> {
    let mut clash = Clash::new("strays", &["gen.txt"])?;
    for (cmd, expected) in [
        (format!("{REBUILD}; echo more >> code.txt"), "did not stage: code.txt"),
        (format!("{REBUILD}; echo log > new.log"), "did not stage: new.log"),
        (
            format!("{REBUILD}; echo x > plain.txt; echo x > old.txt; echo x > list.txt; git add ."),
            "not marked linguist-generated: old.txt, plain.txt",
        ),
        (
            format!("{REBUILD}; echo '* linguist-generated' > .gitattributes; git add ."),
            "not marked linguist-generated: .gitattributes",
        ),
        (format!("{REBUILD}; git rm -q plain.txt"), "plain.txt"),
    ] {
        clash.assert_refused(&cmd, &["gen.txt"], expected)?;
    }
    Ok(())
}

#[test]
fn a_run_that_takes_over_the_merge_is_refused() -> Result<()> {
    let mut clash = Clash::new("moved", &["gen.txt"])?;
    let moved = "resolve_cmd moved HEAD or ended the merge itself";
    for (cmd, expected) in [
        (format!("{REBUILD}; {COMMIT}"), moved),
        ("git merge --abort".into(), moved),
        ("git checkout -qf -B elsewhere".into(), moved),
        (format!("{REBUILD}; {LOCK}"), "index.lock"),
    ] {
        clash.assert_refused(&cmd, &["gen.txt"], expected)?;
    }
    Ok(())
}

#[test]
fn a_run_past_its_limit_is_stopped() -> Result<()> {
    let mut clash = Clash::new("timeout", &["gen.txt"])?;
    clash.cfg.rebuild.resolve_timeout_secs = 1;
    clash.assert_refused(
        &format!("{REBUILD}; echo x > left; sleep 60"),
        &["gen.txt"],
        "resolve_cmd: timed out after 1s",
    )
}

const UNENDED: &str = "perl -e 'if (!fork) { sleep 60; exit } setpgrp; $shell = getppid; \
                       open(F, \">$ARGV[0]/away\"); close(F); \
                       for (1..1200) { last if -e \"$ARGV[0]/go\"; \
                       if (getppid != $shell) { open(F, \">$ARGV[0]/ended\"); close(F) } \
                       select(undef, undef, undef, 0.05) }' \"$ctl\" >/dev/null 2>&1 9<&- & \
                       while ! [ -e \"$ctl/away\" ]; do sleep 0.05; done";

#[test]
fn a_merge_whose_command_could_not_be_ended_is_left_alone_until_nothing_of_it_runs() -> Result<()> {
    let mut clash = Clash::new("unended", &["gen.txt"])?;
    let ctl = clash.tmp.display();
    clash.cfg.resolve_cmd = Some(format!("ctl='{ctl}'; {REBUILD}; {LOCK}; {UNENDED}"));
    let shutdown = clash.tmp.join("ended");
    let update = Prepared {
        cwd: &clash.wt,
        branch: BRANCH,
        head: &clash.head,
        stop: &|| shutdown.exists(),
    };
    let err = update_prepared(&clash.cfg, &update).err().context("it was merged")?;
    assert!(shutdown.exists() && err.is::<Unsettled>(), "{err:#}");
    let place = clash.work.join("demo/repo.git/worktrees/issue-1");
    let left_alone = || -> Result<()> {
        assert_eq!(left_at(&clash.wt).as_ref(), Some(&clash.head));
        assert!(merge_parent(&clash.cfg, &clash.wt)?.is_some() && place.join("index.lock").exists());
        assert_eq!(std::fs::read_to_string(clash.wt.join("gen.txt"))?, "rebuilt\n");
        Ok(())
    };
    left_alone()?;

    let run = std::fs::read_dir(place.join("drover-checks"))?.next();
    let record = run.context("no record")??.path().join("record");
    let kept = record.with_file_name("kept");
    std::fs::rename(&record, &kept)?;
    std::fs::create_dir(&record)?;
    let again = || recover(&clash.cfg, &clash.wt, BRANCH, &clash.head);
    assert!(again().is_err_and(|err| err.is::<Unsettled>()));
    left_alone()?;

    std::fs::remove_dir(&record)?;
    std::fs::rename(&kept, &record)?;
    std::fs::write(clash.tmp.join("go"), "")?;
    again()?;
    clash.assert_untouched("nothing of it runs")
}

#[test]
fn a_code_conflict_beside_a_generated_one_goes_to_a_lane() -> Result<()> {
    let mut clash = Clash::new("mixed", &["gen.txt", "code.txt"])?;
    clash.assert_refused(REBUILD, &["code.txt", "gen.txt"], "left unmerged paths: code.txt")
}

#[test]
fn marker_lines_both_sides_already_had_are_not_leftovers() -> Result<()> {
    let mut clash = Clash::new("known-markers", &["gen.txt"])?;
    let title = "Title\n=======\n";
    clash.head = push_change(&clash.seed, BRANCH, BRANCH, "gen.txt", &format!("{title}pr\n"))?;
    let wt = ensure_issue_worktree(&clash.work, "demo", &clash.cfg, 1, BRANCH)?.worktree;
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, clash.head);
    let twice = "printf 'Title\\n=======\\n=======\\n' > gen.txt; git add gen.txt";
    clash.assert_refused(twice, &["gen.txt"], "left a conflict marker")?;
    let got = clash.update("printf 'Title\\n=======\\nboth\\n' > gen.txt; git add gen.txt")?;
    assert!(matches!(got, UpdateOutcome::Updated { .. }), "{got:?}");
    Ok(())
}

#[test]
fn a_rejected_push_leaves_no_local_merge() -> Result<()> {
    let mut clash = Clash::new("push", &["gen.txt"])?;
    let origin = clash.tmp.join("origin.git");
    let hook = origin.join("hooks/pre-receive");
    std::fs::create_dir_all(origin.join("hooks"))?;
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n")?;
    std::process::Command::new("chmod").arg("+x").arg(&hook).status()?;
    assert!(clash.update(REBUILD).is_err());
    clash.assert_untouched("rejected push")
}

#[test]
fn a_run_counts_as_a_heavy_command_and_waits_when_the_host_is_full() -> Result<()> {
    let mut clash = Clash::new("slots", &["gen.txt"])?;
    let (_, pool) = clash.one_slot()?;
    let busy = pool.check(7, Duration::ZERO)?.ok_or_else(|| anyhow!("no slot"))?;
    assert_eq!(clash.update(REBUILD)?, UpdateOutcome::NoCapacity);
    clash.assert_untouched("no slot")?;
    drop(busy);
    let queue = clash.tmp.canonicalize()?.join("state.heavy/queue.json");
    let got = clash.update(&format!(
        "grep -q resolve_cmd '{}' && {{ {REBUILD}; }}",
        queue.display()
    ))?;
    assert!(matches!(got, UpdateOutcome::Updated { .. }), "{got:?}");
    Ok(())
}

#[test]
fn every_merge_is_marked_before_it_starts_and_unmarked_after_it_ends() -> Result<()> {
    let mut clash = Clash::new("marked", &["gen.txt"])?;
    let seen = clash.tmp.join("seen");
    let info = clash.work.join("demo/repo.git/info");
    std::fs::create_dir_all(&info)?;
    std::fs::write(info.join("attributes"), "gen.txt merge=probe\n")?;
    for (cmd, driver_exit) in [(None, 1), (Some("exit 3"), 1), (None, 0)] {
        let driver = format!(
            "cp \"$(git rev-parse --git-path drover-resolve)\" '{}'; exit {driver_exit}",
            seen.display()
        );
        git(&clash.wt, &["config", "merge.probe.driver", &driver])?;
        clash.cfg.resolve_cmd = cmd.map(Into::into);
        let got = update_branch(&clash.cfg, &clash.wt, BRANCH, &clash.head)?;
        assert_eq!(
            matches!(got, UpdateOutcome::Updated { .. }),
            driver_exit == 0,
            "{got:?}"
        );
        assert_eq!(std::fs::read_to_string(&seen)?, clash.head);
        std::fs::remove_file(&seen)?;
        assert_eq!(left_at(&clash.wt), None);
    }
    Ok(())
}
