use super::DriveReport;
use crate::db::StoreAccess;
use crate::git_push::{folder_stays_inside, is_plain_inside};
use crate::host::RepoHost;
use serde_json::json;
use std::path::Path;

pub(crate) const LANE_BODY: &str = crate::needs::path(crate::needs::Need::PrBody);
pub(crate) const GATE_BODY: &str = "target/gatekeeper/pr-body.md";
pub(crate) const GATE_DIR: &str = "target/gatekeeper/";
pub(crate) const GATE_SEEN: &str = "target/gatekeeper/pr-body.seen.md";
pub(crate) const LIVE_GATE_BODY: &str = "target/gatekeeper/pr-body.live.md";
pub(crate) const FAILED_BODY: &str = "target/gatekeeper/pr-body.failed.md";
pub(crate) const EARLY_BODY: &str = "target/gatekeeper/pr-body.early.md";
pub(super) const HUMANS_HEADING: &str = "## For humans";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneBody {
    /// The worktree-relative file it came from.
    pub source: &'static str,
    pub body: String,
}

pub(super) fn digest(body: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(body.trim().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(super) fn status(
    cfg: &crate::config::RepoConfig,
    host: &dyn RepoHost,
    worktrees: &dyn super::WorktreeManager,
    entry: &crate::model::QueueEntry,
    pr: &crate::model::HostPr,
    busy: bool,
) -> crate::model::CheckState {
    use crate::model::CheckState;
    let checks = if cfg.uses_host_ci() {
        let runs = host.pr_check_runs(pr).unwrap_or_default();
        match crate::host::evaluate_check_runs(&runs, &cfg.remote.required_checks) {
            CheckState::None => CheckState::Pending,
            other => other,
        }
    } else {
        let runs = host.pr_check_runs(pr).unwrap_or_default();
        let own = crate::host::evaluate_drover_check_runs(&runs);
        match crate::host::evaluate_check_runs(&runs, &[]) {
            _ if cfg.check_cmd.is_some() => own,
            CheckState::Fail => CheckState::Fail,
            all if own == CheckState::Pass => all,
            _ => own,
        }
    };
    if checks != CheckState::Fail
        || busy
        || cfg.provider != crate::config::ProviderKind::Anvil
        || cfg.paused
        || pr.draft
        || !pr.same_repo
        || pr.base_branch != cfg.integration
        || pr.head_sha.is_empty()
        || entry.pr_number != Some(pr.number)
        || entry.head_sha.as_deref() != Some(pr.head_sha.as_str())
        || pr.issue.is_some_and(|i| i != entry.issue)
    {
        return checks;
    }
    let changed = match entry.workflow.failed_input.as_ref().filter(|f| f.matches(pr)) {
        Some(failure) => {
            let pending = worktrees
                .issue_worktree(&entry.repo, cfg, entry.issue)
                .is_some_and(|cwd| {
                    candidates(&cwd)
                        .iter()
                        .any(|b| !failure.tried(&digest(&b.body), &fingerprint(&cwd, b)))
                });
            pending
                || failure.body_digest != digest(&pr.body)
                || (entry.stage == crate::model::IssueStage::Fix && entry.lane.is_none())
                || super::checks::is_errored(entry)
        }
        None => legacy_recheck(entry, pr),
    };
    if changed {
        CheckState::None
    } else {
        checks
    }
}

fn legacy_recheck(entry: &crate::model::QueueEntry, pr: &crate::model::HostPr) -> bool {
    entry.failed_heads.contains(&pr.head_sha) && !entry.workflow.checked_input.as_ref().is_some_and(|c| c.matches(pr))
}

fn is_stale(cwd: &Path, found: &LaneBody, failure: Option<&crate::model::FailedInput>, live: &str) -> bool {
    failure.is_some_and(|f| {
        f.refused.contains(&fingerprint(cwd, found)) || (digest(&found.body) == f.body_digest && f.body_digest != live)
    })
}

pub(super) fn unpublished(
    cwd: &Path,
    pr: &crate::model::HostPr,
    previous: Option<&crate::model::FailedInput>,
) -> Option<String> {
    let failure = previous.filter(|f| f.matches(pr));
    let live = digest(&pr.body);
    candidates(cwd)
        .into_iter()
        .find(|found| digest(&found.body) != live && !is_stale(cwd, found, failure, &live))
        .map(|found| found.body)
}

pub(super) fn sync_for_check(
    cfg: &crate::config::RepoConfig,
    host: &dyn RepoHost,
    cwd: &Path,
    pr: &crate::model::HostPr,
    previous: Option<&crate::model::FailedInput>,
    retry: bool,
    warnings: &mut Vec<String>,
) -> (Sync, Vec<String>) {
    let failure = previous.filter(|f| f.matches(pr));
    let live = digest(&pr.body);
    let mut held = Vec::new();
    let mut fresh = None;
    for found in candidates(cwd) {
        let stale = is_stale(cwd, &found, failure, &live);
        if digest(&found.body) == live {
            spend(cwd, &found, false, warnings);
        } else if !stale {
            fresh = fresh.or(Some(found));
        } else if !spend(cwd, &found, true, warnings) {
            held.push(fingerprint(cwd, &found));
        }
    }
    let sync = sync_found(cfg, host, cwd, pr.number, &pr.body, fresh, retry, warnings);
    if let Sync::Failed {
        pending: Some(left), ..
    } = &sync
    {
        held.push(left.clone());
    }
    (sync, held)
}

pub(super) fn gate_command(cfg: &crate::config::RepoConfig, configured: &str) -> String {
    let wrapper = crate::needs::gatekeeper_check_cmd();
    let names = cfg.private_names_env();
    if !names.is_empty() && configured == format!("DROVER_PRIVATE_NAMES={names} {wrapper}") {
        wrapper
    } else {
        configured.to_string()
    }
}

fn read_trimmed(cwd: &Path, rel: &str) -> Option<String> {
    let path = cwd.join(rel);
    let raw = is_plain_inside(cwd, &path).then(|| std::fs::read_to_string(&path).ok());
    raw.flatten().map(|b| b.trim().to_string())
}

fn leads_out() -> std::io::Error {
    std::io::Error::other("it is a link out of the worktree")
}

pub(super) fn write(cwd: &Path, rel: &str, body: &str) -> std::io::Result<()> {
    let path = cwd.join(rel);
    if !is_plain_inside(cwd, &path) {
        return Err(leads_out());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)
}

fn discard(cwd: &Path, rel: &str, warnings: &mut Vec<String>) {
    let path = cwd.join(rel);
    let gone = if folder_stays_inside(cwd, &path) {
        std::fs::remove_file(&path)
    } else {
        Err(leads_out())
    };
    match gone {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => warnings.push(format!("{rel} not removed ({e})")),
        Ok(()) | Err(_) => {}
    }
}

pub(super) fn keep(cwd: &Path, body: &str, warnings: &mut Vec<String>) {
    if let Err(err) = write(cwd, LANE_BODY, body) {
        warnings.push(format!(
            "the cloud lane's PR body could not be written to {LANE_BODY}: {err}"
        ));
    }
}

fn modified(cwd: &Path, rel: &str) -> Option<std::time::SystemTime> {
    std::fs::metadata(cwd.join(rel)).and_then(|m| m.modified()).ok()
}

fn stamp_seen(cwd: &Path) -> std::io::Result<()> {
    let at = std::fs::metadata(cwd.join(GATE_BODY))?.modified()?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(cwd.join(GATE_SEEN))?
        .set_modified(at)
}

fn gate_rewritten(cwd: &Path, body: &str) -> bool {
    match read_trimmed(cwd, GATE_SEEN) {
        Some(seen) if seen == body => match (modified(cwd, GATE_BODY), modified(cwd, GATE_SEEN)) {
            (Some(gate), Some(seen)) => gate != seen,
            _ => false,
        },
        _ => true,
    }
}

fn candidates(cwd: &Path) -> Vec<LaneBody> {
    let lane = read_trimmed(cwd, LANE_BODY)
        .filter(|b| !b.is_empty())
        .map(|body| LaneBody {
            source: LANE_BODY,
            body,
        });
    let gate = read_trimmed(cwd, GATE_BODY)
        .filter(|b| b.contains(HUMANS_HEADING) && gate_rewritten(cwd, b))
        .map(|body| LaneBody {
            source: GATE_BODY,
            body,
        });
    lane.into_iter().chain(gate).collect()
}

#[cfg(test)]
fn untried(cwd: &Path) -> Option<LaneBody> {
    candidates(cwd).into_iter().next()
}

pub(super) fn fingerprint(cwd: &Path, found: &LaneBody) -> String {
    let body = digest(&found.body);
    match modified(cwd, found.source).and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()) {
        Some(at) => format!("{body}@{}", at.as_nanos()),
        None => body,
    }
}

fn spend(cwd: &Path, found: &LaneBody, keep: bool, warnings: &mut Vec<String>) -> bool {
    let mut warn = |what: &str, rel: &str, e: std::io::Error| {
        warnings.push(format!(
            "{rel} not {what} ({e}): the same body may be tried again next run"
        ));
    };
    if found.source == LANE_BODY {
        let spent = if keep {
            write(cwd, FAILED_BODY, &found.body).and_then(|()| std::fs::remove_file(cwd.join(LANE_BODY)))
        } else {
            std::fs::remove_file(cwd.join(LANE_BODY))
        };
        match spent {
            Ok(()) => true,
            Err(e) => {
                warn("removed", LANE_BODY, e);
                false
            }
        }
    } else {
        let noted = match write(cwd, GATE_SEEN, &found.body).and_then(|()| stamp_seen(cwd)) {
            Ok(()) => true,
            Err(e) => {
                warn("written", GATE_SEEN, e);
                false
            }
        };
        if keep {
            if let Err(e) = write(cwd, FAILED_BODY, &found.body) {
                warnings.push(format!("{FAILED_BODY} not written ({e})"));
            }
        }
        noted
    }
}

pub(super) fn spend_opened(cwd: &Path, opened: &str, warnings: &mut Vec<String>) {
    let lane = candidates(cwd).into_iter().find(|found| found.source == LANE_BODY);
    if let Some(found) = lane.filter(|found| opened.trim().ends_with(&found.body)) {
        spend(cwd, &found, false, warnings);
    }
}

#[derive(Debug)]
pub(crate) enum Sync {
    Unchanged,
    Pushed(LaneBody),
    Failed {
        from: LaneBody,
        error: String,
        pending: Option<String>,
    },
    Deferred {
        from: LaneBody,
        error: String,
    },
}

impl Sync {
    pub(crate) fn body<'a>(&'a self, live: &'a str) -> &'a str {
        match self {
            Self::Pushed(b) => &b.body,
            Self::Unchanged | Self::Failed { .. } | Self::Deferred { .. } => live,
        }
    }

    pub(crate) fn gate_file(&self) -> &'static str {
        match self {
            Self::Failed { from, .. } | Self::Deferred { from, .. } if from.source == GATE_BODY => LIVE_GATE_BODY,
            Self::Unchanged | Self::Pushed(_) | Self::Failed { .. } | Self::Deferred { .. } => GATE_BODY,
        }
    }

    pub(crate) fn write_gate_file(&self, cwd: &Path, body: &str, warnings: &mut Vec<String>) -> &'static str {
        let mut rel = self.gate_file();
        if rel == GATE_BODY {
            match write(cwd, GATE_SEEN, body)
                .and_then(|()| write(cwd, GATE_BODY, body))
                .and_then(|()| stamp_seen(cwd))
            {
                Ok(()) => return GATE_BODY,
                Err(e) => {
                    warnings.push(format!(
                        "{GATE_SEEN} not written ({e}): the gate reads {LIVE_GATE_BODY}"
                    ));
                    discard(cwd, GATE_BODY, warnings);
                    rel = LIVE_GATE_BODY;
                }
            }
        }
        if let Err(e) = write(cwd, rel, body) {
            warnings.push(format!("{rel} not written for the gate ({e})"));
            discard(cwd, rel, warnings);
        }
        rel
    }
}

