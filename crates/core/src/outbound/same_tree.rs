use super::{commit, snapshot::git};
use crate::config::RepoConfig;
use crate::host::RepoHost;
use crate::model::PendingMerge;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SameTree {
    pub(crate) pr: u64,
    pub(crate) checked: String,
    pub(crate) merge: String,
    pub(crate) tree: String,
}

fn tree(cfg: &RepoConfig, sha: &str) -> Option<String> {
    let bare = cfg.resolved_clone_url();
    let id = git(
        Path::new(&bare),
        &["--git-dir", ".", "rev-parse", "--verify", &format!("{sha}^{{tree}}")],
    );
    id.ok().filter(|id| commit(id))
}

impl SameTree {
    fn wanted(cfg: &RepoConfig) -> bool {
        cfg.outbound_ci.as_ref().is_some_and(|r| r.enabled && r.publish_checks)
    }

    pub(crate) fn landed(cfg: &RepoConfig, host: &dyn RepoHost, target: &PendingMerge) -> Option<Self> {
        if !Self::wanted(cfg) || target.base != cfg.integration {
            return None;
        }
        let merge = host.confirmed_merge_commit(target).ok().flatten()?;
        Self::compare(cfg, target.pr, &target.head, &merge)
    }

    pub(crate) fn compare(cfg: &RepoConfig, pr: u64, checked: &str, merge: &str) -> Option<Self> {
        if !Self::wanted(cfg) || !commit(checked) || !commit(merge) || checked == merge {
            return None;
        }
        let id = tree(cfg, checked)?;
        (tree(cfg, merge)? == id).then(|| Self {
            pr,
            checked: checked.into(),
            merge: merge.into(),
            tree: id,
        })
    }
}
