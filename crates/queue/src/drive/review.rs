use self::comment::comment_on_saved;
use self::markdown::{placed_lines, said_lines, with_closed_fence, without_blank_ends, without_emphasis, Place};
use self::progress::is_progress;
use super::{clear_findings, count_failed_lane_round, findings_section, pr_body, record_failed_head};
use crate::config::RepoConfig;
use crate::db::StoreAccess;
use crate::drive::DriveReport;
use crate::host::RepoHost;
use crate::model::notes::record_findings;
use crate::model::{AskRecord, IssueStage, LaneInfo, QueueEntry, StageVerdict};
use crate::shed::{LaneRunner, Transcript};
use crate::tracker_text::without_secrets;
use anyhow::Result;
use serde_json::json;
use std::path::Path;

const FINDINGS_FILE: &str = "target/gatekeeper/findings.md";
const PROMPT_MAX_CHARS: usize = 12_000;
const EVENT_MAX_CHARS: usize = 1_200;
const OPENING_MAX_CHARS: usize = 400;
const VERDICT_PASS: &str = "VERDICT: PASS";
const FAIL_LABELS: [&str; 5] = ["", "FINAL", "OVERALL", "MY", "MY FINAL"];
const CORRECTION_LABELS: [&str; 4] = ["CORRECTION", "CORRECTED", "REVISED", "UPDATE"];
const DOUBT_WORDS: [&str; 15] = [
    "ACTUALLY",
    "CORRECTED",
    "CORRECTING",
    "CORRECTION",
    "FAIL",
    "FAILS",
    "REJECT",
    "REJECTED",
    "RETRACT",
    "RETRACTED",
    "REVOKE",
    "REVOKED",
    "VERDICT",
    "WITHDRAW",
    "WITHDRAWN",
];
const DOUBT_PHRASES: [&str; 5] = [
    "CHANGES REQUESTED",
    "DON T MERGE",
    "NOT MERGE",
    "REQUEST CHANGES",
    "REQUESTING CHANGES",
];
const HTML_ENDS: [&str; 2] = ["</", "-->"];
const BLOCKING: [&str; 5] = ["P0", "P1", "CRITICAL", "BLOCKER", "BLOCKING"];
const MARKUP: [char; 12] = [' ', '\t', '#', '*', '_', '>', '-', '+', '•', '`', '[', '('];
const LIST_STARTS: [&str; 4] = ["- ", "* ", "+ ", "• "];
const SEVERITIES: [&str; 10] = [
    "CRITICAL", "BLOCKER", "BLOCKING", "SEVERE", "HIGH", "MAJOR", "MEDIUM", "MODERATE", "MINOR", "LOW",
];
const LABEL_MAX_WORDS: usize = 3;
const SECRET_TAIL: &str = "[drover: left out, it holds something that looks like a secret]";
const NO_MESSAGE: &str = "the transcript has no message from the reviewer";

pub(super) fn read(
    lanes: &dyn LaneRunner,
    lane: &LaneInfo,
    cfg: &RepoConfig,
    error: &mut Option<String>,
) -> Result<String> {
    let transcript = lanes.lane_transcript(&lane.name).inspect_err(|err| {
        let why = format!("the transcript could not be read: {err:#}");
        *error = errored::reason(lane, Some(why), cfg);
    })?;
    let Transcript { messages, unfinished } = transcript;
    let no_message = messages.is_empty().then(|| NO_MESSAGE.to_string());
    *error = errored::reason(
        lane,
        errored::unfinished_turn(&messages, unfinished).or(no_message),
        cfg,
    );
    let review = if error.is_some() {
        errored::unfinished_review(&messages)
    } else {
        final_review(&messages)
    };
    Ok(review.unwrap_or_default())
}

fn line_verdict(line: &str) -> Option<&'static str> {
    let line = without_emphasis(line).to_ascii_uppercase();
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = line.trim_matches([' ', '#', '.']);
    if line == VERDICT_PASS {
        return Some("PASS");
    }
    (line == "FAIL" || states_fail(line) || corrects_to_fail(line)).then_some("FAIL")
}

fn corrects_to_fail(line: &str) -> bool {
    line.split_once(':').is_some_and(|(label, said)| {
        CORRECTION_LABELS.contains(&trim_symbols(label))
            && trim_symbols(said)
                .strip_prefix("FAIL")
                .is_some_and(|rest| !rest.trim_start().starts_with(char::is_alphanumeric))
    })
}

