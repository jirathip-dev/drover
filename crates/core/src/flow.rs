use crate::model::{
    CheckState, HostPr, IssueStage, QueueEntry, SpikeDecision, SpikeState, TakenOut, ONE_MORE_ROUND_OPTION,
    PARK_FOR_INSPECTION_OPTION, PARK_OPTION, REBASE_ROUND_OPTION, SPIKE_DROP_OPTION, SPIKE_PROMOTE_OPTION,
};
use drover_laws::flow_guard::{is_spike_branch, recovery_cap, round_outcome, start_work_gate, RoundOutcome, StartGate};
use drover_laws::issue::{admits, Class};
use drover_laws::merge::{grant, Evidence, Facts, MayMerge, Refused, Sha, Verdict};
use drover_laws::overlap::{may_wait_on, Peer, QueueKey};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::BuildHasher;
use std::str::FromStr;

#[derive(Debug, Clone)]
pub struct IssueFacts {
    pub entry: QueueEntry,
    pub pr: Option<HostPr>,
    pub checks: CheckState,
    pub lane_live: bool,
    pub open_ask: bool,
    pub integration: String,
    pub max_rounds: u32,
    /// Next pre-impl stage (`design` / `architect`) still to run before impl, if any.
    pub pre_impl: Option<PreImplStage>,
    /// `verify` role enabled: merge needs a second drover-laws verdict stage.
    pub verify: bool,
    /// The PR head is behind `origin/<integration>` and `update_before_review` is on.
    pub behind: bool,
    /// An earlier-queued open PR touches the same files and `serialize_overlaps` is on.
    pub overlap: Option<Overlap>,
    /// `batch_max` is on: reviews come before the first check, so reviewed PRs can share one.
    pub review_first: bool,
    /// Current unix timestamp (seconds) used to evaluate pre-PR impl retry backoff deterministically.
    pub now: i64,
}

impl IssueFacts {
    pub(crate) fn reviews_first(&self) -> bool {
        let failed = |pr| self.entry.workflow.failed_own_check(pr);
        self.review_first && !self.pr.as_ref().is_some_and(failed)
    }
}

/// An earlier-queued open PR that changes some of the same files as this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overlap {
    pub issue: u64,
    pub files: Vec<String>,
}

/// Optional stage that runs before the impl lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreImplStage {
    Design,
    Architect,
}

impl PreImplStage {
    pub(crate) const ALL: [Self; 2] = [Self::Design, Self::Architect];

    #[must_use]
    pub(crate) fn from_role(role: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|s| s.as_str().eq_ignore_ascii_case(role.trim()))
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Design => "design",
            Self::Architect => "architect",
        }
    }

    #[must_use]
    pub(crate) fn issue_stage(self) -> IssueStage {
        match self {
            Self::Design => IssueStage::Design,
            Self::Architect => IssueStage::Architect,
        }
    }
}

#[must_use]
pub(crate) fn stage_feedback_key(stage: PreImplStage) -> String {
    format!("{}-feedback", stage.as_str())
}

pub(crate) const REVIEW_STAGE: u8 = 0;
pub(crate) const VERIFY_STAGE: u8 = 1;

