use crate::cloud::close::Closing;
use crate::config::RepoConfig;
use crate::db::{LaneWatch, PendingDriveAsk, StoreAccess};
use crate::drive::{file_har_findings_for_drive, scrub_verify_hars, DriveReport, HarFindings};
use crate::model::{AccountInfo, AskRecord, LaneInfo, QueueEntry, StallRetry, PARK_OPTION};
use crate::shed::{close_paused_lane, provider_of, LaneRunner};
use anyhow::Result;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

pub(crate) const NUDGE_TEXT: &str = "drover: no output from this lane for a while. If you are stuck, say what blocks \
     you; otherwise carry on with the task and finish it.";

pub const RETRY_LANE_OPTION: &str = "Retry lane";

pub const TAIL_LINES: usize = 40;

/// The accounts new lanes start on: `default_account`, and the rotation order (`accounts`).
#[derive(Debug, Clone, Copy, Default)]
pub struct LaneAccounts<'a> {
    pub default: Option<&'a str>,
    pub rotation: &'a [String],
}

impl LaneAccounts<'_> {
    pub fn for_spawn(&self, store: StoreAccess<'_>, agent: &str, repo_account: Option<&str>) -> Result<Option<String>> {
        let provider = provider_of(agent);
        Ok(store
            .with(|s| s.active_account(&provider))?
            .or_else(|| repo_account.map(ToOwned::to_owned))
            .or_else(|| self.default.map(ToOwned::to_owned)))
    }
}

pub use drover_laws::liveness::StallStep;

#[must_use]
pub fn job_lane_stalled(watch: &LaneWatch, now: i64, stall_timeout_secs: u64, empty_log: bool) -> Option<i64> {
    drover_laws::liveness::job_lane_stalled(watch.changed_at, now, stall_timeout_secs, empty_log)
}

pub fn stall_step(watch: &LaneWatch, now: i64, timeout_secs: u64, max_rounds: u32) -> StallStep {
    drover_laws::liveness::stall_step(
        drover_laws::liveness::StallWatch {
            changed_at: watch.changed_at,
            nudged: watch.nudged,
            respawns: watch.respawns,
        },
        now,
        timeout_secs,
        max_rounds,
    )
}

pub fn fingerprint(state: &str, tail: &str) -> String {
    let mut h = Sha256::new();
    h.update(state.as_bytes());
    h.update([0]);
    h.update(tail.as_bytes());
    h.finalize().iter().fold(String::with_capacity(64), |mut out, b| {
        out.push_str(&format!("{b:02x}"));
        out
    })
}

