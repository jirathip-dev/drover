use super::lane_error::paused;
use super::unused::Claimed;
use super::{
    default_lane_name, FlowAction, LaneCtx, QueueEntry, SpawnRequest, Start, Started, Store, HEAVY_WAIT, SERIAL_WAIT,
};
use crate::cloud::Miss;
use crate::config::RepoConfig;
use crate::disk::is_disk_wait;
use crate::liveness::start::{is_account_wait, LaneStart, Room};
use crate::model::IssueStage;
use crate::shed::provider_of;
use crate::spike::SPIKE_ROLE;
use anyhow::Result;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::hash::BuildHasher;

pub(super) type FullProviders = BTreeMap<String, String>;

pub(super) struct NoRoom {
    pub waiting: String,
    pub missed: Option<(Miss, String)>,
}

pub(super) fn agent_choice(cfg: &RepoConfig, reviewer: bool) -> (String, Option<String>, Option<String>) {
    if reviewer {
        (
            cfg.review_agent.clone().unwrap_or_else(|| cfg.agent.clone()),
            cfg.review_model.clone().or_else(|| cfg.model.clone()),
            cfg.review_effort.clone().or_else(|| cfg.effort.clone()),
        )
    } else {
        (cfg.agent.clone(), cfg.model.clone(), cfg.effort.clone())
    }
}

pub(super) fn mark_cloud(mut data: serde_json::Value, cloud: bool) -> serde_json::Value {
    if let Some(fields) = data.as_object_mut().filter(|_| cloud) {
        fields.insert("cloud".into(), json!(true));
    }
    data
}

pub(super) fn holds_lane(waiting: &str) -> bool {
    matches!(waiting, HEAVY_WAIT | SERIAL_WAIT) || is_disk_wait(waiting) || is_account_wait(waiting)
}

pub(super) fn may_wait_for_vm(entry: &QueueEntry) -> bool {
    entry.lane.is_none() && paused(entry).is_none() && !entry.waiting.as_deref().is_some_and(is_account_wait)
}

