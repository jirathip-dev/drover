//! Built-in `hotspots` job: bundle qualifying high-churn or conflict-prone source files into at most one weekly
//! summary issue per repo (`hotspots: <repo> week of YYYY-MM-DD`).
//!
//! Each run reads the first-parent log of `origin/<integration>` over the last [`WINDOW_SECS`]. Merges touching more
//! than [`SWEEP_FILES`] files (formatting passes, renames) are skipped, and non-refactorable churn files (lockfiles,
//! manifests, docs, Gatekeeper baselines, `dist/**`) are ignored by default. A source file that still exists at the
//! tip qualifies when it was touched by at least [`MIN_TOUCHES`] merges and at least 25% of counted merges, or when
//! it had merge conflicts or update rounds in the window.
//!
//! Deduplication: at most one open `hotspots: <repo> ...` issue exists at a time. Duplicate runs update the open
//! summary's body when the table changes, or skip when it is unchanged (or when this week's summary was already
//! closed). Hotspots summaries are never auto-queued.

use crate::config::{RepoConfig, ScheduledJobConfig};
use crate::host::RepoHost;
use crate::model::{EventRecord, HostIssue};
use crate::ratchet::job::monday;
use crate::worktree::git_with_auth;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Job name (and `[repo.<r>.job.hotspots]` override key).
pub(crate) const JOB_NAME: &str = "hotspots";
/// How far back merges and conflict events count: 14 days.
pub(crate) const WINDOW_SECS: i64 = 14 * 86_400;
/// The fewest counted merges that make a file hot by churn alone.
pub(crate) const MIN_TOUCHES: usize = 5;
/// Churn share denominator: a file must also be touched in at least 1/4 (25%) of counted merges.
pub(crate) const MIN_SHARE_DIVISOR: usize = 4;
/// A merge touching more files than this is a sweep and is not counted.
pub(crate) const SWEEP_FILES: usize = 40;
/// Title prefix of weekly hotspot summary issues.
pub(crate) const TITLE_PREFIX: &str = "hotspots: ";
/// Event kinds consulted for per-file conflict and update-round signals.
pub(crate) const SIGNAL_EVENT_KINDS: &[&str] = &["update-conflict", "conflict-predicted", "pure-update"];

/// Default run interval: weekly.
pub(crate) const INTERVAL_SECS: u64 = 7 * 86_400;

/// Non-refactorable lockfile and manifest basenames ignored by default.
const IGNORED_BASENAMES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "Cargo.toml",
    "package.json",
];

/// The built-in `hotspots` job config of a repo: weekly and on, overridden key by key by `[repo.<r>.job.hotspots]`.
#[must_use]
pub(crate) fn job_config(cfg: &RepoConfig) -> ScheduledJobConfig {
    let mut job = cfg.job.get(JOB_NAME).cloned().unwrap_or(ScheduledJobConfig {
        kind: JOB_NAME.into(),
        ..ScheduledJobConfig::default()
    });
    job.kind = JOB_NAME.into();
    job.interval_secs = job.interval_secs.or(Some(INTERVAL_SECS));
    job
}

/// Prefix shared by every weekly hotspot summary issue of `repo` (trailing space avoids prefix collisions like
/// `drover` vs `drover-ui`).
#[must_use]
pub(crate) fn repo_title_prefix(repo: &str) -> String {
    format!("{TITLE_PREFIX}{repo} ")
}

/// Weekly summary issue title for `repo` at unix time `now`: `hotspots: <repo> week of YYYY-MM-DD`.
#[must_use]
pub(crate) fn weekly_title(repo: &str, now: i64) -> String {
    format!("{TITLE_PREFIX}{repo} week of {}", monday(now))
}

/// How many touches make a file hot by churn among `counted` merges: at least [`MIN_TOUCHES`] and at least 25% of
/// `counted` merges.
#[must_use]
pub(crate) fn bar(counted: usize) -> usize {
    MIN_TOUCHES.max(counted.div_ceil(MIN_SHARE_DIVISOR))
}

