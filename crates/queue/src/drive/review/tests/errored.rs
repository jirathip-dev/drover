use super::{done, folder, review, Bench, LANE};
use crate::drive::review::errored::unfinished_review;
use crate::model::{AskRecord, IssueStage, LaneInfo};
use crate::shed::{Closed, FakeLaneRunner, LaneRunner, SpawnSpec, Transcript};
use anyhow::{anyhow, Result};
use drover_lanes::test_support::{lane_from_shed, reply, transcript, turn};
use serde_json::{json, Value};
use std::path::Path;

pub(super) fn errored() -> LaneInfo {
    LaneInfo {
        state: "error".into(),
        ..LaneInfo::default()
    }
}

fn stopped_early() -> LaneInfo {
    LaneInfo {
        state: "done".into(),
        turn_error: Some("the turn stopped early: refusal".into()),
        ..LaneInfo::default()
    }
}

impl Bench {
    pub(super) fn spawned(&self, role: &str) -> Result<usize> {
        self.lanes
            .with_state(|s| s.spawned.iter().filter(|l| l.role == role).count())
    }

    fn drive_twice(&self) -> Result<Vec<String>> {
        let mut actions = self.drive()?;
        actions.extend(self.drive()?);
        Ok(actions)
    }

    pub(super) fn at(cwd: &Path, stage: &str) -> Result<Self> {
        let mut bench = Self::new(cwd)?;
        if stage == "verify" {
            bench.at_verify()?;
        }
        Ok(bench)
    }

    fn review_ends_with(&self, lane: LaneInfo, said: Transcript, screen: &str) -> Result<()> {
        let messages: Vec<&str> = said.messages.iter().map(String::as_str).collect();
        self.review_ends(lane, &messages, screen)?;
        self.lanes.with_state(|s| {
            if let Some(turn) = said.unfinished {
                s.unfinished.insert(LANE.into(), turn);
            }
        })
    }

    fn at_verify(&mut self) -> Result<()> {
        self.cfg.roles.push("verify".into());
        let entry = self.store.queue_get("demo", self.issue)?;
        let mut entry = entry.ok_or_else(|| anyhow!("no entry"))?;
        entry.stage = IssueStage::Verify;
        entry.last_verdict = Some("PASS".into());
        self.store.queue_upsert(&entry)
    }

    fn asks(&self) -> Result<Vec<AskRecord>> {
        self.store.list_asks(Some("demo"), true)
    }

    fn merged(&self) -> Result<usize> {
        self.host.with_state(|s| s.merged_prs.len())
    }

    pub(super) fn event(&self, kind: &str, key: &str) -> Result<Option<String>> {
        let events = self.store.events_of_kinds("demo", &[kind])?;
        Ok(events.last().and_then(|e| Some(e.data.get(key)?.as_str()?.to_string())))
    }
}

