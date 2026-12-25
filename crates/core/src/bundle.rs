use crate::config::RepoConfig;
use crate::db::{Store, StoreAccess, TakeOut};
use crate::drive::{DriveReport, LaneCtx, WorktreeManager};
use crate::flow::{FlowAction, IssueFacts, PreImplStage};
use crate::host::RepoHost;
use crate::model::{BundleLink, HostIssue, HostPr, IssueStage, LaneInfo, QueueEntry};
use crate::service::DroverService;
use crate::triage::{protection, LiveFacts, TriageReport};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;

pub(crate) const FILED_EVENT: &str = "triage-bundle";
pub(crate) const IN_EVENT: &str = "bundled";
pub(crate) const RETURNED_EVENT: &str = "bundle-returned";
pub(crate) const CLOSED_EVENT: &str = "bundle-closed";
const COMMENTED_EVENT: &str = "bundle-commented";
const TRIAGE_JOB: &str = "triage";
const LIST_HEADING: &str = "## Bundled issues";
const TAKEN_OUT_HEADING: &str = "## Taken out";
const MAX: usize = 6;
const AUTO_MAX: usize = 5;
const SPECIAL_TITLES: [&str; 4] = ["rethink:", "follow-ups:", "hotspots:", "setup:"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Member {
    pub(crate) bundle: u64,
    pub(crate) issue: u64,
    pub(crate) title: String,
    pub(crate) keep_open: bool,
    pub(crate) entry: Option<QueueEntry>,
    pub(crate) waiters: Vec<u64>,
}

/// What `drover triage bundle` was asked to file.
#[derive(Debug, Clone, Copy)]
pub struct BundleAsk<'a> {
    pub repo: &'a str,
    pub issues: &'a [u64],
    pub title: &'a str,
    pub spec: &'a str,
    pub keep_open: bool,
    /// The Drover lane that asks, if any. Only the repo's own triage job may bundle, and only with `auto_bundle` on.
    pub lane: Option<&'a str>,
}

