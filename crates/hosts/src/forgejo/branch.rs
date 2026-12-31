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

    pub(super) fn is_in_repo_of(&self, base: &Self, slug: &str) -> bool {
        let head_id = self.repo_id.or_else(|| self.repo.as_ref().and_then(|r| r.id));
        let base_id = base.repo_id.or_else(|| base.repo.as_ref().and_then(|r| r.id));
        let head_name = self
            .repo
            .as_ref()
            .and_then(|r| r.full_name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let base_name = base
            .repo
            .as_ref()
            .and_then(|r| r.full_name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let (Some(hid), Some(bid)) = (head_id, base_id) {
            if hid <= 0 || hid != bid {
                return false;
            }
            if let Some(hname) = head_name {
                let expected = base_name.unwrap_or(slug);
                return hname.eq_ignore_ascii_case(expected);
            }
            return true;
        }
        if let Some(hname) = head_name {
            let expected = base_name.unwrap_or(slug);
            return hname.eq_ignore_ascii_case(expected);
        }
        false
    }
}
