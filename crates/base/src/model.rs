mod claim;
pub mod events;
pub mod notes;
pub mod report;
pub mod stage;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::Arc;

pub const PARK_OPTION: &str = "Park issue";
pub const PARK_FOR_INSPECTION_OPTION: &str = "Park issue for owner inspection";
pub(crate) const PARK_ANSWERS: [&str; 3] = ["Park", PARK_OPTION, PARK_FOR_INSPECTION_OPTION];
pub const ONE_MORE_ROUND_OPTION: &str = "Give one more fix round";
pub const REBASE_ROUND_OPTION: &str = "Rebase in another fix round";
pub const ROUND_GRANT_ANSWERS: [&str; 2] = [ONE_MORE_ROUND_OPTION, REBASE_ROUND_OPTION];
pub const APPROVE_STAGE_OPTION: &str = "Approve and continue";
pub const REQUEST_REVISIONS_OPTION: &str = "Request revisions";
pub const ROUND_GRANT_PHRASES: [&str; 2] = ["more fix round", "another fix round"];
pub const RETRY_MERGE_OPTION: &str = "Retry after fixing the checkout";
pub const RETRY_IMPL_OPTION: &str = "Retry impl lane";
pub const RETRY_STUCK_MERGE_OPTION: &str = "Retry the merge";
pub const MERGE_ASK_KIND: &str = "merge-stuck";
pub const RETRY_BODY_OPTION: &str = "Try the PR body again";
pub const BODY_ASK_KIND: &str = "pr-body-stuck";
pub(crate) const ADOPT_PR_OPTION_PREFIX: &str = "Adopt PR #";
pub const START_FRESH_PR_OPTION: &str = "Start fresh (new branch)";

#[must_use]
pub fn adopt_pr_option(number: u64, head_branch: &str) -> String {
    format!("{ADOPT_PR_OPTION_PREFIX}{number} ({head_branch})")
}

#[must_use]
pub(crate) fn parse_adopt_pr_answer(answer: &str) -> Option<(u64, Option<String>)> {
    let trimmed = answer.trim();
    let lower = trimmed.to_ascii_lowercase();
    let prefix_lower = "adopt pr #";
    if !lower.starts_with(prefix_lower) {
        return None;
    }
    let rest = trimmed.get(prefix_lower.len()..)?;
    let digits_end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    let num: u64 = rest.get(..digits_end)?.parse().ok().filter(|&n| n > 0)?;
    let after = rest.get(digits_end..)?.trim();
    let branch = if after.is_empty() {
        None
    } else {
        let inner = after.strip_prefix('(')?.strip_suffix(')')?.trim();
        if inner.is_empty() {
            return None;
        }
        Some(inner.to_string())
    };
    Some((num, branch))
}

#[must_use]
pub fn resolve_ask_choice(options: &[String], choice: &str) -> String {
    choice
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| options.get(i))
        .cloned()
        .unwrap_or_else(|| choice.to_string())
}

#[must_use]
pub fn is_park_answer(answer: &str) -> bool {
    let trimmed = answer.trim();
    PARK_ANSWERS.iter().any(|p| trimmed.eq_ignore_ascii_case(p))
}

#[must_use]
pub fn match_offered_adopt_pr(options: &[String], answer: &str) -> Option<u64> {
    let (num, answer_branch) = parse_adopt_pr_answer(answer)?;
    let (_, offered_branch) = options
        .iter()
        .filter_map(|o| parse_adopt_pr_answer(o))
        .find(|(n, _)| *n == num)?;
    match (answer_branch.as_deref(), offered_branch.as_deref()) {
        (None, _) => Some(num),
        (Some(ab), Some(ob)) if ab == ob => Some(num),
        _ => None,
    }
}

#[must_use]
pub fn offered_adopt_prs(options: &[String]) -> Vec<(u64, Option<String>)> {
    let mut out: Vec<(u64, Option<String>)> = Vec::new();
    for opt in options {
        if let Some((n, branch)) = parse_adopt_pr_answer(opt) {
            if !out.iter().any(|(existing, _)| *existing == n) {
                out.push((n, branch));
            }
        }
    }
    out
}

