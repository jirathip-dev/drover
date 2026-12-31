use super::background::background_child;
use super::is_reapable_lane_state;
use shed_client::proto::{EventKind, TerminalInfo};
use std::collections::HashSet;

pub(super) const ENDED: &str = "end_turn";
pub(super) const NO_END: &str = "the transcript does not show that the turn ended";
const EARLY_STOPS: [&str; 5] = ["auth_error", "cancelled", "max_tokens", "max_turn_requests", "refusal"];

/// For `read_lane`: everything the lane wrote, not only the end of it.
pub const ALL_LINES: usize = usize::MAX;

/// What an agent wrote, and the last of its turns that did not finish.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Transcript {
    pub messages: Vec<String>,
    /// Shed keeps this in the transcript after its report on the lane has changed.
    pub unfinished: Option<Unfinished>,
}

/// A turn that did not finish. Later turns may have finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unfinished {
    pub why: String,
    /// How many of the transcript's messages were written by the end of this turn.
    pub messages: usize,
    /// Whether no turn came after it.
    pub is_last: bool,
}

pub(crate) fn transcript(events: &[EventKind]) -> Transcript {
    let mut said = Transcript::default();
    let mut tools = HashSet::new();
    let turns = events.chunk_by(|_, next| !matches!(next, EventKind::Turn { .. }));
    for turn in turns.filter(|turn| turn.iter().any(is_of_turn)) {
        said.messages.extend(agent_messages(turn, &mut tools).0);
        said.unfinished = match why_unfinished(turn) {
            Some(why) => Some(Unfinished {
                why,
                messages: said.messages.len(),
                is_last: true,
            }),
            None => said.unfinished.map(|turn| Unfinished { is_last: false, ..turn }),
        };
    }
    if !events.iter().any(is_of_turn) {
        said.unfinished = Some(Unfinished {
            why: NO_END.into(),
            messages: 0,
            is_last: true,
        });
    }
    said
}

fn is_of_turn(event: &EventKind) -> bool {
    matches!(
        event,
        EventKind::Turn { .. } | EventKind::Reply { .. } | EventKind::Text { parent_call: None, .. }
    )
}

fn why_unfinished(turn: &[EventKind]) -> Option<String> {
    match last_reply(turn) {
        Some((_, ENDED)) => None,
        Some((_, stop)) => Some(stopped_early(stop)),
        None => Some(NO_END.into()),
    }
}

pub(super) fn last_reply(events: &[EventKind]) -> Option<(&str, &str)> {
    let last = events.iter().rev().find_map(|event| match event {
        EventKind::Turn { .. } => Some(None),
        EventKind::Reply { text, stop_reason } => Some(Some((text.as_str(), stop_reason.as_str()))),
        _ => None,
    });
    last.flatten()
}

fn stopped_early(stop: &str) -> String {
    format!("the turn stopped early: {stop}")
}

pub(super) fn turn_error(t: &TerminalInfo) -> Option<String> {
    let reported = t.reported.as_ref();
    let state = reported.map_or_default(|r| r.state.as_str());
    let note = reported.and_then(|r| r.note.as_deref()).map_or_default(str::trim);
    match state {
        "error" | "rate-limited" if note.is_empty() => Some(format!("the lane reported `{state}`")),
        "error" | "rate-limited" => Some(note.to_string()),
        "done" if EARLY_STOPS.contains(&note) => Some(stopped_early(note)),
        _ => ended_mid_turn(t, state).then(|| "the lane ended in the middle of its turn".into()),
    }
}

fn ended_mid_turn(t: &TerminalInfo, reported: &str) -> bool {
    let flow = serde_json::to_value(t.flow.state).ok();
    let is_over = !t.live() || flow.is_some_and(|f| f.as_str().is_some_and(is_reapable_lane_state));
    let has_ended = t.session.as_ref().is_some_and(|s| s.turn_ended.is_some());
    match reported {
        "done" | "hibernated" => false,
        "running" if has_ended && background_child(t).is_some() => false,
        "" => !t.live(),
        _ => is_over,
    }
}

pub(super) fn final_message(turn: &[EventKind]) -> String {
    agent_messages(turn, &mut HashSet::new()).1
}

fn agent_messages<'a>(turn: &'a [EventKind], tools: &mut HashSet<&'a str>) -> (Vec<String>, String) {
    let (mut messages, mut last): (Vec<String>, String) = Default::default();
    let (mut open, mut said) = (false, false);
    for event in turn {
        match event {
            EventKind::Text {
                text,
                parent_call: None,
            } => {
                match messages.last_mut().filter(|_| open) {
                    Some(message) => message.push_str(text),
                    None => messages.push(text.clone()),
                }
                (open, said) = (true, true);
            }
            EventKind::ToolCall { id, parent_call, .. } => {
                if tools.insert(id.as_str()) && parent_call.is_none() {
                    open = false;
                }
            }
            EventKind::Plan { parent_call: None, .. } => open = false,
            EventKind::Reply { text, .. } => {
                if !said {
                    messages.push(text.clone());
                }
                let is_last = open || !said;
                last = messages.last().filter(|_| is_last).cloned().unwrap_or_default();
                (open, said) = (false, false);
            }
            _ => {}
        }
    }
    messages.retain(|m| !m.trim().is_empty());
    (messages, last)
}

