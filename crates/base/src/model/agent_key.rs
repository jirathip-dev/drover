use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentKeyInfo {
    pub name: String,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    /// The key can list and read over MCP and is refused by every tool that changes something.
    pub read_only: bool,
    /// The ask kinds a read-only key may answer all the same.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<String>,
}
