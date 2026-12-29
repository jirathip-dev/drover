use crate::config::Config;
pub use crate::config::RepoConfig;
use crate::shed::FakeLaneRunner;
use crate::worktree::resolve::left_at;
use crate::worktree::{ensure_issue_worktree, is_dirty, merge_parent, update_branch, UpdateOutcome};
use anyhow::{anyhow, Result};
use drover_store::test_support::test_git_config;
use std::path::{Path, PathBuf};

pub mod disk;
mod fakes;

pub fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    use anyhow::Context;
    std::fs::create_dir_all(dst).with_context(|| format!("create_dir_all {}", dst.display()))?;
    for entry in std::fs::read_dir(src).with_context(|| format!("read_dir {}", src.display()))? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst_path)?;
        } else {
            std::fs::copy(entry.path(), &dst_path)
                .with_context(|| format!("copy {} -> {}", entry.path().display(), dst_path.display()))?;
        }
    }
    Ok(())
}

pub fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

pub fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    git_env(dir, args, &[])
}

pub fn git_env(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String> {
    let out = std::process::Command::new("git")
        .envs(envs.iter().copied())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", test_git_config())
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()?;
    if !out.status.success() {
        return Err(anyhow!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn push_change(seed: &Path, branch: &str, from: &str, file: &str, content: &str) -> Result<String> {
    if !from.is_empty() {
        git(seed, &["checkout", "-q", "-B", branch, from])?;
    }
    let path = seed.join(file);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, content)?;
    git(seed, &["add", file])?;
    git(seed, &["commit", "-q", "-m", &format!("{branch}: {file}")])?;
    git(
        seed,
        &["push", "-q", "-f", "origin", &format!("HEAD:refs/heads/{branch}")],
    )?;
    git(seed, &["rev-parse", "HEAD"])
}

pub fn init_git_fixture(tag: &str) -> Result<(PathBuf, PathBuf, PathBuf, RepoConfig)> {
    static TPL: std::sync::OnceLock<std::result::Result<(PathBuf, PathBuf), String>> = std::sync::OnceLock::new();
    let (tpl_origin, tpl_seed) = TPL
        .get_or_init(|| {
            let build = || -> Result<(PathBuf, PathBuf)> {
                let tpl = std::env::temp_dir().join(format!("drover-update-tpl-{}", std::process::id()));
                drop(std::fs::remove_dir_all(&tpl));
                let (origin, seed) = (tpl.join("origin.git"), tpl.join("seed"));
                std::fs::create_dir_all(&seed)?;
                git(
                    &tpl,
                    &["init", "-q", "--bare", "-b", "staging", &origin.to_string_lossy()],
                )?;
                git(&seed, &["init", "-q", "-b", "staging"])?;
                git(&seed, &["remote", "add", "origin", &origin.to_string_lossy()])?;
                Ok((origin, seed))
            };
            build().map_err(|e| format!("{e:#}"))
        })
        .as_ref()
        .map_err(|e| anyhow!("{e}"))?;

    let tmp = std::env::temp_dir().join(format!("drover-update-{tag}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let (origin, seed, work) = (tmp.join("origin.git"), tmp.join("seed"), tmp.join("work"));
    copy_dir_all(tpl_origin, &origin)?;
    copy_dir_all(tpl_seed, &seed)?;
    let cfg_path = seed.join(".git/config");
    let cfg_text = std::fs::read_to_string(&cfg_path)?;
    std::fs::write(
        &cfg_path,
        cfg_text.replace(&tpl_origin.to_string_lossy().into_owned(), &origin.to_string_lossy()),
    )?;
    let cfg = RepoConfig {
        clone_url: Some(origin.to_string_lossy().into_owned()),
        integration: "staging".into(),
        ..RepoConfig::default()
    };
    Ok((tmp, seed, work, cfg))
}

pub fn running_editor(lanes: &FakeLaneRunner, wt: &Path) -> Result<()> {
    let owner = crate::model::LaneInfo {
        name: "editor".into(),
        state: "running".into(),
        cwd: wt.display().to_string(),
        ..Default::default()
    };
    lanes.with_state(|s| s.lanes.insert(owner.name.clone(), owner))?;
    Ok(())
}

pub const PENDING_MARKERS: [&str; 7] = [
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-apply",
    "rebase-merge",
    "sequencer",
    "BISECT_START",
    "index.lock",
];

pub fn plant_marker(admin: &Path, marker: &str, head: &str) -> Result<(PathBuf, bool)> {
    let token = admin.join(marker);
    let directory = marker.starts_with("rebase") || marker == "sequencer";
    if directory {
        std::fs::create_dir(&token)?;
    } else {
        std::fs::write(&token, format!("{head}\n"))?;
    }
    Ok((token, directory))
}

pub fn clear_marker(token: &Path, directory: bool, head: &str) -> Result<()> {
    if directory {
        std::fs::remove_dir(token)?;
    } else {
        assert_eq!(std::fs::read_to_string(token)?, format!("{head}\n"), "{token:?}");
        std::fs::remove_file(token)?;
    }
    Ok(())
}

pub const BRANCH: &str = "drover/issue-1";

pub const REBUILD: &str = "echo rebuilt > gen.txt; git add gen.txt";

pub const LOCK: &str = "touch \"$(git rev-parse --git-path index.lock)\"";

pub struct Clash {
    pub tmp: PathBuf,
    pub seed: PathBuf,
    pub work: PathBuf,
    pub wt: PathBuf,
    pub cfg: RepoConfig,
    pub head: String,
}

impl Drop for Clash {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.tmp));
    }
}

impl Clash {
    pub fn new(tag: &str, conflicts: &[&str]) -> Result<Self> {
        let (tmp, seed, work, mut cfg) = init_git_fixture(&format!("resolve-{tag}"))?;
        let git_config = test_git_config().display().to_string();
        cfg.env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
        cfg.env.insert("GIT_CONFIG_GLOBAL".into(), git_config);
        for file in ["gen.txt", "code.txt", "list.txt", "old.txt", "plain.txt"] {
            std::fs::write(seed.join(file), "base\n")?;
        }
        git(&seed, &["add", "."])?;
        push_change(
            &seed,
            "staging",
            "",
            ".gitattributes",
            "gen.txt linguist-generated\nlist.txt linguist-generated=true\nold.txt -linguist-generated\n",
        )?;
        let base = git(&seed, &["rev-parse", "HEAD"])?;
        let mut head = push_change(&seed, BRANCH, &base, "feature.txt", "feature\n")?;
        for file in conflicts {
            head = push_change(&seed, BRANCH, "", file, "from the pr\n")?;
        }
        git(&seed, &["checkout", "-q", "-B", "staging", &base])?;
        for file in conflicts {
            push_change(&seed, "staging", "", file, "from staging\n")?;
        }
        let wt = ensure_issue_worktree(&work, "demo", &cfg, 1, BRANCH)?.worktree;
        Ok(Self {
            tmp,
            seed,
            work,
            wt,
            cfg,
            head,
        })
    }

    pub fn update(&mut self, cmd: &str) -> Result<UpdateOutcome> {
        self.cfg.resolve_cmd = Some(cmd.into());
        update_branch(&self.cfg, &self.wt, BRANCH, &self.head)
    }

    pub fn one_slot(&mut self) -> Result<(Config, crate::heavy::commands::Pool)> {
        self.cfg.heavy = true;
        let mut fleet = Config {
            state_db: self.tmp.canonicalize()?.join("state.db"),
            heavy_commands: true,
            max_heavy_in_flight: Some(1),
            ..Config::default()
        };
        fleet.repo.insert("demo".into(), self.cfg.clone());
        crate::heavy::commands::configure(&mut fleet, None);
        self.cfg = fleet.repo("demo")?.clone();
        let pool = self.cfg.command_pool.clone().ok_or_else(|| anyhow!("no pool"))?;
        Ok((fleet, pool))
    }

    pub fn published(&self) -> Result<String> {
        git(&self.tmp.join("origin.git"), &["rev-parse", BRANCH])
    }

    pub fn assert_untouched(&self, why: &str) -> Result<()> {
        assert_eq!(git(&self.wt, &["status", "--porcelain"])?, "", "{why}");
        assert!(!is_dirty(&self.cfg, &self.wt)?, "{why}");
        assert_eq!(left_at(&self.wt), None, "{why}");
        assert_eq!(merge_parent(&self.cfg, &self.wt)?, None, "{why}");
        assert_eq!(git(&self.wt, &["symbolic-ref", "--short", "HEAD"])?, BRANCH, "{why}");
        assert_eq!(git(&self.wt, &["rev-parse", "HEAD"])?, self.head, "{why}");
        assert_eq!(self.published()?, self.head, "{why}");
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn assert_refused(&mut self, cmd: &str, files: &[&str], expected: &str) -> Result<()> {
        let UpdateOutcome::Conflict {
            files: named,
            refused: Some(why),
        } = self.update(cmd)?
        else {
            return Err(anyhow!("`{cmd}` was not refused"));
        };
        assert_eq!(named, strings(files), "{cmd}");
        assert!(why.contains(expected), "{cmd}: {why}");
        self.assert_untouched(cmd)
    }
}
