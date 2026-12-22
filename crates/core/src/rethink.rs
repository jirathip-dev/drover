//! Built-in `rethink` job: a run of bugs in one subsystem becomes one architect issue.
//!
//! Over the last [`WINDOW_SECS`] of a repo, every bug issue (labelled `bug` or `repro`) and every new line
//! on the repo's `follow-ups: <repo>` digest issue is one item. Each item belongs to the subsystems of the repo
//! paths it names ([`subsystem_of`]). A subsystem with [`THRESHOLD`] or more items gets one
//! `rethink: <repo> <subsystem>` issue, queued for the architect stage; the open issues it lists are blocked on it.
//! When the rethink issue's PR merges, [`on_merged`] closes those children and ticks the digest lines.

use crate::config::{RepoConfig, ScheduledJobConfig};
use crate::db::{Store, StoreAccess};
use crate::drive::match_pr_for_issue;
use crate::host::RepoHost;
use crate::model::{HostIssue, HostPr, LaneInfo};
use crate::shed::LaneRunner;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Mutex, MutexGuard};

/// Job name (and `[repo.<r>.job.rethink]` override key).
pub(crate) const JOB_NAME: &str = "rethink";
/// How far back items count: 14 days.
pub(crate) const WINDOW_SECS: i64 = 14 * 86_400;
/// Items in one subsystem that make it due.
pub(crate) const THRESHOLD: usize = 3;
/// Issue labels that mark a bug issue.
pub(crate) const BUG_LABELS: [&str; 2] = ["bug", "repro"];
/// Title prefix of rethink issues.
pub(crate) const TITLE_PREFIX: &str = "rethink: ";
/// Title prefix of a repo's follow-up digest issue.
pub(crate) const DIGEST_PREFIX: &str = "follow-ups: ";
/// Title of the architect/PR section naming children the design does not fix (any heading level, case-insensitive).
const NOT_FIXED_TITLE: &str = "not fixed";
/// `waiting` of a merged rethink entry whose follow-through failed part-way; drive retries it every tick and keeps
/// its children blocked until it succeeds.
pub(crate) const FOLLOW_THROUGH_PENDING: &str = "rethink follow-through pending";

/// The built-in `rethink` job config of a repo: daily and on, overridden key by key by `[repo.<r>.job.rethink]`.
#[must_use]
pub(crate) fn job_config(cfg: &RepoConfig) -> ScheduledJobConfig {
    let mut job = cfg.job.get(JOB_NAME).cloned().unwrap_or(ScheduledJobConfig {
        kind: JOB_NAME.into(),
        interval_secs: Some(86_400),
        ..ScheduledJobConfig::default()
    });
    job.kind = JOB_NAME.into();
    job.interval_secs = job.interval_secs.or(Some(86_400));
    job
}

#[must_use]
pub(crate) fn rethink_title(repo: &str, subsystem: &str) -> String {
    format!("{TITLE_PREFIX}{repo} {subsystem}")
}

#[must_use]
pub(crate) fn digest_title(repo: &str) -> String {
    format!("{DIGEST_PREFIX}{repo}")
}

/// Repo-relative file paths a text names (`crates/core/src/drive.rs`, `roles/jobs/x.toml:12`), without `:line`.
#[must_use]
pub(crate) fn repo_paths(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.split(|c: char| c.is_whitespace() || "()[]{}<>`\"',;|".contains(c)) {
        if raw.contains("://") {
            continue;
        }
        let token = raw.trim_end_matches(['.', ':']);
        let token = token.strip_prefix("./").unwrap_or(token);
        let path = strip_line_suffix(token);
        if is_repo_path(path) && !out.iter().any(|p| p == path) {
            out.push(path.to_string());
        }
    }
    out
}

/// Drop a trailing `:12`, `:12:4` or `#L12` from a path token.
fn strip_line_suffix(token: &str) -> &str {
    let token = token.split_once("#L").map_or(token, |(p, _)| p);
    let mut path = token;
    while let Some((head, tail)) = path.rsplit_once(':') {
        if tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
            break;
        }
        path = head;
    }
    path
}

fn is_repo_path(path: &str) -> bool {
    if path.starts_with('/') || !path.contains('/') {
        return false;
    }
    if !path.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b)) {
        return false;
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return false;
    }
    segments
        .last()
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(stem, ext)| {
            !stem.is_empty() && !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

fn strip_ext(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

fn is_test_path(rest: &[&str]) -> bool {
    rest.contains(&"tests") || {
        let stem = rest.last().map_or("", |n| strip_ext(n));
        stem == "tests" || stem.ends_with("_test") || stem.ends_with("_tests")
    }
}

/// The subsystem a repo path belongs to.
///
/// `crates/<c>/src/<m>…` → `<c>::<m>` (extension dropped); test files (`crates/<c>/tests/…`, `…/tests.rs`,
/// `…_test.rs`) → `<c>::tests`; anything else → its first two path segments (`roles/jobs/x.toml` → `roles/jobs`).
#[must_use]
pub(crate) fn subsystem_of(path: &str) -> String {
    let segments: Vec<&str> = path.split('/').collect();
    if let ["crates", krate, rest @ ..] = segments.as_slice() {
        if rest.len() > 1 && is_test_path(rest) {
            return format!("{krate}::tests");
        }
        if let ["src", module, ..] = rest {
            return format!("{krate}::{}", strip_ext(module));
        }
    }
    match segments.as_slice() {
        [first, second, _, ..] => format!("{first}/{second}"),
        [first, second] => format!("{first}/{}", strip_ext(second)),
        _ => path.to_string(),
    }
}

fn subsystems_of(text: &str) -> BTreeSet<String> {
    repo_paths(text).iter().map(|p| subsystem_of(p)).collect()
}

/// One bug issue or digest line the job counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Item {
    /// Issue number, or `None` for a digest line.
    pub(crate) issue: Option<u64>,
    /// `#N title` for an issue; the digest line verbatim for a follow-up.
    pub(crate) text: String,
    /// Whether the issue is open (always false for digest lines).
    pub(crate) open: bool,
    pub(crate) subsystems: BTreeSet<String>,
}

impl Item {
    fn key(&self) -> String {
        self.issue.map_or_else(|| self.text.clone(), |n| format!("#{n}"))
    }

    fn render(&self, digest_url: &str) -> String {
        if self.issue.is_some() {
            format!("- {}", self.text)
        } else {
            format!("- {}{}", self.text, digest_link(digest_url))
        }
    }
}

fn digest_link(digest_url: &str) -> String {
    format!(" ([follow-ups]({digest_url}))")
}

/// A subsystem with enough items for a rethink issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Due {
    pub(crate) subsystem: String,
    pub(crate) items: Vec<Item>,
}

