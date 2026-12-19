//! Built-in `hotspots` job: a file many recent merges touched becomes one architect issue to split it.
//!
//! When parallel lanes keep editing the same monolithic file, their PRs conflict and land one after another. Each
//! run reads the first-parent log of `origin/<integration>` over the last [`WINDOW_SECS`]. Merges touching more
//! than [`SWEEP_FILES`] files (formatting passes, renames) are skipped. A file that still exists at the tip and was
//! touched by at least [`bar`] of the remaining merges gets one `hotspot: <repo> <file>` issue, labelled for the
//! architect stage, asking for a split along its responsibility boundaries.
//!
//! Deduplication: a file with an open hotspot issue is never filed again. After a closed one, only merges newer than
//! that issue count, so a split that just landed is not refiled on the churn that led to it.

use crate::config::{RepoConfig, ScheduledJobConfig};
use crate::host::RepoHost;
use crate::model::HostIssue;
use crate::worktree::git_with_auth;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Job name (and `[repo.<r>.job.hotspots]` override key).
pub(crate) const JOB_NAME: &str = "hotspots";
/// How far back merges count: 14 days.
pub(crate) const WINDOW_SECS: i64 = 14 * 86_400;
/// The fewest counted merges that make a file hot.
pub(crate) const MIN_TOUCHES: usize = 5;
/// The bar rises to one in this many counted merges on a busy repo.
pub(crate) const BAR_SHARE: usize = 20;
/// A merge touching more files than this is a sweep and is not counted.
pub(crate) const SWEEP_FILES: usize = 40;
/// Title prefix of hotspot issues.
pub(crate) const TITLE_PREFIX: &str = "hotspot: ";

/// Default run interval: weekly.
pub(crate) const INTERVAL_SECS: u64 = 7 * 86_400;

/// The built-in `hotspots` job config of a repo: weekly and on, overridden key by key by `[repo.<r>.job.hotspots]`.
#[must_use]
pub(crate) fn job_config(cfg: &RepoConfig) -> ScheduledJobConfig {
    let mut job = cfg.job.get(JOB_NAME).cloned().unwrap_or(ScheduledJobConfig {
        kind: JOB_NAME.into(),
        interval_secs: None,
        cmd: None,
        prompt: None,
        enabled: true,
        ratchet: false,
        playbook: None,
    });
    job.kind = JOB_NAME.into();
    job.interval_secs = job.interval_secs.or(Some(INTERVAL_SECS));
    job
}

#[must_use]
pub(crate) fn hotspot_title(repo: &str, file: &str) -> String {
    format!("{TITLE_PREFIX}{repo} {file}")
}

/// How many touches make a file hot among `counted` merges: [`MIN_TOUCHES`], or one in [`BAR_SHARE`] if higher.
#[must_use]
pub(crate) fn bar(counted: usize) -> usize {
    MIN_TOUCHES.max(counted / BAR_SHARE)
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

impl Merge {
    fn short_sha(&self) -> &str {
        self.sha.get(..10).unwrap_or(&self.sha)
    }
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

/// A file touched by the bar or more counted merges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Hot {
    pub(crate) file: String,
    /// The counted merges that touched it, newest first.
    pub(crate) merges: Vec<Merge>,
}

/// What the window held.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Window {
    /// Merges counted (sweeps excluded).
    pub(crate) counted: usize,
    /// Sweeps skipped (over [`SWEEP_FILES`] files).
    pub(crate) sweeps: usize,
    /// Touches that made a file hot.
    pub(crate) bar: usize,
}

/// When each hotspot title last got an issue, and whether one with it is open.
#[derive(Debug, Default)]
struct Filed {
    open: BTreeSet<String>,
    /// Latest `created_at` of a closed issue per title (`i64::MAX` when the host gave no time: never refile).
    closed_at: BTreeMap<String, i64>,
}

impl Filed {
    fn of(issues: &[HostIssue]) -> Self {
        let mut filed = Self::default();
        for i in issues.iter().filter(|i| i.title.starts_with(TITLE_PREFIX)) {
            if i.state.eq_ignore_ascii_case("open") {
                filed.open.insert(i.title.clone());
            } else {
                let at = if i.created_at > 0 { i.created_at } else { i64::MAX };
                let latest = filed.closed_at.entry(i.title.clone()).or_insert(at);
                *latest = (*latest).max(at);
            }
        }
        filed
    }
}

