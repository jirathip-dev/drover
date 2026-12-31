use super::{is_drover_lane_name, LANE_NAME_PREFIX};
use anyhow::Result;

/// The request is wrong: it names a session that is not a lane of Drover. Other errors of a lane call come from Shed.
#[derive(Debug)]
pub struct NotOurLane(pub(super) String);

impl std::fmt::Display for NotOurLane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotOurLane {}

/// Refuses a session that is not named like a lane of Drover, with [`NotOurLane`].
pub fn ensure_lane_name(name: &str, action: &str) -> Result<()> {
    if is_drover_lane_name(name) {
        return Ok(());
    }
    Err(NotOurLane(format!(
        "refusing to {action} non-drover session `{name}`: lane name must start with `{LANE_NAME_PREFIX}`"
    ))
    .into())
}
