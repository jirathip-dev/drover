//! Silent-lane stall timeout/respawn and Shed account rotation (#23).
//!
//! Each drive tick fingerprints every live lane's recent output. A lane whose fingerprint has not changed for
//! `stall_timeout_secs` is nudged once; still silent a timeout after the nudge, it is closed so drive respawns its
//! stage, at most `max_rounds` times before an owner ask. A lane that reports `rate-limited` moves drover to the
//! next account with headroom (the configured `accounts` order, else Shed's signed-in accounts) and is closed so
//! drive respawns it there. Every step is a `lane-stalled` or `account-rotated` event.

use crate::db::{LaneWatch, PendingDriveAsk, StoreAccess};
use crate::drive::DriveReport;
use crate::model::{AccountInfo, AskRecord, LaneInfo, QueueEntry, PARK_OPTION};
use crate::shed::{provider_of, LaneRunner};
use anyhow::Result;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

/// What the stall nudge says to a silent lane.
pub(crate) const NUDGE_TEXT: &str = "drover: no output from this lane for a while. If you are stuck, say what blocks \
     you; otherwise carry on with the task and finish it.";

/// The option of a stall escalation that respawns the lane.
pub(crate) const RETRY_LANE_OPTION: &str = "Retry lane";

/// Lines of a lane's output its fingerprint covers.
const TAIL_LINES: usize = 40;

/// The accounts new lanes start on: `default_account`, and the rotation order (`accounts`).
#[derive(Debug, Clone, Copy, Default)]
pub struct LaneAccounts<'a> {
    pub default: Option<&'a str>,
    pub rotation: &'a [String],
}

impl LaneAccounts<'_> {
    /// The account a new lane of `agent` starts on: the last rotation's pick, else the repo's `account`, else
    /// `default_account`.
    pub(crate) fn for_spawn(
        &self,
        store: StoreAccess<'_>,
        agent: &str,
        repo_account: Option<&str>,
    ) -> Result<Option<String>> {
        let provider = provider_of(agent);
        Ok(store
            .with(|s| s.active_account(&provider))?
            .or_else(|| repo_account.map(ToOwned::to_owned))
            .or_else(|| self.default.map(ToOwned::to_owned)))
    }
}

/// What a lane's watch calls for this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StallStep {
    Fine,
    Nudge,
    Respawn,
    Escalate,
}

/// Early startup silence timeout (seconds) for a scheduled job lane (`issue == 0`) that has produced no output yet.
pub(crate) const JOB_EMPTY_LOG_TIMEOUT_SECS: u64 = 300;

/// Silence timeout in seconds for a live scheduled job lane (`issue == 0`), or `0` when stall watching is off.
///
/// A job lane with an empty log uses the shorter startup timeout (`JOB_EMPTY_LOG_TIMEOUT_SECS`, capped by
/// `stall_timeout_secs` when that is smaller); once it has output, unchanged output is reaped after
/// `stall_timeout_secs`.
#[must_use]
pub(crate) fn job_stall_timeout_secs(stall_timeout_secs: u64, empty_log: bool) -> u64 {
    if stall_timeout_secs == 0 {
        0
    } else if empty_log {
        stall_timeout_secs.min(JOB_EMPTY_LOG_TIMEOUT_SECS)
    } else {
        stall_timeout_secs
    }
}

/// Whether a live scheduled job lane has been silent long enough to reap, returning its silence duration in seconds.
#[must_use]
pub(crate) fn job_lane_stalled(watch: &LaneWatch, now: i64, stall_timeout_secs: u64, empty_log: bool) -> Option<i64> {
    let timeout_secs = job_stall_timeout_secs(stall_timeout_secs, empty_log);
    if timeout_secs == 0 {
        return None;
    }
    let timeout = i64::try_from(timeout_secs).unwrap_or(i64::MAX);
    let silent_secs = now.saturating_sub(watch.changed_at);
    (silent_secs >= timeout).then_some(silent_secs)
}

