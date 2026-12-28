use super::errored::errored;
use super::{done, folder, Bench, FIRST};
use crate::model::QueueEntry;
use anyhow::{anyhow, Result};

const BLOCKERS_ONLY: &str = "only for P0/P1 blockers";

impl Bench {
    pub(super) fn queued(&self) -> Result<QueueEntry> {
        let entry = self.store.queue_get("demo", self.issue)?;
        entry.ok_or_else(|| anyhow!("no entry"))
    }

    fn review_fails(&self) -> Result<()> {
        self.review_ends(done(), &[&format!("{FIRST}\nVERDICT: FAIL")], "")
    }

    pub(super) fn claim(&self) -> Result<()> {
        let (store, issue) = (&self.store, self.issue);
        store.queue_claim_with_event("demo", issue, None, None, "alice", None, true, None, "t")?;
        Ok(())
    }

    pub(super) fn unclaim(&self) -> Result<()> {
        let (store, issue) = (&self.store, self.issue);
        store.queue_unclaim_with_event("demo", issue, Some("alice"), false, false, "t")?;
        Ok(())
    }

    pub(super) fn push(&self, commit: u32) -> Result<()> {
        let head = format!("{commit:0>40}").replacen('0', "f", 1);
        self.host.with_state(|s| {
            for pr in s.prs.values_mut() {
                pr.head_sha.clone_from(&head);
            }
        })
    }

    fn next_prompt(&self, role: &str) -> Result<String> {
        let before = self.spawned(role)?;
        let mut actions = Vec::new();
        for _ in 0..4 {
            actions.extend(self.drive()?);
            if self.spawned(role)? > before {
                return self
                    .lanes
                    .with_state(|s| s.spawned.last().map_or_default(|l| l.prompt.clone()));
            }
        }
        Err(anyhow!("no {role} started: {actions:?}"))
    }

    pub(super) fn next_review(&self) -> Result<(u64, String)> {
        let prompt = self.next_prompt("review")?;
        let events = self.store.events_of_kinds("demo", &["spawn-review"])?;
        let round = events.last().and_then(|e| e.data.get("round")?.as_u64());
        Ok((round.ok_or_else(|| anyhow!("no round in the event"))?, prompt))
    }

    fn repaired_under_a_claim(&self, commit: u32) -> Result<(u64, String)> {
        self.claim()?;
        self.review_fails()?;
        self.drive()?;
        self.push(commit)?;
        self.drive()?;
        self.unclaim()?;
        self.next_review()
    }

    fn repaired_by_a_fix_lane(&self, commit: u32) -> Result<(u64, String)> {
        self.review_fails()?;
        self.drive()?;
        self.drive()?;
        let lane = self.queued()?.lane.ok_or_else(|| anyhow!("no fix lane"))?;
        self.push(commit)?;
        self.lanes.finish_lane(&lane, 0, "pushed")?;
        self.next_review()
    }
}

