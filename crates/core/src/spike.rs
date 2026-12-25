use crate::ask_images::{self, Collected};
use crate::db::Store;
use crate::drive::{close_issue_best_effort, owner_notes_section, DriveReport, LaneCtx, SpawnRequest, WorktreeManager};
use crate::git_push::{scan_and_push_branch, PrStep, PushOutcome};
use crate::host::RepoHost;
use crate::model::{IssueStage, LaneInfo, QueueEntry, SpikeState};
use anyhow::Result;
use serde_json::json;
use std::collections::{HashMap, HashSet};

pub(crate) use drover_laws::flow_guard::SPIKE_BRANCH_PREFIX;
pub(crate) const SPIKE_ROLE: &str = "spike";
pub(crate) const FINDINGS_HEADING: &str = "## Spike findings";
pub(crate) const MAX_PROMOTED_ISSUES: usize = 5;
pub(crate) const ADR_LABEL: &str = "architect";
const FINDINGS_MAX_CHARS: usize = 8000;
pub(crate) const FINDINGS_TAIL_LINES: usize = 400;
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
End with your findings note as your final message, in exactly this shape, then exit (drover posts it on the issue and \
asks the owner to promote or drop the spike):\n\n\
{FINDINGS_HEADING}\n\
### Question\n<the question, in one or two lines>\n\
### Answer\n<the short answer first, in one to three plain sentences: the ask shows it. Then what you found>\n\
### Recommendation\n<what to do next first: the ask shows it. Then why>\n\
### Prototype\n`{branch}` at <{last}>, and what it shows\n\
### Proposed issues\n- <issue title> :: <one-line spec>\n\
ADR needed: yes|no\n"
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

#[must_use]
pub(crate) fn extract_findings(out: &str) -> Option<String> {
    let at = out.rmatch_indices(FINDINGS_HEADING).map(|(i, _)| i).find(|&i| {
        out.get(..i)
            .is_some_and(|before| before.is_empty() || before.ends_with('\n'))
    })?;
    let note: String = out.get(at..)?.trim().chars().take(FINDINGS_MAX_CHARS).collect();
    (note.trim() != FINDINGS_HEADING).then_some(note)
}

#[must_use]
pub(crate) fn fallback_findings(question: &str, why: &str, last_output: &str) -> String {
    let q: String = question.trim().chars().take(1500).collect();
    let q = if q.is_empty() {
        "(the issue has no description)".to_string()
    } else {
        q
    };
    let tail = tail_chars(last_output, 1500);
    let tail = if tail.is_empty() {
        "(no output)".to_string()
    } else {
        tail
    };
    format!(
        "{FINDINGS_HEADING}\n\n_drover wrote this note: the spike lane ended without one ({why})._\n\n\
### Question\n{q}\n\n\
### Answer\nNo answer reached in the time box.\n\n\
### Recommendation\nDrop it, or queue a new spike with a narrower question.\n\n\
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Proposed {
    pub title: String,
    pub spec: String,
}

fn heading_text(line: &str) -> Option<String> {
    let t = line.trim();
    let is_heading = t.starts_with('#') || (t.starts_with("**") && t.ends_with("**") && t.len() > 4);
    is_heading.then(|| {
        t.trim_matches(|c| c == '#' || c == '*' || c == ' ')
            .trim_end_matches(':')
            .trim()
            .to_ascii_lowercase()
    })
}

const NOTE_SECTIONS: [&str; 6] = [
    "question",
    "answer",
    "recommendation",
    "prototype",
    "proposed issues",
    "last lane output",
];

fn section(note: &str, name: &str) -> Option<String> {
    let mut lines = note.lines().skip_while(|l| heading_text(l).as_deref() != Some(name));
    lines.next()?;
    let body: Vec<&str> = lines
        .take_while(|l| !heading_text(l).is_some_and(|h| NOTE_SECTIONS.contains(&h.as_str())))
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
    let mut parts = vec![format!("{}#{} spike finished{attached}.", entry.repo, entry.issue)];
    for (title, name, max) in [
        ("Answer", "answer", ASK_ANSWER_MAX_CHARS),
        ("Recommendation", "recommendation", ASK_RECOMMENDATION_MAX_CHARS),
    ] {
        if let Some(text) = section(note, name) {
            parts.push(format!("**{title}:** {}", excerpt(&text, max)));
        }
    }
    parts.push(match &entry.issue_url {
        Some(url) => format!("The full findings note is on the issue: {url}"),
        None => "The full findings note is on the issue.".into(),
    });
    parts.push(format!(
        "Promote it (file the proposed issues fresh) or drop it (delete `{}`)?",
        spike.branch
    ));
    parts.join("\n\n")
}

#[must_use]
pub(crate) fn proposed_issues(note: &str) -> Vec<Proposed> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in note.lines() {
        if let Some(h) = heading_text(line) {
            inside = h == "proposed issues";
            continue;
        }
        if !inside {
            continue;
        }
        let t = line.trim();
        if t.to_ascii_lowercase().starts_with("adr needed") {
            inside = false;
            continue;
        }
        let item = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).or_else(|| {
            let (n, rest) = t.split_once(". ")?;
            n.chars().all(|c| c.is_ascii_digit()).then_some(rest)
        });
        let Some(item) = item.map(str::trim).filter(|i| !i.is_empty()) else {
            continue;
        };
        let (title, spec) = item
            .split_once(" :: ")
            .or_else(|| item.split_once(" — "))
            .unwrap_or((item, ""));
        let title = title.trim().trim_matches('*').trim();
        if !title.is_empty() {
            out.push(Proposed {
                title: title.to_string(),
                spec: spec.trim().to_string(),
            });
        }
    }
    out
}