/// Every hot file of `repo` due an issue, most-touched first.
///
/// `merges` is the window's log; `tip` the files at the integration tip (a deleted or renamed file is not hot);
/// `issues` every issue of the repo, open and closed, for deduplication.
#[must_use]
pub(crate) fn find_hot(
    repo: &str,
    merges: &[Merge],
    tip: &BTreeSet<String>,
    issues: &[HostIssue],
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
    let filed = Filed::of(issues);
    let mut touched: BTreeMap<&str, Vec<Merge>> = BTreeMap::new();
    for merge in &counted {
        for file in merge.files.iter().filter(|f| tip.contains(f.as_str())) {
            touched.entry(file.as_str()).or_default().push((*merge).clone());
        }
    }
    let mut hot: Vec<Hot> = touched
        .into_iter()
        .filter_map(|(file, list)| {
            let title = hotspot_title(repo, file);
            if filed.open.contains(&title) {
                return None;
            }
            let since = filed.closed_at.get(&title).copied().unwrap_or(i64::MIN);
            let list: Vec<Merge> = list.into_iter().filter(|m| m.at > since).collect();
            (list.len() >= window.bar).then(|| Hot {
                file: file.to_string(),
                merges: list,
            })
        })
        .collect();
    hot.sort_by(|a, b| b.merges.len().cmp(&a.merges.len()).then_with(|| a.file.cmp(&b.file)));
    (window, hot)
}

/// The hotspot issue body for one hot file.
#[must_use]
pub(crate) fn issue_body(hot: &Hot, window: &Window) -> String {
    let list: Vec<String> = hot
        .merges
        .iter()
        .map(|m| format!("- `{}` {}", m.short_sha(), m.subject))
        .collect();
    format!(
        "Drover's `hotspots` job found `{file}` touched by {n} of the {counted} merges on the integration branch in the last 14 days (the bar is {bar}; {sweeps} sweeps over {SWEEP_FILES} files not counted). When parallel lanes all edit one file, their PRs conflict and land one at a time.\n\n## Merges\n{list}\n\n## Ask\nSplit `{file}` along clean responsibility boundaries so that unrelated changes land in different files. Name the pieces and what each one owns, move each piece's tests with it, and keep behaviour unchanged. Splitting a file that the merges above touched for one shared reason (a registry, a shared enum) does not help, so say so and close this issue instead.",
        file = hot.file,
        n = hot.merges.len(),
        counted = window.counted,
        bar = window.bar,
        sweeps = window.sweeps,
        list = list.join("\n"),
    )
}

/// What one `hotspots` run did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HotspotsReport {
    pub(crate) window: Window,
    /// `(issue number, file)` of each hotspot issue filed.
    pub(crate) filed: Vec<(u64, String)>,
    /// Files whose filing failed; the rest of the run went on. Non-empty marks the run errored, so it is retried.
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
        if self.filed.is_empty() {
            return format!("{head}: no hot file due{errors}");
        }
        let filed: Vec<String> = self.filed.iter().map(|(n, f)| format!("#{n} {f}")).collect();
        format!("{head}: filed {}{errors}", filed.join(", "))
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