#[cfg(test)]
mod tests {
    use super::{transcript, NO_END};
    use crate::shed::{LaneRunner, ShedRunner};
    use crate::test_support::{lane_from_shed, reply, turn};
    use anyhow::Result;
    use serde_json::{json, Value};
    use shed_client::fake::Server;
    use shed_client::proto::{EventKind, Method, Phase};

    fn turn_error(flow: &str, ended: Option<u64>, reported: &Value) -> Result<(String, Option<String>)> {
        let lane = lane_from_shed(flow, ended, reported)?;
        Ok((lane.state, lane.turn_error))
    }

    #[test]
    fn bug_365_lane_messages_keep_each_message_whole_and_apart() -> Result<()> {
        let server = Server::start()?;
        let call = |id: &str, status: &str, parent: Option<&str>| json!({"event": "tool_call", "id": id, "title": "run", "status": status, "parent_call": parent});
        let text = |text: &str| json!({"event": "text", "text": text});
        let events: Vec<Value> = [
            json!({"event": "turn", "prompt": "answer it"}),
            text("Pushing while the "),
            text("cleanup finishes."),
            call("a", "pending", None),
            json!({"event": "text", "text": "from a subagent", "parent_call": "a"}),
            text("## Spike findings\n"),
            call("a", "completed", None),
            call("b", "pending", Some("a")),
            text("### Answer\nYes."),
            json!({"event": "reply", "stop_reason": "end_turn",
                   "text": "Pushing while the cleanup finishes.## Spike findings\n### Answer\nYes."}),
            json!({"event": "turn", "prompt": "time is up"}),
            json!({"event": "reply", "text": "Done.", "stop_reason": "end_turn"}),
        ]
        .into_iter()
        .zip(1..)
        .map(|(mut event, seq)| {
            if let Some(event) = event.as_object_mut() {
                event.insert("seq".into(), json!(seq));
            }
            event
        })
        .collect();
        server.answer(
            Method::Read,
            json!({"text": "", "events": events, "cursor": {"seq": 12, "screen": 0}}),
        );
        assert_eq!(
            ShedRunner::beside(&server).lane_messages("drv-demo-1-spike")?,
            [
                "Pushing while the cleanup finishes.",
                "## Spike findings\n### Answer\nYes.",
                "Done."
            ]
        );
        let asked = server.seen().into_iter().next_back().map(|(_, params)| params);
        assert_eq!(asked.and_then(|p| p.get("events").cloned()), Some(json!(true)));
        Ok(())
    }

    #[test]
    fn bug_435_a_steered_message_or_a_question_does_not_hide_what_the_agent_wrote() -> Result<()> {
        let server = Server::start()?;
        server.answer(
            Method::Read,
            json!({"text": "", "cursor": {"seq": 10, "screen": 0}, "events": [
                {"seq": 1, "event": "turn", "prompt": "answer it"},
                {"seq": 2, "event": "text", "text": "Looking."},
                {"seq": 3, "event": "tool_call", "id": "a", "title": "run", "status": "completed"},
                {"seq": 4, "event": "steer", "prompt": "check the docs too", "id": "m1", "outcome": "joined"},
                {"seq": 5, "event": "steer", "prompt": "and this", "outcome": "failed", "reason": "the turn ended"},
                {"seq": 6, "event": "question", "id": "q1", "message": "Which one?", "fields": []},
                {"seq": 7, "event": "question_closed", "id": "q1", "outcome": "accept", "fields": ["pick"]},
                {"seq": 8, "event": "text", "text": "## Spike findings\n### Answer\nYes."},
                {"seq": 9, "event": "reply", "text": "Looking.## Spike findings\n### Answer\nYes.", "stop_reason": "end_turn"},
            ]}),
        );
        assert_eq!(
            ShedRunner::beside(&server).lane_messages("drv-demo-1-spike")?,
            ["Looking.", "## Spike findings\n### Answer\nYes."]
        );
        Ok(())
    }

