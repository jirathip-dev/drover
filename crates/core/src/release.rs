use crate::config::{Config, ReleaseSource};
use crate::mirror_watch::github_slug;
use crate::process::run_capture;
use anyhow::{anyhow, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(crate) const SUMS: &str = "SHA256SUMS";
pub(crate) const UI_ASSET: &str = "drover-ui-dist.tar.gz";

pub(crate) fn tag(branch: &str, sha: &str) -> String {
    let short = sha.get(..7).unwrap_or(sha);
    if branch == "main" {
        format!("build-{short}")
    } else {
        format!("build-{branch}-{short}")
    }
}

pub(crate) fn parse_sums(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let (hash, name) = l.trim().split_once(char::is_whitespace)?;
            let name = name.trim().trim_start_matches('*');
            let ok = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) && !name.is_empty();
            ok.then(|| (name.to_string(), hash.to_ascii_lowercase()))
        })
        .collect()
}

pub(crate) fn sha_of(version: &str) -> Option<String> {
    let inner = version.trim().rsplit_once('(')?.1.strip_suffix(')')?;
    (inner.len() == 40 && inner.bytes().all(|b| b.is_ascii_hexdigit())).then(|| inner.to_ascii_lowercase())
}

pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

pub(crate) fn verify(sums: &BTreeMap<String, String>, name: &str, path: &Path) -> Result<()> {
    let want = sums.get(name).ok_or_else(|| anyhow!("{SUMS} lists no `{name}`"))?;
    let got = sha256_file(path)?;
    if &got != want {
        return Err(anyhow!("checksum: `{name}` is {got}, {SUMS} says {want}"));
    }
    Ok(())
}

pub(crate) fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("drover-aarch64-apple-darwin"),
        ("linux", "x86_64") => Some("drover-x86_64-unknown-linux-gnu"),
        _ => None,
    }
}

#[derive(Debug)]
pub(crate) struct NotPublished(pub(crate) String);

impl std::fmt::Display for NotPublished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotPublished {}

pub(crate) struct Origin {
    dir: Option<PathBuf>,
    github: Option<String>,
    timeout: Duration,
}

impl Origin {
    pub(crate) fn of(cfg: &Config, src: &ReleaseSource) -> Self {
        let github = src.github.clone().or_else(|| {
            let rcfg = cfg.repo.get(&src.repo)?;
            rcfg.mirror.iter().find_map(|m| github_slug(&m.remote_url))
        });
        Self {
            dir: src.releases_dir.clone(),
            github,
            timeout: Duration::from_secs(cfg.self_update.fetch_timeout_secs.max(1)),
        }
    }

    pub(crate) fn fetch(&self, tag: &str, name: &str, dest: &Path) -> Result<()> {
        if let Some(local) = self
            .dir
            .as_ref()
            .map(|d| d.join(tag).join(name))
            .filter(|p| p.is_file())
        {
            std::fs::copy(&local, dest).with_context(|| format!("copying {}", local.display()))?;
            return Ok(());
        }
        let Some(slug) = &self.github else {
            let dir = self
                .dir
                .as_ref()
                .map_or_else(String::new, |d| format!(" in {}", d.display()));
            return Err(NotPublished(format!("no release {tag}{dir} and no GitHub repo to read")).into());
        };
        let out = run_capture(
            Command::new("gh")
                .args(["release", "download", tag, "-R", slug, "-p", name, "--clobber", "-O"])
                .arg(dest),
            self.timeout,
        )
        .with_context(|| format!("gh release download {tag} -R {slug}"))?;
        if out.status.success() {
            return Ok(());
        }
        let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if said.contains("not found") || said.contains("no assets match") {
            return Err(NotPublished(format!("no release {tag} with `{name}` on {slug} yet: {said}")).into());
        }
        Err(anyhow!("gh release download {tag} -R {slug} failed: {said}"))
    }
}

pub(crate) fn is_newer(cfg: &Config, src: &ReleaseSource, live: &str, head: &str) -> Result<bool> {
    if let Some(known) = crate::ops::bare_contains(cfg.repo(&src.repo)?, live, head) {
        return Ok(known);
    }
    let origin = Origin::of(cfg, src);
    let slug = origin
        .github
        .ok_or_else(|| anyhow!("cannot tell whether {head} is newer than {live}: no local clone or GitHub repo"))?;
    let path = format!("repos/{slug}/compare/{live}...{head}");
    let said = crate::process::run_ok(
        Command::new("gh").args(["api", &path, "--jq", ".status"]),
        origin.timeout,
        &format!("gh api {path}"),
    )?;
    Ok(said.trim() == "ahead")
}

