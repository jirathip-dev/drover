//! `ui_sync_repo` (#17): after each drive of that repo, fast-forward the git checkout holding `ui_dir` to the repo's
//! integration branch, so a merged UI PR is served on the next page load (the server reads `ui_dir` per request).
//! A merge done outside drover is picked up the same way. A failure is logged once per distinct error.

use crate::config::Config;
use crate::db::Store;
use crate::mirror_watch::run_capture;
use anyhow::{anyhow, Context, Result};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const SYNCED: &str = "ui-synced";
const FAILED: &str = "ui-sync-failed";

/// What one sync of `ui_dir`'s checkout found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Synced {
    /// It was fast-forwarded `from` → `to` on `branch`.
    Moved { from: String, to: String, branch: String },
    /// It could not be synced.
    Failed(String),
}

/// Pull `ui_dir`'s checkout when `repo` is the `ui_sync_repo`; `None` when that is not it or nothing changed. Runs
/// git, so it is called without the store lock; [`record`] logs the result.
pub(crate) fn check(cfg: &Config, repo: &str) -> Option<(String, Synced)> {
    if cfg.ui_sync_repo.as_deref() != Some(repo) {
        return None;
    }
    let ui_dir = cfg.ui_dir.as_deref()?;
    let dir = ui_dir.display().to_string();
    let branch = match cfg.repo(repo) {
        Ok(r) => r.integration.clone(),
        Err(e) => return Some((dir, Synced::Failed(format!("{e:#}")))),
    };
    let timeout = Duration::from_secs(cfg.mirror_watch_timeout_secs.max(1));
    match pull(ui_dir, &branch, timeout) {
        Ok(None) => None,
        Ok(Some((from, to))) => Some((dir, Synced::Moved { from, to, branch })),
        Err(e) => Some((dir, Synced::Failed(format!("{e:#}")))),
    }
}

/// Log a sync of `dir` as an event of `repo`: the drive action line, or `None` for a failure already logged.
pub(crate) fn record(store: &Store, repo: &str, actor: &str, dir: &str, synced: &Synced) -> Result<Option<String>> {
    match synced {
        Synced::Moved { from, to, branch } => {
            let data = json!({"dir": dir, "from": from, "to": to, "branch": branch});
            store.append_event(repo, None, SYNCED, actor, &data)?;
            let short = |s: &str| s.get(..7).unwrap_or(s).to_string();
            Ok(Some(format!(
                "{repo}: ui_dir synced {} → {} ({branch})",
                short(from),
                short(to)
            )))
        }
        Synced::Failed(error) => {
            let last = store.events_of_kinds(repo, &[SYNCED, FAILED])?.pop();
            if last.is_some_and(|ev| {
                ev.kind == FAILED && ev.data.get("error").and_then(serde_json::Value::as_str) == Some(error.as_str())
            }) {
                return Ok(None);
            }
            store.append_event(repo, None, FAILED, actor, &json!({"dir": dir, "error": error}))?;
            Ok(Some(format!("{repo}: ui_dir sync failed: {error}")))
        }
    }
}