fn states_fail(line: &str) -> bool {
    let around: Vec<&str> = line.split("VERDICT").collect();
    around.windows(2).any(|pair| {
        let [before, after] = pair else { return false };
        let said = after.trim_start().strip_prefix(':').map(trim_symbols);
        let Some(rest) = said.and_then(|said| said.strip_prefix("FAIL")) else {
            return false;
        };
        let (before, next) = (trim_symbols(before), trim_symbols(rest));
        let is_choice = before.ends_with("PASS OR") || next == "OR" || next.starts_with("OR PASS");
        let ends_there = !rest.trim_start().starts_with(char::is_alphanumeric);
        !is_choice && (ends_there || FAIL_LABELS.contains(&before))
    })
}

fn trim_symbols(text: &str) -> &str {
    text.trim_matches(|c: char| !c.is_alphanumeric())
}

fn may_take_pass_back(line: &str) -> bool {
    let text = without_emphasis(line).to_ascii_uppercase();
    let words: Vec<&str> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let has_any = |known: &[&str]| words.iter().any(|word| known.contains(word));
    let said = words.join(" ");
    has_any(&DOUBT_WORDS)
        || DOUBT_PHRASES.iter().any(|phrase| said.contains(phrase))
        || HTML_ENDS.iter().any(|end| line.contains(end))
        || (has_any(&BLOCKING) && finding_mark(line).is_some_and(|mark| mark.severe))
}

fn parse_review_verdict(output: &str) -> Option<&'static str> {
    let mut unclear = false;
    for line in said_lines(output).into_iter().rev() {
        match line_verdict(&line.kept) {
            Some("PASS") if line.place != Place::Plain => {}
            Some("PASS") if unclear => return None,
            Some(verdict) if line.place != Place::Code => return Some(verdict),
            _ => unclear = unclear || may_take_pass_back(line.whole),
        }
    }
    None
}

fn is_verdict_title(line: &str) -> bool {
    let line = line.to_ascii_uppercase();
    let label = trim_symbols(&line).strip_suffix("VERDICT");
    label.is_some_and(|label| FAIL_LABELS.contains(&trim_symbols(label)))
}

fn is_only_verdict(message: &str) -> bool {
    message
        .lines()
        .filter(|l| !l.trim().is_empty())
        .all(|l| is_verdict_title(l) || (line_verdict(l).is_some() && finding_mark(l).is_none()))
}

fn starts_list(line: &str) -> bool {
    LIST_STARTS.iter().any(|start| line.trim_start().starts_with(start))
}

fn has_list(message: &str) -> bool {
    message
        .lines()
        .any(|l| finding_mark(l).is_some() || starts_list(l) || l.trim_start().starts_with('#'))
}

fn marks_finding(message: &str) -> bool {
    message.lines().any(|l| finding_mark(l).is_some())
}

fn is_whole_list(review: &str) -> bool {
    let first = review.lines().find_map(finding_mark);
    first.is_some_and(|mark| mark.severe && mark.number == Some(1))
}

fn after_last(messages: &[String], before: usize, is_end: impl Fn(&String) -> bool) -> usize {
    let last = messages.iter().take(before).rposition(is_end);
    last.map_or(0, |n| n.saturating_add(1))
}

fn review_start(messages: &[String], at: usize, review: &str, verdict: &str) -> usize {
    let start = |before, verdict| {
        after_last(messages, before, |m| {
            parse_review_verdict(m).is_some_and(|v| v != verdict)
        })
    };
    let mut since = start(at, verdict);
    if verdict == "PASS" || marks_finding(review) {
        return since;
    }
    let mut corrected = "PASS";
    while since > 0 && !messages.iter().take(at).skip(since).any(|m| marks_finding(m)) {
        since = start(since, corrected);
        corrected = if corrected == "PASS" { "FAIL" } else { "PASS" };
    }
    since
}

struct Related {
    messages: Vec<usize>,
    left_out_before: usize,
}

