use super::QueueEntry;

pub(crate) const LAST_FAILURE_NOTE: &str = "last_failure";

pub(crate) const LAST_FAILURE_HEAD_NOTE: &str = "last_failure_head";

pub(crate) fn record_findings(entry: &mut QueueEntry, head: Option<&str>, findings: &str) {
    if findings.trim().is_empty() {
        return;
    }
    entry
        .workflow
        .notes
        .insert(LAST_FAILURE_NOTE.into(), findings.trim().to_string());
    match head {
        Some(h) => entry
            .workflow
            .notes
            .insert(LAST_FAILURE_HEAD_NOTE.into(), h.to_string()),
        None => entry.workflow.notes.remove(LAST_FAILURE_HEAD_NOTE),
    };
}

pub(crate) const OWNER_NOTES_KEY: &str = "owner";

pub(crate) fn short_digest(digest: &str) -> &str {
    digest.get(..12).unwrap_or(digest)
}