#[must_use]
pub fn allocate_fresh_branch(issue: u64, is_occupied: impl Fn(&str) -> bool) -> String {
    let base = format!("drover/issue-{issue}");
    if !is_occupied(&base) {
        return base;
    }
    for n in 2_u64.. {
        let candidate = format!("{base}-fresh-{n}");
        if !is_occupied(&candidate) {
            return candidate;
        }
    }
    format!("{base}-fresh")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IssueStage {
    Queued,
    Spike,
    Design,
    Architect,
    Impl,
    Checking,
    Review,
    Verify,
    Fix,
    ReadyToMerge,
    Merged,
    WaitingAsk,
    Parked,
    Closed,
}

impl IssueStage {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Spike => "spike",
            Self::Design => "design",
            Self::Architect => "architect",
            Self::Impl => "impl",
            Self::Checking => "checking",
            Self::Review => "review",
            Self::Verify => "verify",
            Self::Fix => "fix",
            Self::ReadyToMerge => "ready-to-merge",
            Self::Merged => "merged",
            Self::WaitingAsk => "waiting-ask",
            Self::Parked => "parked",
            Self::Closed => "closed",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Self {
        match s {
            "spike" => Self::Spike,
            "design" => Self::Design,
            "architect" => Self::Architect,
            "impl" => Self::Impl,
            "checking" => Self::Checking,
            "review" => Self::Review,
            "verify" => Self::Verify,
            "fix" => Self::Fix,
            "ready-to-merge" => Self::ReadyToMerge,
            "merged" => Self::Merged,
            "waiting-ask" => Self::WaitingAsk,
            "parked" => Self::Parked,
            "closed" => Self::Closed,
            _ => Self::Queued,
        }
    }

    /// This stage in the Kani-verified statechart (`drover_laws::stage`).
    #[must_use]
    pub fn law(self) -> drover_laws::stage::Stage {
        use drover_laws::stage::Stage;
        match self {
            Self::Queued => Stage::Queued,
            Self::Spike => Stage::Spike,
            Self::Design => Stage::Design,
            Self::Architect => Stage::Architect,
            Self::Impl => Stage::Impl,
            Self::Checking => Stage::Checking,
            Self::Review => Stage::Review,
            Self::Verify => Stage::Verify,
            Self::Fix => Stage::Fix,
            Self::ReadyToMerge => Stage::ReadyToMerge,
            Self::Merged => Stage::Merged,
            Self::WaitingAsk => Stage::WaitingAsk,
            Self::Parked => Stage::Parked,
            Self::Closed => Stage::Closed,
        }
    }

    #[must_use]
    pub fn is_in_flight(self) -> bool {
        self.law().is_in_flight()
    }

    #[must_use]
    pub fn is_terminal(self) -> bool {
        self.law().is_terminal()
    }
}

pub use drover_hosts::model::{
    is_forbidden_head_branch, CheckRunInfo, CheckState, HistoryBundle, HistoryComment, HistoryIssue, HistoryPr,
    HostComment, HostIssue, HostPr, ImportSummary, PendingMerge, ProviderKind,
};

/// A cloud lane that Drover tried to close and still tracks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudUnclosed {
    /// Why the last try failed.
    pub note: String,
    /// Drover ended the lane in the middle of its work, so its commits are not a finished result.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneInfo {
    pub name: String,
    pub repo: Option<String>,
    pub issue: Option<u64>,
    pub role: Option<String>,
    pub state: String,
    pub cwd: String,
    pub exit: Option<i32>,
    pub acp: Option<String>,
    /// The Shed account the lane runs on, when it was started on one by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The active ACP model id/name reported by Shed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The name of `model` on the agent's own model menu, exactly as Shed reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    /// The active ACP reasoning/thinking effort reported by Shed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// When the lane started or entered its current state, unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    /// Output tokens per generating second reported by Shed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tok_s: Option<u64>,
    /// Process tree resident memory in bytes reported by Shed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_bytes: Option<u64>,
    /// Process tree CPU usage in percent of one core reported by Shed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<u64>,
    /// Git branch the lane is working on, from its queue row or spawn event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Pull request number linked to this lane, from its queue row or spawn event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    /// The lane's turn ended while a task it started still runs, so it stays live for a limited time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    /// The lane runs on a throwaway cloud VM instead of this host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cloud: bool,
}

impl LaneInfo {
    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(
            self.state.as_str(),
            "starting" | "running" | "working" | "blocked" | "waiting-approval" | "rate-limited"
        )
    }
}

pub const DEFAULT_CLAIM_TTL_SECS: u64 = 14_400;

pub fn parse_duration_secs(raw: &str, label: &str, example: &str) -> anyhow::Result<u64> {
    let t = raw.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(n) = t.strip_suffix('h') {
        (n, 3600)
    } else if let Some(n) = t.strip_suffix('m') {
        (n, 60)
    } else if let Some(n) = t.strip_suffix('s') {
        (n, 1)
    } else {
        (t.as_str(), 1)
    };
    let n: u64 = num
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("{label} `{raw}` must be seconds or a number with s, m or h (e.g. {example})"))?;
    let secs = n
        .checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("{label} `{raw}` is too long"))?;
    if secs == 0 {
        anyhow::bail!("{label} `{raw}` must be longer than zero");
    }
    Ok(secs)
}

/// Parse a claim TTL duration (`4h`, `30m`, `3600s`, or plain seconds); refuses zero.
pub fn parse_claim_ttl(raw: &str) -> anyhow::Result<u64> {
    parse_duration_secs(raw, "claim TTL", "4h")
}

#[must_use]
pub fn claim_wait_reason(by: &str, until: i64) -> String {
    format!("claimed by {by} until {}", crate::host::format_utc_timestamp(until))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntry {
    pub repo: String,
    pub issue: u64,
    pub position: i64,
    pub stage: IssueStage,
    pub round: u32,
    pub blocked_by: Vec<u64>,
    pub lane: Option<String>,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    /// Whether the tracked PR is currently a draft on the host.
    #[serde(default)]
    pub pr_draft: bool,
    pub issue_url: Option<String>,
    pub title: Option<String>,
    pub head_sha: Option<String>,
    pub failed_heads: Vec<String>,
    pub last_verdict: Option<String>,
    pub waiting: Option<String>,
    pub updated_at: i64,
    /// Optional workflow-stage progress (design/architect notes, verify verdict).
    #[serde(default)]
    pub workflow: WorkflowState,
    /// External actor currently holding a lease claim on this issue, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_by: Option<String>,
    /// Unix timestamp (seconds) when the current claim lease expires, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_until: Option<i64>,
    /// The batch this PR is in. Filled in status only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<BatchPlace>,
    /// Why this reviewed PR takes its own check while its repo batches. Filled in status only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_alone: Option<ChecksAlone>,
    /// The issues this bundle holds. Filled in status and queue listings only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<BundleLink>,
}

/// One issue of a bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundledIssue {
    pub issue: u64,
    pub title: String,
    /// Whether it still waits for the bundle to merge.
    pub open: bool,
}

