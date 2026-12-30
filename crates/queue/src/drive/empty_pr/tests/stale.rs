use super::*;

const FRESH: &str = "drover/issue-1-fresh-2";

fn answered(tag: &str, choice: &str) -> Result<(Rig, String)> {
    let (rig, head) = Rig::landed(tag)?;
    rig.drive()?;
    rig.answer(choice)?;
    Ok((rig, head))
}

fn nothing_closed(rig: &Rig, pr: &str, why: &str) -> Result<()> {
    let actions = rig.drive()?;
    let said = |a: &String| a.contains("dropped the answer to close PR #10") && a.contains(why);
    assert!(actions.iter().any(said), "{why}: {actions:?}");
    assert_eq!(rig.states()?, (pr.into(), "open".into()), "{why}");
    let entry = rig.entry()?;
    assert_eq!(
        (entry.workflow.empty_pr, entry.stage),
        (None, IssueStage::Queued),
        "{why}"
    );
    assert_eq!((rig.asks()?.len(), rig.spent()?), (0, (0, 0)), "{why}");
    Ok(())
}

fn checkout(rig: &Rig) -> Result<PathBuf> {
    rig.trees.prepare("demo", &rig.cfg, 1, "drover/issue-1")
}

fn updated(tag: &str, choice: &str) -> Result<Rig> {
    let rig = Rig::new(tag)?;
    rig.work(1)?;
    rig.land(1)?;
    git(&rig.seed, &["checkout", "-q", "drover/issue-1"])?;
    git(&rig.seed, &["merge", "-q", "--no-edit", "staging"])?;
    git(&rig.seed, &["push", "-q", "origin", "drover/issue-1"])?;
    let head = git(&rig.seed, &["rev-parse", "HEAD"])?;
    rig.queue(1, &head, CheckState::Pass, Some("PASS"))?;
    rig.drive()?;
    rig.answer(choice)?;
    Ok(rig)
}

fn asked_again(rig: &Rig, says: &str) -> Result<()> {
    rig.drive()?;
    rig.drive()?;
    let asks = rig.asks()?;
    let [ask] = asks.as_slice() else { bail!("{asks:?}") };
    assert_eq!(ask.kind, EMPTY_PR_ASK_KIND);
    for part in [says, "The PR is already closed", "stays open until you answer again"] {
        assert!(ask.question.contains(part), "{part}: {}", ask.question);
    }
    assert_eq!(rig.states()?, ("closed".into(), "open".into()));
    assert_eq!((rig.entry()?.stage, rig.spent()?), (IssueStage::WaitingAsk, (0, 0)));
    Ok(())
}

fn revert(rig: &Rig) -> Result<()> {
    git(&rig.seed, &["checkout", "-q", "staging"])?;
    git(&rig.seed, &["revert", "--no-edit", "HEAD"])?;
    git(&rig.seed, &["push", "-q", "origin", "staging"])?;
    Ok(())
}

#[test]
fn bug_361_an_answer_never_closes_a_pr_that_is_not_the_one_asked_about() -> Result<()> {
    type Edit = fn(&mut HostPr);
    let edits: [(&str, Edit); 5] = [
        ("closed", |p| (p.state, p.head_sha) = ("closed".into(), "f".repeat(40))),
        ("closed", |p| {
            (p.state, p.base_branch) = ("closed".into(), "release".into());
        }),
        ("open", |p| p.base_branch = "release".into()),
        ("open", |p| p.same_repo = false),
        ("open", |p| p.issue = Some(7)),
    ];
    let (mut rig, head) = Rig::landed("other")?;
    for (state, edit) in edits {
        rig.reset()?;
        rig.queue(1, &head, CheckState::Pass, Some("PASS"))?;
        rig.drive()?;
        rig.answer(CLOSE_EMPTY_PR_AS_DONE)?;
        rig.edit_pr(edit)?;
        nothing_closed(&rig, state, "changed after the question")?;
    }
    Ok(())
}

#[test]
fn bug_361_a_revert_on_staging_drops_the_answer_and_the_pr_goes_on() -> Result<()> {
    for choice in [CLOSE_EMPTY_PR_AS_DONE, CLOSE_EMPTY_PR_AND_REQUEUE] {
        let (rig, _) = answered(&format!("reverted-{}", choice.len()), choice)?;
        revert(&rig)?;
        nothing_closed(&rig, "open", "work that is not on `staging`")?;
        rig.drive()?;
        assert_eq!((rig.entry()?.stage, rig.asks()?.len()), (IssueStage::Merged, 0));
    }

    let (rig, _) = answered("reverted-late", CLOSE_EMPTY_PR_AS_DONE)?;
    rig.host.with_state(|s| s.fail_close_issue.insert(1))?;
    rig.drive()?;
    assert_eq!(rig.states()?, ("closed".into(), "open".into()));
    rig.host.with_state(|s| s.fail_close_issue.clear())?;
    revert(&rig)?;
    nothing_closed(&rig, "closed", "work that is not on `staging`")
}

