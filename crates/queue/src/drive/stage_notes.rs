use super::{tail_chars, STAGE_NOTES_MAX_CHARS};
use crate::config::RepoConfig;
use crate::db::StoreAccess;
use crate::host::RepoHost;
use crate::model::{AskRecord, QueueEntry};
use crate::shed::{LaneRunner, ALL_LINES};
use crate::tracker_text::{clean_finding, Origin, Posted};
use anyhow::Result;

pub(super) fn read(lanes: &dyn LaneRunner, lane: &str) -> Result<String> {
    let messages = lanes.lane_messages(lane).unwrap_or_default();
    if messages.is_empty() {
        return lanes.read_lane(lane, ALL_LINES);
    }
    Ok(messages.join("\n\n"))
}

pub(super) fn post(
    host: &dyn RepoHost,
    store: StoreAccess<'_>,
    actor: &str,
    cfg: &RepoConfig,
    entry: &QueueEntry,
    (stage, out): (&str, &str),
    opened_asks: &mut Vec<AskRecord>,
) -> Result<Posted> {
    let what = format!("{stage} notes");
    let origin = Origin {
        repo: &entry.repo,
        issue: Some(entry.issue),
        what: &what,
        actor,
    };
    let posted = origin.post(store, out, clean_finding(cfg, out))?;
    if !cfg.approve_pre_impl {
        origin.ask(store, &posted, opened_asks)?;
    }
    let notes = tail_chars(&posted.text, STAGE_NOTES_MAX_CHARS);
    drop(host.comment_issue(entry.issue, &format!("**drover {stage} stage**\n\n{notes}")));
    Ok(posted)
}

pub(super) fn place(posted: &Posted) -> &'static str {
    if posted.held.is_some() {
        ""
    } else {
        " The full notes are on the issue."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderKind;
    use crate::db::Store;
    use crate::drive::tests::{seed_done_lane, StubWt};
    use crate::host::fake::FakeHost;
    use crate::model::IssueStage;
    use crate::shed::FakeLaneRunner;
    use anyhow::Context;

    const LANE: &str = "drv-demo-1-design";
    const PROBLEM: &str = "The old login can be bypassed.";

    struct Seen {
        comment: String,
        kept: Vec<String>,
        notes: String,
        asks: Vec<String>,
    }

    fn harvested(provider: ProviderKind, approve: bool, screen: &str, messages: &[&str]) -> Result<Seen> {
        let cfg = RepoConfig {
            provider,
            approve_pre_impl: approve,
            private_names: vec!["Globex".into()],
            ..RepoConfig::default()
        };
        let (store, host, lanes) = (Store::open_memory()?, FakeHost::new(), FakeLaneRunner::new());
        host.create_issue("Add a login", "", &[])?;
        store.queue_add("demo", 1, None, None, "t")?;
        let mut entry = store.queue_get("demo", 1)?.context("no entry")?;
        (entry.stage, entry.lane) = (IssueStage::Design, Some(LANE.into()));
        store.queue_upsert(&entry)?;
        seed_done_lane(&lanes, LANE, 1, "design", Some(screen))?;
        let messages = messages.iter().map(ToString::to_string).collect();
        lanes.with_state(|s| s.messages.insert(LANE.into(), messages))?;
        crate::test_support::drive_demo(&cfg, &store, &host, &lanes, &StubWt([].into()))?;
        let entry = store.queue_get("demo", 1)?.context("no entry")?;
        Ok(Seen {
            comment: host.with_state(|s| s.comments.iter().map(|(_, c)| c.clone()).collect())?,
            kept: store.held_texts()?.into_iter().map(|h| h.text).collect(),
            notes: entry.workflow.notes.get("design").cloned().unwrap_or_default(),
            asks: store
                .list_asks(Some("demo"), true)?
                .into_iter()
                .map(|a| a.question)
                .collect(),
        })
    }

    #[test]
    fn bug_197_a_design_note_is_checked_whole_and_as_the_lane_wrote_it() -> Result<()> {
        let token = concat!("ghp_", "1234567890abcdef1234");
        let cut_in_half = format!("{token} {}", "x".repeat(STAGE_NOTES_MAX_CHARS.saturating_sub(10)));
        let long = |lines| format!("{PROBLEM}\n{}", "a plain line\n".repeat(lines));
        let header = "Globex sends X-Globex-Api-Key: exampleopaquevalue123 today.";
        for note in [&cut_in_half, PROBLEM, &long(400), &long(20_000), header] {
            for (approve, messages) in [(false, &[][..]), (false, &[note]), (true, &[])] {
                let seen = harvested(ProviderKind::Github, approve, note, messages)?;
                assert!(seen.comment.contains("`drover held 1`"), "{}", seen.comment);
                assert_eq!(seen.kept, [note], "the owner can read it as it was");
                assert_eq!(seen.asks.len(), 1, "one ask tells it all: {:?}", seen.asks);
                for part in [
                    "bypassed",
                    "90abcdef1234",
                    "a plain line",
                    "exampleopaquevalue123",
                    "The full notes",
                ] {
                    assert!(
                        !seen.comment.contains(part) && !seen.asks.concat().contains(part),
                        "{part}"
                    );
                }
                assert!(
                    !seen.notes.is_empty() && !seen.notes.contains("Globex"),
                    "{}",
                    seen.notes
                );
            }
        }
        let seen = harvested(ProviderKind::Anvil, false, PROBLEM, &[])?;
        assert_eq!(seen.comment, format!("**drover design stage**\n\n{PROBLEM}"));
        assert_eq!((seen.asks.len(), seen.kept.len()), (0, 0));
        Ok(())
    }

    #[test]
    fn the_words_of_the_prompt_do_not_hold_a_design_note() -> Result<()> {
        let screen = "> Design it. Never print secrets.\n[tool] read\nTwo screens for Globex.";
        let seen = harvested(
            ProviderKind::Github,
            false,
            screen,
            &["Two screens for Globex.", "A list."],
        )?;
        assert_eq!(
            seen.comment,
            "**drover design stage**\n\nTwo screens for ***.\n\nA list."
        );
        assert_eq!(seen.kept.len(), 0);
        Ok(())
    }
}