pub fn rotation_order(configured: &[String], listed: &[AccountInfo]) -> Vec<String> {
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

pub(crate) fn next_account(
    order: &[String],
    current: Option<&str>,
    listed: &[AccountInfo],
    now: u64,
) -> Option<String> {
    let current_idx = current.and_then(|c| order.iter().position(|n| n == c));
    let eligible: Vec<bool> = order
        .iter()
        .map(|n| current != Some(n.as_str()) && listed.iter().any(|a| &a.name == n && a.has_headroom(now)))
        .collect();
    let pick = drover_laws::liveness::next_account_index(&eligible, current_idx)?;
    order.get(pick).cloned()
}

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

    fn scrub_captures(&self, entry: &QueueEntry, lane: &LaneInfo, report: &mut DriveReport) -> HarFindings {
        if (entry.stage == crate::model::IssueStage::Verify
            || lane.role.as_deref() == Some("verify")
            || lane.name.ends_with("-verify"))
            && !lane.cwd.is_empty()
        {
            scrub_verify_hars(self.repo_name, std::path::Path::new(&lane.cwd), report)
        } else {
            Vec::new()
        }
    }

    fn file_findings(&self, hars: &HarFindings, report: &mut DriveReport, opened_asks: &mut Vec<AskRecord>) {
        file_har_findings_for_drive(
            self.repo_name,
            self.cfg,
            self.store,
            self.host,
            hars,
            self.actor,
            report,
            opened_asks,
        );
    }

    fn close(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<bool> {
        let closing = Closing {
            repo_name: self.repo_name,
            cfg: self.cfg,
            store: self.store,
            lanes: self.lanes,
            actor: self.actor,
        };
        let Some(ended) = closing.close(entry, lane, true, report)? else {
            return Ok(false);
        };
        Ok(!ended.left_commits() || !closing.settle(entry, &lane.name, &ended, report, opened_asks)?)
    }

    fn release(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<()> {
        let hars = self.scrub_captures(entry, lane, report);
        entry.yield_to_claim();
        entry.lane = None;
        entry.waiting = None;
        entry.updated_at = self.now;
        if self.store.with(|s| s.queue_save_drive(entry))? {
            self.file_findings(&hars, report, opened_asks);
        }
        Ok(())
    }

    fn rotate(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        listed: &mut BTreeMap<String, Option<Vec<AccountInfo>>>,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<bool> {
        let fallback_agent = if matches!(lane.role.as_deref(), Some("review" | "verify")) {
            self.cfg.review_agent.as_deref().unwrap_or(&self.cfg.agent)
        } else {
            &self.cfg.agent
        };
        let provider = provider_of(lane.acp.as_deref().unwrap_or(fallback_agent));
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
        if !self.close(entry, lane, report, opened_asks)? {
            return Ok(false);
        }
        self.store.with(|s| {
            s.set_active_account(&provider, &to)?;
            s.lane_watch_forget(&lane.name)
        })?;
        self.release(entry, lane, report, opened_asks)?;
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

    fn escalate(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        respawns: u32,
        report: &mut DriveReport,
        opened_asks: &mut Vec<AskRecord>,
    ) -> Result<()> {
        let (issue, repo) = (entry.issue, self.repo_name);
        let hars = self.scrub_captures(entry, lane, report);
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
            images: &[],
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
            self.file_findings(&hars, report, opened_asks);
        }
        Ok(())
    }

    fn nudge(
        &self,
        entry: &QueueEntry,
        lane: &LaneInfo,
        silent_secs: i64,
        report: &mut DriveReport,
    ) -> Result<serde_json::Value> {
        let sent = self.lanes.send_lane(&lane.name, NUDGE_TEXT);
        self.store.with(|s| s.lane_watch_set(&lane.name, self.now, true))?;
        report.actions.push(format!(
            "{}#{}: lane {} silent {silent_secs}s, nudged",
            self.repo_name, entry.issue, lane.name
        ));
        Ok(json!({"lane": lane.name, "action": "nudge", "silent_secs": silent_secs,
                  "error": sent.err().map(|e| format!("{e:#}"))}))
    }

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
        let Ok(tail) = self.lanes.read_lane(&lane.name, TAIL_LINES) else {
            return Ok(());
        };
        let timeout = i64::try_from(self.cfg.stall_timeout_secs).unwrap_or(i64::MAX);
        let fp = fingerprint(&lane.state, &tail);
        let watch = self
            .store
            .with(|s| s.lane_watch_observe(&lane.name, &fp, self.now, timeout))?;
        let step = stall_step(&watch, self.now, self.cfg.stall_timeout_secs, self.cfg.max_rounds);
        if matches!(step, StallStep::Respawn | StallStep::Escalate) && !self.close(entry, lane, report, opened_asks)? {
            return Ok(());
        }
        let silent_secs = self.now.saturating_sub(watch.changed_at);
        let (issue, repo) = (entry.issue, self.repo_name);
        let action = match step {
            StallStep::Fine => return Ok(()),
            StallStep::Nudge => self.nudge(entry, lane, silent_secs, report)?,
            StallStep::Respawn | StallStep::Escalate if entry.has_claim() => {
                self.store.with(|s| s.lane_watch_forget(&lane.name))?;
                self.release(entry, lane, report, opened_asks)?;
                report.actions.push(format!(
                    "{repo}#{issue}: lane {} silent {silent_secs}s on a claimed issue, closed",
                    lane.name
                ));
                json!({"lane": lane.name, "action": "close", "silent_secs": silent_secs})
            }
            StallStep::Respawn => {
                let respawns = watch.respawns.saturating_add(1);
                entry.workflow.stall_retry = Some(StallRetry {
                    lane: lane.name.clone(),
                    pr: entry.pr_number,
                    head: entry.head_sha.clone(),
                    respawns,
                });
                self.release(entry, lane, report, opened_asks)?;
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
            let shed_picks_account = lane.cloud && w.cfg.account.is_none();
            if !shed_picks_account {
                w.rotate(entry, &lane, &mut listed, report, opened_asks)?;
            }
            continue;
        }
        if lane.background {
            w.store.with(|s| s.lane_watch_set(&lane.name, w.now, false))?;
            continue;
        }
        w.check_stall(entry, &lane, report, opened_asks)?;
    }
    Ok(())
}

pub fn format_job_tail(cfg: Option<&RepoConfig>, raw_tail: &str) -> String {
    let scrubbed = cfg.map_or_else(|| raw_tail.to_string(), |r| r.scrub(raw_tail));
    let trimmed = scrubbed.trim();
    let skip = trimmed.chars().count().saturating_sub(1200);
    trimmed.chars().skip(skip).collect()
}

pub fn finish_job_lane(
    cfg: Option<&RepoConfig>,
    lanes: &dyn LaneRunner,
    store: StoreAccess<'_>,
    lane: &LaneInfo,
    actor: &str,
) -> Result<bool> {
    let repo = lane.repo.as_deref().unwrap_or("drover");
    let raw = lanes.read_lane(&lane.name, 120).unwrap_or_default();
    if cfg.is_some_and(|r| r.paused) {
        if !close_paused_lane(lanes, repo, lane).is_ok_and(|closed| closed.is_some()) {
            return Ok(false);
        }
    } else if lanes.close_lane(&lane.name).is_err() {
        return Ok(false);
    }
    let tail = format_job_tail(cfg, &raw);
    store.with(|s| {
        s.append_event(
            repo,
            None,
            "lane-ended",
            actor,
            &json!({
                "lane": lane.name,
                "job": lane.role,
                "state": lane.state,
                "exit": lane.exit,
                "tail": tail,
            }),
        )
    })?;
    Ok(true)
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
        assert_eq!(job_lane_stalled(&watch(0, false, 0), 299, 1200, true), None);
        assert_eq!(job_lane_stalled(&watch(0, false, 0), 300, 1200, true), Some(300));
        assert_eq!(job_lane_stalled(&watch(0, false, 0), 119, 120, true), None);
        assert_eq!(job_lane_stalled(&watch(0, false, 0), 120, 120, true), Some(120));
        assert_eq!(job_lane_stalled(&watch(0, false, 0), 1199, 1200, false), None);
        assert_eq!(job_lane_stalled(&watch(0, false, 0), 1200, 1200, false), Some(1200));
        assert_eq!(job_lane_stalled(&watch(0, false, 0), 99_999, 0, true), None);
        assert_eq!(job_lane_stalled(&watch(0, false, 0), 99_999, 0, false), None);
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