/// How an issue belongs to a bundle: `of` its issues, or `in` the bundle that builds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "kebab-case")]
pub enum BundleLink {
    Of { issues: Vec<BundledIssue> },
    In { bundle: u64, open: bool },
}

impl BundleLink {
    pub fn is_unsettled(&self) -> bool {
        matches!(self, Self::Of { issues } if issues.iter().any(|i| i.open))
    }
}

impl std::fmt::Display for BundleLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Of { issues } => {
                write!(f, "bundle of")?;
                issues.iter().try_for_each(|i| write!(f, " #{}", i.issue))
            }
            Self::In { bundle, .. } => write!(f, "in bundle #{bundle}"),
        }
    }
}

impl QueueEntry {
    /// Whether an external actor holds an unexpired claim on this entry at `now`.
    #[must_use]
    pub fn is_claimed_at(&self, now: i64) -> bool {
        self.claimed_by.is_some() && self.claimed_until.is_some_and(|until| now < until)
    }

    #[must_use]
    pub fn is_claim_expired_at(&self, now: i64) -> bool {
        self.claimed_by.is_some() && self.claimed_until.is_some_and(|until| now >= until)
    }

    #[must_use]
    pub fn has_claim(&self) -> bool {
        self.claimed_by.is_some() || self.claimed_until.is_some()
    }

    pub fn show_batch(&mut self, batching: bool) {
        self.batch.clone_from(&self.workflow.batch);
        self.checks_alone = if batching && self.last_verdict.as_deref() == Some("PASS") {
            self.checked_alone()
        } else {
            None
        };
    }

    fn checked_alone(&self) -> Option<ChecksAlone> {
        let head = self.head_sha.as_deref()?;
        let failed = |f: &FailedInput| Some(f.pr) == self.pr_number && f.head == head;
        let mark = self.workflow.batch_mark.as_ref().filter(|m| m.head == head);
        mark.and_then(|m| m.why.clone()).or_else(|| {
            let failed = self.workflow.failed_input.as_ref().is_some_and(failed);
            failed.then(|| ChecksAlone::new(AloneCode::FailedCheck, "its own check failed at this head"))
        })
    }
}

/// Why the merge of one PR head keeps failing, and what Drover does before the next try.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeRetry {
    pub pr: u64,
    pub head: String,
    pub tries: u32,
    /// Unix timestamp (seconds) before which no new merge is requested.
    pub retry_at: i64,
    pub reason: String,
    /// The host never answered the last request, so that merge may still be running.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unconfirmed: bool,
    /// The integration branch must be merged into the PR before the next try.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refresh: bool,
    /// Why the last such update failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_error: Option<String>,
}

impl MergeRetry {
    pub fn is_for(&self, pr: &HostPr) -> bool {
        self.pr == pr.number && self.head == pr.head_sha
    }

    pub fn note(&self) -> String {
        self.update_error.as_ref().map_or_else(
            || self.reason.clone(),
            |why| format!("{} (updating the PR failed: {why})", self.reason),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedInput {
    pub pr: u64,
    pub head: String,
    pub branch: String,
    pub base: String,
    pub body_digest: String,
    #[serde(default)]
    pub retried_unchanged: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<String>,
}

impl FailedInput {
    pub fn matches(&self, pr: &HostPr) -> bool {
        self.pr == pr.number && self.head == pr.head_sha && self.branch == pr.head_branch && self.base == pr.base_branch
    }

    pub fn tried(&self, digest: &str, fingerprint: &str) -> bool {
        self.body_digest == digest || self.refused.iter().any(|f| f == fingerprint)
    }
}

/// An interrupted lane may need several drive ticks before it can start again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StallRetry {
    pub lane: String,
    pub pr: Option<u64>,
    pub head: Option<String>,
    pub respawns: u32,
}

/// Progress through the optional `design` / `architect` / `verify` stages of one issue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowState {
    /// Consumed by the next successful spawn. A different lane or PR head starts fresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_retry: Option<StallRetry>,
    /// The PR input (head, branch, base, body digest) the last failed local check ran on (Anvil only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_input: Option<FailedInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_input: Option<FailedInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_check: Option<FailedCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_gate: Option<BodyGate>,
    /// Check runners that could not finish this head's check, each left out until its time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runner_skips: Vec<RunnerSkip>,
    /// A remote check that passed at this head and still needs the gates only this host can run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_pass: Option<RemotePass>,
    /// Pre-impl stages (`design`, `architect`) already run for this issue.
    #[serde(default)]
    pub done: Vec<String>,
    /// Notes each pre-impl stage produced, handed to the impl lane.
    #[serde(default)]
    pub notes: BTreeMap<String, String>,
    /// Latest verify-lane verdict (drover-laws check stage 1).
    #[serde(default)]
    pub verify: Option<StageVerdict>,
    /// The last update attempt conflicted at this head; the next round is a fix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_conflict: Option<UpdateConflict>,
    /// Set when the entry was queued as a spike (`queue add --spike`): it runs one time-boxed lane on a `wip/spike-*` branch, never a PR, review or merge (drover#2, `docs/architecture/spike-lane.md`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spike: Option<SpikeState>,
    /// Head branch of an adopted or matched PR, when tracked (drover#122).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_head_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_merge: Option<PendingMerge>,
    /// Failed tries to merge the current PR head, and when the next one is due.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_retry: Option<MergeRetry>,
    /// What a batch learned about one head: it takes its own check, and may need a fix round first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_mark: Option<BatchMark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<BatchPlace>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_out: Option<TakenOut>,
    /// Persisted implementation branch when the default `drover/issue-<N>` is already occupied (e.g. declined PR).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impl_branch: Option<String>,
    /// Set when the owner declined multi-PR auto-adopt in favor of starting a fresh impl branch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_auto_adopt: bool,
    /// PR numbers explicitly declined via "Start fresh" so later ticks never re-adopt them automatically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declined_prs: Vec<u64>,
    /// Pre-PR `impl` lane attempts that ended without opening a PR (separate from post-PR fix/review `round`).
    #[serde(default, skip_serializing_if = "is_default")]
    pub impl_attempts: u32,
    /// Unix timestamp (seconds) before which a quickly exited pre-PR `impl` lane waits before respawning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impl_retry_after: Option<i64>,
    /// Unix timestamp (seconds) when the current or last `impl` lane was spawned, used to detect quick exits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impl_started_at: Option<i64>,
    /// The last lane ran on a cloud VM, so Drover pushes its commits and opens the PR on every host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cloud_lane: bool,
    /// The issue used its one try at a cloud VM, so every later lane runs on this host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cloud_tried: bool,
    /// A failed cloud start may still finish, so a cloud lane under the impl lane's name is unused and not a result.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cloud_late: bool,
    /// Set while Shed has not confirmed that a cloud lane's commits came back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_unclosed: Option<CloudUnclosed>,
    /// Consecutive times a lower-position fast-path PR consumed a heavy slot or check pass ahead of this waiting item (anti-starvation counter, drover#144). Reset to 0 once this item advances.
    #[serde(default, skip_serializing_if = "is_default")]
    pub heavy_bypasses: u32,
}

/// Why a check runner is left out for one PR head, and until when (unix seconds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerSkip {
    pub runner: crate::config::runners::RunnerName,
    pub head: String,
    pub until: i64,
    pub why: String,
}

