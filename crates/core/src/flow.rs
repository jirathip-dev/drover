use crate::model::{
    CheckState, HostPr, IssueStage, QueueEntry, SpikeDecision, SpikeState, ONE_MORE_ROUND_OPTION,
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
    /// Current unix timestamp (seconds) used to evaluate pre-PR impl retry backoff deterministically.
    pub now: i64,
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

    /// The stage a role name stands for (case-insensitive), if it is a pre-impl stage.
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

/// Workflow note key holding the owner's revision feedback on `stage`'s last notes, for its rerun.
#[must_use]
pub(crate) fn stage_feedback_key(stage: PreImplStage) -> String {
    format!("{}-feedback", stage.as_str())
}

/// drover-laws check stage of the review lane's verdict.
pub(crate) const REVIEW_STAGE: u8 = 0;
/// drover-laws check stage of the verify lane's verdict.
pub(crate) const VERIFY_STAGE: u8 = 1;

/// The first pre-impl stage, in `roles` order, that is enabled, selected by the issue's labels, and not yet done.
///
/// `roles = ["architect", "design", ..]` runs architect before design; listing them the other way round runs
/// design first. A role is selected when the issue carries one of its `role_labels` (default: the role's own
/// name); the label `*` selects every issue. Matching is case-insensitive.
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
    /// Merge `origin/<integration>` into the PR branch before its review lane.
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
    /// Spawn the time-boxed spike lane on its `wip/spike-*` branch.
    SpawnSpike,
    /// The spike lane is gone without a harvested note: drover writes the findings note itself.
    FinishSpike,
    /// The owner promoted the spike: file its proposed issues fresh and close it.
    PromoteSpike,
    /// The owner dropped the spike: delete its branch and close it.
    DropSpike,
}

/// Repeated-failure recovery cap (#3392): when `auto_recovery` is enabled and 2+ occupied issues
/// have failed at 2+ distinct heads, freeze new starts at the currently occupied count so
/// existing work drains instead of piling on.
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

    // A spike never looks at a PR: it can't reach checks, review, verify, fix or merge.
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

    // A spike's prototype branch is reference only, never merged, whoever opened the PR.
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

    // A recorded conflict for this head names its files: keep its reason even when the host also reports one.
    if let Some(conflict) = e
        .workflow
        .update_conflict
        .as_ref()
        .filter(|c| c.head.eq_ignore_ascii_case(&pr.head_sha))
    {
        let files = conflict.files.join(", ");
        return fix_or_escalate(
            facts,
            pr,
            format!("merging origin/{} conflicts in {files}", facts.integration),
            &format!("conflicts with `origin/{}` in {files}", facts.integration),
        );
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
        CheckState::None => {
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
            return match round_outcome(e.round, facts.max_rounds) {
                RoundOutcome::Escalate => FlowAction::EscalateAsk {
                    question: format!(
                        "{}#{} (PR #{}) failed checks after {} rounds — how should we proceed?",
                        e.repo, e.issue, pr.number, e.round
                    ),
                    options: vec![ONE_MORE_ROUND_OPTION.into(), PARK_FOR_INSPECTION_OPTION.into()],
                },
                RoundOutcome::Fix { next_round } => FlowAction::SpawnFix {
                    pr_number: pr.number,
                    head_sha: pr.head_sha.clone(),
                    next_round,
                    reason: "checks failed".into(),
                },
            };
        }
        CheckState::Pass => {}
    }

    // Checks are green — invoke drover-laws Kani-verified merge gate.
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
        Err(Refused::CiNotGreen | Refused::NotOurRevert | Refused::RevertNotGreen) => FlowAction::Wait {
            reason: "checks not green".into(),
        },
    }
}

/// A fix round for `reason`, or an owner ask once `max_rounds` is spent. `problem` completes the ask's question.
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

/// When the next verdict lane is a review: hold it behind an overlapping earlier PR, or first
/// update a branch that is behind `origin/<integration>`, so the review lands on a current head.
///
/// Verify is never preceded by an update: drover-laws walks no pure update once a verdict sits at
/// the head, so updating between review and verify would cost a second review round.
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
    // A shared file can delay review, but the current branch still needs its own CI result.
    if let Some(o) = facts.overlap.as_ref().filter(|_| facts.checks == CheckState::Pass) {
        return Some(FlowAction::Wait {
            reason: overlap_wait_reason(o),
        });
    }
    facts.behind.then(|| FlowAction::Update {
        pr_number: pr.number,
        head_sha: pr.head_sha.clone(),
    })
}

/// Prefix of the `waiting` text when a PR's review is held behind an overlapping earlier PR.
pub(crate) const OVERLAP_WAIT_PREFIX: &str = "held behind #";

/// Human-readable wait reason when a PR's review is held behind an overlapping earlier PR.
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

/// The earliest-queued other open PR that changes some of `me`'s files, if review should wait for it.
///
/// `touched` maps each issue with an open PR to the files it changes. A peer counts only while it can
/// still land: not terminal, parked, waiting on an ask, or blocked on `me` (which would deadlock).
#[must_use]
pub(crate) fn find_overlap<S: BuildHasher>(
    me: &QueueEntry,
    entries: &[QueueEntry],
    touched: &HashMap<u64, Vec<String>, S>,
    asked: &HashSet<u64, S>,
) -> Option<Overlap> {
    find_overlap_unless(me, entries, touched, asked, |_| false)
}

/// Keep looking past compatible peers. The heavy planner uses file overlap alone, without running Git.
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
                    asked: asked.contains(&p.issue),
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

/// The next step of a spike entry: run the lane, write the note, ask promote-or-drop, then act on the answer.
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

/// Start (or restart) work on an issue without an open PR: pending pre-impl stage first, then impl.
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

/// Review verdict (stage 0) then, with `verify` enabled, the verify verdict (stage 1).
fn stage_verdicts(facts: &IssueFacts) -> Vec<Verdict> {
    let e = &facts.entry;
    let review = parse_verdict(e.head_sha.as_deref(), e.last_verdict.as_deref(), REVIEW_STAGE);
    let verify = e
        .workflow
        .verify
        .as_ref()
        .filter(|_| facts.verify)
        .and_then(|v| parse_verdict(Some(&v.sha), Some(if v.pass { "PASS" } else { "FAIL" }), VERIFY_STAGE));
    review.into_iter().chain(verify).collect()
}
