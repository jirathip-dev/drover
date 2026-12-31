use super::{DriveReport, LaneCtx};
use crate::flow::{FlowAction, IssueFacts};
use crate::host::{evaluate_check_runs, evaluate_required_checks, RepoHost};
use crate::model::{CheckRunInfo, CheckState, HostPr};
use crate::records::pr_match::default_impl_branch;
use crate::trust::strangers_pr;
use anyhow::Result;
use serde_json::json;
use std::collections::BTreeSet;

const HELD: &str = " is held: ";
const CHECKS_WAIT: &str = " checks pending";
const NAMES_SHOWN: usize = 20;

pub(crate) fn is_hold(waiting: &str) -> bool {
    waiting.starts_with("PR #") && waiting.contains(HELD)
}

pub(super) fn explain(
    ctx: &LaneCtx<'_>,
    host: &dyn RepoHost,
    prs: &[HostPr],
    facts: &IssueFacts,
    action: FlowAction,
    actor: &str,
    report: &mut DriveReport,
) -> Result<FlowAction> {
    let Some((pr, why)) = strangers_branch(ctx, prs, facts, &action).or_else(|| unproven_ci(ctx, host, facts, &action))
    else {
        return Ok(action);
    };
    let (repo, issue) = (ctx.repo_name, facts.entry.issue);
    let reason = format!("PR #{}{HELD}{why}", pr.number);
    if facts.entry.waiting.as_deref() != Some(&reason) {
        report.actions.push(format!("{repo}#{issue}: {reason}"));
        let data = json!({ "pr": pr.number, "head_sha": pr.head_sha, "reason": reason });
        ctx.store
            .with(|s| s.append_event(repo, Some(issue), "pr-held", actor, &data))?;
    }
    Ok(FlowAction::Wait { reason })
}

fn strangers_branch<'a>(
    ctx: &LaneCtx<'_>,
    prs: &'a [HostPr],
    facts: &IssueFacts,
    action: &FlowAction,
) -> Option<(&'a HostPr, String)> {
    let starts = matches!(action, FlowAction::SpawnImpl | FlowAction::SpawnPreImpl { .. });
    let pr = strangers_pr(
        ctx.cfg,
        &facts.entry,
        &default_impl_branch(&facts.entry),
        prs,
        ctx.trusted_authors,
    )
    .filter(|_| starts)?;
    let (repo, issue) = (ctx.repo_name, facts.entry.issue);
    let author = pr
        .author
        .as_ref()
        .map_or_else(|| "an unnamed author".into(), |a| format!("`{a}`"));
    let why = format!(
        "it uses this issue's branch `{}`, but {author} is not trusted and not known to be Drover's own login, so no lane starts on that code. Trust the author (`drover trust add {repo} <author>`), take only this PR (`drover queue add {repo} {issue} --from-pr {}`), or close it and delete its branch.",
        pr.head_branch, pr.number
    );
    Some((pr, why))
}

fn unproven_ci<'a>(
    ctx: &LaneCtx<'_>,
    host: &dyn RepoHost,
    facts: &'a IssueFacts,
    action: &FlowAction,
) -> Option<(&'a HostPr, String)> {
    let on_checks = |reason: &str| facts.checks == CheckState::Pending && reason.ends_with(CHECKS_WAIT);
    let waits = matches!(action, FlowAction::Wait { reason } if on_checks(reason));
    let pr = facts.pr.as_ref().filter(|_| waits && ctx.cfg.uses_host_ci())?;
    let runs = host.pr_check_runs(pr).ok()?;
    let required = &ctx.cfg.remote.required_checks;
    let table = format!("`[repo.{}]` in drover.toml", ctx.repo_name);
    if required.is_empty() {
        let is_done = matches!(evaluate_check_runs(&runs), CheckState::Pass | CheckState::None);
        return is_done.then(|| {
            let seen = names(&runs);
            let why = format!(
                "`required_checks` is not set, and other green checks do not prove that the tests ran. List the checks that must pass under {table}. {seen}"
            );
            (pr, why)
        });
    }
    let passes = |allow_skipped| evaluate_required_checks(&runs, required, allow_skipped) == CheckState::Pass;
    (!passes(false) && passes(true)).then(|| {
        let why = format!(
            "the host skipped a check from `required_checks`, and a skipped check proves nothing. Let it run, or set `allow_skipped_checks = true` under {table}. {}",
            names(&runs)
        );
        (pr, why)
    })
}

fn names(runs: &[CheckRunInfo]) -> String {
    let all: BTreeSet<&str> = runs.iter().map(|r| r.name.as_str()).collect();
    if all.is_empty() {
        return "No check has reported at this head yet.".into();
    }
    let shown: Vec<String> = all.iter().take(NAMES_SHOWN).map(|n| format!("`{n}`")).collect();
    let more = match all.len().saturating_sub(NAMES_SHOWN) {
        0 => String::new(),
        left => format!(" and {left} more"),
    };
    format!("Checks at this head: {}{more}.", shown.join(", "))
}

#[cfg(test)]
mod tests;