/// `true` for non-refactorable churn files excluded from hotspot summaries by default: lockfiles, manifests, docs,
/// Gatekeeper baselines, and `dist/**` build outputs.
#[must_use]
pub(crate) fn is_ignored(path: &str) -> bool {
    let p = path.strip_prefix("./").unwrap_or(path);
    let base = p.rsplit('/').next().unwrap_or(p);
    if IGNORED_BASENAMES.contains(&base) {
        return true;
    }
    if base.eq_ignore_ascii_case("README.md") || base.eq_ignore_ascii_case("CHANGELOG.md") {
        return true;
    }
    let baseline = crate::needs::gatekeeper_baseline_prefix();
    p.starts_with("docs/") || p.starts_with(&baseline) || p.starts_with("dist/") || p.contains("/dist/")
}

/// One first-parent merge (or direct commit) on the integration branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Merge {
    pub(crate) sha: String,
    /// Commit time, unix seconds.
    pub(crate) at: i64,
    pub(crate) subject: String,
    pub(crate) files: Vec<String>,
}

/// The `git log` format [`parse_log`] reads: a NUL-led `sha<TAB>time<TAB>subject` header, then the file names.
const LOG_FORMAT: &str = "--format=%x00%H%x09%ct%x09%s";

/// Parse `git log --name-only` output in [`LOG_FORMAT`] into merges, newest first as git prints them.
#[must_use]
pub(crate) fn parse_log(log: &str) -> Vec<Merge> {
    let mut merges: Vec<Merge> = Vec::new();
    for line in log.lines() {
        if let Some(header) = line.strip_prefix('\0') {
            let mut parts = header.splitn(3, '\t');
            let sha = parts.next().unwrap_or_default().trim().to_string();
            let at = parts.next().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
            let subject = parts.next().unwrap_or_default().trim().to_string();
            merges.push(Merge {
                sha,
                at,
                subject,
                files: Vec::new(),
            });
        } else if let (false, Some(merge)) = (line.trim().is_empty(), merges.last_mut()) {
            if !merge.files.iter().any(|f| f == line) {
                merge.files.push(line.to_string());
            }
        }
    }
    merges
}

/// Per-file conflict and update-round signals gathered from drover's event log within the window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileSignals {
    pub(crate) conflict_predicted: usize,
    pub(crate) update_rounds: usize,
}

/// Extract per-file conflict-prediction and update-round counts from `events` at or after `cutoff`.
///
/// - `conflict-predicted` increments `conflict_predicted` (drover held an overlapping PR before review).
/// - `pure-update` and `update-conflict` increment `update_rounds` (an update merge touched the file cleanly or with
///   conflicts).
#[must_use]
pub(crate) fn signals_from_events(events: &[EventRecord], cutoff: i64) -> BTreeMap<String, FileSignals> {
    let mut out: BTreeMap<String, FileSignals> = BTreeMap::new();
    for ev in events.iter().filter(|e| e.ts >= cutoff) {
        let Some(arr) = ev.data.get("files").and_then(|v| v.as_array()) else {
            continue;
        };
        let files: BTreeSet<&str> = arr
            .iter()
            .filter_map(|v| v.as_str())
            .filter(|f| !f.is_empty())
            .collect();
        for file in files {
            let entry = out.entry(file.to_string()).or_default();
            match ev.kind.as_str() {
                "conflict-predicted" => {
                    entry.conflict_predicted += 1;
                }
                "update-conflict" | "pure-update" => {
                    entry.update_rounds += 1;
                }
                _ => {}
            }
        }
    }
    out
}

/// One qualifying source file row for the weekly hotspot summary table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Hot {
    pub(crate) file: String,
    /// Counted merges in the window that touched this file.
    pub(crate) merged_prs: usize,
    pub(crate) conflict_predicted: usize,
    pub(crate) update_rounds: usize,
}

/// What the window held.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Window {
    /// Merges counted (sweeps excluded).
    pub(crate) counted: usize,
    /// Sweeps skipped (over [`SWEEP_FILES`] files).
    pub(crate) sweeps: usize,
    /// Minimum touches to qualify by churn alone (`max(MIN_TOUCHES, ceil(counted / 4))`).
    pub(crate) bar: usize,
}

