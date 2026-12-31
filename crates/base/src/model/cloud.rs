pub mod run;

use super::{IssueStage, QueueEntry};

impl QueueEntry {
    pub fn lane_started(&mut self, cloud: bool) {
        let (is_fix, tried) = (self.stage == IssueStage::Fix, self.workflow.cloud_tried);
        self.workflow.lane_started(cloud);
        if is_fix {
            self.workflow.cloud_tried = tried;
        }
    }
}