#[test]
fn bug_361_nothing_is_closed_while_staging_can_not_be_read() -> Result<()> {
    let (rig, _) = answered("unread", CLOSE_EMPTY_PR_AS_DONE)?;
    let (origin, away) = (rig.tmp.join("origin.git"), rig.tmp.join("away.git"));
    std::fs::rename(&origin, &away)?;
    rig.drive()?;
    let waiting = rig.entry()?.waiting.unwrap_or_default();
    assert!(waiting.contains("comparing PR #10 failed"), "{waiting}");
    assert_eq!(rig.states()?, ("open".into(), "open".into()));
    std::fs::rename(&away, &origin)?;
    rig.drive()?;
    assert_eq!(rig.states()?, ("closed".into(), "closed".into()));
    Ok(())
}

#[test]
fn bug_361_a_push_seen_only_by_the_fresh_lookup_opens_no_second_ask() -> Result<()> {
    let (rig, _) = answered("listed-old", CLOSE_EMPTY_PR_AS_DONE)?;
    rig.host.with_state(|s| {
        s.on_get_pr = Some(|s, number| {
            if let Some(pr) = s.prs.get_mut(&number) {
                pr.head_sha = "f".repeat(40);
            }
            Ok(())
        });
    })?;
    nothing_closed(&rig, "open", "changed after the question")
}

#[test]
fn bug_361_unpublished_work_in_the_checkout_stops_the_ask_and_the_close() -> Result<()> {
    let (mut rig, _) = Rig::landed("edited")?;
    rig.cfg.update_before_review = false;
    rig.edit(|e| e.last_verdict = None)?;
    let file = checkout(&rig)?.join("work-1.txt");
    std::fs::write(&file, "edited\n")?;
    let actions = rig.drive()?;
    let said = "its checkout has unpublished work: uncommitted local edits";
    assert!(actions.iter().any(|a| a.contains(said)), "{actions:?}");
    assert_eq!(rig.asks()?.len(), 0);
    assert_eq!(std::fs::read_to_string(&file)?, "edited\n");

    let (rig, _) = answered("edited-late", CLOSE_EMPTY_PR_AS_DONE)?;
    let file = checkout(&rig)?.join("work-1.txt");
    std::fs::write(&file, "edited\n")?;
    rig.drive()?;
    let waiting = rig.entry()?.waiting.unwrap_or_default();
    assert!(waiting.contains("stays open while its checkout"), "{waiting}");
    assert_eq!(rig.states()?, ("open".into(), "open".into()));
    std::fs::write(&file, "work\n")?;
    rig.drive()?;
    assert_eq!(rig.states()?, ("closed".into(), "closed".into()));
    Ok(())
}

#[test]
fn bug_361_a_refused_merge_with_local_edits_is_tried_again_and_not_called_empty() -> Result<()> {
    let rig = Rig::new("refused-edited")?;
    rig.queue(1, &rig.work(1)?, CheckState::Pass, Some("PASS"))?;
    std::fs::write(checkout(&rig)?.join("work-1.txt"), "edited\n")?;
    rig.host.with_state(|s| s.refuse_merge = Some(NO_CHANGES.into()))?;
    rig.drive()?;
    let tries = rig.entry()?.workflow.merge_retry.map(|r| r.tries);
    assert_eq!((rig.asks()?.len(), tries), (0, Some(1)));
    Ok(())
}

#[test]
fn bug_361_a_requeued_lane_starts_on_the_new_branch_from_staging() -> Result<()> {
    let (rig, _) = Rig::landed("requeued")?;
    let cwd = checkout(&rig)?;
    rig.drive()?;
    rig.answer(CLOSE_EMPTY_PR_AND_REQUEUE)?;
    rig.drive()?;
    let file = cwd.join("work-1.txt");
    std::fs::write(&file, "edited\n")?;
    rig.drive()?;
    let waiting = rig.entry()?.waiting.unwrap_or_default();
    assert!(
        waiting.contains("could not move to drover/issue-1-fresh-2"),
        "{waiting}"
    );
    assert_eq!(
        (rig.spent()?, std::fs::read_to_string(&file)?),
        ((0, 0), "edited\n".into())
    );

    std::fs::write(&file, "work\n")?;
    rig.drive()?;
    let entry = rig.entry()?;
    assert_eq!(
        (entry.stage, entry.workflow.impl_branch.as_deref()),
        (IssueStage::Impl, Some(FRESH))
    );
    assert_eq!(git(&cwd, &["branch", "--show-current"])?, FRESH);
    assert_eq!(
        git(&cwd, &["rev-parse", "HEAD"])?,
        git(&rig.seed, &["rev-parse", "staging"])?
    );
    assert_eq!(rig.spent()?, (1, 0));
    Ok(())
}