pub(crate) fn head(cfg: &Config, repo: &str, branch: &str) -> Result<String> {
    let rcfg = cfg.repo(repo)?;
    if let Some(sha) = crate::ops::bare_branch_sha(rcfg, branch) {
        return Ok(sha);
    }
    let url = rcfg.resolved_clone_url();
    let timeout = Duration::from_secs(cfg.self_update.fetch_timeout_secs.max(1));
    let out = run_capture(
        Command::new("git").args(["ls-remote", &url, &format!("refs/heads/{branch}")]),
        timeout,
    )
    .with_context(|| format!("git ls-remote {url}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .next()
        .filter(|s| out.status.success() && s.len() == 40)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("no branch `{branch}` in {url}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_commit_that_contains_the_live_one_is_newer() -> Result<()> {
        let dir = crate::scratch::ScratchDir::new("release-newer")?;
        let git = |args: &[&str]| {
            let mut cmd = Command::new("git");
            cmd.arg("-C")
                .arg(&*dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
            cmd.args(["-c", "commit.gpgsign=false"]).args(args);
            crate::process::run_ok(&mut cmd, Duration::from_secs(30), "git").map(|o| o.trim().to_string())
        };
        git(&["init", "-b", "main"])?;
        let commit = |text| {
            git(&["commit", "--allow-empty", "-m", text])?;
            git(&["rev-parse", "HEAD"])
        };
        let (old, new) = (commit("old")?, commit("new")?);
        git(&["checkout", "-b", "side", &old])?;
        let side = commit("side")?;
        let mut cfg = Config::default();
        let repo = crate::config::RepoConfig {
            clone_url: Some(dir.join(".git").display().to_string()),
            ..Default::default()
        };
        cfg.repo.insert("drover".into(), repo);
        let src = cfg.self_update.drover.clone();
        assert!(is_newer(&cfg, &src, &old, &new)?);
        assert!(!is_newer(&cfg, &src, &new, &old)?);
        assert!(!is_newer(&cfg, &src, &side, &new)?);
        let unknown = is_newer(&cfg, &src, &"9".repeat(40), &new).unwrap_err();
        assert!(unknown.to_string().contains("cannot tell"), "{unknown}");
        Ok(())
    }

    #[test]
    fn tags_follow_release_yml() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(tag("main", sha), "build-0123456");
        assert_eq!(tag("staging", sha), "build-staging-0123456");
    }

    #[test]
    fn sums_parse_text_and_binary_lines_and_skip_junk() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let text =
            format!("{a}  drover-x86_64-unknown-linux-gnu\n{b} *drover-aarch64-apple-darwin\nnot a line\nabc  x\n");
        let sums = parse_sums(&text);
        assert_eq!(sums.len(), 2);
        assert_eq!(sums["drover-x86_64-unknown-linux-gnu"], a);
        assert_eq!(sums["drover-aarch64-apple-darwin"], "b".repeat(64));
    }

    #[test]
    fn version_sha_needs_forty_hex() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(sha_of(&format!("drover 0.1.0 ({sha})\n")).as_deref(), Some(sha));
        assert_eq!(sha_of("drover 0.1.0 (unknown)"), None);
        assert_eq!(sha_of("drover 0.1.0"), None);
    }

    #[test]
    fn verify_checks_the_named_line() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drover-release-verify-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let f = dir.join("asset");
        std::fs::write(&f, b"hello")?;
        let good = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".to_string();
        let mut sums = BTreeMap::from([("asset".to_string(), good)]);
        verify(&sums, "asset", &f)?;
        assert!(verify(&sums, "other", &f).is_err());
        sums.insert("asset".into(), "0".repeat(64));
        assert!(verify(&sums, "asset", &f).unwrap_err().to_string().contains("checksum"));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn local_dir_is_read_before_github_and_a_missing_tag_is_not_published() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drover-release-origin-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("build-abc1234"))?;
        std::fs::write(dir.join("build-abc1234").join(SUMS), "x")?;
        let o = Origin {
            dir: Some(dir.clone()),
            github: None,
            timeout: Duration::from_secs(5),
        };
        let dest = dir.join("got");
        o.fetch("build-abc1234", SUMS, &dest)?;
        assert_eq!(std::fs::read_to_string(&dest)?, "x");
        let err = o.fetch("build-def5678", SUMS, &dest).unwrap_err();
        assert!(err.downcast_ref::<NotPublished>().is_some());
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