/// The gates a remote runner passed at one PR head, body and base, and those it could not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePass {
    pub runner: crate::config::runners::RunnerName,
    pub machine: String,
    pub head: String,
    pub base: String,
    pub body_digest: String,
    pub passed: Vec<String>,
    /// Gates that already passed on this host.
    pub here: Vec<String>,
    /// Gates still to run on this host.
    pub left: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedCheck {
    pub pr: u64,
    pub gates: Vec<String>,
    pub fix_rounds: u32,
    round_counted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BodyGate {
    pub pr: u64,
    pub requests: u32,
    pub failed: Option<BodyFailure>,
    pub asked: Option<BodyAsk>,
    pub push_tries: u32,
    pub push_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodyFailure {
    pub head: String,
    pub body_digest: String,
    pub output: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodyAsk {
    pub lane: String,
    pub turn_ended: Option<i64>,
    pub sent_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakenOut {
    pub issues: Vec<u64>,
    pub why: String,
    #[serde(default)]
    pub(crate) sent: bool,
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

impl WorkflowState {
    pub fn still_holds(&self) -> Option<&TakenOut> {
        self.taken_out.as_ref().filter(|t| !t.sent)
    }

    pub fn told_to_take_out(&mut self) {
        if let Some(gone) = self.taken_out.as_mut() {
            gone.sent = true;
        }
    }

    pub fn take_out(&mut self, issues: &[u64], why: &str) {
        let earlier = self.still_holds().cloned();
        let (mut all, mut reasons) = earlier.map_or_else(Default::default, |t| (t.issues, vec![t.why]));
        all.extend(issues.iter().filter(|n| !all.contains(n)).copied().collect::<Vec<_>>());
        reasons.push(why.to_string());
        reasons.dedup();
        self.taken_out = Some(TakenOut {
            issues: all,
            why: reasons.join("; "),
            sent: false,
        });
    }

    pub fn keep_taken_out(&mut self, saved: Option<&TakenOut>) {
        let sent = self.taken_out.take().filter(|t| t.sent);
        self.taken_out = saved.cloned().map(|t| {
            let told = sent.is_some_and(|s| s.issues == t.issues);
            TakenOut {
                sent: t.sent || told,
                ..t
            }
        });
    }

    pub fn forget_runners(&mut self) {
        self.runner_skips.clear();
        self.remote_pass = None;
    }

    pub fn merge_landed(&mut self) {
        self.pending_merge = None;
        self.merge_retry = None;
        self.heavy_bypasses = 0;
    }

    pub fn record_failed_check(&mut self, pr: u64, round: u32, gates: &[String]) {
        let mut failed = self.failed_check.take().filter(|f| f.pr == pr).unwrap_or_default();
        failed.pr = pr;
        failed.gates = gates.to_vec();
        if round > 0 && !failed.round_counted {
            failed.fix_rounds = failed.fix_rounds.saturating_add(1);
            failed.round_counted = true;
        }
        self.failed_check = Some(failed);
    }

    pub fn body_gate_for(&mut self, pr: u64) -> &mut BodyGate {
        let kept = self.body_gate.take().filter(|g| g.pr == pr);
        self.body_gate.insert(kept.unwrap_or(BodyGate {
            pr,
            ..BodyGate::default()
        }))
    }

    pub fn start_fix_round(&mut self) {
        if let Some(failed) = self.failed_check.as_mut() {
            failed.round_counted = false;
        }
    }

    pub fn failed_own_check(&self, pr: &HostPr) -> bool {
        self.failed_input.as_ref().is_some_and(|f| f.matches(pr))
    }

    pub fn lane_started(&mut self, cloud: bool) {
        self.stall_retry = None;
        self.cloud_lane = cloud;
        self.cloud_tried |= cloud;
        self.cloud_late &= !cloud;
        self.cloud_unclosed = None;
    }

    pub fn clear_impl_retry(&mut self) {
        self.impl_attempts = 0;
        self.impl_retry_after = None;
        self.impl_started_at = None;
    }
}

pub const SPIKE_PROMOTE_OPTION: &str = "Promote";
pub const SPIKE_DROP_OPTION: &str = "Drop";

/// The owner's answer to a finished spike's promote-or-drop ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpikeDecision {
    Promote,
    Drop,
}

impl SpikeDecision {
    #[must_use]
    pub fn from_answer(answer: &str) -> Option<Self> {
        let a = answer.trim().to_ascii_lowercase();
        if a.starts_with("promote") {
            Some(Self::Promote)
        } else if a.starts_with("drop") {
            Some(Self::Drop)
        } else {
            None
        }
    }
}

/// Progress of one spike: its time box, branch, findings note and the owner's decision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpikeState {
    /// Wall-clock seconds the spike lane may run before it is told to wrap up.
    pub timebox_secs: u64,
    /// The prototype branch, `wip/spike-<slug>`.
    pub branch: String,
    /// When the spike lane was spawned (unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    /// When the time-is-up prompt was sent to the lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapup_at: Option<i64>,
    /// The `## Spike findings` note posted on the issue; set once the spike lane is over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings: Option<String>,
    /// File names of the mockups drover copied from the spike's worktree, served with its promote-or-drop ask.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    /// The prototype branch's last pushed commit when the note was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The owner's promote-or-drop answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<SpikeDecision>,
    /// Issues a promote filed so far in the spike's own repo, so a retried promote never files one twice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filed: Vec<u64>,
    /// Issues a promote filed in other attached repos, as `<repo>#<number>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filed_elsewhere: Vec<String>,
    /// `findings` is only what was left of the lane's note: its start is missing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut_off: bool,
    /// Posting `findings` on the issue failed, so all or part of it is only here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unposted: bool,
}

/// This `head` leaves batches alone; `failed` names the batch whose red check it caused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchMark {
    pub head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
    /// Missing on marks from before #340, which are decided again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<ChecksAlone>,
    /// Integration commit the head conflicted with. The mark ends once that branch moves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
}

/// Why a reviewed PR is checked outside a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksAlone {
    pub code: AloneCode,
    pub reason: String,
}

impl ChecksAlone {
    pub fn new(code: AloneCode, reason: impl Into<String>) -> Self {
        Self {
            code,
            reason: reason.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AloneCode {
    Conflict,
    Law,
    CiEdit,
    Ratchet,
    FailedCheck,
    Error,
}

/// The batch a PR is in, and since when (unix seconds) it is in this state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPlace {
    pub id: String,
    pub state: BatchState,
    pub since: i64,
    pub members: Vec<BatchPeer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BatchState {
    Waiting,
    Checking,
    Landing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPeer {
    pub issue: u64,
    pub pr: u64,
}

impl BatchMark {
    pub fn alone(head: &str, why: ChecksAlone) -> Self {
        Self {
            head: head.to_string(),
            failed: None,
            why: Some(why),
            base: None,
        }
    }

    pub fn culprit(head: &str, batch: &str) -> Self {
        let why = ChecksAlone::new(AloneCode::FailedCheck, format!("it failed the check of batch {batch}"));
        Self {
            failed: Some(batch.to_string()),
            ..Self::alone(head, why)
        }
    }

    pub fn holds(&self, head: &str) -> bool {
        self.head == head && (self.failed.is_some() || self.why.is_some())
    }

    pub fn failed_at(&self, head: &str) -> Option<&str> {
        self.failed.as_deref().filter(|_| self.head == head)
    }
}

/// Merging the integration branch into the PR at `head` conflicted in `files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateConflict {
    pub head: String,
    pub files: Vec<String>,
    /// Files outside `files` that were also edited in the interrupted merge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<String>,
}

impl UpdateConflict {
    pub fn scope(&self) -> String {
        let files = self.files.join(", ");
        if self.extra.is_empty() {
            return files;
        }
        format!("{files}; also edited outside the conflict: {}", name_files(&self.extra))
    }
}

pub fn name_files(files: &[String]) -> String {
    const SHOWN: usize = 12;
    let shown: Vec<&str> = files.iter().take(SHOWN).map(String::as_str).collect();
    let more = match files.len().saturating_sub(SHOWN) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!("{}{more}", shown.join(", "))
}

/// A verdict given at one head SHA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageVerdict {
    pub sha: String,
    pub pass: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskRecord {
    pub id: String,
    pub repo: String,
    pub issue: Option<u64>,
    pub kind: String,
    pub question: String,
    pub options: Vec<String>,
    pub status: String,
    pub answer: Option<String>,
    pub answered_by: Option<String>,
    pub created_at: i64,
    pub answered_at: Option<i64>,
    /// Images attached to the ask: absolute paths of a stage approval ask's `docs/design/*.png` mockups, or plain file names for a spike's. The file name is the caption. Served by file name from `GET /api/v1/asks/{id}/images/{name}`.
    #[serde(default)]
    pub images: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    pub seq: i64,
    pub ts: i64,
    pub repo: String,
    pub issue: Option<u64>,
    pub kind: String,
    pub actor: String,
    pub data: Value,
}

/// The `drover land pause` scope that holds merges in every repo.
pub const FLEET_SCOPE: &str = "*";

/// A `drover land pause`: merges in `scope` (a repo, or [`FLEET_SCOPE`]) wait until it is resumed. Lanes keep working; only the final merge is held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandHold {
    pub scope: String,
    pub reason: String,
    pub actor: String,
    pub since: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentKeyInfo {
    pub name: String,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    /// The key can list and read over MCP and is refused by every tool that changes something.
    pub read_only: bool,
}

/// An open PR on a repo's host not currently tracked by any active `queue_items` row (e.g. a draft or ready PR opened by T3, Claude, Codex, or by hand).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalPrInfo {
    pub number: u64,
    pub title: String,
    pub head_branch: String,
    pub base_branch: String,
    pub draft: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub url: String,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoStatus {
    pub name: String,
    pub provider: String,
    pub slug: String,
    pub integration: String,
    pub paused: bool,
    pub auto_recovery: bool,
    pub recovery_active: bool,
    pub in_flight: usize,
    pub effective_cap: usize,
    pub configured_cap: usize,
    pub queued: usize,
    pub open_asks: usize,
    pub web_url: String,
    /// Fix rounds before escalating to an owner ask (`round N/max_rounds`).
    #[serde(default)]
    pub max_rounds: u32,
    /// The repo shares the fleet-wide heavy build slots.
    #[serde(default)]
    pub heavy: bool,
    /// Open PRs on the host not currently tracked by any active `queue_items` entry for this repo.
    #[serde(default)]
    pub external_prs: Vec<ExternalPrInfo>,
}

/// Default lookback window in hours for `recent_done` merged issues.
pub const DEFAULT_DONE_HOURS: u64 = 24;

/// One recently merged issue (within `done_hours`, default 24h), newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentDoneItem {
    pub repo: String,
    pub issue: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_sha: Option<String>,
    pub merged_at: i64,
}

/// Immutable, O(1)-cloneable slice backed by [`Arc<[T]>`], serialized and deserialized identically to `Vec<T>`.
#[derive(Debug)]
pub struct SharedSlice<T>(Arc<[T]>);

impl<T> Clone for SharedSlice<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Default for SharedSlice<T> {
    fn default() -> Self {
        Self(Arc::from([]))
    }
}

impl<T> Deref for SharedSlice<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.0
    }
}

impl<T> AsRef<[T]> for SharedSlice<T> {
    fn as_ref(&self) -> &[T] {
        &self.0
    }
}

impl<T: PartialEq> PartialEq for SharedSlice<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_ref() == other.0.as_ref()
    }
}