fn related_messages(messages: &[String], at: usize, review: &str, verdict: &str) -> Related {
    let alone = is_only_verdict(review);
    if verdict == "PASS" && !alone {
        return Related {
            messages: vec![at],
            left_out_before: 0,
        };
    }
    let earlier = |from: usize| {
        let said = messages.iter().enumerate().take(at).skip(from);
        said.filter(|(_, m)| !is_progress(m))
    };
    let since = review_start(messages, at, review, verdict);
    let right_before = at.saturating_sub(1);
    let nearest = if is_whole_list(review) {
        at
    } else if alone {
        since
            .max(after_last(messages, at, |m| is_progress(m)))
            .min(right_before)
    } else {
        right_before.max(since)
    };
    let start = earlier(since)
        .find(|(_, m)| has_list(m) || parse_review_verdict(m).is_some())
        .map_or(nearest, |(n, _)| n.min(nearest));
    let later = messages.iter().enumerate().skip(at.saturating_add(1));
    let added = later.filter(|(_, m)| verdict == "FAIL" && has_list(m));
    Related {
        messages: earlier(start)
            .map(|(n, _)| n)
            .chain([at])
            .chain(added.map(|(n, _)| n))
            .collect(),
        left_out_before: earlier(since).take_while(|(n, _)| *n < start).count(),
    }
}

fn last_verdict(messages: &[String]) -> Option<(usize, &String, &'static str)> {
    let mut latest = messages.iter().enumerate().rev();
    latest.find_map(|(n, m)| parse_review_verdict(m).map(|verdict| (n, m, verdict)))
}

fn final_review(messages: &[String]) -> Option<String> {
    let Some((at, review, verdict)) = last_verdict(messages) else {
        return messages.last().map(|m| without_blank_ends(m).to_string());
    };
    let since: Vec<&str> = messages.iter().skip(at).map(|m| without_blank_ends(m)).collect();
    let since = since.join("\n\n");
    if parse_review_verdict(&since).is_none() {
        return Some(since);
    }
    let related = related_messages(messages, at, review, verdict);
    let mut text = String::new();
    if related.left_out_before > 0 {
        text.push_str(&format!(
            "[drover: cut here, earlier messages without a marked finding: {}]\n\n",
            related.left_out_before
        ));
    }
    let mut next = None;
    for n in related.messages {
        let left_out = next.map_or(0, |next| n.saturating_sub(next));
        if left_out > 0 {
            text.push_str(&format!(
                "[drover: cut here, progress messages without a finding: {left_out}]\n\n"
            ));
        }
        let message = messages.get(n)?.trim_end();
        if n == at {
            text.push_str(message);
        } else {
            text.push_str(&with_closed_fence(message));
        }
        text.push_str("\n\n");
        next = n.checked_add(1);
    }
    Some(text.trim_end().to_string())
}

fn cut(text: &str, max: usize) -> Option<(&str, usize)> {
    let (at, _) = text.char_indices().nth(max)?;
    let (start, rest) = text.split_at_checked(at)?;
    Some((start, rest.chars().count()))
}

#[derive(Clone, Copy)]
struct FindingMark {
    number: Option<u32>,
    severe: bool,
    named: bool,
}

fn has_severity_label(text: &str) -> bool {
    let text = without_emphasis(text).replace(" - ", ":").to_ascii_uppercase();
    let (label, max) = text
        .split_once([':', ']', ')', '—', '–'])
        .map_or((text.as_str(), 1), |(label, _)| (label, LABEL_MAX_WORDS));
    let mut words = label.split_whitespace();
    words.next().is_some_and(|word| SEVERITIES.contains(&word)) && words.count() < max
}

fn has_severity(text: &str) -> bool {
    let text = text.trim_start_matches(MARKUP);
    let has_level = text
        .strip_prefix('P')
        .and_then(|l| l.strip_prefix(['0', '1', '2', '3', '4']))
        .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric));
    has_level || has_severity_label(text)
}

fn finding_mark(line: &str) -> Option<FindingMark> {
    let line = line.trim_start_matches(MARKUP);
    if has_severity(line) {
        return Some(FindingMark {
            number: None,
            severe: true,
            named: false,
        });
    }
    let named = line.strip_prefix("Finding ");
    let line = named.unwrap_or(line);
    let after = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let number = line.strip_suffix(after)?.parse().ok()?;
    let text = after
        .strip_prefix(['.', ')', ':'])
        .filter(|rest| rest.is_empty() || rest.starts_with([' ', '\t', '\n', '\r', '*']))?;
    Some(FindingMark {
        number: Some(number),
        severe: has_severity(text),
        named: named.is_some(),
    })
}