/// An unticked digest line (`- [ ] …` or `- …`), without its list marker and checkbox.
pub(crate) fn digest_line(line: &str) -> Option<&str> {
    let rest = line
        .trim()
        .strip_prefix("- ")
        .or_else(|| line.trim().strip_prefix("* "))?;
    if rest.starts_with("[x]") || rest.starts_with("[X]") {
        return None;
    }
    let rest = rest.strip_prefix("[ ]").unwrap_or(rest).trim();
    (!rest.is_empty()).then_some(rest)
}

/// Unticked lines of a follow-up digest body.
#[must_use]
pub(crate) fn digest_lines(body: &str) -> Vec<String> {
    body.lines().filter_map(digest_line).map(ToString::to_string).collect()
}

fn is_bug(issue: &HostIssue) -> bool {
    issue
        .labels
        .iter()
        .any(|l| BUG_LABELS.iter().any(|b| l.eq_ignore_ascii_case(b)))
}

fn is_open(issue: &HostIssue) -> bool {
    issue.state.eq_ignore_ascii_case("open")
}

/// Issue numbers listed (`- #N …`) in a rethink body. A digest line (ending with the follow-ups link) is never an
/// issue, even when its text starts with `#N`.
fn listed_issues(body: &str) -> Vec<u64> {
    body.lines()
        .filter(|l| !l.contains(" ([follow-ups]("))
        .filter_map(|l| l.trim().strip_prefix("- #"))
        .filter_map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

/// Every due subsystem of `repo`, most items first.
///
/// `issues` is every issue of the repo (open and closed); `followups` is each unticked digest line with when it
/// was first seen. Items already listed in any rethink issue (open or closed) never count again; only an open one
/// blocks a second issue with its title. An item claimed by one due
/// subsystem is not counted again toward another in the same run.
#[must_use]
pub(crate) fn find_due(repo: &str, issues: &[HostIssue], followups: &[(String, i64)], now: i64) -> Vec<Due> {
    let open_titles: HashSet<&str> = issues
        .iter()
        .filter(|i| i.title.starts_with(TITLE_PREFIX) && is_open(i))
        .map(|i| i.title.as_str())
        .collect();
    let items = window_items(issues, followups, now);

    let mut by_sub: BTreeMap<String, Vec<Item>> = BTreeMap::new();
    for item in &items {
        for sub in &item.subsystems {
            by_sub.entry(sub.clone()).or_default().push(item.clone());
        }
    }
    let mut ranked: Vec<(String, Vec<Item>)> = by_sub
        .into_iter()
        .filter(|(sub, list)| list.len() >= THRESHOLD && !open_titles.contains(rethink_title(repo, sub).as_str()))
        .collect();
    ranked.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));

    let mut claimed: HashSet<String> = HashSet::new();
    let mut due = Vec::new();
    for (subsystem, list) in ranked {
        let free: Vec<Item> = list.into_iter().filter(|i| !claimed.contains(&i.key())).collect();
        if free.len() < THRESHOLD {
            continue;
        }
        claimed.extend(free.iter().map(Item::key));
        due.push(Due { subsystem, items: free });
    }
    due
}

/// Every bug issue and digest line in the window of `now` that no rethink issue (open or closed) lists yet.
fn window_items(issues: &[HostIssue], followups: &[(String, i64)], now: i64) -> Vec<Item> {
    let cutoff = now.saturating_sub(WINDOW_SECS);
    let rethinks: Vec<&HostIssue> = issues.iter().filter(|i| i.title.starts_with(TITLE_PREFIX)).collect();
    // Listed in any rethink issue, open or closed: a merged rethink's closed children must not refile it.
    let listed_nums: HashSet<u64> = rethinks.iter().flat_map(|i| listed_issues(&i.body)).collect();
    let listed_lines_any: HashSet<String> = rethinks.iter().flat_map(|i| listed_lines(&i.body)).collect();
    let listed_before = |text: &str| listed_lines_any.contains(text);

    let mut items: Vec<Item> = issues
        .iter()
        .filter(|i| {
            is_bug(i)
                && i.created_at >= cutoff
                && i.created_at > 0
                && !i.title.starts_with(TITLE_PREFIX)
                && !i.title.starts_with(DIGEST_PREFIX)
                && !listed_nums.contains(&i.number)
        })
        .map(|i| Item {
            issue: Some(i.number),
            text: format!("#{} {}", i.number, i.title),
            open: is_open(i),
            subsystems: subsystems_of(&format!("{}\n{}", i.title, i.body)),
        })
        .collect();
    // A line repeated on the digest is one follow-up, not several toward the threshold.
    let mut seen_lines: HashSet<&str> = HashSet::new();
    items.extend(
        followups
            .iter()
            .filter(|(line, seen)| *seen >= cutoff && !listed_before(line) && seen_lines.insert(line.as_str()))
            .map(|(line, _)| Item {
                issue: None,
                text: line.clone(),
                open: false,
                subsystems: subsystems_of(line),
            }),
    );
    items
}

/// The rethink issue body for a due subsystem.
#[must_use]
pub(crate) fn issue_body(due: &Due, digest_url: &str) -> String {
    let list: Vec<String> = due.items.iter().map(|i| i.render(digest_url)).collect();
    format!(
        "Drover's `rethink` job found {n} bugs and follow-ups in `{sub}` within the last 14 days. Each was filed or queued on its own; together they point at one broken invariant.\n\n## Items\n{list}\n\n## Ask\nFind the one invariant these items all break, the design that makes this whole class of bug impossible, and which of the items it fixes. Name any listed issue the design does not fix under a `## Not fixed` heading as `#N`: drover unblocks those instead of closing them.\n\nWhen this issue's PR merges, drover closes each still-open issue above that it blocked (linking the PR) and ticks the follow-up lines fixed.",
        n = due.items.len(),
        sub = due.subsystem,
        list = list.join("\n"),
    )
}

/// The label that queues an issue for the architect stage.
pub(crate) fn architect_label(cfg: &RepoConfig) -> String {
    cfg.role_labels
        .get("architect")
        .and_then(|labels| labels.iter().find(|l| l.as_str() != "*"))
        .cloned()
        .unwrap_or_else(|| "architect".into())
}

