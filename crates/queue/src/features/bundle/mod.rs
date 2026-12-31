use crate::db::StoreAccess;
use crate::drive::{DriveReport, LaneCtx, WorktreeManager};
use crate::flow::{FlowAction, IssueFacts};
use crate::host::RepoHost;
use crate::model::{HostIssue, HostPr, IssueStage, QueueEntry};
use crate::records::bundle::{busy, Member};
use crate::records::part::PrText;

use anyhow::{bail, Context, Result};
use serde_json::json;
use std::collections::BTreeSet;

const COMMENTED_EVENT: &str = "bundle-commented";

pub(crate) const LIST_HEADING: &str = "## Bundled issues";

pub fn hashes(issues: impl IntoIterator<Item = u64>) -> String {
    issues
        .into_iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn is_bundle_body(body: &str) -> bool {
    body.lines().any(|l| l.trim_end() == LIST_HEADING)
}

pub fn body(spec: &str, issues: &[HostIssue]) -> String {
    let mut out = format!("{}\n\n{LIST_HEADING}\n", spec.trim());
    for i in issues {
        out.push_str(&format!(
            "\n- #{n} {}\n\n<details><summary>#{n} as filed</summary>\n\n{}\n\n</details>\n",
            i.title,
            i.body.trim_end(),
            n = i.number,
        ));
    }
    out
}

fn ends_sentence(word: &str) -> bool {
    word.trim_end_matches(['*', '_', '`', '"', '\'', ')', ']'])
        .ends_with(['.', ';', '!', '?'])
}

fn is_closing(word: &str) -> bool {
    crate::records::pr_match::CLOSING_KEYWORDS
        .iter()
        .any(|k| word.eq_ignore_ascii_case(k))
}

fn issue_marks(word: &str) -> Vec<(&str, u64)> {
    let mut out = Vec::new();
    for (at, mark) in word.match_indices('#').chain(word.match_indices("/issues/")) {
        let (before, rest) = (word.get(..at).unwrap_or(""), word.get(at + mark.len()..).unwrap_or(""));
        let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let digits = rest.strip_suffix(after).unwrap_or("");
        let part_of_a_word = after.starts_with(|c: char| c.is_alphanumeric() || c == '_') || before.ends_with('&');
        if let Some(n) = digits.parse().ok().filter(|_| !part_of_a_word) {
            out.push((before, n));
        }
    }
    out.sort_by_key(|(before, _)| before.len());
    out
}

fn mark_closes(before: &str, closing: bool) -> bool {
    let lead = before.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if lead.is_empty() || lead.contains('/') || before.ends_with(|c: char| c.is_ascii_alphanumeric()) {
        return closing;
    }
    is_closing(lead)
}

fn mentions(body: &str) -> Vec<(u64, bool)> {
    let mut out: Vec<(u64, bool)> = Vec::new();
    for line in body.lines() {
        let (mut in_list, mut closing) = (false, false);
        for word in line.replace(',', " , ").split_whitespace() {
            let marks = issue_marks(word);
            if let Some((before, _)) = marks.first() {
                closing = mark_closes(before, closing);
                in_list = closing && marks.windows(2).all(|w| matches!(w, [(_, a), (_, b)] if a == b));
                for (_, n) in marks {
                    match out.iter_mut().find(|(seen, _)| *seen == n) {
                        Some((_, closes)) => *closes |= closing,
                        None => out.push((n, closing)),
                    }
                    closing = false;
                }
            } else {
                let token = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
                closing = if word == "," || token.eq_ignore_ascii_case("and") {
                    in_list
                } else {
                    is_closing(token)
                };
                in_list = closing;
            }
            if ends_sentence(word) {
                (in_list, closing) = (false, false);
            }
        }
    }
    out
}

fn stays_open(text: PrText<'_>, bundle: u64, issue: u64) -> bool {
    mentions(text.body).contains(&(issue, false))
        || crate::rethink::not_fixed(&[text.body]).contains(&issue)
        || text.does_part_of(bundle) && !text.closes(issue)
}

pub fn left_note(numbers: &[u64], why: &str) -> String {
    format!(
        "{} left this bundle ({why}). Its change must not ship here: take it out of this branch if it is there, and drop its `Fixes` line from the PR.",
        hashes(numbers.iter().copied())
    )
}

pub fn is_open(host: &dyn RepoHost, issue: u64) -> Result<bool> {
    Ok(host.get_issue(issue)?.state.eq_ignore_ascii_case("open"))
}

struct Landed<'a> {
    repo: &'a str,
    store: StoreAccess<'a>,
    host: &'a dyn RepoHost,
    bundle: u64,
    pr: u64,
    actor: &'a str,
}

