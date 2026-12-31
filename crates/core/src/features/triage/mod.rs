pub mod bundling;
mod digest;

use crate::host::{civil_date, days_from_civil, RepoHost};
use crate::model::{claim_wait_reason, AskRecord, HostIssue, HostPr, LaneInfo, QueueEntry};
use crate::records::bundle::Member;
use crate::records::pr_match::match_pr_for_issue;
use crate::rethink::{digest_line, digest_title};
use crate::service::DroverService;
use anyhow::{anyhow, bail, ensure, Result};
use digest::{find_digest, other_digests, stray_text, too_long_for_a_line};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

pub(crate) const KEEP_LABEL: &str = "keep";
/// Default age, in days, past which `age` drops a digest line.
pub const MAX_AGE_DAYS: u64 = 30;
pub(crate) const PROMOTE_CAP: usize = 2;
pub(crate) const PROMOTE_TAGS: [&str; 7] = [
    "safety",
    "robustness",
    "correctness",
    "bug",
    "security",
    "reliability",
    "crash",
];
const DROPPED_PREFIX: &str = "Dropped: ";

/// Why an issue is closed by `drover triage close`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CloseWhy {
    Done,
    Duplicate,
    Superseded,
}

impl CloseWhy {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Duplicate => "duplicate",
            Self::Superseded => "superseded",
        }
    }
}

/// What one triage verb did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageReport {
    pub verb: String,
    pub repo: String,
    /// One line per change made.
    pub changed: Vec<String>,
    /// Issues left alone, each with why.
    pub left: Vec<String>,
    /// What undoes it, for a verb that can be undone in one step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<String>,
}

pub(crate) struct Live<'a> {
    pub(crate) integration: &'a str,
    pub(crate) lanes: &'a [LaneInfo],
    pub(crate) entries: &'a [QueueEntry],
    pub(crate) open_prs: &'a [HostPr],
    pub(crate) open_asks: &'a [AskRecord],
    pub(crate) bundled: &'a [Member],
    pub(crate) now: i64,
}

pub(crate) struct LiveFacts {
    integration: String,
    pub(crate) lanes: Vec<LaneInfo>,
    pub(crate) entries: Vec<QueueEntry>,
    open_prs: Vec<HostPr>,
    open_asks: Vec<AskRecord>,
    bundled: Vec<Member>,
}

impl LiveFacts {
    pub(crate) fn live(&self) -> Live<'_> {
        Live {
            integration: &self.integration,
            lanes: &self.lanes,
            entries: &self.entries,
            open_prs: &self.open_prs,
            open_asks: &self.open_asks,
            bundled: &self.bundled,
            now: crate::db::Store::now_ts(),
        }
    }
}