impl<T: Eq> Eq for SharedSlice<T> {}

impl<T> From<Vec<T>> for SharedSlice<T> {
    fn from(v: Vec<T>) -> Self {
        Self(Arc::from(v))
    }
}

impl<T> From<Arc<[T]>> for SharedSlice<T> {
    fn from(arc: Arc<[T]>) -> Self {
        Self(arc)
    }
}

impl<T> FromIterator<T> for SharedSlice<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        Self(Arc::from(iter.into_iter().collect::<Vec<T>>()))
    }
}

impl<'a, T> IntoIterator for &'a SharedSlice<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<T: Serialize> Serialize for SharedSlice<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.0.as_ref().serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for SharedSlice<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Vec::<T>::deserialize(deserializer).map(Self::from)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub now: i64,
    /// Heavy build slots across every `heavy = true` repo: `{active, max, holders}`.
    #[serde(default)]
    pub heavy: crate::heavy::HeavySlots,
    /// `heavy.active`, flat for simple clients.
    #[serde(default)]
    pub heavy_in_flight: usize,
    /// `heavy.max`, flat for simple clients.
    #[serde(default)]
    pub heavy_cap: usize,
    pub repos: SharedSlice<RepoStatus>,
    /// Active (non-terminal) tracked queue entries across repos, including live `pr_draft` status.
    #[serde(default)]
    pub queue_items: SharedSlice<QueueEntry>,
    pub active_lanes: Vec<LaneInfo>,
    pub open_asks: SharedSlice<AskRecord>,
    pub recent_events: SharedSlice<EventRecord>,
    /// Issues merged within the requested window (`done_hours`, default 24h), newest first.
    #[serde(default)]
    pub recent_done: SharedSlice<RecentDoneItem>,
    /// Per provider: the account new lanes start on and each account's quota (#23).
    #[serde(default)]
    pub accounts: Vec<AccountSummary>,
    /// The update `drover serve` has at hand (`[self_update] auto`); left out when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_update: Option<SelfUpdateStatus>,
}

