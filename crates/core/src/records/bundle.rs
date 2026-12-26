use super::pr_match::{default_impl_branch, unrecorded_pr};
use crate::model::{BundleLink, HostPr, IssueStage, QueueEntry};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Member {
    pub(crate) bundle: u64,
    pub(crate) issue: u64,
    pub(crate) title: String,
    pub(crate) keep_open: bool,
    pub(crate) entry: Option<QueueEntry>,
    pub(crate) waiters: Vec<u64>,
}

pub(crate) fn started(entry: &QueueEntry) -> Option<String> {
    let wf = &entry.workflow;
    if entry.stage != IssueStage::Queued {
        return Some(format!("is already at `{}`", entry.stage.as_str()));
    }
    if let Some(pr) = entry.pr_number {
        return Some(format!("has PR #{pr}"));
    }
    if let Some(lane) = &entry.lane {
        return Some(format!("has lane `{lane}`"));
    }
    if entry.has_claim() {
        let by = entry.claimed_by.as_deref().unwrap_or("an outside agent");
        return Some(format!("is claimed by {by}"));
    }
    if wf.spike.is_some() {
        return Some("is queued as a spike".into());
    }
    if let Some(stage) = wf.done.first() {
        return Some(format!("already has a finished {stage} stage"));
    }
    let tried = entry.round > 0
        || !entry.failed_heads.is_empty()
        || wf.impl_attempts > 0
        || wf.impl_branch.is_some()
        || !wf.declined_prs.is_empty();
    tried.then(|| "was started before".into())
}

fn blockers(queue: &[QueueEntry], issue: u64) -> &[u64] {
    let entry = queue.iter().find(|e| e.issue == issue);
    entry.map_or(&[][..], |e| e.blocked_by.as_slice())
}

fn waited_on(queue: &[QueueEntry], from: &[u64]) -> BTreeSet<u64> {
    let mut todo = from.to_vec();
    let mut seen = BTreeSet::new();
    while let Some(n) = todo.pop() {
        todo.extend(blockers(queue, n).iter().filter(|b| seen.insert(**b)));
    }
    seen
}

pub(crate) fn waits_on_itself(queue: &[QueueEntry], bundled: &[u64]) -> Option<u64> {
    let comes_back = |n: &u64| !bundled.contains(n) && blockers(queue, *n).iter().any(|b| bundled.contains(b));
    waited_on(queue, bundled).into_iter().find(comes_back)
}

pub(crate) fn waits_through(queue: &[QueueEntry], issue: u64, bundles: &BTreeSet<u64>) -> Option<u64> {
    waited_on(queue, &[issue])
        .into_iter()
        .find(|b| bundles.contains(b) && waited_on(queue, &[*b]).contains(&issue))
}

pub(crate) fn busy(entry: &QueueEntry) -> Option<String> {
    if let Some(lane) = &entry.lane {
        return Some(format!(
            "has lane `{lane}`: stop that lane first, which parks the bundle"
        ));
    }
    let by = entry.claimed_by.as_deref().filter(|_| entry.has_claim())?;
    Some(format!(
        "is claimed by {by}: `drover queue unclaim {} {}` releases it first",
        entry.repo, entry.issue
    ))
}

pub(crate) fn building(issue: u64, pr: &HostPr, queue: &[QueueEntry]) -> Option<u64> {
    let own = queue
        .iter()
        .find(|e| e.issue == issue)
        .map_or_else(|| format!("drover/issue-{issue}"), default_impl_branch);
    if pr.head_branch == own {
        return None;
    }
    queue
        .iter()
        .filter(|e| e.issue != issue && !e.stage.is_terminal() && matches!(e.bundle, Some(BundleLink::Of { .. })))
        .find(|e| unrecorded_pr(e, std::slice::from_ref(pr)).is_some())
        .map(|e| e.issue)
}
