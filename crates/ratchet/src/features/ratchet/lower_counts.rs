use super::check::{Lab, Outcome, Pr};
use super::invariants::{multiset_diff, reject_at_head, LAW_APPROVE_OPTION, LAW_REJECT_OPTION};
use super::recipe::{Better, Metric};
use super::verdict::{num, verdict, Refusal, Row, Verdict};
use crate::db::{Store, StoreAccess};
use crate::model::notes::short_digest;
use crate::model::AskRecord;
use crate::service_api::ServiceApi;
use anyhow::{ensure, Result};
use drover_laws::ratchet::CountDrop;
use serde::{Deserialize, Serialize};
use serde_json::json;

mod evidence;
pub(super) mod recount;
mod standing;
pub use evidence::instead_of_pass;
pub(super) use evidence::merge_refusal;
use standing::{Of, Standing};

pub(crate) const COUNTS_ASK_KIND: &str = "lower-counts";
pub(crate) const LOWER_COUNTS: &str = "lower-counts";
/// What the commit status says after the owner said no.
pub const REJECTED: &str = "lower counts rejected by owner";
const COUNTED_JOBS: [&str; 2] = ["invariants", "bug-tests"];

/// What a count no longer finds after a PR, and what it finds only after it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Names {
    pub gone: Vec<String>,
    pub new: Vec<String>,
}

/// One count that a PR lowers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lowered {
    pub job: String,
    /// Without private names, as the unit and the names.
    pub metric: String,
    pub unit: String,
    pub base: f64,
    pub head: f64,
    pub names: Option<Names>,
}

impl Lowered {
    fn drop(&self) -> CountDrop {
        CountDrop {
            base: self.base,
            head: self.head,
        }
    }

    fn names_all_of(&self, other: &Self) -> bool {
        match (&self.names, &other.names) {
            (Some(here), Some(there)) => multiset_diff(&here.gone, &there.gone).0.is_empty(),
            (here, there) => here == there,
        }
    }

    fn numbers(&self) -> String {
        format!("{} {} → {}", self.metric, num(self.base), num(self.head))
    }
}

fn lowered(row: &Row) -> bool {
    let counted = COUNTED_JOBS.contains(&row.job.as_str()) && row.runs == 1 && row.band_pct == 0.0;
    counted && row.better == Better::Higher && verdict(row) == Verdict::Worse
}

fn all_numbers(counts: &[Lowered]) -> String {
    counts.iter().map(Lowered::numbers).collect::<Vec<_>>().join(", ")
}

pub(super) fn of_owner(out: &Outcome) -> Option<String> {
    (out.refusals.is_empty() && !out.lowered.is_empty()).then(|| all_numbers(&out.lowered))
}

fn decided(answer: &str) -> Option<bool> {
    let is = |option: &str| answer.trim().eq_ignore_ascii_case(option);
    (is(LAW_APPROVE_OPTION) || is(LAW_REJECT_OPTION)).then(|| is(LAW_APPROVE_OPTION))
}

fn pr_number(s: &Store, repo: &str, issue: u64) -> Result<Option<u64>> {
    Ok(s.queue_get(repo, issue)?.and_then(|e| e.pr_number))
}

/// Refuses a lane that answers this ask itself: only the owner may approve lower counts.
pub fn check_lane_may_answer(s: &Store, id: &str) -> Result<()> {
    let asks_counts = s.get_ask(id)?.is_some_and(|a| a.kind == COUNTS_ASK_KIND);
    ensure!(
        !asks_counts,
        "ask `{id}` approves lower counts, so only the owner may answer it, not a lane"
    );
    Ok(())
}