/// Where the server's own update stands; `docs/api.md` says what each state means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SelfUpdateState {
    Waiting,
    Installing,
    Deferred,
    Failed,
    Blocked,
}

/// An update of the server itself and the checks it waits for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfUpdateStatus {
    pub state: SelfUpdateState,
    /// The release tag, `null` when no build is known.
    pub build: Option<String>,
    pub sha: Option<String>,
    pub since: i64,
    /// When the wait ends (`waiting`) or the next one starts (`deferred`).
    pub until: Option<i64>,
    /// The checks that still run in the server, while `waiting` or `installing`.
    pub checks: Vec<RunningCheck>,
    pub detail: Option<String>,
}

/// One check that runs in the server. A batch names its first issue and has no `pr`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningCheck {
    pub repo: String,
    pub issue: u64,
    pub pr: Option<u64>,
    pub head_sha: String,
    pub runner: crate::config::runners::RunnerName,
}

#[derive(Deserialize)]
struct RawQuotaWindow {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    label: Option<String>,
    used_pct: u32,
    #[serde(default)]
    resets_at: Option<u64>,
}

fn normalize_window_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "quota".into();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "5h" => "5h".into(),
        "7d" => "7d".into(),
        "30d" => "30d".into(),
        "quota" => "quota".into(),
        _ => trimmed.to_string(),
    }
}

