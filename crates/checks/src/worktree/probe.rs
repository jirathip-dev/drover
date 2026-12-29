use crate::config::RepoConfig;
use std::path::Path;
use std::process::Command;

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
    match try_merge(&work_dir.join(repo_name).join("repo.git"), earlier, later) {
        Some((Some(0), _)) => true,
        Some((Some(1), listed)) => only_rebuilt(cfg, &listed),
        _ => false,
    }
}

fn only_rebuilt(cfg: &RepoConfig, listed: &[u8]) -> bool {
    let mut files = listed
        .split(|byte| *byte == 0)
        .skip(1)
        .filter(|name| !name.is_empty())
        .peekable();
    cfg.resolve_cmd.is_some()
        && files.peek().is_some()
        && files.all(|name| cfg.rebuild.resolve_files.iter().any(|owned| owned.as_bytes() == name))
}

pub(super) fn merge_tree(dir: &Path, ours: &str, theirs: &str) -> Option<i32> {
    try_merge(dir, ours, theirs).and_then(|(code, _)| code)
}

fn try_merge(dir: &Path, ours: &str, theirs: &str) -> Option<(Option<i32>, Vec<u8>)> {
    let git_dir = if dir.join(".git").exists() { ".git" } else { "." };
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_DIR", git_dir)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_ATTR_SOURCE", ours)
        .args(["merge-tree", "--write-tree", "-z", "--name-only", "--no-messages"])
        .args([ours, theirs])
        .output()
        .ok()?;
    Some((out.status.code(), out.stdout))
}