impl Landed<'_> {
    fn close(&self, m: &Member) -> Result<String> {
        let (repo, n) = (self.repo, m.issue);
        let hi = self.host.get_issue(n)?;
        let open = hi.state.eq_ignore_ascii_case("open");
        if open {
            if !self.store.with(|s| s.has_event(repo, n, COMMENTED_EVENT))? {
                let text = format!("Fixed with bundle #{} by PR #{}.", self.bundle, self.pr);
                self.host.comment_issue(n, &text)?;
                let data = json!({"bundle": self.bundle, "pr": self.pr});
                self.store
                    .with(|s| s.append_event(repo, Some(n), COMMENTED_EVENT, self.actor, &data))?;
            }
            self.host.close_issue(n)?;
        }
        self.store
            .with(|s| s.bundle_close(repo, self.bundle, &hi, self.pr, open, self.actor))?;
        Ok(format!("{repo}#{n}: closed with bundle #{}", self.bundle))
    }

    fn leave_open(&self, m: &Member) -> Result<String> {
        let (repo, n) = (self.repo, m.issue);
        let why = format!("PR #{} merged without closing it", self.pr);
        let open = is_open(self.host, n)?;
        if !open && m.keep_open {
            self.store
                .with(|s| s.bundle_settle_closed(repo, self.bundle, &[n], &[], &why, self.actor))?;
            return Ok(format!("{repo}#{n}: already closed on the host, not queued again"));
        }
        if !open {
            open_again(self.host, n).with_context(|| format!("can't reopen it, though {why}"))?;
        }
        self.store
            .with(|s| s.bundle_return(repo, self.bundle, &[n], &why, self.actor))?;
        let text = format!("Bundle #{} is done, but {why}, so this issue stays open.", self.bundle);
        let told = self.host.comment_issue(n, &text);
        let note = told.err().map_or_else(String::new, |e| format!(" (no comment: {e:#})"));
        Ok(format!("{repo}#{n}: left open, {why}{note}"))
    }
}

pub(crate) fn on_merged(
    repo: &str,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    bundle: u64,
    pr: u64,
    actor: &str,
    report: &mut DriveReport,
) -> Result<()> {
    let members = store.with(|s| s.bundle_members(repo, bundle))?;
    if members.is_empty() {
        return Ok(());
    }
    let merged = match host.get_pr(pr) {
        Ok(found) => found,
        Err(e) => {
            report.actions.push(format!(
                "{repo}#{bundle}: can't read PR #{pr} to close the bundled issues, retrying next tick: {e:#}"
            ));
            return Ok(());
        }
    };
    let landed = Landed {
        repo,
        store,
        host,
        bundle,
        pr,
        actor,
    };
    for m in &members {
        let done = if stays_open(PrText::of(&merged), bundle, m.issue) {
            landed.leave_open(m)
        } else {
            landed.close(m)
        };
        report.actions.push(done.unwrap_or_else(|e| {
            format!(
                "{repo}#{}: settling it with bundle #{bundle} failed, retrying next tick: {e:#}",
                m.issue
            )
        }));
    }
    Ok(())
}

struct Ending<'a> {
    repo: &'a str,
    store: StoreAccess<'a>,
    host: &'a dyn RepoHost,
    bundle: u64,
    entry: Option<&'a QueueEntry>,
    actor: &'a str,
}