fn window_rank(id: &str) -> (u8, &str) {
    let rank = match id {
        "5h" => 0,
        "7d" => 1,
        _ if id.starts_with("7d-") => 2,
        "30d" => 3,
        _ => 4,
    };
    (rank, id)
}

/// One Shed quota usage window for an account (e.g. `5h`, `7d`, `30d`, `quota`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawQuotaWindow")]
pub struct QuotaWindow {
    /// Canonical Shed window identifier (e.g. `5h`, `7d`, `30d`, `quota`).
    pub id: String,
    /// Backwards-compatible mirror of `id` for clients reading `windows[].label`.
    pub label: String,
    /// Percentage used in this window (`0..=100`).
    pub used_pct: u32,
    /// When this window resets, unix seconds; omitted when Shed doesn't report a reset time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

/// Backwards-compatible alias for [`QuotaWindow`].
pub type UsageWindow = QuotaWindow;

impl QuotaWindow {
    /// Builds a normalized quota window (`id` and `label` aligned, `used_pct` clamped to `0..=100`).
    #[must_use]
    pub fn new(id: impl Into<String>, used_pct: u32, resets_at: Option<u64>) -> Self {
        let id = normalize_window_id(&id.into());
        Self {
            label: id.clone(),
            id,
            used_pct: used_pct.min(100),
            resets_at,
        }
    }
}

impl From<RawQuotaWindow> for QuotaWindow {
    fn from(raw: RawQuotaWindow) -> Self {
        let id_raw = raw
            .id
            .filter(|s| !s.trim().is_empty())
            .or_else(|| raw.label.clone().filter(|s| !s.trim().is_empty()))
            .unwrap_or_default();
        let id = normalize_window_id(&id_raw);
        let label = raw
            .label
            .filter(|s| !s.trim().is_empty())
            .map_or_else(|| id.clone(), |s| normalize_window_id(&s));
        Self {
            id,
            label,
            used_pct: raw.used_pct.min(100),
            resets_at: raw.resets_at,
        }
    }
}

/// Normalizes a provider's quota windows: trims/canonicalizes ids, deduplicates by id (keeping the tighter reading), and sorts into canonical order (`5h`, `7d`, `7d-*`, `30d`, then others).
#[must_use]
pub fn normalize_windows(windows: Vec<QuotaWindow>) -> Vec<QuotaWindow> {
    let mut merged: Vec<QuotaWindow> = Vec::with_capacity(windows.len());
    for w in windows {
        let normalized = QuotaWindow::new(w.id, w.used_pct, w.resets_at);
        if let Some(existing) = merged.iter_mut().find(|e| e.id == normalized.id) {
            if (normalized.used_pct, normalized.resets_at) > (existing.used_pct, existing.resets_at) {
                *existing = normalized;
            }
        } else {
            merged.push(normalized);
        }
    }
    merged.sort_by(|a, b| window_rank(&a.id).cmp(&window_rank(&b.id)));
    merged
}

/// Picks the tightest (binding) quota window: highest `used_pct`, breaking ties by latest `resets_at` (a longer-lived window at the same saturation blocks longer), then first in normalized order.
#[must_use]
pub fn binding_window(windows: &[QuotaWindow]) -> Option<&QuotaWindow> {
    let mut best: Option<&QuotaWindow> = None;
    for w in windows {
        let replace = match best {
            None => true,
            Some(cur) => (w.used_pct, w.resets_at) > (cur.used_pct, cur.resets_at),
        };
        if replace {
            best = Some(w);
        }
    }
    best
}

/// One Shed account and what Shed last read of its quota.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    pub name: String,
    /// Shed's account flow state: `signed_out`, `signed_in`, `at_limit` or `switched`; `unknown` without one.
    pub state: String,
    /// While at its limit: when the limit ends, unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limited_until: Option<u64>,
    /// The tightest (binding) usage window's percentage used (`0..=100`), when Shed has a reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_pct: Option<u32>,
    /// When the tightest (binding) usage window resets, unix seconds; omitted when Shed doesn't report one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    /// The fullest usage window's percentage used (`0..=100`), when Shed has a reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_used_pct: Option<u32>,
    /// Remaining headroom (`100 - max_used_pct`, saturating at `0`), when Shed has a reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_pct: Option<u32>,
    /// Per-window usage and reset metadata reported by Shed (e.g. `5h`, `7d`, `30d`, `quota`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<QuotaWindow>,
    /// Its end date is today or past, so Shed's `auto` skips it too.
    #[serde(default)]
    pub ending: bool,
    /// Terminals on it now.
    #[serde(default)]
    pub runs: u32,
}

