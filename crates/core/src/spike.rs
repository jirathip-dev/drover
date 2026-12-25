use crate::ask_images::{self, Collected};
use crate::config::RepoConfig;
use crate::db::Store;
use crate::drive::{close_issue_best_effort, owner_notes_section, DriveReport, LaneCtx, SpawnRequest, WorktreeManager};
use crate::git_push::{scan_and_push_branch, PrStep, PushOutcome};
use crate::host::RepoHost;
use crate::model::{IssueStage, LaneInfo, QueueEntry, SpikeState};
use crate::shed::LaneRunner;
use anyhow::{anyhow, Result};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

pub(crate) use drover_laws::flow_guard::SPIKE_BRANCH_PREFIX;
pub(crate) const SPIKE_ROLE: &str = "spike";
pub(crate) const FINDINGS_HEADING: &str = "## Spike findings";
pub(crate) const ADR_LABEL: &str = "architect";
const FALLBACK_LINES: usize = 10_000;
const NOTE_TEMPLATE_END: &str = "- <issue title> :: <one-line spec>\nADR needed: yes|no";
const SLUG_MAX_CHARS: usize = 40;
const ASK_ANSWER_MAX_CHARS: usize = 1000;
const ASK_RECOMMENDATION_MAX_CHARS: usize = 600;

#[must_use]
pub(crate) fn branch_name(issue: u64, title: &str) -> String {
    let mut slug = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug: String = slug.chars().take(SLUG_MAX_CHARS).collect();
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        format!("{SPIKE_BRANCH_PREFIX}{issue}")
    } else {
        format!("{SPIKE_BRANCH_PREFIX}{issue}-{slug}")
    }
}