/// Qualifying source files in the window, sorted most-touched (then most-conflicted) first.
///
/// `merges` is the window's log; `tip` the files at the integration tip (deleted/renamed files are excluded);
/// `signals` per-file conflict and update-round counts from drover's event log. Ignored churn files are always
/// skipped, even when they have conflict signals.
#[must_use]
pub(crate) fn find_hot(
    merges: &[Merge],
    tip: &BTreeSet<String>,
    signals: &BTreeMap<String, FileSignals>,
    now: i64,
) -> (Window, Vec<Hot>) {
    let cutoff = now.saturating_sub(WINDOW_SECS);
    let in_window: Vec<&Merge> = merges.iter().filter(|m| m.at >= cutoff).collect();
    let counted: Vec<&Merge> = in_window
        .iter()
        .copied()
        .filter(|m| m.files.len() <= SWEEP_FILES)
        .collect();
    let window = Window {
        counted: counted.len(),
        sweeps: in_window.len().saturating_sub(counted.len()),
        bar: bar(counted.len()),
    };
    let mut touches: BTreeMap<&str, usize> = BTreeMap::new();
    for merge in &counted {
        for file in merge
            .files
            .iter()
            .filter(|f| tip.contains(f.as_str()) && !is_ignored(f))
        {
            *touches.entry(file.as_str()).or_insert(0) += 1;
        }
    }
    for file in signals.keys().filter(|f| tip.contains(f.as_str()) && !is_ignored(f)) {
        touches.entry(file.as_str()).or_insert(0);
    }
    let mut hot: Vec<Hot> = touches
        .into_iter()
        .filter_map(|(file, merged_prs)| {
            let sig = signals.get(file).copied().unwrap_or_default();
            let qualifies = merged_prs >= window.bar || sig.conflict_predicted > 0 || sig.update_rounds > 0;
            qualifies.then(|| Hot {
                file: file.to_string(),
                merged_prs,
                conflict_predicted: sig.conflict_predicted,
                update_rounds: sig.update_rounds,
            })
        })
        .collect();
    hot.sort_by(|a, b| {
        b.merged_prs
            .cmp(&a.merged_prs)
            .then_with(|| b.conflict_predicted.cmp(&a.conflict_predicted))
            .then_with(|| b.update_rounds.cmp(&a.update_rounds))
            .then_with(|| a.file.cmp(&b.file))
    });
    (window, hot)
}

/// The weekly hotspot summary issue body containing a single Markdown table of qualifying source files.
#[must_use]
pub(crate) fn summary_body(integration: &str, window: &Window, hot: &[Hot]) -> String {
    let mut out = format!(
        "Drover's `hotspots` job scanned {counted} merges on `{integration}` in the last 14 days ({sweeps} sweeps over {SWEEP_FILES} files skipped; bar: `>= {MIN_TOUCHES}` merges and `>= 25%` of counted merges, i.e. {bar}, or any merge conflict / update round).\n\n\
         | file | merged PRs | conflict-predicted | update rounds |\n\
         |---|---:|---:|---:|\n",
        counted = window.counted,
        sweeps = window.sweeps,
        bar = window.bar,
    );
    for h in hot {
        out.push_str(&format!(
            "| `{}` | {} | {} | {} |\n",
            h.file, h.merged_prs, h.conflict_predicted, h.update_rounds
        ));
    }
    out.push_str(
        "\n## Ask\nTriage the files above and file targeted split issues for any file where parallel PRs conflict due to mixed responsibilities. Close this summary when done; it is not auto-queued.\n",
    );
    out
}

/// What one weekly `hotspots` run did with the repo's summary issue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum HotspotsAction {
    /// No qualifying source files in the window.
    #[default]
    None,
    /// Filed a new weekly summary issue `(issue number, title)`.
    Filed(u64, String),
    /// Updated the existing open weekly summary issue `(issue number, title)`.
    Updated(u64, String),
    /// Skipped because an existing issue already covers this week's summary `(issue number, title)`.
    Skipped(u64, String),
}

