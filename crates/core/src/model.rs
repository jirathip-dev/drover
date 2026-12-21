use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Ask option that parks the issue, offered by drover's stuck-lane and conflict asks.
pub(crate) const PARK_OPTION: &str = "Park issue";
/// Ask option that parks the issue, offered by drover's failed-checks and failed-review escalations.
pub(crate) const PARK_FOR_INSPECTION_OPTION: &str = "Park issue for owner inspection";
/// Every answer that parks an issue (compared trimmed and case-insensitively). Each park option drover offers
/// must be listed here, or picking it requeues the issue instead.
pub(crate) const PARK_ANSWERS: [&str; 3] = ["Park", PARK_OPTION, PARK_FOR_INSPECTION_OPTION];
/// Ask option that grants a fix round, offered by drover's failed-checks and failed-review escalations.
pub(crate) const ONE_MORE_ROUND_OPTION: &str = "Give one more fix round";
/// Ask option that grants a fix round, offered by drover's conflict escalation.
pub(crate) const REBASE_ROUND_OPTION: &str = "Rebase in another fix round";
/// Every answer that gives a spent issue one more fix round (compared trimmed and case-insensitively). Any other
/// non-park answer (free text, "Retry impl lane") requeues the issue without crediting a round.
pub(crate) const ROUND_GRANT_ANSWERS: [&str; 2] = [ONE_MORE_ROUND_OPTION, REBASE_ROUND_OPTION];
/// Stage approval ask option that marks a finished `design` / `architect` stage approved, so the next stage runs.
pub(crate) const APPROVE_STAGE_OPTION: &str = "Approve and continue";
/// Stage approval ask option that reruns the stage; free-text answers do the same, with the text as feedback.
pub(crate) const REQUEST_REVISIONS_OPTION: &str = "Request revisions";
/// Lowercase phrases that mark an ask option as granting an extra fix round, whatever the rest of its wording.
pub(crate) const ROUND_GRANT_PHRASES: [&str; 2] = ["more fix round", "another fix round"];
/// Ask option that retries a pre-PR `impl` lane after attempts end without opening a PR.
pub(crate) const RETRY_IMPL_OPTION: &str = "Retry impl lane";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IssueStage {
    Queued,
    /// A time-boxed spike lane is researching the issue's question (drover#2): no PR, review or merge.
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

    #[must_use]
    pub fn is_in_flight(self) -> bool {
        matches!(
            self,
            Self::Spike
                | Self::Design
                | Self::Architect
                | Self::Impl
                | Self::Checking
                | Self::Review
                | Self::Verify
                | Self::Fix
                | Self::ReadyToMerge
        )
    }

    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Merged | Self::Closed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIssue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub state: String,
    pub labels: Vec<String>,
    pub url: String,
    /// When the issue was opened (unix seconds; 0 when the host did not say).
    #[serde(default)]
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckState {
    Pending,
    Pass,
    Fail,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPr {
    pub number: u64,
    #[serde(default)]
    pub issue: Option<u64>,
    pub title: String,
    pub body: String,
    pub state: String,
    pub head_branch: String,
    pub head_sha: String,
    pub base_branch: String,
    pub mergeable: bool,
    pub draft: bool,
    pub url: String,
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
}

/// Progress through the optional `design` / `architect` / `verify` stages of one issue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowState {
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
    /// Set when the entry was queued as a spike (`queue add --spike`): it runs one time-boxed lane on a `wip/spike-*`
    /// branch, never a PR, review or merge (drover#2, `docs/architecture/spike-lane.md`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spike: Option<SpikeState>,
    /// Pre-PR `impl` lane attempts that ended without opening a PR (separate from post-PR fix/review `round`).
    #[serde(default, skip_serializing_if = "is_default")]
    pub impl_attempts: u32,
    /// Unix timestamp (seconds) before which a quickly exited pre-PR `impl` lane waits before respawning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impl_retry_after: Option<i64>,
    /// Unix timestamp (seconds) when the current or last `impl` lane was spawned, used to detect quick exits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impl_started_at: Option<i64>,
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

impl WorkflowState {
    /// Reset pre-PR `impl` retry counters and backoff once an open PR is observed or the owner retries impl.
    pub(crate) fn clear_impl_retry(&mut self) {
        self.impl_attempts = 0;
        self.impl_retry_after = None;
        self.impl_started_at = None;
    }
}

/// Ask option that promotes a finished spike: its proposed issues are filed fresh.
pub(crate) const SPIKE_PROMOTE_OPTION: &str = "Promote";
/// Ask option that drops a finished spike: its branch is deleted.
pub(crate) const SPIKE_DROP_OPTION: &str = "Drop";

/// The owner's answer to a finished spike's promote-or-drop ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpikeDecision {
    Promote,
    Drop,
}

impl SpikeDecision {
    /// The decision an ask answer names: it starts with `promote` or `drop` (trimmed, case-insensitive).
    #[must_use]
    pub(crate) fn from_answer(answer: &str) -> Option<Self> {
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
    /// The prototype branch's last pushed commit when the note was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The owner's promote-or-drop answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<SpikeDecision>,
    /// Issues filed so far by a promote, so a retried promote never files one twice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filed: Vec<u64>,
}

/// Merging the integration branch into the PR at `head` conflicted in `files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateConflict {
    pub head: String,
    pub files: Vec<String>,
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
    /// Image files attached to the ask (a stage approval ask's `docs/design/*.png` mockups), as absolute paths.
    /// Served by file name from `GET /api/v1/asks/{id}/images/{name}`.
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

/// A `drover land pause`: merges in `scope` (a repo, or [`FLEET_SCOPE`]) wait until it is resumed. Lanes keep
/// working; only the final merge is held.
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
    pub repos: Vec<RepoStatus>,
    pub active_lanes: Vec<LaneInfo>,
    pub open_asks: Vec<AskRecord>,
    pub recent_events: Vec<EventRecord>,
    /// Issues merged within the requested window (`done_hours`, default 24h), newest first.
    #[serde(default)]
    pub recent_done: Vec<RecentDoneItem>,
    /// Per provider: the account new lanes start on and each account's quota (#23).
    #[serde(default)]
    pub accounts: Vec<AccountSummary>,
}

/// One Shed usage window for an account (e.g. `7d`, `5h`, `30d`, `quota`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// Shed's window label (e.g. `7d`, `5h`, `30d`, `quota`).
    pub label: String,
    /// Percentage used in this window (`0..=100`).
    pub used_pct: u32,
    /// When this window resets, unix seconds; omitted when Shed doesn't report a reset time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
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
    /// The fullest usage window's percentage used (`0..=100`), when Shed has a reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_used_pct: Option<u32>,
    /// Remaining headroom (`100 - max_used_pct`, saturating at `0`), when Shed has a reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_pct: Option<u32>,
    /// Per-window usage and reset metadata reported by Shed (e.g. `7d`, `5h`, `30d`, `quota`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<UsageWindow>,
    /// Its end date is today or past, so Shed's `auto` skips it too.
    #[serde(default)]
    pub ending: bool,
    /// Terminals on it now.
    #[serde(default)]
    pub runs: u32,
}

impl AccountInfo {
    /// Signed in (including `at_limit` and `switched`, which are signed in and waiting out a limit).
    #[must_use]
    pub(crate) fn is_signed_in(&self) -> bool {
        self.state != "signed_out" && self.state != "unknown"
    }

    /// Signed in, not at a limit that is still running at `now`, and not at 100% of any usage window.
    #[must_use]
    pub(crate) fn has_headroom(&self, now: u64) -> bool {
        self.state == "signed_in"
            && !self.ending
            && self.limited_until.is_none_or(|t| t <= now)
            && self.max_used_pct.is_none_or(|p| p < 100)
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
