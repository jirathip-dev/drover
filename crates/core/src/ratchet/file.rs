//! `drover ratchet file` (ADR §5 and §8):
//!
//! - `--kind idea --share <x>`: file an architect idea issue, queued by its share of the goal (every ratchet job).
//! - `--kind removal`: file an unqueued `proposal:` issue and one owner ask `[queue it] [keep it]` (`shrink` only).
//! - `--kind counterexample`: file a `bug`/`repro` issue queued on top (`bug-tests` and `invariants` only).

use super::job::{BUG_TESTS, INVARIANTS, SHRINK};
use super::share::{place, Goal, Share};
use super::store;
use crate::model::AskRecord;
use crate::service::DroverService;
use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use serde_json::json;

/// Ask kind opened by `drover ratchet file --kind removal`.
pub(crate) const REMOVAL_ASK_KIND: &str = "ratchet-removal";
/// Owner ask option that enqueues the removal proposal issue.
pub(crate) const REMOVAL_QUEUE_OPTION: &str = "queue it";
/// Owner ask option that keeps the feature and closes the removal proposal issue.
pub(crate) const REMOVAL_KEEP_OPTION: &str = "keep it";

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

/// One filed counterexample bug (`--kind counterexample`, `bug-tests` and `invariants` only).
#[derive(Debug, Clone, Serialize)]
pub struct CounterexampleFiled {
    pub repo: String,
    pub issue: u64,
    pub url: String,
    pub job: String,
    pub title: String,
    /// The repo's queue after placing it at the front.
    pub queue: Vec<u64>,
}

/// One filed feature-removal proposal (`--kind removal`, `shrink` only).
#[derive(Debug, Clone, Serialize)]
pub struct RemovalFiled {
    pub repo: String,
    pub issue: u64,
    pub url: String,
    pub job: String,
    pub title: String,
    pub ask_id: String,
}

/// Validate `from` belongs to an open ratchet job issue on `repo` (`RATCHET_LANE`).
fn require_ratchet_job_issue(svc: &DroverService, repo: &str, from: u64) -> Result<String> {
    let (job, terminal) = svc.with_store_ro(|s| -> Result<(Option<String>, bool)> {
        let job = store::job_of_issue(s, repo, from)?.map(|(j, _)| j);
        let terminal = s.queue_get(repo, from)?.is_some_and(|e| e.stage.is_terminal());
        Ok((job, terminal))
    })??;
    let Some(job) = job else {
        bail!("REFUSED RATCHET_LANE: #{from} is not a ratchet job's issue: `drover ratchet file` files from one");
    };
    if terminal {
        bail!("REFUSED RATCHET_LANE: #{from} ({job}) is no longer open");
    }
    if let Ok(issue) = svc.host(repo).and_then(|h| h.get_issue(from)) {
        if !issue.state.eq_ignore_ascii_case("open") {
            bail!("REFUSED RATCHET_LANE: #{from} ({job}) is closed");
        }
    }
    Ok(job)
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
    let job = require_ratchet_job_issue(svc, repo, from)?;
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

/// File a broken-law or bug counterexample from an open `bug-tests` or `invariants` job issue on `repo`, queued on
/// top with `bug` and `repro` labels (no owner card). Refused with `RATCHET_LANE` from any other issue or job.
pub fn file_counterexample(
    svc: &DroverService,
    repo: &str,
    from: u64,
    title: &str,
    body: &str,
    actor: &str,
) -> Result<CounterexampleFiled> {
    let job = require_ratchet_job_issue(svc, repo, from)?;
    if job != BUG_TESTS && job != INVARIANTS {
        bail!(
            "REFUSED RATCHET_LANE: --kind counterexample is only allowed from a `{BUG_TESTS}` or `{INVARIANTS}` job \
             issue (#{from} is `{job}`)"
        );
    }
    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        bail!("a counterexample needs a --title");
    }
    let full_body = format!(
        "{}\n\n---\nCounterexample filed by `drover ratchet file --kind counterexample` from #{from} (`{job}`).\n",
        body.trim_end()
    );
    let labels = vec!["bug".to_string(), "repro".to_string()];
    let issue = svc.create_issue(repo, trimmed_title, &full_body, &labels, false, actor)?;
    drop(svc.queue_add_front_known(repo, issue.number, Some(&issue.title), Some(&issue.url), &labels, actor)?);
    let queue = svc.with_store(|s| {
        store::record_counterexample(s, repo, &job, from, issue.number, trimmed_title, actor)?;
        Ok(s.queue_list(Some(repo), false)?.iter().map(|e| e.issue).collect())
    })?;
    Ok(CounterexampleFiled {
        repo: repo.to_string(),
        issue: issue.number,
        url: issue.url,
        job,
        title: trimmed_title.to_string(),
        queue,
    })
}