#[test]
fn bug_454_a_review_after_a_repair_under_a_claim_has_the_next_round() -> Result<()> {
    let cwd = folder("claimed-rounds")?;
    let bench = Bench::new(&cwd)?;
    for round in 2..=7 {
        let (started, prompt) = bench.repaired_under_a_claim(round)?;
        assert_eq!(started, u64::from(round));
        assert!(prompt.contains(&format!("Review round {round}.")), "{prompt}");
        assert_eq!(prompt.contains(BLOCKERS_ONLY), round >= 5, "{prompt}");
    }
    let entry = bench.queued()?;
    assert_eq!((entry.round, entry.all_rounds()), (0, 6));
    assert!(bench
        .lanes
        .with_state(|s| s.spawned.iter().all(|l| l.role == "review"))?);
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn bug_454_the_repo_sets_the_review_from_which_only_blockers_fail() -> Result<()> {
    let cwd = folder("blockers-from")?;
    for claimed in [false, true] {
        let mut bench = Bench::new(&cwd)?;
        bench.cfg.rounds.blockers_only_from_round = 3;
        let repaired = |commit| {
            if claimed {
                bench.repaired_under_a_claim(commit)
            } else {
                bench.repaired_by_a_fix_lane(commit)
            }
        };
        let (second, prompt) = repaired(2)?;
        assert_eq!(
            (second, prompt.contains(BLOCKERS_ONLY)),
            (2, false),
            "claimed={claimed}"
        );
        let (third, prompt) = repaired(3)?;
        assert_eq!((third, prompt.contains(BLOCKERS_ONLY)), (3, true), "claimed={claimed}");
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn bug_454_max_rounds_counts_only_the_fix_rounds_of_drover() -> Result<()> {
    let cwd = folder("rounds-limit")?;
    let mut bench = Bench::new(&cwd)?;
    bench.cfg.max_rounds = 1;
    let asks = || bench.store.list_asks(Some("demo"), true);
    for commit in 2..=4 {
        bench.repaired_under_a_claim(commit)?;
        assert_eq!(asks()?.len(), 0, "a repair under a claim is free");
    }
    assert_eq!(bench.repaired_by_a_fix_lane(5)?.0, 5);
    assert_eq!(bench.queued()?.round, 1);

    bench.review_fails()?;
    bench.drive()?;
    bench.drive()?;
    let open = asks()?;
    let [ask] = open.as_slice() else {
        return Err(anyhow!("one ask is expected: {open:?}"));
    };
    assert!(
        ask.question.contains("failed review after 1 rounds"),
        "{}",
        ask.question
    );

    bench.store.answer_ask(&ask.id, "Give one more fix round", "owner")?;
    bench.drive()?;
    let fixing = bench.queued()?;
    let lane = fixing.lane.as_deref().ok_or_else(|| anyhow!("no fix lane"))?;
    assert_eq!((fixing.round, fixing.review_round()), (1, 6));
    bench.push(6)?;
    bench.lanes.finish_lane(lane, 0, "pushed")?;
    assert_eq!(bench.next_review()?.0, 6, "a granted round moves the review round too");
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn bug_454_a_second_review_fails_only_for_blockers_from_the_same_round() -> Result<()> {
    let cwd = folder("verify-blockers")?;
    let mut bench = Bench::new(&cwd)?;
    bench.cfg.roles.push("verify".into());
    bench.cfg.rounds.blockers_only_from_round = 3;
    for round in 1..=4 {
        bench.review_ends(done(), &["VERDICT: PASS"], "")?;
        let prompt = bench.next_prompt("verify")?;
        assert_eq!(prompt.contains(BLOCKERS_ONLY), round >= 3, "round={round} {prompt}");
        assert_eq!(prompt.contains("report actionable defects"), round < 3, "{prompt}");

        bench.claim()?;
        let lane = bench.queued()?.lane.ok_or_else(|| anyhow!("no verify lane"))?;
        bench.lanes.finish_lane(&lane, 0, &format!("{FIRST}\nVERDICT: FAIL"))?;
        bench.drive()?;
        bench.push(round + 1)?;
        bench.unclaim()?;
        assert_eq!(bench.next_review()?.0, u64::from(round + 1));
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn bug_454_a_claimed_review_without_a_verdict_is_a_round_that_max_rounds_leaves_out() -> Result<()> {
    let cwd = folder("claimed-no-verdict")?;
    for stage in ["review", "verify"] {
        for (lane, next) in [(done(), 2), (errored(), 1)] {
            let case = format!("{stage} {}", lane.state);
            let mut bench = Bench::at(&cwd, stage)?;
            bench.cfg.max_rounds = 1;
            bench.claim()?;
            bench.review_ends(lane, &["Looked at it, ran out of time."], "")?;
            bench.drive()?;
            let held = bench.queued()?;
            assert_eq!((held.lane.as_deref(), held.round), (None, 0), "{case}");
            assert_eq!(held.review_round(), next, "{case}");

            bench.push(2)?;
            bench.drive()?;
            bench.unclaim()?;
            assert_eq!(bench.next_review()?.0, u64::from(next), "{case}");
            assert_eq!(bench.queued()?.round, 0, "{case}");
            assert_eq!(bench.store.list_asks(Some("demo"), true)?.len(), 0, "{case}");
        }
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}