impl Ending<'_> {
    fn may_end(&self) -> bool {
        self.entry.is_none_or(|e| {
            let halted = matches!(e.stage, IssueStage::Parked | IssueStage::WaitingAsk);
            self.has_ended() || busy(e).is_none() && (halted || e.pr_number.is_none())
        })
    }

    fn has_ended(&self) -> bool {
        self.entry.is_some_and(|e| e.stage == IssueStage::Closed)
    }

    fn settle(&self, issues: &[u64], report: &mut DriveReport) -> Result<()> {
        let (repo, bundle) = (self.repo, self.bundle);
        if !self.has_ended() && is_open(self.host, bundle)? {
            return Ok(());
        }
        let prs = HostPrs::of(self.host, repo, bundle, self.entry)?;
        if let Some(pr) = prs.merged {
            if self.end()? {
                on_merged(repo, self.store, self.host, bundle, pr, self.actor, report)?;
            }
            return Ok(());
        }
        if let Some(pr) = prs.unfinished {
            if self.has_ended() {
                let why = format!("closed, but its PR #{pr} is still open: merge or close it, or undo the bundle");
                if self.store.with(|s| s.bundle_wait(repo, bundle, &why))? {
                    report.actions.push(format!("{repo}#{bundle}: {why}"));
                }
            }
            return Ok(());
        }
        if self.end()? {
            report.actions.push(self.unmerged(issues, &prs.open)?);
        }
        Ok(())
    }

    fn end(&self) -> Result<bool> {
        match self.entry {
            Some(seen) if !self.has_ended() => self.store.with(|s| s.bundle_end(seen, self.actor)),
            _ => Ok(true),
        }
    }

    fn unmerged(&self, issues: &[u64], open_prs: &[u64]) -> Result<String> {
        let (repo, bundle) = (self.repo, self.bundle);
        let (mut open, mut closed) = (Vec::new(), Vec::new());
        for n in issues {
            if is_open(self.host, *n)? {
                open.push(*n);
            } else {
                closed.push(*n);
            }
        }
        let why = "the bundle issue was closed without a merge";
        self.store.with(|s| {
            s.in_immediate_tx(|s| {
                s.bundle_settle_closed(repo, bundle, &closed, &open, why, self.actor)?;
                s.bundle_decline(repo, &open, open_prs)
            })
        })?;
        let mut said = format!(
            "{repo}: {} left bundle #{bundle}, {why}",
            hashes(issues.iter().copied())
        );
        if !closed.is_empty() {
            said.push_str(&format!(
                "; {} stay closed and are not queued",
                hashes(closed.iter().copied())
            ));
        }
        for n in closed {
            let text = format!(
                "Bundle #{bundle} was closed without a merge, so this issue is not built. To build it alone, reopen it and run `drover queue add {repo} {n}`."
            );
            if let Err(e) = self.host.comment_issue(n, &text) {
                said.push_str(&format!(" (no comment on #{n}: {e:#})"));
            }
        }
        Ok(said)
    }
}

pub(crate) fn settle(
    repo: &str,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    actor: &str,
    report: &mut DriveReport,
) -> Result<()> {
    let open = store.with(|s| s.bundles_open(repo))?;
    let bundles: BTreeSet<u64> = open.iter().map(|m| m.bundle).collect();
    for bundle in bundles {
        let entry = store.with(|s| s.queue_get(repo, bundle))?;
        if let Some(e) = entry.as_ref().filter(|e| e.stage == IssueStage::Merged) {
            if let Some(pr) = e.pr_number {
                on_merged(repo, store, host, bundle, pr, actor, report)?;
            }
            continue;
        }
        let ending = Ending {
            repo,
            store,
            host,
            bundle,
            entry: entry.as_ref(),
            actor,
        };
        if !ending.may_end() {
            continue;
        }
        let issues: Vec<u64> = open.iter().filter(|m| m.bundle == bundle).map(|m| m.issue).collect();
        if let Err(e) = ending.settle(&issues, report) {
            report.actions.push(format!(
                "{repo}#{bundle}: can't tell whether the bundle is closed or settle its issues, retrying next tick: {e:#}"
            ));
        }
    }
    Ok(())
}

