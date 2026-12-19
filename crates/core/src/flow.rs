use crate::model::{CheckState, HostPr, IssueStage, QueueEntry};
use drover_laws::issue::{admits, Class, Phase};
use drover_laws::merge::{grant, Evidence, Facts, MayMerge, Refused, Sha, Verdict};
use std::collections::{BTreeSet, HashSet};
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowAction {
    Wait {
        reason: String,
    },
    SpawnImpl,
    RunChecks {
        pr_number: u64,
        head_sha: String,
    },
    SpawnReview {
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
    if !auto_recovery || paused {
        return (configured_cap, false);
    }
    let occupied: Vec<&QueueEntry> = entries
        .iter()
        .filter(|e| e.stage.is_in_flight() || e.pr_number.is_some())
        .collect();
    let repeated_failures = occupied.iter().filter(|e| is_repeated_failure(e)).count();
    if repeated_failures >= 2 {
        (configured_cap.min(occupied.len()), true)
    } else {
        (configured_cap, false)
    }
}

#[must_use]
pub fn is_repeated_failure(e: &QueueEntry) -> bool {
    if !matches!(e.stage, IssueStage::Fix | IssueStage::Review | IssueStage::Checking) {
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

    let phase = match e.stage {
        IssueStage::Merged => Phase::Merged,
        IssueStage::Closed => Phase::Closed,
        _ => Phase::Open,
    };
    if !admits(phase, Class::Other) {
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

    let Some(pr) = &facts.pr else {
        return if can_start_new || e.stage.is_in_flight() {
            FlowAction::SpawnImpl
        } else {
            FlowAction::Wait {
                reason: "in-flight cap reached".into(),
            }
        };
    };

    if pr.state.eq_ignore_ascii_case("merged") {
        return FlowAction::MarkMerged;
    }
    if pr.state.eq_ignore_ascii_case("closed") {
        return if can_start_new || e.stage.is_in_flight() {
            FlowAction::SpawnImpl
        } else {
            FlowAction::Wait {
                reason: "in-flight cap reached".into(),
            }
        };
    }

    if pr.draft {
        return FlowAction::Wait {
            reason: format!("PR #{} is draft", pr.number),
        };
    }

    if !pr.mergeable {
        let next_round = e.round + 1;
        return if next_round > facts.max_rounds {
            FlowAction::EscalateAsk {
                question: format!(
                    "{}#{} (PR #{}) has merge conflicts with `{}` after {} rounds",
                    e.repo, e.issue, pr.number, facts.integration, e.round
                ),
                options: vec!["Rebase in another fix round".into(), "Park issue".into()],
            }
        } else {
            FlowAction::SpawnFix {
                pr_number: pr.number,
                head_sha: pr.head_sha.clone(),
                next_round,
                reason: format!("merge conflict with {}", facts.integration),
            }
        };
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
            let next_round = e.round + 1;
            if next_round > facts.max_rounds {
                return FlowAction::EscalateAsk {
                    question: format!(
                        "{}#{} (PR #{}) failed checks after {} rounds — how should we proceed?",
                        e.repo, e.issue, pr.number, e.round
                    ),
                    options: vec![
                        "Give one more fix round".into(),
                        "Park issue for owner inspection".into(),
                    ],
                };
            }
            return FlowAction::SpawnFix {
                pr_number: pr.number,
                head_sha: pr.head_sha.clone(),
                next_round,
                reason: "checks failed".into(),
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

    let mut verdicts = Vec::new();
    if let (Some(reviewed_sha), Some(verdict_str)) = (e.head_sha.as_deref(), e.last_verdict.as_deref()) {
        if let Ok(at) = Sha::from_str(reviewed_sha) {
            match verdict_str {
                "PASS" => verdicts.push(Verdict {
                    at,
                    stage: 0,
                    pass: true,
                }),
                "FAIL" => verdicts.push(Verdict {
                    at,
                    stage: 0,
                    pass: false,
                }),
                _ => {}
            }
        }
    }

    let merge_facts = Facts {
        base: pr.base_branch.as_bytes(),
        integration: facts.integration.as_bytes(),
        head,
        evidence: Evidence::Reviewed {
            updates: &[],
            verdicts: &verdicts,
            stages: 1,
            ci_green: facts.checks == CheckState::Pass,
        },
    };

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
        Err(Refused::NoVerdict | Refused::StaleVerdict { .. }) => FlowAction::SpawnReview {
            pr_number: pr.number,
            head_sha: pr.head_sha.clone(),
        },
        Err(Refused::VerdictFail { .. }) => {
            let next_round = e.round + 1;
            if next_round > facts.max_rounds {
                FlowAction::EscalateAsk {
                    question: format!(
                        "{}#{} (PR #{}) failed review after {} rounds — how should we proceed?",
                        e.repo, e.issue, pr.number, e.round
                    ),
                    options: vec![
                        "Give one more fix round".into(),
                        "Park issue for owner inspection".into(),
                    ],
                }
            } else {
                FlowAction::SpawnFix {
                    pr_number: pr.number,
                    head_sha: pr.head_sha.clone(),
                    next_round,
                    reason: "review failed".into(),
                }
            }
        }
        Err(Refused::CiNotGreen | Refused::NotOurRevert | Refused::RevertNotGreen) => FlowAction::Wait {
            reason: "checks not green".into(),
        },
    }
}
