use super::{FlowAction, LaneCtx, WorktreeManager};

fn starts_lane_here(action: &FlowAction, to_cloud: bool) -> bool {
    matches!(
        action,
        FlowAction::SpawnPreImpl { .. }
            | FlowAction::SpawnImpl
            | FlowAction::SpawnReview { .. }
            | FlowAction::SpawnVerify { .. }
            | FlowAction::SpawnSpike
    ) || matches!(action, FlowAction::SpawnFix { .. } if !to_cloud)
}

impl LaneCtx<'_> {
    pub(super) fn clear_before_lane(
        &self,
        worktrees: &dyn WorktreeManager,
        issue: u64,
        (action, to_cloud): (&FlowAction, bool),
        actor: &str,
    ) {
        if starts_lane_here(action, to_cloud) {
            self.clear_old_copies(worktrees, issue, actor);
        }
    }

    pub(super) fn clear_old_copies(&self, worktrees: &dyn WorktreeManager, issue: u64, actor: &str) {
        let Some(done) = worktrees.clear_old_copies(self.repo_name, issue, self.lanes) else {
            return;
        };
        drop(
            self.store
                .with(|s| s.append_event(self.repo_name, Some(issue), "disk-reclaimed", actor, &done.event())),
        );
    }
}

#[cfg(test)]
mod tests;