/// What one `rethink` run did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RethinkReport {
    /// `(issue number, subsystem)` of each rethink issue filed.
    pub(crate) filed: Vec<(u64, String)>,
    /// Open rethink issues whose earlier filing failed part-way, settled now (queued, children blocked).
    pub(crate) resumed: Vec<u64>,
    /// `(child, rethink issue)` blocks added.
    pub(crate) blocked: Vec<(u64, u64)>,
    /// Open children left alone because they have a live lane or an open PR.
    pub(crate) left_alone: Vec<u64>,
    /// Steps that failed (one subsystem's filing or one resume); the rest of the run went on. Non-empty marks the
    /// run errored, so the job is retried.
    pub(crate) errors: Vec<String>,
    /// Why the run did nothing at all (the repo has no `architect` role), if it didn't.
    pub(crate) skipped: Option<String>,
}

impl RethinkReport {
    #[must_use]
    pub(crate) fn summary(&self) -> String {
        let errors = if self.errors.is_empty() {
            String::new()
        } else {
            format!("; failed: {}", self.errors.join("; "))
        };
        if let Some(why) = &self.skipped {
            return format!("skipped: {why}");
        }
        if self.filed.is_empty() && self.resumed.is_empty() {
            return format!("no subsystem due{errors}");
        }
        let filed: Vec<String> = self.filed.iter().map(|(n, s)| format!("#{n} {s}")).collect();
        let resumed: Vec<String> = self.resumed.iter().map(|n| format!("#{n}")).collect();
        format!(
            "filed {}; resumed {}; blocked {} child issue(s); left {} alone{errors}",
            if filed.is_empty() {
                "none".into()
            } else {
                filed.join(", ")
            },
            if resumed.is_empty() {
                "none".into()
            } else {
                resumed.join(", ")
            },
            self.blocked.len(),
            self.left_alone.len()
        )
    }
}

/// Event kind written as soon as drover creates a rethink issue, before settling it. Only an issue with it is
/// drover's own filing: a human-written `rethink: …` issue, or one from before a state reset, is never resumed.
const CREATED_EVENT: &str = "rethink-created";
/// Event kind written (on no issue, with the title and subsystem) just before drover asks the host for a rethink
/// issue. If the [`CREATED_EVENT`] write after a successful create fails, the open issue with that title still counts
/// as drover's own, so it is resumed, until a [`FILED_EVENT`] for that subsystem follows the intent.
const FILING_EVENT: &str = "rethink-filing";
/// Event kind marking a rethink issue's filing complete: queued and every idle child blocked. It is written last,
/// so an open rethink issue with [`CREATED_EVENT`] but without it was cut off part-way and the next run settles it.
const FILED_EVENT: &str = "rethink-filed";
/// Event kind marking a child's superseded comment posted, so a retried close never posts it again.
const COMMENTED_EVENT: &str = "rethink-commented";

/// Queueing a rethink issue and blocking its children, shared by a new filing and the resume of a cut-off one.
struct Filing<'a> {
    repo: &'a str,
    store: &'a Mutex<Store>,
    host: &'a dyn RepoHost,
    issues: &'a [HostIssue],
    prs: Vec<HostPr>,
    live_lanes: Vec<LaneInfo>,
    actor: &'a str,
}

impl Filing<'_> {
    fn busy(&self, n: u64) -> bool {
        self.live_lanes.iter().any(|l| l.issue == Some(n) && l.is_live()) || match_pr_for_issue(n, &self.prs).is_some()
    }

    /// Queue `rethink`, block each idle open child on it (idempotently), then write [`FILED_EVENT`].
    fn settle(
        &self,
        rethink: &HostIssue,
        subsystem: &str,
        children: &[u64],
        keys: &[String],
        report: &mut RethinkReport,
    ) -> Result<()> {
        let (repo, actor) = (self.repo, self.actor);
        let store = lock(self.store)?;
        store.queue_add(repo, rethink.number, Some(&rethink.title), Some(&rethink.url), actor)?;
        for &child in children {
            if self.busy(child) {
                report.left_alone.push(child);
                continue;
            }
            let child_issue = self.issues.iter().find(|i| i.number == child);
            let entry = store.queue_add(
                repo,
                child,
                child_issue.map(|i| i.title.as_str()),
                child_issue.map(|i| i.url.as_str()),
                actor,
            )?;
            if entry.blocked_by.contains(&rethink.number) {
                continue;
            }
            let mut blockers = entry.blocked_by.clone();
            blockers.push(rethink.number);
            store.queue_set_blockers(repo, child, &blockers, actor)?;
            store.append_event(
                repo,
                Some(child),
                "rethink-blocked",
                actor,
                &json!({"on": rethink.number, "subsystem": subsystem}),
            )?;
            report.blocked.push((child, rethink.number));
        }
        store.append_event(
            repo,
            Some(rethink.number),
            FILED_EVENT,
            actor,
            &json!({"subsystem": subsystem, "items": keys}),
        )?;
        Ok(())
    }
}

/// Lock the store, for one step of a run; host calls are made with it released.
fn lock(store: &Mutex<Store>) -> Result<MutexGuard<'_, Store>> {
    store.lock().map_err(|_| anyhow!("store lock poisoned"))
}

/// Titles of drover's filing intents ([`FILING_EVENT`]) that no later [`FILED_EVENT`] of the same subsystem settled.
fn outstanding_filings(store: &Store, repo: &str) -> Result<HashSet<String>> {
    let mut open: BTreeMap<String, String> = BTreeMap::new();
    for e in store.events_of_kinds(repo, &[FILING_EVENT, FILED_EVENT])? {
        let Some(subsystem) = e.data.get("subsystem").and_then(Value::as_str) else {
            continue;
        };
        if e.kind == FILED_EVENT {
            open.remove(subsystem);
        } else if let Some(title) = e.data.get("title").and_then(Value::as_str) {
            open.insert(subsystem.to_string(), title.to_string());
        }
    }
    Ok(open.into_values().collect())
}

