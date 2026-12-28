use super::{scrub_verify_hars, DriveReport};
use crate::db::StoreAccess;
use crate::model::{IssueStage, LaneInfo, QueueEntry};
use crate::shed::LaneRunner;
use anyhow::Result;
use std::path::Path;

pub(super) fn save_end(store: StoreAccess<'_>, actor: &str, entry: &mut QueueEntry, lane_name: &str) -> Result<bool> {
    let saved = store.with(|s| {
        s.queue_end_lane(entry, lane_name, |s, entry| {
            s.queue_save_drive_with_ask(entry, None, Some(lane_name), &[], actor)
        })
    })?;
    Ok(saved.is_some())
}

/// Redacts the captures of ended second reviews after a drive that failed, for example because the host is down.
pub fn scrub_ended(repo_name: &str, store: StoreAccess<'_>, lanes: &dyn LaneRunner) {
    let Ok(entries) = store.with(|s| s.queue_list(Some(repo_name), false)) else {
        return;
    };
    if entries.iter().all(|e| e.lane.is_none()) {
        return;
    }
    let Ok(listed) = lanes.list_lanes(Some(repo_name)) else {
        return;
    };
    let mut report = DriveReport::default();
    for lane in listed.iter().filter(|l| !l.is_live() && !l.cwd.is_empty()) {
        let entry = entries.iter().find(|e| e.lane.as_ref() == Some(&lane.name));
        if entry.is_some_and(|e| should_harvest_verify_hars(e.stage, lane, &lane.name)) {
            drop(scrub_verify_hars(repo_name, Path::new(&lane.cwd), &mut report));
        }
    }
}

pub(super) fn should_harvest_verify_hars(stage: IssueStage, lane: &LaneInfo, lane_name: &str) -> bool {
    match stage {
        IssueStage::Review | IssueStage::Verify => {
            stage == IssueStage::Verify || lane.role.as_deref() == Some("verify")
        }
        IssueStage::Design | IssueStage::Architect | IssueStage::Impl | IssueStage::Fix => false,
        _ => lane.role.as_deref() == Some("verify") || lane_name.ends_with("-verify"),
    }
}