/// What one `hotspots` run did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HotspotsReport {
    pub(crate) window: Window,
    pub(crate) files: usize,
    pub(crate) action: HotspotsAction,
    /// Filing/update error, if any; non-empty marks the run errored so the next tick retries it.
    pub(crate) errors: Vec<String>,
}

impl HotspotsReport {
    #[must_use]
    pub(crate) fn summary(&self) -> String {
        let Window { counted, sweeps, bar } = self.window;
        let head = format!("{counted} merges ({sweeps} sweeps skipped), bar {bar}");
        let errors = if self.errors.is_empty() {
            String::new()
        } else {
            format!("; failed: {}", self.errors.join("; "))
        };
        match &self.action {
            HotspotsAction::None => format!("{head}: no hot files due{errors}"),
            HotspotsAction::Filed(n, title) => {
                format!("{head}: filed #{n} {title} ({} file(s)){errors}", self.files)
            }
            HotspotsAction::Updated(n, title) => {
                format!("{head}: updated #{n} {title} ({} file(s)){errors}", self.files)
            }
            HotspotsAction::Skipped(n, title) => {
                format!(
                    "{head}: skipped; #{n} {title} already covers it ({} file(s)){errors}",
                    self.files
                )
            }
        }
    }
}

/// The ref the job reads: `origin/<integration>`, else the local branch (as [`crate::worktree`] starts job worktrees).
fn integration_ref(cfg: &RepoConfig, cwd: &Path) -> String {
    let remote = format!("origin/{}", cfg.integration);
    if git_with_auth(cfg, &["rev-parse", "--verify", "--quiet", &remote], Some(cwd)).is_ok() {
        remote
    } else {
        cfg.integration.clone()
    }
}

/// The window's merges and the tip's files, read with git in `cwd` (a checkout of the repo).
pub(crate) fn scan(cfg: &RepoConfig, cwd: &Path, now: i64) -> Result<(Vec<Merge>, BTreeSet<String>)> {
    let range = integration_ref(cfg, cwd);
    let since = format!("--since=@{}", now.saturating_sub(WINDOW_SECS));
    let log = git_with_auth(
        cfg,
        &[
            "-c",
            "core.quotePath=false",
            "log",
            &range,
            "--first-parent",
            "--diff-merges=first-parent",
            "--name-only",
            &since,
            LOG_FORMAT,
        ],
        Some(cwd),
    )?;
    let tip = git_with_auth(
        cfg,
        &["-c", "core.quotePath=false", "ls-tree", "-r", "--name-only", &range],
        Some(cwd),
    )?;
    Ok((parse_log(&log), tip.lines().map(ToString::to_string).collect()))
}

/// Find the newest open `hotspots: <repo> ...` issue, if any.
fn find_open_summary<'a>(repo: &str, issues: &'a [HostIssue]) -> Option<&'a HostIssue> {
    let prefix = repo_title_prefix(repo);
    issues
        .iter()
        .filter(|i| i.state.eq_ignore_ascii_case("open") && i.title.starts_with(&prefix))
        .max_by_key(|i| i.number)
}

/// Find a closed summary issue with the exact current week's title, if any.
fn find_closed_week<'a>(title: &str, issues: &'a [HostIssue]) -> Option<&'a HostIssue> {
    issues
        .iter()
        .filter(|i| !i.state.eq_ignore_ascii_case("open") && i.title == title)
        .max_by_key(|i| i.number)
}

