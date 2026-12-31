use super::{Check, ERROR_WAIT, RUNNING};
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, Store, StoreAccess};
use crate::drive::batch::{one_line, MAX_ERRORS};
use crate::drive::stuck_merge::pause;
use crate::flow::{FlowAction, IssueFacts};
use crate::model::{HostErrors, PARK_FOR_INSPECTION_OPTION, RETRY_CHECK_OPTION};
use crate::process::is_host_fault;
use serde_json::json;

const RETRY_SECS: i64 = 60;

fn note(errors: &HostErrors) -> String {
    format!(
        "{ERROR_WAIT}: the host broke (try {} of {MAX_ERRORS}): {}",
        errors.tries, errors.why
    )
}

fn count(before: Option<HostErrors>, head: &str, error: &str) -> HostErrors {
    let before = before.filter(|e| e.head == head).map_or(0, |e| e.tries);
    let tries = before.saturating_add(1);
    HostErrors {
        head: head.into(),
        tries,
        retry_at: Store::now_ts().saturating_add(pause(RETRY_SECS, tries)),
        why: one_line(error),
    }
}

pub(in crate::drive) fn route(facts: &IssueFacts, action: FlowAction) -> FlowAction {
    let FlowAction::RunChecks { pr_number, head_sha } = &action else {
        return action;
    };
    let entry = &facts.entry;
    let Some(errors) = entry.workflow.host_errors.as_ref().filter(|e| e.head == *head_sha) else {
        return action;
    };
    if errors.tries >= MAX_ERRORS {
        return FlowAction::EscalateAsk {
            question: format!(
                "{}#{} (PR #{pr_number}) has no check result: this host broke {} times in a row. Nothing is known to be \
                 wrong with the PR. Free up the host, then run the check again.\nLast error: {}",
                entry.repo, entry.issue, errors.tries, errors.why
            ),
            options: vec![RETRY_CHECK_OPTION.into(), PARK_FOR_INSPECTION_OPTION.into()],
        };
    }
    if errors.retry_at > facts.now {
        return FlowAction::Wait { reason: note(errors) };
    }
    action
}

/// The reservation of a running check, for when it ends without a result.
pub struct ErrorMarker {
    repo: String,
    issue: u64,
    head: String,
    expected: ExpectedPrState,
}

impl Check {
    pub fn marker(&self) -> ErrorMarker {
        ErrorMarker {
            repo: self.entry.repo.clone(),
            issue: self.entry.issue,
            head: self.head.clone(),
            expected: ExpectedPrState::from_entry(&self.entry),
        }
    }
}

impl ErrorMarker {
    /// Record `err` as `checks-error` and release the reservation, so that the check runs again. No head fails and no round is spent.
    pub fn record(&self, cfg: &RepoConfig, store: StoreAccess<'_>, err: &anyhow::Error, actor: &str) {
        let error = cfg.scrub(&format!("{err:#}"));
        let (repo, issue) = (&self.repo, self.issue);
        drop(store.with(|s| {
            s.queue_edit_check_wait(repo, issue, &self.expected, RUNNING, |entry| {
                let failed = &mut entry.workflow.host_errors;
                let before = failed.take();
                entry.waiting = Some(if is_host_fault(err) {
                    note(failed.insert(count(before, &self.head, &error)))
                } else {
                    format!("{ERROR_WAIT}: {error}")
                });
            })
        }));
        let data = json!({"error": error});
        drop(store.with(|s| s.append_event(repo, Some(issue), "checks-error", actor, &data)));
    }
}

#[cfg(test)]
mod tests;
