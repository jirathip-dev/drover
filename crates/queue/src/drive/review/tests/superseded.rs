use super::errored::errored;
use super::{done, folder, Bench, FIRST, LANE};
use crate::host::RepoHost;
use crate::model::LaneInfo;
use anyhow::{anyhow, Result};
use std::path::Path;

const NO_VERDICT: &str = "Looked at it, ran out of time.";
const PUSHED: &str = "ffffffffffffffffffffffffffffffffffffffff";

fn ends() -> [(LaneInfo, String); 5] {
    let fail = format!("{FIRST}\nVERDICT: FAIL");
    [
        (done(), fail.clone()),
        (errored(), fail),
        (done(), "VERDICT: PASS".into()),
        (done(), NO_VERDICT.into()),
        (errored(), NO_VERDICT.into()),
    ]
}

impl Bench {
    fn push_before_the_harvest(&self, after_the_pr_list: bool) -> Result<()> {
        let host = self.host.clone();
        let push = move || {
            host.with_state(|s| {
                s.cached_prs.clone_from(&s.prs);
                for pr in s.prs.values_mut() {
                    pr.head_sha = PUSHED.into();
                }
            })
        };
        if after_the_pr_list {
            self.lanes.on_next_list(push)
        } else {
            push()
        }
    }

    fn replace_the_pr(&self, same_head: bool) -> Result<u64> {
        let reviewed = self.host.with_state(|s| {
            let mut last = String::new();
            for pr in s.prs.values_mut() {
                pr.state = "closed".into();
                last.clone_from(&pr.head_sha);
            }
            last
        })?;
        let new = self
            .host
            .create_pr("Parse rows again", "Fixes #1", "drover/issue-1", "staging")?;
        self.host.with_state(|s| {
            for pr in s.prs.values_mut().filter(|pr| pr.number == new.number) {
                pr.head_sha = if same_head { reviewed.clone() } else { PUSHED.into() };
            }
        })?;
        Ok(new.number)
    }

    fn assert_nothing_kept(&self, case: &str) -> Result<()> {
        assert_eq!(self.comments()?, Vec::<String>::new(), "{case}");
        let verdicts = self
            .store
            .events_of_kinds("demo", &["review-verdict", "verify-verdict"])?;
        assert_eq!(verdicts.len(), 0, "{case}");
        assert_eq!(self.queued()?.all_rounds(), 0, "{case}");
        assert_eq!(self.store.list_asks(Some("demo"), true)?.len(), 0, "{case}");
        Ok(())
    }
}

fn dropped_after_a_push(
    cwd: &Path,
    stage: &str,
    (lane, said): (LaneInfo, String),
    after_the_pr_list: bool,
) -> Result<()> {
    let mut bench = Bench::at(cwd, stage)?;
    bench.cfg.max_rounds = 1;
    let reviewed = bench.queued()?.head_sha;
    let case = format!("{stage} {} {said} after_the_pr_list={after_the_pr_list}", lane.state);
    bench.review_ends(lane, &[&said], "")?;
    bench.push_before_the_harvest(after_the_pr_list)?;
    let actions = bench.drive()?;
    let case = format!("{case}: {actions:?}");
    assert!(actions.iter().any(|a| a.contains("dropped the")), "{case}");
    bench.assert_nothing_kept(&case)?;
    assert_eq!(bench.event("lane-ended", "head_sha")?, reviewed, "{case}");
    assert_eq!(
        bench.event("lane-ended", "new_head_sha")?.as_deref(),
        Some(PUSHED),
        "{case}"
    );

    if bench.spawned("review")? == 0 {
        assert_eq!(bench.next_review()?.0, 1, "{case}");
    }
    let next = bench.queued()?;
    assert_eq!(next.head_sha.as_deref(), Some(PUSHED), "{case}");
    assert_eq!((next.review_round(), next.last_verdict), (1, None), "{case}");
    assert_eq!(bench.spawned("fix")?, 0, "{case}");
    bench.assert_nothing_kept(&case)
}

