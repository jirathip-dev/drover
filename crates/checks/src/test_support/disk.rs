use super::{copy_dir_all, git};
use crate::config::{Config, RepoConfig};
use anyhow::Result;
use drover_store::test_support::shared_fixture;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

fn build_bare(tpl: &Path) -> Result<()> {
    let (origin, seed, bare) = (tpl.join("origin.git"), tpl.join("seed"), tpl.join("repo.git"));
    std::fs::create_dir_all(&seed)?;
    git(
        tpl,
        &["init", "-q", "--bare", "-b", "staging", &origin.to_string_lossy()],
    )?;
    git(&seed, &["init", "-q", "-b", "staging"])?;
    std::fs::write(seed.join(".gitignore"), "target/\n")?;
    std::fs::write(seed.join("README.md"), "hello\n")?;
    git(&seed, &["add", "."])?;
    git(&seed, &["commit", "-q", "-m", "init"])?;
    git(&seed, &["remote", "add", "origin", &origin.to_string_lossy()])?;
    git(&seed, &["push", "-q", "origin", "staging"])?;
    git(&origin, &["config", "receive.maxInputSize", "1"])?;
    let (from, to) = (origin.to_string_lossy(), bare.to_string_lossy());
    git(tpl, &["clone", "-q", "--bare", &from, &to])?;
    git(&bare, &["fetch", "-q", "origin", "+refs/heads/*:refs/remotes/origin/*"])?;
    Ok(())
}

pub fn init_bare_with_commit(bare: &Path) -> Result<()> {
    let shared = shared_fixture("bare", include_str!("disk.rs"), build_bare)?;
    copy_dir_all(&shared.join("repo.git"), bare)
}

pub fn managed_worktree(work: &Path, repo: &str, name: &str) -> Result<PathBuf> {
    let bare = work.join(repo).join("repo.git");
    if !bare.exists() {
        std::fs::create_dir_all(work.join(repo))?;
        init_bare_with_commit(&bare)?;
    }
    let wt = work.join(repo).join(name);
    git(
        &bare,
        &["worktree", "add", "--detach", &wt.to_string_lossy(), "origin/staging"],
    )?;
    Ok(wt)
}

pub fn set_mtime(path: &Path, when: SystemTime) -> Result<()> {
    let f = std::fs::File::open(path)?;
    f.set_modified(when)?;
    Ok(())
}

pub fn set_tree_mtime(root: &Path, when: SystemTime) -> Result<()> {
    let mut dirs = vec![root.to_path_buf()];
    let mut post_order = Vec::new();
    while let Some(dir) = dirs.pop() {
        post_order.push(dir.clone());
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let p = entry.path();
            let meta = std::fs::symlink_metadata(&p)?;
            if meta.is_dir() {
                dirs.push(p);
            } else if !meta.file_type().is_symlink() {
                set_mtime(&p, when)?;
            }
        }
    }
    for dir in post_order.into_iter().rev() {
        set_mtime(&dir, when)?;
    }
    Ok(())
}

pub fn fake_now() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

pub fn disk_fixture(root: &Path) -> Config {
    Config {
        work_dir: root.join("work"),
        repo: BTreeMap::from([("demo".into(), RepoConfig::default())]),
        derived_data_max_age_hours: 0,
        ..Config::default()
    }
}