fn split_at_first_finding(review: &str) -> Option<(&str, &str)> {
    let (mut listed, mut severe) = (None, None);
    let mut at = 0_usize;
    for (line, (_, place)) in review.split_inclusive('\n').zip(placed_lines(review)) {
        let mark = finding_mark(line).filter(|_| place != Place::Code);
        if mark.is_some() || (place != Place::Code && starts_list(line)) {
            listed = listed.or(Some(at));
        }
        if mark.is_some_and(|mark| mark.severe || mark.named) {
            severe = severe.or(Some(at));
        }
        at = at.saturating_add(line.len());
    }
    let is_near = |from: usize, to: usize| {
        review
            .get(from..to)
            .is_some_and(|between| cut(between, OPENING_MAX_CHARS).is_none())
    };
    let at = match (listed, severe) {
        (Some(listed), Some(severe)) if !is_near(listed, severe) => severe,
        (listed, _) => listed?,
    };
    let (opening, findings) = review.split_at_checked(at)?;
    Some((opening.trim(), findings))
}

fn shorten(text: &str, max: usize) -> String {
    cut(text, max).map_or_else(
        || text.to_string(),
        |(start, left)| format!("{start} [drover: cut here, {left} more characters]"),
    )
}

pub(super) fn safe_text(cfg: &RepoConfig, text: &str) -> String {
    without_secrets(text).map_or_else(|| SECRET_TAIL.into(), |safe| cfg.scrub(&safe.text))
}

fn safe_event_text(cfg: &RepoConfig, review: &str) -> String {
    event_text(&safe_text(cfg, review))
}

fn event_text(review: &str) -> String {
    let review = review.trim();
    if cut(review, EVENT_MAX_CHARS).is_none() {
        return review.to_string();
    }
    let (opening, findings) = split_at_first_finding(review).unwrap_or_default();
    if cut(opening, OPENING_MAX_CHARS).is_none() {
        return shorten(review, EVENT_MAX_CHARS);
    }
    shorten(
        &format!("{}\n\n{findings}", shorten(opening, OPENING_MAX_CHARS)),
        EVENT_MAX_CHARS,
    )
}

pub(super) fn fix_findings(entry: &QueueEntry, head: &str, cwd: &Path, report: &mut DriveReport) -> String {
    let section = findings_section(entry, head);
    let Some((start, left)) = cut(&section, PROMPT_MAX_CHARS) else {
        return section;
    };
    if let Err(err) = pr_body::write(cwd, FINDINGS_FILE, section.trim_start()) {
        report.actions.push(format!(
            "{}#{}: {FINDINGS_FILE} not written ({err}), so the fix prompt holds all the findings",
            entry.repo, entry.issue
        ));
        return section;
    }
    format!(
        "\nThe findings are too long for this prompt. The file `{FINDINGS_FILE}` in this worktree holds all of them, \
         whole. Read it to the end before you start, and do not commit it. This is how it begins:\n{start}\n\
         [drover: cut here, {left} more characters are in `{FINDINGS_FILE}`]\n"
    )
}

pub(super) fn severity(round: u32, blockers_only_from: u32) -> &'static str {
    if round >= blockers_only_from {
        "Convergence mode. Emit `VERDICT: FAIL` only for P0/P1 blockers (correctness bugs, security \
         vulnerabilities, data loss, broken requirements or regressions). Otherwise emit `VERDICT: PASS` \
         and list any minor, theoretical or style concerns as concise follow-up recommendations in the review comment."
    } else {
        "Perform a full review and report actionable defects."
    }
}

pub(super) fn guidance(round: u32, blockers_only_from: u32) -> String {
    let scope = severity(round, blockers_only_from);
    format!(
        "Review round {round}. Check correctness, invariants, security, tests, and edge cases. {scope}\n\
         After a pure-update merge, a passing `drover/checks` on this exact head is authoritative for those \
         checks. Do not fail solely because the PR body still cites the pre-merge SHA."
    )
}