    #[test]
    fn the_transcript_says_which_turn_did_not_finish() {
        let early = |stop: &str| format!("the turn stopped early: {stop}");
        let ready = EventKind::Phase {
            phase: Phase::Ready,
            at_ms: 1,
        };
        let late = EventKind::Text {
            text: "Late.".into(),
            parent_call: None,
        };
        for (events, unfinished) in [
            (vec![turn(), reply("PASS", "end_turn")], None),
            (vec![ready.clone(), turn(), reply("", "end_turn")], None),
            (
                vec![turn(), reply("PASS", "max_tokens")],
                Some((early("max_tokens"), 1, true)),
            ),
            (
                vec![turn(), reply("PASS", "a reason added later")],
                Some((early("a reason added later"), 1, true)),
            ),
            (
                vec![turn(), reply("PASS", "end_turn"), turn(), reply("", "cancelled")],
                Some((early("cancelled"), 1, true)),
            ),
            (
                vec![turn(), reply("PASS", "refusal"), turn(), reply("Done.", "end_turn")],
                Some((early("refusal"), 1, false)),
            ),
            (
                vec![
                    turn(),
                    reply("PASS", "refusal"),
                    late.clone(),
                    turn(),
                    reply("", "end_turn"),
                ],
                Some((early("refusal"), 2, false)),
            ),
            (
                vec![turn(), late, turn(), reply("Done.", "end_turn")],
                Some((NO_END.into(), 1, false)),
            ),
            (
                vec![turn(), reply("PASS", "end_turn"), turn()],
                Some((NO_END.into(), 1, true)),
            ),
            (vec![ready], Some((NO_END.into(), 0, true))),
            (vec![], Some((NO_END.into(), 0, true))),
        ] {
            let got = transcript(&events).unfinished;
            assert_eq!(got.map(|t| (t.why, t.messages, t.is_last)), unfinished, "{events:?}");
        }
    }

    #[test]
    fn a_turn_that_did_not_finish_says_why() -> Result<()> {
        let flagged = json!({"state": "error", "note": "cyber_policy"});
        let cut = "the lane ended in the middle of its turn";
        for (flow, ended, reported, state, why) in [
            ("running", None, flagged.clone(), "error", "cyber_policy"),
            ("running", Some(100), flagged.clone(), "done", "cyber_policy"),
            ("gone", None, flagged, "gone", "cyber_policy"),
            (
                "running",
                None,
                json!({"state": "error"}),
                "error",
                "the lane reported `error`",
            ),
            (
                "exited",
                Some(100),
                json!({"state": "rate-limited", "note": "5h limit"}),
                "exited",
                "5h limit",
            ),
            (
                "running",
                Some(100),
                json!({"state": "done", "note": "refusal"}),
                "done",
                "the turn stopped early: refusal",
            ),
            ("gone", Some(100), json!({"state": "working"}), "gone", cut),
            (
                "gone",
                None,
                json!({"state": "running", "note": "cargo test"}),
                "gone",
                cut,
            ),
        ] {
            let got = turn_error(flow, ended, &reported)?;
            assert_eq!(got, (state.to_string(), Some(why.to_string())), "{flow} {reported}");
        }
        for (flow, ended, reported) in [
            ("running", Some(100), json!({"state": "done", "note": "end_turn"})),
            ("asleep", Some(100), json!({"state": "hibernated"})),
            ("gone", Some(100), json!({"state": "done"})),
            (
                "gone",
                Some(100),
                json!({"state": "running", "note": "running: sleep 9 (1m)"}),
            ),
            ("running", None, json!({"state": "working"})),
            ("done", Some(100), Value::Null),
        ] {
            assert_eq!(turn_error(flow, ended, &reported)?.1, None, "{flow} {reported}");
        }
        Ok(())
    }
    #[test]
    fn a_lane_that_is_over_finished_its_turn_only_if_its_last_report_says_so() -> Result<()> {
        let cut = Some("the lane ended in the middle of its turn".to_string());
        for flow in ["exited", "gone"] {
            for ended in [None, Some(100)] {
                for reported in [
                    Value::Null,
                    json!({"state": "blocked", "kind": "permission"}),
                    json!({"state": "blocked", "kind": "question", "note": "Which one?"}),
                    json!({"state": "waiting-approval", "note": "rm notes"}),
                    json!({"state": "working"}),
                    json!({"state": "running", "note": "cargo test"}),
                    json!({"state": "stuck"}),
                    json!({"state": "a state added later"}),
                ] {
                    let got = turn_error(flow, ended, &reported)?.1;
                    assert_eq!(got, cut, "{flow} {ended:?} {reported}");
                }
                for reported in [
                    json!({"state": "done", "note": "end_turn"}),
                    json!({"state": "hibernated"}),
                ] {
                    assert_eq!(
                        turn_error(flow, ended, &reported)?.1,
                        None,
                        "{flow} {ended:?} {reported}"
                    );
                }
            }
        }
        for reported in [
            json!({"state": "blocked"}),
            json!({"state": "waiting-approval"}),
            Value::Null,
        ] {
            let (state, error) = turn_error("running", None, &reported)?;
            assert_eq!(error, None, "it still waits: {state} {reported}");
        }
        Ok(())
    }
}
