use super::{Watch, RETRY_LANE_OPTION};
use crate::cloud::close::Closing;
use crate::db::{PendingDriveAsk, Store};
use crate::drive::{file_har_findings_for_drive, scrub_verify_hars, DriveReport, HarFindings};
use crate::model::stop::{RATE_LIMITED, STALLED};
use crate::model::{AskRecord, IssueStage, LaneInfo, LaneStop, QueueEntry, StallRetry, StopReason, PARK_OPTION};
use anyhow::Result;
use serde_json::{json, Value};
use std::path::PathBuf;

type Asks = Vec<AskRecord>;

fn ended_fix(entry: &QueueEntry, lane: &LaneInfo, why: &str) -> Vec<(&'static str, Value)> {
    let fix = entry.stage == IssueStage::Fix;
    let data = json!({"lane": lane.name, "stage": entry.stage.as_str(), "reason": why});
    fix.then_some(("lane-ended", data)).into_iter().collect()
}

impl Watch<'_> {
    pub(super) fn log_stall(&self, entry: &QueueEntry, data: &Value) -> Result<()> {
        let log = |s: &Store| s.append_event(self.repo_name, Some(entry.issue), "lane-stalled", self.actor, data);
        self.store.with(log).map(|_| ())
    }

    fn scrub_captures(&self, entry: &QueueEntry, lane: &LaneInfo, report: &mut DriveReport) -> HarFindings {
        if (entry.stage == IssueStage::Verify
            || lane.role.as_deref() == Some("verify")
            || lane.name.ends_with("-verify"))
            && !lane.cwd.is_empty()
        {
            scrub_verify_hars(self.repo_name, std::path::Path::new(&lane.cwd), report)
        } else {
            Vec::new()
        }
    }

    fn file_findings(&self, hars: &HarFindings, report: &mut DriveReport, opened_asks: &mut Asks) {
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
        opened_asks: &mut Asks,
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

    fn record_stop(&self, entry: &QueueEntry) -> Result<bool> {
        self.store.with(|s| {
            s.in_immediate_tx(|s| {
                let fresh = s.queue_get(self.repo_name, entry.issue)?;
                Ok(fresh.is_some_and(|now| now.lane == entry.lane) && s.queue_save_drive(entry)?)
            })
        })
    }

    pub(super) fn stop(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        why: StopReason,
        report: &mut DriveReport,
        opened_asks: &mut Asks,
    ) -> Result<()> {
        if !lane.cloud {
            entry.workflow.stopping = Some(LaneStop {
                lane: lane.name.clone(),
                cwd: lane.cwd.clone(),
                why: why.clone(),
            });
            if !self.record_stop(entry)? {
                entry.workflow.stopping = None;
                report.actions.push(format!(
                    "{}#{}: lane {} not closed, its issue changed meanwhile; the next drive looks again",
                    self.repo_name, entry.issue, lane.name
                ));
                return Ok(());
            }
        }
        if self.close(entry, lane, report, opened_asks)? {
            self.stopped(entry, lane, why, report, opened_asks)?;
        }
        Ok(())
    }

    pub(crate) fn finish_stop(
        &self,
        entry: &mut QueueEntry,
        listed: Option<&LaneInfo>,
        report: &mut DriveReport,
        opened_asks: &mut Asks,
    ) -> Result<bool> {
        let Some(stop) = entry.stopping().cloned() else {
            return Ok(entry.lane.is_some());
        };
        let captures = matches!(stop.why, StopReason::Unused { .. }).then(|| PathBuf::from(&stop.cwd));
        let gone = LaneInfo {
            name: stop.lane,
            cwd: stop.cwd,
            ..LaneInfo::default()
        };
        if listed.is_none() || self.close(entry, listed.unwrap_or(&gone), report, opened_asks)? {
            if let Some(cwd) = captures.filter(|cwd| !cwd.as_os_str().is_empty()) {
                crate::har::clear_har_files(&cwd);
            }
            self.stopped(entry, listed.unwrap_or(&gone), stop.why, report, opened_asks)?;
        }
        Ok(entry.lane.is_some())
    }

    fn stopped(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        why: StopReason,
        report: &mut DriveReport,
        opened_asks: &mut Asks,
    ) -> Result<()> {
        entry.workflow.stopping = None;
        match why {
            StopReason::Unused { stage, waiting } => {
                entry.give_back(stage, waiting);
                entry.updated_at = self.now;
                self.store.with(|s| {
                    s.lane_watch_forget(&lane.name)?;
                    s.queue_save_drive(entry)
                })?;
                let what = format!(
                    "{}#{}: lane {} got no work, closed",
                    self.repo_name, entry.issue, lane.name
                );
                report.actions.push(what);
                Ok(())
            }
            StopReason::RateLimited { provider, from, to } => {
                let accounts = (provider.as_str(), from.as_deref(), to.as_str());
                self.rotated(entry, lane, accounts, report, opened_asks)
            }
            StopReason::Stalled {
                silent_secs,
                respawns,
                escalate,
            } => self.stalled(entry, lane, (silent_secs, respawns, escalate), report, opened_asks),
        }
    }

    fn rotated(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        (provider, from, to): (&str, Option<&str>, &str),
        report: &mut DriveReport,
        opened_asks: &mut Asks,
    ) -> Result<()> {
        let name = format!("{}#{}: lane {}", self.repo_name, entry.issue, lane.name);
        self.store.with(|s| {
            s.set_active_account(provider, to)?;
            s.lane_watch_forget(&lane.name)
        })?;
        self.release(entry, lane, RATE_LIMITED, report, opened_asks)?;
        let data = json!({"lane": lane.name, "provider": provider, "from": from, "to": to});
        self.store
            .with(|s| s.append_event(self.repo_name, Some(entry.issue), "account-rotated", self.actor, &data))?;
        report.actions.push(format!(
            "{name} rate-limited on {}; rotated {provider} to account {to}",
            from.unwrap_or("its default account"),
        ));
        Ok(())
    }

    fn stalled(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        (silent_secs, respawns, escalate): (i64, u32, bool),
        report: &mut DriveReport,
        opened_asks: &mut Asks,
    ) -> Result<()> {
        let name = format!("{}#{}: lane {}", self.repo_name, entry.issue, lane.name);
        let mut data = json!({"lane": lane.name, "silent_secs": silent_secs});
        let (action, respawns) = if entry.has_claim() {
            self.store.with(|s| s.lane_watch_forget(&lane.name))?;
            self.release(entry, lane, STALLED, report, opened_asks)?;
            let what = format!("{name} silent {silent_secs}s on a claimed issue, closed");
            report.actions.push(what);
            ("close", None)
        } else if escalate {
            self.escalate(entry, lane, respawns, report, opened_asks)?;
            ("escalate", Some(respawns))
        } else {
            let next = respawns.saturating_add(1);
            self.respawn(entry, lane, next, report, opened_asks)?;
            report.actions.push(format!(
                "{name} silent {silent_secs}s after a nudge, closed for respawn {next}/{}",
                self.cfg.max_rounds
            ));
            ("respawn", Some(next))
        };
        if let Some(fields) = data.as_object_mut() {
            fields.insert("action".into(), action.into());
            fields.extend(respawns.map(|n| ("respawns".to_string(), n.into())));
        }
        self.log_stall(entry, &data)
    }

    fn respawn(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        respawns: u32,
        report: &mut DriveReport,
        opened_asks: &mut Asks,
    ) -> Result<()> {
        entry.workflow.stall_retry = Some(StallRetry {
            lane: lane.name.clone(),
            pr: entry.pr_number,
            head: entry.head_sha.clone(),
            respawns,
        });
        self.release(entry, lane, STALLED, report, opened_asks)
    }

    fn release(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        why: &str,
        report: &mut DriveReport,
        opened_asks: &mut Asks,
    ) -> Result<()> {
        let hars = self.scrub_captures(entry, lane, report);
        let ended = ended_fix(entry, lane, why);
        entry.interrupt_fix();
        entry.yield_to_claim();
        entry.lane = None;
        entry.waiting = None;
        entry.updated_at = self.now;
        let saved = self.store.with(|s| {
            s.in_immediate_tx(|s| {
                let saved = s.queue_save_drive(entry)?;
                for (kind, data) in ended.iter().filter(|_| saved) {
                    s.append_event(self.repo_name, Some(entry.issue), kind, self.actor, data)?;
                }
                Ok(saved)
            })
        })?;
        if saved {
            self.file_findings(&hars, report, opened_asks);
        }
        Ok(())
    }

    fn escalate(
        &self,
        entry: &mut QueueEntry,
        lane: &LaneInfo,
        respawns: u32,
        report: &mut DriveReport,
        opened_asks: &mut Asks,
    ) -> Result<()> {
        let (issue, repo) = (entry.issue, self.repo_name);
        let hars = self.scrub_captures(entry, lane, report);
        let ended = ended_fix(entry, lane, STALLED);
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
            .with(|s| s.queue_save_drive_with_ask(entry, Some(ask), Some(&lane.name), &ended, self.actor))?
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
}