#[cfg(test)]
pub(crate) fn sync(host: &dyn RepoHost, cwd: &Path, pr_number: u64, live: &str, warnings: &mut Vec<String>) -> Sync {
    let cfg = crate::config::RepoConfig::default();
    sync_found(&cfg, host, cwd, pr_number, live, untried(cwd), false, warnings)
}

fn sync_found(
    cfg: &crate::config::RepoConfig,
    host: &dyn RepoHost,
    cwd: &Path,
    pr_number: u64,
    live: &str,
    found: Option<LaneBody>,
    retry: bool,
    warnings: &mut Vec<String>,
) -> Sync {
    let Some(found) = found else {
        if read_trimmed(cwd, LANE_BODY).is_some_and(|b| b.is_empty()) {
            if let Err(e) = std::fs::remove_file(cwd.join(LANE_BODY)) {
                warnings.push(format!("blank {LANE_BODY} not removed ({e})"));
            }
        }
        return Sync::Unchanged;
    };
    if found.body == live.trim() {
        spend(cwd, &found, false, warnings);
        return Sync::Unchanged;
    }
    let clean = crate::git_push::ensure_clean_pr_text(cfg, None, Some(&found.body));
    let scanned = clean.is_ok();
    match clean.and_then(|()| host.edit_pr(pr_number, None, Some(&found.body))) {
        Ok(()) => {
            spend(cwd, &found, false, warnings);
            Sync::Pushed(found)
        }
        Err(e) if retry && scanned && crate::host::is_temporary(&e) => Sync::Deferred {
            from: found,
            error: format!("{e:#}"),
        },
        Err(e) => {
            let pending = (!spend(cwd, &found, true, warnings)).then(|| fingerprint(cwd, &found));
            Sync::Failed {
                from: found,
                error: format!("{e:#}"),
                pending,
            }
        }
    }
}

