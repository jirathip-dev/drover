use super::commit;
use crate::config::RepoConfig;
use crate::lockfile::LockGuard;
use crate::needs::{self, Need};
use crate::ops::bare_branch_sha;
use crate::service::DroverService;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::SystemTime;

fn eligible(cfg: &RepoConfig) -> Result<()> {
    let route = cfg.outbound_ci.as_ref().context("no outbound status route")?;
    ensure!(
        !cfg.paused && route.enabled && route.publish_checks,
        "outbound status disabled"
    );
    route.validate(cfg)?;
    let required = needs::gatekeeper_check_cmd();
    if let Some(cmd) = cfg.check_cmd.as_deref().filter(|s| !s.trim().is_empty()) {
        let names = cfg.private_names_env();
        let legacy = format!("DROVER_PRIVATE_NAMES={names} {required}");
        ensure!(
            cmd == required || (!names.is_empty() && cmd == legacy),
            "custom gate requires separate validation"
        );
    }
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args([
            "--no-optional-locks",
            "--no-replace-objects",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
        ])
        .args(args)
        .current_dir(root)
        .output()?;
    ensure!(out.status.success(), "cannot verify snapshot checkout");
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn verify(cfg: &RepoConfig, root: &Path, head: &str, base: &str) -> Result<()> {
    ensure!(
        commit(head)
            && commit(base)
            && head != base
            && bare_branch_sha(cfg, &cfg.integration).as_deref() == Some(head)
            && bare_branch_sha(cfg, "main").as_deref() == Some(base),
        "integration or main has moved"
    );
    ensure!(
        root.join(".git").symlink_metadata()?.is_dir()
            && git(root, &["rev-parse", "--show-toplevel"])? == root.to_string_lossy()
            && git(root, &["rev-parse", "--abbrev-ref", "HEAD"])? == "HEAD"
            && git(root, &["rev-parse", "HEAD"])? == head
            && git(root, &["rev-parse", "--verify", &format!("{base}^{{commit}}")])? == base
            && git(
                root,
                &[
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                    "--ignore-submodules=none"
                ]
            )?
            .is_empty(),
        "use a clean, detached, independent clone at the integration commit"
    );
    // Status trusts index flags; assume-unchanged, skip-worktree (sparse) or unmerged entries can hide edits.
    ensure!(
        git(root, &["ls-files", "-v"])?.lines().all(|l| l.starts_with("H ")),
        "hidden index changes or sparse checkout"
    );
    let wrapper = needs::path(Need::GatekeeperRun);
    ensure!(
        root.join(wrapper).symlink_metadata()?.is_file()
            && git(root, &["rev-parse", &format!("HEAD:{wrapper}")])?
                == git(root, &["hash-object", "--no-filters", wrapper])?,
        "unverified Gatekeeper wrapper"
    );
    Ok(())
}

fn full_report(root: &Path, started: SystemTime) -> Result<()> {
    let path = root.join("target/gatekeeper/report.json");
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.modified()? >= started,
        "missing fresh gate report"
    );
    let report: Value = serde_json::from_reader(File::open(path)?)?;
    ensure!(
        report.pointer("/affected/all") == Some(&json!("forced")),
        "expected all gates"
    );
    let jobs = report.get("jobs").and_then(Value::as_array).context("missing jobs")?;
    for gate in ["core/pr-body", "core/hygiene", "core/pin"] {
        let mut rows = jobs
            .iter()
            .filter_map(|j| j.get("gates")?.as_array())
            .flatten()
            .filter(|g| g.get("id").and_then(Value::as_str) == Some(gate));
        ensure!(
            rows.next().is_some_and(|g| g.pointer("/outcome/passed").is_some()) && rows.next().is_none(),
            "required gate did not pass"
        );
    }
    Ok(())
}

impl DroverService {
    pub fn mirror_check(&self, repo: &str, head: &str, base: &str, body: &Path) -> Result<()> {
        self.check_snapshot_at(repo, head, base, body, &std::env::current_dir()?)
    }

    pub(super) fn check_snapshot_at(&self, repo: &str, head: &str, base: &str, body: &Path, root: &Path) -> Result<()> {
        let config = self.read_cfg()?;
        let cfg = config.repo(repo)?;
        eligible(cfg)?;
        let root = root.canonicalize()?;
        let body = body.canonicalize()?;
        ensure!(body.is_file(), "expected a PR body file");
        ensure!(
            !root.starts_with(config.work_dir.canonicalize()?),
            "keep snapshots outside lane worktrees"
        );
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(config.state_db.with_extension("snapshot.lock"))?;
        file.try_lock().context("another snapshot is running")?;
        let _guard = LockGuard::new(file);
        verify(cfg, &root, head, base)?;
        let started = SystemTime::now();
        let status = Command::new(root.join(needs::path(Need::GatekeeperRun)))
            .args(["check", "--all", "--no-cache", "--base", base, "--pr-body"])
            .arg(&body)
            .current_dir(&root)
            .envs(cfg.lane_env())
            .env("GATEKEEPER_HEAD", head)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        verify(cfg, &root, head, base)?;
        ensure!(Arc::ptr_eq(&config, &self.read_cfg()?), "configuration changed");
        if status.success() {
            full_report(&root, started)?;
        }
        self.append_event(
            repo,
            None,
            "outbound-snapshot",
            "cli",
            &json!({"head_sha":head, "base_sha":base, "passed":status.success()}),
        )?;
        ensure!(
            status.success(),
            "snapshot gate failed, inspect the local Gatekeeper report"
        );
        Ok(())
    }
}