/// Run the `hotspots` job for `repo` at `now` over the checkout at `cwd`, filing or updating at most one weekly
/// summary issue (never auto-queued).
pub(crate) fn run(
    repo: &str,
    cfg: &RepoConfig,
    host: &dyn RepoHost,
    cwd: &Path,
    events: &[EventRecord],
    now: i64,
) -> Result<HotspotsReport> {
    let (merges, tip) = scan(cfg, cwd, now)?;
    let signals = signals_from_events(events, now.saturating_sub(WINDOW_SECS));
    let (window, due) = find_hot(&merges, &tip, &signals, now);
    let mut report = HotspotsReport {
        window,
        files: due.len(),
        action: HotspotsAction::None,
        errors: Vec::new(),
    };
    if due.is_empty() {
        return Ok(report);
    }
    let issues = host.list_all_issues()?;
    let title = weekly_title(repo, now);
    let body = summary_body(&cfg.integration, &window, &due);

    if let Some(open) = find_open_summary(repo, &issues) {
        if open.body.trim() == body.trim() {
            report.action = HotspotsAction::Skipped(open.number, open.title.clone());
        } else {
            match host.edit_issue_body(open.number, &body) {
                Ok(()) => report.action = HotspotsAction::Updated(open.number, open.title.clone()),
                Err(e) => report.errors.push(format!("#{}: {e:#}", open.number)),
            }
        }
        return Ok(report);
    }

    if let Some(closed) = find_closed_week(&title, &issues) {
        report.action = HotspotsAction::Skipped(closed.number, closed.title.clone());
        return Ok(report);
    }

    let labels = [crate::rethink::architect_label(cfg)];
    match host.create_issue(&title, &body, &labels) {
        Ok(issue) => report.action = HotspotsAction::Filed(issue.number, issue.title),
        Err(e) => report.errors.push(format!("{title}: {e:#}")),
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::fake::FakeHost;
    use serde_json::json;
    use std::process::Command;

    // 2026-12-20 (Sunday) -> week of 2026-12-14 (Monday).
    const NOW: i64 = 1_797_760_800;
    const DAY: i64 = 86_400;

    fn merge(n: usize, at: i64, files: &[&str]) -> Merge {
        Merge {
            sha: format!("{n:040}"),
            at,
            subject: format!("merge {n}"),
            files: files.iter().map(ToString::to_string).collect(),
        }
    }

    fn tip(files: &[&str]) -> BTreeSet<String> {
        files.iter().map(ToString::to_string).collect()
    }

    fn event(ts: i64, kind: &str, files: &[&str]) -> EventRecord {
        EventRecord {
            seq: 1,
            ts,
            repo: "demo".into(),
            issue: Some(1),
            kind: kind.into(),
            actor: "test".into(),
            data: json!({ "files": files }),
        }
    }

    /// Five merges touching `big.rs` within the window, one also `small.rs`.
    fn five_on_big() -> Vec<Merge> {
        let mut out: Vec<Merge> = (1..=5).map(|n| merge(n, NOW - DAY, &["src/big.rs"])).collect();
        out.push(merge(6, NOW - DAY, &["src/small.rs"]));
        out
    }

    #[test]
    fn parses_git_log_headers_and_files() {
        let log = "\0aaaa\t100\tMerge PR #1: one\n\nsrc/a.rs\nsrc/b.rs\n\0bbbb\t90\tdirect\n\nsrc/a.rs\n";
        let merges = parse_log(log);
        assert_eq!(merges.len(), 2);
        assert_eq!(merges.first().map(|m| m.subject.as_str()), Some("Merge PR #1: one"));
        assert_eq!(merges.first().map(|m| m.files.len()), Some(2));
        assert_eq!(merges.get(1).map(|m| (m.sha.as_str(), m.at)), Some(("bbbb", 90)));
    }

    #[test]
    fn ignores_lockfiles_manifests_docs_baselines_and_dist() {
        for ignored in [
            "Cargo.lock",
            "web/Cargo.lock",
            "package-lock.json",
            "apps/web/package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "Cargo.toml",
            "crates/core/Cargo.toml",
            "package.json",
            "packages/ui/package.json",
            "README.md",
            "crates/core/README.md",
            "CHANGELOG.md",
            "docs/jobs.md",
            "docs/architecture/ratchet-jobs/adr.md",
            ".gatekeeper/baseline/rust-complexity.txt",
            ".gatekeeper/baseline/rust-dead-code.txt",
            "dist/bundle.js",
            "web/dist/assets/index.js",
        ] {
            assert!(is_ignored(ignored), "expected `{ignored}` to be ignored");
        }
        for kept in [
            "crates/core/src/drive.rs",
            "src/distribution.rs",
            "crates/core/src/hotspots.rs",
            ".gatekeeper/config.toml",
            "web/src/App.tsx",
        ] {
            assert!(!is_ignored(kept), "expected `{kept}` to be kept");
        }
    }

    #[test]
    fn bar_enforces_five_merges_and_quarter_share() {
        assert_eq!(bar(0), MIN_TOUCHES);
        assert_eq!(bar(6), MIN_TOUCHES);
        assert_eq!(bar(20), MIN_TOUCHES);
        assert_eq!(bar(21), 6);
        assert_eq!(bar(40), 10);
    }

    #[test]
    fn requires_five_merges_and_twenty_five_percent_share_or_conflict_signals() {
        let merges = five_on_big();
        let files = tip(&["src/big.rs", "src/small.rs", "src/conflicted.rs", "Cargo.lock"]);
        let none = BTreeMap::new();

        // 5 of 6 merges (83% >= 25% and >= 5): qualifies.
        let (window, hot) = find_hot(&merges, &files, &none, NOW);
        assert_eq!(
            window,
            Window {
                counted: 6,
                sweeps: 0,
                bar: 5
            }
        );
        assert_eq!(
            hot,
            vec![Hot {
                file: "src/big.rs".into(),
                merged_prs: 5,
                conflict_predicted: 0,
                update_rounds: 0,
            }]
        );

        // Add 15 unrelated merges -> 5 of 21 merges (23.8% < 25%): no longer qualifies by churn alone.
        let mut busy = merges;
        busy.extend((7..=21).map(|n| merge(n, NOW - DAY, &["src/other.rs"])));
        let (window, hot) = find_hot(&busy, &files, &none, NOW);
        assert_eq!((window.counted, window.bar), (21, 6));
        assert!(hot.is_empty(), "{hot:?}");

        // A conflict or update round qualifies a source file even below the churn bar, while ignored files stay out.
        let mut sigs = BTreeMap::new();
        sigs.insert(
            "src/conflicted.rs".into(),
            FileSignals {
                conflict_predicted: 1,
                update_rounds: 2,
            },
        );
        sigs.insert(
            "Cargo.lock".into(),
            FileSignals {
                conflict_predicted: 9,
                update_rounds: 9,
            },
        );
        let (_, hot) = find_hot(&busy, &files, &sigs, NOW);
        assert_eq!(
            hot,
            vec![Hot {
                file: "src/conflicted.rs".into(),
                merged_prs: 0,
                conflict_predicted: 1,
                update_rounds: 2,
            }]
        );
    }

    #[test]
    fn sweeps_old_merges_and_deleted_files_do_not_count() {
        let wide: Vec<String> = (0..=SWEEP_FILES).map(|n| format!("src/f{n}.rs")).collect();
        let mut wide_refs: Vec<&str> = wide.iter().map(String::as_str).collect();
        wide_refs.push("src/big.rs");
        let mut merges: Vec<Merge> = (1..=4)
            .map(|n| merge(n, NOW - DAY, &["src/big.rs", "src/gone.rs"]))
            .collect();
        merges.push(merge(5, NOW - DAY, &wide_refs));
        merges.push(merge(6, NOW - 15 * DAY, &["src/big.rs"]));
        merges.push(merge(7, NOW - DAY, &["src/gone.rs"]));
        let (window, hot) = find_hot(&merges, &tip(&["src/big.rs"]), &BTreeMap::new(), NOW);
        assert_eq!((window.counted, window.sweeps), (5, 1));
        assert_eq!(hot, Vec::<Hot>::new());
    }

    #[test]
    fn signals_from_events_counts_windowed_conflicts_and_update_rounds() {
        let cutoff = NOW - WINDOW_SECS;
        let events = vec![
            event(NOW - DAY, "update-conflict", &["src/a.rs", "src/a.rs", "src/b.rs"]),
            event(NOW - 2 * DAY, "conflict-predicted", &["src/a.rs"]),
            event(NOW - 2 * DAY, "pure-update", &["src/b.rs", "src/c.rs"]),
            // Outside window: ignored.
            event(cutoff - 1, "update-conflict", &["src/old.rs"]),
        ];
        let sigs = signals_from_events(&events, cutoff);
        assert_eq!(
            sigs.get("src/a.rs"),
            Some(&FileSignals {
                conflict_predicted: 1,
                update_rounds: 1,
            })
        );
        assert_eq!(
            sigs.get("src/b.rs"),
            Some(&FileSignals {
                conflict_predicted: 0,
                update_rounds: 2,
            })
        );
        assert_eq!(
            sigs.get("src/c.rs"),
            Some(&FileSignals {
                conflict_predicted: 0,
                update_rounds: 1,
            })
        );
        assert_eq!(sigs.get("src/old.rs"), None);
    }

    #[test]
    fn summary_body_renders_single_markdown_table() {
        let window = Window {
            counted: 10,
            sweeps: 1,
            bar: 5,
        };
        let hot = vec![
            Hot {
                file: "src/busy.rs".into(),
                merged_prs: 6,
                conflict_predicted: 2,
                update_rounds: 3,
            },
            Hot {
                file: "src/big.rs".into(),
                merged_prs: 5,
                conflict_predicted: 0,
                update_rounds: 0,
            },
        ];
        let body = summary_body("staging", &window, &hot);
        assert!(body.contains("| file | merged PRs | conflict-predicted | update rounds |"));
        assert!(body.contains("| `src/busy.rs` | 6 | 2 | 3 |"));
        assert!(body.contains("| `src/big.rs` | 5 | 0 | 0 |"));
        assert!(body.contains("not auto-queued"));
    }

    #[test]
    fn job_is_weekly_by_default_and_overridable() -> Result<()> {
        let job = job_config(&RepoConfig::default());
        assert_eq!(
            (job.interval(), job.enabled, job.kind.as_str()),
            (INTERVAL_SECS, true, JOB_NAME)
        );
        let off: RepoConfig = toml::from_str("provider = \"anvil\"\nslug = \"d\"\n[job.hotspots]\nenabled = false\n")?;
        let job = job_config(&off);
        assert_eq!(
            (job.interval(), job.enabled, job.kind.as_str()),
            (INTERVAL_SECS, false, JOB_NAME)
        );
        let hourly: RepoConfig =
            toml::from_str("provider = \"anvil\"\nslug = \"d\"\n[job.hotspots]\ninterval_secs = 3600\n")?;
        assert_eq!(
            (job_config(&hourly).interval(), job_config(&hourly).enabled),
            (3600, true)
        );
        Ok(())
    }

    fn git(dir: &Path, args: &[&str]) -> Result<()> {
        let out = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", crate::tests::test_git_config())
            .args(args)
            .current_dir(dir)
            .output()?;
        anyhow::ensure!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    fn commit_files(dir: &Path, files: &[&str], n: usize, at: i64) -> Result<()> {
        for file in files {
            let path = dir.join(file);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, format!("{n}\n"))?;
        }
        git(dir, &["add", "-A"])?;
        let date = format!("@{at} +0000");
        let out = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", crate::tests::test_git_config())
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
            ])
            .arg(format!("change {n}"))
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .current_dir(dir)
            .output()?;
        anyhow::ensure!(out.status.success(), "commit: {}", String::from_utf8_lossy(&out.stderr));
        Ok(())
    }

    fn setup_hotspots_repo(tag: &str) -> Result<(std::path::PathBuf, RepoConfig)> {
        let root = std::env::temp_dir().join(format!("drover-hotspots-{tag}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root)?;
        git(&root, &["init", "-q", "-b", "staging"])?;
        for n in 1..=5 {
            commit_files(
                &root,
                &[
                    "src/big.rs",
                    "Cargo.lock",
                    "Cargo.toml",
                    "README.md",
                    "docs/jobs.md",
                    ".gatekeeper/baseline/rust-complexity.txt",
                    "dist/app.js",
                ],
                n,
                NOW - DAY + i64::try_from(n)?,
            )?;
        }
        commit_files(&root, &["src/small.rs"], 6, NOW - DAY + 10)?;
        let cfg = RepoConfig {
            integration: "staging".into(),
            ..RepoConfig::default()
        };
        Ok((root, cfg))
    }

    #[test]
    fn run_bundles_into_one_weekly_summary_and_skips_ignored_files() -> Result<()> {
        let (root, cfg) = setup_hotspots_repo("bundle")?;
        let host = FakeHost::new();
        // Another repo's open summary must not deduplicate against `demo`.
        let _other = host.create_issue("hotspots: demo-ui week of 2026-12-14", "other", &[])?;
        let events = vec![
            event(NOW - DAY, "conflict-predicted", &["src/small.rs", "Cargo.lock"]),
            event(NOW - DAY, "pure-update", &["src/small.rs", "Cargo.lock"]),
            event(NOW - DAY, "update-conflict", &["src/small.rs"]),
        ];

        let first = run("demo", &cfg, &host, &root, &events, NOW)?;
        assert_eq!((first.window.counted, first.files), (6, 2));
        let HotspotsAction::Filed(issue_num, ref title) = first.action else {
            anyhow::bail!("expected Filed, got {:?}", first.action);
        };
        assert_eq!(title, "hotspots: demo week of 2026-12-14");
        let filed = host.get_issue(issue_num)?;
        assert_eq!(filed.labels, vec!["architect".to_string()]);
        assert!(filed.body.contains("| `src/big.rs` | 5 | 0 | 0 |"), "{}", filed.body);
        assert!(filed.body.contains("| `src/small.rs` | 1 | 1 | 2 |"), "{}", filed.body);
        for excluded in [
            "Cargo.lock",
            "Cargo.toml",
            "README.md",
            "docs/jobs.md",
            "baseline",
            "dist/",
        ] {
            assert!(!filed.body.contains(excluded), "{excluded} leaked into {}", filed.body);
        }
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn run_updates_open_summary_and_skips_closed_same_week() -> Result<()> {
        let (root, cfg) = setup_hotspots_repo("dedup")?;
        let host = FakeHost::new();
        let events = vec![event(NOW - DAY, "update-conflict", &["src/small.rs"])];

        let first = run("demo", &cfg, &host, &root, &events, NOW)?;
        let HotspotsAction::Filed(issue_num, _) = first.action else {
            anyhow::bail!("expected Filed, got {:?}", first.action);
        };
        // Duplicate run with identical findings skips without opening a second issue.
        let dup = run("demo", &cfg, &host, &root, &events, NOW)?;
        assert_eq!(
            dup.action,
            HotspotsAction::Skipped(issue_num, "hotspots: demo week of 2026-12-14".into())
        );
        assert_eq!(host.list_all_issues()?.len(), 1);

        // Next week while still open: updates the existing open issue instead of opening a second one.
        commit_files(&root, &["src/big.rs"], 7, NOW + DAY)?;
        let updated = run("demo", &cfg, &host, &root, &events, NOW + 7 * DAY)?;
        assert_eq!(
            updated.action,
            HotspotsAction::Updated(issue_num, "hotspots: demo week of 2026-12-14".into())
        );
        assert!(host.get_issue(issue_num)?.body.contains("| `src/big.rs` | 6 | 0 | 0 |"));
        assert_eq!(host.list_all_issues()?.len(), 1);

        // Once closed, a duplicate run in the same week skips; next week files a fresh weekly summary.
        host.close_issue(issue_num)?;
        let same_week = run("demo", &cfg, &host, &root, &events, NOW)?;
        assert_eq!(
            same_week.action,
            HotspotsAction::Skipped(issue_num, "hotspots: demo week of 2026-12-14".into())
        );
        let next_week = run("demo", &cfg, &host, &root, &events, NOW + 7 * DAY)?;
        let HotspotsAction::Filed(next_num, ref next_title) = next_week.action else {
            anyhow::bail!("expected new week Filed, got {:?}", next_week.action);
        };
        assert_ne!(next_num, issue_num);
        assert_eq!(next_title, "hotspots: demo week of 2026-12-21");
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }
}