/// The open rethink issues to resume (drover's own, not yet [`FILED_EVENT`]) and the due subsystems, from the store.
fn plan<'i>(repo: &str, store: &Store, issues: &'i [HostIssue], now: i64) -> Result<(Vec<&'i HostIssue>, Vec<Due>)> {
    let followups = match issues.iter().find(|i| is_open(i) && i.title == digest_title(repo)) {
        Some(d) => {
            let digest_body_lines = digest_lines(&d.body);
            let seen = store.followup_first_seen(repo, &digest_body_lines, now)?;
            digest_body_lines.into_iter().zip(seen).collect()
        }
        None => Vec::new(),
    };
    let filings = outstanding_filings(store, repo)?;
    let mut unsettled = Vec::new();
    for i in issues
        .iter()
        .filter(|i| is_open(i) && i.title.starts_with(TITLE_PREFIX))
    {
        if store.has_event(repo, i.number, FILED_EVENT)? {
            continue;
        }
        if store.has_event(repo, i.number, CREATED_EVENT)? || filings.contains(&i.title) {
            unsettled.push(i);
        }
    }
    Ok((unsettled, find_due(repo, issues, &followups, now)))
}

/// Run the `rethink` job for one repo at `now`.
///
/// First settles any open rethink issue drover created ([`CREATED_EVENT`], or an outstanding [`FILING_EVENT`] for its
/// title) whose filing was cut off part-way (no [`FILED_EVENT`]): its items are listed, so they never count again, and
/// only this resume blocks its children. Then files each due subsystem. A failing resume or filing is recorded in
/// [`RethinkReport::errors`] and the rest go on; only a failed listing (issues, PRs, lanes) fails the whole run.
///
/// The store is locked only around store work: host calls (paging the whole issue history, listing PRs and lanes,
/// creating an issue) run with it released, so a run never stalls the API or a drive tick.
///
/// A repo without the `architect` role files nothing (and lists nothing): its rethink issue would go straight to an
/// impl lane, and the merge would close every blocked child on a design that never ran.
pub(crate) fn run(
    repo: &str,
    cfg: &RepoConfig,
    store: &Mutex<Store>,
    host: &dyn RepoHost,
    lanes: &dyn LaneRunner,
    actor: &str,
    now: i64,
) -> Result<RethinkReport> {
    if !cfg.roles.iter().any(|r| r.eq_ignore_ascii_case("architect")) {
        return Ok(RethinkReport {
            skipped: Some("the `architect` role is not in `roles`".into()),
            ..RethinkReport::default()
        });
    }
    let issues = host.list_all_issues()?;
    let digest_url = issues
        .iter()
        .find(|i| is_open(i) && i.title == digest_title(repo))
        .map_or("", |d| d.url.as_str());
    let (unsettled, dues) = plan(repo, &*lock(store)?, &issues, now)?;
    let mut report = RethinkReport::default();
    if dues.is_empty() && unsettled.is_empty() {
        return Ok(report);
    }
    let filing = Filing {
        repo,
        store,
        host,
        issues: &issues,
        prs: host.list_prs(true)?,
        // A failed listing must not read as "no live lanes": that would block, and later close, busy children.
        live_lanes: lanes.list_lanes(Some(repo))?,
        actor,
    };
    let open_listed = |body: &str| -> Vec<u64> {
        listed_issues(body)
            .into_iter()
            .filter(|n| issues.iter().any(|i| i.number == *n && is_open(i)))
            .collect()
    };
    let title_head = rethink_title(repo, "");
    for rethink in unsettled {
        let subsystem = rethink.title.strip_prefix(&title_head).unwrap_or(&rethink.title);
        let mut keys: Vec<String> = listed_issues(&rethink.body).iter().map(|n| format!("#{n}")).collect();
        keys.extend(listed_lines(&rethink.body));
        match filing.settle(rethink, subsystem, &open_listed(&rethink.body), &keys, &mut report) {
            Ok(()) => report.resumed.push(rethink.number),
            Err(e) => report.errors.push(format!("resuming #{}: {e:#}", rethink.number)),
        }
    }
    for due in dues {
        if let Err(e) = file_due(&filing, cfg, &due, digest_url, &mut report) {
            report.errors.push(format!("{}: {e:#}", due.subsystem));
        }
    }
    Ok(report)
}

/// Create one due subsystem's rethink issue, mark it drover's own, then settle it.
fn file_due(
    filing: &Filing<'_>,
    cfg: &RepoConfig,
    due: &Due,
    digest_url: &str,
    report: &mut RethinkReport,
) -> Result<()> {
    let title = rethink_title(filing.repo, &due.subsystem);
    // Written before the create: a failed `CREATED_EVENT` write below still leaves the issue known as drover's own.
    lock(filing.store)?.append_event(
        filing.repo,
        None,
        FILING_EVENT,
        filing.actor,
        &json!({"subsystem": due.subsystem, "title": title}),
    )?;
    let filed = filing
        .host
        .create_issue(&title, &issue_body(due, digest_url), &[architect_label(cfg)])?;
    // Recorded before settling: a failure past this point is resumed by the next run, not refiled.
    report.filed.push((filed.number, due.subsystem.clone()));
    lock(filing.store)?.append_event(
        filing.repo,
        Some(filed.number),
        CREATED_EVENT,
        filing.actor,
        &json!({"subsystem": due.subsystem}),
    )?;
    let children: Vec<u64> = due.items.iter().filter(|i| i.open).filter_map(|i| i.issue).collect();
    let keys: Vec<String> = due.items.iter().map(Item::key).collect();
    filing.settle(&filed, &due.subsystem, &children, &keys, report)
}

/// `#N` issue numbers under every `Not fixed` section of `texts`.
///
/// The section starts at a heading of any level (`## Not fixed`, `### Not fixed:`) or a bold line
/// (`**Not fixed**`, `**Not fixed:**`), and runs to the next heading or bold line. A ref missed here closes an issue
/// the design does not fix, so the match is loose on level, case, a trailing colon and surrounding emphasis.
#[must_use]
pub(crate) fn not_fixed(texts: &[&str]) -> HashSet<u64> {
    let mut out = HashSet::new();
    for text in texts {
        let mut inside = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(title) = section_title(trimmed) {
                inside = is_not_fixed_title(title);
                continue;
            }
            if inside {
                out.extend(issue_refs(trimmed));
            }
        }
    }
    out
}

