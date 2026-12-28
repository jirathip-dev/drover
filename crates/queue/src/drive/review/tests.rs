use super::{
    cut, event_text, final_review, finding_mark, parse_review_verdict, EVENT_MAX_CHARS, FINDINGS_FILE,
    OPENING_MAX_CHARS, PROMPT_MAX_CHARS,
};
use crate::config::RepoConfig;
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{IssueStage, LaneInfo};
use crate::shed::{FakeLaneRunner, FakeLaneState, LaneRunner};
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const LANE: &str = "drv-demo-1-review";
const FIRST: &str = "1. [P1] The parser drops the first row.";
const PROGRESS: &str = "Reading the diff. My guess is VERDICT: PASS so far.";

struct OneFolder(PathBuf);

impl crate::drive::WorktreeManager for OneFolder {
    fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<PathBuf> {
        Ok(self.0.clone())
    }
    fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, String::new()))
    }
    fn issue_worktree(&self, _: &str, _: &RepoConfig, _: u64) -> Option<PathBuf> {
        Some(self.0.clone())
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        Ok(self.0.clone())
    }
}

struct Reviewed {
    prompt: String,
    comments: Vec<String>,
    tail: String,
    comment_error: Option<String>,
    actions: Vec<String>,
}

fn folder(name: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("drv-review-{name}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

struct Bench {
    store: Store,
    host: FakeHost,
    lanes: FakeLaneRunner,
    issue: u64,
    cwd: PathBuf,
    cfg: RepoConfig,
}

impl Bench {
    fn new(cwd: &Path) -> Result<Self> {
        let (store, host, lanes) = (Store::open_memory()?, FakeHost::new(), FakeLaneRunner::new());
        let issue = host.create_issue("Parse rows", "AC", &[])?.number;
        let pr = host.create_pr("Parse rows", "Fixes #1", "drover/issue-1", "staging")?;
        let mut entry = store.queue_add("demo", issue, None, None, "t")?;
        entry.stage = IssueStage::Review;
        entry.lane = Some(LANE.into());
        entry.pr_number = Some(pr.number);
        entry.head_sha = Some(pr.head_sha);
        store.queue_upsert(&entry)?;
        let cwd = cwd.to_path_buf();
        let cfg = RepoConfig {
            check_cmd: Some("true".into()),
            ..RepoConfig::default()
        };
        Ok(Self {
            store,
            host,
            lanes,
            issue,
            cwd,
            cfg,
        })
    }

    fn review_ends(&self, lane: LaneInfo, messages: &[&str], screen: &str) -> Result<()> {
        self.lanes.with_state(|s| {
            let lane = LaneInfo {
                name: LANE.into(),
                repo: Some("demo".into()),
                issue: Some(self.issue),
                role: Some("review".into()),
                ..lane
            };
            s.lanes.insert(LANE.into(), lane);
            s.messages
                .insert(LANE.into(), messages.iter().map(ToString::to_string).collect());
            s.unfinished.remove(LANE);
            s.tails.insert(LANE.into(), screen.into());
        })
    }

    fn drive(&self) -> Result<Vec<String>> {
        self.drive_on(&self.lanes)
    }

    fn drive_on(&self, lanes: &dyn LaneRunner) -> Result<Vec<String>> {
        let trees = OneFolder(self.cwd.clone());
        Ok(crate::test_support::drive_demo(&self.cfg, &self.store, &self.host, lanes, &trees)?.actions)
    }

    fn comments(&self) -> Result<Vec<String>> {
        self.host
            .with_state(|s| s.comments.iter().map(|(_, c)| c.clone()).collect())
    }
}

fn done() -> LaneInfo {
    LaneInfo {
        state: "done".into(),
        ..LaneInfo::default()
    }
}

fn after_review(cwd: &Path, messages: &[&str]) -> Result<Reviewed> {
    after_review_on(cwd, messages, None)
}

fn after_review_on(cwd: &Path, messages: &[&str], comments_taken: Option<usize>) -> Result<Reviewed> {
    let bench = Bench::new(cwd)?;
    bench
        .host
        .with_state(|s| (s.comment_max_bytes, s.refuse_comments_after) = (Some(5_000), comments_taken))?;
    bench.review_ends(done(), messages, "the end of it\nVERDICT: FAIL")?;
    let mut actions = bench.drive()?;
    actions.extend(bench.drive()?);
    let spawned = |s: &mut FakeLaneState| s.spawned.iter().find(|l| l.role == "fix").map(|l| l.prompt.clone());
    let prompt = bench.lanes.with_state(spawned)?;
    let events = bench.store.events_of_kinds("demo", &["review-verdict"])?;
    let text = |key: &str| events.first().and_then(|e| e.data.get(key)?.as_str());
    let comment_error = bench.event("review-comment-failed", "comment_error")?;
    Ok(Reviewed {
        prompt: prompt.ok_or_else(|| anyhow!("no fix lane: {actions:?}"))?,
        comments: bench.comments()?,
        comment_error,
        tail: text("tail").ok_or_else(|| anyhow!("no verdict event"))?.to_string(),
        actions,
    })
}

fn long_review() -> (String, Vec<String>) {
    let more = (2..200).map(|n| format!("{n}. [P2] Finding number {n}: {}", "é".repeat(80)));
    let findings: Vec<String> = std::iter::once(FIRST.to_string()).chain(more).collect();
    (
        format!("I read the whole diff.\n\n{}\n\nVERDICT: FAIL", findings.join("\n")),
        findings,
    )
}

#[test]
fn bug_434_every_finding_of_a_long_review_reaches_the_fix_lane_and_the_issue() -> Result<()> {
    let cwd = folder("long")?;
    let (review, findings) = long_review();
    assert!(review.chars().count() > PROMPT_MAX_CHARS);
    let got = after_review(&cwd, &[PROGRESS, &review])?;

    assert!(got.prompt.contains(FIRST), "{}", got.prompt);
    assert!(got.prompt.contains(&format!("`{FINDINGS_FILE}`")), "{}", got.prompt);
    assert!(got.prompt.contains("[drover: cut here, "), "{}", got.prompt);
    let file = std::fs::read_to_string(cwd.join(FINDINGS_FILE))?;
    assert!(file.contains(&review), "{file}");
    assert!(!file.contains(PROGRESS) && !got.prompt.contains(PROGRESS));

    assert!(got.comments.len() > 1, "the host takes 5000 bytes a comment");
    for finding in &findings {
        let whole = got.comments.iter().any(|c| c.lines().any(|l| l == finding));
        assert!(whole, "not in the comments: {finding}");
    }
    assert!(got.comments.iter().all(|c| !c.contains(PROGRESS)));

    let left_out = "[drover: cut here, earlier messages without a marked finding: 1]";
    let start = format!("{left_out}\n\nI read the whole diff.\n\n{FIRST}\n");
    assert!(got.tail.starts_with(&start), "{}", got.tail);
    assert!(got.tail.contains("[drover: cut here, "), "{}", got.tail);
    assert_eq!(got.comment_error, None);
    assert!(!got.actions.iter().any(|a| a.contains("posting")), "{:?}", got.actions);
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn findings_before_a_prose_summary_reach_the_fix_lane_the_issue_and_the_event() -> Result<()> {
    let cwd = folder("split")?;
    let findings = "1. Lost rows\n2. Slow export";
    let got = after_review(&cwd, &["VERDICT: PASS", findings, "Both are blockers.\nVERDICT: FAIL"])?;
    let whole = format!("{findings}\n\nBoth are blockers.\nVERDICT: FAIL");
    assert!(got.prompt.contains(&whole), "{}", got.prompt);
    assert!(got.comments.iter().any(|c| c.contains(&whole)), "{:?}", got.comments);
    assert_eq!(got.tail, whole);
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn a_pass_does_not_outlive_a_later_fail() -> Result<()> {
    let cwd = folder("stale")?;
    let later = "[P1] Lost data.\nFinal verdict: FAIL (blocking)";
    let got = after_review(&cwd, &["VERDICT: PASS", later])?;
    assert!(got.prompt.contains(later), "{}", got.prompt);
    assert_eq!(got.tail, later);
    std::fs::remove_dir_all(&cwd)?;

    for (later, verdict) in [
        ("**Verdict:** ❌ FAIL", Some("FAIL")),
        (
            "VERDICT: FAIL — the parser accepts `VERDICT: PASS` inside prose.",
            Some("FAIL"),
        ),
        ("[P1] Lost data.\nMy verdict is now FAIL", None),
        ("FAIL (blocking)", None),
        ("Removed my scratch files.", Some("PASS")),
    ] {
        let read = |said: &[&str]| review(said).and_then(|text| parse_review_verdict(&text));
        assert_eq!(read(&["VERDICT: PASS", later]), verdict, "{later}");
        assert_eq!(read(&[&format!("VERDICT: PASS\n{later}")]), verdict, "{later}");
        assert_eq!(read(&["VERDICT: FAIL", later]), Some("FAIL"), "{later}");
        assert_eq!(
            read(&["VERDICT: PASS", later, "VERDICT: PASS"]),
            Some("PASS"),
            "{later}"
        );
    }
    Ok(())
}

#[test]
fn a_review_that_fits_is_in_the_prompt_whole_and_writes_no_file() -> Result<()> {
    let cwd = folder("short")?;
    let review = format!("Looked at it.\n\n{FIRST}\n\nVERDICT: FAIL");
    let got = after_review(&cwd, &["Reading the diff.", &review])?;
    assert!(got.prompt.contains(&review), "{}", got.prompt);
    assert!(!got.prompt.contains("cut here") && !cwd.join(FINDINGS_FILE).exists());
    assert_eq!(got.comments.len(), 1);
    assert_eq!(got.tail, review);
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn the_prompt_holds_everything_when_the_file_cannot_be_written() -> Result<()> {
    let cwd = folder("blocked")?;
    std::fs::write(cwd.join("target"), "a file, not a folder")?;
    let (review, _) = long_review();
    let got = after_review(&cwd, &[&review])?;
    assert!(got.prompt.contains(&review));
    assert!(
        got.actions.iter().any(|a| a.contains("not written")),
        "{:?}",
        got.actions
    );
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn a_part_of_the_findings_the_host_refuses_is_reported() -> Result<()> {
    let cwd = folder("refused")?;
    let (review, _) = long_review();
    let got = after_review_on(&cwd, &[&review], Some(1))?;
    assert_eq!(got.comments.len(), 1, "the host took the first part only");
    let error = got.comment_error.ok_or_else(|| anyhow!("no event has the error"))?;
    assert!(error.contains("refused the comment"), "{error}");
    let told = |a: &String| a.contains("posting all of them on the issue failed") && a.contains(&error);
    assert!(got.actions.iter().any(told), "{:?}", got.actions);
    assert!(std::fs::read_to_string(cwd.join(FINDINGS_FILE))?.contains(&review));
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

fn review(said: &[&str]) -> Option<String> {
    final_review(&said.iter().map(ToString::to_string).collect::<Vec<_>>())
}

#[test]
fn a_verdict_is_read_the_same_way_everywhere() {
    for (line, verdict) in [
        ("VERDICT: PASS", Some("PASS")),
        (" **Verdict: pass.** ", Some("PASS")),
        ("VERDICT: PASSThis content was flagged", None),
        ("My guess is VERDICT: PASS so far.", None),
        ("End with `VERDICT: PASS` or `VERDICT: FAIL`", None),
        ("VERDICT: FAIL or VERDICT: PASS", None),
        ("Emit `VERDICT: FAIL` only for blockers.", None),
        ("Final verdict: FAIL because rows are lost", Some("FAIL")),
        ("Final verdict: FAIL (blocking)", Some("FAIL")),
        ("`VERDICT: FAIL`", Some("FAIL")),
        ("VERDICT: FAILThis content was flagged", Some("FAIL")),
        ("It drops a row. VERDICT: FAIL", Some("FAIL")),
        ("FAIL", Some("FAIL")),
        ("3 tests FAIL", None),
    ] {
        assert_eq!(parse_review_verdict(line), verdict, "{line}");
        assert_eq!(parse_review_verdict(&format!("{line}\nCleaned up.")), verdict, "{line}");
    }
    assert_eq!(
        review(&["Initial assessment\nVERDICT: PASS", "1. Lost rows\nFAIL", "Cleaned up."]).as_deref(),
        Some("1. Lost rows\nFAIL"),
        "the latest verdict counts"
    );
}

#[test]
fn findings_spread_over_messages_stay_together() {
    let (one, two, fail) = ("[P1] Drops a row.", "[P2] Slow.", "VERDICT: FAIL");
    let all = Some(format!("{one}\n\n{two}\n\n{fail}"));
    assert_eq!(review(&["Reading.", one, two, fail]), all);
    assert_eq!(review(&["Reading.", one, two, fail, "Cleaned up."]), all);
    assert_eq!(
        review(&[one, "Running the tests.", two, fail]),
        Some(format!(
            "{one}\n\n[drover: cut here, progress messages without a finding: 1]\n\n{two}\n\n{fail}"
        ))
    );
    let last = format!("{two}\n{fail}");
    assert_eq!(review(&["Reading.", one, &last]), Some(format!("{one}\n\n{last}")));
    assert_eq!(
        review(&["1. Lost rows", "2. Slow\nFAIL"]).as_deref(),
        Some("1. Lost rows\n\n2. Slow\nFAIL"),
        "a list that goes on needs its start"
    );
}

#[test]
fn a_verdict_message_keeps_the_findings_before_it() {
    let (one, two, fail) = ("[P1] Drops a row.", "[P2] Slow.", "VERDICT: FAIL");
    let summary = format!("Both block the merge.\n{fail}");
    assert_eq!(
        review(&["1. Read the diff", one, &summary]),
        Some(format!("1. Read the diff\n\n{one}\n\n{summary}")),
        "a plan looks like a finding, so it stays"
    );
    for findings in [
        "1. Lost rows\n2. Slow export",
        "- Lost rows\n- Slow export",
        "### Lost rows",
    ] {
        assert_eq!(
            review(&[findings, "Running the tests.", &summary]),
            Some(format!(
                "{findings}\n\n[drover: cut here, progress messages without a finding: 1]\n\n{summary}"
            )),
            "the summary does not replace the findings"
        );
    }
    assert_eq!(
        review(&["1. Lost rows", &format!("{two}\n{fail}")]),
        Some(format!("1. Lost rows\n\n{two}\n{fail}")),
        "a list without severities stays too"
    );
    let whole = format!("1. {one}\n2. {two}\n{fail}");
    assert_eq!(
        review(&["P1 maybe: a leak", &whole]),
        Some(format!("P1 maybe: a leak\n\n{whole}")),
        "an earlier finding stays, also before a whole list"
    );
    assert_eq!(
        review(&[&format!("{two}\nVERDICT: PASS"), one, fail]),
        Some(format!("{one}\n\n{fail}")),
        "an earlier review with another verdict is over"
    );
    let steps = format!("Slow import:\n1. Import a file\n2. Wait\n{fail}");
    assert_eq!(
        review(&["1. Read the diff", one, &steps]),
        Some(format!("1. Read the diff\n\n{one}\n\n{steps}")),
        "numbered steps are no whole list"
    );
    let line = format!("It drops a byte. {fail}");
    assert_eq!(
        review(&["Reading.", "Every row is lost.", &line]),
        Some(format!("Every row is lost.\n\n{line}")),
        "a verdict without a list keeps the message before it"
    );
    let prose = format!("It drops a byte.\n{fail}");
    assert_eq!(
        review(&[&prose, "Cleaned up.", fail]).map(|r| r.contains(&prose)),
        Some(true)
    );
    let good = "Fine.\nVERDICT: PASS";
    assert_eq!(review(&[one, good]).as_deref(), Some(good));
}

#[test]
fn the_review_is_the_final_message() {
    assert_eq!(review(&[]), None);
    let found = format!("{FIRST}\n\n**VERDICT: FAIL**");
    assert_eq!(review(&["VERDICT: PASS", &found]).as_deref(), Some(found.as_str()));
    assert_eq!(
        review(&[&found, "Removed my scratch files."]).as_deref(),
        Some(found.as_str()),
        "a remark after the review does not replace it"
    );
    assert_eq!(
        review(&[PROGRESS, "The tests hang."]).as_deref(),
        Some("The tests hang."),
        "a guess in progress text is no verdict"
    );
    assert_eq!(
        review(&["Reading.", FIRST, "VERDICT: FAIL"]),
        Some(format!("{FIRST}\n\nVERDICT: FAIL")),
        "a tool call between the findings and the verdict"
    );
    assert_eq!(review(&["VERDICT: FAIL"]).as_deref(), Some("VERDICT: FAIL"));
}

#[test]
fn a_finding_is_known_by_its_number_or_severity() {
    for (line, number, severe) in [
        (FIRST, Some(1), true),
        ("- **[P0]** Data loss", None, true),
        ("### P2: slow", None, true),
        ("Finding 1: x", Some(1), false),
        ("Finding 2: [P1] x", Some(2), true),
        ("**2. P1 — late**", Some(2), true),
        ("12) typo", Some(12), false),
        ("- Critical: x", None, true),
        ("[High] x", None, true),
        ("__Major__ - x", None, true),
        ("### Blocker", None, true),
        ("2. **Low priority:** x", Some(2), true),
        ("**3.** y", Some(3), false),
    ] {
        let mark = finding_mark(line).map(|m| (m.number, m.severe));
        assert_eq!(mark, Some((number, severe)), "{line}");
    }
    for line in [
        "",
        "PASS",
        "P100 is slow",
        "Critical paths are tested",
        "Low-level code: fine",
        "2.5 seconds",
        "3 tests ran",
        "Findings",
    ] {
        assert!(finding_mark(line).is_none(), "{line}");
    }
    assert_eq!(
        event_text(" It drops a byte.\nVERDICT: FAIL\n"),
        "It drops a byte.\nVERDICT: FAIL"
    );
}

#[test]
fn the_event_text_keeps_an_opening_finding_without_a_known_mark() {
    for review in [
        "Critical: every row is lost. To reproduce:\n1. Import a file\n2. Look\n\n[P2] Slow\nVERDICT: FAIL",
        "**Data loss** in the parser\n\n[P2] Slow\nVERDICT: FAIL",
        "All rows are lost on import.\n\n[P2] Slow export\nVERDICT: FAIL",
        "Every row is lost\n\n1. Import a file\n2. Look\nVERDICT: FAIL",
    ] {
        assert_eq!(event_text(review), review);
    }
    let opening = format!("Data loss: {}", "é".repeat(OPENING_MAX_CHARS));
    let fits = format!("{opening}\n\n{FIRST}\nVERDICT: FAIL");
    assert_eq!(event_text(&fits), fits, "nothing is cut when all of it fits");
    let more = "x".repeat(EVENT_MAX_CHARS);
    let text = event_text(&format!("{opening}\n\n{FIRST}\n{more}"));
    assert!(text.starts_with("Data loss: é"), "{text}");
    assert!(
        text.contains(&format!("é [drover: cut here, 11 more characters]\n\n{FIRST}\nxxx")),
        "{text}"
    );
}

#[test]
fn a_cut_counts_characters_and_what_is_left() {
    assert_eq!(cut("ééé", 3), None);
    assert_eq!(cut("éééab", 3), Some(("ééé", 2)));
    let long = event_text(&"é".repeat(EVENT_MAX_CHARS + 7));
    assert!(long.ends_with("é [drover: cut here, 7 more characters]"), "{long}");
}

mod captures;
mod delivery;
mod errored;
mod late_claim;
mod quoted;
mod rounds;
mod superseded;
mod withdrawn;