pub(crate) fn protection(issue: &HostIssue, live: &Live<'_>) -> Option<String> {
    let n = issue.number;
    if issue.labels.iter().any(|l| l.eq_ignore_ascii_case(KEEP_LABEL)) {
        return Some(format!("carries the `{KEEP_LABEL}` label"));
    }
    let queued_lane = live
        .entries
        .iter()
        .find(|e| e.issue == n)
        .and_then(|e| e.lane.as_deref());
    if let Some(lane) = live
        .lanes
        .iter()
        .find(|l| l.is_live() && (l.issue == Some(n) || queued_lane == Some(l.name.as_str())))
    {
        return Some(format!("has a live lane (`{}`)", lane.name));
    }
    let queued_pr = live.entries.iter().find(|e| e.issue == n).and_then(|e| e.pr_number);
    if let Some(pr) = live
        .open_prs
        .iter()
        .find(|p| queued_pr == Some(p.number))
        .cloned()
        .or_else(|| match_pr_for_issue(n, live.integration, live.open_prs))
    {
        return Some(format!("has open PR #{}", pr.number));
    }
    if let Some(ask) = live.open_asks.iter().find(|a| a.issue == Some(n)) {
        return Some(format!("waits on open ask {}", ask.id));
    }
    if let Some(entry) = live.entries.iter().find(|e| e.issue == n && e.is_claimed_at(live.now)) {
        let by = entry.claimed_by.as_deref().unwrap_or("external");
        return Some(format!(
            "is {}",
            claim_wait_reason(by, entry.claimed_until.unwrap_or(live.now))
        ));
    }
    crate::bundle::protects(live.bundled, n)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Evidence {
    Ref(u64),
    Url(String),
    Sha(String),
}

pub(crate) fn parse_evidence(raw: &str, why: CloseWhy) -> Result<Evidence> {
    let raw = raw.trim();
    if let Some(n) = raw.strip_prefix('#') {
        return n
            .parse::<u64>()
            .map(Evidence::Ref)
            .map_err(|_| anyhow!("evidence `{raw}`: `#N` needs an issue or PR number"));
    }
    if raw.starts_with("https://") && raw.len() > "https://".len() && !raw.contains(char::is_whitespace) {
        return Ok(Evidence::Url(raw.to_string()));
    }
    if (7..=40).contains(&raw.len()) && raw.chars().all(|c| c.is_ascii_hexdigit()) {
        if why != CloseWhy::Done {
            bail!("evidence `{raw}`: a commit sha proves only `--why done`; give `#N` or a URL");
        }
        return Ok(Evidence::Sha(raw.to_ascii_lowercase()));
    }
    bail!("evidence `{raw}` must be `#N`, an https URL, or (for done) a commit sha")
}

impl Evidence {
    fn render(&self, web_base: &str) -> String {
        match self {
            Self::Ref(n) => format!("#{n}"),
            Self::Url(u) => u.clone(),
            Self::Sha(s) => format!("{web_base}/commit/{s}"),
        }
    }
}

pub(crate) fn fold_body(body: &str, spec: &str, day: &str) -> String {
    format!(
        "## Spec (current)\n{}\n\n<details><summary>Earlier text, folded by triage {day}</summary>\n\n{}\n</details>\n",
        spec.trim(),
        body.trim()
    )
}

pub(crate) fn amendment_count(body: &str) -> usize {
    let lines: Vec<&str> = body.lines().collect();
    let live = crate::amend::outside_details(&lines);
    let mut inside = false;
    let mut n = 0;
    for (line, live) in lines.iter().zip(live) {
        if !live {
            inside = false;
        } else if line.trim() == crate::amend::AMENDMENTS_HEADING {
            inside = true;
        } else if line.starts_with("## ") {
            inside = false;
        } else if inside && line.trim_start().starts_with("- ") {
            n += 1;
        }
    }
    n
}

fn find_line(lines: &[&str], needle: &str) -> Result<usize> {
    let needle = needle.trim();
    if needle.is_empty() {
        bail!("give the digest line's text (or a unique part of it)");
    }
    let hits: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| digest_line(l).is_some_and(|t| t.contains(needle)))
        .map(|(i, _)| i)
        .collect();
    match hits.as_slice() {
        [one] => Ok(*one),
        [] => bail!("no open digest line contains `{needle}`"),
        _ => bail!(
            "{} open digest lines contain `{needle}`: give more of the line",
            hits.len()
        ),
    }
}

pub(crate) fn dedupe_body(body: &str, keep: &str, dup: &str) -> Result<(String, String)> {
    let lines: Vec<&str> = body.lines().collect();
    let k = find_line(&lines, keep)?;
    let d = find_line(&lines, dup)?;
    if k == d {
        bail!("`--line` and `--dup` name the same digest line");
    }
    let gone = lines.get(d).map_or_else(String::new, |l| l.trim().to_string());
    let kept: Vec<&str> = lines
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != d)
        .map(|(_, l)| *l)
        .collect();
    Ok((format!("{}\n", kept.join("\n")), gone))
}