#[test]
fn a_pass_from_a_turn_that_ended_with_an_error_never_merges() -> Result<()> {
    let cwd = folder("errored-pass")?;
    let said = ["Reading.", "[P2] Export is slow.", "Fine otherwise.\nVERDICT: PASS"];
    let kept = "[P2] Export is slow.\n\nFine otherwise.\nVERDICT: PASS";
    for lane in [errored(), stopped_early()] {
        let bench = Bench::new(&cwd)?;
        bench.review_ends(lane.clone(), &said, "")?;
        let actions = bench.drive_twice()?;
        assert_eq!(bench.merged()?, 0, "{actions:?}");
        assert_eq!(bench.event("review-verdict", "verdict")?, None);
        let entry = bench.store.queue_get("demo", bench.issue)?;
        let entry = entry.ok_or_else(|| anyhow!("no entry"))?;
        assert_eq!((entry.round, entry.last_verdict), (0, None), "an error is no fix round");
        assert_eq!(bench.spawned("review")?, 1, "it is reviewed again: {actions:?}");
        assert_eq!(bench.asks()?.len(), 0);

        let comments = bench.comments()?;
        assert!(comments.iter().any(|c| c.contains(kept)), "{comments:?}");
        assert!(comments.iter().all(|c| !c.contains("Reading.")), "{comments:?}");
        assert_eq!(bench.event("lane-ended", "tail")?.as_deref(), Some(kept));
        let why = lane.turn_failure().map(ToString::to_string);
        assert_eq!(bench.event("lane-ended", "error")?, why);

        bench.review_ends(lane, &said, "")?;
        let actions = bench.drive_twice()?;
        assert_eq!(bench.merged()?, 0, "{actions:?}");
        assert_eq!(bench.spawned("review")?, 1, "no third try: {actions:?}");
        let asks = bench.asks()?;
        let [ask] = asks.as_slice() else {
            return Err(anyhow!("one ask is expected: {asks:?}"));
        };
        assert!(ask.question.contains("ended with an error twice"), "{}", ask.question);
        assert_eq!(ask.options.first().map(String::as_str), Some("Retry review lane"));

        bench.store.answer_ask(&ask.id, "Retry review lane", "owner")?;
        bench.drive_twice()?;
        assert_eq!(bench.spawned("review")?, 2, "the owner's answer starts it again");
        bench.review_ends(done(), &["VERDICT: PASS"], "")?;
        bench.drive_twice()?;
        assert_eq!(bench.event("review-verdict", "verdict")?.as_deref(), Some("PASS"));
        assert_eq!(bench.merged()?, 1, "a finished review still merges");
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn an_errored_second_review_is_no_pass_either() -> Result<()> {
    let cwd = folder("errored-verify")?;
    let mut bench = Bench::new(&cwd)?;
    bench.at_verify()?;
    bench.review_ends(errored(), &["VERDICT: PASS"], "")?;
    let actions = bench.drive()?;
    let entry = bench.store.queue_get("demo", bench.issue)?;
    assert_eq!(entry.and_then(|e| e.workflow.verify), None, "{actions:?}");
    assert_eq!(bench.event("verify-verdict", "verdict")?, None);
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn a_fail_from_an_errored_turn_goes_to_the_fix_lane_and_says_so() -> Result<()> {
    let cwd = folder("errored-fail")?;
    let bench = Bench::new(&cwd)?;
    let said = "[P1] Lost rows.\nVERDICT: FAILThis content was flagged";
    bench.review_ends(stopped_early(), &[said], "")?;
    bench.drive_twice()?;
    let prompt = bench
        .lanes
        .with_state(|s| s.spawned.iter().find(|l| l.role == "fix").map(|l| l.prompt.clone()))?;
    let prompt = prompt.ok_or_else(|| anyhow!("no fix lane"))?;
    let comments = bench.comments()?;
    for text in comments.iter().chain([&prompt]) {
        assert!(text.contains(said), "{text}");
        assert!(
            text.contains("findings may be missing: the turn stopped early"),
            "{text}"
        );
    }
    assert_eq!(bench.event("review-verdict", "tail")?.as_deref(), Some(said));
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn an_unfinished_review_the_host_refuses_is_saved_and_reported() -> Result<()> {
    let cwd = folder("errored-refused")?;
    let bench = Bench::new(&cwd)?;
    bench.host.with_state(|s| s.refuse_comments_after = Some(0))?;
    bench.review_ends(errored(), &["[P1] Lost rows."], "")?;
    let actions = bench.drive()?;
    let error = bench.event("review-comment-failed", "comment_error")?;
    let error = error.ok_or_else(|| anyhow!("no event has the error: {actions:?}"))?;
    let told = |a: &String| a.contains("posting the unfinished review on the issue failed") && a.contains(&error);
    assert!(actions.iter().any(told), "{actions:?}");
    assert_eq!(bench.event("lane-ended", "tail")?.as_deref(), Some("[P1] Lost rows."));
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn an_errored_turn_without_a_verdict_keeps_every_finding() -> Result<()> {
    let cwd = folder("errored-early")?;
    let (first, second) = ("[P1] Lost rows.", "[P2] Export is slow.");
    let bench = Bench::new(&cwd)?;
    bench.review_ends(errored(), &[first, "Running the tests.", second], "")?;
    bench.drive()?;
    let whole = format!("{first}\n\n{second}");
    let comments = bench.comments()?;
    assert!(comments.iter().any(|c| c.contains(&whole)), "{comments:?}");
    assert_eq!(bench.event("lane-ended", "tail")?, Some(whole));
    let bench = Bench::new(&cwd)?;
    bench.review_ends(errored(), &[], "[P1] Quoted in the prompt.")?;
    bench.drive()?;
    assert_eq!(
        bench.comments()?,
        Vec::<String>::new(),
        "the reviewer wrote nothing, so nothing is posted"
    );
    std::fs::remove_dir_all(&cwd)?;

    let failed = ["Reading.", "[P1] Lost rows.", "VERDICT: FAIL"];
    let messages: Vec<String> = failed.iter().map(ToString::to_string).collect();
    assert_eq!(unfinished_review(&messages), review(&failed));
    Ok(())
}

#[test]
fn a_pass_before_the_lane_was_killed_never_merges() -> Result<()> {
    let cwd = folder("killed")?;
    let said = ["VERDICT: PASS", "I'm checking the tests now."];
    let last_reports = [
        json!({"state": "blocked", "kind": "permission"}),
        json!({"state": "waiting-approval", "note": "cargo test"}),
        json!({"state": "running", "note": "cargo test"}),
        Value::Null,
    ];
    for stage in ["review", "verify"] {
        let start = || Bench::at(&cwd, stage);
        let verdict = format!("{stage}-verdict");
        for (reported, ended) in last_reports.iter().flat_map(|r| [(r, None), (r, Some(100))]) {
            let bench = start()?;
            bench.review_ends(lane_from_shed("gone", ended, reported)?, &said, "")?;
            let actions = bench.drive_twice()?;
            let case = format!("{stage} {reported} {ended:?}: {actions:?}");
            assert_eq!(bench.merged()?, 0, "{case}");
            assert_eq!(bench.event(&verdict, "verdict")?, None, "{case}");
            let error = bench.event("lane-ended", "error")?;
            assert_eq!(
                error.as_deref(),
                Some("the lane ended in the middle of its turn"),
                "{case}"
            );
            assert_eq!(bench.spawned(stage)?, 1, "it is reviewed again: {case}");
        }
        let bench = start()?;
        let finished = lane_from_shed("gone", Some(100), &json!({"state": "done", "note": "end_turn"}))?;
        bench.review_ends(finished, &["VERDICT: PASS"], "")?;
        bench.drive_twice()?;
        assert_eq!(bench.event(&verdict, "verdict")?.as_deref(), Some("PASS"));
        assert_eq!(
            bench.merged()?,
            1,
            "a {stage} that finished before the kill still counts"
        );
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn a_pass_from_a_turn_that_stopped_early_never_merges_after_the_lane_hibernated() -> Result<()> {
    let cwd = folder("hibernated")?;
    let pass = "VERDICT: PASS";
    let no_end = "the transcript does not show that the turn ended";
    let early = |stop: &str| {
        (
            vec![turn(), reply(pass, stop)],
            format!("the turn stopped early: {stop}"),
        )
    };
    let cases = [
        early("max_tokens"),
        early("refusal"),
        early("cancelled"),
        (vec![turn(), reply(pass, "end_turn"), turn()], no_end.into()),
        (vec![], no_end.into()),
    ];
    for stage in ["review", "verify"] {
        let verdict = format!("{stage}-verdict");
        for flow in ["asleep", "gone"] {
            let ends = |bench: &Bench, said| {
                let lane = lane_from_shed(flow, Some(100), &json!({"state": "hibernated"}))?;
                bench.review_ends_with(lane, said, pass)
            };
            for (events, why) in &cases {
                let bench = Bench::at(&cwd, stage)?;
                ends(&bench, transcript(events))?;
                let actions = bench.drive_twice()?;
                let case = format!("{stage} {flow} {why}: {actions:?}");
                assert_eq!(bench.merged()?, 0, "{case}");
                assert_eq!(bench.event(&verdict, "verdict")?, None, "{case}");
                assert_eq!(bench.event("lane-ended", "error")?.as_ref(), Some(why), "{case}");
                assert_eq!(bench.spawned(stage)?, 1, "it is reviewed again: {case}");
            }
            let bench = Bench::at(&cwd, stage)?;
            ends(&bench, transcript(&[turn(), reply(pass, "end_turn")]))?;
            let actions = bench.drive_twice()?;
            assert_eq!(bench.merged()?, 1, "a finished {stage} still merges: {actions:?}");
        }
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn a_pass_from_a_turn_that_stopped_early_never_merges_after_a_later_turn_finished() -> Result<()> {
    let cwd = folder("earlier-turn")?;
    let pass = "VERDICT: PASS";
    let ended = |text: &str| [turn(), reply(text, "end_turn")];
    let early = |text: &str| [turn(), reply(text, "max_tokens")];
    let stopped = Some("the turn stopped early: max_tokens");
    for stage in ["review", "verify"] {
        let verdict = format!("{stage}-verdict");
        for (turns, why) in [
            (vec![early(pass), ended("Acknowledged.")], stopped),
            (vec![early(pass), ended("")], stopped),
            (vec![early(pass), ended("Acknowledged."), ended("Cleaned up.")], stopped),
            (vec![ended(pass), early("Wait, rows"), ended("Acknowledged.")], stopped),
            (vec![early(""), ended("")], stopped),
            (vec![early(pass), ended(pass)], None),
            (vec![early("[P2] Slow."), ended(pass), ended("Cleaned up.")], None),
        ] {
            let bench = Bench::at(&cwd, stage)?;
            let lane = lane_from_shed("running", Some(100), &json!({"state": "done", "note": "end_turn"}))?;
            let case = format!("{stage} {turns:?}");
            bench.review_ends_with(lane, transcript(&turns.concat()), pass)?;
            let actions = bench.drive_twice()?;
            let passes = why.is_none();
            assert_eq!(bench.merged()?, usize::from(passes), "{case}: {actions:?}");
            assert_eq!(bench.event(&verdict, "verdict")?.is_some(), passes, "{case}");
            assert_eq!(bench.event("lane-ended", "error")?.as_deref(), why, "{case}");
            assert_eq!(bench.spawned(stage)?, usize::from(!passes), "{case}: {actions:?}");
        }
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn a_fail_from_a_turn_that_stopped_early_still_counts_after_a_later_turn_finished() -> Result<()> {
    let cwd = folder("earlier-fail")?;
    let bench = Bench::new(&cwd)?;
    let failed = "[P1] Lost rows.\nVERDICT: FAIL";
    let events = [
        turn(),
        reply(failed, "max_tokens"),
        turn(),
        reply("Acknowledged.", "end_turn"),
    ];
    bench.review_ends_with(done(), transcript(&events), "")?;
    bench.drive_twice()?;
    assert_eq!(bench.event("review-verdict", "verdict")?.as_deref(), Some("FAIL"));
    assert_eq!(bench.spawned("fix")?, 1);
    let note = "findings may be missing: the turn stopped early: max_tokens";
    let comments = bench.comments()?;
    assert!(
        comments.iter().any(|c| c.contains(note) && c.contains(failed)),
        "{comments:?}"
    );
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

struct NoTranscript(FakeLaneRunner);

impl LaneRunner for NoTranscript {
    fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<LaneInfo>> {
        self.0.list_lanes(repo)
    }
    fn spawn_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo> {
        self.0.spawn_lane(spec)
    }
    fn read_lane(&self, name: &str, lines: usize) -> Result<String> {
        self.0.read_lane(name, lines)
    }
    fn close_lane(&self, name: &str) -> Result<Closed> {
        self.0.close_lane(name)
    }
    fn send_lane(&self, name: &str, text: &str) -> Result<()> {
        self.0.send_lane(name, text)
    }
}

#[test]
fn the_screen_never_stands_in_for_a_silent_reviewer() -> Result<()> {
    let cwd = folder("silent")?;
    let prompt = "> Review PR #1\n## Fleet policy\nLOCAL_POLICY_CANARY\n\nPrevious result:\n[P1] Lost rows.\n";
    let silent = transcript(&[turn(), reply("", "end_turn")]);
    let no_message = "the transcript has no message from the reviewer";
    let no_transcript = "the transcript could not be read: this lane runner keeps no transcript";
    for stage in ["review", "verify"] {
        for (verdict, has_transcript) in ["VERDICT: FAIL", "VERDICT: PASS", ""]
            .into_iter()
            .flat_map(|v| [(v, true), (v, false)])
        {
            let bench = Bench::at(&cwd, stage)?;
            bench.review_ends_with(done(), silent.clone(), &format!("{prompt}{verdict}"))?;
            let unread = NoTranscript(bench.lanes.clone());
            let lanes: &dyn LaneRunner = if has_transcript { &bench.lanes } else { &unread };
            let mut actions = bench.drive_on(lanes)?;
            actions.extend(bench.drive_on(lanes)?);
            let case = format!("{stage} {verdict:?} {has_transcript}: {actions:?}");

            assert_eq!(bench.merged()?, 0, "{case}");
            assert_eq!(bench.event(&format!("{stage}-verdict"), "verdict")?, None, "{case}");
            assert_eq!(bench.spawned("fix")?, 0, "{case}");
            assert_eq!(bench.spawned(stage)?, 1, "it is reviewed again: {case}");
            assert_eq!(bench.comments()?, Vec::<String>::new(), "{case}");
            assert_eq!(bench.event("lane-ended", "tail")?.as_deref(), Some(""), "{case}");
            let why = if has_transcript { no_message } else { no_transcript };
            assert_eq!(bench.event("lane-ended", "error")?.as_deref(), Some(why), "{case}");
            let entry = bench.store.queue_get("demo", bench.issue)?;
            assert_eq!(entry.map(|e| e.round), Some(0), "an error is no fix round: {case}");
        }
    }
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn a_review_that_cannot_be_read_at_all_runs_again() -> Result<()> {
    let cwd = folder("unreadable")?;
    let bench = Bench::new(&cwd)?;
    bench.review_ends(done(), &["VERDICT: PASS"], "VERDICT: PASS")?;
    bench.lanes.with_state(|s| s.fail_read = true)?;
    let actions = bench.drive_twice()?;
    assert_eq!(bench.merged()?, 0, "{actions:?}");
    assert_eq!(bench.spawned("review")?, 1, "it is reviewed again: {actions:?}");
    assert_eq!(
        bench.event("lane-ended", "error")?.as_deref(),
        Some("the transcript could not be read: fake lane read failed")
    );
    let entry = bench.store.queue_get("demo", bench.issue)?;
    assert_eq!(entry.map(|e| e.round), Some(0), "an error is no fix round");
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}
