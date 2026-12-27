use super::errored::errored;
use super::{done, folder, Bench, FIRST, LANE};
use crate::db::Store;
use crate::model::{IssueStage, LaneInfo, QueueEntry};
use anyhow::{anyhow, Result};
use std::path::Path;

const NO_VERDICT: &str = "Looked at it, ran out of time.";

impl Bench {
    pub(super) fn on_disk(cwd: &Path, stage: &str) -> Result<Self> {
        let mut bench = Self::at(cwd, stage)?;
        let entry = bench.queued()?;
        let file = cwd.join("drover.db");
        if file.exists() {
            std::fs::remove_file(&file)?;
        }
        bench.store = Store::open(&file)?;
        bench.store.queue_upsert(&entry)?;
        bench.cfg.max_rounds = 1;
        Ok(bench)
    }

    pub(super) fn drive_while(
        &self,
        change: impl FnOnce(&Store) -> Result<()> + Send + 'static,
    ) -> Result<Vec<String>> {
        let file = self.store.path().ok_or_else(|| anyhow!("the store has no file"))?;
        self.lanes.on_next_list(move || change(&Store::open(&file)?))?;
        self.drive()
    }
}

fn claim(store: &Store) -> Result<()> {
    store.queue_claim_with_event("demo", 1, None, None, "alice", None, true, None, "t")?;
    Ok(())
}

fn unclaim(store: &Store) -> Result<()> {
    store.queue_unclaim_with_event("demo", 1, Some("alice"), false, false, "t")?;
    Ok(())
}

#[test]
fn bug_454_a_claim_after_the_queue_was_read_keeps_the_round_of_the_review() -> Result<()> {
    let cwd = folder("late-claim")?;
    let fail = format!("{FIRST}\nVERDICT: FAIL");
    let ends: [(LaneInfo, &str, u32); 4] = [
        (done(), &fail, 2),
        (errored(), &fail, 2),
        (done(), NO_VERDICT, 2),
        (errored(), NO_VERDICT, 1),
    ];
    for stage in ["review", "verify"] {
        for (lane, said, next) in ends.clone() {
            let bench = Bench::on_disk(&cwd, stage)?;
            let case = format!("{stage} {} {said}", lane.state);
            bench.review_ends(lane, &[said], "")?;
            let actions = bench.drive_while(claim)?;
            let held = bench.queued()?;
            let case = format!("{case}: {actions:?}");
            assert_eq!((held.lane.as_deref(), held.round), (None, 0), "{case}");
            assert_eq!(held.review_round(), next, "{case}");
            assert_eq!(held.claimed_by.as_deref(), Some("alice"), "{case}");
            assert!(held.waiting.is_some_and(|w| w.contains("alice")), "{case}");

            bench.drive()?;
            bench.push(2)?;
            bench.unclaim()?;
            assert_eq!(bench.next_review()?.0, u64::from(next), "{case}");
            assert_eq!(bench.queued()?.round, 0, "{case}");
            assert_eq!(bench.store.list_asks(Some("demo"), true)?.len(), 0, "{case}");
        }
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn a_claim_after_the_queue_was_read_stops_the_question_after_a_second_error() -> Result<()> {
    let cwd = folder("late-claim-error")?;
    let bench = Bench::on_disk(&cwd, "review")?;
    bench.review_ends(errored(), &[NO_VERDICT], "")?;
    bench.drive()?;
    bench.drive()?;
    bench.review_ends(errored(), &[NO_VERDICT], "")?;
    let actions = bench.drive_while(claim)?;
    assert_eq!(bench.store.list_asks(Some("demo"), true)?.len(), 0, "{actions:?}");
    let comments = bench.comments()?;
    assert!(
        comments.last().is_some_and(|c| c.contains("the issue is claimed")),
        "{comments:?}"
    );
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn a_claim_given_back_after_the_queue_was_read_makes_the_lost_review_a_round_of_drover() -> Result<()> {
    let cwd = folder("late-unclaim")?;
    let mut bench = Bench::on_disk(&cwd, "review")?;
    bench.cfg.max_rounds = 3;
    bench.claim()?;
    bench.review_ends(done(), &[NO_VERDICT], "")?;
    let actions = bench.drive_while(unclaim)?;
    let entry = bench.queued()?;
    assert_eq!((entry.round, entry.review_round()), (1, 2), "{actions:?}");
    assert_eq!(entry.claimed_by, None);
    assert!(!entry.waiting.is_some_and(|w| w.contains("alice")), "{actions:?}");
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

pub(super) type Change = fn(&Store) -> Result<()>;

fn change_entry(store: &Store, change: impl FnOnce(&mut QueueEntry)) -> Result<()> {
    let mut entry = store.queue_get("demo", 1)?.ok_or_else(|| anyhow!("no entry"))?;
    change(&mut entry);
    store.queue_upsert(&entry)
}

pub(super) fn late_changes() -> [(&'static str, Change); 4] {
    [
        ("stopped", |store| store.queue_stop_lane(LANE, "owner").map(drop)),
        ("parked", |store| change_entry(store, |e| e.stage = IssueStage::Parked)),
        ("another lane", |store| {
            change_entry(store, |e| e.lane = Some("another-lane".into()))
        }),
        ("another head", |store| {
            change_entry(store, |e| e.head_sha = Some("abc".into()))
        }),
    ]
}

#[test]
fn bug_454_a_review_that_is_not_saved_posts_nothing_and_the_report_says_so() -> Result<()> {
    let cwd = folder("late-change")?;
    let fail = format!("{FIRST}\nVERDICT: FAIL");
    let ends = [
        (done(), fail.as_str()),
        (errored(), fail.as_str()),
        (done(), "VERDICT: PASS"),
        (done(), NO_VERDICT),
        (errored(), NO_VERDICT),
    ];
    for stage in ["review", "verify"] {
        for (lane, said) in &ends {
            for (name, change) in late_changes() {
                let bench = Bench::on_disk(&cwd, stage)?;
                bench.review_ends(lane.clone(), &[said], "")?;
                let actions = bench.drive_while(change)?;
                let case = format!("{stage} {} {said} {name}: {actions:?}", lane.state);
                let told = actions.iter().any(|a| a.contains("was not saved, because"));
                assert!(told, "{case}");
                assert!(!actions.iter().any(|a| a.contains("harvested")), "{case}");
                assert_eq!(bench.comments()?, Vec::<String>::new(), "{case}");
                assert_eq!(bench.queued()?.all_rounds(), 0, "{case}");
                let kinds = ["review-verdict", "verify-verdict", "lane-ended"];
                assert_eq!(bench.store.events_of_kinds("demo", &kinds)?.len(), 0, "{case}");
                assert_eq!(bench.store.list_asks(Some("demo"), true)?.len(), 0, "{case}");
            }
        }
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}
