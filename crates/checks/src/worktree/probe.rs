use super::landed::merge_tree;
use crate::config::RepoConfig;
use std::path::Path;

pub(crate) fn heads_merge_cleanly(
    work_dir: &Path,
    repo_name: &str,
    cfg: &RepoConfig,
    earlier: &str,
    later: &str,
) -> bool {
    if [earlier, later]
        .iter()
        .any(|head| head.parse::<drover_laws::merge::Sha>().is_err())
    {
        return false;
    }
    let asked = ["-z", "--name-only", "--no-messages", earlier, later];
    match merge_tree(&work_dir.join(repo_name).join("repo.git"), &asked) {
        Some((0, _)) => true,
        Some((1, listed)) => only_rebuilt(cfg, &listed),
        _ => false,
    }
}

fn only_rebuilt(cfg: &RepoConfig, listed: &str) -> bool {
    let mut files = listed.split('\0').skip(1).filter(|name| !name.is_empty()).peekable();
    cfg.resolve_cmd.is_some()
        && files.peek().is_some()
        && files.all(|name| cfg.rebuild.resolve_files.iter().any(|owned| owned == name))
}
