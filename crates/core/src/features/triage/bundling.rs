use super::{protection, LiveFacts, TriageReport};
use crate::bundle::{body, hashes, is_bundle_body, is_open, left_note, open_again, HostPrs};
use crate::cloud::tell;
use crate::config::RepoConfig;
use crate::db::{Store, TakeOut};
use crate::flow::PreImplStage;
use crate::host::RepoHost;
use crate::model::{HostIssue, IssueStage, LaneInfo, QueueEntry};
use crate::records::bundle::{started, Member};
use crate::service::DroverService;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeSet;

const TRIAGE_JOB: &str = "triage";

const TAKEN_OUT_HEADING: &str = "## Taken out";

const MAX: usize = 6;

const AUTO_MAX: usize = 5;

const SPECIAL_TITLES: [&str; 4] = ["rethink:", "follow-ups:", "hotspots:", "setup:"];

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

pub(crate) fn is_triage_job(name: &str, kind: &str) -> bool {
    name.eq_ignore_ascii_case(TRIAGE_JOB) || kind.eq_ignore_ascii_case(TRIAGE_JOB)
}

fn is_triage_lane(repo: &str, cfg: &RepoConfig, lane: &str) -> bool {
    lane == crate::jobs::job_lane_name(repo, TRIAGE_JOB)
        || cfg
            .job
            .iter()
            .any(|(name, job)| is_triage_job(name, &job.kind) && lane == crate::jobs::job_lane_name(repo, name))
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

fn labels(issues: &[HostIssue]) -> Vec<String> {
    let all: BTreeSet<&String> = issues.iter().flat_map(|i| i.labels.iter()).collect();
    all.into_iter().cloned().collect()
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
        cfg.refuse_typed_names([("title", ask.title), ("spec", ask.spec)])?;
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
        let all = self.read_cfg()?;
        let cfg = (all.repo(repo)?, all.cloud.allows(repo).any());
        cfg.0.refuse_typed_names([("`--why` text", why.unwrap_or_default())])?;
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
        let begun = entry.as_ref().is_some_and(has_begun);
        if !whole && !by_builder && (!prs.open.is_empty() || begun) {
            let pr = prs.unfinished.or_else(|| prs.open.first().copied());
            report.changed.push(fix_round_line(bundle, pr, &numbers));
        }
        let mut told = tell_taken_out(host.as_ref(), bundle, &numbers, why, whole);
        if whole {
            report.changed.push(format!("#{bundle}: bundle undone"));
            report.left.extend(prs.left_open(bundle));
        }
        if let Some((entry, name)) = entry.as_ref().zip(builder).filter(|_| !whole && !by_builder) {
            told.push(tell(self.lane_runner(), cfg, entry, name, &left_note(&numbers, why)));
        }
        let refused = told.into_iter().filter_map(Result::err);
        report
            .left
            .extend(refused.map(|e| format!("#{bundle}: an update was refused: {e:#}")));
        self.kick(Some(repo), "bundle changed");
        Ok(report)
    }
}

fn has_begun(entry: &QueueEntry) -> bool {
    !entry.stage.is_terminal() && started(entry).is_some()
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

pub(crate) fn refuse_removal(repo: &str, bundle: u64, members: &[Member]) -> Result<()> {
    if members.is_empty() {
        return Ok(());
    }
    Err(anyhow!(
        "{repo}#{bundle} is a bundle of {}: `drover triage unbundle {repo} {bundle}` undoes it and puts them back",
        hashes(members.iter().map(|m| m.issue))
    ))
}
