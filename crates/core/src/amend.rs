//! `drover amend`: owner notes on a queued or in-flight issue.
//!
//! A note lands in three places: the issue body's `## Amendments` section (what `drover triage fold` later
//! folds into the spec), the queue entry's `owner` notes (handed to every later impl and fix prompt), and the
//! issue's live lane, if it has one, as a new prompt.

use serde::{Deserialize, Serialize};

/// Heading of the issue-body section `amend` appends to.
pub(crate) const AMENDMENTS_HEADING: &str = "## Amendments";
/// Key of the owner's notes in [`crate::model::WorkflowState::notes`].
pub(crate) const OWNER_NOTES_KEY: &str = "owner";

/// What one `drover amend` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmendReport {
    pub repo: String,
    pub issue: u64,
    /// The owner notes the issue carries now, one per line.
    pub notes: String,
    /// The live lane the note was sent to.
    pub lane_notified: Option<String>,
    /// Why sending to the live lane failed; the note is saved either way.
    pub lane_error: Option<String>,
}

/// One amendment line, as the issue body and the owner notes both list it.
pub(crate) fn amendment_line(day: &str, text: &str) -> String {
    format!("- **Amendment ({day})**: {}", text.trim())
}

/// For each line of `lines`, whether it is outside every `<details>` block. `triage fold` keeps the old body,
/// `## Amendments` and all, in a closed `<details>`, and those folded lines are history, not the live section.
///
/// Only block-level tags count: a line that starts with `<details` opens a block, and a line that is just
/// `</details>` (or an opening line that also ends with it) closes one. A `<details>` quoted inside a line, as in an
/// amendment such as `handle the <details> element`, is text, not a block.
pub(crate) fn outside_details(lines: &[&str]) -> Vec<bool> {
    let mut depth = 0usize;
    lines
        .iter()
        .map(|l| {
            let t = l.trim();
            let opens = t
                .strip_prefix("<details")
                .is_some_and(|r| r.starts_with('>') || r.starts_with(char::is_whitespace));
            let closes = t.ends_with("</details>") && (opens || t == "</details>");
            if opens {
                depth = depth.saturating_add(1);
            }
            let outside = depth == 0;
            if closes {
                depth = depth.saturating_sub(1);
            }
            outside
        })
        .collect()
}

/// `body` with `line` added under its live `## Amendments` section (made at the end once), or with that
/// section's lines replaced by `line` when `replace` is set. A section folded into `<details>` is ignored, and a
/// `line` already in the section is not added again, so a retried amend leaves the body as it was.
pub(crate) fn amend_body(body: &str, line: &str, replace: bool) -> String {
    let lines: Vec<&str> = body.lines().collect();
    let visible = outside_details(&lines);
    let is_live = |i: usize| visible.get(i).copied().unwrap_or(false);
    let Some(start) =
        (0..lines.len()).find(|&i| is_live(i) && lines.get(i).is_some_and(|l| l.trim() == AMENDMENTS_HEADING))
    else {
        let base = body.trim_end();
        let sep = if base.is_empty() { "" } else { "\n\n" };
        return format!("{base}{sep}{AMENDMENTS_HEADING}\n{line}\n");
    };
    let after = start + 1;
    let end = (after..lines.len())
        .find(|&i| !is_live(i) || lines.get(i).is_some_and(|l| l.starts_with("## ")))
        .unwrap_or(lines.len());
    let old: Vec<&str> = lines.get(after..end).unwrap_or_default().to_vec();
    let mut section: Vec<&str> = if replace { Vec::new() } else { old.clone() };
    while section.last().is_some_and(|l| l.trim().is_empty()) {
        section.pop();
    }
    if !section.iter().any(|l| l.trim() == line.trim()) {
        section.push(line);
    }
    let mut out: Vec<&str> = lines.get(..after).unwrap_or_default().to_vec();
    out.extend(section);
    let rest = lines.get(end..).unwrap_or_default();
    if !rest.is_empty() {
        out.push("");
        out.extend(rest);
    }
    format!("{}\n", out.join("\n"))
}

