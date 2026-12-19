//! The real processes behind the ratchet: `sh` with a budget, and a PR's base and head trees through git.
//!
//! No `#[cfg(test)]` in this file: gatekeeper's test-sleeps gate reads everything after one as test code.

use super::check::Lab;
use super::measure::{self, Runner};
use super::recipe::{self, Metric, Resolved, Tree};
use anyhow::{anyhow, bail, Context, Result};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Runs a measure under `sh -c` in its own process group, killing the whole group past its budget.
pub(crate) struct ShellRunner;

impl Runner for ShellRunner {
    fn run(&self, cwd: &Path, cmd: &str, budget_secs: u64) -> Result<String> {
        let mut child = Command::new("sh")
            .args(["-c", cmd])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .with_context(|| format!("starting measure `{cmd}` in {}", cwd.display()))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("measure `{cmd}`: no stdout"))?;
        let reader = std::thread::spawn(move || {
            let mut out = String::new();
            stdout.read_to_string(&mut out).map(|_| out)
        });
        let deadline = Instant::now() + Duration::from_secs(budget_secs.max(1));
        // The measure's own children (a build, a bench) go too, not just `sh`.
        let kill_group = |pid: u32| drop(Command::new("kill").args(["-KILL", "--", &format!("-{pid}")]).status());
        let status = loop {
            if let Some(status) = child.try_wait()? {
                // A child left running (`server &`) would hold stdout open and the read below would never end.
                kill_group(child.id());
                break status;
            }
            if Instant::now() >= deadline {
                kill_group(child.id());
                drop(child.kill());
                drop(child.wait());
                bail!("measure `{cmd}` ran past its budget of {budget_secs}s");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let out = reader
            .join()
            .map_err(|_| anyhow!("measure `{cmd}`: reading its output failed"))?
            .with_context(|| format!("measure `{cmd}`: reading its output"))?;
        if !status.success() {
            bail!("measure `{cmd}` failed ({status})");
        }
        Ok(out)
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(git_raw(dir, args)?.trim().to_string())
}

/// `git args` in `dir`: its stdout as is.
fn git_raw(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("git {} in {}", args.join(" "), dir.display()))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The commit checked out in `dir`, or `unknown`.
pub(crate) fn head_sha(dir: &Path) -> String {
    git(dir, &["rev-parse", "HEAD"]).unwrap_or_else(|_| "unknown".into())
}

/// This machine's name, which held values are tied to.
pub(crate) fn host_name() -> String {
    Command::new("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

/// This drover binary, for `{drover}` in a measure.
pub(crate) fn drover_exe() -> String {
    std::env::current_exe().map_or_else(|_| "drover".into(), |p| p.display().to_string())
}

/// One commit's files, read through `git show` in a checkout.
pub(crate) struct GitTree<'a> {
    pub dir: &'a Path,
    pub sha: &'a str,
}

impl Tree for GitTree<'_> {
    fn read(&self, path: &str) -> Option<String> {
        git(self.dir, &["show", &format!("{}:{path}", self.sha)]).ok()
    }
}

/// A PR's base (its merge base with `origin/<integration>`) and head, for the `ratchet` check part.
pub(crate) struct GitLab {
    head: PathBuf,
    integration: String,
    max_secs: u64,
    /// When the whole part's measuring must end (`ratchet_check_max_minutes` from the lab's making).
    deadline: Instant,
    base: Option<String>,
    base_dir: Option<PathBuf>,
}

impl GitLab {
    /// `max_minutes` caps one measure run, `total_minutes` all of them together.
    pub(crate) fn new(head: &Path, integration: &str, max_minutes: u64, total_minutes: u64) -> Self {
        Self {
            head: head.to_path_buf(),
            integration: integration.to_string(),
            max_secs: max_minutes.saturating_mul(60),
            deadline: Instant::now() + Duration::from_secs(total_minutes.saturating_mul(60)),
            base: None,
            base_dir: None,
        }
    }

    /// The base tree checked out beside the head: `<head>-ratchet-base`, detached at the merge base.
    fn base_checkout(&mut self) -> Result<PathBuf> {
        let sha = self.base_sha()?;
        if let Some(dir) = &self.base_dir {
            return Ok(dir.clone());
        }
        let name = self
            .head
            .file_name()
            .map_or_default(|n| n.to_string_lossy().into_owned());
        let dir = self.head.with_file_name(format!("{name}-ratchet-base"));
        if dir.join(".git").exists() {
            git(&dir, &["checkout", "--quiet", "--force", "--detach", &sha])?;
            git(&dir, &["clean", "-fdq"])?;
        } else {
            let path = dir.display().to_string();
            git(
                &self.head,
                &["worktree", "add", "--quiet", "--force", "--detach", &path, &sha],
            )?;
        }
        self.base_dir = Some(dir.clone());
        Ok(dir)
    }
}

impl Lab for GitLab {
    fn base_sha(&mut self) -> Result<String> {
        if let Some(sha) = &self.base {
            return Ok(sha.clone());
        }
        let base = format!("origin/{}", self.integration);
        if git(
            &self.head,
            &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")],
        )
        .is_err()
        {
            bail!(
                "`{base}` is missing in {}: the PR's base can't be found until `git fetch origin {}` succeeds",
                self.head.display(),
                self.integration
            );
        }
        let sha = git(&self.head, &["merge-base", &base, "HEAD"])?;
        self.base = Some(sha.clone());
        Ok(sha)
    }

    fn host(&self) -> String {
        host_name()
    }

    fn resolve(&mut self, job: &str) -> Result<Resolved> {
        let sha = self.base_sha()?;
        recipe::resolve(
            &GitTree {
                dir: &self.head,
                sha: &sha,
            },
            job,
        )
    }

    fn changed_files(&mut self) -> Result<Vec<String>> {
        let sha = self.base_sha()?;
        // `-z`: paths as they are, not C-quoted (`"caf\303\251.rs"`), so non-ASCII ones still match a glob.
        Ok(git_raw(&self.head, &["diff", "-z", "--name-only", &sha, "HEAD"])?
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect())
    }

    fn ab(&mut self, metric: &Metric) -> Result<(Vec<f64>, Vec<f64>)> {
        let base = self.base_checkout()?;
        let deadline = self.deadline;
        let left_secs = move || deadline.saturating_duration_since(Instant::now()).as_secs();
        let limits = measure::Limits {
            max_secs: self.max_secs,
            left_secs: &left_secs,
        };
        measure::interleaved(&ShellRunner, &base, &self.head, metric, &drover_exe(), limits)
    }
}