/// The step for a lane last changed at `watch.changed_at`, at `now`: nothing until `timeout_secs` of silence, then a
/// nudge, then (silent a timeout after the nudge) a respawn while fewer than `max_rounds` were spent, then an
/// owner ask. A `timeout_secs` of `0` turns the watch off.
pub(crate) fn stall_step(watch: &LaneWatch, now: i64, timeout_secs: u64, max_rounds: u32) -> StallStep {
    if timeout_secs == 0 {
        return StallStep::Fine;
    }
    let timeout = i64::try_from(timeout_secs).unwrap_or(i64::MAX);
    if now.saturating_sub(watch.changed_at) < timeout {
        StallStep::Fine
    } else if !watch.nudged {
        StallStep::Nudge
    } else if watch.respawns < max_rounds {
        StallStep::Respawn
    } else {
        StallStep::Escalate
    }
}

/// A lane's progress fingerprint: its reported state and the tail of its output.
pub(crate) fn fingerprint(state: &str, tail: &str) -> String {
    let mut h = Sha256::new();
    h.update(state.as_bytes());
    h.update([0]);
    h.update(tail.as_bytes());
    h.finalize().iter().fold(String::with_capacity(64), |mut out, b| {
        out.push_str(&format!("{b:02x}"));
        out
    })
}

/// The rotation order: `configured` when set, else the accounts Shed lists that are signed in.
pub(crate) fn rotation_order(configured: &[String], listed: &[AccountInfo]) -> Vec<String> {
    if configured.is_empty() {
        listed
            .iter()
            .filter(|a| a.is_signed_in())
            .map(|a| a.name.clone())
            .collect()
    } else {
        configured.to_vec()
    }
}

/// The first account after `current` in `order` (wrapping round, never `current` itself) that Shed lists with
/// headroom at `now`. An account Shed does not list is never picked.
pub(crate) fn next_account(
    order: &[String],
    current: Option<&str>,
    listed: &[AccountInfo],
    now: u64,
) -> Option<String> {
    let start = current
        .and_then(|c| order.iter().position(|n| n == c))
        .map_or(0, |i| i.saturating_add(1));
    order
        .iter()
        .cycle()
        .skip(start)
        .take(order.len())
        .filter(|n| current != Some(n.as_str()))
        .find(|n| listed.iter().any(|a| &a.name == *n && a.has_headroom(now)))
        .cloned()
}

/// What [`watch_lanes`] works with.
pub(crate) struct Watch<'a> {
    pub repo_name: &'a str,
    pub cfg: &'a crate::config::RepoConfig,
    pub store: StoreAccess<'a>,
    pub host: &'a dyn crate::host::RepoHost,
    pub lanes: &'a dyn LaneRunner,
    pub accounts: LaneAccounts<'a>,
    pub actor: &'a str,
    pub now: i64,
}

