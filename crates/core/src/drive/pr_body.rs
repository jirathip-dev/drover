//! Lane-written PR bodies: before a check run, drive pushes a PR body file the lane wrote in its worktree to the
//! host, so a `core/pr-body` gate reads the body the lane meant (its `## For humans` part and current head sha).
//!
//! A file is tried once per write, whatever comes of it: drive removes [`LANE_BODY`] (moving it to [`FAILED_BODY`]
//! when the host refused it), and remembers in [`GATE_SEEN`] what it last put in, pushed from or tried from
//! [`GATE_BODY`]. A file that already equals the live body is spent the same way. So a file left over from an
//! earlier run never overwrites a later edit of the PR body on the host. [`GATE_SEEN`] also carries
//! [`GATE_BODY`]'s modification time, so a lane rewrite of [`GATE_BODY`] counts even when its text is unchanged.

use super::DriveReport;
use crate::db::StoreAccess;
use crate::host::RepoHost;
use serde_json::json;
use std::path::Path;

/// The file a lane writes the whole PR body to. Any non-empty body here is tried, then the file is removed.
pub(crate) const LANE_BODY: &str = crate::needs::path(crate::needs::Need::PrBody);
/// The file `./.gatekeeper/run check --pr-body` reads. Drive writes the live body here before each gatekeeper run,
/// so a body that differs from what drive last left here (see [`GATE_SEEN`]) was written by the lane since.
pub(crate) const GATE_BODY: &str = "target/gatekeeper/pr-body.md";
/// The directory drive keeps every gatekeeper body file in; nothing in it is the lane's work.
pub(crate) const GATE_DIR: &str = "target/gatekeeper/";
/// Drive's copy of the body it last wrote to [`GATE_BODY`] or pushed (or tried) from it, stamped with
/// [`GATE_BODY`]'s modification time at that point (see [`stamp_seen`]).
pub(crate) const GATE_SEEN: &str = "target/gatekeeper/pr-body.seen.md";
/// Where the live body goes for the gate when [`GATE_BODY`] can't be used: after a failed push from it, so the
/// lane's file stays for it to read this run, or when [`GATE_SEEN`] can't be written.
pub(crate) const LIVE_GATE_BODY: &str = "target/gatekeeper/pr-body.live.md";
/// A copy of a body the host refused, so the lane's words are kept after its file is spent.
pub(crate) const FAILED_BODY: &str = "target/gatekeeper/pr-body.failed.md";
/// What a gatekeeper PR body file must contain before drive treats it as a body the lane meant to publish.
const HUMANS_HEADING: &str = "## For humans";

/// A PR body the lane wrote that drive has not tried yet.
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
    let checks = host.pr_checks(pr).unwrap_or(CheckState::None);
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
    // A failed input recorded for another head (the PR moved away and back) says nothing about this one: the head
    // falls back to the legacy rule, which rechecks it once. A check that errored (in the worker or while publishing)
    // left no result, so the recheck it was dispatched for is still owed.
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

/// Whether a failed head with no recorded failed input for it (a failure from before inputs were recorded, a head
/// whose last local check passed while another check fails, or a head the PR left and came back to) gets one local recheck: only when that head was never
/// checked with a recorded input. Whatever the evidence (a pending lane body, a direct host edit, or none), the gate
/// judges it; the input the recheck records bounds it to once.
fn legacy_recheck(entry: &crate::model::QueueEntry, pr: &crate::model::HostPr) -> bool {
    entry.failed_heads.contains(&pr.head_sha) && !entry.workflow.checked_input.as_ref().is_some_and(|c| c.matches(pr))
}

/// [`sync`] for a check of `pr`, except that a file equal to the live body is spent and passed over, and every
/// pending body file already tried for the `previous` failed input
/// (the body it failed with while the host now has another, or the very file left from a refused push) is spent
/// again, not pushed, and the first file that is not stale is pushed instead. Each file is judged on its own, so a
/// stale [`LANE_BODY`] never hides a correction in [`GATE_BODY`]. Also returns the [`fingerprint`] of every
/// held or refused file still in place, so the check records it and the file stays held after the check fails with
/// another body; a file spent here leaves no trace, so a lane that writes the same body again is heard.
pub(super) fn sync_for_check(
    host: &dyn RepoHost,
    cwd: &Path,
    pr: &crate::model::HostPr,
    previous: Option<&crate::model::FailedInput>,
    warnings: &mut Vec<String>,
) -> (Sync, Vec<String>) {
    let failure = previous.filter(|f| f.matches(pr));
    let live = digest(&pr.body);
    let mut held = Vec::new();
    let mut fresh = None;
    for found in candidates(cwd) {
        let body = digest(&found.body);
        let stale = failure.is_some_and(|f| {
            f.refused.contains(&fingerprint(cwd, &found)) || (body == f.body_digest && f.body_digest != live)
        });
        if body == live {
            spend(cwd, &found, false, warnings);
        } else if !stale {
            fresh = fresh.or(Some(found));
        } else if !spend(cwd, &found, true, warnings) {
            held.push(fingerprint(cwd, &found));
        }
    }
    let sync = sync_found(host, cwd, pr.number, &pr.body, fresh, warnings);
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
    std::fs::read_to_string(cwd.join(rel))
        .ok()
        .map(|b| b.trim().to_string())
}