/// The owner notes after adding `line`: appended to `existing`, or replacing them when `replace` is set.
/// A `line` already among the notes is not added again, so a retried amend leaves them as they were.
pub(crate) fn amend_notes(existing: Option<&str>, line: &str, replace: bool) -> String {
    match existing.map(str::trim).filter(|e| !e.is_empty() && !replace) {
        Some(e) if e.lines().any(|l| l.trim() == line.trim()) => e.to_string(),
        Some(e) => format!("{e}\n{line}"),
        None => line.to_string(),
    }
}

/// The prompt a live lane gets when its issue is amended.
pub(crate) fn lane_message(repo: &str, issue: u64, text: &str) -> String {
    format!(
        "Owner amendment for {repo}#{issue}: {}\nThis changes the spec: adjust your work to it now. The issue's `{AMENDMENTS_HEADING}` section lists every amendment.",
        text.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::{amend_body, amend_notes, amendment_line};

    #[test]
    fn a_quoted_details_tag_in_an_amendment_is_text() {
        let first = amendment_line("2026-12-19", "handle the <details> element");
        let body = amend_body("Problem", &first, false);
        let second = amendment_line("2026-12-20", "and `</details>` too");
        let body = amend_body(&body, &second, false);
        let third = amendment_line("2026-12-21", "done");
        let body = amend_body(&body, &third, false);
        assert_eq!(body.matches(super::AMENDMENTS_HEADING).count(), 1, "{body}");
        assert_eq!(crate::triage::amendment_count(&body), 3, "{body}");
        let folded = crate::triage::fold_body(&body, "Spec", "2026-12-22");
        assert_eq!(crate::triage::amendment_count(&folded), 0, "{folded}");
        let again = amend_body(&folded, &amendment_line("2026-12-23", "after the fold"), false);
        assert_eq!(crate::triage::amendment_count(&again), 1, "{again}");
    }

    #[test]
    fn amend_body_makes_the_section_once_then_appends() {
        let line1 = amendment_line("2026-12-19", "use the v2 API");
        let once = amend_body("Problem\n\nWanted", &line1, false);
        assert_eq!(
            once,
            "Problem\n\nWanted\n\n## Amendments\n- **Amendment (2026-12-19)**: use the v2 API\n"
        );
        let line2 = amendment_line("2026-12-20", "and log it");
        let twice = amend_body(&once, &line2, false);
        assert_eq!(twice.matches("## Amendments").count(), 1);
        assert!(twice.ends_with("v2 API\n- **Amendment (2026-12-20)**: and log it\n"));
    }

    #[test]
    fn amend_body_keeps_later_sections_and_replace_drops_old_lines() {
        let body = "Spec\n\n## Amendments\n- old one\n\n## Notes\nkeep me\n";
        let added = amend_body(body, "- new", false);
        assert_eq!(added, "Spec\n\n## Amendments\n- old one\n- new\n\n## Notes\nkeep me\n");
        let replaced = amend_body(body, "- new", true);
        assert_eq!(replaced, "Spec\n\n## Amendments\n- new\n\n## Notes\nkeep me\n");
        assert_eq!(amend_body("", "- new", false), "## Amendments\n- new\n");
    }

    #[test]
    fn amend_notes_append_or_replace() {
        assert_eq!(amend_notes(None, "- a", false), "- a");
        assert_eq!(amend_notes(Some("- a"), "- b", false), "- a\n- b");
        assert_eq!(amend_notes(Some("- a"), "- b", true), "- b");
        assert_eq!(
            amend_notes(Some("- a\n- b"), "- b", false),
            "- a\n- b",
            "a retry adds nothing"
        );
    }

    #[test]
    fn amend_body_retried_adds_the_line_once() {
        let once = amend_body("Spec", "- new", false);
        assert_eq!(amend_body(&once, "- new", false), once);
    }

    #[test]
    fn amend_body_ignores_a_section_folded_into_details() {
        let folded = crate::triage::fold_body("Spec\n\n## Amendments\n- old one\n", "New spec", "2026-12-19");
        let out = amend_body(&folded, "- new", false);
        assert!(
            out.starts_with(&folded.trim_end().to_string()),
            "folded text is untouched: {out}"
        );
        assert!(
            out.ends_with("</details>\n\n## Amendments\n- new\n"),
            "new live section after it: {out}"
        );
        assert_eq!(
            crate::triage::amendment_count(&folded),
            0,
            "folded amendments are not counted"
        );
        assert_eq!(crate::triage::amendment_count(&out), 1);
    }
}