#[test]
fn bug_454_a_review_of_a_head_the_host_no_longer_has_is_dropped() -> Result<()> {
    let cwd = folder("superseded")?;
    for stage in ["review", "verify"] {
        for end in ends() {
            for after_the_pr_list in [false, true] {
                dropped_after_a_push(&cwd, stage, end.clone(), after_the_pr_list)?;
            }
        }
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn bug_454_a_review_waits_for_the_next_tick_while_the_host_cannot_show_the_pr() -> Result<()> {
    let cwd = folder("unknown-head")?;
    for stage in ["review", "verify"] {
        let bench = Bench::at(&cwd, stage)?;
        let before = bench.queued()?;
        let pr = before.pr_number.ok_or_else(|| anyhow!("no PR"))?;
        bench.review_ends(done(), &[&format!("{FIRST}\nVERDICT: FAIL")], "")?;
        bench.host.with_state(|s| s.fail_get_pr.insert(pr))?;
        let actions = bench.drive()?;
        let case = format!("{stage}: {actions:?}");
        assert!(
            actions.iter().any(|a| a.contains("is kept for the next tick")),
            "{case}"
        );
        bench.assert_nothing_kept(&case)?;
        assert_eq!(bench.queued()?.lane, before.lane, "{case}");
        assert_eq!(bench.spawned("review")? + bench.spawned("verify")?, 0, "{case}");

        bench.host.with_state(|s| s.fail_get_pr.clear())?;
        bench.drive()?;
        let kind = format!("{stage}-verdict");
        assert_eq!(bench.event(&kind, "verdict")?.as_deref(), Some("FAIL"), "{case}");
        assert_eq!(bench.queued()?.review_round(), 2, "{case}");
        assert_eq!(bench.comments()?.len(), 1, "{case}");
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

fn dropped_after_a_new_pr(cwd: &Path, stage: &str, seen_while_working: bool, same_head: bool) -> Result<()> {
    let bench = Bench::at(cwd, stage)?;
    let working = LaneInfo {
        state: "working".into(),
        ..LaneInfo::default()
    };
    bench.review_ends(working, &["Reading the diff."], "")?;
    let new = bench.replace_the_pr(same_head)?;
    if seen_while_working {
        bench.drive()?;
        assert_eq!(bench.queued()?.pr_number, Some(new), "{stage}");
    }
    bench.review_ends(done(), &[&format!("{FIRST}\nVERDICT: FAIL")], "")?;
    let actions = bench.drive()?;
    let case = format!("{stage} seen={seen_while_working} same_head={same_head}: {actions:?}");
    assert!(actions.iter().any(|a| a.contains("dropped the")), "{case}");
    bench.assert_nothing_kept(&case)?;

    if bench.spawned("review")? == 0 {
        assert_eq!(bench.next_review()?.0, 1, "{case}");
    }
    let next = bench.queued()?;
    assert_eq!((next.pr_number, next.review_round()), (Some(new), 1), "{case}");
    assert_eq!(bench.spawned("fix")?, 0, "{case}");
    bench.assert_nothing_kept(&case)
}

#[test]
fn bug_454_a_review_of_a_replaced_pr_is_dropped() -> Result<()> {
    let cwd = folder("replaced")?;
    for stage in ["review", "verify"] {
        for seen_while_working in [false, true] {
            for same_head in [false, true] {
                dropped_after_a_new_pr(&cwd, stage, seen_while_working, same_head)?;
            }
        }
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn bug_454_a_dropped_verify_scrubs_its_captures_and_files_nothing_from_them() -> Result<()> {
    let cwd = folder("dropped-har")?;
    let captures = crate::har::resolve_verify_har_dir(&cwd);
    std::fs::create_dir_all(&captures)?;
    let capture = captures.join("home.har");
    let raw = crate::drive::tests::sample_har_json("https://app.example/auth?token=leaked", 10);
    for is_dropped in [false, true] {
        let bench = Bench::at(&cwd, "verify")?;
        std::fs::write(&capture, &raw)?;
        let lane = LaneInfo {
            cwd: cwd.to_string_lossy().into_owned(),
            ..done()
        };
        bench.review_ends(lane, &["VERDICT: FAIL"], "")?;
        if is_dropped {
            bench.push_before_the_harvest(false)?;
        }
        let actions = bench.drive()?;
        let has = |what: &str| actions.iter().any(|a| a.contains(what));
        assert_eq!(has("dropped the"), is_dropped, "{actions:?}");
        assert_eq!(has("HAR finding"), !is_dropped, "{actions:?}");
        let kept = std::fs::read_to_string(&capture)?;
        assert!(!kept.contains("leaked"), "is_dropped={is_dropped}: {kept}");
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn bug_454_a_review_that_waits_for_the_host_is_not_a_stalled_lane() -> Result<()> {
    let cwd = folder("long-outage")?;
    for stage in ["review", "verify"] {
        let bench = Bench::at(&cwd, stage)?;
        let before = bench.queued()?;
        let pr = before.pr_number.ok_or_else(|| anyhow!("no PR"))?;
        bench.review_ends(done(), &[&format!("{FIRST}\nVERDICT: FAIL")], "")?;
        bench.host.with_state(|s| s.fail_get_pr.insert(pr))?;
        for _ in 0..4 {
            let actions = bench.drive()?;
            assert_eq!(bench.queued()?.lane, before.lane, "{stage}: {actions:?}");
            bench.store.lane_watch_backdate(LANE, 100_000)?;
        }
        assert_eq!(
            bench.store.events_of_kinds("demo", &["lane-stalled"])?.len(),
            0,
            "{stage}"
        );

        bench.host.with_state(|s| s.fail_get_pr.clear())?;
        bench.drive()?;
        let kind = format!("{stage}-verdict");
        assert_eq!(bench.event(&kind, "verdict")?.as_deref(), Some("FAIL"), "{stage}");
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}
