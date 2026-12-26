use crate::config::RepoConfig;
use crate::git::{commit, snapshot_git as git};
use crate::host::RepoHost;
use crate::model::PendingMerge;
use crate::records::outbound::SameTree;
use std::path::Path;

fn tree(cfg: &RepoConfig, sha: &str) -> Option<String> {
    let bare = cfg.resolved_clone_url();
    let id = git(
        Path::new(&bare),
        &["--git-dir", ".", "rev-parse", "--verify", &format!("{sha}^{{tree}}")],
    );
    id.ok().filter(|id| commit(id))
}

fn wanted(cfg: &RepoConfig) -> bool {
    cfg.outbound_ci.as_ref().is_some_and(|r| r.enabled && r.publish_checks)
}

pub fn landed(cfg: &RepoConfig, host: &dyn RepoHost, target: &PendingMerge) -> Option<SameTree> {
    if !wanted(cfg) || target.base != cfg.integration {
        return None;
    }
    let merge = host.confirmed_merge_commit(target).ok().flatten()?;
    compare(cfg, target.pr, &target.head, &merge)
}

pub fn compare(cfg: &RepoConfig, pr: u64, checked: &str, merge: &str) -> Option<SameTree> {
    if !wanted(cfg) || !commit(checked) || !commit(merge) || checked == merge {
        return None;
    }
    let id = tree(cfg, checked)?;
    (tree(cfg, merge)? == id).then(|| SameTree {
        pr,
        checked: checked.into(),
        merge: merge.into(),
        tree: id,
    })
}
