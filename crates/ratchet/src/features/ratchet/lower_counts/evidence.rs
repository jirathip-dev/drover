use super::{lowered, rejection, Lowered, Of, Standing};
use crate::db::Store;
use crate::model::{CheckState, EventRecord};
use crate::ratchet::store::{rows_at, ROW};
use crate::ratchet::verdict::Row;
use anyhow::Result;
use serde_json::Value;

const PASSED: &str = "checks-pass";

enum Evidence {
    Enough,
    OfAnother,
    Unrecorded,
    Open,
    Rejected(String),
}

struct AtHead<'a> {
    s: &'a Store,
    repo: &'a str,
    issue: u64,
    pr: Option<u64>,
    head_sha: &'a str,
}

/// What a pass on the host counts as for this issue and PR: failed after the owner's no, or no check at all if the counts were checked for another one. `None` if the pass stands.
pub fn instead_of_pass(s: &Store, repo: &str, (issue, pr): (u64, u64), head_sha: &str) -> Result<Option<CheckState>> {
    let at = AtHead {
        s,
        repo,
        issue,
        pr: Some(pr),
        head_sha,
    };
    Ok(match at.evidence()? {
        Evidence::Rejected(_) => Some(CheckState::Fail),
        Evidence::OfAnother => Some(CheckState::None),
        Evidence::Unrecorded if !at.passed_since(at.last_row()?)? => Some(CheckState::None),
        Evidence::Unrecorded | Evidence::Open | Evidence::Enough => None,
    })
}

pub(crate) fn merge_refusal(s: &Store, repo: &str, issue: u64, head_sha: &str) -> Result<Option<String>> {
    let at = AtHead {
        s,
        repo,
        issue,
        pr: super::pr_number(s, repo, issue)?,
        head_sha,
    };
    let why = match at.evidence()? {
        Evidence::Enough => return Ok(None),
        Evidence::OfAnother => {
            "this commit lowers counts, but they were checked for another issue. This PR needs its own check".into()
        }
        Evidence::Unrecorded | Evidence::Open => "lower counts need the owner's approval before merge".into(),
        Evidence::Rejected(ask) => rejection(&ask),
    };
    Ok(Some(format!("REFUSED OWNER_APPROVE: {why}")))
}

impl AtHead<'_> {
    fn evidence(&self) -> Result<Evidence> {
        let own: Vec<Row> = rows_at(self.s, self.repo, self.issue, self.head_sha, None)?
            .into_iter()
            .map(|at| at.row)
            .collect();
        if self.lowered_only_for_another(&own)? && !self.passed_since(0)? {
            return Ok(Evidence::OfAnother);
        }
        let measured = numbers_of(own.iter().filter(|r| lowered(r)).map(|r| (&r.job, r.base, r.head)));
        if measured.is_empty() {
            return Ok(Evidence::Enough);
        }
        let Some(pr) = self.pr else {
            return Ok(Evidence::Unrecorded);
        };
        let of = Of {
            repo: self.repo,
            issue: self.issue,
            pr,
        };
        let same = |counts: &Vec<Lowered>| numbers_of(counts.iter().map(|c| (&c.job, c.base, c.head))) == measured;
        let Some(counts) = of.at_head(self.s, self.head_sha)?.filter(same) else {
            return Ok(Evidence::Unrecorded);
        };
        Ok(match of.standing(self.s, &counts)? {
            Standing::Approved => Evidence::Enough,
            Standing::Rejected(ask) => Evidence::Rejected(ask),
            Standing::Open(_) => Evidence::Open,
        })
    }

    fn events(&self, kind: &str) -> Result<Vec<EventRecord>> {
        let mut events = self.s.events_of_kinds(self.repo, &[kind])?;
        events.retain(|e| e.data.get("head_sha").and_then(Value::as_str) == Some(self.head_sha));
        Ok(events)
    }

    fn lowered_only_for_another(&self, own: &[Row]) -> Result<bool> {
        let measured_here = |r: &Row| own.iter().any(|o| o.job == r.job && o.metric == r.metric);
        Ok(self
            .events(ROW)?
            .into_iter()
            .filter(|e| e.issue != Some(self.issue))
            .filter_map(|e| serde_json::from_value::<Row>(e.data).ok())
            .any(|row| lowered(&row) && !measured_here(&row)))
    }

    fn last_row(&self) -> Result<i64> {
        let rows = self.events(ROW)?;
        let own = rows.iter().filter(|e| e.issue == Some(self.issue));
        Ok(own.map(|e| e.seq).max().unwrap_or_default())
    }

    fn passed_since(&self, seq: i64) -> Result<bool> {
        let Some(pr) = self.pr else { return Ok(false) };
        let own = |e: &EventRecord| e.issue == Some(self.issue) && e.data.get("pr").and_then(Value::as_u64) == Some(pr);
        Ok(self.events(PASSED)?.iter().any(|e| e.seq > seq && own(e)))
    }
}

fn numbers_of<'a>(counts: impl Iterator<Item = (&'a String, f64, f64)>) -> Vec<String> {
    let mut all: Vec<String> = counts.map(|(job, base, head)| format!("{job} {base} {head}")).collect();
    all.sort();
    all
}