/// Run the `hotspots` job for `repo` at `now` over the checkout at `cwd`, filing one issue per hot file due.
///
/// A failed scan or issue listing fails the run; one failed filing is recorded in [`HotspotsReport::errors`] and
/// the rest go on.
pub(crate) fn run(repo: &str, cfg: &RepoConfig, host: &dyn RepoHost, cwd: &Path, now: i64) -> Result<HotspotsReport> {
    let (merges, tip) = scan(cfg, cwd, now)?;
    let issues = host.list_all_issues()?;
    let (window, due) = find_hot(repo, &merges, &tip, &issues, now);
    let mut report = HotspotsReport {
        window,
        ..HotspotsReport::default()
    };
    let labels = [crate::rethink::architect_label(cfg)];
    for h in &due {
        match host.create_issue(&hotspot_title(repo, &h.file), &issue_body(h, &window), &labels) {
            Ok(issue) => report.filed.push((issue.number, h.file.clone())),
            Err(e) => report.errors.push(format!("{}: {e:#}", h.file)),
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::fake::FakeHost;
    use std::process::Command;

    const NOW: i64 = 1_800_000_000;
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

    fn issue(number: u64, title: &str, state: &str, created_at: i64) -> HostIssue {
        HostIssue {
            number,
            title: title.into(),
            body: String::new(),
            state: state.into(),
            labels: vec![],
            url: String::new(),
            created_at,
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
    fn a_file_in_five_merges_is_hot_and_four_is_not() {
        let merges = five_on_big();
        let (window, hot) = find_hot("demo", &merges, &tip(&["src/big.rs", "src/small.rs"]), &[], NOW);
        assert_eq!(
            window,
            Window {
                counted: 6,
                sweeps: 0,
                bar: 5
            }
        );
        assert_eq!(
            hot.iter().map(|h| h.file.as_str()).collect::<Vec<_>>(),
            vec!["src/big.rs"]
        );

        let four = merges.get(1..).unwrap_or_default();
        assert_eq!(
            find_hot("demo", four, &tip(&["src/big.rs"]), &[], NOW).1,
            Vec::<Hot>::new()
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
        let (window, hot) = find_hot("demo", &merges, &tip(&["src/big.rs"]), &[], NOW);
        assert_eq!((window.counted, window.sweeps), (5, 1));
        assert_eq!(hot, Vec::<Hot>::new());
    }

    #[test]
    fn the_bar_rises_with_a_busy_window() {
        assert_eq!(bar(0), MIN_TOUCHES);
        assert_eq!(bar(100), MIN_TOUCHES);
        assert_eq!(bar(200), 10);
    }

    #[test]
    fn an_open_issue_blocks_refiling_and_a_closed_one_resets_the_count() {
        let merges = five_on_big();
        let files = tip(&["src/big.rs"]);
        let title = hotspot_title("demo", "src/big.rs");

        let open = [issue(9, &title, "open", NOW - 30 * DAY)];
        assert_eq!(find_hot("demo", &merges, &files, &open, NOW).1, Vec::<Hot>::new());

        // Closed after the merges: the split landed, so their churn does not refile it.
        let closed = [issue(9, &title, "closed", NOW - DAY / 2)];
        assert_eq!(find_hot("demo", &merges, &files, &closed, NOW).1, Vec::<Hot>::new());

        // Closed before them: five new merges make it hot again.
        let old = [issue(9, &title, "closed", NOW - 2 * DAY)];
        assert_eq!(find_hot("demo", &merges, &files, &old, NOW).1.len(), 1);

        // Another repo's issue for the same path does not count.
        let other = [issue(9, &hotspot_title("other", "src/big.rs"), "open", NOW)];
        assert_eq!(find_hot("demo", &merges, &files, &other, NOW).1.len(), 1);
    }

    #[test]
    fn hot_files_sort_most_touched_first() {
        let mut merges = five_on_big();
        merges.extend((7..=12).map(|n| merge(n, NOW - DAY, &["src/busy.rs"])));
        let (_, hot) = find_hot("demo", &merges, &tip(&["src/big.rs", "src/busy.rs"]), &[], NOW);
        assert_eq!(
            hot.iter().map(|h| h.file.as_str()).collect::<Vec<_>>(),
            vec!["src/busy.rs", "src/big.rs"]
        );
    }

    #[test]
    fn job_is_weekly_by_default_and_overridable() -> Result<()> {
        let job = job_config(&RepoConfig::default());
        assert_eq!(
            (job.interval(), job.enabled, job.kind.as_str()),
            (INTERVAL_SECS, true, JOB_NAME)
        );
        // A key left out of the override keeps the weekly default.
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
        let out = Command::new("git").args(args).current_dir(dir).output()?;
        anyhow::ensure!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    fn commit_file(dir: &Path, file: &str, n: usize, at: i64) -> Result<()> {
        std::fs::write(dir.join(file), format!("{n}\n"))?;
        git(dir, &["add", "-A"])?;
        let date = format!("@{at} +0000");
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m"])
            .arg(format!("change {n}"))
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .current_dir(dir)
            .output()?;
        anyhow::ensure!(out.status.success(), "commit: {}", String::from_utf8_lossy(&out.stderr));
        Ok(())
    }

    #[test]
    fn run_reads_the_integration_log_and_files_one_deduplicated_issue() -> Result<()> {
        let root = std::env::temp_dir().join(format!("drover-hotspots-test-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root)?;
        git(&root, &["init", "-q", "-b", "staging"])?;
        for n in 1..=5 {
            commit_file(&root, "big.rs", n, NOW - DAY + i64::try_from(n)?)?;
        }
        commit_file(&root, "small.rs", 6, NOW - DAY + 10)?;
        let cfg = RepoConfig {
            integration: "staging".into(),
            ..RepoConfig::default()
        };
        let host = FakeHost::new();

        let report = run("demo", &cfg, &host, &root, NOW)?;
        assert_eq!(report.window.counted, 6);
        assert_eq!(report.filed.len(), 1, "{}", report.summary());
        let filed = host.list_all_issues()?;
        let only = filed.first().ok_or_else(|| anyhow::anyhow!("no issue filed"))?;
        assert_eq!(only.title, "hotspot: demo big.rs");
        assert_eq!(only.labels, vec!["architect".to_string()]);
        assert!(
            only.body.contains("change 5") && only.body.contains("## Ask"),
            "{}",
            only.body
        );

        // The open issue stops the next run from filing it again.
        assert_eq!(run("demo", &cfg, &host, &root, NOW)?.filed, Vec::new());
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }
}
