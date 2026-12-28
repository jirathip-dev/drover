use crate::db::is_round_grant_answer;
use crate::flow::{decide, FlowAction, IssueFacts, PreImplStage};
use crate::model::{is_park_answer, CheckState, IssueStage, SpikeDecision, SpikeState, StageVerdict, UpdateConflict};
use crate::test_support::{green_pr, sample_entry};
use crate::workflow::{rewrite, step, Step, MOVES, STAGES};
use anyhow::Result;
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

const REWRITE: &str = "cargo run -p drover -- workflow --write docs/workflow.md";

#[derive(Debug, Clone)]
struct World {
    at: Step,
    facts: IssueFacts,
    offered: Vec<String>,
}

impl World {
    fn queued(max_rounds: u32, verify: bool) -> Self {
        let facts = IssueFacts {
            entry: sample_entry(7, IssueStage::Queued),
            pr: None,
            checks: CheckState::None,
            lane_live: false,
            open_ask: false,
            integration: "staging".into(),
            max_rounds,
            pre_impl: None,
            verify,
            behind: false,
            overlap: None,
            review_first: false,
            now: 0,
        };
        Self {
            at: Step::Queued,
            facts,
            offered: vec![],
        }
    }

    fn with(&self, change: impl FnOnce(&mut IssueFacts)) -> Self {
        let mut next = self.clone();
        change(&mut next.facts);
        next
    }

    fn enter(&self, stage: IssueStage, change: impl FnOnce(&mut IssueFacts)) -> Self {
        let mut next = self.with(change);
        next.facts.entry.stage = stage;
        next.at = step(stage);
        next
    }

    fn at(mut self, at: Step) -> Self {
        self.at = at;
        self
    }

    fn act(&self, action: FlowAction) -> Vec<Self> {
        match action {
            FlowAction::Wait { .. } => vec![],
            FlowAction::SpawnPreImpl { stage } => [None, Some(PreImplStage::Architect)]
                .map(|next| self.enter(stage.issue_stage(), |f| f.pre_impl = next))
                .to_vec(),
            FlowAction::SpawnImpl => vec![
                self.enter(IssueStage::Impl, new_head),
                self.enter(IssueStage::Impl, |_| ()),
            ],
            FlowAction::Update { head_sha, .. } => vec![
                self.enter(IssueStage::Checking, |f| {
                    forget_verdicts(f);
                    new_head(f);
                })
                .at(Step::Update),
                self.with(|f| f.entry.workflow.update_conflict = Some(conflict(head_sha)))
                    .at(Step::Update),
            ],
            FlowAction::RunChecks { .. } => [CheckState::Pass, CheckState::Fail]
                .map(|result| self.enter(IssueStage::Checking, |f| f.checks = result))
                .to_vec(),
            FlowAction::SpawnReview { head_sha, .. } => [Some("PASS"), Some("FAIL"), None]
                .map(|verdict| {
                    self.enter(IssueStage::Review, |f| {
                        f.entry.head_sha = Some(head_sha.clone());
                        f.entry.last_verdict = verdict.map(Into::into);
                    })
                })
                .to_vec(),
            FlowAction::SpawnVerify { head_sha, .. } => [Some(true), Some(false), None]
                .map(|verdict| {
                    let sha = head_sha.clone();
                    self.enter(IssueStage::Verify, |f| {
                        f.entry.workflow.verify = verdict.map(|pass| StageVerdict { sha, pass });
                    })
                })
                .to_vec(),
            FlowAction::SpawnFix { next_round, .. } => {
                let ended = self.enter(IssueStage::Fix, |f| {
                    forget_verdicts(f);
                    f.entry.round = next_round;
                });
                vec![ended.with(new_head), ended]
            }
            FlowAction::Merge { .. } => vec![self.enter(IssueStage::Merged, |_| ()), self.clone().at(Step::Merge)],
            FlowAction::MarkMerged => vec![self.enter(IssueStage::Merged, |_| ())],
            FlowAction::EscalateAsk { options, .. } => {
                let mut asked = self.enter(IssueStage::WaitingAsk, |f| f.open_ask = true);
                asked.offered = options;
                vec![asked]
            }
            FlowAction::SpawnSpike => [Some("answer".to_string()), None]
                .map(|note| self.enter(IssueStage::Spike, |f| spike(f).findings = note))
                .to_vec(),
            FlowAction::FinishSpike => vec![self.with(|f| spike(f).findings = Some("no answer".into()))],
            FlowAction::PromoteSpike | FlowAction::DropSpike => vec![self.enter(IssueStage::Closed, |_| ())],
        }
    }

