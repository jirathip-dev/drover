//! `drover ratchet file --kind idea --share <x>` (ADR §5): file an idea as an architect issue, queued by its share.

use super::share::{place, Goal, Share};
use super::store;
use crate::service::DroverService;
use anyhow::{anyhow, bail, Result};
use serde::Serialize;

/// One filed idea.
#[derive(Debug, Clone, Serialize)]
pub struct Filed {
    pub repo: String,
    pub issue: u64,
    pub url: String,
    pub job: String,
    pub share: String,
    /// It reaches the whole goal alone or is 10x or more: queued ahead of every other idea.
    pub ahead: bool,
    /// The repo's queue after placing it.
    pub queue: Vec<u64>,
}

/// File idea `title` from ratchet job issue `from` on `repo`.
pub fn file_idea(
    svc: &DroverService,
    repo: &str,
    from: u64,
    share: &str,
    title: &str,
    body: &str,
    actor: &str,
) -> Result<Filed> {
    let (job, _) = svc
        .with_store_ro(|s| store::job_of_issue(s, repo, from))??
        .ok_or_else(|| anyhow!("#{from} is not a ratchet job's issue: `drover ratchet file` files from one"))?;
    let goal = Goal::of(&job).ok_or_else(|| anyhow!("{job} is not a ratchet job"))?;
    let share = Share::parse(share)?;
    if !share.fits(goal) {
        bail!(
            "share `{share}` is not in {job}'s unit: its whole goal is {}",
            goal.whole()
        );
    }
    if title.trim().is_empty() {
        bail!("an idea needs a --title");
    }
    let cfg = svc.config_snapshot()?;
    let label = crate::rethink::architect_label(cfg.repo(repo)?);
    let body = format!(
        "{}\n\n---\nIdea filed by `drover ratchet file` from #{from}: {job}, estimated share {share} of the whole goal \
         ({}).\n",
        body.trim_end(),
        goal.whole()
    );
    let issue = svc.create_issue(repo, title.trim(), &body, &[label], true, actor)?;
    let queue = svc.with_store(|s| {
        store::record_idea(s, repo, &job, from, issue.number, title.trim(), share, actor)?;
        let ideas = store::ideas(s, repo)?;
        let order: Vec<u64> = s.queue_list(Some(repo), false)?.iter().map(|e| e.issue).collect();
        let placed = place(&order, |n| ideas.get(&n).map(|i| i.share));
        if placed != order {
            s.queue_reorder(repo, &placed, actor)?;
        }
        Ok(placed)
    })?;
    Ok(Filed {
        repo: repo.to_string(),
        issue: issue.number,
        url: issue.url,
        job,
        share: share.to_string(),
        ahead: share.ahead(),
        queue,
    })
}