/// The title of a section-starting line: a markdown heading (`## Title`, as opposed to an issue ref `#7`) or a
/// line that is bold as a whole (`**Title**`, `**Title:**`).
fn section_title(line: &str) -> Option<&str> {
    let (marker, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    if !marker.is_empty() && marker.chars().all(|c| c == '#') {
        return Some(rest.trim());
    }
    let inner = line.strip_prefix("**")?.strip_suffix("**")?;
    (!inner.is_empty() && !inner.contains("**")).then_some(inner.trim())
}

fn is_not_fixed_title(title: &str) -> bool {
    let core = title
        .trim_matches(|c: char| c == '*' || c == '_' || c.is_whitespace())
        .trim_end_matches(':')
        .trim_end();
    core.eq_ignore_ascii_case(NOT_FIXED_TITLE)
}

fn issue_refs(text: &str) -> Vec<u64> {
    text.split('#')
        .skip(1)
        .filter_map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

/// Digest lines a rethink body lists (lines ending with the follow-ups link).
fn listed_lines(body: &str) -> Vec<String> {
    body.lines()
        .filter_map(|l| l.trim().strip_prefix("- "))
        .filter_map(|rest| {
            let idx = rest.rfind(" ([follow-ups](")?;
            rest.get(..idx).map(ToString::to_string)
        })
        .collect()
}

/// Tick `lines` fixed in a digest body, citing `pr`. Returns the new body and how many lines were ticked.
///
/// Only ticked lines are rewritten (keeping their indent, bullet and line ending); every other byte of `body` is kept.
fn tick_lines(body: &str, lines: &[String], pr: u64) -> (String, usize) {
    let mut ticked = 0;
    let mut out = String::with_capacity(body.len());
    for raw in body.split_inclusive('\n') {
        let ending_at = raw.trim_end_matches(['\r', '\n']).len();
        let (line, ending) = raw.split_at(ending_at);
        match digest_line(line) {
            Some(text) if lines.iter().any(|l| l == text) => {
                ticked += 1;
                let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
                let bullet = if line.trim_start().starts_with('*') { '*' } else { '-' };
                out.push_str(&format!("{indent}{bullet} [x] {text} (fixed in #{pr}){ending}"));
            }
            _ => out.push_str(raw),
        }
    }
    (out, ticked)
}

/// What [`on_merged`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MergeFollowThrough {
    /// Drive-report lines.
    pub(crate) actions: Vec<String>,
    /// Queue entries changed (closed or unblocked); a caller holding a snapshot must reload them.
    pub(crate) touched: Vec<u64>,
    /// Steps that failed (a child or the digest). Failed children keep their blocker, so a retry redoes them.
    pub(crate) failures: Vec<String>,
}

/// One merged rethink issue being followed through.
struct Merged<'a> {
    repo: &'a str,
    store: StoreAccess<'a>,
    host: &'a dyn RepoHost,
    issue: u64,
    pr_number: u64,
    actor: &'a str,
}

impl Merged<'_> {
    fn event(&self, issue: u64, kind: &str, data: &serde_json::Value) -> Result<()> {
        self.store
            .with(|s| s.append_event(self.repo, Some(issue), kind, self.actor, data))?;
        Ok(())
    }

    /// Close child `child_issue` with one comment linking the PR (when still open) and mark its queue entry closed
    /// without clobbering concurrent edits or resurrecting a removed row. Returns `(closed_on_host, updated_row)`.
    /// A failed host lookup is an error: the child is left untouched rather than closed in the queue while it may
    /// still be open on the host.
    fn close_child(&self, child_issue: u64, pr_link: &str) -> Result<(bool, bool)> {
        let still_open = is_open(&self.host.get_issue(child_issue)?);
        if still_open {
            // The comment is marked done in the store, so a retry after a failed close never posts it twice.
            if !self
                .store
                .with(|s| s.has_event(self.repo, child_issue, COMMENTED_EVENT))?
            {
                let why = format!(
                    "Closed as superseded by rethink #{}: fixed by PR {pr_link}.",
                    self.issue
                );
                self.host.comment_issue(child_issue, &why)?;
                let data = json!({"rethink": self.issue, "pr": self.pr_number});
                self.event(child_issue, COMMENTED_EVENT, &data)?;
            }
            self.host.close_issue(child_issue)?;
        }
        let updated = self.store.with(|s| {
            s.queue_close_rethink_child(
                self.repo,
                child_issue,
                self.issue,
                self.pr_number,
                still_open,
                self.actor,
            )
        })?;
        Ok((still_open, updated))
    }

    /// Tick the digest lines `body` lists on every open digest issue. Returns `(digest, lines ticked)` per digest
    /// changed and how many listed lines no open digest had (unticked, or already ticked by this PR).
    fn tick_digest(&self, body: &str) -> Result<(Vec<(u64, usize)>, usize)> {
        let lines = listed_lines(body);
        if lines.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let title = digest_title(self.repo);
        let mut ticked_on = Vec::new();
        let mut found: HashSet<&str> = HashSet::new();
        let digests = self.host.list_all_issues()?;
        for digest in digests.into_iter().filter(|i| is_open(i) && i.title == title) {
            let here: Vec<String> = digest_lines(&digest.body);
            // Unticked here, or ticked by this PR on an earlier try of this follow-through.
            let done_by_pr = |l: &str| digest.body.contains(&format!("{l} (fixed in #{})", self.pr_number));
            found.extend(
                lines
                    .iter()
                    .filter(|l| here.contains(l) || done_by_pr(l))
                    .map(String::as_str),
            );
            let (new_body, ticked) = tick_lines(&digest.body, &lines, self.pr_number);
            if ticked == 0 {
                continue;
            }
            self.host.edit_issue_body(digest.number, &new_body)?;
            let data = json!({"rethink": self.issue, "pr": self.pr_number, "lines": ticked});
            self.event(digest.number, "rethink-ticked", &data)?;
            ticked_on.push((digest.number, ticked));
        }
        Ok((ticked_on, lines.len().saturating_sub(found.len())))
    }

    fn follow_through_child(
        &self,
        child_issue: u64,
        keep: &HashSet<u64>,
        pr_link: &str,
        out: &mut MergeFollowThrough,
    ) -> Result<()> {
        // Re-check fresh state before host calls so a child removed or manually unblocked during an earlier
        // child's HTTP calls is never touched or resurrected.
        let still_blocked = self
            .store
            .with(|s| s.queue_get(self.repo, child_issue))?
            .is_some_and(|e| !e.stage.is_terminal() && e.blocked_by.contains(&self.issue));
        if !still_blocked {
            return Ok(());
        }
        let done = if keep.contains(&child_issue) {
            self.store
                .with(|s| s.queue_unblock_rethink_child(self.repo, child_issue, self.issue, self.actor))
                .map(|updated| {
                    (
                        updated,
                        updated.then(|| {
                            format!(
                                "{}#{child_issue}: unblocked (not fixed by rethink #{})",
                                self.repo, self.issue
                            )
                        }),
                    )
                })
        } else {
            self.close_child(child_issue, pr_link).map(|(closed, updated)| {
                (
                    updated,
                    closed.then(|| {
                        format!(
                            "{}#{child_issue}: closed as superseded by rethink #{}",
                            self.repo, self.issue
                        )
                    }),
                )
            })
        };
        match done {
            Ok((touched, action)) => {
                if touched {
                    out.touched.push(child_issue);
                }
                out.actions.extend(action);
            }
            Err(e) => out.failures.push(format!("{}#{child_issue}: {e:#}", self.repo)),
        }
        Ok(())
    }

    fn follow_through_digest(&self, body: &str, out: &mut MergeFollowThrough) {
        match self.tick_digest(body) {
            Ok((ticked_on, missing)) => {
                out.actions.extend(ticked_on.into_iter().map(|(digest, ticked)| {
                    format!("{}#{digest}: ticked {ticked} follow-up line(s) fixed", self.repo)
                }));
                if missing > 0 {
                    // Ticked or removed by hand, or the digest was closed: nothing to retry, but never silent.
                    out.actions.push(format!(
                        "{}#{}: {missing} listed follow-up line(s) not found unticked on an open digest",
                        self.repo, self.issue
                    ));
                }
            }
            Err(e) => out.failures.push(format!("{} digest: {e:#}", self.repo)),
        }
    }
}

