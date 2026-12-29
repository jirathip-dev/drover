use super::FINDINGS_HEADING;

pub(crate) fn wrapup_text(branch: &str, drover_pushes: bool) -> String {
    let verb = if drover_pushes { "Commit" } else { "Push" };
    format!(
        "Time is up for this spike. {verb} what you have to `{branch}` now, then write the `{FINDINGS_HEADING}` note \
as your final message and stop."
    )
}

pub(super) fn said(lane: &str, error: Option<&anyhow::Error>) -> String {
    error.map_or_else(
        || format!("told lane {lane} to wrap up"),
        |why| format!("but lane {lane} could not be told to wrap up: {why:#}"),
    )
}