fn line_date(line: &str) -> Option<i64> {
    let (_, tail) = line.trim_end().rsplit_once(", ")?;
    let mut parts = tail.splitn(3, '-').map(str::parse::<i64>);
    let (y, m, d) = (parts.next()?.ok()?, parts.next()?.ok()?, parts.next()?.ok()?);
    (tail.len() == 10).then_some(())?;
    days_from_civil(y, m, d).map(|days| days * 86_400)
}

pub(crate) fn age_body(body: &str, max_days: u64, now: i64) -> (String, Vec<String>) {
    let cutoff = now.saturating_sub(i64::try_from(max_days.saturating_mul(86_400)).unwrap_or(i64::MAX));
    let mut kept: Vec<String> = Vec::new();
    let mut dropped: Vec<String> = Vec::new();
    let mut prior: u64 = 0;
    for line in body.lines() {
        if let Some(n) = line.trim().strip_prefix(DROPPED_PREFIX) {
            prior = n.trim().parse().unwrap_or(0);
            continue;
        }
        if digest_line(line).is_some() && line_date(line).is_some_and(|ts| ts < cutoff) {
            dropped.push(line.trim().to_string());
        } else {
            kept.push(line.to_string());
        }
    }
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }
    let total = prior.saturating_add(u64::try_from(dropped.len()).unwrap_or(0));
    if total > 0 {
        kept.push(String::new());
        kept.push(format!("{DROPPED_PREFIX}{total}"));
    }
    (format!("{}\n", kept.join("\n")), dropped)
}

fn line_tag(text: &str) -> Option<String> {
    let rest = text.trim().strip_prefix('[')?;
    let (tag, _) = rest.split_once(']')?;
    Some(tag.trim().to_ascii_lowercase())
}

fn promoted_title(text: &str) -> String {
    let no_tag = text
        .trim()
        .strip_prefix('[')
        .and_then(|r| r.split_once(']'))
        .map_or(text.trim(), |(_, r)| r.trim());
    let no_date = match no_tag.rsplit_once(", ") {
        Some((head, _)) if line_date(no_tag).is_some() => head,
        _ => no_tag,
    };
    no_date.chars().take(120).collect()
}

fn tick_line(body: &str, idx: usize, note: &str) -> String {
    let lines: Vec<String> = body
        .lines()
        .enumerate()
        .map(|(i, l)| match digest_line(l) {
            Some(text) if i == idx => format!("- [x] {text} ({note})"),
            _ => l.to_string(),
        })
        .collect();
    format!("{}\n", lines.join("\n"))
}

fn on_integration(work_dir: &Path, repo: &str, integration: &str, sha: &str) -> Result<bool> {
    let bare = work_dir.join(repo).join("repo.git");
    if !bare.exists() {
        bail!("no clone of `{repo}` at {} to check the sha against", bare.display());
    }
    drop(
        Command::new("git")
            .arg("-C")
            .arg(&bare)
            .args([
                "fetch",
                "--quiet",
                "--prune",
                "origin",
                "+refs/heads/*:refs/remotes/origin/*",
            ])
            .output(),
    );
    let out = Command::new("git")
        .arg("-C")
        .arg(&bare)
        .args(["merge-base", "--is-ancestor", sha, &format!("origin/{integration}")])
        .output()?;
    Ok(out.status.success())
}

impl DroverService {
    pub(crate) fn triage_live_facts(&self, repo: &str, host: &dyn RepoHost) -> Result<LiveFacts> {
        let lanes = self
            .lane_runner()
            .list_lanes(Some(repo))
            .map_err(|e| anyhow!("can't list lanes, so triage can't tell which issues are live: {e:#}"))?;
        let prs = host.list_prs(true)?;
        let (entries, asks, bundled) = self.with_store(|s| {
            Ok((
                s.queue_list(Some(repo), false)?,
                s.list_asks(Some(repo), true)?,
                s.bundles_open(repo)?,
            ))
        })?;
        Ok(LiveFacts {
            integration: self.read_cfg()?.repo(repo)?.integration.clone(),
            lanes,
            entries,
            open_prs: prs,
            open_asks: asks,
            bundled,
        })
    }