pub(crate) fn hold_closed(
    ctx: &LaneCtx<'_>,
    host: &dyn RepoHost,
    bundle: u64,
    action: FlowAction,
) -> Result<FlowAction> {
    let starts = matches!(action, FlowAction::SpawnImpl | FlowAction::SpawnPreImpl { .. });
    if !starts || ctx.store.with(|s| s.bundle_members(ctx.repo_name, bundle))?.is_empty() {
        return Ok(action);
    }
    Ok(match is_open(host, bundle) {
        Ok(true) => action,
        Ok(false) => FlowAction::Wait {
            reason: "the bundle issue is closed on the host".into(),
        },
        Err(e) => FlowAction::Wait {
            reason: format!("can't tell whether the bundle issue is still open: {e:#}"),
        },
    })
}

pub(crate) fn limit_size(
    ctx: &LaneCtx<'_>,
    worktrees: &dyn WorktreeManager,
    facts: &IssueFacts,
    action: FlowAction,
) -> Result<FlowAction> {
    let max = ctx.cfg.bundle.bundle_max_lines;
    let (FlowAction::RunChecks { .. } | FlowAction::SpawnReview { .. }, Some(pr)) = (&action, &facts.pr) else {
        return Ok(action);
    };
    let (repo, bundle) = (ctx.repo_name, facts.entry.issue);
    if max == 0 {
        return Ok(action);
    }
    let members = ctx.store.with(|s| s.bundle_members(repo, bundle))?;
    if members.len() < 2 {
        return Ok(action);
    }
    match worktrees.changed_lines(repo, ctx.cfg, &pr.head_sha) {
        Ok(Some(lines)) if lines > max => {
            let reason = format!(
                "the bundle changes {lines} lines, over its limit of {max}: take the largest issue out with `drover triage unbundle {repo} {bundle} <issue> --why \"too large\"` and drop its change from this branch"
            );
            Ok(crate::flow::over_bundle_limit(facts, pr, lines, max, reason))
        }
        Ok(_) => Ok(action),
        Err(e) => Ok(FlowAction::Wait {
            reason: format!("can't measure the size of this bundle's change: {e:#}"),
        }),
    }
}

fn listed(members: &[Member]) -> String {
    members
        .iter()
        .map(|m| format!("- #{} {}\n", m.issue, m.title))
        .collect()
}

pub(crate) fn builder_note(ctx: &LaneCtx<'_>, entry: &QueueEntry) -> Result<String> {
    let (repo, bundle) = (ctx.repo_name, entry.issue);
    let members = ctx.store.with(|s| s.bundle_members(repo, bundle))?;
    if members.is_empty() {
        return Ok(String::new());
    }
    let size = match ctx.cfg.bundle.bundle_max_lines {
        0 => "Keep the change small.".to_string(),
        max => format!("Keep the whole change under {max} changed lines: a larger one is sent back."),
    };
    let gone = entry.workflow.still_holds();
    let left = gone.map_or_else(String::new, |t| format!("{}\n", left_note(&t.issues, &t.why)));
    Ok(format!(
        "\n## This issue is a bundle\nBuild every issue below on this one branch, as one PR:\n{}\
         In the PR body, write `Fixes #{bundle}` first, then one `Fixes #N` line for each issue you finished. Drover closes those when the PR merges. An issue the body names without `Fixes` stays open.\n\
         {size} If one issue turns out large or blocked, send it back to the queue alone with `drover triage unbundle {repo} {bundle} <issue> --why \"<reason>\"`, and leave its change and its `Fixes` line out.\n{left}",
        listed(&members)
    ))
}

pub(crate) fn reviewer_note(ctx: &LaneCtx<'_>, host: &dyn RepoHost, bundle: u64) -> Result<String> {
    let members = ctx.store.with(|s| s.bundle_members(ctx.repo_name, bundle))?;
    if members.is_empty() {
        return Ok(String::new());
    }
    let spec = host.get_issue(bundle).map_or_else(
        |_| format!("Drover could not load it. Read issue #{bundle} on the host before you judge."),
        |i| i.body,
    );
    Ok(format!(
        "\n## This PR is a bundle\nIt must finish each of these issues:\n{}\
         Judge every one as strictly as if it had its own PR. Fail the review if one is incomplete or untested, or if the PR changes something none of them asks for.\n\n### Bundle issue #{bundle}\n{spec}\n",
        listed(&members)
    ))
}