pub(super) fn rows_to_judge(
    store: StoreAccess<'_>,
    pr: &Pr<'_>,
    lab: Option<&mut (dyn Lab + 'static)>,
    wanted: &[(String, Metric)],
    out: &mut Outcome,
) -> Result<Vec<Row>> {
    let rows: Vec<Row> = out.rows.iter().map(|at| at.row.clone()).collect();
    let Some(lab) = lab else { return Ok(rows) };
    let mut counts = Vec::new();
    for row in rows.iter().filter(|r| lowered(r)) {
        match described(lab, wanted, row, pr.head_sha) {
            Ok(count) => counts.push(count),
            Err(err) => {
                out.missed(&row.job, &row.metric, err)?;
                return Ok(rows);
            }
        }
    }
    if counts.is_empty() {
        return Ok(rows);
    }
    let standing = store.with(|s| {
        let of = pr_number(s, pr.repo, pr.issue)?.map(|number| Of::new(pr, number));
        of.map(|of| of.standing(s, &counts)).transpose()
    })?;
    out.lowered = counts;
    match standing {
        Some(Standing::Approved) => return Ok(rows.into_iter().filter(|r| !lowered(r)).collect()),
        Some(Standing::Rejected(ask)) => out.rejected_counts = Some(ask),
        Some(Standing::Open(open)) => out.open_counts = open,
        None => {}
    }
    Ok(rows)
}

fn described(lab: &mut dyn Lab, wanted: &[(String, Metric)], row: &Row, head_sha: &str) -> Result<Lowered> {
    let of_row = |(job, m): &&(String, Metric)| *job == row.job && m.name == row.metric;
    let mut of_job = wanted.iter().filter(|(job, _)| *job == row.job);
    let place = of_job.position(|(_, m)| m.name == row.metric);
    let names = wanted.iter().find(of_row).map(|(_, m)| lab.names(m)).transpose()?;
    let head = short_digest(head_sha);
    let mask = |text: &str| masked_at(lab, text, head);
    let count = format!("{head}, count {}", place.map_or(0, |p| p + 1));
    Ok(Lowered {
        job: row.job.clone(),
        metric: masked_at(lab, &row.metric, &count),
        unit: lab.mask(&row.unit),
        base: row.base,
        head: row.head,
        names: names.flatten().map(|n| n.shown(&mask)),
    })
}

pub(super) fn settle(out: &mut Outcome) {
    let only_counts = out
        .refusals
        .iter()
        .all(|r| matches!(r, Refusal::Worse(row) if lowered(row)));
    if out.errors.is_empty() && only_counts && !out.open_counts.is_empty() {
        out.refusals.clear();
    } else {
        out.open_counts.clear();
        if only_counts && out.rejected_counts.is_none() && out.errors.only_of_the_host() {
            out.refusals.clear();
        }
        let said_no = out
            .rejected_counts
            .iter()
            .map(|ask| Refusal::OwnerApprove(rejection(ask)));
        out.refusals.extend(said_no);
    }
}

fn rejection(ask: &str) -> String {
    format!("the owner said no to these lower counts (ask {ask})")
}

impl Names {
    pub(crate) fn between(base: &[String], head: &[String]) -> Self {
        let (new, gone) = multiset_diff(base, head);
        Self { gone, new }
    }

    fn shown(self, mask: &dyn Fn(&str) -> String) -> Self {
        let all = |names: Vec<String>| names.iter().map(|n| mask(n)).collect();
        Self {
            gone: all(self.gone),
            new: all(self.new),
        }
    }
}

fn masked_at(lab: &dyn Lab, text: &str, place: &str) -> String {
    let shown = lab.mask(text);
    if shown == text {
        shown
    } else {
        format!("{shown} (at {place})")
    }
}

fn listed(names: &[String]) -> String {
    let all: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    all.join(", ")
}

fn question(of: &Of<'_>, counts: &[Lowered]) -> String {
    let Of { repo, issue, pr } = of;
    let mut lines = vec![format!(
        "{repo}#{issue}: PR #{pr} passes its other checks, but it lowers these counts. May it?\n"
    )];
    for c in counts {
        lines.push(format!(
            "- **{}**: {} → {} {}",
            c.metric,
            num(c.base),
            num(c.head),
            c.unit
        ));
        match &c.names {
            None => lines.push("  - The repo's own recipe gives only the number, no names.".into()),
            Some(names) => {
                let part = |what: &str, names: &[String]| {
                    (!names.is_empty()).then(|| format!("  - {what}: {}", listed(names)))
                };
                lines.extend(part("Goes", &names.gone));
                lines.extend(part("New", &names.new));
            }
        }
    }
    lines.push(
        "\n`approve` counts only for this PR and only down to these numbers. `reject` sends the PR back for a fix."
            .into(),
    );
    lines.join("\n")
}

fn record(
    s: &Store,
    of: &Of<'_>,
    head_sha: &str,
    (counts, open): (&[Lowered], &[Lowered]),
    actor: &str,
) -> Result<Option<AskRecord>> {
    let (repo, issue) = (of.repo, of.issue);
    s.in_immediate_tx(|s| {
        let waits = |a: &AskRecord| a.issue == Some(issue) && a.kind == COUNTS_ASK_KIND;
        let created = if open.is_empty() || s.list_asks(Some(repo), true)?.iter().any(waits) {
            None
        } else {
            let options = [LAW_APPROVE_OPTION.to_string(), LAW_REJECT_OPTION.to_string()];
            let question = question(of, open);
            Some(s.create_ask(repo, Some(issue), COUNTS_ASK_KIND, &question, &options, actor)?)
        };
        let ask_id = created.as_ref().map(|a| a.id.clone());
        let data = json!({"pr": of.pr, "head_sha": head_sha, "counts": counts, "asked": open, "ask_id": ask_id});
        s.append_event(repo, Some(issue), LOWER_COUNTS, actor, &data)?;
        Ok(created)
    })
}

/// Asks the owner about the counts this PR lowers, once per PR at a time. True while an answer is missing.
pub fn ask_owner(
    store: StoreAccess<'_>,
    part: &Pr<'_>,
    outcome: &Outcome,
    actor: &str,
    opened: &mut Vec<AskRecord>,
    actions: &mut Vec<String>,
) -> Result<bool> {
    if outcome.lowered.is_empty() || !outcome.ok() {
        return Ok(false);
    }
    let counts = (outcome.lowered.as_slice(), outcome.open_counts.as_slice());
    let created = store.with(|s| match pr_number(s, part.repo, part.issue)? {
        Some(number) => record(s, &Of::new(part, number), part.head_sha, counts, actor),
        None => Ok(None),
    })?;
    if let Some(ask) = created {
        let counts = all_numbers(&outcome.open_counts);
        actions.push(format!(
            "{}#{}: asked the owner about lower counts ({counts}), ask {}",
            part.repo, part.issue, ask.id
        ));
        opened.push(ask);
    }
    Ok(!outcome.open_counts.is_empty())
}

enum After {
    Nothing,
    Asked(Box<AskRecord>),
    Refused(String),
}

fn after_answer(s: &Store, ask: &AskRecord, actor: &str) -> Result<After> {
    let Some(entry) = ask.issue.map(|n| s.queue_get(&ask.repo, n)).transpose()?.flatten() else {
        return Ok(After::Nothing);
    };
    let (Some(pr), Some(head)) = (
        entry.pr_number.filter(|_| !entry.stage.is_terminal()),
        entry.head_sha.clone(),
    ) else {
        return Ok(After::Nothing);
    };
    let (repo, issue) = (ask.repo.as_str(), entry.issue);
    let of = Of { repo, issue, pr };
    let Some(counts) = of.at_head(s, &head)?.filter(|c| !c.is_empty()) else {
        return Ok(After::Nothing);
    };
    match of.standing(s, &counts)? {
        Standing::Approved => Ok(After::Nothing),
        Standing::Open(open) => {
            let asked = record(s, &of, &head, (&counts, &open), actor)?;
            Ok(asked.map_or(After::Nothing, |a| After::Asked(Box::new(a))))
        }
        Standing::Rejected(id) => {
            let shown = all_numbers(&counts);
            let msg = format!("REFUSED OWNER_APPROVE: {shown}: {}", rejection(&id));
            let head = reject_at_head(s, &ask.repo, entry, &msg, REJECTED, actor)?;
            Ok(head.map_or(After::Nothing, After::Refused))
        }
    }
}

pub fn apply_answer(svc: &impl ServiceApi, ask: &AskRecord, actor: &str) {
    match svc.with_store(|s| s.in_immediate_tx(|s| after_answer(s, ask, actor))) {
        Ok(After::Nothing) => {}
        Ok(After::Asked(again)) => svc.announce_ask(&again),
        Ok(After::Refused(head)) => {
            if let Ok(host) = svc.host(&ask.repo) {
                drop(host.post_commit_status(&head, "failure", "drover/checks", REJECTED));
            }
        }
        Err(err) => {
            let data = json!({"ask": ask.id, "error": format!("{err:#}")});
            drop(svc.append_event(&ask.repo, ask.issue, "lower-counts-ask-failed", actor, &data));
        }
    }
}

#[cfg(test)]
mod tests;
