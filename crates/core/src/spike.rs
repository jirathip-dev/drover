//! Spike lanes (drover#2, `docs/architecture/spike-lane.md`).
//!
//! A spike is throwaway, time-boxed research: `queue add <repo> N --spike` runs one lane on `wip/spike-<slug>` with
//! no gates, review, CI, PR or merge. It always ends with a `## Spike findings` note on the issue (drover writes one
//! when the lane did not) and one promote-or-drop ask. Promote files the proposed issues fresh; drop deletes the
//! branch. The spike's code is never merged.
//!
//! This module holds the text and parsing rules; drive runs the lane (`drive.rs`).

use crate::db::Store;
use crate::drive::{close_issue_best_effort, owner_notes_section, DriveReport, LaneCtx, SpawnRequest, WorktreeManager};
use crate::host::RepoHost;
use crate::model::{IssueStage, LaneInfo, QueueEntry};
use anyhow::Result;
use serde_json::json;
use std::collections::{HashMap, HashSet};

/// Prefix of every spike branch; [`crate::flow::decide`] refuses to merge a PR whose head starts with it.
pub(crate) use drover_laws::flow_guard::SPIKE_BRANCH_PREFIX;
/// The lane role (and lane-name suffix) of a spike lane.
pub(crate) const SPIKE_ROLE: &str = "spike";
/// The heading that opens a findings note.
pub(crate) const FINDINGS_HEADING: &str = "## Spike findings";
/// Promote files at most this many proposed issues; the rest are listed in the note (owner amendment 2026-12-03).
pub(crate) const MAX_PROMOTED_ISSUES: usize = 5;
/// The label of the ADR issue a promote files when the findings say an ADR is needed.
pub(crate) const ADR_LABEL: &str = "architect";
/// Longest findings note kept and posted, in characters.
const FINDINGS_MAX_CHARS: usize = 8000;
/// Lines of a spike lane's output read for its findings note.
pub(crate) const FINDINGS_TAIL_LINES: usize = 400;
/// Longest slug part of a spike branch name.
const SLUG_MAX_CHARS: usize = 40;

/// `wip/spike-<issue>-<slug of title>`: the issue number keeps it unique, the slug keeps it readable.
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

/// Human form of a time box: `2h`, `90m`, `45s`.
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
    let t = raw.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(n) = t.strip_suffix('h') {
        (n, 3600)
    } else if let Some(n) = t.strip_suffix('m') {
        (n, 60)
    } else if let Some(n) = t.strip_suffix('s') {
        (n, 1)
    } else {
        (t.as_str(), 1)
    };
    let n: u64 = num
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("time box `{raw}` must be seconds or a number with s, m or h (e.g. 2h)"))?;
    let secs = n
        .checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("time box `{raw}` is too long"))?;
    if secs == 0 {
        anyhow::bail!("time box `{raw}` must be longer than zero");
    }
    Ok(secs)
}

/// The spike lane's prompt.
#[must_use]
pub(crate) fn prompt(
    entry: &QueueEntry,
    title: &str,
    body: &str,
    branch: &str,
    timebox_secs: u64,
    sections: &str,
) -> String {
    let (repo, issue, tb) = (&entry.repo, entry.issue, format_secs(timebox_secs));
    format!(
        "Run a time-boxed spike for {repo}#{issue} ({title}). A spike is throwaway research: its deliverable is an \
answer to the question in the issue, never merged code.\n\n\
Question (issue description):\n{body}\n{sections}\n\
Rules:\n\
- Time box: {tb}. drover tells you when it is up; then wrap up at once.\n\
- Work on branch `{branch}` only. Commit and `git push -u origin {branch}` any prototype code that helps answer the \
question. Never push another branch, never open a PR, never merge.\n\
- No gates, review or CI are needed. The hard rules still apply: no main or production, no secrets, no containers.\n\n\
End with your findings note as your final message, in exactly this shape, then exit (drover posts it on the issue and \
asks the owner to promote or drop the spike):\n\n\
{FINDINGS_HEADING}\n\
### Question\n<the question, in one or two lines>\n\
### Answer\n<what you found>\n\
### Recommendation\n<what to do next, and why>\n\
### Prototype\n`{branch}` at <last pushed sha>, and what it shows\n\
### Proposed issues\n- <issue title> :: <one-line spec>\n\
ADR needed: yes|no\n"
    )
}

