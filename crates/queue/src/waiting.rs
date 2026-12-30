use crate::config::RepoConfig;
use crate::drive::holds::is_hold;
use crate::drive::{lane_error, LAND_HOLD_WAIT};
use crate::flow::{is_repeated_failure, unresolved_blockers};
use crate::model::{
    AskRecord, BundleLink, InFlight, IssueStage, LandHold, LaneInfo, QueueEntry, CAP_WAIT, FLEET_SCOPE,
};
use crate::records::batch::RUNNING;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// What an issue waits on, most blocking first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WaitKind {
    RepoPaused,
    Parked,
    Claimed,
    OwnerAsk,
    Blocked,
    ReviewInProgress,
    LaneWorking,
    LandPaused,
    ChecksFailing,
    ChecksPending,
    Conflict,
    Recovery,
    CapReached,
    Ready,
    Other,
}

impl WaitKind {
    /// Who has to act: `owner`, `drive`, `ci`, `reviewer` or `lane`.
    #[must_use]
    pub fn who(self) -> &'static str {
        match self {
            Self::RepoPaused | Self::Parked | Self::Claimed | Self::OwnerAsk | Self::LandPaused => "owner",
            Self::ReviewInProgress => "reviewer",
            Self::LaneWorking => "lane",
            Self::ChecksPending => "ci",
            Self::Blocked
            | Self::ChecksFailing
            | Self::Conflict
            | Self::Recovery
            | Self::CapReached
            | Self::Ready
            | Self::Other => "drive",
        }
    }
}

/// One `drover waiting` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitRow {
    pub repo: String,
    pub issue: u64,
    pub title: Option<String>,
    pub stage: IssueStage,
    pub kind: WaitKind,
    pub who: String,
    pub why: String,
    /// The command that moves it, when the owner has one to run.
    pub next: Option<String>,
    /// Seconds since the entry last changed.
    pub age_secs: i64,
    /// The issues this one bundles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<BundleLink>,
}

/// One repo's facts every row of it is judged against.
#[derive(Debug, Clone, Default)]
pub struct RepoFacts<'a> {
    pub repo: &'a str,
    pub paused: bool,
    pub entries: &'a [QueueEntry],
    pub open_asks: &'a [AskRecord],
    pub lanes: &'a [LaneInfo],
    pub limit: InFlight,
    pub land_hold: Option<&'a LandHold>,
    /// Issues that landed with a bundle, so they have no entry of their own.
    pub bundled_done: HashSet<u64>,
    pub now: i64,
}

impl RepoFacts<'_> {
    fn done(&self) -> HashSet<u64> {
        self.entries
            .iter()
            .filter(|e| e.stage.is_terminal() && !holds_bundle(e))
            .map(|e| e.issue)
            .chain(self.bundled_done.iter().copied())
            .collect()
    }
}

#[must_use]
pub fn explain(entry: &QueueEntry, facts: &RepoFacts<'_>) -> Option<WaitRow> {
    if entry.stage.is_terminal() {
        return None;
    }
    let (kind, why, next) = classify(entry, facts);
    Some(WaitRow {
        repo: entry.repo.clone(),
        issue: entry.issue,
        title: entry.title.clone(),
        stage: entry.stage,
        kind,
        who: if is_hold(&why) { "owner" } else { kind.who() }.to_string(),
        why,
        next,
        age_secs: facts.now.saturating_sub(entry.updated_at).max(0),
        bundle: entry.bundle.clone(),
    })
}

/// Like `explain`, and names the full check on this host that a running official check waits for.
#[must_use]
pub fn explain_here(entry: &QueueEntry, facts: &RepoFacts<'_>, cfg: &RepoConfig) -> Option<WaitRow> {
    let mut row = explain(entry, facts)?;
    let running = entry.waiting.as_deref().is_some_and(|w| w.contains(RUNNING));
    let turns = cfg.rounds.turns.as_ref().filter(|_| running);
    if let Some(why) = turns.and_then(|turns| turns.holds_up(entry.issue)) {
        row.why = why;
    }
    Some(row)
}

type Verdict = (WaitKind, String, Option<String>);

fn classify(entry: &QueueEntry, facts: &RepoFacts<'_>) -> Verdict {
    held(entry, facts)
        .or_else(|| cannot_start(entry))
        .or_else(|| in_progress(entry, facts))
        .unwrap_or_else(|| not_moving(entry, facts))
}

fn cannot_start(entry: &QueueEntry) -> Option<Verdict> {
    let paused = lane_error::paused(entry).filter(|_| entry.lane.is_none());
    let waiting = paused.or_else(|| entry.waiting.clone().filter(|_| lane_error::waits(entry)))?;
    Some((WaitKind::Other, waiting, None))
}