fn reviewed_at(entry: &QueueEntry) -> String {
    match (entry.pr_number, entry.head_sha.as_deref()) {
        (Some(pr), Some(h)) => format!(" on PR #{pr} at `{h}`"),
        (Some(pr), None) => format!(" on PR #{pr}"),
        (None, Some(h)) => format!(" at `{h}`"),
        (None, None) => String::new(),
    }
}

fn not_saved(entry: &QueueEntry, stage: &str, lane_name: &str) -> String {
    format!(
        "{}#{}: the {stage} result of lane {lane_name} was not saved, because the issue was parked, or its lane or PR head changed",
        entry.repo, entry.issue
    )
}

fn record_fail_verdict(entry: &mut QueueEntry, findings: &str) {
    let head = entry.head_sha.clone();
    entry.review_failed();
    if let Some(sha) = &head {
        record_failed_head(entry, sha);
    }
    record_findings(entry, head.as_deref(), findings);
}

fn record_verdict(entry: &mut QueueEntry, verdict: &str, findings: &str) {
    errored::forget(entry);
    if entry.stage == IssueStage::Verify {
        entry.workflow.verify = entry.head_sha.clone().map(|sha| StageVerdict {
            sha,
            pass: verdict == "PASS",
        });
    } else {
        entry.last_verdict = Some(verdict.to_string());
    }
    if verdict == "FAIL" {
        record_fail_verdict(entry, findings);
    } else {
        clear_findings(entry);
        entry.review_passed();
    }
}

fn harvest_no_verdict(
    store: StoreAccess<'_>,
    actor: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    max_rounds: u32,
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    let (stage, why) = (entry.stage.as_str(), "no verdict emitted");
    let data = json!({"lane": lane_name, "stage": stage, "note": why, "round": entry.round.saturating_add(1)});
    let ev = ("lane-ended", data);
    let saved = store.with(|s| {
        s.queue_end_lane(entry, lane_name, |s, entry| {
            let store = StoreAccess::Direct(s);
            count_failed_lane_round(store, actor, entry, lane_name, why, ev, max_rounds, report, opened_asks)
        })
    })?;
    if saved.is_none() {
        report.actions.push(not_saved(entry, stage, lane_name));
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "harvest helper updates store, host comments, entry and report"
)]
pub(super) fn harvest_verdict(
    host: &dyn RepoHost,
    store: StoreAccess<'_>,
    repo_name: &str,
    actor: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    (out, error): (&str, Option<&str>),
    cfg: &RepoConfig,
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    let stage = entry.stage.as_str();
    let verdict = parse_review_verdict(out);
    if let Some(why) = error.filter(|_| verdict != Some("FAIL")) {
        return errored::harvest(
            host,
            store,
            actor,
            entry,
            lane_name,
            cfg,
            (out, why),
            report,
            opened_asks,
        );
    }
    let Some(v) = verdict else {
        return harvest_no_verdict(store, actor, entry, lane_name, cfg.max_rounds, report, opened_asks);
    };
    let findings = errored::with_note(out.trim(), error);
    record_verdict(entry, v, &cfg.scrub(&findings));
    let kind = format!("{stage}-verdict");
    let data = json!({"verdict": v, "head_sha": entry.head_sha, "tail": safe_event_text(cfg, out), "error": error});
    let saved = store.with(|s| {
        s.queue_end_lane(entry, lane_name, |s, entry| {
            s.queue_save_drive_with_ask(entry, None, Some(lane_name), &[(&kind, data)], actor)
        })
    })?;
    if saved.is_none() {
        report.actions.push(not_saved(entry, stage, lane_name));
        return Ok(());
    }
    report
        .actions
        .push(format!("{repo_name}#{}: harvested {stage} verdict {v}", entry.issue));
    if v != "FAIL" || findings.is_empty() {
        return Ok(());
    }
    let at = reviewed_at(entry);
    let heading = format!("### {stage} verdict: FAIL{at}\n\nThe next fix round gets these findings.");
    let what = format!("{stage} findings kept for the fix lane, but posting all of them");
    let said = (heading.as_str(), findings.as_str());
    comment_on_saved(
        host,
        store,
        actor,
        entry,
        cfg,
        (stage, &what),
        said,
        report,
        opened_asks,
    )?;
    Ok(())
}

mod comment;
mod errored;
mod markdown;
mod progress;
pub(super) mod superseded;
#[cfg(test)]
mod tests;
