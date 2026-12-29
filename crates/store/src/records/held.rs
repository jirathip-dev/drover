use serde::Serialize;

/// A text Drover kept off a tracker, whole, as the lane, tool or signal wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeldText {
    pub id: i64,
    pub at: i64,
    pub repo: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    pub what: String,
    pub text: String,
}
