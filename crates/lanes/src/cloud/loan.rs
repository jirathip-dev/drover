use crate::db::StoreAccess;
use crate::shed::{Closed, LaneRunner};
use anyhow::Result;

/// Kill a lane for the owner. For a cloud fix that is out only the stop is saved: the next drive ends its lane and keeps what it brought back.
pub fn kill(lanes: &dyn LaneRunner, store: StoreAccess<'_>, name: &str) -> Result<Closed> {
    if !store.with(|s| s.stop_cloud_run(name))? {
        return lanes.kill_lane(name);
    }
    Ok(Closed {
        note: Some("cloud: the next drive ends this lane and keeps what it brought back".into()),
        ..Closed::default()
    })
}