#[must_use]
pub(crate) fn next_pre_impl_stage(
    roles: &[String],
    role_labels: &BTreeMap<String, Vec<String>>,
    issue_labels: &[String],
    done: &[String],
) -> Option<PreImplStage> {
    roles.iter().filter_map(|r| PreImplStage::from_role(r)).find(|stage| {
        let name = stage.as_str();
        let default_labels = [name.to_string()];
        let wanted = role_labels.get(name).map_or(&default_labels[..], Vec::as_slice);
        let selected = wanted
            .iter()
            .any(|w| w == "*" || issue_labels.iter().any(|l| l.eq_ignore_ascii_case(w)));
        selected && !done.iter().any(|d| d.eq_ignore_ascii_case(name))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowAction {
    Wait {
        reason: String,
    },
    SpawnPreImpl {
        stage: PreImplStage,
    },
    SpawnImpl,
    RunChecks {
        pr_number: u64,
        head_sha: String,
    },
    Update {
        pr_number: u64,
        head_sha: String,
    },
    SpawnReview {
        pr_number: u64,
        head_sha: String,
    },
    SpawnVerify {
        pr_number: u64,
        head_sha: String,
    },
    SpawnFix {
        pr_number: u64,
        head_sha: String,
        next_round: u32,
        reason: String,
    },
    Merge {
        pr_number: u64,
        grant: MayMerge,
    },
    EscalateAsk {
        question: String,
        options: Vec<String>,
    },
    MarkMerged,
    SpawnSpike,
    FinishSpike,
    PromoteSpike,
    DropSpike,
}

/// Repeated-failure recovery cap (#3392): when `auto_recovery` is enabled and 2+ occupied issues have failed at 2+ distinct heads, freeze new starts at the currently occupied count so existing work drains instead of piling on.
#[must_use]
pub fn effective_in_flight_cap(
    configured_cap: usize,
    auto_recovery: bool,
    paused: bool,
    entries: &[QueueEntry],
) -> (usize, bool) {
    let occupied: Vec<&QueueEntry> = entries
        .iter()
        .filter(|e| e.stage.is_in_flight() || e.pr_number.is_some())
        .collect();
    let repeated_failures = occupied.iter().filter(|e| is_repeated_failure(e)).count();
    let res = recovery_cap(configured_cap, auto_recovery, paused, occupied.len(), repeated_failures);
    (res.cap, res.active)
}

#[must_use]
pub fn is_repeated_failure(e: &QueueEntry) -> bool {
    if !matches!(
        e.stage,
        IssueStage::Fix | IssueStage::Review | IssueStage::Verify | IssueStage::Checking
    ) {
        return false;
    }
    let distinct: BTreeSet<String> = e
        .failed_heads
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect();
    distinct.len() >= 2
}

/// Returns true if `issue` is a direct blocker of any currently occupied issue (#3392 deadlock escape).
#[must_use]
pub fn is_dependency_of_occupied(issue: u64, entries: &[QueueEntry]) -> bool {
    entries
        .iter()
        .any(|e| (e.stage.is_in_flight() || e.pr_number.is_some()) && e.blocked_by.contains(&issue))
}

#[must_use]
pub fn unresolved_blockers<S: BuildHasher>(entry: &QueueEntry, done_issues: &HashSet<u64, S>) -> Vec<u64> {
    entry
        .blocked_by
        .iter()
        .copied()
        .filter(|b| !done_issues.contains(b))
        .collect()
}

/// Pure deterministic transition decision for one issue — no I/O, Kani-verified merge gate.
#[must_use]
pub fn decide<S: BuildHasher>(facts: &IssueFacts, can_start_new: bool, done_issues: &HashSet<u64, S>) -> FlowAction {
    let e = &facts.entry;

    if !admits(e.stage.law().phase(), Class::Other) {
        return FlowAction::Wait {
            reason: format!("terminal ({})", e.stage.as_str()),
        };
    }

    if e.stage == IssueStage::Parked {
        return FlowAction::Wait {
            reason: "parked".into(),
        };
    }
    if e.is_claimed_at(facts.now) {
        let by = e.claimed_by.as_deref().unwrap_or("external");
        let until = e.claimed_until.unwrap_or(facts.now);
        return FlowAction::Wait {
            reason: crate::model::claim_wait_reason(by, until),
        };
    }
    if facts.open_ask {
        return FlowAction::Wait {
            reason: "waiting on owner ask".into(),
        };
    }

    let blockers = unresolved_blockers(e, done_issues);
    if !blockers.is_empty() {
        let list = blockers.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ");
        return FlowAction::Wait {
            reason: format!("blocked by {list}"),
        };
    }

    if facts.lane_live {
        return FlowAction::Wait {
            reason: format!("lane working ({})", e.stage.as_str()),
        };
    }

    if let Some(spike) = &e.workflow.spike {
        return decide_spike(facts, spike, can_start_new);
    }

    let Some(pr) = &facts.pr else {
        return start_work(facts, can_start_new);
    };

    if pr.state.eq_ignore_ascii_case("merged") {
        return FlowAction::MarkMerged;
    }
    if pr.state.eq_ignore_ascii_case("closed") {
        return start_work(facts, can_start_new);
    }

    if pr.draft {
        return FlowAction::Wait {
            reason: format!("PR #{} is draft", pr.number),
        };
    }

    if is_spike_branch(pr.head_branch.as_bytes()) {
        return FlowAction::Wait {
            reason: format!(
                "refused: PR #{} comes from spike branch `{}`, which is never merged",
                pr.number, pr.head_branch
            ),
        };
    }

    if !pr.same_repo {
        return FlowAction::Wait {
            reason: format!(
                "refused: PR #{} is from a fork or unverified head repository",
                pr.number
            ),
        };
    }

    if let Some(gone) = e.workflow.still_holds() {
        return drop_taken_out(facts, pr, gone);
    }
    if let Some(conflict) = e
        .workflow
        .update_conflict
        .as_ref()
        .filter(|c| c.head.eq_ignore_ascii_case(&pr.head_sha))
    {
        let files = conflict.scope();
        return fix_or_escalate(
            facts,
            pr,
            format!("merging origin/{} conflicts in {files}", facts.integration),
            &format!("conflicts with `origin/{}` in {files}", facts.integration),
        );
    }
    if let Some(batch) = e.workflow.batch_mark.as_ref().and_then(|m| m.failed_at(&pr.head_sha)) {
        return checks_failed(facts, pr, format!("checks failed in batch {batch}"));
    }
    if !pr.mergeable {
        return fix_or_escalate(
            facts,
            pr,
            format!("merge conflict with {}", facts.integration),
            &format!("has merge conflicts with `{}`", facts.integration),
        );
    }
    if let Some(action) = before_review_lane(facts, pr) {
        return action;
    }

    match facts.checks {
        CheckState::Pending => {
            return FlowAction::Wait {
                reason: format!("PR #{} checks pending", pr.number),
            };
        }
        CheckState::None if !facts.reviews_first() => {
            return FlowAction::RunChecks {
                pr_number: pr.number,
                head_sha: pr.head_sha.clone(),
            };
        }
        CheckState::Fail => {
            if e.stage == IssueStage::Checking
                && e.workflow
                    .failed_input
                    .as_ref()
                    .is_some_and(|f| f.matches(pr) && f.retried_unchanged)
            {
                return FlowAction::EscalateAsk {
                    question: format!(
                        "{}#{} (PR #{}) failed again with unchanged code and PR description after a fix. How should we proceed?",
                        e.repo, e.issue, pr.number
                    ),
                    options: vec![ONE_MORE_ROUND_OPTION.into(), PARK_FOR_INSPECTION_OPTION.into()],
                };
            }
            return checks_failed(facts, pr, "checks failed".into());
        }
        CheckState::None | CheckState::Pass => {}
    }

    let Ok(head) = Sha::from_str(&pr.head_sha) else {
        return FlowAction::Wait {
            reason: format!("PR #{} has invalid head sha `{}`", pr.number, pr.head_sha),
        };
    };

    let verdicts = stage_verdicts(facts);
    let merge_facts = laws_facts(facts, pr, head, &verdicts, facts.checks == CheckState::Pass);

    match grant(&merge_facts) {
        Ok(may_merge) => FlowAction::Merge {
            pr_number: pr.number,
            grant: may_merge,
        },
        Err(Refused::MainTarget) => FlowAction::Wait {
            reason: format!(
                "refused by drover-laws: cannot merge PR #{} into `{}`",
                pr.number, pr.base_branch
            ),
        },
        Err(Refused::BaseMismatch) => FlowAction::Wait {
            reason: format!(
                "PR #{} targets `{}` instead of `{}`",
                pr.number, pr.base_branch, facts.integration
            ),
        },
        Err(Refused::StaleVerdict {
            stage: Some(VERIFY_STAGE),
        }) => FlowAction::SpawnVerify {
            pr_number: pr.number,
            head_sha: pr.head_sha.clone(),
        },
        Err(Refused::NoVerdict | Refused::StaleVerdict { .. }) => FlowAction::SpawnReview {
            pr_number: pr.number,
            head_sha: pr.head_sha.clone(),
        },
        Err(Refused::VerdictFail { .. }) => {
            let stage_name = if e.last_verdict.as_deref() == Some("PASS") {
                "verify"
            } else {
                "review"
            };
            match round_outcome(e.round, facts.max_rounds) {
                RoundOutcome::Escalate => FlowAction::EscalateAsk {
                    question: format!(
                        "{}#{} (PR #{}) failed {stage_name} after {} rounds — how should we proceed?",
                        e.repo, e.issue, pr.number, e.round
                    ),
                    options: vec![ONE_MORE_ROUND_OPTION.into(), PARK_FOR_INSPECTION_OPTION.into()],
                },
                RoundOutcome::Fix { next_round } => FlowAction::SpawnFix {
                    pr_number: pr.number,
                    head_sha: pr.head_sha.clone(),
                    next_round,
                    reason: format!("{stage_name} failed"),
                },
            }
        }
        Err(Refused::CiNotGreen) if facts.checks == CheckState::None => FlowAction::RunChecks {
            pr_number: pr.number,
            head_sha: pr.head_sha.clone(),
        },
        Err(Refused::CiNotGreen | Refused::NotOurRevert | Refused::RevertNotGreen) => FlowAction::Wait {
            reason: "checks not green".into(),
        },
    }
}

fn checks_failed(facts: &IssueFacts, pr: &HostPr, reason: String) -> FlowAction {
    let e = &facts.entry;
    let question = format!(
        "{}#{} (PR #{}) failed checks after {} rounds — how should we proceed?",
        e.repo, e.issue, pr.number, e.round
    );
    fix_or_ask(facts, pr, reason, question)
}

fn fix_or_ask(facts: &IssueFacts, pr: &HostPr, reason: String, question: String) -> FlowAction {
    match round_outcome(facts.entry.round, facts.max_rounds) {
        RoundOutcome::Escalate => FlowAction::EscalateAsk {
            question,
            options: vec![ONE_MORE_ROUND_OPTION.into(), PARK_FOR_INSPECTION_OPTION.into()],
        },
        RoundOutcome::Fix { next_round } => FlowAction::SpawnFix {
            pr_number: pr.number,
            head_sha: pr.head_sha.clone(),
            next_round,
            reason,
        },
    }
}

pub(crate) fn over_bundle_limit(
    facts: &IssueFacts,
    pr: &HostPr,
    lines: usize,
    max: usize,
    reason: String,
) -> FlowAction {
    let e = &facts.entry;
    let question = format!(
        "{}#{} (PR #{}) is a bundle that still changes {lines} lines after {} rounds, over `bundle_max_lines` ({max}). Raise that limit, take an issue out with `drover triage unbundle`, or choose below.",
        e.repo, e.issue, pr.number, e.round
    );
    fix_or_ask(facts, pr, reason, question)
}

fn drop_taken_out(facts: &IssueFacts, pr: &HostPr, gone: &TakenOut) -> FlowAction {
    let e = &facts.entry;
    let issues = crate::bundle::hashes(gone.issues.iter().copied());
    let question = format!(
        "{}#{} (PR #{}) still holds the change for {issues}, taken out of the bundle ({}), after {} rounds — how should we proceed?",
        e.repo, e.issue, pr.number, gone.why, e.round
    );
    fix_or_ask(facts, pr, crate::bundle::left_note(&gone.issues, &gone.why), question)
}

pub(crate) fn fix_or_escalate(facts: &IssueFacts, pr: &HostPr, reason: String, problem: &str) -> FlowAction {
    let e = &facts.entry;
    match round_outcome(e.round, facts.max_rounds) {
        RoundOutcome::Escalate => FlowAction::EscalateAsk {
            question: format!(
                "{}#{} (PR #{}) {problem} after {} rounds",
                e.repo, e.issue, pr.number, e.round
            ),
            options: vec![REBASE_ROUND_OPTION.into(), PARK_OPTION.into()],
        },
        RoundOutcome::Fix { next_round } => FlowAction::SpawnFix {
            pr_number: pr.number,
            head_sha: pr.head_sha.clone(),
            next_round,
            reason,
        },
    }
}

fn before_review_lane(facts: &IssueFacts, pr: &HostPr) -> Option<FlowAction> {
    if !matches!(facts.checks, CheckState::None | CheckState::Pass) {
        return None;
    }
    let head = Sha::from_str(&pr.head_sha).ok()?;
    let verdicts = stage_verdicts(facts);
    let needs_review = matches!(
        grant(&laws_facts(facts, pr, head, &verdicts, true)),
        Err(Refused::NoVerdict
            | Refused::StaleVerdict {
                stage: None | Some(REVIEW_STAGE)
            })
    );
    if !needs_review {
        return None;
    }
    if let Some(o) = facts
        .overlap
        .as_ref()
        .filter(|_| facts.checks == CheckState::Pass || facts.reviews_first())
    {
        return Some(FlowAction::Wait {
            reason: overlap_wait_reason(o),
        });
    }
    facts.behind.then(|| FlowAction::Update {
        pr_number: pr.number,
        head_sha: pr.head_sha.clone(),
    })
}

pub(crate) const OVERLAP_WAIT_PREFIX: &str = "held behind #";

#[must_use]
pub(crate) fn overlap_wait_reason(overlap: &Overlap) -> String {
    format!(
        "{OVERLAP_WAIT_PREFIX}{} (both PRs change {}); review waits until it lands",
        overlap.issue,
        overlap.files.join(", ")
    )
}

fn laws_facts<'a>(
    facts: &'a IssueFacts,
    pr: &'a HostPr,
    head: Sha,
    verdicts: &'a [Verdict],
    ci_green: bool,
) -> Facts<'a> {
    Facts {
        base: pr.base_branch.as_bytes(),
        integration: facts.integration.as_bytes(),
        head,
        evidence: Evidence::Reviewed {
            updates: &[],
            verdicts,
            stages: if facts.verify { 2 } else { 1 },
            ci_green,
        },
    }
}

#[must_use]
pub(crate) fn find_overlap<S: BuildHasher>(
    me: &QueueEntry,
    entries: &[QueueEntry],
    touched: &HashMap<u64, Vec<String>, S>,
    asked: &HashSet<u64, S>,
) -> Option<Overlap> {
    find_overlap_unless(me, entries, touched, asked, |_| false)
}

pub(crate) fn find_overlap_unless<S: BuildHasher>(
    me: &QueueEntry,
    entries: &[QueueEntry],
    touched: &HashMap<u64, Vec<String>, S>,
    asked: &HashSet<u64, S>,
    mut compatible: impl FnMut(&QueueEntry) -> bool,
) -> Option<Overlap> {
    let mine: BTreeSet<&String> = touched.get(&me.issue)?.iter().collect();
    let key = |e: &QueueEntry| QueueKey {
        position: e.position,
        issue: e.issue,
    };
    let mut peers: Vec<&QueueEntry> = entries
        .iter()
        .filter(|p| {
            may_wait_on(
                key(me),
                Peer {
                    key: key(p),
                    stage: p.stage.law(),
                    asked: asked.contains(&p.issue) || p.has_claim(),
                    blocked_on_me: p.blocked_by.contains(&me.issue),
                },
            )
        })
        .collect();
    peers.sort_by_key(|p| key(p));
    peers.into_iter().find_map(|p| {
        let files: Vec<String> = touched
            .get(&p.issue)?
            .iter()
            .filter(|f| mine.contains(f))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        (!files.is_empty() && !compatible(p)).then_some(Overlap { issue: p.issue, files })
    })
}

fn decide_spike(facts: &IssueFacts, spike: &SpikeState, can_start_new: bool) -> FlowAction {
    let e = &facts.entry;
    match spike.decision {
        Some(SpikeDecision::Promote) => return FlowAction::PromoteSpike,
        Some(SpikeDecision::Drop) => return FlowAction::DropSpike,
        None => {}
    }
    if spike.findings.is_some() {
        return FlowAction::EscalateAsk {
            question: format!(
                "{}#{} spike finished: its findings note is on the issue. Promote it (file the proposed issues fresh) or drop it (delete `{}`)?",
                e.repo, e.issue, spike.branch
            ),
            options: vec![SPIKE_PROMOTE_OPTION.into(), SPIKE_DROP_OPTION.into()],
        };
    }
    if spike.started_at.is_some() {
        return FlowAction::FinishSpike;
    }
    if !can_start_new && !e.stage.is_in_flight() {
        return FlowAction::Wait {
            reason: "in-flight cap reached".into(),
        };
    }
    FlowAction::SpawnSpike
}

fn start_work(facts: &IssueFacts, can_start_new: bool) -> FlowAction {
    match start_work_gate(
        can_start_new,
        facts.entry.stage.is_in_flight(),
        facts.pre_impl.is_some(),
        facts.now,
        facts.entry.workflow.impl_retry_after,
    ) {
        StartGate::InFlightCap => FlowAction::Wait {
            reason: "in-flight cap reached".into(),
        },
        StartGate::RetryBackoff { remaining_secs } => FlowAction::Wait {
            reason: format!("impl retry backoff ({remaining_secs}s remaining)"),
        },
        StartGate::Allow => match facts.pre_impl {
            Some(stage) => FlowAction::SpawnPreImpl { stage },
            None => FlowAction::SpawnImpl,
        },
    }
}

fn parse_verdict(at: Option<&str>, verdict: Option<&str>, stage: u8) -> Option<Verdict> {
    let at = Sha::from_str(at?).ok()?;
    let pass = match verdict? {
        "PASS" => true,
        "FAIL" => false,
        _ => return None,
    };
    Some(Verdict { at, stage, pass })
}

fn stage_verdicts(facts: &IssueFacts) -> Vec<Verdict> {
    entry_verdicts(&facts.entry, facts.verify)
}

pub(crate) fn batch_grant(
    entry: &QueueEntry,
    reviewed: &str,
    batch_head: &str,
    integration: &str,
    verify: bool,
    checked: bool,
) -> Result<MayMerge, Refused> {
    let parse = |sha: &str| Sha::from_str(sha).map_err(|()| Refused::NoVerdict);
    let updates = [parse(reviewed)?];
    grant(&Facts {
        base: integration.as_bytes(),
        integration: integration.as_bytes(),
        head: parse(batch_head)?,
        evidence: Evidence::Reviewed {
            updates: &updates,
            verdicts: &entry_verdicts(entry, verify),
            stages: if verify { 2 } else { 1 },
            ci_green: checked,
        },
    })
}

fn entry_verdicts(e: &QueueEntry, verify: bool) -> Vec<Verdict> {
    if e.workflow.still_holds().is_some() {
        return Vec::new();
    }
    let review = parse_verdict(e.head_sha.as_deref(), e.last_verdict.as_deref(), REVIEW_STAGE);
    let verify = e
        .workflow
        .verify
        .as_ref()
        .filter(|_| verify)
        .and_then(|v| parse_verdict(Some(&v.sha), Some(if v.pass { "PASS" } else { "FAIL" }), VERIFY_STAGE));
    review.into_iter().chain(verify).collect()
}