#[must_use]
pub(crate) fn adr_needed(note: &str) -> bool {
    note.lines().any(|l| {
        let l = l.trim().trim_matches('*').to_ascii_lowercase();
        l.strip_prefix("adr needed")
            .map(|rest| rest.trim_start_matches(|c: char| c == ':' || c == '*' || c.is_whitespace()))
            .is_some_and(|rest| rest.starts_with("yes"))
    })
}

#[must_use]
pub(crate) fn promote_plan(note: &str, spike_title: &str) -> Vec<(Proposed, Vec<String>)> {
    let adr = adr_needed(note).then(|| {
        (
            Proposed {
                title: format!("ADR: {spike_title}"),
                spec: "Write the ADR the spike's findings call for, and get it approved before implementation.".into(),
            },
            vec![ADR_LABEL.to_string()],
        )
    });
    adr.into_iter()
        .chain(proposed_issues(note).into_iter().map(|p| (p, Vec::new())))
        .collect()
}

#[must_use]
pub(crate) fn promoted_body(
    spec: &str,
    spike_issue: u64,
    branch: &str,
    head: Option<&str>,
    integration: &str,
) -> String {
    let at = head.map_or_default(|h| format!(" (at `{h}`)"));
    let spec = if spec.trim().is_empty() {
        "See the spike's findings note."
    } else {
        spec.trim()
    };
    format!(
        "{spec}\n\nSeeded by spike #{spike_issue}. The prototype branch `{branch}`{at} is for reference only: start \
fresh from `{integration}`; the spike's code is never merged."
    )
}

