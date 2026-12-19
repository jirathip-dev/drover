use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IssueStage {
    Queued,
    Impl,
    Checking,
    Review,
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
            Self::Impl => "impl",
            Self::Checking => "checking",
            Self::Review => "review",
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
            "impl" => Self::Impl,
            "checking" => Self::Checking,
            "review" => Self::Review,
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
            Self::Impl | Self::Checking | Self::Review | Self::Fix | Self::ReadyToMerge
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneInfo {
    pub name: String,
    pub repo: Option<String>,
    pub issue: Option<u64>,
    pub role: Option<String>,
    pub state: String,
    pub cwd: String,
    pub exit: Option<i32>,
    pub acp: Option<String>,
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub now: i64,
    pub repos: Vec<RepoStatus>,
    pub active_lanes: Vec<LaneInfo>,
    pub open_asks: Vec<AskRecord>,
    pub recent_events: Vec<EventRecord>,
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
