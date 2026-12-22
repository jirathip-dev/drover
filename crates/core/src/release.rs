//! Release builds (#17): the tags `.github/workflows/release.yml` publishes (`build-<sha7>` on `main`,
//! `build-<branch>-<sha7>` elsewhere), their `SHA256SUMS`, and fetching one asset from a local releases dir or the
//! GitHub release.

use crate::config::{Config, ReleaseSource};
use crate::mirror_watch::github_slug;
use crate::process::run_capture;
use anyhow::{anyhow, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The checksum list every release carries.
pub(crate) const SUMS: &str = "SHA256SUMS";
/// The UI release's one asset: `dist/` packed by drover-ui's `release.yml`.
pub(crate) const UI_ASSET: &str = "drover-ui-dist.tar.gz";

/// The release tag of `sha` on `branch`: `build-<sha7>` for `main`, `build-<branch>-<sha7>` for another.
pub(crate) fn tag(branch: &str, sha: &str) -> String {
    let short = sha.get(..7).unwrap_or(sha);
    if branch == "main" {
        format!("build-{short}")
    } else {
        format!("build-{branch}-{short}")
    }
}

/// `SHA256SUMS` as asset name → lowercase hex digest (`sha256sum` text or binary mode lines).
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

/// The 40-hex commit in a `drover <version> (<sha>)` line; `None` for a local `(unknown)` build.
pub(crate) fn sha_of(version: &str) -> Option<String> {
    let inner = version.trim().rsplit_once('(')?.1.strip_suffix(')')?;
    (inner.len() == 40 && inner.bytes().all(|b| b.is_ascii_hexdigit())).then(|| inner.to_ascii_lowercase())
}

/// The hex sha256 of the file at `path`.
pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Check `path` against its `name` line in `sums`.
pub(crate) fn verify(sums: &BTreeMap<String, String>, name: &str, path: &Path) -> Result<()> {
    let want = sums.get(name).ok_or_else(|| anyhow!("{SUMS} lists no `{name}`"))?;
    let got = sha256_file(path)?;
    if &got != want {
        return Err(anyhow!("checksum: `{name}` is {got}, {SUMS} says {want}"));
    }
    Ok(())
}

/// This platform's drover asset, as `release.yml` names it.
pub(crate) fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("drover-aarch64-apple-darwin"),
        ("linux", "x86_64") => Some("drover-x86_64-unknown-linux-gnu"),
        _ => None,
    }
}

/// A release that is not published (yet): the build may still be running.
#[derive(Debug)]
pub(crate) struct NotPublished(pub(crate) String);

impl std::fmt::Display for NotPublished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotPublished {}

/// Where one source's release assets are read: a local `<dir>/<tag>/<asset>` first, then the GitHub release.
pub(crate) struct Origin {
    dir: Option<PathBuf>,
    github: Option<String>,
    timeout: Duration,
}

impl Origin {
    /// `src`'s origin: its `releases_dir`, and its `github` repo or else its repo's first GitHub mirror.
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

    /// Copy asset `name` of release `tag` to `dest`; a release found nowhere is a [`NotPublished`] error.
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

/// The head commit of `branch` in attached repo `repo`: its local bare repo, else `git ls-remote`.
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