#[test]
fn bug_361_a_pr_is_done_only_while_staging_stands_still_and_otherwise_the_owner_is_asked_again() -> Result<()> {
    for choice in [CLOSE_EMPTY_PR_AS_DONE, CLOSE_EMPTY_PR_AND_REQUEUE] {
        let rig = updated(&format!("updated-{}", choice.len()), choice)?;
        revert(&rig)?;
        if choice == CLOSE_EMPTY_PR_AND_REQUEUE {
            rig.drive()?;
            assert_eq!(
                rig.states()?,
                ("closed".into(), "open".into()),
                "the work is done again"
            );
            continue;
        }
        nothing_closed(&rig, "open", "`staging` moved after the question")?;

        rig.drive()?;
        let asks = rig.asks()?;
        let [ask] = asks.as_slice() else { bail!("{asks:?}") };
        assert!(
            ask.question.contains("a part of it is not there now"),
            "{}",
            ask.question
        );
        assert_eq!((rig.states()?, rig.spent()?), (("open".into(), "open".into()), (0, 0)));
    }
    Ok(())
}

#[test]
fn bug_361_a_closed_pr_with_moved_staging_keeps_its_issue_open_until_the_owner_answers_again() -> Result<()> {
    for by_hand in [true, false] {
        let rig = updated(&format!("closed-reverted-{by_hand}"), CLOSE_EMPTY_PR_AS_DONE)?;
        if by_hand {
            rig.edit_pr(|p| p.state = "closed".into())?;
        } else {
            rig.host.with_state(|s| s.fail_close_issue.insert(1))?;
            rig.drive()?;
            rig.host.with_state(|s| s.fail_close_issue.clear())?;
        }
        revert(&rig)?;
        asked_again(&rig, "a part of it is not there now")?;
        rig.answer(CLOSE_EMPTY_PR_AND_REQUEUE)?;
        rig.drive()?;
        let entry = rig.entry()?;
        assert_eq!((entry.stage, entry.pr_number), (IssueStage::Queued, None));
        assert_eq!(rig.states()?, ("closed".into(), "open".into()));
    }
    Ok(())
}

#[test]
fn bug_361_a_second_answer_finishes_a_closed_pr_after_an_unrelated_change_on_staging() -> Result<()> {
    let (rig, _) = answered("moved-late", CLOSE_EMPTY_PR_AS_DONE)?;
    rig.host.with_state(|s| s.fail_close_issue.insert(1))?;
    rig.drive()?;
    rig.host.with_state(|s| s.fail_close_issue.clear())?;
    push_change(&rig.seed, "staging", "origin/staging", "other.txt", "other\n")?;
    asked_again(&rig, "its work is already on `staging`")?;
    rig.answer(CLOSE_EMPTY_PR_AS_DONE)?;
    rig.drive()?;
    assert_eq!(rig.states()?, ("closed".into(), "closed".into()));
    assert_eq!((rig.entry()?.stage, rig.spent()?), (IssueStage::Closed, (0, 0)));
    Ok(())
}

#[test]
fn bug_361_bundled_issues_stay_open_when_staging_moves_after_the_pr_was_closed() -> Result<()> {
    let rig = updated("bundle-reverted", CLOSE_EMPTY_PR_AS_DONE)?;
    let small = bundle(&rig, &["Small a"])?;
    rig.edit_pr(|p| p.state = "closed".into())?;
    revert(&rig)?;
    asked_again(&rig, "a part of it is not there now")?;
    for n in small {
        assert_eq!(rig.host.get_issue(n)?.state, "open", "#{n}");
    }
    Ok(())
}

#[test]
fn bug_361_an_answer_that_was_never_compared_with_staging_closes_nothing() -> Result<()> {
    let (rig, _) = answered("no-base", CLOSE_EMPTY_PR_AS_DONE)?;
    rig.edit(|e| {
        if let Some(empty) = e.workflow.empty_pr.as_mut() {
            empty.base = None;
        }
    })?;
    nothing_closed(&rig, "open", "could not compare it")
}