    fn answer(&self, choice: &str) -> Self {
        let mut next = if is_park_answer(choice) {
            self.enter(IssueStage::Parked, |_| ())
        } else {
            self.enter(IssueStage::Queued, |f| match SpikeDecision::from_answer(choice) {
                Some(decision) => spike(f).decision = Some(decision),
                None if is_round_grant_answer(choice, &self.offered) => {
                    f.entry.round = f.entry.round.saturating_sub(1);
                }
                None => panic!("describe what the owner's answer `{choice}` does"),
            })
            .at(Step::Ask)
        };
        next.facts.open_ask = false;
        next.offered.clear();
        next
    }

    fn events(&self) -> Vec<Self> {
        let mut out: Vec<Self> = self.offered.iter().map(|choice| self.answer(choice)).collect();
        if self.facts.pr.is_some() {
            out.push(self.with(|f| f.behind = true));
            out.push(self.with(|f| f.pr.iter_mut().for_each(|pr| pr.mergeable = false)));
            if self.at == Step::Merge {
                out.push(self.with(|f| f.pr.iter_mut().for_each(|pr| pr.state = "merged".into())));
            }
        }
        out
    }
}

fn conflict(head: String) -> UpdateConflict {
    UpdateConflict {
        head,
        files: vec!["a.rs".into()],
        extra: vec![],
    }
}

fn new_head(f: &mut IssueFacts) {
    let old = f.pr.as_ref().map(|pr| pr.head_sha.clone());
    let head = if old == Some("a".repeat(40)) { "b" } else { "a" };
    f.pr = Some(green_pr(&head.repeat(40)));
    f.checks = CheckState::None;
    f.behind = false;
}

fn forget_verdicts(f: &mut IssueFacts) {
    f.entry.last_verdict = None;
    f.entry.workflow.verify = None;
    f.entry.workflow.update_conflict = None;
}

fn spike(f: &mut IssueFacts) -> &mut SpikeState {
    let spike = f.entry.workflow.spike.get_or_insert_default();
    spike.started_at = Some(0);
    spike
}

fn decided_moves() -> BTreeSet<(Step, Step)> {
    let mut todo = Vec::new();
    for (max_rounds, verify) in [(0, false), (0, true), (2, false), (2, true)] {
        let start = World::queued(max_rounds, verify);
        todo.push(start.with(new_head));
        todo.push(start.with(|f| f.pre_impl = Some(PreImplStage::Design)));
        todo.push(start.with(|f| f.entry.workflow.spike = Some(SpikeState::default())));
        todo.push(start);
    }
    let (mut seen, mut moves) = (HashSet::new(), BTreeSet::new());
    while let Some(world) = todo.pop() {
        if !seen.insert(format!("{world:?}")) {
            continue;
        }
        let action = decide(&world.facts, true, &HashSet::new());
        for next in world.act(action).into_iter().chain(world.events()) {
            if next.at != world.at {
                moves.insert((world.at, next.at));
            }
            todo.push(next);
        }
    }
    moves
}

fn drawn_from(step: Step) -> Vec<Step> {
    let next = MOVES.iter().filter(|(from, ..)| *from == step).map(|(.., to)| *to);
    next.flat_map(|to| if to.is_question() { drawn_from(to) } else { vec![to] })
        .collect()
}

#[test]
fn the_diagram_has_exactly_the_moves_flow_decides() {
    assert_eq!(STAGES.map(IssueStage::law), drover_laws::stage::Stage::ALL);
    let drawn: BTreeSet<(Step, Step)> = MOVES
        .iter()
        .filter(|(from, ..)| !from.is_question())
        .flat_map(|(from, ..)| drawn_from(*from).into_iter().map(|to| (*from, to)))
        .filter(|(from, to)| from != to)
        .collect();
    let decided = decided_moves();
    let missing: Vec<_> = decided.difference(&drawn).collect();
    let never: Vec<_> = drawn.difference(&decided).collect();
    assert!(
        missing.is_empty() && never.is_empty(),
        "workflow::MOVES lacks {missing:?} and lists {never:?}, which flow::decide never makes: fix it, then run `{REWRITE}`"
    );
}

#[test]
fn the_workflow_page_is_current_and_edits_to_it_are_checked() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let page = std::fs::read_to_string(root.join("docs/workflow.md"))?;
    assert!(rewrite(&page)? == page, "docs/workflow.md is stale: run `{REWRITE}`");
    let gates: toml::Value = toml::from_str(&std::fs::read_to_string(root.join(".gatekeeper/config.toml"))?)?;
    let ignored = gates["scope"]["ignore"].to_string();
    for glob in ["\"docs/**\"", "\"docs/*.md\"", "\"**/*.md\"", "docs/workflow.md"] {
        assert!(
            !ignored.contains(glob),
            "[scope] ignore `{glob}` skips this test when only the page changes"
        );
    }
    Ok(())
}
