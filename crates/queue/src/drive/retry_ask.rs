use super::PendingDriveAsk;
use crate::db::StoreAccess;
use crate::model::{AskRecord, QueueEntry, PARK_OPTION};
use anyhow::Result;
use serde_json::Value;

pub(super) fn open(
    store: StoreAccess<'_>,
    actor: &str,
    entry: &mut QueueEntry,
    lane_name: &str,
    question: &str,
    event: (&str, Value),
    opened_asks: &mut Vec<AskRecord>,
) -> Result<Option<AskRecord>> {
    let options = [format!("Retry {} lane", entry.stage.as_str()), PARK_OPTION.into()];
    let pending = PendingDriveAsk::Standard {
        kind: "owner",
        question,
        options: &options,
        images: &[],
        waiting: None,
    };
    let saved = store.with(|s| s.queue_save_drive_with_ask(entry, Some(pending), Some(lane_name), &[event], actor))?;
    Ok(saved.map(|(ask, created)| {
        if created {
            opened_asks.push(ask.clone());
        }
        ask
    }))
}