impl LaneCtx<'_> {
    pub(super) fn lane_start<'b>(&'b self, issue: u64, actor: &'b str) -> LaneStart<'b> {
        LaneStart {
            repo: self.repo_name,
            issue: Some(issue),
            cfg: self.cfg,
            accounts: self.accounts,
            store: self.store,
            lanes: self.lanes,
            actor,
        }
    }

    pub(super) fn room_wait(
        &self,
        issue: u64,
        role: &str,
        reviewer: bool,
        actor: &str,
        full: &mut FullProviders,
    ) -> Result<Option<String>> {
        let (agent, _, _) = agent_choice(self.cfg, reviewer);
        let provider = provider_of(&agent);
        if let Some(why) = full.get(&provider) {
            return Ok(Some(why.clone()));
        }
        let lane = default_lane_name(self.repo_name, issue, role);
        let Room::Full(why) = self.lane_start(issue, actor).room(&agent, &lane)? else {
            return Ok(None);
        };
        full.insert(provider, why.clone());
        Ok(Some(why))
    }

    pub(super) fn gate_room(
        &self,
        entry: &QueueEntry,
        action: FlowAction,
        to_cloud: bool,
        actor: &str,
        full: &mut FullProviders,
    ) -> Result<FlowAction> {
        let shed_picks = to_cloud && self.cfg.account.is_none();
        let first_try = entry.workflow.impl_attempts == 0 && !entry.workflow.cloud_tried;
        let (role, reviewer) = match &action {
            FlowAction::SpawnPreImpl { stage } => (stage.as_str(), false),
            FlowAction::SpawnImpl if first_try && !shed_picks => ("impl", false),
            FlowAction::SpawnFix { .. } if to_cloud && !shed_picks => ("fix", false),
            FlowAction::SpawnReview { .. } => ("review", true),
            FlowAction::SpawnVerify { .. } => ("verify", true),
            FlowAction::SpawnSpike => (SPIKE_ROLE, false),
            _ => return Ok(action),
        };
        let wait = self.room_wait(entry.issue, role, reviewer, actor, full)?;
        Ok(wait.map_or(action, |reason| FlowAction::Wait { reason }))
    }

    pub(super) fn waits_for_room(&self, entry: &mut QueueEntry, req: &SpawnRequest<'_>) -> Result<bool> {
        if req.cloud_prompt.is_some() && self.cfg.account.is_none() {
            return Ok(false);
        }
        let full = &mut FullProviders::new();
        let Some(why) = self.room_wait(entry.issue, req.role, req.reviewer, req.actor, full)? else {
            return Ok(false);
        };
        if entry.waiting.as_ref() != Some(&why) {
            entry.waiting = Some(why);
            entry.updated_at = Store::now_ts();
            self.store
                .with(|s| s.queue_save_drive_wait(entry, req.expected_stage, &req.expected_pr, false, false))?;
        }
        Ok(true)
    }

    pub(super) fn claim_start<'r, S: BuildHasher>(
        &self,
        entry: &mut QueueEntry,
        req: &SpawnRequest<'r>,
        done_issues: &HashSet<u64, S>,
    ) -> Result<Option<Claimed<'r>>> {
        self.go_on()?;
        if self.waits_for_room(entry, req)? {
            return Ok(None);
        }
        let stages = (req.target_stage, req.expected_stage);
        let claim = self.store.with(|s| {
            s.queue_claim_spawn(
                self.repo_name,
                entry.issue,
                req.expected_stage,
                req.target_stage,
                &req.expected_pr,
                done_issues,
            )
        })?;
        Ok(claim.map(|claim| Claimed {
            issue: entry.issue,
            stages,
            claim,
            role: req.role,
            counted: req.expected_stage.is_in_flight() || entry.pr_number.is_some(),
            actor: req.actor,
        }))
    }

    fn hold_fallback(
        &self,
        entry: &mut QueueEntry,
        (claimed, back_to): (IssueStage, IssueStage),
        lane: &str,
        reason: &str,
        waiting: &str,
        actor: &str,
    ) -> Result<()> {
        let data = json!({"lane": lane, "reason": reason, "waiting": waiting});
        self.store
            .with(|s| s.queue_hold_cloud_fallback(entry, claimed, back_to, waiting, &data, actor))
    }

    pub(super) fn started_or_held(
        &self,
        entry: &mut QueueEntry,
        claimed: &Claimed<'_>,
        start: Start,
    ) -> Result<Option<Started>> {
        match start {
            Start::Lane(started) => return Ok(Some(started)),
            Start::Held {
                miss: Miss::NoFreeVm, ..
            } => {
                self.release(claimed.issue, claimed.stages, &claimed.claim)?;
            }
            Start::Held { lane, reason, .. } => {
                self.hold_fallback(entry, claimed.stages, &lane, &reason, HEAVY_WAIT, claimed.actor)?;
            }
            Start::NoRoom(full) => self.release_without_room(entry, claimed, full)?,
        }
        Ok(None)
    }

    fn release_without_room(&self, entry: &mut QueueEntry, claimed: &Claimed<'_>, full: NoRoom) -> Result<()> {
        let NoRoom { waiting, missed } = full;
        if let Some((_, reason)) = missed.filter(|(miss, _)| *miss != Miss::NoFreeVm) {
            let lane = default_lane_name(self.repo_name, claimed.issue, claimed.role);
            return self.hold_fallback(entry, claimed.stages, &lane, &reason, &waiting, claimed.actor);
        }
        let (stage, back_to) = claimed.stages;
        self.store
            .with(|s| s.queue_release_spawn(self.repo_name, claimed.issue, stage, back_to, Some(&waiting)))?;
        entry.waiting = Some(waiting);
        Ok(())
    }
}