fn promoted_comment(filed: &[u64], rest: &[(Proposed, Vec<String>)], branch: &str) -> String {
    let mut comment = String::from("**Spike promoted.**");
    if filed.is_empty() {
        comment.push_str(" The findings proposed no issues, so none were filed.");
    } else {
        let refs: Vec<String> = filed.iter().map(|n| format!("#{n}")).collect();
        comment.push_str(&format!(
            " Filed fresh, not queued (queue the ones you want): {}.",
            refs.join(", ")
        ));
    }
    if !rest.is_empty() {
        comment.push_str(&format!("\n\nNot filed (only the first {MAX_PROMOTED_ISSUES} are):"));
        for (p, _) in rest {
            let spec = if p.spec.is_empty() {
                String::new()
            } else {
                format!(" :: {}", p.spec)
            };
            comment.push_str(&format!("\n- {}{spec}", p.title));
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

    pub(crate) fn finish(
        &self,
        entry: &mut QueueEntry,
        out: Option<&str>,
        why: &str,
        report: &mut DriveReport,
    ) -> Result<()> {
        let Some(branch) = entry.workflow.spike.as_ref().map(|s| s.branch.clone()) else {
            return Ok(());
        };
        let (repo, cfg) = (self.lane.repo_name, self.lane.cfg);
        let problem = self.push_prototype(entry.issue, &branch);
        let head = self.worktrees.remote_head(repo, cfg, &branch).ok().flatten();
        let (note, by) = if let Some(note) = out.and_then(extract_findings) {
            (note, "lane")
        } else {
            let question = self.host.get_issue(entry.issue).map_or_default(|i| i.body);
            (fallback_findings(&question, why, out.unwrap_or("")), "drover")
        };
        let note = format!(
            "{note}\n\n{}",
            prototype_line(&cfg.web_base(), &branch, head.as_deref())
        );
        let Collected { images, left_out } = self.keep_images(entry.issue)?;
        let note = if left_out.is_empty() {
            note
        } else {
            format!(
                "{note}\n\n**Images not attached to the ask (too large or unreadable):** `{}`",
                left_out.join("`, `")
            )
        };
        let note = match problem {
            Some(problem) => format!(
                "{note}

{problem}"
            ),
            None => note,
        };
        let posted = self.host.comment_issue(entry.issue, &note);
        if let Some(sp) = entry.workflow.spike.as_mut() {
            sp.findings = Some(note);
            sp.head.clone_from(&head);
            sp.images = images.into_iter().map(|i| i.name).collect();
        }
        entry.yield_to_claim();
        entry.lane = None;
        entry.waiting = None;
        self.save(entry)?;
        self.event(
            entry.issue,
            "spike-findings",
            &json!({"head": head, "written_by": by, "why": (by == "drover").then_some(why),
                    "comment_error": posted.as_ref().err().map(|e| format!("{e:#}"))}),
        )?;
        report.actions.push(match posted {
            Ok(()) => format!("{repo}#{}: spike findings posted (written by {by})", entry.issue),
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
                let out = lanes.read_lane(&lane_name, FINDINGS_TAIL_LINES).map(|o| cfg.scrub(&o));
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
                self.finish(
                    entry,
                    out.ok().as_deref(),
                    "the time box and its grace period ran out",
                    report,
                )?;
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
        let cut = plan.len().min(MAX_PROMOTED_ISSUES);
        let (to_file, rest) = plan.split_at(cut);
        for (proposed, labels) in to_file.iter().skip(spike.filed.len()) {
            let body = promoted_body(
                &proposed.spec,
                entry.issue,
                &spike.branch,
                spike.head.as_deref(),
                &cfg.integration,
            );
            match self.host.create_issue(&proposed.title, &body, labels) {
                Ok(issue) => {
                    if let Some(sp) = entry.workflow.spike.as_mut() {
                        sp.filed.push(issue.number);
                    }
                    self.save(entry)?;
                }
                Err(e) => {
                    entry.waiting = Some(format!(
                        "promote: filing `{}` failed, retrying next tick: {e:#}",
                        proposed.title
                    ));
                    self.save(entry)?;
                    report
                        .actions
                        .push(format!("{repo}#{}: spike promote paused: {e:#}", entry.issue));
                    return Ok(());
                }
            }
        }
        let filed = entry.workflow.spike.as_ref().map_or_default(|s| s.filed.clone());
        let comment = promoted_comment(&filed, rest, &spike.branch);
        drop(self.host.comment_issue(entry.issue, &comment));
        self.close(entry, "spike promoted", report)?;
        let not_filed: Vec<&str> = rest.iter().map(|(p, _)| p.title.as_str()).collect();
        self.event(
            entry.issue,
            "spike-promoted",
            &json!({"filed": filed, "not_filed": not_filed, "branch": spike.branch}),
        )?;
        report.actions.push(format!(
            "{repo}#{}: spike promoted, filed {} issue(s)",
            entry.issue,
            filed.len()
        ));
        Ok(())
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
            plan.first().map(|(p, l)| (p.title.as_str(), l.as_slice())),
            Some(("ADR: Try X", &[ADR_LABEL.to_string()][..]))
        );
        assert_eq!(
            proposed_issues(&fallback_findings("q", "why", "out")),
            Vec::<Proposed>::new()
        );
    }

    #[test]
    fn fallback_note_answers_every_section() {
        let note = fallback_findings("Can we?", "time box ran out", "last words");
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
