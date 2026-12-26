use super::FjRepo;
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct FjBranchRef {
    #[serde(rename = "ref")]
    pub(super) ref_name: String,
    #[serde(default)]
    label: Option<String>,
    pub(super) sha: String,
    #[serde(default)]
    pub(super) repo_id: Option<i64>,
    #[serde(default)]
    pub(super) repo: Option<FjRepo>,
}

impl FjBranchRef {
    pub(super) fn branch_name(&self) -> String {
        let label = self.label.as_ref().filter(|l| !l.is_empty());
        let deleted = self.ref_name.starts_with("refs/pull/");
        label.filter(|_| deleted).unwrap_or(&self.ref_name).clone()
    }
}