#[must_use]
pub(crate) fn format_secs(secs: u64) -> String {
    if secs > 0 && secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs > 0 && secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

/// Parse a time box: plain seconds, or a number with an `s`, `m` or `h` suffix (`2h`, `90m`). Zero is refused.
pub fn parse_timebox(raw: &str) -> Result<u64> {
    crate::model::parse_duration_secs(raw, "time box", "2h")
}

#[must_use]
pub(crate) fn prompt(
    entry: &QueueEntry,
    title: &str,
    body: &str,
    spike: &SpikeState,
    drover_pushes: bool,
    sections: &str,
) -> String {
    let branch = &spike.branch;
    let (keep, last) = if drover_pushes {
        ("Commit any prototype code that helps answer the question, but do NOT run `git push`: Drover will leak-scan \
and push it after you finish. Never push it yourself".to_string(), "last commit sha")
    } else {
        (format!("Commit and `git push -u origin {branch}` any prototype code that helps answer the question. Never push \
another branch"), "last pushed sha")
    };
    let (repo, issue, tb) = (&entry.repo, entry.issue, format_secs(spike.timebox_secs));
    let images = ask_images::spike_dir(issue);
    format!(
        "Run a time-boxed spike for {repo}#{issue} ({title}). A spike is throwaway research: its deliverable is an \
answer to the question in the issue, never merged code.\n\n\
Question (issue description):\n{body}\n{sections}\n\
Rules:\n\
- Time box: {tb}. drover tells you when it is up; then wrap up at once.\n\
- Work on branch `{branch}` only. {keep}, never open a PR, never merge.\n\
- If the answer includes a design, save each mockup or diagram as a PNG file in `{images}/` and commit it. drover \
attaches them to the ask, and the owner sees each file name as the caption, so name them like `five problems, \
dark.png`. HTML files are not shown.\n\
- No gates, review or CI are needed. The hard rules still apply: no main or production, no secrets, no containers.\n\n\
End with your findings note as your final message, whole and in exactly this shape, then exit (drover posts it on the \
issue and asks the owner to promote or drop the spike). Start a proposed issue with `<repo>: ` when it belongs in another \
repo, as in `- other-repo: <issue title> :: <one-line spec>`:\n\n\
{FINDINGS_HEADING}\n\
### Question\n<the question, in one or two lines>\n\
### Answer\n<the short answer first, in one to three plain sentences: the ask shows it. Then what you found>\n\
### Recommendation\n<what to do next first: the ask shows it. Then why>\n\
### Prototype\n`{branch}` at <{last}>, and what it shows\n\
### Proposed issues\n{NOTE_TEMPLATE_END}\n"
    )
}

#[must_use]
pub(crate) fn wrapup_text(branch: &str, drover_pushes: bool) -> String {
    let verb = if drover_pushes { "Commit" } else { "Push" };
    format!(
        "Time is up for this spike. {verb} what you have to `{branch}` now, then write the `{FINDINGS_HEADING}` note \
as your final message and stop."
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Note {
    Whole(String),
    CutOff(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneFindings {
    pub note: Option<Note>,
    pub tail: String,
}

struct Draft<'a> {
    start: &'a str,
    from: usize,
    to: usize,
    headed: bool,
    sections: HashSet<&'static str>,
    ends_in: Option<&'static str>,
}

impl<'a> Draft<'a> {
    fn open(at: usize, message: &'a str) -> Option<Self> {
        let heading = findings_start(message);
        let start = heading.unwrap_or(message);
        let sections = sections_in(start);
        (heading.is_some() || !sections.is_empty()).then_some(Self {
            start,
            from: at,
            to: at,
            headed: heading.is_some(),
            sections,
            ends_in: start.lines().filter_map(note_section).next_back(),
        })
    }

    fn goes_on_in(&self, later: &Self) -> bool {
        let adds = !later.sections.is_subset(&self.sections);
        let new_note =
            later.headed && (!self.headed || self.sections.is_empty() || !later.sections.is_disjoint(&self.sections));
        adds && !new_note
    }

    fn lists_on_in(&self, message: &str) -> bool {
        self.ends_in == Some(PROPOSED_SECTION)
            && message
                .lines()
                .any(|l| list_item(l).is_some_and(|i| i.contains(SPEC_MARK)))
    }

    fn replaced_by(&self, later: &Self) -> bool {
        if later.sections.is_empty() {
            self.sections.is_empty()
        } else {
            later.headed || (!self.headed && later.starts_unheaded())
        }
    }

    fn starts_unheaded(&self) -> bool {
        self.sections.iter().any(|s| *s != "question")
    }

    fn restates(&self, earlier: &Self) -> bool {
        let fuller = earlier.sections.contains(PROPOSED_SECTION)
            || (self.sections.is_subset(&earlier.sections) && self.sections.len() < earlier.sections.len());
        fuller && !self.sections.contains(PROPOSED_SECTION) && !self.concludes()
    }

    fn concludes(&self) -> bool {
        ["answer", "recommendation", ADR_LINE]
            .iter()
            .all(|s| self.sections.contains(s))
    }

    fn into_note(self, messages: &[String]) -> Option<Note> {
        let rest = messages
            .iter()
            .take(self.to.saturating_add(1))
            .skip(self.from.saturating_add(1));
        let mut text = self.start.to_string();
        for message in rest {
            let next = quote_chatter(&text, message);
            text.push_str("\n\n");
            text.push_str(&next);
        }
        let text = text.trim().to_string();
        if !self.headed {
            return Some(Note::CutOff(text));
        }
        (text != FINDINGS_HEADING).then_some(Note::Whole(text))
    }
}

fn note_in(messages: &[String]) -> Option<Note> {
    let mut drafts: Vec<Draft<'_>> = Vec::new();
    for (at, message) in messages.iter().enumerate() {
        let Some(later) = Draft::open(at, message) else {
            if let Some(now) = drafts.last_mut().filter(|now| now.lists_on_in(message)) {
                now.to = at;
            }
            continue;
        };
        match drafts.last_mut() {
            Some(now) if now.goes_on_in(&later) => {
                now.to = later.to;
                now.ends_in = later.ends_in;
                now.sections.extend(later.sections);
            }
            Some(now) if !now.replaced_by(&later) => {}
            None if !later.headed && !later.starts_unheaded() => {}
            _ => drafts.push(later),
        }
    }
    drafts
        .into_iter()
        .reduce(|best, later| if later.restates(&best) { best } else { later })?
        .into_note(messages)
}

fn quote_chatter(so_far: &str, message: &str) -> String {
    let lead: Vec<&str> = message.lines().take_while(|l| note_section(l).is_none()).collect();
    let mut note = ProposalReader::default();
    note.read(so_far);
    let mut said = ProposalReader {
        inside: note.inside,
        ..ProposalReader::default()
    };
    said.read(&lead.join("\n"));
    let chatter = !note.items.is_empty()
        && note.items.iter().all(|p| !p.spec.is_empty())
        && !said.items.is_empty()
        && said.items.iter().all(|p| p.spec.is_empty());
    if !chatter {
        return message.to_string();
    }
    let quoted: Vec<String> = lead.iter().map(|l| format!("> {l}")).collect();
    let rest: Vec<&str> = message.lines().skip(lead.len()).collect();
    format!("{}\n\n{}", quoted.join("\n"), rest.join("\n"))
        .trim_end()
        .to_string()
}

impl LaneFindings {
    fn from_messages(messages: &[String]) -> Self {
        Self {
            note: note_in(messages),
            tail: messages.join("\n\n"),
        }
    }

    fn from_text(text: &str) -> Self {
        let text = text
            .rsplit_once(NOTE_TEMPLATE_END)
            .map_or(text, |(_, after_prompt)| after_prompt);
        let note = extract_findings(text)
            .map(Note::Whole)
            .or_else(|| what_is_left(text).map(Note::CutOff));
        Self {
            note,
            tail: text.to_string(),
        }
    }
}

pub(crate) fn read_findings(lanes: &dyn LaneRunner, lane: &str, cfg: &RepoConfig) -> Result<LaneFindings> {
    let messages: Vec<String> = lanes
        .lane_messages(lane)
        .unwrap_or_default()
        .iter()
        .map(|m| cfg.scrub(m))
        .collect();
    if messages.is_empty() {
        let text = lanes.read_lane(lane, FALLBACK_LINES)?;
        return Ok(LaneFindings::from_text(&cfg.scrub(&text)));
    }
    Ok(LaneFindings::from_messages(&messages))
}

fn findings_start(out: &str) -> Option<&str> {
    let headings = || out.match_indices(FINDINGS_HEADING).map(|(at, _)| at);
    let own_line: Vec<usize> = headings().filter(|at| starts_line(out, *at)).collect();
    if let Some(first) = own_line.first() {
        return out.get(newest_note(out, &own_line, *first)..);
    }
    let glued: Vec<usize> = headings().filter(|at| ends_line(out, *at)).collect();
    let first = glued.iter().find(|at| starts_note(out, 0, **at, out.len()))?;
    out.get(newest_note(out, &glued, *first)..)
}

fn starts_line(out: &str, at: usize) -> bool {
    out.get(..at).is_some_and(|b| b.is_empty() || b.ends_with('\n'))
}

fn ends_line(out: &str, at: usize) -> bool {
    let line = out.get(at..).and_then(|rest| rest.lines().next());
    line.is_some_and(|l| l.trim_end() == FINDINGS_HEADING)
}

fn newest_note(out: &str, headings: &[usize], first: usize) -> usize {
    let ends = headings.iter().copied().skip(1).chain([out.len()]);
    headings
        .iter()
        .copied()
        .zip(ends)
        .filter(|(at, _)| *at > first)
        .fold(first, |note, (at, end)| {
            let has_sections = !sections_in(out.get(at..end).unwrap_or_default()).is_empty();
            if has_sections && starts_note(out, note, at, end) {
                at
            } else {
                note
            }
        })
}

fn starts_note(out: &str, from: usize, at: usize, end: usize) -> bool {
    let before = sections_in(out.get(from..at).unwrap_or_default());
    let after = sections_in(out.get(at..end).unwrap_or_default());
    before.is_empty() || !before.is_disjoint(&after)
}

#[must_use]
fn extract_findings(out: &str) -> Option<String> {
    let note = findings_start(out)?.trim();
    (note != FINDINGS_HEADING).then(|| note.to_string())
}

const ADR_LINE: &str = "adr needed";

fn note_section(line: &str) -> Option<&'static str> {
    let heading = heading_text(line);
    let named = heading.and_then(|h| LANE_SECTIONS.into_iter().find(|s| *s == h));
    named.or_else(|| adr_answer(line).map(|_| ADR_LINE))
}

fn adr_answer(line: &str) -> Option<String> {
    let line = line.trim().trim_start_matches('#').trim_start().trim_matches('*');
    let line = line.to_ascii_lowercase();
    let rest = line.strip_prefix(ADR_LINE)?.trim_start_matches(['*', ' ']);
    let answer = rest.trim_start_matches([':', '*', ' ']);
    (rest.is_empty() || rest.starts_with(':') || answer.starts_with("yes")).then(|| answer.to_string())
}

fn sections_in(text: &str) -> HashSet<&'static str> {
    text.lines().filter_map(note_section).collect()
}

fn is_note_part(line: &str) -> bool {
    note_section(line).is_some_and(|s| s != "question")
}

fn what_is_left(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let part = lines.iter().position(|l| is_note_part(l))?;
    let start = lines
        .iter()
        .take(part)
        .rposition(|l| l.starts_with("[tool] "))
        .map_or(0, |tool| tool.saturating_add(1));
    Some(lines.get(start..)?.join("\n").trim().to_string())
}

#[must_use]
fn cut_off_findings(left: &str) -> String {
    let section = if sections_in(left).iter().any(|s| *s != ADR_LINE) {
        ""
    } else {
        "### Proposed issues\n"
    };
    format!(
        "{FINDINGS_HEADING}\n\n_drover: the findings were cut off. The start of the lane's note is missing, and this is \
what is left of it. Read it and the prototype before you decide._\n\n{section}{left}"
    )
}

#[must_use]
fn fallback_findings(question: &str, why: &str, last_output: Option<&str>) -> String {
    let q: String = question.trim().chars().take(1500).collect();
    let q = if q.is_empty() {
        "(the issue has no description)".to_string()
    } else {
        q
    };
    let (answer, recommendation) = if last_output.is_some() {
        (
            "No answer reached in the time box.",
            "Drop it, or queue a new spike with a narrower question.",
        )
    } else {
        (
            "Unknown: drover could not read what the lane wrote, so it may have answered.",
            "Look at the prototype branch before you decide.",
        )
    };
    let tail = tail_chars(last_output.unwrap_or_default(), 1500);
    let tail = if tail.is_empty() {
        "(no output)".to_string()
    } else {
        tail
    };
    format!(
        "{FINDINGS_HEADING}\n\n_drover wrote this note, not the spike lane ({why})._\n\n\
### Question\n{q}\n\n\
### Answer\n{answer}\n\n\
### Recommendation\n{recommendation}\n\n\
### Last lane output\n```\n{tail}\n```\n\n\
### Proposed issues\nNone.\n\nADR needed: no"
    )
}

#[must_use]
pub(crate) fn prototype_line(web_base: &str, branch: &str, head: Option<&str>) -> String {
    match head {
        Some(sha) => format!(
            "**Prototype (drover):** `{branch}` at `{sha}` ({web_base}/commit/{sha}), for reference only: it is never merged."
        ),
        None => format!("**Prototype (drover):** `{branch}` has no pushed commits."),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Proposed {
    pub title: String,
    pub spec: String,
    pub group: Option<String>,
}

fn heading_text(line: &str) -> Option<String> {
    let t = line.trim();
    let is_heading = t.starts_with('#') || (t.starts_with("**") && t.ends_with("**") && t.len() > 4);
    is_heading.then(|| group_name(t).to_ascii_lowercase())
}

fn group_name(line: &str) -> &str {
    line.trim_matches(|c| c == '#' || c == '*' || c == ' ')
        .trim_end_matches(':')
        .trim_end_matches(['*', ' '])
}

const LANE_SECTIONS: [&str; 5] = ["question", "answer", "recommendation", "prototype", PROPOSED_SECTION];
const PROPOSED_SECTION: &str = "proposed issues";
const LAST_OUTPUT_SECTION: &str = "last lane output";

fn section(note: &str, name: &str) -> Option<String> {
    let mut lines = note.lines().skip_while(|l| heading_text(l).as_deref() != Some(name));
    lines.next()?;
    let body: Vec<&str> = lines
        .take_while(|l| {
            !heading_text(l).is_some_and(|h| h == LAST_OUTPUT_SECTION || LANE_SECTIONS.contains(&h.as_str()))
        })
        .collect();
    let body = body.join("\n").trim().to_string();
    (!body.is_empty()).then_some(body)
}

fn excerpt(text: &str, max: usize) -> String {
    let Some((end, _)) = text.char_indices().nth(max) else {
        return text.to_string();
    };
    let head = text.get(..end).unwrap_or(text);
    let cut = head.rfind(char::is_whitespace).unwrap_or(end);
    format!("{} …", head.get(..cut).unwrap_or(head).trim_end())
}

#[must_use]
pub(crate) fn ask_question(entry: &QueueEntry, spike: &SpikeState) -> String {
    let note = spike.findings.as_deref().unwrap_or("");
    let attached = match spike.images.len() {
        0 => String::new(),
        1 => " (1 image attached)".into(),
        n => format!(" ({n} images attached)"),
    };
    let state = if spike.cut_off {
        ", but its findings were cut off: only part of the note is left. Read it and the prototype first"
    } else {
        ""
    };
    let mut parts = vec![format!(
        "{}#{} spike finished{attached}{state}.",
        entry.repo, entry.issue
    )];
    for (title, name, max) in [
        ("Answer", "answer", ASK_ANSWER_MAX_CHARS),
        ("Recommendation", "recommendation", ASK_RECOMMENDATION_MAX_CHARS),
    ] {
        if let Some(text) = section(note, name) {
            parts.push(format!("**{title}:** {}", excerpt(&text, max)));
        }
    }
    parts.push(match &entry.issue_url {
        _ if spike.unposted => format!(
            "Drover could not post the full findings note on the issue. Read it with `drover --json queue ls --repo {}`.",
            entry.repo
        ),
        Some(url) => format!("The full findings note is on the issue: {url}"),
        None => "The full findings note is on the issue.".into(),
    });
    parts.push(format!(
        "Promote it (file the proposed issues fresh) or drop it (delete `{}`)?",
        spike.branch
    ));
    parts.join("\n\n")
}

const NESTED_COLUMNS: usize = 2;
const TAB_COLUMNS: usize = 4;

fn columns(c: char) -> usize {
    if c == '\t' {
        TAB_COLUMNS
    } else {
        1
    }
}

fn indent(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).map(columns).sum()
}

fn dedent(line: &str, by: usize) -> &str {
    let mut at = 0_usize;
    line.trim_start_matches(|c: char| {
        let cut = c.is_whitespace() && at < by;
        at = at.saturating_add(columns(c));
        cut
    })
}

fn list_item(line: &str) -> Option<&str> {
    let t = line.trim();
    let item = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).or_else(|| {
        let (n, rest) = t.split_once(". ")?;
        n.chars().all(|c| c.is_ascii_digit()).then_some(rest)
    })?;
    Some(item.trim()).filter(|i| !i.is_empty())
}

const SPEC_MARK: &str = " :: ";

fn proposal(item: &str) -> Proposed {
    let (title, spec) = item
        .split_once(SPEC_MARK)
        .or_else(|| item.split_once(" — "))
        .unwrap_or((item, ""));
    Proposed {
        title: title.trim().trim_matches('*').trim().to_string(),
        spec: spec.trim().to_string(),
        group: None,
    }
}

#[derive(Default)]
struct ProposalReader {
    items: Vec<Proposed>,
    inside: bool,
    open: Option<usize>,
    after_blank: bool,
    subheading: Option<String>,
    parent: Option<(usize, String)>,
}

impl ProposalReader {
    fn read(&mut self, text: &str) {
        for line in text.lines() {
            self.line(line);
            self.after_blank = line.trim().is_empty();
        }
    }

    fn line(&mut self, line: &str) {
        let heading = heading_text(line);
        let section = note_section(line);
        if section.is_some() || heading.as_deref() == Some(LAST_OUTPUT_SECTION) {
            self.inside = section == Some(PROPOSED_SECTION);
            self.open = None;
            self.subheading = None;
            self.parent = None;
        } else if self.inside && !line.trim().is_empty() {
            self.body_line(line, heading.is_some());
        }
    }

    fn body_line(&mut self, line: &str, heading: bool) {
        let at = indent(line);
        let nested_from = self.open.map(|top| top.saturating_add(NESTED_COLUMNS));
        let item = list_item(line);
        match (nested_from, self.items.last_mut()) {
            (Some(from), Some(last)) if at >= from => match item.filter(|i| i.contains(SPEC_MARK)) {
                Some(item) if last.spec.is_empty() => {
                    let was = std::mem::replace(last, proposal(item));
                    let title = group_name(&was.title);
                    let group = was
                        .group
                        .map_or_else(|| title.to_string(), |g| format!("{g} / {title}"));
                    last.group = Some(group.clone());
                    self.parent = Some((from, group));
                    self.open = Some(at);
                }
                _ => {
                    last.spec.push('\n');
                    last.spec.push_str(dedent(line, from).trim_end());
                }
            },
            _ => match item {
                Some(item) => {
                    self.parent.take_if(|(from, _)| at < *from);
                    let parent = self.parent.as_ref().map(|(_, title)| title);
                    let group = parent.or(self.subheading.as_ref()).cloned();
                    self.items.push(Proposed {
                        group,
                        ..proposal(item)
                    });
                    self.open = Some(at);
                }
                None => self.text_line(line, heading),
            },
        }
    }

    fn text_line(&mut self, line: &str, heading: bool) {
        if heading || line.trim_end().ends_with(':') {
            self.subheading = Some(group_name(line.trim()).to_string());
            self.parent = None;
        }
        if heading || self.after_blank {
            self.open = None;
            self.parent = None;
        }
    }
}

#[must_use]
pub(crate) fn proposed_issues(note: &str) -> Vec<Proposed> {
    let mut reader = ProposalReader::default();
    reader.read(note);
    let mut seen = HashSet::new();
    reader
        .items
        .retain(|p| !p.title.is_empty() && !proposes_nothing(&p.title) && seen.insert(p.clone()));
    reader.items
}

fn proposes_nothing(title: &str) -> bool {
    title
        .trim_matches(|c: char| !c.is_alphanumeric())
        .eq_ignore_ascii_case("none")
}

#[must_use]
pub(crate) fn adr_needed(note: &str) -> bool {
    note.lines()
        .filter_map(adr_answer)
        .any(|answer| answer.starts_with("yes"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Planned {
    Adr(Proposed),
    Lane(Proposed),
}

impl Planned {
    fn proposed(&self) -> &Proposed {
        match self {
            Self::Adr(p) | Self::Lane(p) => p,
        }
    }

    fn labels(&self) -> Vec<String> {
        match self {
            Self::Adr(_) => vec![ADR_LABEL.to_string()],
            Self::Lane(_) => Vec::new(),
        }
    }
}

#[must_use]
pub(crate) fn promote_plan(note: &str, spike_title: &str) -> Vec<Planned> {
    let adr = adr_needed(note).then(|| {
        Planned::Adr(Proposed {
            title: format!("ADR: {spike_title}"),
            spec: "Write the ADR the spike's findings call for, and get it approved before implementation.".into(),
            group: None,
        })
    });
    adr.into_iter()
        .chain(proposed_issues(note).into_iter().map(Planned::Lane))
        .collect()
}

#[derive(Clone, Copy)]
pub(crate) struct Fleet<'a> {
    pub repos: Option<&'a BTreeMap<String, RepoConfig>>,
    pub open: &'a dyn Fn(&str) -> Result<Arc<dyn RepoHost>>,
}

impl Default for Fleet<'_> {
    fn default() -> Self {
        Self {
            repos: None,
            open: &|repo| Err(anyhow!("no host for `{repo}`: this drive knows one repo")),
        }
    }
}

struct Placed<'a> {
    title: &'a str,
    other: Option<(&'a str, &'a RepoConfig)>,
    unattached: Option<&'a str>,
}

fn named_repo(title: &str) -> Option<(&str, &str)> {
    let (name, rest) = title.split_once(':')?;
    let mark = |c: char| c == '`' || c == '*' || c.is_whitespace();
    let (name, rest) = (name.trim_matches(mark), rest.trim_start_matches(mark));
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/');
    (!name.is_empty() && name.chars().all(plain) && !rest.is_empty()).then_some((name, rest))
}

fn place<'a>(planned: &'a Planned, home: &str, home_cfg: &RepoConfig, fleet: Fleet<'a>) -> Placed<'a> {
    let here = |title, unattached| Placed {
        title,
        other: None,
        unattached,
    };
    let title = planned.proposed().title.as_str();
    let named = match planned {
        Planned::Adr(_) => None,
        Planned::Lane(_) => named_repo(title),
    };
    let Some((name, rest)) = named else {
        return here(title, None);
    };
    let is = |repo: &str, cfg: &RepoConfig| name.eq_ignore_ascii_case(repo) || name.eq_ignore_ascii_case(&cfg.slug);
    if is(home, home_cfg) {
        return here(rest, None);
    }
    let other = fleet
        .repos
        .and_then(|repos| repos.iter().find(|(repo, cfg)| is(repo, cfg)));
    match other {
        Some((repo, cfg)) => Placed {
            title: rest,
            other: Some((repo, cfg)),
            unattached: None,
        },
        None => here(title, Some(name)),
    }
}

#[must_use]
fn promoted_body(proposed: &Proposed, spike_ref: &str, prototype: &str, integration: &str) -> String {
    let spec = match proposed.spec.trim() {
        "" => "See the spike's findings note.",
        spec => spec,
    };
    let group = proposed
        .group
        .as_ref()
        .map_or_default(|g| format!("\n\nListed under \"{g}\" in the spike's findings."));
    format!(
        "{spec}{group}\n\nSeeded by spike {spike_ref}. The prototype branch {prototype} is for reference only: start \
fresh from `{integration}`; the spike's code is never merged."
    )
}

fn promoted_comment(filed: &[String], unattached: &[(String, &str)], branch: &str) -> String {
    let mut comment = String::from("**Spike promoted.**");
    if filed.is_empty() {
        comment.push_str(" The findings proposed no issues, so none were filed.");
    } else {
        comment.push_str(&format!(
            " Filed fresh, not queued (queue the ones you want): {}.",
            filed.join(", ")
        ));
    }
    if !unattached.is_empty() {
        comment.push_str("\n\nFiled here, because the name in front is not a repo attached to drover:");
        for (issue, name) in unattached {
            comment.push_str(&format!("\n- {issue} (`{name}`)"));
        }
    }
    comment.push_str(&format!(
        "\n\n`{branch}` is kept for reference only; it is never merged, and `drover clean` prunes it after `wip_days`."
    ));
    comment
}

fn tail_chars(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    let skip = trimmed.chars().count().saturating_sub(max);
    trimmed.chars().skip(skip).collect()
}

pub(crate) struct SpikeCtx<'a, 'b> {
    pub lane: &'a LaneCtx<'b>,
    pub host: &'a dyn RepoHost,
    pub worktrees: &'a dyn WorktreeManager,
    pub actor: &'a str,
    pub fleet: Fleet<'a>,
}

impl SpikeCtx<'_, '_> {
    fn event(&self, issue: u64, kind: &str, data: &serde_json::Value) -> Result<()> {
        self.lane
            .store
            .with(|s| s.append_event(self.lane.repo_name, Some(issue), kind, self.actor, data))
            .map(|_| ())
    }

    fn save(&self, entry: &mut QueueEntry) -> Result<()> {
        entry.updated_at = Store::now_ts();
        self.lane.store.with(|s| s.queue_save_drive(entry)).map(|_| ())
    }

    pub(crate) fn spawn<S: std::hash::BuildHasher>(
        &self,
        entry: &mut QueueEntry,
        expected_stage: IssueStage,
        done_issues: &HashSet<u64, S>,
        report: &mut DriveReport,
    ) -> Result<bool> {
        let Some(spike) = entry.workflow.spike.clone() else {
            return Ok(false);
        };
        let repo = self.lane.repo_name;
        let cwd = self
            .lane
            .prepare(self.worktrees, entry.issue, &spike.branch, self.actor)?;
        let issue_obj = self.host.get_issue(entry.issue).ok();
        let title = issue_obj
            .as_ref()
            .map(|i| i.title.clone())
            .or_else(|| entry.title.clone())
            .unwrap_or_else(|| format!("Issue #{}", entry.issue));
        let body = issue_obj.as_ref().map_or_default(|i| i.body.clone());
        let sections = format!(
            "{}{}",
            self.lane.conventions(SPIKE_ROLE, &cwd),
            owner_notes_section(entry)
        );
        let req = SpawnRequest {
            expected_stage,
            target_stage: IssueStage::Spike,
            expected_pr: crate::db::ExpectedPrState::from_entry(entry),
            role: SPIKE_ROLE,
            prompt: prompt(entry, &title, &body, &spike, self.lane.cfg.drover_pushes(), &sections),
            cwd,
            cloud_prompt: None,
            reviewer: false,
            actor: self.actor,
        };
        let ev_data = |lane: &str| json!({"lane": lane, "branch": spike.branch, "timebox_secs": spike.timebox_secs});
        let Some(lane_name) = self.lane.claim_and_spawn(
            entry,
            req,
            done_issues,
            |e| {
                if let Some(sp) = e.workflow.spike.as_mut() {
                    sp.started_at = Some(Store::now_ts());
                    sp.wrapup_at = None;
                }
                e.waiting = None;
                e.title = Some(title);
            },
            |lane| Some(("spike-started".into(), ev_data(lane))),
        )?
        else {
            return Ok(false);
        };
        report.actions.push(format!(
            "{repo}#{}: spawned spike lane {lane_name} on {} (time box {})",
            entry.issue,
            spike.branch,
            format_secs(spike.timebox_secs)
        ));
        Ok(true)
    }

    fn push_prototype(&self, issue: u64, branch: &str) -> Option<String> {
        let (repo, cfg) = (self.lane.repo_name, self.lane.cfg);
        let cwd = self
            .worktrees
            .issue_worktree(repo, cfg, issue)
            .filter(|cwd| cfg.drover_pushes() && cwd.exists())?;
        match scan_and_push_branch(&cwd, cfg, self.host, issue, None, branch, PrStep::Keep) {
            Ok(PushOutcome::LeakBlocked { report, published }) => {
                let place = if published { "already on the host" } else { "not pushed" };
                Some(format!(
                    "The leak scan found {} in the prototype ({place}).",
                    report.summary()
                ))
            }
            Ok(_) => None,
            Err(err) => Some(cfg.scrub(&format!("Drover could not push the prototype: {err:#}"))),
        }
    }

    fn keep_images(&self, issue: u64) -> Result<Collected> {
        let found = self
            .worktrees
            .issue_worktree(self.lane.repo_name, self.lane.cfg, issue)
            .map_or_default(|cwd| ask_images::collect(&cwd, &ask_images::spike_dir(issue)));
        self.lane
            .store
            .with(|s| s.put_spike_images(self.lane.repo_name, issue, &found.images))?;
        Ok(found)
    }

    fn written_note(&self, issue: u64, found: Option<LaneFindings>, why: &str) -> (String, &'static str, bool) {
        let (note, tail) = found.map_or((None, None), |f| (f.note, Some(f.tail)));
        match note {
            Some(Note::Whole(note)) => (note, "lane", false),
            Some(Note::CutOff(left)) => (cut_off_findings(&left), "lane", true),
            None => {
                let question = self.host.get_issue(issue).map_or_default(|i| i.body);
                (fallback_findings(&question, why, tail.as_deref()), "drover", false)
            }
        }
    }

    pub(crate) fn finish(
        &self,
        entry: &mut QueueEntry,
        found: Option<LaneFindings>,
        why: &str,
        report: &mut DriveReport,
    ) -> Result<()> {
        let Some(branch) = entry.workflow.spike.as_ref().map(|s| s.branch.clone()) else {
            return Ok(());
        };
        let (repo, cfg) = (self.lane.repo_name, self.lane.cfg);
        let problem = self.push_prototype(entry.issue, &branch);
        let head = self.worktrees.remote_head(repo, cfg, &branch).ok().flatten();
        let (note, by, cut_off) = self.written_note(entry.issue, found, why);
        let Collected { images, left_out } = self.keep_images(entry.issue)?;
        let mut parts = vec![note, prototype_line(&cfg.web_base(), &branch, head.as_deref())];
        if !left_out.is_empty() {
            parts.push(format!(
                "**Images not attached to the ask (too large or unreadable):** `{}`",
                left_out.join("`, `")
            ));
        }
        parts.extend(problem);
        let note = parts.join("\n\n");
        let posted = self.host.comment_issue_in_parts(entry.issue, &note);
        if let Some(sp) = entry.workflow.spike.as_mut() {
            sp.findings = Some(note);
            sp.head.clone_from(&head);
            sp.cut_off = cut_off;
            sp.unposted = posted.is_err();
            sp.images = images.into_iter().map(|i| i.name).collect();
        }
        entry.yield_to_claim();
        entry.lane = None;
        entry.waiting = None;
        self.save(entry)?;
        self.event(
            entry.issue,
            "spike-findings",
            &json!({"head": head, "written_by": by, "cut_off": cut_off, "why": (by == "drover").then_some(why),
                    "comment_error": posted.as_ref().err().map(|e| format!("{e:#}"))}),
        )?;
        report.actions.push(match posted {
            Ok(()) => {
                let cut = if cut_off { ", but they were cut off" } else { "" };
                format!("{repo}#{}: spike findings posted (written by {by}){cut}", entry.issue)
            }
            Err(e) => format!(
                "{repo}#{}: spike findings kept, but posting them on the issue failed: {e:#}",
                entry.issue
            ),
        });
        Ok(())
    }

    pub(crate) fn enforce_timeboxes(
        &self,
        entries: &mut [QueueEntry],
        lane_by_name: &HashMap<String, LaneInfo>,
        now: i64,
        report: &mut DriveReport,
    ) -> Result<()> {
        let (repo, cfg, lanes) = (self.lane.repo_name, self.lane.cfg, self.lane.lanes);
        for entry in entries.iter_mut() {
            let Some(spike) = entry.workflow.spike.clone() else {
                continue;
            };
            let (Some(started), Some(lane_name)) = (spike.started_at, entry.lane.clone()) else {
                continue;
            };
            if !lane_by_name.get(&lane_name).is_some_and(LaneInfo::is_live) {
                continue;
            }
            let elapsed = u64::try_from(now.saturating_sub(started)).unwrap_or(0);
            if elapsed >= spike.timebox_secs.saturating_add(cfg.spike_grace_secs) {
                let found = read_findings(lanes, &lane_name, cfg).ok();
                drop(lanes.close_lane(&lane_name));
                self.lane.store.with(|s| s.lane_watch_forget(&lane_name))?;
                self.event(
                    entry.issue,
                    "spike-timebox",
                    &json!({"lane": lane_name, "action": "closed", "elapsed_secs": elapsed}),
                )?;
                report.actions.push(format!(
                    "{repo}#{}: spike time box and grace ran out, closed lane {lane_name}",
                    entry.issue
                ));
                self.finish(entry, found, "the time box and its grace period ran out", report)?;
            } else if elapsed >= spike.timebox_secs && spike.wrapup_at.is_none() {
                let sent = lanes.send_lane(&lane_name, &wrapup_text(&spike.branch, cfg.drover_pushes()));
                if let Some(sp) = entry.workflow.spike.as_mut() {
                    sp.wrapup_at = Some(now);
                }
                entry.waiting = Some("spike time box is up; wrapping up".into());
                self.save(entry)?;
                self.event(
                    entry.issue,
                    "spike-timebox",
                    &json!({"lane": lane_name, "action": "wrap-up", "elapsed_secs": elapsed,
                            "error": sent.err().map(|e| format!("{e:#}"))}),
                )?;
                report.actions.push(format!(
                    "{repo}#{}: spike time box is up, told lane {lane_name} to wrap up",
                    entry.issue
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn promote(&self, entry: &mut QueueEntry, report: &mut DriveReport) -> Result<()> {
        let Some(spike) = entry.workflow.spike.clone() else {
            return Ok(());
        };
        let (repo, cfg) = (self.lane.repo_name, self.lane.cfg);
        let spike_title = entry.title.clone().unwrap_or_else(|| format!("spike #{}", entry.issue));
        let plan = promote_plan(spike.findings.as_deref().unwrap_or(""), &spike_title);
        let at = spike.head.as_deref().map_or_default(|h| format!(" (at `{h}`)"));
        let done = spike.filed.len().saturating_add(spike.filed_elsewhere.len());
        for planned in plan.iter().skip(done) {
            if let Err(e) = self.file(entry, planned, &format!("`{}`{at}", spike.branch)) {
                entry.waiting = Some(format!(
                    "promote: filing `{}` failed, retrying next tick: {e:#}",
                    planned.proposed().title
                ));
                self.save(entry)?;
                report
                    .actions
                    .push(format!("{repo}#{}: spike promote paused: {e:#}", entry.issue));
                return Ok(());
            }
        }
        let (here, elsewhere) = entry
            .workflow
            .spike
            .as_ref()
            .map_or_default(|s| (s.filed.clone(), s.filed_elsewhere.clone()));
        let (mut own, mut others) = (here.iter(), elsewhere.iter());
        let (mut filed, mut unattached) = (Vec::new(), Vec::new());
        for planned in &plan {
            let placed = place(planned, repo, cfg, self.fleet);
            let issue = if placed.other.is_some() {
                others.next().cloned()
            } else {
                own.next().map(|n| format!("#{n}"))
            };
            if let Some(issue) = issue {
                unattached.extend(placed.unattached.map(|name| (issue.clone(), name)));
                filed.push(issue);
            }
        }
        let comment = promoted_comment(&filed, &unattached, &spike.branch);
        drop(self.host.comment_issue(entry.issue, &comment));
        self.close(entry, "spike promoted", report)?;
        self.event(
            entry.issue,
            "spike-promoted",
            &json!({"filed": here, "filed_elsewhere": elsewhere, "branch": spike.branch}),
        )?;
        report.actions.push(format!(
            "{repo}#{}: spike promoted, filed {} issue(s)",
            entry.issue,
            filed.len()
        ));
        Ok(())
    }

    fn file(&self, entry: &mut QueueEntry, planned: &Planned, prototype: &str) -> Result<()> {
        let (repo, cfg) = (self.lane.repo_name, self.lane.cfg);
        let (proposed, labels) = (planned.proposed(), planned.labels());
        let placed = place(planned, repo, cfg, self.fleet);
        let spike_issue = entry.issue;
        let filed = if let Some((other, other_cfg)) = placed.other {
            let body = promoted_body(
                proposed,
                &format!("{repo}#{spike_issue}"),
                &format!("{prototype} in {repo}"),
                &other_cfg.integration,
            );
            let host = (self.fleet.open)(other)?;
            let issue = host.create_issue(&other_cfg.scrub(placed.title), &other_cfg.scrub(&body), &labels)?;
            Err(format!("{other}#{}", issue.number))
        } else {
            let body = promoted_body(proposed, &format!("#{spike_issue}"), prototype, &cfg.integration);
            Ok(self.host.create_issue(placed.title, &body, &labels)?.number)
        };
        if let Some(sp) = entry.workflow.spike.as_mut() {
            match filed {
                Ok(number) => sp.filed.push(number),
                Err(elsewhere) => sp.filed_elsewhere.push(elsewhere),
            }
        }
        self.save(entry)
    }

    fn close(&self, entry: &mut QueueEntry, why: &str, report: &mut DriveReport) -> Result<()> {
        close_issue_best_effort(self.host, self.lane.store, self.actor, entry, report)?;
        entry.stage = IssueStage::Closed;
        entry.waiting = Some(why.into());
        entry.lane = None;
        self.save(entry)?;
        self.lane.store.with(Store::prune_spike_images)
    }

    pub(crate) fn drop_spike(&self, entry: &mut QueueEntry, report: &mut DriveReport) -> Result<()> {
        let Some(branch) = entry.workflow.spike.as_ref().map(|s| s.branch.clone()) else {
            return Ok(());
        };
        let (repo, cfg) = (self.lane.repo_name, self.lane.cfg);
        if let Err(e) = self.worktrees.delete_branch(repo, cfg, &branch) {
            entry.waiting = Some(format!("drop: deleting `{branch}` failed, retrying next tick: {e:#}"));
            self.save(entry)?;
            report
                .actions
                .push(format!("{repo}#{}: spike drop paused: {e:#}", entry.issue));
            return Ok(());
        }
        drop(
            self.host
                .comment_issue(entry.issue, &format!("**Spike dropped.** Deleted `{branch}`.")),
        );
        self.close(entry, "spike dropped", report)?;
        self.event(entry.issue, "spike-dropped", &json!({"branch": branch}))?;
        report
            .actions
            .push(format!("{repo}#{}: spike dropped, deleted {branch}", entry.issue));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_names_are_wip_spike_slugs() {
        assert_eq!(
            branch_name(2, "Spike lane: wip branch, no gates!"),
            "wip/spike-2-spike-lane-wip-branch-no-gates"
        );
        assert_eq!(branch_name(7, "  ***  "), "wip/spike-7");
        let long = branch_name(9, &"abc ".repeat(40));
        assert!(long.len() <= SPIKE_BRANCH_PREFIX.len() + 2 + SLUG_MAX_CHARS, "{long}");
        assert!(!long.ends_with('-'), "{long}");
    }

    #[test]
    fn a_section_keeps_its_own_subheadings_and_long_text_is_cut_at_a_word() {
        let note = "## Spike findings\n### Answer\nYes.\n**1. Screens**\n- one\n### Recommendation\n### Prototype\nx";
        assert_eq!(section(note, "answer").as_deref(), Some("Yes.\n**1. Screens**\n- one"));
        assert_eq!(section(note, "recommendation"), None);
        assert_eq!(section(note, "proposed issues"), None);
        assert_eq!(excerpt("short text", 10), "short text");
        assert_eq!(excerpt("one two three", 9), "one two …");
        assert_eq!(excerpt("ééééé", 3), "ééé …");
    }

    #[test]
    fn time_boxes_parse_with_units() -> anyhow::Result<()> {
        assert_eq!(parse_timebox("2h")?, 7200);
        assert_eq!(parse_timebox("90m")?, 5400);
        assert_eq!(parse_timebox("45s")?, 45);
        assert_eq!(parse_timebox("600")?, 600);
        assert!(parse_timebox("0h").is_err());
        assert!(parse_timebox("soon").is_err());
        assert_eq!(format_secs(7200), "2h");
        assert_eq!(format_secs(5400), "90m");
        assert_eq!(format_secs(45), "45s");
        Ok(())
    }

    const NOTE: &str = "## Spike findings\n### Question\nCan X?\n### Answer\nYes.\n### Recommendation\nBuild it.\n\
### Prototype\n`wip/spike-2-x` at abc\n### Proposed issues\n- Add X parser :: parse X rows\n* Wire X into drive — call it\n\
3. Document X\n\nADR needed: yes\n";

    #[test]
    fn findings_are_the_last_heading_to_the_end() {
        let out = format!("chatter\n{FINDINGS_HEADING} draft\nold\n{NOTE}");
        assert_eq!(extract_findings(&out).as_deref(), Some(NOTE.trim()));
        assert_eq!(extract_findings("no note here"), None);
        assert_eq!(extract_findings(&format!("x\n{FINDINGS_HEADING}\n")), None);
        assert_eq!(extract_findings(&format!("write the `{FINDINGS_HEADING}` note")), None);
    }

    #[test]
    fn bug_365_a_heading_glued_to_the_message_before_it_is_found() {
        let out = format!("Pushing while the cleanup finishes.{NOTE}");
        assert_eq!(extract_findings(&out).as_deref(), Some(NOTE.trim()));
    }

    const QUOTES: [&str; 4] = [
        "The lane must end with ## Spike findings",
        "> ## Spike findings",
        "  ## Spike findings",
        "```\n## Spike findings\n```",
    ];

    #[test]
    fn bug_365_a_heading_quoted_inside_a_note_does_not_start_another() {
        for quote in QUOTES {
            for part in ["Can X?", "Yes.", "Build it.", "3. Document X"] {
                let note = NOTE.replace(part, &format!("{part}\n{quote}"));
                assert_eq!(extract_findings(&note).as_deref(), Some(note.trim()), "{note}");
                let whole = Some(Note::Whole(note.trim().to_string()));
                assert_eq!(found_in(&["Looking.", &note, "Pushed."]), whole, "{note}");
            }
        }
        let glued = NOTE.replace("Yes.", "Yes.\nIt must end with ## Spike findings");
        let out = format!("Pushing now.{glued}");
        assert_eq!(extract_findings(&out).as_deref(), Some(glued.trim()));
        let newer = format!("Pushing now.{glued}Checked again.{NOTE}");
        assert_eq!(extract_findings(&newer).as_deref(), Some(NOTE.trim()));
        let newer = format!("{glued}\n{NOTE}");
        assert_eq!(extract_findings(&newer).as_deref(), Some(NOTE.trim()));
    }

    #[test]
    fn bug_365_a_heading_quoted_in_the_rest_of_a_split_note_keeps_the_rest() {
        let start = "## Spike findings\n### Question\nq\n### Answer\nYes.";
        let list = "- One :: s\n- Two :: must end with ## Spike findings\n- Three :: s";
        for rest in [
            format!("### Recommendation\nBuild it.\n### Proposed issues\n{list}"),
            "### Recommendation\nThe lane must end with ## Spike findings".to_string(),
        ] {
            let whole = Some(Note::Whole(format!("{start}\n\n{rest}")));
            assert_eq!(found_in(&[start, &rest]), whole);
        }
    }

    #[test]
    fn bug_365_a_none_bullet_proposes_nothing() {
        for none in [
            "- None",
            "- None.",
            "* **none**",
            "- _None_",
            "- None — the answer is no",
        ] {
            assert_eq!(
                titles(&format!("### Proposed issues\n{none}\nADR needed: no")),
                Vec::<String>::new(),
                "{none}"
            );
        }
        let real = "### Proposed issues\n- None of the tests run :: fix\n- None-safe parser\nADR needed: no";
        assert_eq!(titles(real), ["None of the tests run", "None-safe parser"]);
    }

    #[test]
    fn bug_365_a_nested_dash_is_a_detail_and_only_the_spec_mark_makes_a_group() {
        let note = "### Proposed issues\n- Add a buffer\n  - keep it small — memory is tight\n- Two — s";
        let got: Vec<(String, String)> = proposed_issues(note).into_iter().map(|p| (p.title, p.spec)).collect();
        let want = [("Add a buffer", "\n- keep it small — memory is tight"), ("Two", "s")];
        assert_eq!(got, want.map(|(title, spec)| (title.to_string(), spec.to_string())));
    }

    #[test]
    fn bug_365_a_note_without_its_start_is_cut_off_not_missing() {
        let left = "hind a buffer.\n### Recommendation\nBuild it.\n### Proposed issues\n- One :: spec\nADR needed: no";
        let found = LaneFindings::from_text(&format!("[tool] git push (completed)\n{left}"));
        assert_eq!(found.note, Some(Note::CutOff(left.to_string())));
        let last_lines = "d the real start.\n- drover: One :: spec\n\nADR needed: yes";
        assert_eq!(
            LaneFindings::from_text(last_lines).note,
            Some(Note::CutOff(last_lines.to_string()))
        );
        let note = cut_off_findings(left);
        assert!(note.contains("the findings were cut off"), "{note}");
        assert!(!note.contains("No answer reached") && !note.contains("Drop"), "{note}");
        assert_eq!(proposed_issues(&note).len(), 1);
        let titles: Vec<String> = proposed_issues(&cut_off_findings(last_lines))
            .into_iter()
            .map(|p| p.title)
            .collect();
        assert_eq!(titles, ["drover: One"]);
    }

    #[test]
    fn a_note_is_taken_from_its_own_message() {
        let say =
            |texts: &[&str]| LaneFindings::from_messages(&texts.iter().map(ToString::to_string).collect::<Vec<_>>());
        let whole = Some(Note::Whole(NOTE.trim().to_string()));
        assert_eq!(say(&["Looking.", NOTE, "The branch is pushed."]).note, whole);
        assert_eq!(say(&[NOTE, "## Spike findings\nAs above."]).note, whole);
        assert_eq!(say(&["Looking.", "Still looking."]).note, None);
        assert_eq!(
            say(&["### Answer\nYes.", "Pushed."]).note,
            Some(Note::CutOff("### Answer\nYes.".into()))
        );
        assert_eq!(
            say(&["### Answer\nYes.", "## Spike findings\nAs above."]).note,
            Some(Note::CutOff("### Answer\nYes.".into()))
        );
    }

    #[test]
    fn bug_365_a_note_split_by_a_tool_call_is_joined_again() {
        let say =
            |texts: &[&str]| LaneFindings::from_messages(&texts.iter().map(ToString::to_string).collect::<Vec<_>>());
        let whole = |texts: &[&str]| Some(Note::Whole(texts.join("\n\n")));
        let start = "## Spike findings\n### Question\nq\n### Answer\nYes.";
        let end = "### Recommendation\nBuild it.\n### Proposed issues\n- One :: s\nADR needed: yes";
        assert_eq!(say(&[start, end]).note, whole(&[start, end]));
        assert_eq!(
            say(&["Looking.", start, "Reading the sha.", end, "Pushed."]).note,
            whole(&[start, "Reading the sha.", end])
        );
        let bare = "## Spike findings";
        assert_eq!(
            say(&[bare, "### Answer\nYes.", end]).note,
            whole(&[bare, "### Answer\nYes.", end])
        );
        let more = format!("## Spike findings (continued)\n{end}");
        assert_eq!(say(&[start, &more]).note, whole(&[start, &more]));
        assert_eq!(say(&[start, end, NOTE]).note, whole(&[NOTE.trim()]));
        assert_eq!(
            say(&["### Answer\nYes.", end]).note,
            Some(Note::CutOff(format!("### Answer\nYes.\n\n{end}")))
        );
        assert_eq!(say(&["### Question\nWhich one?", "Done."]).note, None);
        assert_eq!(say(&[bare]).note, None);
    }

    #[test]
    fn a_proposal_repeated_in_a_joined_note_is_filed_once() {
        let note = "### Proposed issues\n- One :: s\n\n### Proposed issues\n- One :: s\n- Two :: s\nADR needed: no";
        assert_eq!(proposed_issues(note).len(), 2);
    }

    fn titles(note: &str) -> Vec<String> {
        proposed_issues(note).into_iter().map(|p| p.title).collect()
    }

    fn found_in(texts: &[&str]) -> Option<Note> {
        LaneFindings::from_messages(&texts.iter().map(ToString::to_string).collect::<Vec<_>>()).note
    }

    #[test]
    fn bug_365_grouped_proposals_are_all_filed() {
        for group in ["**Backend**", "#### Backend", "Backend:"] {
            let note = format!(
                "### Proposed issues\n{group}\n- One :: s\n- Two :: s\n\n**UI**\n- Three :: s\n\n\
**ADR needed: yes**\n- not one\n### Prototype\n- not two"
            );
            assert_eq!(titles(&note), ["One", "Two", "Three"], "{group}");
            assert!(adr_needed(&note));
        }
        let nested = "### Proposed issues\n- Backend\n  - One :: s\n    - detail\n  - Two :: s\n- UI\n  - Three :: s";
        assert_eq!(titles(nested), ["One", "Two", "Three"]);
        let output = "### Proposed issues\n- One :: s\n### Last lane output\n- not one";
        assert_eq!(titles(output), ["One"]);
    }

    #[test]
    fn bug_365_the_adr_line_ends_the_proposals_however_it_is_formatted() {
        for adr in [
            "ADR needed: yes",
            "**ADR needed: yes**",
            "**ADR needed:** yes",
            "**ADR needed**: yes",
            "### ADR needed: yes",
        ] {
            let note = format!("### Proposed issues\n- One :: s\n{adr}\n- not one");
            assert_eq!(titles(&note), ["One"], "{adr}");
            assert!(adr_needed(&note), "{adr}");
        }
        let prose = "### Proposed issues\n- One :: s\nADR needed because it is new.\n- Two :: s";
        assert_eq!(titles(prose), ["One", "Two"]);
        assert!(!adr_needed(prose));
    }

    #[test]
    fn bug_365_a_cut_off_list_is_filed_when_only_group_or_adr_headings_are_left() {
        for left in [
            "- One :: s\n- Two :: s\n**ADR needed: no**",
            "- One :: s\n#### UI\n- Two :: s\nADR needed: no",
        ] {
            assert_eq!(titles(&cut_off_findings(left)), ["One", "Two"], "{left}");
        }
        let earlier = "- a fact\n### Prototype\nx\n### Proposed issues\n- One :: s\nADR needed: no";
        assert_eq!(titles(&cut_off_findings(earlier)), ["One"]);
    }

    #[test]
    fn bug_365_indented_details_stay_with_their_proposal() {
        let note = "### Proposed issues\n- One :: s\n  - detail a\n    - deeper\n\n  more\n1. Two\n\t- detail b\n\
wrapped\n   - detail c\n\nLater:\n  - Three :: s\n - Four\nADR needed: no";
        let got: Vec<(String, String)> = proposed_issues(note).into_iter().map(|p| (p.title, p.spec)).collect();
        let want = [
            ("One", "s\n- detail a\n  - deeper\nmore"),
            ("Two", "\n- detail b\n - detail c"),
            ("Three", "s"),
            ("Four", ""),
        ];
        assert_eq!(got, want.map(|(title, spec)| (title.to_string(), spec.to_string())));
    }

    #[test]
    fn bug_365_chatter_between_the_proposals_and_the_adr_line_is_quoted_not_filed() {
        let start = "## Spike findings\n### Answer\nYes.\n### Proposed issues\n- One :: s";
        let joined = |said: &[&str]| match found_in(said) {
            Some(Note::Whole(note)) => note,
            other => format!("{other:?}"),
        };
        let note = joined(&[start, "Checked:\n- tests ok", "ADR needed: yes"]);
        assert_eq!(note, format!("{start}\n\n> Checked:\n> - tests ok\n\nADR needed: yes"));
        assert_eq!(titles(&note), ["One"]);
        let note = joined(&[start, "- tests ok\nADR needed: yes"]);
        assert_eq!(note, format!("{start}\n\n> - tests ok\n\nADR needed: yes"));
        let note = joined(&[start, "- Two :: s", "ADR needed: yes"]);
        assert_eq!(titles(&note), ["One", "Two"]);
        let plain = start.replace(" :: s", "");
        let note = joined(&[&plain, "- Two", "ADR needed: yes"]);
        assert_eq!(titles(&note), ["One", "Two"]);
    }

    #[test]
    fn bug_365_a_short_restatement_does_not_replace_a_fuller_note() {
        let whole = |texts: &[&str]| Some(Note::Whole(texts.join("\n\n")));
        let short = "## Spike findings\n### Answer\nYes, as above.";
        assert_eq!(found_in(&[NOTE, short]), whole(&[NOTE.trim()]));
        assert_eq!(found_in(&[NOTE, short, "ADR needed: no"]), whole(&[NOTE.trim()]));
        let early = "## Spike findings\n### Question\nq\n### Answer\nMaybe.";
        assert_eq!(found_in(&[early, short]), whole(&[early]));
        assert_eq!(found_in(&[short, early]), whole(&[early]));
        let end = "### Recommendation\nWait.\n### Proposed issues\nNone.\nADR needed: no";
        assert_eq!(found_in(&[NOTE, early, end]), whole(&[early, end]));
    }

    #[test]
    fn bug_365_a_later_note_with_its_own_conclusion_replaces_the_first() {
        let whole = |texts: &[&str]| Some(Note::Whole(texts.join("\n\n")));
        let reversed = "## Spike findings\n### Answer\nNo, it breaks.\n### Recommendation\nDrop it.\nADR needed: no";
        assert_eq!(found_in(&[NOTE, reversed]), whole(&[reversed]));
        assert_eq!(found_in(&[NOTE, reversed, "Pushed."]), whole(&[reversed]));
        let (start, end) = reversed.split_at(reversed.find("### Recommendation").unwrap_or(0));
        assert_eq!(found_in(&[NOTE, start, end]), whole(&[start, end]));
        let no_proposals =
            "## Spike findings\n### Question\nq\n### Answer\nYes.\n### Recommendation\nGo.\nADR needed: yes";
        assert_eq!(found_in(&[no_proposals, reversed]), whole(&[reversed]));
    }

    #[test]
    fn bug_365_the_same_title_in_two_groups_is_filed_twice() {
        let filed = |list: &str| -> Vec<(String, String)> {
            proposed_issues(&format!("### Proposed issues\n{list}\nADR needed: no"))
                .into_iter()
                .map(|p| (p.title, p.group.unwrap_or_default()))
                .collect()
        };
        let want = [("Add tests", "iOS"), ("Add tests", "Web")].map(|(t, g)| (t.to_string(), g.to_string()));
        for list in [
            "**iOS**\n- Add tests :: for sync\n**Web**\n- Add tests :: for login",
            "- iOS\n  - Add tests :: for sync\n- Web\n  - Add tests :: for login",
            "#### iOS\n- Add tests\n\n#### Web\n- Add tests",
            "iOS:\n- Add tests :: s\nWeb:\n- Add tests :: s",
        ] {
            assert_eq!(filed(list), want, "{list}");
        }
        let both = "**iOS**\n- Tests\n  - Add :: s\n**Web**\n- Tests\n  - Add :: s";
        assert_eq!(filed(both).len(), 2);
    }

    #[test]
    fn bug_365_a_proposal_list_split_by_a_tool_call_is_joined_without_an_adr_line() {
        let whole = |texts: &[&str]| Some(Note::Whole(texts.join("\n\n")));
        let start = "## Spike findings\n### Answer\nYes.\n### Proposed issues\n- One :: s";
        let rest = "- Two :: s\n- Three :: s";
        assert_eq!(found_in(&[start, rest, "Pushed."]), whole(&[start, rest]));
        assert_eq!(titles(&[start, rest].join("\n\n")), ["One", "Two", "Three"]);
        let web = "**Web**\n- Four :: s";
        assert_eq!(
            found_in(&[start, "Looking.", rest, web]),
            whole(&[start, "Looking.", rest, web])
        );
        assert_eq!(
            found_in(&[start, rest, "ADR needed: no", rest]),
            whole(&[start, rest, "ADR needed: no"])
        );
        assert_eq!(found_in(&[start, "Done:\n- tests ok"]), whole(&[start]));
        assert_eq!(found_in(&[NOTE, rest]), whole(&[NOTE.trim()]));
    }

    #[test]
    fn bug_365_a_title_replaced_by_its_nested_items_is_named_in_their_issues() {
        let note =
            "### Proposed issues\n- Add retry to the client\n  - Handle errors :: as in the server\n  - log it\n\
- Other :: s";
        let bodies: Vec<(String, String)> = proposed_issues(note)
            .into_iter()
            .map(|p| (p.title.clone(), promoted_body(&p, "#1", "`b`", "staging")))
            .collect();
        let named = "Listed under \"Add retry to the client\" in the spike's findings.";
        let got: Vec<(&str, bool)> = bodies.iter().map(|(t, b)| (t.as_str(), b.contains(named))).collect();
        assert_eq!(got, [("Handle errors", true), ("log it", true), ("Other", false)]);
    }

    #[test]
    fn unread_output_is_not_reported_as_no_answer() {
        let note = fallback_findings("Can we?", "the lane disappeared", None);
        assert!(note.contains("### Answer\nUnknown"), "{note}");
        assert!(
            !note.contains("No answer reached") && !note.contains("Drop it"),
            "{note}"
        );
    }

    #[test]
    fn proposed_titles_name_a_repo_by_name_or_slug() {
        assert_eq!(named_repo("drover: health: add it"), Some(("drover", "health: add it")));
        assert_eq!(named_repo("`acme/app`: add it"), Some(("acme/app", "add it")));
        assert_eq!(named_repo("**drover:** add it"), Some(("drover", "add it")));
        assert_eq!(named_repo("health (Web, iOS): one line"), None);
        assert_eq!(named_repo("Add X parser"), None);
        assert_eq!(named_repo("drover:"), None);
    }

    #[test]
    fn proposed_issues_and_adr_flag_parse() {
        let got = proposed_issues(NOTE);
        let titles: Vec<&str> = got.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(titles, ["Add X parser", "Wire X into drive", "Document X"]);
        assert_eq!(got.first().map(|p| p.spec.as_str()), Some("parse X rows"));
        assert!(adr_needed(NOTE));
        assert!(!adr_needed("ADR needed: no"));
        assert!(adr_needed("**ADR needed:** yes"));
        let plan = promote_plan(NOTE, "Try X");
        assert_eq!(plan.len(), 4);
        assert_eq!(
            plan.first().map(|p| (p.proposed().title.as_str(), p.labels())),
            Some(("ADR: Try X", vec![ADR_LABEL.to_string()]))
        );
        assert_eq!(
            proposed_issues(&fallback_findings("q", "why", Some("out"))),
            Vec::<Proposed>::new()
        );
    }

    #[test]
    fn fallback_note_answers_every_section() {
        let note = fallback_findings("Can we?", "time box ran out", Some("last words"));
        for part in [
            FINDINGS_HEADING,
            "### Question\nCan we?",
            "### Answer\nNo answer reached in the time box.",
            "### Recommendation",
            "last words",
            "ADR needed: no",
        ] {
            assert!(note.contains(part), "missing {part:?} in {note}");
        }
    }
}