fn write(cwd: &Path, rel: &str, body: &str) -> std::io::Result<()> {
    let path = cwd.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)
}

fn modified(cwd: &Path, rel: &str) -> Option<std::time::SystemTime> {
    std::fs::metadata(cwd.join(rel)).and_then(|m| m.modified()).ok()
}

/// Give [`GATE_SEEN`] the modification time [`GATE_BODY`] has now, so a later write to [`GATE_BODY`] shows as a
/// rewrite even when it puts back the same text.
fn stamp_seen(cwd: &Path) -> std::io::Result<()> {
    let at = std::fs::metadata(cwd.join(GATE_BODY))?.modified()?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(cwd.join(GATE_SEEN))?
        .set_modified(at)
}

/// Whether [`GATE_BODY`] was written since drive last noted it: its text differs from [`GATE_SEEN`], or its
/// modification time differs from the one [`stamp_seen`] gave [`GATE_SEEN`].
fn gate_rewritten(cwd: &Path, body: &str) -> bool {
    match read_trimmed(cwd, GATE_SEEN) {
        Some(seen) if seen == body => match (modified(cwd, GATE_BODY), modified(cwd, GATE_SEEN)) {
            (Some(gate), Some(seen)) => gate != seen,
            _ => false,
        },
        _ => true,
    }
}

/// Every untried body in the lane worktree `cwd`, [`LANE_BODY`] first: [`LANE_BODY`] when non-empty, and
/// [`GATE_BODY`] when it has a `## For humans` part and was written since drive last noted it there
/// ([`gate_rewritten`]).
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

/// The untried body a plain [`sync`] pushes: the first of [`candidates`].
#[cfg(test)]
fn untried(cwd: &Path) -> Option<LaneBody> {
    candidates(cwd).into_iter().next()
}

/// One write of `found`'s file: the body's [`digest`] and the file's modification time. A refused or held file
/// that drive could not spend keeps its fingerprint, while a lane writing the same body again gives a new one.
pub(super) fn fingerprint(cwd: &Path, found: &LaneBody) -> String {
    let body = digest(&found.body);
    match modified(cwd, found.source).and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()) {
        Some(at) => format!("{body}@{}", at.as_nanos()),
        None => body,
    }
}

/// Mark `found` as tried so no later run pushes it: [`LANE_BODY`] is removed, or moved to [`FAILED_BODY`] when
/// `keep` (a refused push); a [`GATE_BODY`] is noted in [`GATE_SEEN`], and copied to [`FAILED_BODY`] when `keep`.
/// Returns whether the file is spent; when not, it is still in place for a later run to find.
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

/// What a sync did before a check run.
#[derive(Debug)]
pub(crate) enum Sync {
    /// No lane body to push: the live body stands.
    Unchanged,
    /// The lane's body is now the PR's body.
    Pushed(LaneBody),
    /// The host refused the edit: the live body stands, and the lane's body is kept in [`FAILED_BODY`].
    /// `pending` is the [`fingerprint`] of the refused file when drive could not spend it.
    Failed {
        from: LaneBody,
        error: String,
        pending: Option<String>,
    },
}

impl Sync {
    /// The body the PR has after the sync.
    pub(crate) fn body<'a>(&'a self, live: &'a str) -> &'a str {
        match self {
            Self::Pushed(b) => &b.body,
            Self::Unchanged | Self::Failed { .. } => live,
        }
    }

    /// The worktree-relative file the gate reads the body from: [`LIVE_GATE_BODY`] after a failed push of
    /// [`GATE_BODY`], so drive's copy of the live body does not overwrite what the lane wrote this run.
    pub(crate) fn gate_file(&self) -> &'static str {
        match self {
            Self::Failed { from, .. } if from.source == GATE_BODY => LIVE_GATE_BODY,
            Self::Unchanged | Self::Pushed(_) | Self::Failed { .. } => GATE_BODY,
        }
    }

    /// Write `body` for the gate to [`Self::gate_file`] in `cwd`. For [`GATE_BODY`], [`GATE_SEEN`] is written
    /// first and then stamped with the new file's time, so the copy is not taken for a new lane body next run; if
    /// any of that fails, [`GATE_BODY`] is removed and the gate reads [`LIVE_GATE_BODY`] instead. Returns the file
    /// the gate should read; write errors go to `warnings`.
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
                    match std::fs::remove_file(cwd.join(GATE_BODY)) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => warnings.push(format!("{GATE_BODY} not removed ({e})")),
                    }
                    rel = LIVE_GATE_BODY;
                }
            }
        }
        if let Err(e) = write(cwd, rel, body) {
            warnings.push(format!("{rel} not written for the gate ({e})"));
        }
        rel
    }
}