pub(super) fn report_warnings(repo_name: &str, issue: u64, warnings: Vec<String>, report: &mut DriveReport) {
    let lines = warnings
        .into_iter()
        .map(|w| format!("{repo_name}#{issue}: PR body: {w}"));
    report.actions.extend(lines);
}

pub(super) fn record(
    store: StoreAccess<'_>,
    repo_name: &str,
    issue: u64,
    actor: &str,
    sync: &Sync,
    pr_number: u64,
    report: &mut DriveReport,
) {
    let (kind, data, line) = match sync {
        Sync::Unchanged => return,
        Sync::Pushed(b) => (
            "pr-body-synced",
            json!({"pr": pr_number, "source": b.source}),
            format!("PR #{pr_number} body updated from {}", b.source),
        ),
        Sync::Failed { from, error, .. } => (
            "pr-body-sync-failed",
            json!({"pr": pr_number, "source": from.source, "error": error}),
            format!(
                "PR #{pr_number} body update from {} failed: {error} (kept in {FAILED_BODY}; write the file again \
                 to retry)",
                from.source
            ),
        ),
        Sync::Deferred { from, error } => (
            "pr-body-sync-failed",
            json!({"pr": pr_number, "source": from.source, "error": error, "retry": true}),
            format!(
                "PR #{pr_number} body update from {} failed: {error} (it is tried again)",
                from.source
            ),
        ),
    };
    report.actions.push(format!("{repo_name}#{issue}: {line}"));
    if let Err(e) = store.with(|s| s.append_event(repo_name, Some(issue), kind, actor, &data)) {
        report
            .actions
            .push(format!("{repo_name}#{issue}: {kind} event not recorded: {e:#}"));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        read_trimmed, record, sync, untried, write, LaneBody, Sync, EARLY_BODY, FAILED_BODY, GATE_BODY, GATE_SEEN,
        LANE_BODY, LIVE_GATE_BODY,
    };
    use crate::db::{Store, StoreAccess};
    use crate::drive::DriveReport;
    use crate::host::fake::FakeHost;
    use crate::host::RepoHost;
    use crate::scratch::ScratchDir;
    use anyhow::Result;
    use std::path::Path;

    fn worktree(name: &str) -> Result<ScratchDir> {
        let dir = ScratchDir::new(name)?;
        std::fs::create_dir_all(dir.join(".drover"))?;
        std::fs::create_dir_all(dir.join("target/gatekeeper"))?;
        Ok(dir)
    }

    fn lane_body(cwd: &Path, live: &str) -> Option<LaneBody> {
        untried(cwd).filter(|found| found.body != live.trim())
    }

    fn put(dir: &Path, rel: &str, body: &str) -> Result<()> {
        Ok(std::fs::write(dir.join(rel), body)?)
    }

    #[test]
    fn no_file_or_an_empty_one_is_no_body() -> Result<()> {
        let dir = worktree("none")?;
        assert_eq!(lane_body(&dir, "Fixes #1"), None);
        put(&dir, LANE_BODY, "  \n")?;
        assert_eq!(lane_body(&dir, "Fixes #1"), None);
        Ok(())
    }

    #[test]
    fn a_body_file_that_links_out_is_never_read_or_written() -> Result<()> {
        let outside = ScratchDir::new("body-host")?;
        let host_file = outside.join("file.md");
        let text = "## For humans\nhost only";
        for rel in [LANE_BODY, GATE_BODY, GATE_SEEN, LIVE_GATE_BODY, FAILED_BODY, EARLY_BODY] {
            let dir = worktree("body-link")?;
            std::fs::write(&host_file, text)?;
            std::os::unix::fs::symlink(&host_file, dir.join(rel))?;
            assert_eq!(read_trimmed(&dir, rel), None, "{rel}");
            assert!(write(&dir, rel, "new").is_err(), "{rel}");
            let mut warnings = Vec::new();
            Sync::Unchanged.write_gate_file(&dir, "live", &mut warnings);
            assert_eq!(untried(&dir), None, "{rel}");
            assert_eq!(std::fs::read_to_string(&host_file)?, text, "{rel}");
        }
        let dir = ScratchDir::new("body-link-dir")?;
        std::fs::remove_file(&host_file)?;
        std::os::unix::fs::symlink(&*outside, dir.join("target"))?;
        std::os::unix::fs::symlink(outside.join("gone"), dir.join(".drover"))?;
        let mut warnings = Vec::new();
        Sync::Unchanged.write_gate_file(&dir, "live", &mut warnings);
        assert!(warnings.iter().any(|w| w.contains("link out")), "{warnings:?}");
        assert!(write(&dir, LANE_BODY, "new").is_err());
        assert_eq!(std::fs::read_dir(&*outside)?.count(), 0, "no folder is made outside");
        Ok(())
    }

    #[test]
    fn the_lane_file_wins_over_the_gate_file() -> Result<()> {
        let dir = worktree("lane")?;
        put(&dir, LANE_BODY, "Fixes #1\n\nlane body\n")?;
        put(&dir, GATE_BODY, "## For humans\ngate body")?;
        let want = LaneBody {
            source: LANE_BODY,
            body: "Fixes #1\n\nlane body".into(),
        };
        assert_eq!(lane_body(&dir, "Fixes #1"), Some(want));
        Ok(())
    }

    #[test]
    fn a_gate_file_counts_only_with_a_for_humans_part() -> Result<()> {
        let dir = worktree("gate")?;
        put(&dir, GATE_BODY, "Fixes #1\nno heading")?;
        assert_eq!(lane_body(&dir, "Fixes #1"), None);
        put(&dir, GATE_BODY, "Fixes #1\n## For humans\nplain words")?;
        assert_eq!(lane_body(&dir, "Fixes #1").map(|b| b.source), Some(GATE_BODY));
        Ok(())
    }

    #[test]
    fn a_body_equal_to_the_live_one_is_not_pushed() -> Result<()> {
        let dir = worktree("same")?;
        put(&dir, GATE_BODY, "## For humans\nsame\n")?;
        assert_eq!(lane_body(&dir, "## For humans\nsame"), None);
        put(&dir, LANE_BODY, "## For humans\nsame")?;
        assert_eq!(lane_body(&dir, "\n## For humans\nsame\n"), None);
        Ok(())
    }

    #[test]
    fn a_body_with_a_secret_never_reaches_the_host() -> Result<()> {
        let dir = worktree("leak")?;
        let host = FakeHost::new();
        let pr = host.create_pr("t", "Fixes #1", "drover/issue-1", "staging")?;
        let secret = format!("{}{}", concat!("gh", "p_"), "1234567890abcdefghij1234");
        put(&dir, LANE_BODY, &format!("Fixes #1\n{secret}"))?;
        let leaky = sync(&host, &dir, pr.number, &pr.body, &mut Vec::new());
        assert!(
            matches!(&leaky, Sync::Failed { error, .. } if error.contains("in PR body:2") && !error.contains(&secret))
        );
        assert!(host.with_state(|s| s.pr_edits.is_empty())?);
        Ok(())
    }

    #[test]
    fn sync_pushes_the_body_or_reports_the_refusal() -> Result<()> {
        let dir = worktree("sync")?;
        let host = FakeHost::new();
        let pr = host.create_pr("t", "Fixes #1", "drover/issue-1", "staging")?;
        assert!(matches!(
            sync(&host, &dir, pr.number, &pr.body, &mut Vec::new()),
            Sync::Unchanged
        ));

        put(&dir, GATE_BODY, "Fixes #1\n## For humans\nnew")?;
        let pushed = sync(&host, &dir, pr.number, &pr.body, &mut Vec::new());
        assert_eq!(pushed.body("old"), "Fixes #1\n## For humans\nnew");
        assert_eq!(pushed.gate_file(), GATE_BODY);
        assert_eq!(host.get_pr(pr.number)?.body, "Fixes #1\n## For humans\nnew");
        assert_eq!(host.get_pr(pr.number)?.title, "t", "the title is kept");

        host.with_state(|s| s.fail_update_pr.insert(pr.number))?;
        put(&dir, GATE_BODY, "Fixes #1\n## For humans\nnewer")?;
        let failed = sync(&host, &dir, pr.number, "Fixes #1", &mut Vec::new());
        assert!(matches!(&failed, Sync::Failed { error, .. } if error.contains("refused")));
        assert_eq!(failed.body("Fixes #1"), "Fixes #1");
        assert_eq!(failed.gate_file(), LIVE_GATE_BODY, "the lane's gate file is kept");
        assert_eq!(
            std::fs::read_to_string(dir.join(FAILED_BODY))?,
            "Fixes #1\n## For humans\nnewer"
        );
        assert!(
            matches!(
                sync(&host, &dir, pr.number, "Fixes #1", &mut Vec::new()),
                Sync::Unchanged
            ),
            "a refused body is tried once, not every run"
        );

        put(&dir, LANE_BODY, "lane")?;
        assert_eq!(
            sync(&host, &dir, pr.number, "Fixes #1", &mut Vec::new()).gate_file(),
            GATE_BODY
        );
        assert!(!dir.join(LANE_BODY).exists(), "a refused lane file is spent");
        assert_eq!(
            std::fs::read_to_string(dir.join(FAILED_BODY))?,
            "lane",
            "and its body kept"
        );
        Ok(())
    }

    #[test]
    fn a_body_file_equal_to_the_live_one_is_spent() -> Result<()> {
        let dir = worktree("equal")?;
        let host = FakeHost::new();
        let pr = host.create_pr("t", "## For humans\nsame", "drover/issue-1", "staging")?;
        put(&dir, LANE_BODY, "## For humans\nsame\n")?;
        assert!(matches!(
            sync(&host, &dir, pr.number, &pr.body, &mut Vec::new()),
            Sync::Unchanged
        ));
        assert!(!dir.join(LANE_BODY).exists(), "an equal lane file is spent");

        host.edit_pr(pr.number, None, Some("## For humans\nedited by hand"))?;
        let live = host.get_pr(pr.number)?.body;
        assert!(matches!(
            sync(&host, &dir, pr.number, &live, &mut Vec::new()),
            Sync::Unchanged
        ));
        assert_eq!(host.get_pr(pr.number)?.body, "## For humans\nedited by hand");

        put(&dir, GATE_BODY, "## For humans\nedited by hand")?;
        assert!(matches!(
            sync(&host, &dir, pr.number, &live, &mut Vec::new()),
            Sync::Unchanged
        ));
        host.edit_pr(pr.number, None, Some("## For humans\nedited again"))?;
        let live = host.get_pr(pr.number)?.body;
        assert!(matches!(
            sync(&host, &dir, pr.number, &live, &mut Vec::new()),
            Sync::Unchanged
        ));
        assert_eq!(host.get_pr(pr.number)?.body, "## For humans\nedited again");

        put(&dir, LANE_BODY, " \n")?;
        assert!(matches!(
            sync(&host, &dir, pr.number, &live, &mut Vec::new()),
            Sync::Unchanged
        ));
        assert!(!dir.join(LANE_BODY).exists(), "a blank lane file is removed");
        Ok(())
    }

    #[test]
    fn an_unwritable_seen_file_moves_the_gate_copy_aside() -> Result<()> {
        let dir = worktree("unwritable")?;
        std::fs::create_dir_all(dir.join(GATE_SEEN))?;
        let mut warnings = Vec::new();
        let rel = Sync::Unchanged.write_gate_file(&dir, "## For humans\nold live", &mut warnings);
        assert_eq!(rel, LIVE_GATE_BODY);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(lane_body(&dir, "## For humans\nnew live"), None);
        Ok(())
    }

    #[test]
    fn a_spent_body_file_never_overwrites_a_later_host_edit() -> Result<()> {
        let dir = worktree("stale")?;
        let host = FakeHost::new();
        let pr = host.create_pr("t", "Fixes #1", "drover/issue-1", "staging")?;

        put(&dir, LANE_BODY, "## For humans\nfrom the lane")?;
        let run1 = sync(&host, &dir, pr.number, &pr.body, &mut Vec::new());
        assert!(matches!(run1, Sync::Pushed(_)));
        assert!(!dir.join(LANE_BODY).exists(), "the pushed lane file is spent");
        assert_eq!(
            run1.write_gate_file(&dir, run1.body(&pr.body), &mut Vec::new()),
            GATE_BODY
        );

        host.edit_pr(pr.number, None, Some("## For humans\nedited by hand"))?;
        let live = host.get_pr(pr.number)?.body;
        assert!(matches!(
            sync(&host, &dir, pr.number, &live, &mut Vec::new()),
            Sync::Unchanged
        ));
        assert_eq!(host.get_pr(pr.number)?.body, "## For humans\nedited by hand");

        put(&dir, GATE_BODY, "## For humans\nnew from the lane")?;
        assert!(matches!(
            sync(&host, &dir, pr.number, &live, &mut Vec::new()),
            Sync::Pushed(_)
        ));
        assert_eq!(
            std::fs::read_to_string(dir.join(GATE_SEEN))?,
            "## For humans\nnew from the lane"
        );
        host.edit_pr(pr.number, None, Some("## For humans\nedited again"))?;
        let live = host.get_pr(pr.number)?.body;
        assert!(matches!(
            sync(&host, &dir, pr.number, &live, &mut Vec::new()),
            Sync::Unchanged
        ));
        Ok(())
    }

    #[test]
    fn a_gate_rewrite_with_unchanged_text_still_counts() -> Result<()> {
        let dir = worktree("same-text")?;
        let host = FakeHost::new();
        let pr = host.create_pr("t", "## For humans\nold", "drover/issue-1", "staging")?;
        assert_eq!(
            Sync::Unchanged.write_gate_file(&dir, &pr.body, &mut Vec::new()),
            GATE_BODY
        );
        host.edit_pr(pr.number, None, Some("## For humans\nedited by hand"))?;
        let live = host.get_pr(pr.number)?.body;
        assert!(matches!(
            sync(&host, &dir, pr.number, &live, &mut Vec::new()),
            Sync::Unchanged
        ));

        put(&dir, GATE_BODY, "## For humans\nold")?;
        let later = std::fs::metadata(dir.join(GATE_SEEN))?.modified()? + std::time::Duration::from_secs(2);
        std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join(GATE_BODY))?
            .set_modified(later)?;
        assert!(matches!(
            sync(&host, &dir, pr.number, &live, &mut Vec::new()),
            Sync::Pushed(_)
        ));
        assert_eq!(host.get_pr(pr.number)?.body, "## For humans\nold");

        host.edit_pr(pr.number, None, Some("## For humans\nedited again"))?;
        let live = host.get_pr(pr.number)?.body;
        assert!(matches!(
            sync(&host, &dir, pr.number, &live, &mut Vec::new()),
            Sync::Unchanged
        ));
        assert_eq!(host.get_pr(pr.number)?.body, "## For humans\nedited again");
        Ok(())
    }

    #[test]
    fn drives_own_gate_copy_is_not_a_lane_body() -> Result<()> {
        let dir = worktree("own-copy")?;
        assert_eq!(
            Sync::Unchanged.write_gate_file(&dir, "## For humans\nold live", &mut Vec::new()),
            GATE_BODY
        );
        assert_eq!(lane_body(&dir, "## For humans\nnew live"), None);
        Ok(())
    }

    #[test]
    fn an_unstored_sync_event_is_reported_not_fatal() -> Result<()> {
        let dir = worktree("record")?;
        let store = Store::open(&dir.join("drover.db"))?;
        let reader = store
            .reader()?
            .ok_or_else(|| anyhow::anyhow!("no reader for a file store"))?;
        let pushed = Sync::Pushed(LaneBody {
            source: LANE_BODY,
            body: "b".into(),
        });
        let mut report = DriveReport::default();
        record(StoreAccess::Direct(&reader), "demo", 1, "test", &pushed, 2, &mut report);
        assert_eq!(report.actions.len(), 2, "{:?}", report.actions);
        assert!(report
            .actions
            .iter()
            .any(|a| a.contains("pr-body-synced event not recorded")));
        Ok(())
    }
}