pub(crate) fn hashes(issues: impl IntoIterator<Item = u64>) -> String {
    issues
        .into_iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn is_triage_job(name: &str, kind: &str) -> bool {
    name.eq_ignore_ascii_case(TRIAGE_JOB) || kind.eq_ignore_ascii_case(TRIAGE_JOB)
}

fn is_triage_lane(repo: &str, cfg: &RepoConfig, lane: &str) -> bool {
    lane == crate::ops::job_lane_name(repo, TRIAGE_JOB)
        || cfg
            .job
            .iter()
            .any(|(name, job)| is_triage_job(name, &job.kind) && lane == crate::ops::job_lane_name(repo, name))
}

pub(crate) fn is_bundle_body(body: &str) -> bool {
    body.lines().any(|l| l.trim_end() == LIST_HEADING)
}

pub(crate) fn started(entry: &QueueEntry) -> Option<String> {
    let wf = &entry.workflow;
    if entry.stage != IssueStage::Queued {
        return Some(format!("is already at `{}`", entry.stage.as_str()));
    }
    if let Some(pr) = entry.pr_number {
        return Some(format!("has PR #{pr}"));
    }
    if let Some(lane) = &entry.lane {
        return Some(format!("has lane `{lane}`"));
    }
    if entry.has_claim() {
        let by = entry.claimed_by.as_deref().unwrap_or("an outside agent");
        return Some(format!("is claimed by {by}"));
    }
    if wf.spike.is_some() {
        return Some("is queued as a spike".into());
    }
    if let Some(stage) = wf.done.first() {
        return Some(format!("already has a finished {stage} stage"));
    }
    let tried = entry.round > 0
        || !entry.failed_heads.is_empty()
        || wf.impl_attempts > 0
        || wf.impl_branch.is_some()
        || !wf.declined_prs.is_empty();
    tried.then(|| "was started before".into())
}

fn blockers(queue: &[QueueEntry], issue: u64) -> &[u64] {
    let entry = queue.iter().find(|e| e.issue == issue);
    entry.map_or(&[][..], |e| e.blocked_by.as_slice())
}

fn waited_on(queue: &[QueueEntry], from: &[u64]) -> BTreeSet<u64> {
    let mut todo = from.to_vec();
    let mut seen = BTreeSet::new();
    while let Some(n) = todo.pop() {
        todo.extend(blockers(queue, n).iter().filter(|b| seen.insert(**b)));
    }
    seen
}

pub(crate) fn waits_on_itself(queue: &[QueueEntry], bundled: &[u64]) -> Option<u64> {
    let comes_back = |n: &u64| !bundled.contains(n) && blockers(queue, *n).iter().any(|b| bundled.contains(b));
    waited_on(queue, bundled).into_iter().find(comes_back)
}

pub(crate) fn waits_through(queue: &[QueueEntry], issue: u64, bundles: &BTreeSet<u64>) -> Option<u64> {
    waited_on(queue, &[issue])
        .into_iter()
        .find(|b| bundles.contains(b) && waited_on(queue, &[*b]).contains(&issue))
}

fn words(text: &str) -> String {
    let spaced: String = text
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect();
    format!(" {} ", spaced.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn needs_own_run(hi: &HostIssue, cfg: &RepoConfig) -> Option<String> {
    for stage in PreImplStage::ALL {
        let name = stage.as_str();
        let own = [name.to_string()];
        let wanted = cfg.role_labels.get(name).map_or(&own[..], Vec::as_slice);
        let all = cfg.role_enabled(name) && wanted.iter().any(|w| w == "*");
        let marked = |l: &String| l.eq_ignore_ascii_case(name) || wanted.iter().any(|w| l.eq_ignore_ascii_case(w));
        if all || hi.labels.iter().any(marked) {
            return Some(format!("needs {name} work first"));
        }
    }
    if is_bundle_body(&hi.body) {
        return Some("is a bundle itself".into());
    }
    let title = hi.title.to_ascii_lowercase();
    if let Some(prefix) = SPECIAL_TITLES.iter().find(|p| title.starts_with(**p)) {
        return Some(format!("is a `{prefix}` issue drover runs its own way"));
    }
    if hi.labels.iter().any(|l| l.eq_ignore_ascii_case("ratchet")) {
        return Some("is a ratchet job's issue".into());
    }
    let title = words(&hi.title);
    let never = cfg.bundle.bundle_never.iter().filter(|w| !w.trim().is_empty());
    never
        .into_iter()
        .find(|w| title.contains(&words(w)) || hi.labels.iter().any(|l| words(l).contains(&words(w))))
        .map(|w| format!("matches `{w}` in `bundle_never`: it needs its own review or step"))
}

fn finished_waiting(entries: &[QueueEntry], lanes: &[LaneInfo]) -> usize {
    let live = |e: &QueueEntry| {
        e.lane
            .as_ref()
            .is_some_and(|name| lanes.iter().any(|l| l.is_live() && &l.name == name))
    };
    entries
        .iter()
        .filter(|e| e.pr_number.is_some() && !e.pr_draft && !live(e))
        .filter(|e| {
            !e.stage.is_terminal()
                && !matches!(
                    e.stage,
                    IssueStage::Parked | IssueStage::WaitingAsk | IssueStage::ReadyToMerge
                )
        })
        .count()
}

fn body(spec: &str, issues: &[HostIssue]) -> String {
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

fn labels(issues: &[HostIssue]) -> Vec<String> {
    let all: BTreeSet<&String> = issues.iter().flat_map(|i| i.labels.iter()).collect();
    all.into_iter().cloned().collect()
}

fn ends_sentence(word: &str) -> bool {
    word.trim_end_matches(['*', '_', '`', '"', '\'', ')', ']'])
        .ends_with(['.', ';', '!', '?'])
}

fn is_closing(word: &str) -> bool {
    crate::drive::CLOSING_KEYWORDS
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

fn stays_open(pr_body: &str, issue: u64) -> bool {
    mentions(pr_body).contains(&(issue, false)) || crate::rethink::not_fixed(&[pr_body]).contains(&issue)
}

struct Checked {
    issues: Vec<HostIssue>,
    keep_open: bool,
}

fn is_automatic(ask: &BundleAsk<'_>, cfg: &RepoConfig) -> Result<bool> {
    let repo = ask.repo;
    match ask.lane {
        None => Ok(false),
        Some(lane) if !is_triage_lane(repo, cfg, lane) => {
            bail!("lane `{lane}` may not bundle issues: only the scheduled triage job of `{repo}` or a person does")
        }
        Some(_) if !cfg.bundle.auto_bundle => {
            bail!("`{repo}` has `auto_bundle` off: the triage job may not bundle its issues")
        }
        Some(_) => Ok(true),
    }
}

fn asked_issues(ask: &BundleAsk<'_>, max: usize) -> Result<Vec<u64>> {
    if ask.title.trim().is_empty() || ask.spec.trim().is_empty() {
        bail!("--title and --spec describe the bundle: neither may be empty");
    }
    let mut numbers: Vec<u64> = Vec::new();
    for n in ask.issues {
        if !numbers.contains(n) {
            numbers.push(*n);
        }
    }
    if numbers.len() < 2 || numbers.len() > max {
        bail!("a bundle takes 2 to {max} different open issues, got {}", numbers.len());
    }
    Ok(numbers)
}

fn tell_bundled(host: &dyn RepoHost, bundle: u64, n: u64, keep_open: bool) -> Result<()> {
    if keep_open {
        return host.comment_issue(
            n,
            &format!("Bundled into #{bundle}. This issue closes when that one's PR merges."),
        );
    }
    host.close_issue(n)?;
    host.comment_issue(n, &format!("triage: superseded: #{bundle}, which bundles it."))
}

fn not_formed(host: &dyn RepoHost, bundle: u64, why: anyhow::Error) -> anyhow::Error {
    let left = match host.close_issue(bundle) {
        Ok(()) => format!("closed the unused bundle issue #{bundle}"),
        Err(close) => format!("close the unused bundle issue #{bundle} by hand ({close:#})"),
    };
    why.context(format!("nothing was bundled, {left}"))
}

fn may_change(
    repo: &str,
    bundle: u64,
    members: &[Member],
    entry: Option<&QueueEntry>,
    lane: Option<&str>,
) -> Result<()> {
    if members.is_empty() {
        bail!("{repo}#{bundle} is not a bundle with issues left in it");
    }
    if entry.is_some_and(|e| e.stage == IssueStage::Merged) {
        bail!("{repo}#{bundle} has merged: drover is closing its issues");
    }
    let building = entry.and_then(|e| e.lane.as_deref());
    if let Some(lane) = lane.filter(|l| building != Some(*l)) {
        bail!("lane `{lane}` does not build {repo}#{bundle}: only its own lane or a person changes the bundle");
    }
    Ok(())
}

pub(crate) fn left_note(numbers: &[u64], why: &str) -> String {
    format!(
        "{} left this bundle ({why}). Its change must not ship here: take it out of this branch if it is there, and drop its `Fixes` line from the PR.",
        hashes(numbers.iter().copied())
    )
}

fn split_members(
    repo: &str,
    bundle: u64,
    members: Vec<Member>,
    issues: &[u64],
    by_lane: bool,
) -> Result<(Vec<Member>, Vec<Member>)> {
    if let Some(n) = issues.iter().find(|n| !members.iter().any(|m| m.issue == **n)) {
        bail!("{repo}#{n} is not in bundle #{bundle}");
    }
    let (leaving, rest): (Vec<Member>, Vec<Member>) = members
        .into_iter()
        .partition(|m| issues.is_empty() || issues.contains(&m.issue));
    if by_lane && rest.is_empty() {
        bail!("a lane can't empty its own bundle: leave at least one issue in it, or ask the owner");
    }
    for m in &rest {
        let after = m.entry.as_ref().map_or(&[][..], |e| e.blocked_by.as_slice());
        if let Some(b) = after.iter().find(|b| leaving.iter().any(|l| l.issue == **b)) {
            bail!("{repo}#{} waits on #{b}: take both out together", m.issue);
        }
    }
    Ok((leaving, rest))
}

fn unbundled(repo: &str, leaving: &[Member], returned: &[u64], why: &str) -> TriageReport {
    let changed = leaving.iter().filter(|m| returned.contains(&m.issue)).map(|m| {
        if m.entry.is_some() {
            format!("#{}: back in the queue alone ({why})", m.issue)
        } else {
            format!("#{}: out of the bundle, not queued, as before ({why})", m.issue)
        }
    });
    TriageReport {
        verb: "unbundle".into(),
        repo: repo.into(),
        changed: changed.collect(),
        ..TriageReport::default()
    }
}

impl DroverService {
    fn check_bundle(&self, ask: &BundleAsk<'_>) -> Result<Checked> {
        let repo = ask.repo;
        let cfg_all = self.read_cfg()?;
        let cfg = cfg_all.repo(repo)?;
        let automatic = is_automatic(ask, cfg)?;
        let numbers = asked_issues(ask, if automatic { AUTO_MAX } else { MAX })?;
        let host = self.host(repo)?;
        let facts = self.triage_live_facts(repo, host.as_ref())?;
        let limit = cfg.bundle.bundle_max_waiting;
        let waiting = finished_waiting(&facts.entries, &facts.lanes);
        if limit > 0 && waiting >= limit {
            bail!(
                "{waiting} finished PR(s) of `{repo}` already wait for a check or review (`bundle_max_waiting` is {limit}): no new bundle until they are through"
            );
        }
        let issues = numbers
            .into_iter()
            .map(|n| self.check_member(repo, cfg, n, &facts, automatic))
            .collect::<Result<_>>()?;
        Ok(Checked {
            issues,
            keep_open: ask.keep_open || automatic,
        })
    }

    fn check_member(
        &self,
        repo: &str,
        cfg: &RepoConfig,
        n: u64,
        facts: &LiveFacts,
        automatic: bool,
    ) -> Result<HostIssue> {
        let hi = self.verified_issue(repo, n)?;
        if !hi.state.eq_ignore_ascii_case("open") {
            bail!("{repo}#{n} is {}: a bundle takes open issues", hi.state);
        }
        if let Some(why) = protection(&hi, &facts.live()) {
            bail!("{repo}#{n} {why}: triage never touches it");
        }
        if let Some(why) = needs_own_run(&hi, cfg) {
            bail!("{repo}#{n} {why}, so it can't share a bundle");
        }
        let entry = self.with_store(|s| s.queue_get(repo, n))?;
        if let Some(why) = entry.as_ref().and_then(started) {
            bail!("{repo}#{n} {why}: a bundle takes issues nobody has started");
        }
        if let Some(why) = entry.as_ref().and_then(|e| rethink_child(e, &facts.entries)) {
            bail!("{repo}#{n} {why}");
        }
        if self.with_store(|s| ratchet_idea(s, repo, n))? {
            bail!("{repo}#{n} is a ratchet job's idea, so it can't share a bundle");
        }
        if automatic {
            self.check_untouched(repo, cfg, n, entry.is_some())?;
        }
        Ok(hi)
    }

    fn check_untouched(&self, repo: &str, cfg: &RepoConfig, n: u64, queued: bool) -> Result<()> {
        if !queued {
            bail!("{repo}#{n} is not queued: the triage job bundles only queued issues, so it never starts work nobody approved");
        }
        if self.with_store(|s| s.bundled_before(repo, n))? {
            bail!("{repo}#{n} was in a bundle before: it is built alone now");
        }
        for branch in [format!("drover/issue-{n}"), format!("issue-{n}")] {
            let head = self
                .worktree_manager()
                .remote_head(repo, cfg, &branch)
                .with_context(|| format!("can't tell whether {repo}#{n} has a branch with earlier work"))?;
            if head.is_some() {
                bail!("{repo}#{n} has branch `{branch}`, which may hold earlier work");
            }
        }
        Ok(())
    }

    /// `drover triage bundle`: file one issue for 2 to 6 small open ones, so they are built, checked, reviewed and merged once.
    pub fn triage_bundle(&self, ask: &BundleAsk<'_>, actor: &str) -> Result<TriageReport> {
        let repo = ask.repo;
        let checked = self.check_bundle(ask)?;
        let numbers: Vec<u64> = checked.issues.iter().map(|i| i.number).collect();
        let host = self.host(repo)?;
        let mut filed = host.create_issue(
            ask.title.trim(),
            &body(ask.spec, &checked.issues),
            &labels(&checked.issues),
        )?;
        filed.labels = labels(&checked.issues);
        let bundle = filed.number;
        let undo = format!("drover triage unbundle {repo} {bundle}");
        let formed = self.with_store(|s| {
            s.bundle_form(&crate::db::NewBundle {
                repo,
                filed: &filed,
                issues: &checked.issues,
                keep_open: checked.keep_open,
                undo: &undo,
                actor,
            })
        });
        let queued = formed.map_err(|e| not_formed(host.as_ref(), bundle, e))?;
        let mut report = TriageReport {
            verb: "bundle".into(),
            repo: repo.into(),
            changed: vec![format!(
                "#{bundle}: bundles {}: {}",
                hashes(numbers.iter().copied()),
                ask.title.trim()
            )],
            left: vec![],
            undo: Some(undo),
        };
        if queued.is_empty() {
            report.changed.push(format!(
                "#{bundle}: not queued, because none of its issues was; `drover queue add {repo} {bundle}` starts it"
            ));
        }
        for n in numbers {
            if let Err(e) = tell_bundled(host.as_ref(), bundle, n, checked.keep_open) {
                report.left.push(format!(
                    "#{n}: it is in the bundle, but the host refused an update: {e:#}"
                ));
            }
        }
        self.kick(Some(repo), "issues bundled");
        Ok(report)
    }

    /// `drover triage unbundle`: take `issues` out of a bundle and put each back in the queue alone, or undo the whole bundle when none is named.
    pub fn triage_unbundle(
        &self,
        repo: &str,
        bundle: u64,
        issues: &[u64],
        why: Option<&str>,
        lane: Option<&str>,
        actor: &str,
    ) -> Result<TriageReport> {
        let _ = self.read_cfg()?.repo(repo)?;
        let (members, entry) =
            self.with_store(|s| Ok((s.bundle_members(repo, bundle)?, s.queue_get(repo, bundle)?)))?;
        may_change(repo, bundle, &members, entry.as_ref(), lane)?;
        let (leaving, rest) = split_members(repo, bundle, members, issues, lane.is_some())?;
        let host = self.host(repo)?;
        let why = why
            .map(str::trim)
            .filter(|w| !w.is_empty())
            .unwrap_or("taken out of the bundle");
        let numbers: Vec<u64> = leaving.iter().map(|m| m.issue).collect();
        let whole = rest.is_empty();
        let prs = HostPrs::of(host.as_ref(), repo, bundle, entry.as_ref())?;
        prs.allow_leaving(repo, bundle, entry.as_ref().filter(|_| whole))?;
        let builder = entry
            .as_ref()
            .filter(|e| matches!(e.stage, IssueStage::Impl | IssueStage::Fix))
            .and_then(|e| e.lane.as_deref());
        let by_builder = builder.is_some() && lane.is_some();
        let reopened = reopen(host.as_ref(), repo, &leaving)?;
        let out = TakeOut {
            repo,
            bundle,
            issues: &numbers,
            seen: entry.as_ref(),
            open_prs: &prs.open,
            by_builder,
            why,
            actor,
        };
        let returned = self.with_store(|s| {
            if whole {
                s.bundle_dissolve(&out)
            } else {
                s.bundle_take_out(&out)
            }
        });
        let returned = returned.map_err(|e| shut_again(host.as_ref(), &reopened, e))?;
        let mut report = unbundled(repo, &leaving, &returned, why);
        let begun = entry
            .as_ref()
            .is_some_and(|e| !e.stage.is_terminal() && started(e).is_some());
        if !whole && !by_builder && (!prs.open.is_empty() || begun) {
            let pr = prs.unfinished.or_else(|| prs.open.first().copied());
            report.changed.push(fix_round_line(bundle, pr, &numbers));
        }
        let mut told = tell_taken_out(host.as_ref(), bundle, &numbers, why, whole);
        if whole {
            report.changed.push(format!("#{bundle}: bundle undone"));
            report.left.extend(prs.left_open(bundle));
        }
        if let Some(name) = builder.filter(|_| !whole && !by_builder) {
            told.push(self.lane_runner().send_lane(name, &left_note(&numbers, why)));
        }
        let refused = told.into_iter().filter_map(Result::err);
        report
            .left
            .extend(refused.map(|e| format!("#{bundle}: an update was refused: {e:#}")));
        self.kick(Some(repo), "bundle changed");
        Ok(report)
    }
}

fn reopen(host: &dyn RepoHost, repo: &str, leaving: &[Member]) -> Result<Vec<u64>> {
    let mut closed = Vec::new();
    for m in leaving {
        if is_open(host, m.issue)? {
            continue;
        }
        if m.keep_open {
            bail!("{repo}#{} is closed: reopen it on the host first", m.issue);
        }
        closed.push(m.issue);
    }
    for (at, n) in closed.iter().enumerate() {
        if let Err(e) = open_again(host, *n) {
            let why = e.context(format!(
                "can't reopen {repo}#{n}: reopen it on the host, then run this again"
            ));
            return Err(shut_again(host, closed.get(..at).unwrap_or_default(), why));
        }
    }
    Ok(closed)
}

fn open_again(host: &dyn RepoHost, issue: u64) -> Result<()> {
    host.reopen_issue(issue)?;
    if !is_open(host, issue)? {
        bail!("it is still closed");
    }
    Ok(())
}

fn shut_again(host: &dyn RepoHost, reopened: &[u64], why: anyhow::Error) -> anyhow::Error {
    let left: Vec<u64> = reopened
        .iter()
        .copied()
        .filter(|n| host.close_issue(*n).is_err())
        .collect();
    if left.is_empty() {
        return why;
    }
    why.context(format!("nothing left the bundle, close {} by hand", hashes(left)))
}

fn fix_round_line(bundle: u64, pr: Option<u64>, issues: &[u64]) -> String {
    let gone = hashes(issues.iter().copied());
    match pr {
        Some(pr) => format!(
            "#{bundle}: PR #{pr} can't merge until a fix round of its own takes the change for {gone} out, then it is checked and reviewed again"
        ),
        None => format!("#{bundle}: its PR can't merge until a new lane was told to take the change for {gone} out"),
    }
}

fn tell_taken_out(host: &dyn RepoHost, bundle: u64, issues: &[u64], why: &str, whole: bool) -> Vec<Result<()>> {
    let text = format!("Taken out of bundle #{bundle}: {why}. It is worked alone now.");
    let mut told: Vec<Result<()>> = issues.iter().map(|n| host.comment_issue(*n, &text)).collect();
    told.push(if whole {
        close_unused(host, bundle)
    } else {
        note_taken_out(host, bundle, issues, why)
    });
    told
}

struct HostPrs {
    merged: Option<u64>,
    open: Vec<u64>,
    unfinished: Option<u64>,
}

impl HostPrs {
    fn of(host: &dyn RepoHost, repo: &str, bundle: u64, entry: Option<&QueueEntry>) -> Result<Self> {
        Self::read(host, bundle, entry).with_context(|| format!("can't tell whether {repo}#{bundle} has a PR"))
    }

    fn read(host: &dyn RepoHost, bundle: u64, entry: Option<&QueueEntry>) -> Result<Self> {
        let tracked = entry.and_then(|e| e.pr_number);
        let own = entry.map_or_else(|| format!("drover/issue-{bundle}"), crate::drive::default_impl_branch);
        let belongs = |p: &HostPr| {
            Some(p.number) == tracked
                || p.issue == Some(bundle)
                || (p.same_repo && p.head_branch == own)
                || crate::drive::closing_issues(&p.body).contains(&bundle)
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
                belongs(p) || entry.is_some_and(|e| crate::drive::unrecorded_pr(e, std::slice::from_ref(*p)).is_some())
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

    fn allow_leaving(&self, repo: &str, bundle: u64, undone: Option<&QueueEntry>) -> Result<()> {
        if let Some(n) = self.merged {
            bail!("PR #{n} of {repo}#{bundle} has merged, so nothing can leave the bundle now: once #{bundle} is closed on the host, drover closes its issues");
        }
        if let Some(why) = undone.and_then(|e| in_use(e, self)) {
            bail!("{repo}#{bundle} {why}");
        }
        Ok(())
    }

    fn left_open(&self, bundle: u64) -> impl Iterator<Item = String> + '_ {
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

pub(crate) fn busy(entry: &QueueEntry) -> Option<String> {
    if let Some(lane) = &entry.lane {
        return Some(format!(
            "has lane `{lane}`: stop that lane first, which parks the bundle"
        ));
    }
    let by = entry.claimed_by.as_deref().filter(|_| entry.has_claim())?;
    Some(format!(
        "is claimed by {by}: `drover queue unclaim {} {}` releases it first",
        entry.repo, entry.issue
    ))
}

pub(crate) fn building(issue: u64, pr: &HostPr, queue: &[QueueEntry]) -> Option<u64> {
    let own = queue
        .iter()
        .find(|e| e.issue == issue)
        .map_or_else(|| format!("drover/issue-{issue}"), crate::drive::default_impl_branch);
    if pr.head_branch == own {
        return None;
    }
    queue
        .iter()
        .filter(|e| e.issue != issue && !e.stage.is_terminal() && matches!(e.bundle, Some(BundleLink::Of { .. })))
        .find(|e| crate::drive::unrecorded_pr(e, std::slice::from_ref(pr)).is_some())
        .map(|e| e.issue)
}

fn rethink_child(entry: &QueueEntry, queue: &[QueueEntry]) -> Option<String> {
    let is_rethink = |b: &&u64| {
        queue
            .iter()
            .any(|e| e.issue == **b && e.title.as_deref().is_some_and(|t| t.starts_with("rethink:")))
    };
    let on = entry.blocked_by.iter().find(is_rethink)?;
    Some(format!("waits on the rethink #{on}, which may close it"))
}

fn ratchet_idea(store: &Store, repo: &str, n: u64) -> Result<bool> {
    Ok(crate::ratchet::store::ideas(store, repo)?.contains_key(&n))
}

fn close_unused(host: &dyn RepoHost, bundle: u64) -> Result<()> {
    if is_open(host, bundle)? {
        host.close_issue(bundle)?;
        host.comment_issue(bundle, "Bundle undone: its issues are worked alone.")?;
    }
    Ok(())
}

fn note_taken_out(host: &dyn RepoHost, bundle: u64, issues: &[u64], why: &str) -> Result<()> {
    let old = host.get_issue(bundle)?.body;
    let lines: String = issues.iter().map(|n| format!("- #{n}: {why}\n")).collect();
    let body = match old.split_once(&format!("{TAKEN_OUT_HEADING}\n")) {
        Some(("", tail)) => format!("{TAKEN_OUT_HEADING}\n{lines}{tail}"),
        _ => format!("{TAKEN_OUT_HEADING}\n{lines}\nDo not build these here.\n\n{old}"),
    };
    host.edit_issue_body(bundle, &body)
}

fn is_open(host: &dyn RepoHost, issue: u64) -> Result<bool> {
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
    let pr_body = match host.get_pr(pr) {
        Ok(found) => found.body,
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
        let done = if stays_open(&pr_body, m.issue) {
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

pub(crate) fn job_note(repo: &str, cfg: &RepoConfig) -> String {
    if !cfg.bundle.auto_bundle {
        return String::new();
    }
    format!(
        "\n\nBundling is on for `{repo}`. As your last step, look for small, related issues that are cheaper to build together:\n\
         - Take 2 to {AUTO_MAX} queued issues nobody has started, all in the same area (the same crate, module or screen), that one reviewer can read as one change. Unrelated features stay apart even in the same crate.\n\
         - Leave out anything large or blocked, anything that needs a design or architecture plan, a production step, or a security-sensitive change.\n\
         - Write the bundle's spec to a file outside the checkout, then run `drover triage bundle {repo} <n> <n>... --title \"<title>\" --spec <file>`.\n\
         - Drover refuses issues that are not safe to bundle. Accept a refusal and move on.\n\
         - Finding nothing to bundle is a fine result. Put each bundle and its undo line in your summary."
    )
}

pub(crate) fn protects(members: &[Member], n: u64) -> Option<String> {
    if let Some(m) = members.iter().find(|m| m.issue == n) {
        return Some(format!("is in bundle #{}", m.bundle));
    }
    let of: Vec<u64> = members.iter().filter(|m| m.bundle == n).map(|m| m.issue).collect();
    (!of.is_empty()).then(|| format!("is a bundle of {}", hashes(of)))
}

pub(crate) fn refuse_removal(repo: &str, bundle: u64, members: &[Member]) -> Result<()> {
    if members.is_empty() {
        return Ok(());
    }
    Err(anyhow!(
        "{repo}#{bundle} is a bundle of {}: `drover triage unbundle {repo} {bundle}` undoes it and puts them back",
        hashes(members.iter().map(|m| m.issue))
    ))
}