    fn unprotected(&self, repo: &str, issue: u64) -> Result<(std::sync::Arc<dyn RepoHost>, HostIssue)> {
        let host = self.host(repo)?;
        let hi = self.verified_issue(repo, issue)?;
        let facts = self.triage_live_facts(repo, host.as_ref())?;
        let live = facts.live();
        if let Some(why) = protection(&hi, &live) {
            bail!("{repo}#{issue} {why}: triage never touches it");
        }
        Ok((host, hi))
    }

    fn triage_event(
        &self,
        repo: &str,
        issue: Option<u64>,
        kind: &str,
        actor: &str,
        data: &serde_json::Value,
    ) -> Result<()> {
        self.append_event(repo, issue, kind, actor, data)
    }

    /// `drover triage close`: close an issue as done, a duplicate or superseded, citing `evidence`.
    pub fn triage_close(
        &self,
        repo: &str,
        issue: u64,
        why: CloseWhy,
        evidence: &str,
        actor: &str,
    ) -> Result<TriageReport> {
        let cfg_all = self.read_cfg()?;
        let rcfg = cfg_all.repo(repo)?;
        let ev = parse_evidence(evidence, why)?;
        if let Evidence::Sha(sha) = &ev {
            if !on_integration(&cfg_all.work_dir, repo, &rcfg.integration, sha)? {
                bail!(
                    "{sha} is not on `origin/{}`: it can't prove {repo}#{issue} done",
                    rcfg.integration
                );
            }
        }
        let (host, hi) = self.unprotected(repo, issue)?;
        if !hi.state.eq_ignore_ascii_case("open") {
            bail!("{repo}#{issue} is already {}: nothing to close", hi.state);
        }
        if let Evidence::Ref(n) = ev {
            if n == issue {
                bail!("evidence `#{n}` is {repo}#{issue} itself: cite the issue, PR or commit that proves it");
            }
            if host.get_issue(n).is_err() && host.get_pr(n).is_err() {
                bail!("evidence `#{n}`: {repo} has no issue or PR #{n}");
            }
        }
        let cite = ev.render(&rcfg.web_base());
        self.with_store(|s| s.may_leave_queue(repo, issue))?;
        host.close_issue(issue)?;
        let note = host.comment_issue(
            issue,
            &format!(
                "triage: {}: {cite}\n\nUndo: reopen this issue and `drover queue add {repo} {issue}`.",
                why.as_str()
            ),
        );
        let dequeued = self.with_store(|s| s.queue_remove(repo, issue, actor))?;
        self.triage_event(
            repo,
            Some(issue),
            "triage-closed",
            actor,
            &serde_json::json!({"why": why.as_str(), "evidence": cite, "dequeued": dequeued}),
        )?;
        let mut changed = vec![format!("#{issue}: closed ({}: {cite})", why.as_str())];
        if let Err(e) = note {
            changed.push(format!(
                "#{issue}: closed, but the triage note didn't post ({e:#}); cite: {cite}"
            ));
        }
        Ok(TriageReport {
            verb: "close".into(),
            repo: repo.into(),
            changed,
            left: vec![],
            undo: None,
        })
    }