fn proposal_title(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("proposal:"))
    {
        trimmed.to_string()
    } else {
        format!("proposal: {trimmed}")
    }
}

/// File a feature-removal proposal from `shrink` issue `from` on `repo`: an unqueued `proposal:` issue plus one
/// owner ask (`[queue it] [keep it]`). Refused with `RATCHET_LANE` from any non-`shrink` job issue.
pub fn file_removal(
    svc: &DroverService,
    repo: &str,
    from: u64,
    title: &str,
    body: &str,
    actor: &str,
) -> Result<RemovalFiled> {
    let job = require_ratchet_job_issue(svc, repo, from)?;
    if job != SHRINK {
        bail!("REFUSED RATCHET_LANE: --kind removal is only allowed from a `{SHRINK}` job issue (#{from} is `{job}`)");
    }
    if title.trim().is_empty() {
        bail!("a removal proposal needs a --title");
    }
    let full_title = proposal_title(title);
    let full_body = format!(
        "{}\n\n---\nFeature removal proposal filed by `drover ratchet file --kind removal` from #{from} (`{job}`).\n\
         Owner decision requested via ask (`[{REMOVAL_QUEUE_OPTION}]` / `[{REMOVAL_KEEP_OPTION}]`); this issue is \
         unqueued until approved.\n",
        body.trim_end()
    );
    let labels = vec!["proposal".to_string(), SHRINK.to_string()];
    let issue = svc.create_issue(repo, &full_title, &full_body, &labels, false, actor)?;
    let question = format!(
        "Shrink proposal #{}: {full_title} (from #{from}). Queue removal or keep the feature?",
        issue.number
    );
    let options = vec![REMOVAL_QUEUE_OPTION.to_string(), REMOVAL_KEEP_OPTION.to_string()];
    let ask = svc.create_ask(repo, Some(issue.number), REMOVAL_ASK_KIND, &question, &options, actor)?;
    svc.with_store(|s| store::record_removal(s, repo, &job, from, issue.number, &full_title, &ask.id, actor))?;
    Ok(RemovalFiled {
        repo: repo.to_string(),
        issue: issue.number,
        url: issue.url,
        job,
        title: full_title,
        ask_id: ask.id,
    })
}

/// Act on an answered `kind = "ratchet-removal"` owner ask: `"queue it"` enqueues the proposal issue at the end of
/// its repo's queue; `"keep it"` comments and closes the proposal issue on the host.
pub(crate) fn apply_removal_ask_answer(svc: &DroverService, ask: &AskRecord, actor: &str) {
    let (Some(issue_n), Some(answer)) = (ask.issue, ask.answer.as_deref().map(str::trim)) else {
        return;
    };
    if answer.eq_ignore_ascii_case(REMOVAL_QUEUE_OPTION) {
        if let Err(err) = svc.queue_add(&ask.repo, issue_n, actor) {
            log_removal_ask_error(svc, &ask.repo, issue_n, &ask.id, "queue", &err, actor);
        }
    } else if answer.eq_ignore_ascii_case(REMOVAL_KEEP_OPTION) {
        let res = svc.host(&ask.repo).and_then(|host| {
            drop(host.comment_issue(
                issue_n,
                &format!("Feature kept by {actor} (ask {}). Closing removal proposal.", ask.id),
            ));
            host.close_issue(issue_n)
        });
        if let Err(err) = res {
            log_removal_ask_error(svc, &ask.repo, issue_n, &ask.id, "keep", &err, actor);
        }
    }
}

fn log_removal_ask_error(
    svc: &DroverService,
    repo: &str,
    issue: u64,
    ask_id: &str,
    action: &str,
    err: &anyhow::Error,
    actor: &str,
) {
    drop(svc.append_event(
        repo,
        Some(issue),
        "ratchet-removal-ask-failed",
        actor,
        &json!({ "ask": ask_id, "action": action, "error": format!("{err:#}") }),
    ));
}