/// The prompt sent to a spike lane whose time box is up.
#[must_use]
pub(crate) fn wrapup_text(branch: &str) -> String {
    format!(
        "Time is up for this spike. Push what you have to `{branch}` now, then write the `{FINDINGS_HEADING}` note \
as your final message and stop."
    )
}

/// The findings note in a lane's output: from the last `## Spike findings` heading to the end, capped.
#[must_use]
pub(crate) fn extract_findings(out: &str) -> Option<String> {
    let at = out.rmatch_indices(FINDINGS_HEADING).map(|(i, _)| i).find(|&i| {
        out.get(..i)
            .is_some_and(|before| before.is_empty() || before.ends_with('\n'))
    })?;
    let note: String = out.get(at..)?.trim().chars().take(FINDINGS_MAX_CHARS).collect();
    (note.trim() != FINDINGS_HEADING).then_some(note)
}

/// The note drover writes when a spike lane ended without one. It still answers every section.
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

/// The drover-written prototype line appended to every findings note: the branch at its final sha.
#[must_use]
pub(crate) fn prototype_line(web_base: &str, branch: &str, head: Option<&str>) -> String {
    match head {
        Some(sha) => format!(
            "**Prototype (drover):** `{branch}` at `{sha}` ({web_base}/commit/{sha}), for reference only: it is never merged."
        ),
        None => format!("**Prototype (drover):** `{branch}` has no pushed commits."),
    }
}

/// One issue a findings note proposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Proposed {
    pub title: String,
    pub spec: String,
}

/// A heading line's text, lowercased, without `#`, `*` and a trailing `:`.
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

/// The bullets under the note's `Proposed issues` heading: `- title :: spec` (or `title — spec`).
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

/// Whether the note says `ADR needed: yes`.
#[must_use]
pub(crate) fn adr_needed(note: &str) -> bool {
    note.lines().any(|l| {
        let l = l.trim().trim_matches('*').to_ascii_lowercase();
        l.strip_prefix("adr needed")
            .map(|rest| rest.trim_start_matches(|c: char| c == ':' || c == '*' || c.is_whitespace()))
            .is_some_and(|rest| rest.starts_with("yes"))
    })
}

/// What a promote files, in order: the ADR issue first when one is needed, then the proposed issues.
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

/// The body of an issue a promote files: its spec and where it came from. It starts fresh.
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

/// The comment a promote leaves on the spike issue: what it filed, what it listed but did not file, and the branch.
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

/// Keep the last `max` characters of `text`, trimmed.
fn tail_chars(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    let skip = trimmed.chars().count().saturating_sub(max);
    trimmed.chars().skip(skip).collect()
}

// ---- Drive steps ----------------------------------------------------------------------------------------------

/// What every spike step in a drive tick shares.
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

    /// Spawn `entry`'s spike lane on its `wip/spike-*` branch and start its time box. Returns whether the lane
    /// was claimed, spawned, and committed.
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
            prompt: prompt(entry, &title, &body, &spike.branch, spike.timebox_secs, &sections),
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

    /// The spike lane is over: post its findings note on the issue, or one drover writes when it left none.
    /// The note is always kept, so the next decision opens the promote-or-drop ask.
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
        let posted = self.host.comment_issue(entry.issue, &note);
        if let Some(sp) = entry.workflow.spike.as_mut() {
            sp.findings = Some(note);
            sp.head.clone_from(&head);
        }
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

    /// Enforce each live spike lane's time box: at its end send one wrap-up prompt; after the grace period close
    /// the lane and write the note from what it left.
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
                let sent = lanes.send_lane(&lane_name, &wrapup_text(&spike.branch));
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

    /// Promote: file the first [`MAX_PROMOTED_ISSUES`] proposed issues fresh (never queued), list the rest, and close
    /// the spike. A failed filing waits for the next tick; issues already filed are never filed twice.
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

    /// Close the spike issue on the host and end its queue entry as `closed`, with `why` as its last word.
    fn close(&self, entry: &mut QueueEntry, why: &str, report: &mut DriveReport) -> Result<()> {
        close_issue_best_effort(self.host, self.lane.store, self.actor, entry, report)?;
        entry.stage = IssueStage::Closed;
        entry.waiting = Some(why.into());
        entry.lane = None;
        self.save(entry)
    }

    /// Drop: delete the spike branch and close the spike. A failed delete waits for the next tick.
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
        // A heading quoted mid-line is not a note.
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