/// After `issue`'s PR merged: if it is a rethink issue, close each still-open child blocked on it (one comment
/// linking the PR), unblock the children any of `notes` or the PR body lists under `## Not fixed`, and tick its digest
/// lines fixed. A failing child or digest step is recorded in [`MergeFollowThrough::failures`] and the rest go on;
/// the failed children keep their blocker, so calling this again retries only them.
#[cfg(test)]
pub(crate) fn on_merged(
    repo: &str,
    store: &Store,
    host: &dyn RepoHost,
    issue: u64,
    pr_number: u64,
    notes: &[&str],
    actor: &str,
) -> Result<MergeFollowThrough> {
    on_merged_with_access(repo, StoreAccess::Direct(store), host, issue, pr_number, notes, actor)
}

pub(crate) fn on_merged_with_access(
    repo: &str,
    store: StoreAccess<'_>,
    host: &dyn RepoHost,
    issue: u64,
    pr_number: u64,
    notes: &[&str],
    actor: &str,
) -> Result<MergeFollowThrough> {
    let mut out = MergeFollowThrough::default();
    let rethink = host.get_issue(issue)?;
    if !rethink.title.starts_with(TITLE_PREFIX) {
        return Ok(out);
    }
    let m = Merged {
        repo,
        store,
        host,
        issue,
        pr_number,
        actor,
    };
    // The PR body's `## Not fixed` list decides close vs unblock: a failed lookup must fail the whole follow-through
    // (retried next tick, children kept blocked), never read as "nothing to keep" and close them all.
    let pr = host.get_pr(pr_number)?;
    let pr_link = format!("#{pr_number} ({})", pr.url);
    let mut texts = notes.to_vec();
    texts.push(pr.body.as_str());
    let keep = not_fixed(&texts);
    let child_issues: Vec<u64> = store
        .with(|s| s.queue_list(Some(repo), false))?
        .into_iter()
        .filter(|e| e.blocked_by.contains(&issue))
        .map(|e| e.issue)
        .collect();
    for n in child_issues {
        m.follow_through_child(n, &keep, &pr_link, &mut out)?;
    }
    m.follow_through_digest(&rethink.body, &mut out);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{digest_lines, find_due, not_fixed, repo_paths, subsystem_of, tick_lines, THRESHOLD, WINDOW_SECS};
    use crate::model::HostIssue;

    const NOW: i64 = 1_797_674_400;
    const DAY: i64 = 86_400;

    fn bug(number: u64, body: &str, age_days: i64) -> HostIssue {
        HostIssue {
            number,
            title: format!("bug {number}"),
            body: body.into(),
            state: "open".into(),
            labels: vec!["bug".into()],
            url: format!("https://fake.local/repo/issues/{number}"),
            created_at: NOW - age_days * DAY,
        }
    }

    #[test]
    fn subsystem_rule() {
        assert_eq!(subsystem_of("crates/core/src/drive.rs"), "core::drive");
        assert_eq!(subsystem_of("crates/core/src/serve/screens/x.rs"), "core::serve");
        assert_eq!(subsystem_of("roles/jobs/x.toml"), "roles/jobs");
        assert_eq!(subsystem_of("crates/cli/tests/drive.rs"), "cli::tests");
        assert_eq!(subsystem_of("crates/laws/src/merge/tests.rs"), "laws::tests");
        assert_eq!(subsystem_of("crates/core/Cargo.toml"), "crates/core");
        assert_eq!(subsystem_of("docs/usage.md"), "docs/usage");
    }

    #[test]
    fn finds_repo_paths_with_and_without_lines() {
        let text = "Panics in `crates/core/src/drive.rs:120` and (roles/jobs/x.toml), see https://x.io/a/b.rs, \
                    ./crates/core/src/db.rs#L4, not /etc/hosts.txt or plain words.";
        assert_eq!(
            repo_paths(text),
            vec!["crates/core/src/drive.rs", "roles/jobs/x.toml", "crates/core/src/db.rs"]
        );
    }

    #[test]
    fn three_items_in_window_mixing_bugs_and_digest_lines_are_due() {
        let issues = vec![
            bug(1, "fails in crates/core/src/drive.rs", 1),
            bug(2, "also crates/core/src/drive.rs:40 and crates/cli/tests/drive.rs", 13),
        ];
        let lines = vec![("drive loops at crates/core/src/drive.rs:99".to_string(), NOW - DAY)];
        let due = find_due("demo", &issues, &lines, NOW);
        assert_eq!(due.len(), 1);
        let first = due.first().map(|d| (d.subsystem.as_str(), d.items.len()));
        assert_eq!(first, Some(("core::drive", 3)));
        // The test file is its own subsystem with one item, never counted toward core::drive's.
        assert!(due.iter().all(|d| d.subsystem != "cli::tests"));
    }

    #[test]
    fn two_items_or_items_older_than_the_window_are_not_due() {
        let two = vec![
            bug(1, "crates/core/src/drive.rs", 1),
            bug(2, "crates/core/src/drive.rs", 2),
        ];
        assert_eq!(find_due("demo", &two, &[], NOW).len(), 0);

        let mut old = two.clone();
        old.push(bug(3, "crates/core/src/drive.rs", 15));
        let stale_line = ("crates/core/src/drive.rs:1 x".to_string(), NOW - WINDOW_SECS - 1);
        assert_eq!(find_due("demo", &old, &[stale_line], NOW).len(), 0);

        let mut not_bug = two;
        let mut feature = bug(4, "crates/core/src/drive.rs", 1);
        feature.labels = vec!["feature".into()];
        not_bug.push(feature);
        assert_eq!(find_due("demo", &not_bug, &[], NOW).len(), 0);
        assert_eq!(THRESHOLD, 3);
    }

    #[test]
    fn a_digest_line_counts_unless_an_open_rethink_lists_that_exact_line() {
        let issues_with = |listed: &str| {
            let mut open = bug(9, &format!("## Items\n- {listed} ([follow-ups](https://x/1))"), 0);
            open.title = "rethink: demo core::db".into();
            vec![
                open,
                bug(1, "crates/core/src/drive.rs", 1),
                bug(2, "crates/core/src/drive.rs", 1),
            ]
        };
        let line = vec![("drive stalls crates/core/src/drive.rs".to_string(), NOW - DAY)];
        // A longer listed line that merely contains this one does not claim it.
        let longer = issues_with("drive stalls crates/core/src/drive.rs:40 on retry");
        assert_eq!(find_due("demo", &longer, &line, NOW).len(), 1);
        let same = issues_with("drive stalls crates/core/src/drive.rs");
        assert_eq!(find_due("demo", &same, &line, NOW).len(), 0);
    }

    #[test]
    fn open_rethink_blocks_a_second_and_its_items_never_count_again() {
        let mut issues = vec![
            bug(1, "crates/core/src/drive.rs", 1),
            bug(2, "crates/core/src/drive.rs", 1),
            bug(3, "crates/core/src/drive.rs crates/core/src/db.rs", 1),
            bug(4, "crates/core/src/db.rs", 1),
            bug(5, "crates/core/src/db.rs", 1),
        ];
        // Item #3 names both subsystems; claimed by the first due one (core::db), it never counts toward the other.
        let due = find_due("demo", &issues, &[], NOW);
        assert_eq!(
            due.iter().map(|d| d.subsystem.as_str()).collect::<Vec<_>>(),
            vec!["core::db"]
        );

        let mut open = bug(9, "## Items\n- #3 bug 3\n- #4 bug 4\n- #5 bug 5", 0);
        open.title = "rethink: demo core::db".into();
        open.labels = vec!["architect".into()];
        issues.push(open);
        // core::db is open already; #3 is listed there, so core::drive has only two free items.
        assert_eq!(find_due("demo", &issues, &[], NOW).len(), 0);
        issues.push(bug(6, "crates/core/src/drive.rs", 1));
        let due = find_due("demo", &issues, &[], NOW);
        let keys: Vec<Option<u64>> = due.iter().flat_map(|d| d.items.iter().map(|i| i.issue)).collect();
        assert_eq!(keys, vec![Some(1), Some(2), Some(6)]);
    }

    #[test]
    fn items_of_a_closed_rethink_never_refile_it() {
        let closed = |mut i: HostIssue| {
            i.state = "closed".into();
            i
        };
        let line = "drive stalls crates/core/src/drive.rs".to_string();
        let mut rethink = bug(
            9,
            &format!("## Items\n- #1 bug 1\n- #2 bug 2\n- {line} ([follow-ups](https://x/1))"),
            0,
        );
        rethink.title = "rethink: demo core::drive".into();
        rethink.labels = vec!["architect".into()];
        let mut issues = vec![
            closed(bug(1, "crates/core/src/drive.rs", 1)),
            closed(bug(2, "crates/core/src/drive.rs", 1)),
            closed(rethink),
        ];
        let lines = vec![(line, NOW - DAY)];
        // Merged and closed: its closed children and its listed line stay inside the window but never count again.
        assert_eq!(find_due("demo", &issues, &lines, NOW).len(), 0);
        // New bugs in the same subsystem still file a fresh rethink once the old one is closed.
        issues.extend([1, 2, 3].map(|d| bug(10 + d, "crates/core/src/drive.rs", 1)));
        let due = find_due("demo", &issues, &lines, NOW);
        let keys: Vec<Option<u64>> = due.iter().flat_map(|d| d.items.iter().map(|i| i.issue)).collect();
        assert_eq!(keys, vec![Some(11), Some(12), Some(13)]);
    }

    #[test]
    fn digest_lines_skip_ticked_and_tick_cites_pr() {
        let body = "Follow-ups\n- [ ] a crates/core/src/db.rs:1\n- [x] done\n- plain crates/core/src/db.rs:2\n";
        assert_eq!(
            digest_lines(body),
            vec!["a crates/core/src/db.rs:1", "plain crates/core/src/db.rs:2"]
        );
        let (out, n) = tick_lines(body, &["a crates/core/src/db.rs:1".to_string()], 42);
        assert_eq!(n, 1);
        assert!(out.contains("- [x] a crates/core/src/db.rs:1 (fixed in #42)"));
        assert!(out.contains("- plain crates/core/src/db.rs:2"));
        assert!(out.ends_with('\n'));
    }

    #[test]
    fn a_digest_line_starting_with_an_issue_ref_is_never_a_listed_issue() {
        let body = "## Items\n- #1 bug 1\n- #9 was flaky again at crates/a.rs:1 ([follow-ups](https://x/7))\n";
        assert_eq!(super::listed_issues(body), vec![1]);
        assert_eq!(
            super::listed_lines(body),
            vec!["#9 was flaky again at crates/a.rs:1".to_string()]
        );
    }

    #[test]
    fn not_fixed_section_lists_issue_refs() {
        let adr = "# ADR\n## Decision\nfix #1\n## Not fixed\n- #7 separate cause\n- #8\n## Notes\n#9";
        let mut got: Vec<u64> = not_fixed(&[adr, ""]).into_iter().collect();
        got.sort_unstable();
        assert_eq!(got, vec![7, 8]);
    }

    #[test]
    fn not_fixed_matches_any_heading_level_colon_case_and_bold() {
        let forms = [
            "### Not fixed\n- #7",
            "## Not fixed:\n- #7",
            "## NOT FIXED\n- #7",
            "#### not fixed :\n- #7",
            "**Not fixed**\n- #7",
            "**Not fixed:**\n- #7",
            "## **Not fixed**\n- #7",
        ];
        for form in forms {
            let text = format!("## Decision\nfixes #1\n{form}\n## Notes\n#9");
            let got: Vec<u64> = not_fixed(&[&text]).into_iter().collect();
            assert_eq!(got, vec![7], "{form:?}");
        }
        // A bold line also ends the section; similar titles do not start one; an issue ref is not a heading.
        let text = "## Not fixed\n- #7\n**Fixed**\n- #8\n## Not fixed yet\n- #9\n## Fixed\n#10 not fixed";
        let got: Vec<u64> = not_fixed(&[text]).into_iter().collect();
        assert_eq!(got, vec![7]);
    }

    #[test]
    fn a_repeated_digest_line_counts_once() {
        let issues = vec![bug(1, "crates/core/src/drive.rs", 1)];
        let line = "drive stalls crates/core/src/drive.rs".to_string();
        let lines = vec![(line.clone(), NOW - DAY), (line, NOW - DAY)];
        assert_eq!(find_due("demo", &issues, &lines, NOW).len(), 0, "two items, not three");
    }

    #[test]
    fn ticking_keeps_every_untouched_byte() {
        let body = "Follow-ups\r\n* [ ] a crates/core/src/db.rs:1\r\n* other\r\n  - [ ] b x/y.rs\r\nend";
        let (out, n) = tick_lines(
            body,
            &["a crates/core/src/db.rs:1".to_string(), "b x/y.rs".to_string()],
            7,
        );
        assert_eq!(n, 2);
        assert_eq!(
            out,
            "Follow-ups\r\n* [x] a crates/core/src/db.rs:1 (fixed in #7)\r\n* other\r\n  - [x] b x/y.rs (fixed in #7)\r\nend"
        );
    }
}