/// Push the lane's untried PR body (see [`untried`]) for PR `pr_number` from worktree `cwd` when it differs
/// from the live body `live`. The body's file is spent whatever comes of it (see [`spend`]), and so is a file that
/// already equals `live` or a blank [`LANE_BODY`]. Files that can't be spent are named in `warnings`.
#[cfg(test)]
pub(crate) fn sync(host: &dyn RepoHost, cwd: &Path, pr_number: u64, live: &str, warnings: &mut Vec<String>) -> Sync {
    sync_found(host, cwd, pr_number, live, untried(cwd), warnings)
}

/// [`sync`] with the body file `found` already chosen.
fn sync_found(
    host: &dyn RepoHost,
    cwd: &Path,
    pr_number: u64,
    live: &str,
    found: Option<LaneBody>,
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
    match host.edit_pr(pr_number, None, Some(&found.body)) {
        Ok(()) => {
            spend(cwd, &found, false, warnings);
            Sync::Pushed(found)
        }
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

/// Record what the sync did: an event and a report line when it pushed or failed. An event that can't be stored
/// becomes a report line instead of stopping the drive: the push itself already happened.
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
    use super::{record, sync, untried, LaneBody, Sync, FAILED_BODY, GATE_BODY, GATE_SEEN, LANE_BODY, LIVE_GATE_BODY};
    use crate::db::{Store, StoreAccess};
    use crate::drive::DriveReport;
    use crate::host::fake::FakeHost;
    use crate::host::RepoHost;
    use anyhow::Result;
    use std::path::{Path, PathBuf};

    fn worktree(name: &str) -> Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("drv-pr-body-{}-{name}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(dir.join(".drover"))?;
        std::fs::create_dir_all(dir.join("target/gatekeeper"))?;
        Ok(dir)
    }

    /// The body a sync would push from `cwd`: the untried one, when it differs from `live`.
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

    /// Drive copies the live body into the gate file each run: that copy is not a new body to push.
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

    /// Review finding 1 (round 5): a lane file that already equals the live body is spent, so a later host edit
    /// can't make it look new and get overwritten by it. A blank lane file is removed too.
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

        // The same for a gate file the lane wrote equal to the live body.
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

    /// Review finding 5 (round 5): when drive can't note its gate copy in `GATE_SEEN`, the gate reads the live copy
    /// from `LIVE_GATE_BODY` instead, so `GATE_BODY` never holds an unnoted copy that looks like a lane body later.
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

    /// A body file from an earlier run must not overwrite a later edit of the PR on the host (`drover prs edit`).
    #[test]
    fn a_spent_body_file_never_overwrites_a_later_host_edit() -> Result<()> {
        let dir = worktree("stale")?;
        let host = FakeHost::new();
        let pr = host.create_pr("t", "Fixes #1", "drover/issue-1", "staging")?;

        // Run 1: the lane's file is pushed and removed; drive leaves the pushed body for the gate.
        put(&dir, LANE_BODY, "## For humans\nfrom the lane")?;
        let run1 = sync(&host, &dir, pr.number, &pr.body, &mut Vec::new());
        assert!(matches!(run1, Sync::Pushed(_)));
        assert!(!dir.join(LANE_BODY).exists(), "the pushed lane file is spent");
        assert_eq!(
            run1.write_gate_file(&dir, run1.body(&pr.body), &mut Vec::new()),
            GATE_BODY
        );

        // Someone edits the PR on the host; run 2 must leave that edit alone.
        host.edit_pr(pr.number, None, Some("## For humans\nedited by hand"))?;
        let live = host.get_pr(pr.number)?.body;
        assert!(matches!(
            sync(&host, &dir, pr.number, &live, &mut Vec::new()),
            Sync::Unchanged
        ));
        assert_eq!(host.get_pr(pr.number)?.body, "## For humans\nedited by hand");

        // A body the lane writes to the gate file after that still counts, once.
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

    /// Review nit (round 6): a lane that rewrites the gate file with the same text drive last left there still
    /// counts as writing a body, so it is pushed over a host edit made since. Drive's own copy does not.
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

        // The lane writes the old text again; set a later time so a coarse file clock can't hide the rewrite.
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

        // Pushed once: the next host edit stands.
        host.edit_pr(pr.number, None, Some("## For humans\nedited again"))?;
        let live = host.get_pr(pr.number)?.body;
        assert!(matches!(
            sync(&host, &dir, pr.number, &live, &mut Vec::new()),
            Sync::Unchanged
        ));
        assert_eq!(host.get_pr(pr.number)?.body, "## For humans\nedited again");
        Ok(())
    }

    /// The live-body copy drive writes for the gate is not a lane body, even once the host body moves on.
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

    /// An event the store refuses (here a query-only connection) is a report line, not an error that stops drive.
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