#[test]
fn bug_361_an_answer_about_a_closed_pr_that_was_never_compared_is_asked_again() -> Result<()> {
    for choice in [CLOSE_EMPTY_PR_AS_DONE, CLOSE_EMPTY_PR_AND_REQUEUE] {
        let (rig, _) = answered(&format!("no-base-closed-{}", choice.len()), choice)?;
        rig.edit_pr(|p| p.state = "closed".into())?;
        rig.edit(|e| {
            if let Some(empty) = e.workflow.empty_pr.as_mut() {
                empty.base = None;
            }
        })?;
        asked_again(&rig, "its work is already on `staging`")?;
    }
    Ok(())
}

fn replacement(rig: &Rig) -> Result<HostPr> {
    let new = HostPr {
        number: 11,
        head_branch: "replacement".into(),
        issue: Some(1),
        ..green_pr(&rig.work(2)?)
    };
    rig.host.with_state(|s| s.prs.insert(11, new.clone()))?;
    Ok(new)
}

#[test]
fn bug_361_an_adopted_pr_ends_the_answer_about_the_old_one() -> Result<()> {
    let (rig, _) = answered("adopted", CLOSE_EMPTY_PR_AS_DONE)?;
    let old = rig.entry()?.workflow.empty_pr;
    let new = replacement(&rig)?;
    rig.store.queue_add_from_pr("demo", 1, None, None, &[], &new, "owner")?;
    let entry = rig.entry()?;
    assert_eq!((entry.pr_number, entry.workflow.empty_pr), (Some(11), None));

    rig.edit(|e| e.workflow.empty_pr = old)?;
    let actions = rig.drive()?;
    assert!(
        actions.iter().any(|a| a.contains("the issue has another PR now")),
        "{actions:?}"
    );
    assert_eq!(rig.states()?, ("open".into(), "open".into()));
    let entry = rig.entry()?;
    assert_eq!((entry.pr_number, entry.workflow.empty_pr), (Some(11), None));
    Ok(())
}

#[test]
fn bug_361_a_pr_adopted_while_the_drive_compares_stops_the_close() -> Result<()> {
    let mut rig = Rig::new("adopting")?;
    let db = rig.tmp.join("drover.db");
    rig.store = Store::open(&db)?;
    let head = rig.work(1)?;
    rig.land(1)?;
    rig.queue(1, &head, CheckState::Pass, Some("PASS"))?;
    rig.drive()?;
    rig.answer(CLOSE_EMPTY_PR_AS_DONE)?;
    let new = replacement(&rig)?;
    drive_demo(
        &rig.cfg,
        &rig.store,
        &rig.host,
        &rig.lanes,
        &Blind {
            adopts: Some((db, new)),
        },
    )?;
    assert_eq!(rig.states()?, ("open".into(), "open".into()));
    assert_eq!(rig.entry()?.pr_number, Some(11));
    Ok(())
}

#[test]
fn bug_361_an_empty_pr_with_local_edits_is_held_and_never_merged() -> Result<()> {
    let (rig, _) = Rig::landed("held")?;
    let file = checkout(&rig)?.join("work-1.txt");
    std::fs::write(&file, "edited\n")?;
    let said = |actions: Vec<String>| actions.iter().any(|a| a.contains("unpublished work"));
    assert!(said(rig.drive()?));
    assert!(!said(rig.drive()?));
    let waiting = rig.entry()?.waiting.unwrap_or_default();
    assert!(waiting.contains("uncommitted local edits"), "{waiting}");
    assert_eq!((rig.spent()?, rig.asks()?.len()), ((0, 0), 0));

    std::fs::write(&file, "work\n")?;
    rig.drive()?;
    assert_eq!((rig.spent()?, rig.asks()?.len()), ((0, 0), 1));
    Ok(())
}

