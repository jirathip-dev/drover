use super::background::{background_child, RUNNING};
use super::ShedRunner;
use shed_client::proto::{EventKind, ReadParams, TerminalInfo};
use shed_client::Calls;
use std::collections::BTreeSet;

const LAST_EVENTS: usize = 50;

fn what_a_turn_left(t: &TerminalInfo) -> Option<String> {
    let ended = t.session.as_ref().and_then(|s| s.turn_ended).is_some_and(|at| at > 0);
    let shown = t.reported.as_ref().filter(|r| ended && r.state == "running")?;
    if background_child(t).is_some() {
        return None;
    }
    let children = &shown.children;
    let first = children.iter().find(|c| children.iter().all(|p| p.pid != c.ppid));
    let title = || shown.note.clone().unwrap_or_default();
    Some(first.map_or_else(title, |c| format!("{} ({}m)", c.command, c.elapsed_s / 60)))
}

fn went_on(events: &[EventKind]) -> bool {
    let mut after = events
        .iter()
        .rev()
        .take_while(|e| !matches!(e, EventKind::Reply { .. }));
    after.any(|e| matches!(e, EventKind::Turn { .. } | EventKind::Text { .. }))
}

fn all_ended(events: &[EventKind]) -> bool {
    let Some(last) = events.iter().rposition(|e| matches!(e, EventKind::Reply { .. })) else {
        return false;
    };
    let (mut open_turns, mut known) = (0_usize, BTreeSet::new());
    for (at, event) in events.iter().enumerate() {
        match event {
            EventKind::Turn { .. } => open_turns += 1,
            EventKind::Reply { .. } => open_turns = open_turns.saturating_sub(1),
            EventKind::ToolCall { id, .. } if at < last => _ = known.insert(id),
            EventKind::ToolCall { id, status, .. }
                if !known.contains(id) && !matches!(status.as_str(), "completed" | "failed") =>
            {
                return false;
            }
            _ => {}
        }
    }
    open_turns == 0 && !went_on(events)
}

impl ShedRunner {
    fn last_events(&self, name: &str, n: Option<usize>) -> Option<Vec<EventKind>> {
        let read = self.client().read(&ReadParams {
            name: name.into(),
            events: true,
            n,
            ..ReadParams::default()
        });
        Some(read.ok()?.events.into_iter().map(|e| e.kind).collect())
    }

    pub(super) fn without_open_call(&self, mut t: TerminalInfo) -> TerminalInfo {
        let Some(left) = what_a_turn_left(&t) else {
            return t;
        };
        let tail = self.last_events(&t.name, Some(LAST_EVENTS));
        let all = tail
            .filter(|e| !went_on(e))
            .and_then(|_| self.last_events(&t.name, None));
        let over = all.is_some_and(|events| all_ended(&events));
        if let Some(reported) = t.reported.as_mut().filter(|_| over) {
            reported.note = Some(format!("{RUNNING}{left}"));
        }
        t
    }
}