fn holds_bundle(entry: &QueueEntry) -> bool {
    entry.bundle.as_ref().is_some_and(BundleLink::is_unsettled)
}

fn claimed_hold(entry: &QueueEntry, facts: &RepoFacts<'_>) -> Option<Verdict> {
    let (repo, n) = (facts.repo, entry.issue);
    if entry.is_claimed_at(facts.now) {
        let by = entry.claimed_by.as_deref().unwrap_or("external");
        let until = entry.claimed_until.unwrap_or(facts.now);
        return Some((
            WaitKind::Claimed,
            crate::model::claim_wait_reason(by, until),
            Some(format!("drover queue unclaim {repo} {n}")),
        ));
    }
    if entry.is_claim_expired_at(facts.now) {
        if let Some(waiting) = entry.waiting.as_deref().filter(|w| w.starts_with("claim expired")) {
            return Some((
                WaitKind::Claimed,
                waiting.to_string(),
                Some(crate::drive::claim::expired_next_command(repo, n, waiting)),
            ));
        }
    }
    None
}

fn held(entry: &QueueEntry, facts: &RepoFacts<'_>) -> Option<Verdict> {
    let repo = facts.repo;
    let n = entry.issue;
    if facts.paused {
        return Some((WaitKind::RepoPaused, format!("repo `{repo}` is paused"), None));
    }
    if entry.stage == IssueStage::Parked {
        let next = if holds_bundle(entry) {
            format!("drover triage unbundle {repo} {n}")
        } else {
            format!("drover queue rm {repo} {n} && drover queue add {repo} {n}")
        };
        return Some((
            WaitKind::Parked,
            "parked: drive leaves it until it is queued again".into(),
            Some(next),
        ));
    }
    if let Some(verdict) = claimed_hold(entry, facts) {
        return Some(verdict);
    }
    let asks: Vec<&AskRecord> = facts.open_asks.iter().filter(|a| a.issue == Some(n)).collect();
    if let Some(first) = asks.first() {
        let ids: Vec<&str> = asks.iter().map(|a| a.id.as_str()).collect();
        let option = first.options.first().map_or("<answer>", String::as_str);
        return Some((
            WaitKind::OwnerAsk,
            format!("waiting on your answer ({}): {}", ids.join(", "), first.question),
            Some(format!("drover asks answer {} {}", first.id, shell_word(option))),
        ));
    }
    let open_blockers = unresolved_blockers(entry, &facts.done());
    if open_blockers.is_empty() {
        return None;
    }
    let list = open_blockers
        .iter()
        .map(|b| format!("#{b}"))
        .collect::<Vec<_>>()
        .join(", ");
    let unqueued = open_blockers
        .iter()
        .copied()
        .find(|b| !facts.entries.iter().any(|e| e.issue == *b));
    Some(match unqueued {
        Some(first) => (
            WaitKind::Blocked,
            format!("blocked by {list} (#{first} is not queued, so nothing will land it)"),
            Some(format!("drover queue add {repo} {first}")),
        ),
        None => (WaitKind::Blocked, format!("blocked by {list} until they merge"), None),
    })
}

fn lane_at_work(entry: &QueueEntry, lane: &LaneInfo) -> Verdict {
    let stage = entry.stage.as_str();
    if matches!(entry.stage, IssueStage::Review | IssueStage::Verify) {
        (
            WaitKind::ReviewInProgress,
            format!("{stage} lane `{}` is judging the PR", lane.name),
            None,
        )
    } else {
        (
            WaitKind::LaneWorking,
            format!("{stage} lane `{}` is {}", lane.name, lane.state),
            None,
        )
    }
}