impl Watch<'_> {
    fn now_u64(&self) -> u64 {
        u64::try_from(self.now).unwrap_or(0)
    }

    fn harvest_verify_if_needed(&self, entry: &QueueEntry, lane: &LaneInfo, report: &mut DriveReport) {
        if (entry.stage == crate::model::IssueStage::Verify
            || lane.role.as_deref() == Some("verify")
            || lane.name.ends_with("-verify"))
            && !lane.cwd.is_empty()
        {
            crate::drive::harvest_verify_hars(
                self.repo_name,
                self.cfg,
                self.store,
                self.host,
                std::path::Path::new(&lane.cwd),
                self.actor,
                report,
            );
        }
    }

    /// Closes `lane` and clears it from `entry`, so this tick's decision respawns the stage.
    fn release(&self, entry: &mut QueueEntry, lane: &LaneInfo, report: &mut DriveReport) -> Result<()> {
        drop(self.lanes.close_lane(&lane.name));
        self.harvest_verify_if_needed(entry, lane, report);
        entry.lane = None;
        entry.waiting = None;
        entry.updated_at = self.now;
        self.store.with(|s| s.queue_save_drive(entry)).map(|_| ())
    }

    /// Moves a rate-limited lane to the next account with headroom. Returns whether it moved.
    fn rotate(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        listed: &mut BTreeMap<String, Option<Vec<AccountInfo>>>,
        report: &mut DriveReport,
    ) -> Result<bool> {
        let fallback_agent = if matches!(lane.role.as_deref(), Some("review" | "verify")) {
            self.cfg.review_agent.as_deref().unwrap_or(&self.cfg.agent)
        } else {
            &self.cfg.agent
        };
        let provider = provider_of(lane.acp.as_deref().unwrap_or(fallback_agent));
        // Listed once per provider per tick; a failed listing rotates nothing, as headroom can't be known.
        let Some(accounts) = listed
            .entry(provider.clone())
            .or_insert_with(|| self.lanes.accounts(&provider).ok())
            .clone()
        else {
            return Ok(false);
        };
        let accounts = accounts.as_slice();
        let current = match lane.account.clone() {
            Some(a) => Some(a),
            None => self
                .accounts
                .for_spawn(self.store, &provider, self.cfg.account.as_deref())?,
        };
        let order = rotation_order(self.accounts.rotation, accounts);
        let Some(to) = next_account(&order, current.as_deref(), accounts, self.now_u64()) else {
            return Ok(false);
        };
        self.store.with(|s| {
            s.set_active_account(&provider, &to)?;
            s.lane_watch_forget(&lane.name)
        })?;
        self.release(entry, lane, report)?;
        self.store.with(|s| {
            s.append_event(
                self.repo_name,
                Some(entry.issue),
                "account-rotated",
                self.actor,
                &json!({"lane": lane.name, "provider": provider, "from": current, "to": to}),
            )
        })?;
        report.actions.push(format!(
            "{}#{}: lane {} rate-limited on {}; rotated {provider} to account {to}",
            self.repo_name,
            entry.issue,
            lane.name,
            current.as_deref().unwrap_or("its default account"),
        ));
        Ok(true)
    }

    /// Closes a lane that stalled again after `respawns` respawns and asks the owner what to do.
    fn escalate(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        respawns: u32,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<()> {
        let (issue, repo) = (entry.issue, self.repo_name);
        drop(self.lanes.close_lane(&lane.name));
        self.harvest_verify_if_needed(entry, lane, report);
        entry.lane = None;
        entry.updated_at = self.now;
        let prompt = format!(
            "{repo}#{issue} lane `{}` stalled again after {respawns} respawn(s) — how should we proceed?",
            lane.name
        );
        let options = [RETRY_LANE_OPTION.into(), PARK_OPTION.into()];
        let ask = PendingDriveAsk::Standard {
            kind: "owner",
            question: &prompt,
            options: &options,
            waiting: Some("waiting on owner ask"),
        };
        if let Some((ask, created)) = self
            .store
            .with(|s| s.queue_save_drive_with_ask(entry, Some(ask), Some(&lane.name), &[], self.actor))?
        {
            if created {
                opened_asks.push(ask);
            }
            report.actions.push(format!(
                "{repo}#{issue}: lane {} stalled after {respawns} respawn(s), escalated ask",
                lane.name
            ));
        }
        Ok(())
    }

    /// Nudges, respawns or escalates a lane whose output has not changed for `stall_timeout_secs`.
    fn check_stall(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<()> {
        if self.cfg.stall_timeout_secs == 0 {
            return Ok(());
        }
        // Output that can't be read this tick says nothing about progress.
        let Ok(tail) = self.lanes.read_lane(&lane.name, TAIL_LINES) else {
            return Ok(());
        };
        let timeout = i64::try_from(self.cfg.stall_timeout_secs).unwrap_or(i64::MAX);
        let fp = fingerprint(&lane.state, &tail);
        let watch = self
            .store
            .with(|s| s.lane_watch_observe(&lane.name, &fp, self.now, timeout))?;
        let step = stall_step(&watch, self.now, self.cfg.stall_timeout_secs, self.cfg.max_rounds);
        let silent_secs = self.now.saturating_sub(watch.changed_at);
        let (issue, repo) = (entry.issue, self.repo_name);
        let action = match step {
            StallStep::Fine => return Ok(()),
            StallStep::Nudge => {
                let sent = self.lanes.send_lane(&lane.name, NUDGE_TEXT);
                self.store.with(|s| s.lane_watch_set(&lane.name, self.now, true))?;
                report.actions.push(format!(
                    "{repo}#{issue}: lane {} silent {silent_secs}s, nudged",
                    lane.name
                ));
                json!({"lane": lane.name, "action": "nudge", "silent_secs": silent_secs,
                       "error": sent.err().map(|e| format!("{e:#}"))})
            }
            StallStep::Respawn => {
                let respawns = self.store.with(|s| s.lane_watch_respawned(&lane.name, self.now))?;
                self.release(entry, lane, report)?;
                report.actions.push(format!(
                    "{repo}#{issue}: lane {} silent {silent_secs}s after a nudge, closed for respawn {respawns}/{}",
                    lane.name, self.cfg.max_rounds
                ));
                json!({"lane": lane.name, "action": "respawn", "silent_secs": silent_secs, "respawns": respawns})
            }
            StallStep::Escalate => {
                self.escalate(entry, lane, watch.respawns, report, opened_asks)?;
                json!({"lane": lane.name, "action": "escalate", "silent_secs": silent_secs,
                       "respawns": watch.respawns})
            }
        };
        self.store
            .with(|s| s.append_event(repo, Some(issue), "lane-stalled", self.actor, &action))?;
        Ok(())
    }
}

/// Rotates rate-limited lanes' accounts and nudges or respawns silent lanes, for every entry whose lane is live.
pub(crate) fn watch_lanes(
    w: &Watch<'_>,
    entries: &mut [QueueEntry],
    lane_by_name: &HashMap<String, LaneInfo>,
    report: &mut DriveReport,
    opened_asks: &mut Vec<AskRecord>,
) -> Result<()> {
    w.store.with(crate::db::Store::lane_watch_prune)?;
    let mut listed: BTreeMap<String, Option<Vec<AccountInfo>>> = BTreeMap::new();
    for entry in entries.iter_mut() {
        // A spike lane is never respawned on a stall or a quota stop: its time box ends it (drive.rs).
        if entry.workflow.spike.is_some() {
            continue;
        }
        let Some(lane) = entry
            .lane
            .as_ref()
            .and_then(|n| lane_by_name.get(n))
            .filter(|l| l.is_live())
            .cloned()
        else {
            continue;
        };
        if lane.state == "rate-limited" {
            // With no account to move to, the lane waits for its limit; it is not silent by its own doing.
            w.rotate(entry, &lane, &mut listed, report)?;
            continue;
        }
        w.check_stall(entry, &lane, report, opened_asks)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(name: &str, state: &str, used: Option<u32>) -> AccountInfo {
        AccountInfo {
            name: name.into(),
            state: state.into(),
            limited_until: None,
            used_pct: used,
            resets_at: None,
            max_used_pct: used,
            left_pct: used.map(|p| 100_u32.saturating_sub(p)),
            windows: Vec::new(),
            ending: false,
            runs: 0,
        }
    }

    fn watch(changed_at: i64, nudged: bool, respawns: u32) -> LaneWatch {
        LaneWatch {
            changed_at,
            nudged,
            respawns,
        }
    }

    #[test]
    fn stall_steps_nudge_once_then_respawn_up_to_max_rounds_then_escalate() {
        assert_eq!(stall_step(&watch(0, false, 0), 1199, 1200, 3), StallStep::Fine);
        assert_eq!(stall_step(&watch(0, false, 0), 1200, 1200, 3), StallStep::Nudge);
        assert_eq!(stall_step(&watch(0, true, 0), 1200, 1200, 3), StallStep::Respawn);
        assert_eq!(stall_step(&watch(0, true, 2), 1200, 1200, 3), StallStep::Respawn);
        assert_eq!(stall_step(&watch(0, true, 3), 1200, 1200, 3), StallStep::Escalate);
        assert_eq!(
            stall_step(&watch(0, true, 3), 9999, 0, 3),
            StallStep::Fine,
            "0 turns it off"
        );
    }

    #[test]
    fn job_lane_stall_uses_empty_log_startup_timeout_and_stall_timeout_secs() {
        assert_eq!(job_stall_timeout_secs(1200, true), JOB_EMPTY_LOG_TIMEOUT_SECS);
        assert_eq!(job_stall_timeout_secs(1200, false), 1200);
        assert_eq!(job_stall_timeout_secs(120, true), 120);
        assert_eq!(job_stall_timeout_secs(0, true), 0);
        assert_eq!(job_stall_timeout_secs(0, false), 0);

        assert_eq!(job_lane_stalled(&watch(0, false, 0), 299, 1200, true), None);
        assert_eq!(job_lane_stalled(&watch(0, false, 0), 300, 1200, true), Some(300));
        assert_eq!(job_lane_stalled(&watch(0, false, 0), 1199, 1200, false), None);
        assert_eq!(job_lane_stalled(&watch(0, false, 0), 1200, 1200, false), Some(1200));
        assert_eq!(job_lane_stalled(&watch(0, false, 0), 99_999, 0, true), None);
    }

    #[test]
    fn fingerprint_moves_with_output_and_state() {
        assert_eq!(fingerprint("running", "a"), fingerprint("running", "a"));
        assert_ne!(fingerprint("running", "a"), fingerprint("running", "b"));
        assert_ne!(fingerprint("running", "a"), fingerprint("blocked", "a"));
    }

    #[test]
    fn headroom_needs_signed_in_no_running_limit_and_room_in_every_window() {
        assert!(acct("a", "signed_in", Some(99)).has_headroom(10));
        assert!(acct("a", "signed_in", None).has_headroom(10));
        assert!(!acct("a", "signed_in", Some(100)).has_headroom(10));
        assert!(!acct("a", "at_limit", None).has_headroom(10));
        assert!(!acct("a", "signed_out", None).has_headroom(10));
        let mut limited = acct("a", "signed_in", None);
        limited.limited_until = Some(20);
        assert!(!limited.has_headroom(10));
        assert!(limited.has_headroom(20), "a limit that has ended is headroom again");
        let mut ending = acct("a", "signed_in", None);
        ending.ending = true;
        assert!(!ending.has_headroom(10));
        let mut full_5h = acct("a", "signed_in", None);
        full_5h.windows = vec![
            crate::model::QuotaWindow::new("5h", 100, Some(100)),
            crate::model::QuotaWindow::new("7d", 20, Some(1000)),
        ];
        assert!(!full_5h.has_headroom(10));
        let mut open_both = acct("a", "signed_in", None);
        open_both.windows = vec![
            crate::model::QuotaWindow::new("5h", 80, Some(100)),
            crate::model::QuotaWindow::new("7d", 20, Some(1000)),
        ];
        assert!(open_both.has_headroom(10));
    }

    #[test]
    fn next_account_walks_the_order_from_the_current_one_and_skips_full_ones() {
        let order: Vec<String> = ["alice", "bob", "work"].map(String::from).to_vec();
        let listed = vec![
            acct("alice", "at_limit", None),
            acct("bob", "signed_in", Some(100)),
            acct("work", "signed_in", Some(10)),
        ];
        assert_eq!(next_account(&order, Some("alice"), &listed, 0).as_deref(), Some("work"));
        let all_free = vec![
            acct("alice", "signed_in", None),
            acct("bob", "signed_in", None),
            acct("work", "signed_in", None),
        ];
        assert_eq!(
            next_account(&order, Some("work"), &all_free, 0).as_deref(),
            Some("alice"),
            "wraps"
        );
        assert_eq!(next_account(&order, None, &all_free, 0).as_deref(), Some("alice"));
        assert_eq!(next_account(&order, Some("bob"), &listed, 0).as_deref(), Some("work"));
        assert_eq!(
            next_account(&order, Some("work"), &listed, 0),
            None,
            "never the current account itself"
        );
        let unlisted = vec![acct("other", "signed_in", None)];
        assert_eq!(next_account(&order, Some("alice"), &unlisted, 0), None);
    }

    #[test]
    fn rotation_order_is_the_configured_list_else_shed_signed_in_accounts() {
        let listed = vec![
            acct("a", "signed_in", None),
            acct("b", "signed_out", None),
            acct("c", "at_limit", None),
        ];
        assert_eq!(rotation_order(&[], &listed), vec!["a".to_string(), "c".to_string()]);
        let configured = vec!["c".to_string(), "a".to_string()];
        assert_eq!(rotation_order(&configured, &listed), configured);
    }
}
