use super::{copy_dir_all, git};
use crate::config::{Config, RepoConfig};
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub fn init_bare_with_commit(bare: &Path) -> Result<()> {
    static BARE_TPL: std::sync::OnceLock<std::result::Result<PathBuf, String>> = std::sync::OnceLock::new();
    let tpl_bare = BARE_TPL
        .get_or_init(|| {
            let build = || -> Result<PathBuf> {
                let tpl = std::env::temp_dir().join(format!("drover-hk-tpl-{}", std::process::id()));
                drop(std::fs::remove_dir_all(&tpl));
                let origin = tpl.join("origin.git");
                let seed = tpl.join("seed");
                let out_bare = tpl.join("repo.git");
                std::fs::create_dir_all(&seed)?;
                git(
                    &tpl,
                    &["init", "-q", "--bare", "-b", "staging", &origin.to_string_lossy()],
                )?;
                git(&seed, &["init", "-q", "-b", "staging"])?;
                std::fs::write(seed.join(".gitignore"), "target/\n")?;
                std::fs::write(seed.join("README.md"), "hello\n")?;
                git(&seed, &["add", "."])?;
                git(&seed, &["commit", "-q", "-m", "init"])?;
                git(&seed, &["remote", "add", "origin", &origin.to_string_lossy()])?;
                git(&seed, &["push", "-q", "origin", "staging"])?;
                git(
                    &tpl,
                    &[
                        "clone",
                        "-q",
                        "--bare",
                        &origin.to_string_lossy(),
                        &out_bare.to_string_lossy(),
                    ],
                )?;
                git(
                    &out_bare,
                    &["fetch", "-q", "origin", "+refs/heads/*:refs/remotes/origin/*"],
                )?;
                Ok(out_bare)
            };
            build().map_err(|e| format!("{e:#}"))
        })
        .as_ref()
        .map_err(|e| anyhow!("{e}"))?;
    copy_dir_all(tpl_bare, bare)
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