    /// `drover triage fold`: make `spec` the issue's current spec, folding the old body (and its amendments).
    pub fn triage_fold(&self, repo: &str, issue: u64, spec: &str, actor: &str) -> Result<TriageReport> {
        ensure!(!spec.trim().is_empty(), "the folded spec is empty");
        self.read_cfg()?.repo(repo)?.refuse_typed_names([("spec", spec)])?;
        let (host, hi) = self.unprotected(repo, issue)?;
        let amendments = amendment_count(&hi.body);
        if amendments == 0 {
            bail!("{repo}#{issue} has no `## Amendments` to fold");
        }
        host.edit_issue_body(
            issue,
            &fold_body(&hi.body, spec, &civil_date(crate::db::Store::now_ts())),
        )?;
        self.with_store(|s| {
            if let Some(mut entry) = s.queue_get(repo, issue)? {
                if entry
                    .workflow
                    .notes
                    .remove(crate::model::notes::OWNER_NOTES_KEY)
                    .is_some()
                {
                    entry.updated_at = crate::db::Store::now_ts();
                    s.queue_save_drive(&entry)?;
                }
            }
            Ok(())
        })?;
        self.triage_event(
            repo,
            Some(issue),
            "triage-folded",
            actor,
            &serde_json::json!({"amendments": amendments}),
        )?;
        Ok(TriageReport {
            verb: "fold".into(),
            repo: repo.into(),
            changed: vec![format!("#{issue}: folded {amendments} amendment(s) into the spec")],
            left: vec![],
            undo: None,
        })
    }

    /// `drover triage label`: add labels to an issue.
    pub fn triage_label(&self, repo: &str, issue: u64, labels: &[String], actor: &str) -> Result<TriageReport> {
        let labels: Vec<String> = labels
            .iter()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if labels.is_empty() {
            bail!("give at least one label");
        }
        let (host, _) = self.unprotected(repo, issue)?;
        host.add_labels(issue, &labels)?;
        self.triage_event(
            repo,
            Some(issue),
            "triage-labeled",
            actor,
            &serde_json::json!({"labels": labels}),
        )?;
        Ok(TriageReport {
            verb: "label".into(),
            repo: repo.into(),
            changed: vec![format!("#{issue}: labelled {}", labels.join(", "))],
            left: vec![],
            undo: None,
        })
    }

    fn digest(&self, repo: &str) -> Result<(std::sync::Arc<dyn RepoHost>, HostIssue)> {
        let _ = self.read_cfg()?.repo(repo)?;
        let host = self.host(repo)?;
        let digest = find_digest(&host.list_all_open_issues()?, repo)?
            .ok_or_else(|| anyhow!("`{repo}` has no open `{}` issue", digest_title(repo)))?;
        Ok((host, digest))
    }

    /// `drover triage dedupe`: drop digest line `dup`, a duplicate of line `keep`.
    pub fn triage_dedupe(&self, repo: &str, keep: &str, dup: &str, actor: &str) -> Result<TriageReport> {
        let (host, digest) = self.digest(repo)?;
        let (body, gone) = dedupe_body(&digest.body, keep, dup)?;
        host.edit_issue_body(digest.number, &body)?;
        self.triage_event(
            repo,
            Some(digest.number),
            "triage-deduped",
            actor,
            &serde_json::json!({"dropped": gone}),
        )?;
        Ok(TriageReport {
            verb: "dedupe".into(),
            repo: repo.into(),
            changed: vec![format!("#{}: dropped duplicate `{gone}`", digest.number)],
            left: vec![],
            undo: None,
        })
    }

    /// `drover triage age`: drop digest lines dated more than `max_days` ago.
    pub fn triage_age(&self, repo: &str, max_days: u64, actor: &str) -> Result<TriageReport> {
        let (host, digest) = self.digest(repo)?;
        let (body, dropped) = age_body(&digest.body, max_days, crate::db::Store::now_ts());
        if !dropped.is_empty() {
            host.edit_issue_body(digest.number, &body)?;
            self.triage_event(
                repo,
                Some(digest.number),
                "triage-aged",
                actor,
                &serde_json::json!({"dropped": dropped.len(), "max_days": max_days}),
            )?;
        }
        Ok(TriageReport {
            verb: "age".into(),
            repo: repo.into(),
            changed: dropped
                .iter()
                .map(|l| format!("#{}: dropped `{l}`", digest.number))
                .collect(),
            left: vec![],
            undo: None,
        })
    }

