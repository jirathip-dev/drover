use serde::{Deserialize, Serialize};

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
    /// When Drover told the lane that its time is up, or tried to. The `spike-timebox` event says if that failed.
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
    /// The note was kept off the tracker: its id for `drover held`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<i64>,
    /// The tracker did not get all of the note: the id of the whole one for `drover held`, which a promote reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<i64>,
    /// Where a promote files each proposed issue, as the ask shows it. Empty when no ask has said it yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<SpikeTarget>,
    /// `targets` changed after the owner answered, so the ask is open again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moved: bool,
}

/// The tracker that gets one proposed issue of a spike.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpikeTarget {
    pub repo: String,
    pub slug: String,
    pub public: bool,
    /// The line about it in the ask, for an issue that names another attached repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown: Option<String>,
}
