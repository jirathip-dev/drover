use crate::model::IssueStage;
use anyhow::{Context, Result};
use std::collections::BTreeSet;

const START: &str = "<!-- workflow diagram: generated from crates/core/src/workflow.rs, do not edit -->";
const END: &str = "<!-- end of workflow diagram -->";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Step {
    Queued,
    Plan,
    Write,
    Base,
    Update,
    Check,
    Review,
    Verify,
    Merge,
    Rounds,
    Fix,
    Ask,
    Spike,
    Parked,
    Closed,
}

impl Step {
    pub(crate) fn is_question(self) -> bool {
        matches!(self, Self::Base | Self::Rounds)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Plan => "Design or architect lane writes notes",
            Self::Write => "Lane writes the code and opens a PR",
            Self::Base => "Behind staging or conflicting?",
            Self::Update => "Drover merges staging into the PR",
            Self::Check => "Official check",
            Self::Review => "Independent review",
            Self::Verify => "Second review",
            Self::Merge => "Merge into staging",
            Self::Rounds => "Fix rounds left?",
            Self::Fix => "Fix lane",
            Self::Ask => "Ask the owner",
            Self::Spike => "Spike lane looks for an answer",
            Self::Parked => "Parked",
            Self::Closed => "Closed without a merge",
        }
    }
}

pub(crate) const STAGES: [IssueStage; 14] = [
    IssueStage::Queued,
    IssueStage::Spike,
    IssueStage::Design,
    IssueStage::Architect,
    IssueStage::Impl,
    IssueStage::Checking,
    IssueStage::Review,
    IssueStage::Verify,
    IssueStage::Fix,
    IssueStage::ReadyToMerge,
    IssueStage::Merged,
    IssueStage::WaitingAsk,
    IssueStage::Parked,
    IssueStage::Closed,
];

pub(crate) fn step(stage: IssueStage) -> Step {
    match stage {
        IssueStage::Queued => Step::Queued,
        IssueStage::Spike => Step::Spike,
        IssueStage::Design | IssueStage::Architect => Step::Plan,
        IssueStage::Impl => Step::Write,
        IssueStage::Checking => Step::Check,
        IssueStage::Review => Step::Review,
        IssueStage::Verify => Step::Verify,
        IssueStage::Fix => Step::Fix,
        IssueStage::ReadyToMerge | IssueStage::Merged => Step::Merge,
        IssueStage::WaitingAsk => Step::Ask,
        IssueStage::Parked => Step::Parked,
        IssueStage::Closed => Step::Closed,
    }
}

pub(crate) const MOVES: &[(Step, &str, Step)] = &[
    (Step::Queued, "a slot is free, blockers done", Step::Write),
    (Step::Queued, "asks for a plan first", Step::Plan),
    (Step::Queued, "queued as a spike", Step::Spike),
    (Step::Queued, "already has a PR", Step::Base),
    (Step::Plan, "notes ready", Step::Write),
    (Step::Write, "PR open", Step::Base),
    (Step::Base, "behind", Step::Update),
    (Step::Base, "up to date", Step::Check),
    (Step::Base, "conflict", Step::Rounds),
    (Step::Update, "new commit", Step::Base),
    (Step::Check, "pass", Step::Review),
    (Step::Check, "pass, but staging moved", Step::Update),
    (Step::Check, "fail or conflict", Step::Rounds),
    (Step::Review, "pass", Step::Merge),
    (Step::Review, "pass, second review on", Step::Verify),
    (Step::Review, "fail or conflict", Step::Rounds),
    (Step::Review, "no verdict, and staging moved", Step::Update),
    (Step::Verify, "pass", Step::Merge),
    (Step::Verify, "fail or conflict", Step::Rounds),
    (Step::Merge, "conflict", Step::Rounds),
    (Step::Rounds, "yes", Step::Fix),
    (Step::Rounds, "no", Step::Ask),
    (Step::Fix, "new commit", Step::Base),
    (Step::Fix, "no new commit, check still green", Step::Review),
    (Step::Ask, "another round", Step::Fix),
    (Step::Ask, "park", Step::Parked),
    (Step::Ask, "spike: promote or drop", Step::Closed),
    (Step::Spike, "findings ready", Step::Ask),
];

fn node(step: Step) -> String {
    let stages: Vec<&str> = STAGES
        .into_iter()
        .filter(|s| self::step(*s) == step)
        .map(IssueStage::as_str)
        .collect();
    let label = step.label();
    if step.is_question() {
        format!("{step:?}{{\"{label}\"}}")
    } else if stages.is_empty() {
        format!("{step:?}[\"{label}\"]")
    } else {
        format!("{step:?}[\"{label}<br/>({})\"]", stages.join(", "))
    }
}

/// The main workflow as a fenced Mermaid flowchart; stage names from `drover waiting` are in brackets.
#[must_use]
pub fn diagram() -> String {
    let mut named = BTreeSet::new();
    let mut lines = vec!["```mermaid".to_string(), "flowchart TD".to_string()];
    for step in MOVES.iter().flat_map(|(from, _, to)| [*from, *to]) {
        if named.insert(step) {
            lines.push(format!("    {}", node(step)));
        }
    }
    lines.extend(
        MOVES
            .iter()
            .map(|(from, when, to)| format!("    {from:?} -->|{when}| {to:?}")),
    );
    lines.push("```".into());
    lines.join("\n")
}

/// `page` with the block between the workflow diagram markers replaced by the current diagram.
pub fn rewrite(page: &str) -> Result<String> {
    let (before, rest) = page
        .split_once(START)
        .with_context(|| format!("missing marker `{START}`"))?;
    let (_, after) = rest
        .split_once(END)
        .with_context(|| format!("missing marker `{END}`"))?;
    Ok(format!("{before}{START}\n{}\n{END}{after}", diagram()))
}