fn git(dir: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    let out = run_capture(&mut cmd, timeout).with_context(|| format!("git {}", args.join(" ")))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(anyhow!("git {} failed: {said}", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Fast-forward the checkout holding `ui_dir` to `origin/<branch>`: `(from, to)` when it moved.
fn pull(ui_dir: &Path, branch: &str, timeout: Duration) -> Result<Option<(String, String)>> {
    let top = git(ui_dir, &["rev-parse", "--show-toplevel"], timeout)?;
    let top = Path::new(&top);
    let on = git(top, &["rev-parse", "--abbrev-ref", "HEAD"], timeout)?;
    if on != branch {
        return Err(anyhow!("{} is on `{on}`, not `{branch}`", top.display()));
    }
    git(top, &["fetch", "--quiet", "origin", branch], timeout)?;
    let from = git(top, &["rev-parse", "HEAD"], timeout)?;
    let to = git(top, &["rev-parse", "FETCH_HEAD"], timeout)?;
    if from == to {
        return Ok(None);
    }
    git(top, &["merge", "--ff-only", "--quiet", "FETCH_HEAD"], timeout)?;
    Ok(Some((from, to)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RepoConfig;
    use std::path::PathBuf;

    fn sh(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", crate::tests::test_git_config())
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            ok.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
    }

    /// A bare `origin` on `staging`, a writer clone and the served checkout, both on `staging`.
    fn setup(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("drover-ui-sync-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).unwrap();
        let (bare, writer, served) = (root.join("ui.git"), root.join("writer"), root.join("served"));
        sh(
            &root,
            &["init", "--quiet", "--bare", "-b", "staging", bare.to_str().unwrap()],
        );
        sh(
            &root,
            &["clone", "--quiet", bare.to_str().unwrap(), writer.to_str().unwrap()],
        );
        sh(&writer, &["checkout", "--quiet", "-b", "staging"]);
        std::fs::create_dir_all(writer.join("dist")).unwrap();
        std::fs::write(writer.join("dist/index.html"), "v1").unwrap();
        sh(&writer, &["add", "."]);
        sh(&writer, &["commit", "--quiet", "-m", "v1"]);
        sh(&writer, &["push", "--quiet", "origin", "staging"]);
        sh(
            &root,
            &[
                "clone",
                "--quiet",
                "-b",
                "staging",
                bare.to_str().unwrap(),
                served.to_str().unwrap(),
            ],
        );
        (root, writer, served)
    }

    fn after_drive(cfg: &Config, repo: &str, store: &Store, actor: &str) -> Result<Option<String>> {
        match check(cfg, repo) {
            Some((dir, synced)) => record(store, repo, actor, &dir, &synced),
            None => Ok(None),
        }
    }

    fn cfg(served: &Path) -> Config {
        let mut c = Config {
            ui_dir: Some(served.join("dist")),
            ui_sync_repo: Some("drover-ui".into()),
            ..Config::default()
        };
        c.repo.insert("drover-ui".into(), RepoConfig::default());
        c
    }

    #[test]
    fn a_merge_on_the_integration_branch_is_pulled_once() -> Result<()> {
        let (root, writer, served) = setup("pull");
        let (c, store) = (cfg(&served), Store::open_memory()?);
        assert_eq!(after_drive(&c, "drover-ui", &store, "t")?, None, "nothing new yet");
        std::fs::write(writer.join("dist/index.html"), "v2")?;
        sh(&writer, &["commit", "--quiet", "-am", "v2"]);
        sh(&writer, &["push", "--quiet", "origin", "staging"]);
        let line = after_drive(&c, "drover-ui", &store, "t")?.unwrap_or_default();
        assert!(line.contains("ui_dir synced"), "{line}");
        assert_eq!(std::fs::read_to_string(served.join("dist/index.html"))?, "v2");
        assert_eq!(after_drive(&c, "drover-ui", &store, "t")?, None);
        assert_eq!(store.events_of_kinds("drover-ui", &[SYNCED])?.len(), 1);
        assert_eq!(
            after_drive(&c, "drover", &store, "t")?,
            None,
            "another repo syncs nothing"
        );
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_checkout_on_another_branch_fails_once_and_is_not_moved() -> Result<()> {
        let (root, _writer, served) = setup("branch");
        sh(&served, &["checkout", "--quiet", "-b", "local"]);
        let (c, store) = (cfg(&served), Store::open_memory()?);
        let line = after_drive(&c, "drover-ui", &store, "t")?.unwrap_or_default();
        assert!(line.contains("not `staging`"), "{line}");
        assert_eq!(
            after_drive(&c, "drover-ui", &store, "t")?,
            None,
            "the same failure is logged once"
        );
        assert_eq!(store.events_of_kinds("drover-ui", &[FAILED])?.len(), 1);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }
}
