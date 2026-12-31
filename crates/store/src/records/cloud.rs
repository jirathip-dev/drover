use crate::model::{CloudUnclosed, QueueEntry};

pub const LEFT_NOTE: &str = "cloud_left";
pub(crate) const FIX_LEFT_NOTE: &str = "cloud_fix_left";

pub fn remember_left(entry: &mut QueueEntry, left: &str) {
    entry.workflow.notes.insert(LEFT_NOTE.into(), left.into());
}

pub fn forget_left(entry: &mut QueueEntry) {
    entry.workflow.notes.remove(LEFT_NOTE);
}

pub fn mark_unclosed(entry: &mut QueueEntry, stopped: bool, note: String) -> Option<CloudUnclosed> {
    let before = entry.workflow.cloud_unclosed.take();
    entry.workflow.cloud_unclosed = Some(CloudUnclosed {
        stopped: stopped || before.as_ref().is_some_and(|b| b.stopped),
        note,
    });
    before
}
