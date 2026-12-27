use super::QueueEntry;

pub const LAST_FAILURE_NOTE: &str = "last_failure";

pub const LAST_FAILURE_HEAD_NOTE: &str = "last_failure_head";

pub fn record_findings(entry: &mut QueueEntry, head: Option<&str>, findings: &str) {
    entry.workflow.merge_turn = None;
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

pub const OWNER_NOTES_KEY: &str = "owner";

pub fn short_digest(digest: &str) -> &str {
    digest.get(..12).unwrap_or(digest)
}

#[cfg(test)]
mod tests {
    use super::{record_findings, short_digest, LAST_FAILURE_HEAD_NOTE, LAST_FAILURE_NOTE};
    use crate::model::tests::queued_entry;
    use crate::model::{MergeTurn, QueueEntry};

    fn recorded(entry: &QueueEntry) -> (Option<&str>, Option<&str>) {
        let note = |key| entry.workflow.notes.get(key).map(String::as_str);
        (note(LAST_FAILURE_NOTE), note(LAST_FAILURE_HEAD_NOTE))
    }

    #[test]
    fn findings_are_kept_trimmed_with_the_head_they_were_made_at() -> serde_json::Result<()> {
        let mut entry = queued_entry(&[])?;
        record_findings(&mut entry, Some("aaa"), "  the parser drops a byte\n");
        assert_eq!(recorded(&entry), (Some("the parser drops a byte"), Some("aaa")));

        record_findings(&mut entry, Some("bbb"), " \n");
        assert_eq!(recorded(&entry), (Some("the parser drops a byte"), Some("aaa")));

        record_findings(&mut entry, None, "the lane died");
        assert_eq!(recorded(&entry), (Some("the lane died"), None));
        Ok(())
    }

    #[test]
    fn bug_381_recording_a_failure_gives_up_the_merge_turn_also_without_a_text() -> serde_json::Result<()> {
        for findings in ["the parser drops a byte", " \n"] {
            let mut entry = queued_entry(&[])?;
            entry.workflow.merge_turn = Some(MergeTurn { place: 1, since: 1 });
            record_findings(&mut entry, Some("aaa"), findings);
            assert_eq!(entry.workflow.merge_turn, None);
        }
        Ok(())
    }

    #[test]
    fn a_short_digest_is_the_first_twelve_characters_or_all_of_a_shorter_one() {
        assert_eq!(short_digest("0123456789abcdef"), "0123456789ab");
        assert_eq!(short_digest("0123456"), "0123456");
    }
}