pub fn protects(members: &[Member], n: u64) -> Option<String> {
    if let Some(m) = members.iter().find(|m| m.issue == n) {
        return Some(format!("is in bundle #{}", m.bundle));
    }
    let of: Vec<u64> = members.iter().filter(|m| m.bundle == n).map(|m| m.issue).collect();
    (!of.is_empty()).then(|| format!("is a bundle of {}", hashes(of)))
}

pub fn open_again(host: &dyn RepoHost, issue: u64) -> Result<()> {
    host.reopen_issue(issue)?;
    if !is_open(host, issue)? {
        bail!("it is still closed");
    }
    Ok(())
}

pub struct HostPrs {
    merged: Option<u64>,
    pub open: Vec<u64>,
    pub unfinished: Option<u64>,
}

impl HostPrs {
    pub fn of(host: &dyn RepoHost, repo: &str, bundle: u64, entry: Option<&QueueEntry>) -> Result<Self> {
        Self::read(host, bundle, entry).with_context(|| format!("can't tell whether {repo}#{bundle} has a PR"))
    }

    fn read(host: &dyn RepoHost, bundle: u64, entry: Option<&QueueEntry>) -> Result<Self> {
        let tracked = entry.and_then(|e| e.pr_number);
        let own = entry.map_or_else(
            || format!("drover/issue-{bundle}"),
            crate::records::pr_match::default_impl_branch,
        );
        let belongs = |p: &HostPr| {
            Some(p.number) == tracked
                || p.issue == Some(bundle)
                || (p.same_repo && p.head_branch == own)
                || crate::records::pr_match::closing_issues(&p.body).contains(&bundle)
        };
        let is_merged = |p: &HostPr| p.state.eq_ignore_ascii_case("merged");
        let mut landed = tracked.map(|n| host.get_pr(n)).transpose()?.filter(is_merged);
        if landed.is_none() {
            landed = host.list_prs(false)?.into_iter().find(|p| is_merged(p) && belongs(p));
        }
        let open: Vec<u64> = host
            .list_open_prs()?
            .iter()
            .filter(|p| {
                belongs(p)
                    || entry
                        .is_some_and(|e| crate::records::pr_match::unrecorded_pr(e, std::slice::from_ref(*p)).is_some())
            })
            .map(|p| p.number)
            .collect();
        let declined = |n: &u64| entry.is_some_and(|e| e.workflow.declined_prs.contains(n));
        let unfinished = open.iter().copied().find(|n| !declined(n));
        Ok(Self {
            merged: landed.map(|p| p.number),
            open,
            unfinished,
        })
    }

    pub fn allow_leaving(&self, repo: &str, bundle: u64, undone: Option<&QueueEntry>) -> Result<()> {
        if let Some(n) = self.merged {
            bail!("PR #{n} of {repo}#{bundle} has merged, so nothing can leave the bundle now: once #{bundle} is closed on the host, drover closes its issues");
        }
        if let Some(why) = undone.and_then(|e| in_use(e, self)) {
            bail!("{repo}#{bundle} {why}");
        }
        Ok(())
    }

    pub fn left_open(&self, bundle: u64) -> impl Iterator<Item = String> + '_ {
        let line =
            move |n| format!("#{bundle}: its PR #{n} is still open on the host, and none of its issues will use it");
        self.open.iter().map(line)
    }
}

fn in_use(entry: &QueueEntry, prs: &HostPrs) -> Option<String> {
    let set_aside = matches!(entry.stage, IssueStage::Parked | IssueStage::Closed);
    busy(entry).or_else(|| {
        let pr = prs.unfinished.filter(|_| !set_aside)?;
        Some(format!(
            "has PR #{pr}, which is still open: close it on the host first, or park the bundle if the host can't close a PR"
        ))
    })
}
