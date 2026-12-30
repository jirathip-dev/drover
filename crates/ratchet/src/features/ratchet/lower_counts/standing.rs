use super::{decided, Lowered, COUNTS_ASK_KIND, LOWER_COUNTS};
use crate::db::Store;
use crate::model::EventRecord;
use crate::ratchet::check::Pr;
use anyhow::Result;
use drover_laws::ratchet::approval_covers;
use serde_json::Value;

#[derive(Debug, PartialEq)]
pub(super) enum Standing {
    Approved,
    Rejected(String),
    Open(Vec<Lowered>),
}

struct Decision {
    ask: String,
    approved: bool,
    counts: Vec<Lowered>,
}

pub(super) struct Of<'a> {
    pub repo: &'a str,
    pub issue: u64,
    pub pr: u64,
}

impl<'a> Of<'a> {
    pub(super) fn new(part: &Pr<'a>, pr: u64) -> Self {
        Self {
            repo: part.repo,
            issue: part.issue,
            pr,
        }
    }

    fn recorded(&self, s: &Store) -> Result<Vec<EventRecord>> {
        let mut events = s.events_of_kinds(self.repo, &[LOWER_COUNTS])?;
        events.retain(|e| e.issue == Some(self.issue) && e.data.get("pr").and_then(Value::as_u64) == Some(self.pr));
        Ok(events)
    }

    pub(super) fn at_head(&self, s: &Store, head_sha: &str) -> Result<Option<Vec<Lowered>>> {
        let recorded = self.recorded(s)?;
        let here = |e: &&EventRecord| text(&e.data, "head_sha") == Some(head_sha);
        Ok(recorded.iter().rev().find(here).map(|e| counts_in(&e.data, "counts")))
    }

    fn decisions(&self, s: &Store) -> Result<Vec<Decision>> {
        let asks = s.list_asks(Some(self.repo), false)?;
        let answer = |id: &str| {
            let ask = asks.iter().find(|a| a.id == id && a.kind == COUNTS_ASK_KIND)?;
            decided(ask.answer.as_deref()?)
        };
        let decision = |e: &EventRecord| {
            let ask = text(&e.data, "ask_id")?;
            Some(Decision {
                ask: ask.to_string(),
                approved: answer(ask)?,
                counts: counts_in(&e.data, "asked"),
            })
        };
        Ok(self.recorded(s)?.iter().filter_map(decision).collect())
    }

    pub(super) fn standing(&self, s: &Store, counts: &[Lowered]) -> Result<Standing> {
        let decisions = self.decisions(s)?;
        let uncovered = |c: &&Lowered| !decisions.iter().any(|d| d.covers(c));
        let open: Vec<Lowered> = counts.iter().filter(uncovered).cloned().collect();
        if open.is_empty() {
            return Ok(Standing::Approved);
        }
        let rejected = decisions.iter().rev().find(|d| d.refuses(&open));
        Ok(rejected.map_or(Standing::Open(open), |d| Standing::Rejected(d.ask.clone())))
    }
}

fn text<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key).and_then(Value::as_str)
}

fn counts_in(data: &Value, key: &str) -> Vec<Lowered> {
    let counts = data.get(key).cloned().unwrap_or_default();
    serde_json::from_value(counts).unwrap_or_default()
}

impl Decision {
    fn on(&self, now: &Lowered) -> Option<&Lowered> {
        self.counts.iter().find(|c| c.job == now.job && c.metric == now.metric)
    }

    fn covers(&self, now: &Lowered) -> bool {
        let covers = |c: &Lowered| approval_covers(c.drop(), now.drop()) && c.names_all_of(now);
        self.approved && self.on(now).is_some_and(covers)
    }

    fn refuses(&self, now: &[Lowered]) -> bool {
        let as_bad = |n: &Lowered| {
            self.on(n)
                .is_some_and(|c| n.drop().lost() >= c.drop().lost() && n.names_all_of(c))
        };
        !self.approved && self.counts.len() == now.len() && now.iter().all(as_bad)
    }
}