#[cfg(test)]
mod lock_tests {
    use super::run;
    use crate::config::RepoConfig;
    use crate::db::Store;
    use crate::host::fake::FakeHost;
    use crate::host::RepoHost;
    use crate::model::{CheckState, HostIssue, HostPr};
    use crate::shed::FakeLaneRunner;
    use anyhow::Result;
    use drover_laws::merge::MayMerge;
    use std::sync::Mutex;

    /// A host that records each listing or create made while the store is locked.
    struct LockProbe<'a> {
        inner: FakeHost,
        store: &'a Mutex<Store>,
        held: Mutex<Vec<&'static str>>,
    }

    impl LockProbe<'_> {
        fn probe(&self, call: &'static str) {
            if self.store.try_lock().is_err() {
                if let Ok(mut held) = self.held.lock() {
                    held.push(call);
                }
            }
        }
    }

    impl RepoHost for LockProbe<'_> {
        fn provider_name(&self) -> &'static str {
            self.inner.provider_name()
        }
        fn list_issues(&self, open_only: bool) -> Result<Vec<HostIssue>> {
            self.probe("list_issues");
            self.inner.list_issues(open_only)
        }
        fn get_issue(&self, number: u64) -> Result<HostIssue> {
            self.inner.get_issue(number)
        }
        fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> Result<HostIssue> {
            self.probe("create_issue");
            self.inner.create_issue(title, body, labels)
        }
        fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
            self.inner.comment_issue(number, body)
        }
        fn edit_issue_body(&self, number: u64, body: &str) -> Result<()> {
            self.inner.edit_issue_body(number, body)
        }
        fn close_issue(&self, number: u64) -> Result<()> {
            self.inner.close_issue(number)
        }
        fn add_labels(&self, number: u64, labels: &[String]) -> Result<()> {
            self.inner.add_labels(number, labels)
        }
        fn list_prs(&self, open_only: bool) -> Result<Vec<HostPr>> {
            self.probe("list_prs");
            self.inner.list_prs(open_only)
        }
        fn list_open_prs(&self) -> Result<Vec<HostPr>> {
            self.probe("list_open_prs");
            self.inner.list_open_prs()
        }
        fn get_pr(&self, number: u64) -> Result<HostPr> {
            self.inner.get_pr(number)
        }
        fn create_pr(&self, title: &str, body: &str, head: &str, base: &str) -> Result<HostPr> {
            self.inner.create_pr(title, body, head, base)
        }
        fn edit_pr(&self, pr_number: u64, title: Option<&str>, body: Option<&str>) -> Result<()> {
            self.inner.edit_pr(pr_number, title, body)
        }
        fn mark_pr_ready(&self, pr_number: u64) -> Result<()> {
            self.inner.mark_pr_ready(pr_number)
        }
        fn pr_diff(&self, number: u64) -> Result<String> {
            self.inner.pr_diff(number)
        }
        fn pr_checks(&self, pr: &HostPr) -> Result<CheckState> {
            self.inner.pr_checks(pr)
        }
        fn post_commit_status(&self, sha: &str, state: &str, context: &str, description: &str) -> Result<()> {
            self.inner.post_commit_status(sha, state, context, description)
        }
        fn merge_pr(&self, target: &crate::model::PendingMerge, grant: &MayMerge) -> Result<()> {
            self.inner.merge_pr(target, grant)
        }
    }

    #[test]
    fn a_run_makes_every_host_call_with_the_store_unlocked() -> Result<()> {
        let store = Mutex::new(Store::open_memory()?);
        let host = LockProbe {
            inner: FakeHost::new(),
            store: &store,
            held: Mutex::new(Vec::new()),
        };
        for n in 1..=3 {
            let _ = host
                .inner
                .create_issue(&format!("bug {n}"), "crates/core/src/drive.rs:1", &["bug".into()])?;
        }
        let cfg = RepoConfig {
            roles: vec!["impl".into(), "rev".into(), "architect".into()],
            ..RepoConfig::default()
        };
        let report = run(
            "demo",
            &cfg,
            &store,
            &host,
            &FakeLaneRunner::new(),
            "test",
            Store::now_ts(),
        )?;
        assert_eq!(report.filed.len(), 1, "{report:?}");
        let held = host.held.lock().map_or_default(|h| h.clone());
        assert!(held.is_empty(), "host calls made under the store lock: {held:?}");
        Ok(())
    }
}