#[test]
fn bug_361_new_local_work_also_stops_the_retry_after_the_pr_was_closed() -> Result<()> {
    let (rig, _) = answered("retry-edited", CLOSE_EMPTY_PR_AS_DONE)?;
    let cwd = checkout(&rig)?;
    rig.host.with_state(|s| s.fail_close_issue.insert(1))?;
    rig.drive()?;
    assert_eq!(rig.states()?, ("closed".into(), "open".into()));
    rig.host.with_state(|s| s.fail_close_issue.clear())?;
    git(&rig.seed, &["push", "-q", "origin", "--delete", "drover/issue-1"])?;

    std::fs::write(cwd.join("work-1.txt"), "edited\n")?;
    rig.drive()?;
    let waiting = rig.entry()?.waiting.unwrap_or_default();
    assert!(waiting.contains("the issue of PR #10 stays open"), "{waiting}");
    git(&cwd, &["commit", "-q", "-am", "local"])?;
    rig.drive()?;
    let waiting = rig.entry()?.waiting.unwrap_or_default();
    assert!(waiting.contains("not on the published head"), "{waiting}");
    assert_eq!(rig.states()?, ("closed".into(), "open".into()));

    git(&cwd, &["reset", "-q", "--hard", "HEAD~1"])?;
    rig.drive()?;
    assert_eq!(rig.states()?, ("closed".into(), "closed".into()));
    Ok(())
}

#[test]
fn bug_361_the_linked_issue_must_be_the_same_as_at_the_question() -> Result<()> {
    let (rig, _) = answered("unlinked", CLOSE_EMPTY_PR_AS_DONE)?;
    rig.edit_pr(|p| p.issue = None)?;
    nothing_closed(&rig, "open", "changed after the question")?;

    for (title, text) in [("PR", "Part of #1"), ("PR", "Fixes #2"), ("Fix #2", "Fixes #1")] {
        let (rig, _) = Rig::landed("text-link")?;
        rig.edit_pr(|p| (p.issue, p.title, p.body) = (None, "PR".into(), "Fixes #1".into()))?;
        rig.drive()?;
        rig.answer(CLOSE_EMPTY_PR_AS_DONE)?;
        rig.edit_pr(|p| (p.title, p.body) = (title.into(), text.into()))?;
        nothing_closed(&rig, "open", "changed after the question")?;
    }

    let (rig, _) = Rig::landed("never-linked")?;
    rig.edit_pr(|p| p.issue = None)?;
    rig.drive()?;
    rig.answer(CLOSE_EMPTY_PR_AS_DONE)?;
    rig.drive()?;
    assert_eq!(rig.states()?, ("closed".into(), "closed".into()));
    Ok(())
}

#[test]
fn bug_361_a_pr_closed_by_hand_before_the_answer_still_follows_it() -> Result<()> {
    let (rig, _) = Rig::landed("by-hand")?;
    rig.drive()?;
    rig.edit_pr(|p| p.state = "closed".into())?;
    rig.drive()?;
    rig.answer(CLOSE_EMPTY_PR_AS_DONE)?;
    rig.drive()?;
    assert_eq!(rig.states()?, ("closed".into(), "closed".into()));
    Ok(())
}

#[test]
fn bug_361_a_requeue_never_returns_to_the_old_branch_when_the_host_deleted_it() -> Result<()> {
    for before in [true, false] {
        let (rig, _) = answered(&format!("deleted-{before}"), CLOSE_EMPTY_PR_AND_REQUEUE)?;
        let cwd = checkout(&rig)?;
        let delete = || git(&rig.seed, &["push", "-q", "origin", "--delete", "drover/issue-1"]);
        if before {
            delete()?;
        }
        rig.drive()?;
        assert_eq!(rig.entry()?.workflow.impl_branch.as_deref(), Some(FRESH));
        if !before {
            delete()?;
        }
        let staging = git(&rig.seed, &["rev-parse", "staging"])?;
        git(
            &rig.seed,
            &["push", "-q", "origin", &format!("staging:refs/heads/{FRESH}")],
        )?;
        rig.drive()?;
        let next = "drover/issue-1-fresh-3";
        assert_eq!(rig.entry()?.workflow.impl_branch.as_deref(), Some(next));
        assert_eq!(git(&cwd, &["branch", "--show-current"])?, next);
        assert_eq!((git(&cwd, &["rev-parse", "HEAD"])?, rig.spent()?), (staging, (1, 0)));
    }
    Ok(())
}

#[test]
fn bug_361_a_new_branch_that_holds_other_commits_starts_no_lane() -> Result<()> {
    let (rig, head) = answered("stale-fresh", CLOSE_EMPTY_PR_AND_REQUEUE)?;
    let cwd = checkout(&rig)?;
    rig.drive()?;
    git(&cwd, &["checkout", "-q", "-B", FRESH, &head])?;
    rig.drive()?;
    let waiting = rig.entry()?.waiting.unwrap_or_default();
    assert!(waiting.contains("commits that are not on staging"), "{waiting}");
    assert_eq!(rig.spent()?, (0, 0));

    rig.edit(|e| e.workflow.impl_started(1))?;
    rig.drive()?;
    assert_eq!(rig.spent()?, (1, 0));
    Ok(())
}