impl AccountInfo {
    #[must_use]
    pub fn is_signed_in(&self) -> bool {
        self.state != "signed_out" && self.state != "unknown"
    }

    #[must_use]
    pub(crate) fn effective_used_pct(&self) -> Option<u32> {
        self.max_used_pct
            .into_iter()
            .chain(self.used_pct)
            .chain(self.windows.iter().map(|w| w.used_pct))
            .max()
    }

    #[must_use]
    pub fn has_headroom(&self, now: u64) -> bool {
        self.state == "signed_in"
            && !self.ending
            && self.limited_until.is_none_or(|t| t <= now)
            && self.effective_used_pct().is_none_or(|p| p < 100)
    }
}

/// `/api/v1/status`'s account section for one provider (e.g. `antigravity-acp`, `claude`, `codex`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummary {
    pub provider: String,
    /// The account drover starts new lanes on: the last rotation's pick, else `default_account`.
    pub active: Option<String>,
    /// The rotation order: the configured `accounts`, else the signed-in accounts Shed lists.
    pub rotation: Vec<String>,
    pub accounts: Vec<AccountInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetIssue {
    pub repo: String,
    pub paused: bool,
    pub number: u64,
    pub title: String,
    pub body: String,
    pub state: String,
    pub labels: Vec<String>,
    pub url: String,
    pub queued: bool,
    pub stage: Option<IssueStage>,
    pub round: u32,
    pub pr_number: Option<u64>,
    pub lane: Option<String>,
    pub blocked_by: Vec<u64>,
    pub waiting: Option<String>,
    /// External actor currently holding a lease claim on this issue, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_by: Option<String>,
    /// Unix timestamp (seconds) when the current claim lease expires, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_until: Option<i64>,
    /// The bundle this issue is in, or the issues it bundles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<BundleLink>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DashboardStats {
    pub merged_7d: usize,
    pub merged_daily: Vec<usize>,
    pub done_today: usize,
    pub busy: usize,
    pub approval: usize,
    pub owner: usize,
    pub rate_limited: usize,
    pub rounds_per_issue: f64,
    pub in_flight: usize,
    pub in_flight_cap: usize,
    pub needs_you: usize,
    pub in_progress: usize,
    pub queued: usize,
}

#[cfg(test)]
mod tests {
    use super::{
        adopt_pr_option, parse_adopt_pr_answer, parse_claim_ttl, IssueStage, QueueEntry, DEFAULT_CLAIM_TTL_SECS,
        START_FRESH_PR_OPTION,
    };
    use anyhow::Result;
    use drover_laws::stage::Stage;

    pub(super) fn queued_entry(blocked_by: &[u64]) -> serde_json::Result<QueueEntry> {
        serde_json::from_value(serde_json::json!({
            "repo": "demo",
            "issue": 7,
            "position": 7,
            "stage": IssueStage::Queued,
            "round": 0,
            "blocked_by": blocked_by,
            "failed_heads": [],
            "updated_at": 0,
        }))
    }

    #[test]
    fn issue_stages_map_one_to_one_onto_the_verified_statechart() {
        let all: Vec<IssueStage> = Stage::ALL.iter().map(|s| IssueStage::parse(stage_name(*s))).collect();
        for (stage, law) in all.iter().zip(Stage::ALL) {
            assert_eq!(stage.law(), law, "{stage:?}");
            assert_eq!(IssueStage::parse(stage.as_str()), *stage);
            assert_eq!(stage.is_in_flight(), law.is_in_flight());
            assert_eq!(stage.is_terminal(), law.is_terminal());
        }
    }

    fn stage_name(s: Stage) -> &'static str {
        match s {
            Stage::Queued => "queued",
            Stage::Spike => "spike",
            Stage::Design => "design",
            Stage::Architect => "architect",
            Stage::Impl => "impl",
            Stage::Checking => "checking",
            Stage::Review => "review",
            Stage::Verify => "verify",
            Stage::Fix => "fix",
            Stage::ReadyToMerge => "ready-to-merge",
            Stage::Merged => "merged",
            Stage::WaitingAsk => "waiting-ask",
            Stage::Parked => "parked",
            Stage::Closed => "closed",
        }
    }

    #[test]
    fn parse_claim_ttl_accepts_durations_and_refuses_zero() -> Result<()> {
        assert_eq!(parse_claim_ttl("4h")?, DEFAULT_CLAIM_TTL_SECS);
        assert_eq!(parse_claim_ttl("30m")?, 1800);
        assert_eq!(parse_claim_ttl("3600s")?, 3600);
        assert_eq!(parse_claim_ttl("90")?, 90);
        assert!(parse_claim_ttl("0").is_err());
        assert!(parse_claim_ttl("0h").is_err());
        assert!(parse_claim_ttl("nope").is_err());
        Ok(())
    }

    #[test]
    fn adopt_pr_answer_parser_handles_adopt_fresh_and_other() {
        let opt = adopt_pr_option(17, "t3/fix-42");
        assert_eq!(opt, "Adopt PR #17 (t3/fix-42)");
        assert_eq!(parse_adopt_pr_answer(&opt), Some((17, Some("t3/fix-42".into()))));
        assert_eq!(parse_adopt_pr_answer("Adopt PR #9"), Some((9, None)));
        assert_eq!(parse_adopt_pr_answer(START_FRESH_PR_OPTION), None);
        assert_eq!(parse_adopt_pr_answer("Park issue"), None);
        assert_eq!(parse_adopt_pr_answer("Adopt PR #0"), None);
    }
}