    fn promoted_issue(
        &self,
        repo: &str,
        host: &dyn RepoHost,
        digest: u64,
        text: &str,
        actor: &str,
    ) -> Result<HostIssue> {
        let promoted = self.with_store(|s| s.events_of_kinds(repo, &["triage-promoted"]))?;
        let earlier = promoted
            .iter()
            .rev()
            .filter(|e| {
                e.data.get("digest").and_then(serde_json::Value::as_u64) == Some(digest)
                    && e.data.get("line").and_then(serde_json::Value::as_str) == Some(text)
            })
            .find_map(|e| e.issue)
            .map(|n| host.get_issue(n))
            .transpose()?;
        if let Some(issue) = earlier {
            return Ok(issue);
        }
        let today = civil_date(crate::db::Store::now_ts());
        let promoted_today = promoted.iter().filter(|e| civil_date(e.ts) == today).count();
        if promoted_today >= PROMOTE_CAP {
            bail!("`{repo}` already promoted {promoted_today} follow-up(s) today (cap {PROMOTE_CAP})");
        }
        let issue = host.create_issue(
            &promoted_title(text),
            &format!("Promoted from the follow-ups digest #{digest}:\n\n> {text}"),
            &[],
        )?;
        self.triage_event(
            repo,
            Some(issue.number),
            "triage-promoted",
            actor,
            &serde_json::json!({"digest": digest, "line": text}),
        )?;
        Ok(issue)
    }

    fn gather_one(
        &self,
        repo: &str,
        host: &dyn RepoHost,
        digest: &mut HostIssue,
        stray: &HostIssue,
        today: &str,
        actor: &str,
    ) -> Result<()> {
        self.with_store(|s| s.may_leave_queue(repo, stray.number))?;
        let text = stray_text(&stray.title).unwrap_or(&stray.title);
        let from = format!("(from #{}), ", stray.number);
        if !digest.body.lines().any(|l| l.contains(&from)) {
            let body = format!("{}\n- [ ] {text} {from}{today}\n", digest.body.trim_end());
            host.edit_issue_body(digest.number, &body)?;
            digest.body = body;
        }
        let gathered = format!("Gathered into the follow-ups digest #{}.", digest.number);
        host.comment_issue(stray.number, &gathered)?;
        host.close_issue(stray.number)?;
        self.with_store(|s| s.queue_remove(repo, stray.number, actor))?;
        self.triage_event(
            repo,
            Some(stray.number),
            "follow-up-folded",
            actor,
            &serde_json::json!({"digest": digest.number}),
        )
    }

    /// `drover triage promote`: file a bug-tagged digest line as its own issue, tick it, and queue the issue.
    pub fn triage_promote(&self, repo: &str, line: &str, actor: &str) -> Result<TriageReport> {
        let (host, digest) = self.digest(repo)?;
        let lines: Vec<&str> = digest.body.lines().collect();
        let idx = find_line(&lines, line)?;
        let text = lines
            .get(idx)
            .and_then(|l| digest_line(l))
            .unwrap_or_default()
            .to_string();
        let tag = line_tag(&text).unwrap_or_default();
        if !PROMOTE_TAGS.contains(&tag.as_str()) {
            bail!(
                "`{text}` is not tagged as a bug ([{}]): only those are promoted",
                PROMOTE_TAGS.join("], [")
            );
        }
        let issue = self.promoted_issue(repo, host.as_ref(), digest.number, &text, actor)?;
        let open = issue.state.eq_ignore_ascii_case("open");
        if open {
            self.with_store(|s| s.queue_add(repo, issue.number, Some(&issue.title), Some(&issue.url), actor))?;
        }
        host.edit_issue_body(
            digest.number,
            &tick_line(&digest.body, idx, &format!("promoted: #{}", issue.number)),
        )?;
        let changed = if open {
            self.kick(Some(repo), "follow-up promoted");
            format!("#{}: filed and queued from digest #{}", issue.number, digest.number)
        } else {
            format!(
                "#{}: already filed from digest #{} and now {}; line ticked, not queued",
                issue.number, digest.number, issue.state
            )
        };
        Ok(TriageReport {
            verb: "promote".into(),
            repo: repo.into(),
            changed: vec![changed],
            left: vec![],
            undo: None,
        })
    }