fn in_progress(entry: &QueueEntry, facts: &RepoFacts<'_>) -> Option<Verdict> {
    if let Some(lane) = live_lane(entry, facts.lanes) {
        return Some(lane_at_work(entry, lane));
    }
    let waiting = entry.waiting.as_deref().unwrap_or("").trim();
    let lower = waiting.to_ascii_lowercase();
    let held = facts.land_hold.is_some();
    if held && (lower.starts_with(LAND_HOLD_WAIT) || entry.stage == IssueStage::ReadyToMerge) {
        let scope_arg = facts
            .land_hold
            .filter(|h| h.scope != FLEET_SCOPE)
            .map_or_else(String::new, |h| format!(" {}", h.scope));
        let why = if waiting.is_empty() { LAND_HOLD_WAIT } else { waiting };
        return Some((
            WaitKind::LandPaused,
            format!("{why}: the PR is ready, only its merge waits"),
            Some(format!("drover land resume{scope_arg}")),
        ));
    }
    if is_hold(waiting) {
        return Some((WaitKind::Other, waiting.to_string(), None));
    }
    if waiting.contains(crate::records::batch::MEMBER_WAIT) {
        let kind = if waiting.contains(crate::drive::batch::RETRYING) || waiting.contains(crate::drive::batch::MERGING)
        {
            WaitKind::Other
        } else {
            WaitKind::ChecksPending
        };
        return Some((kind, waiting.to_string(), None));
    }
    if lower.contains("conflict") {
        return Some((WaitKind::Conflict, waiting.to_string(), None));
    }
    if lower.contains("checks pending") || lower.contains("not green") {
        return Some((WaitKind::ChecksPending, waiting.to_string(), None));
    }
    if lower.contains("checks failed") || lower.ends_with(" failed") {
        let heads = if is_repeated_failure(entry) {
            format!(" at {} heads", entry.failed_heads.len())
        } else {
            String::new()
        };
        return Some((
            WaitKind::ChecksFailing,
            format!("{waiting}{heads}: drive starts a fix round"),
            None,
        ));
    }
    None
}

fn not_moving(entry: &QueueEntry, facts: &RepoFacts<'_>) -> Verdict {
    let waiting = entry.waiting.as_deref().unwrap_or("").trim();
    if crate::disk::is_disk_wait(waiting) || crate::liveness::start::is_account_wait(waiting) {
        return (WaitKind::Other, waiting.to_string(), None);
    }
    if entry.stage == IssueStage::Queued && entry.pr_number.is_none() {
        let limit = &facts.limit;
        if !limit.is_full() {
            return (
                WaitKind::Ready,
                "next in the queue: drive starts it on its next tick".into(),
                None,
            );
        }
        let (now, cap) = (limit.in_flight, limit.configured_cap);
        if limit.only_recovery_holds() {
            let why = format!("{} ({now}/{cap} in flight)", limit.recovery_reason());
            return (WaitKind::Recovery, why, None);
        }
        let why = if limit.recovery_active {
            format!("{CAP_WAIT} ({now}/{cap}), and {}", limit.recovery_reason())
        } else {
            format!("{CAP_WAIT} ({now}/{cap}): it starts when a slot frees")
        };
        return (WaitKind::CapReached, why, None);
    }
    if waiting.is_empty() || waiting.to_ascii_lowercase().starts_with(LAND_HOLD_WAIT) {
        return (
            WaitKind::Ready,
            format!("{}: drive acts on its next tick", entry.stage.as_str()),
            None,
        );
    }
    (WaitKind::Other, waiting.to_string(), None)
}

fn live_lane<'a>(entry: &QueueEntry, lanes: &'a [LaneInfo]) -> Option<&'a LaneInfo> {
    let name = entry.lane.as_deref()?;
    lanes.iter().find(|l| l.name == name && l.is_live())
}

fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::{explain, RepoFacts, WaitKind};
    use crate::model::{AskRecord, InFlight, IssueStage, LandHold, LaneInfo, QueueEntry, FLEET_SCOPE};
    use crate::test_support::sample_entry;

    fn entry(issue: u64, stage: IssueStage) -> QueueEntry {
        QueueEntry {
            position: 0,
            updated_at: 100,
            ..sample_entry(issue, stage)
        }
    }

    fn lane(name: &str, state: &str) -> LaneInfo {
        LaneInfo {
            name: name.into(),
            state: state.into(),
            ..LaneInfo::default()
        }
    }

    fn facts(entries: &[QueueEntry]) -> RepoFacts<'_> {
        RepoFacts {
            repo: "demo",
            entries,
            limit: InFlight::new(1, 1, 1, None),
            now: 160,
            ..RepoFacts::default()
        }
    }

    fn kind_of(e: &QueueEntry, f: &RepoFacts<'_>) -> Option<WaitKind> {
        explain(e, f).map(|r| r.kind)
    }

    #[test]
    fn issue_541_a_queued_issue_names_the_limit_that_holds_and_the_issues_behind_the_brake() {
        let brake = "auto_recovery holds new starts until fewer than two of #5, #7 keep failing";
        let alone = format!("{brake} (3/4 in flight)");
        let both = format!("in-flight cap reached (8/4), and {brake}");
        let cap = "in-flight cap reached (8/4): it starts when a slot frees";
        let ready = "next in the queue: drive starts it on its next tick";
        for (now, limit, failing, kind, why) in [
            (3, 3, true, WaitKind::Recovery, alone.as_str()),
            (8, 4, true, WaitKind::CapReached, &both),
            (8, 4, false, WaitKind::CapReached, cap),
            (3, 4, true, WaitKind::Ready, ready),
        ] {
            let limit = InFlight::new(now, 4, limit, failing.then(|| vec![5, 7]));
            let mut waits = entry(2, IssueStage::Queued);
            waits.waiting = Some(limit.wait_reason());
            let row = explain(&waits, &RepoFacts { limit, ..facts(&[]) });
            let row = row.map(|r| (r.kind, r.why, r.who, r.age_secs));
            assert_eq!(row, Some((kind, why.into(), "drive".into(), 60)));
        }
    }

    #[test]
    fn blockers_asks_and_lanes_are_named() {
        let mut blocked = entry(3, IssueStage::Queued);
        blocked.blocked_by = vec![1, 7];
        let all = [entry(1, IssueStage::Impl), blocked.clone()];
        let f = facts(&all);
        let row = explain(&blocked, &f);
        assert_eq!(row.as_ref().map(|r| r.kind), Some(WaitKind::Blocked));
        assert!(row
            .as_ref()
            .is_some_and(|r| r.why.contains("#1, #7") && r.why.contains("#7 is not queued")));
        assert_eq!(row.and_then(|r| r.next).as_deref(), Some("drover queue add demo 7"));

        let asks = [AskRecord {
            id: "q1".into(),
            repo: "demo".into(),
            issue: Some(3),
            kind: "escalate".into(),
            question: "Retry?".into(),
            options: vec!["Give one more fix round".into()],
            status: "open".into(),
            answer: None,
            answered_by: None,
            created_at: 0,
            answered_at: None,
            images: Vec::new(),
        }];
        let f = RepoFacts {
            open_asks: &asks,
            ..facts(&all)
        };
        let row = explain(&blocked, &f);
        assert_eq!(row.as_ref().map(|r| r.who.as_str()), Some("owner"));
        assert_eq!(
            row.and_then(|r| r.next).as_deref(),
            Some("drover asks answer q1 'Give one more fix round'")
        );

        let mut review = entry(4, IssueStage::Review);
        review.lane = Some("drv-demo-4-rev".into());
        let lanes = [lane("drv-demo-4-rev", "working")];
        let all = [review.clone()];
        let f = RepoFacts {
            lanes: &lanes,
            ..facts(&all)
        };
        assert_eq!(kind_of(&review, &f), Some(WaitKind::ReviewInProgress));
        let exited = [lane("drv-demo-4-rev", "exited")];
        let f = RepoFacts {
            lanes: &exited,
            ..facts(&all)
        };
        assert_eq!(kind_of(&review, &f), Some(WaitKind::Ready));
    }

    #[test]
    fn checks_land_holds_and_terminal_entries() {
        let mut failing = entry(5, IssueStage::Fix);
        failing.waiting = Some("checks failed".into());
        let mut pending = entry(6, IssueStage::Checking);
        pending.waiting = Some("PR #60 checks pending".into());
        let mut held = entry(7, IssueStage::ReadyToMerge);
        held.waiting = Some("landing paused fleet-wide: release freeze".into());
        let all = [
            failing.clone(),
            pending.clone(),
            held.clone(),
            entry(8, IssueStage::Merged),
        ];
        let fleet_hold = LandHold {
            scope: FLEET_SCOPE.into(),
            reason: "release freeze".into(),
            actor: "cli".into(),
            since: 0,
        };
        let f = RepoFacts {
            land_hold: Some(&fleet_hold),
            ..facts(&all)
        };
        assert_eq!(kind_of(&failing, &f), Some(WaitKind::ChecksFailing));
        assert_eq!(kind_of(&pending, &f), Some(WaitKind::ChecksPending));
        let row = explain(&held, &f);
        assert_eq!(row.as_ref().map(|r| r.kind), Some(WaitKind::LandPaused));
        assert_eq!(row.and_then(|r| r.next).as_deref(), Some("drover land resume"));
        assert_eq!(kind_of(&entry(8, IssueStage::Merged), &f), None);
        let paused = RepoFacts {
            paused: true,
            ..facts(&all)
        };
        assert_eq!(kind_of(&failing, &paused), Some(WaitKind::RepoPaused));
    }

    #[test]
    fn stale_land_hold_note_without_a_hold_reads_ready() {
        let mut held = entry(7, IssueStage::ReadyToMerge);
        held.waiting = Some("landing paused fleet-wide: release freeze".into());
        let all = [held.clone()];
        let row = explain(&held, &facts(&all));
        assert_eq!(row.as_ref().map(|r| r.kind), Some(WaitKind::Ready), "{row:?}");
    }
}