    /// `drover triage gather`: fold every open `follow-up: …` issue into the digest (made if missing) as a dated line, closing it. Protected issues, long ones and digests under another name are listed and left alone.
    pub fn triage_gather(&self, repo: &str, actor: &str) -> Result<TriageReport> {
        let _ = self.read_cfg()?.repo(repo)?;
        let host = self.host(repo)?;
        let open = host.list_all_open_issues()?;
        let strays: Vec<&HostIssue> = open.iter().filter(|i| stray_text(&i.title).is_some()).collect();
        let mut report = TriageReport {
            verb: "gather".into(),
            repo: repo.into(),
            left: other_digests(&open, repo)
                .iter()
                .map(|i| format!("#{}: `{}` is a digest under another name", i.number, i.title))
                .collect(),
            ..TriageReport::default()
        };
        if strays.is_empty() {
            return Ok(report);
        }
        let facts = self.triage_live_facts(repo, host.as_ref())?;
        let live = facts.live();
        let mut todo = Vec::new();
        for stray in strays {
            match protection(stray, &live).or_else(|| too_long_for_a_line(stray)) {
                Some(why) => report.left.push(format!("#{}: it {why}", stray.number)),
                None => todo.push(stray),
            }
        }
        if todo.is_empty() {
            return Ok(report);
        }
        let mut digest = match find_digest(&open, repo)? {
            Some(d) => d,
            None => host.create_issue(
                &digest_title(repo),
                &format!("Follow-ups for `{repo}`, one per line. `drover triage` dedupes, ages and promotes them.\n"),
                &[],
            )?,
        };
        let today = civil_date(crate::db::Store::now_ts());
        for stray in todo {
            if let Err(e) = self.gather_one(repo, host.as_ref(), &mut digest, stray, &today, actor) {
                let done = if report.changed.is_empty() {
                    "nothing yet".to_string()
                } else {
                    report.changed.join("; ")
                };
                return Err(e.context(format!("gathering #{} stopped; done before it: {done}", stray.number)));
            }
            report
                .changed
                .push(format!("#{}: gathered into digest #{}", stray.number, digest.number));
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        age_body, amendment_count, dedupe_body, fold_body, parse_evidence, promoted_title, tick_line, CloseWhy,
        Evidence,
    };
    use crate::host::days_from_civil;

    #[test]
    fn evidence_is_a_ref_a_url_or_a_done_sha() {
        assert!(matches!(
            parse_evidence("#12", CloseWhy::Duplicate),
            Ok(Evidence::Ref(12))
        ));
        assert!(matches!(
            parse_evidence("https://x/1", CloseWhy::Superseded),
            Ok(Evidence::Url(_))
        ));
        assert!(matches!(parse_evidence("ABCDEF1", CloseWhy::Done), Ok(Evidence::Sha(s)) if s == "abcdef1"));
        assert!(parse_evidence("abcdef1", CloseWhy::Duplicate).is_err());
        assert!(parse_evidence("because", CloseWhy::Done).is_err());
        assert!(parse_evidence("#x", CloseWhy::Done).is_err());
    }

    #[test]
    fn fold_keeps_the_old_text_and_counts_amendments() {
        let body = "Old spec\n\n## Amendments\n- **Amendment (2026-12-19)**: a\n- **Amendment (2026-12-20)**: b\n";
        assert_eq!(amendment_count(body), 2);
        assert_eq!(amendment_count("no section\n- not counted"), 0);
        let folded = fold_body(body, "New spec", "2026-12-21");
        assert!(folded
            .starts_with("## Spec (current)\nNew spec\n\n<details><summary>Earlier text, folded by triage 2026-12-21"));
        assert!(folded.contains("Old spec") && folded.ends_with("</details>\n"));
    }

    #[test]
    fn dedupe_drops_only_the_duplicate_line() -> anyhow::Result<()> {
        let body = "Intro\n- [ ] cache misses on restart, 2026-12-01\n- [ ] restart misses cache, 2026-12-02\n- [x] done one\n";
        let (out, gone) = dedupe_body(body, "cache misses", "restart misses")?;
        assert_eq!(
            out,
            "Intro\n- [ ] cache misses on restart, 2026-12-01\n- [x] done one\n"
        );
        assert_eq!(gone, "- [ ] restart misses cache, 2026-12-02");
        assert!(
            dedupe_body(body, "cache", "cache misses").is_err(),
            "ambiguous `cache` matches two lines"
        );
        assert!(dedupe_body(body, "cache misses", "cache misses").is_err());
        assert!(
            dedupe_body(body, "cache misses", "done one").is_err(),
            "a ticked line is not open"
        );
        Ok(())
    }

    #[test]
    fn age_drops_old_dated_lines_and_counts_them() {
        let now = days_from_civil(2026, 12, 19).map_or(0, |d| d * 86_400);
        let body = "Intro\n- [ ] old one, 2026-10-01\n- [ ] fresh, 2026-12-10\n- [ ] undated\n\nDropped: 3\n";
        let (out, dropped) = age_body(body, 30, now);
        assert_eq!(dropped, vec!["- [ ] old one, 2026-10-01".to_string()]);
        assert_eq!(out, "Intro\n- [ ] fresh, 2026-12-10\n- [ ] undated\n\nDropped: 4\n");
        let (same, none) = age_body("- [ ] fresh, 2026-12-10\n", 30, now);
        assert_eq!(none, Vec::<String>::new());
        assert_eq!(same, "- [ ] fresh, 2026-12-10\n");
    }

    #[test]
    fn promote_titles_and_ticks() {
        assert_eq!(
            promoted_title("[bug] cache misses on restart, 2026-12-01"),
            "cache misses on restart"
        );
        assert_eq!(promoted_title("plain"), "plain");
        let body = "- [ ] [bug] a, 2026-12-01\n- [ ] b\n";
        assert_eq!(
            tick_line(body, 0, "promoted: #9"),
            "- [x] [bug] a, 2026-12-01 (promoted: #9)\n- [ ] b\n"
        );
    }

    #[test]
    fn a_quoted_details_tag_in_an_amendment_is_text() {
        use crate::amend::{amend_body, amendment_line};
        let first = amendment_line("2026-12-19", "handle the <details> element");
        let body = amend_body("Problem", &first, false);
        let second = amendment_line("2026-12-20", "and `</details>` too");
        let body = amend_body(&body, &second, false);
        let third = amendment_line("2026-12-21", "done");
        let body = amend_body(&body, &third, false);
        assert_eq!(body.matches(crate::amend::AMENDMENTS_HEADING).count(), 1, "{body}");
        assert_eq!(amendment_count(&body), 3, "{body}");
        let folded = fold_body(&body, "Spec", "2026-12-22");
        assert_eq!(amendment_count(&folded), 0, "{folded}");
        let again = amend_body(&folded, &amendment_line("2026-12-23", "after the fold"), false);
        assert_eq!(amendment_count(&again), 1, "{again}");
    }

    #[test]
    fn amend_body_ignores_a_section_folded_into_details() {
        use crate::amend::amend_body;
        let folded = fold_body("Spec\n\n## Amendments\n- old one\n", "New spec", "2026-12-19");
        let out = amend_body(&folded, "- new", false);
        assert!(
            out.starts_with(&folded.trim_end().to_string()),
            "folded text is untouched: {out}"
        );
        assert!(
            out.ends_with("</details>\n\n## Amendments\n- new\n"),
            "new live section after it: {out}"
        );
        assert_eq!(amendment_count(&folded), 0, "folded amendments are not counted");
        assert_eq!(amendment_count(&out), 1);
    }
}
