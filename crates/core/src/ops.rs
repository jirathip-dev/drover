#![allow(
    clippy::print_stderr,
    reason = "backup supervisor prints litestream backoff to stderr"
)]

use crate::config::{expand_tilde, home_dir, Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::host::anvil::AnvilHost;
use crate::repo_ctx::RepoConventions;
use crate::rethink;
use crate::service::DroverService;
use crate::shed::SpawnSpec;
use crate::worktree::{ensure_issue_worktree, run_check_command};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorSyncResult {
    pub repo: String,
    pub remote_url: String,
    pub branch: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HousekeepReport {
    pub removed_worktrees: Vec<String>,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub budget_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRunReport {
    pub repo: String,
    pub job: String,
    pub status: String,
    pub detail: String,
}

fn resolve_mirror_branches(repo_cfg: &RepoConfig, mirror_branch: &str) -> Vec<String> {
    if mirror_branch == "*" {
        let mut out = vec![repo_cfg.integration.clone()];
        if repo_cfg.integration != "main" {
            out.push("main".into());
        }
        out
    } else {
        vec![mirror_branch.to_string()]
    }
}

fn bare_branch_sha(repo_cfg: &RepoConfig, branch: &str) -> Option<String> {
    let url = repo_cfg.resolved_clone_url();
    let p = Path::new(&url);
    if !p.exists() {
        return None;
    }
    let out = Command::new("git")
        .args([
            "--git-dir",
            &url,
            "rev-parse",
            "--verify",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

fn last_mirrored_sha(svc: &DroverService, repo: &str, remote_url: &str, branch: &str) -> Option<String> {
    svc.with_store_ro(|s| {
        let evs = s.recent_events(Some(repo), 120).unwrap_or_default();
        for ev in evs {
            if ev.kind == "mirror-pushed"
                && ev.data.get("remote_url").and_then(|v| v.as_str()) == Some(remote_url)
                && ev.data.get("branch").and_then(|v| v.as_str()) == Some(branch)
            {
                return ev.data.get("sha").and_then(|v| v.as_str()).map(ToString::to_string);
            }
        }
        None
    })
    .ok()
    .flatten()
}

/// Push configured mirrors for one or all attached Anvil repos (with leak check).
pub fn sync_mirrors(svc: &DroverService, repo: Option<&str>, actor: &str) -> Result<Vec<MirrorSyncResult>> {
    let cfg_all = svc.config_snapshot()?;
    let targets: Vec<String> = match repo {
        Some(r) => {
            let _ = cfg_all.repo(r)?;
            vec![r.to_string()]
        }
        None => cfg_all.repo.keys().cloned().collect(),
    };
    let mut results = Vec::new();
    for name in targets {
        let rcfg = cfg_all.repo(&name)?;
        if rcfg.mirror.is_empty() || rcfg.provider != ProviderKind::Anvil {
            continue;
        }
        let ah = AnvilHost::from_config(rcfg)?;
        for m in &rcfg.mirror {
            for br in resolve_mirror_branches(rcfg, &m.branch) {
                let Some(head_sha) = bare_branch_sha(rcfg, &br) else {
                    continue;
                };
                if last_mirrored_sha(svc, &name, &m.remote_url, &br).as_deref() == Some(head_sha.as_str()) {
                    continue;
                }
                match ah.trigger_mirror(&m.remote_url, &br, m.leak_check) {
                    Ok(sha) => {
                        drop(svc.append_event(
                            &name,
                            None,
                            "mirror-pushed",
                            actor,
                            &json!({ "remote_url": m.remote_url, "branch": br, "sha": sha }),
                        ));
                        results.push(MirrorSyncResult {
                            repo: name.clone(),
                            remote_url: m.remote_url.clone(),
                            branch: br,
                            ok: true,
                            detail: sha,
                        });
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        drop(svc.append_event(
                            &name,
                            None,
                            "mirror-failed",
                            actor,
                            &json!({ "remote_url": m.remote_url, "branch": br, "error": msg }),
                        ));
                        results.push(MirrorSyncResult {
                            repo: name.clone(),
                            remote_url: m.remote_url.clone(),
                            branch: br,
                            ok: false,
                            detail: msg,
                        });
                    }
                }
            }
        }
    }
    Ok(results)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total: u64 = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if let Ok(meta) = std::fs::symlink_metadata(&p) {
                if meta.is_dir() {
                    stack.push(p);
                } else {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

fn mtime_secs(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

fn remove_worktree_dir(base_clone: &Path, wt: &Path) -> bool {
    if base_clone.exists() {
        drop(
            Command::new("git")
                .args([
                    "-C",
                    &base_clone.to_string_lossy(),
                    "worktree",
                    "remove",
                    "--force",
                    &wt.to_string_lossy(),
                ])
                .status(),
        );
    }
    if wt.exists() {
        drop(std::fs::remove_dir_all(wt));
    }
    if base_clone.exists() {
        drop(
            Command::new("git")
                .args(["-C", &base_clone.to_string_lossy(), "worktree", "prune"])
                .status(),
        );
    }
    !wt.exists()
}

/// Remove completed/orphaned issue worktrees and enforce `worktree_budget_gb`.
pub fn housekeep(cfg: &Config, store: &Store, actor: &str) -> Result<HousekeepReport> {
    let budget_bytes = cfg.worktree_budget_gb.saturating_mul(1024 * 1024 * 1024);
    let mut rep = HousekeepReport {
        removed_worktrees: Vec::new(),
        bytes_before: 0,
        bytes_after: 0,
        budget_bytes,
    };
    if !cfg.work_dir.exists() {
        return Ok(rep);
    }
    rep.bytes_before = dir_size_bytes(&cfg.work_dir);

    let active_entries = store.queue_list(None, false)?;
    let active_keys: HashSet<(String, u64)> = active_entries.iter().map(|e| (e.repo.clone(), e.issue)).collect();

    let mut idle_candidates: Vec<(u64, PathBuf, PathBuf)> = Vec::new();
    if let Ok(repo_dirs) = std::fs::read_dir(&cfg.work_dir) {
        for rdir in repo_dirs.flatten() {
            let repo_path = rdir.path();
            if !repo_path.is_dir() {
                continue;
            }
            let Some(repo_name) = rdir.file_name().into_string().ok() else {
                continue;
            };
            let base_clone = repo_path.join("repo.git");
            let Ok(wts) = std::fs::read_dir(&repo_path) else {
                continue;
            };
            for wt_entry in wts.flatten() {
                let wt_path = wt_entry.path();
                if !wt_path.is_dir() {
                    continue;
                }
                let Some(name) = wt_entry.file_name().into_string().ok() else {
                    continue;
                };
                if name == "repo.git" || !name.starts_with("issue-") {
                    continue;
                }
                if let Some(num_s) = name.strip_prefix("issue-") {
                    if let Ok(issue_num) = num_s.parse::<u64>() {
                        if !active_keys.contains(&(repo_name.clone(), issue_num)) {
                            if remove_worktree_dir(&base_clone, &wt_path) {
                                rep.removed_worktrees.push(format!("{repo_name}/{name}"));
                            }
                            continue;
                        }
                    }
                }
                idle_candidates.push((mtime_secs(&wt_path), base_clone.clone(), wt_path));
            }
        }
    }

    rep.bytes_after = dir_size_bytes(&cfg.work_dir);
    if budget_bytes > 0 && rep.bytes_after > budget_bytes {
        idle_candidates.sort_by_key(|(ts, _, _)| *ts);
        for (_, base_clone, wt_path) in idle_candidates {
            if rep.bytes_after <= budget_bytes {
                break;
            }
            if remove_worktree_dir(&base_clone, &wt_path) {
                rep.removed_worktrees.push(wt_path.display().to_string());
                rep.bytes_after = dir_size_bytes(&cfg.work_dir);
            }
        }
    }

    if !rep.removed_worktrees.is_empty() {
        drop(store.append_event(
            "drover",
            None,
            "housekeep",
            actor,
            &json!({
                "removed": rep.removed_worktrees.len(),
                "bytes_before": rep.bytes_before,
                "bytes_after": rep.bytes_after,
            }),
        ));
    }
    Ok(rep)
}

/// One job of a repo as `drover jobs ls` shows it: built-ins (`nightly`, `rethink`) and configured ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInfo {
    pub repo: String,
    pub job: String,
    pub kind: String,
    pub interval_secs: u64,
    pub enabled: bool,
    pub builtin: bool,
}

/// Every job of one or all repos, with built-in jobs' overrides applied.
pub fn list_jobs(cfg: &Config, repo: Option<&str>) -> Result<Vec<JobInfo>> {
    let targets: Vec<String> = match repo {
        Some(r) => vec![r.to_string()],
        None => cfg.repo.keys().cloned().collect(),
    };
    let mut out = Vec::new();
    for name in &targets {
        let rcfg = cfg.repo(name)?;
        out.push(JobInfo {
            repo: name.clone(),
            job: "nightly".into(),
            kind: "nightly".into(),
            interval_secs: 86_400,
            enabled: rcfg.local_nightly,
            builtin: true,
        });
        let rethink_job = rethink::job_config(rcfg);
        out.push(JobInfo {
            repo: name.clone(),
            job: rethink::JOB_NAME.into(),
            kind: rethink_job.kind,
            interval_secs: rethink_job.interval_secs,
            enabled: rethink_job.enabled,
            builtin: true,
        });
        for (jname, jcfg) in rcfg.job.iter().filter(|(j, _)| j.as_str() != rethink::JOB_NAME) {
            out.push(JobInfo {
                repo: name.clone(),
                job: jname.clone(),
                kind: jcfg.kind.clone(),
                interval_secs: jcfg.interval_secs,
                enabled: jcfg.enabled,
                builtin: false,
            });
        }
    }
    Ok(out)
}

fn job_is_due(store: &Store, repo: &str, job_name: &str, interval_secs: u64, force: bool) -> bool {
    if force {
        return true;
    }
    let kind = format!("job-{job_name}");
    let now = Store::now_ts();
    match store.last_job_run_ts(repo, &kind) {
        Ok(Some(ts)) => now.saturating_sub(ts) >= i64::try_from(interval_secs).unwrap_or(86_400),
        Ok(None) | Err(_) => true,
    }
}

/// Run any due `local_nightly` or configured `[repo.<r>.job.<name>]` jobs on unpaused repos.
pub fn run_due_jobs(svc: &DroverService, force: bool, repo: Option<&str>, actor: &str) -> Result<Vec<JobRunReport>> {
    let cfg_all = svc.config_snapshot()?;
    let targets: Vec<String> = match repo {
        Some(r) => {
            let _ = cfg_all.repo(r)?;
            vec![r.to_string()]
        }
        None => cfg_all.repo.keys().cloned().collect(),
    };

    let mut reports = Vec::new();
    for name in targets {
        let rcfg = cfg_all.repo(&name)?;
        if rcfg.paused && !force {
            continue;
        }

        // 1. Built-in local_nightly check
        if rcfg.local_nightly && svc.with_store_ro(|s| job_is_due(s, &name, "nightly", 86_400, force))? {
            let branch = format!("origin/{}", rcfg.integration);
            let res = (|| -> Result<(bool, String)> {
                let paths = ensure_issue_worktree(&cfg_all.work_dir, &name, rcfg, 0, &branch)?;
                let conv = RepoConventions::load(&paths.worktree);
                let cmd = rcfg
                    .nightly_cmd
                    .clone()
                    .or_else(|| {
                        conv.resolve_check_cmd(rcfg.check_cmd.as_deref(), &paths.worktree)
                            .map(|c| {
                                if c == "./.gatekeeper/run check" {
                                    "./.gatekeeper/run check --all".into()
                                } else {
                                    c
                                }
                            })
                    })
                    .unwrap_or_else(|| "true".into());
                run_check_command(&paths.worktree, &cmd)
            })();
            match res {
                Ok((true, tail)) => {
                    drop(svc.append_event(&name, None, "job-nightly", actor, &json!({ "ok": true, "tail": tail })));
                    reports.push(JobRunReport {
                        repo: name.clone(),
                        job: "nightly".into(),
                        status: "pass".into(),
                        detail: "nightly checks green".into(),
                    });
                }
                Ok((false, tail)) => {
                    drop(svc.append_event(&name, None, "job-nightly", actor, &json!({ "ok": false, "tail": tail })));
                    drop(svc.create_issue(
                        &name,
                        &format!("nightly: {name} checks failed"),
                        &format!(
                            "Automated `local_nightly` check failed on `{}`:\n\n```\n{tail}\n```",
                            rcfg.integration
                        ),
                        &["nightly".into(), "bug".into()],
                        false,
                        actor,
                    ));
                    reports.push(JobRunReport {
                        repo: name.clone(),
                        job: "nightly".into(),
                        status: "fail".into(),
                        detail: tail,
                    });
                }
                Err(e) => {
                    let msg = e.to_string();
                    drop(svc.append_event(&name, None, "job-nightly", actor, &json!({ "ok": false, "error": msg })));
                    reports.push(JobRunReport {
                        repo: name.clone(),
                        job: "nightly".into(),
                        status: "error".into(),
                        detail: msg,
                    });
                }
            }
        }

        // 2. Built-in `rethink` job (on by default; `[repo.<name>.job.rethink]` overrides it key by key).
        let rethink_job = crate::rethink::job_config(rcfg);
        if rethink_job.enabled
            && svc.with_store_ro(|s| job_is_due(s, &name, rethink::JOB_NAME, rethink_job.interval_secs, force))?
        {
            let (status, detail) = match svc.run_rethink(&name, actor) {
                // A step that failed part-way marks the run errored, so it is retried rather than waiting a day.
                Ok(rep) if !rep.errors.is_empty() => ("error".to_string(), rep.summary()),
                Ok(rep) => ("pass".to_string(), rep.summary()),
                Err(e) => ("error".to_string(), e.to_string()),
            };
            drop(svc.append_event(
                &name,
                None,
                &format!("job-{}", rethink::JOB_NAME),
                actor,
                &json!({ "kind": rethink::JOB_NAME, "status": status, "detail": detail }),
            ));
            reports.push(JobRunReport {
                repo: name.clone(),
                job: rethink::JOB_NAME.into(),
                status,
                detail,
            });
        }

        // 3. Configured `[repo.<name>.job.<jname>]` jobs
        for (jname, jcfg) in &rcfg.job {
            if !jcfg.enabled || jname == rethink::JOB_NAME {
                continue;
            }
            if !svc.with_store_ro(|s| job_is_due(s, &name, jname, jcfg.interval_secs, force))? {
                continue;
            }
            if let Some(cmd) = &jcfg.cmd {
                let branch = format!("origin/{}", rcfg.integration);
                let run_res = ensure_issue_worktree(&cfg_all.work_dir, &name, rcfg, 0, &branch)
                    .and_then(|p| run_check_command(&p.worktree, cmd));
                let (status, detail) = match run_res {
                    Ok((true, tail)) => ("pass".into(), tail),
                    Ok((false, tail)) => ("fail".into(), tail),
                    Err(e) => ("error".into(), e.to_string()),
                };
                drop(svc.append_event(
                    &name,
                    None,
                    &format!("job-{jname}"),
                    actor,
                    &json!({ "kind": jcfg.kind, "status": status, "detail": detail }),
                ));
                reports.push(JobRunReport {
                    repo: name.clone(),
                    job: jname.clone(),
                    status,
                    detail,
                });
            } else {
                let branch = format!("origin/{}", rcfg.integration);
                let prompt = jcfg.prompt.clone().unwrap_or_else(|| {
                    format!(
                        "Run scheduled `{}` job (`{}`) for repository `{name}` on `{}`. File clear, actionable Anvil issues for real findings and exit cleanly.",
                        jname, jcfg.kind, rcfg.integration
                    )
                });
                let spawn_res = ensure_issue_worktree(&cfg_all.work_dir, &name, rcfg, 0, &branch).and_then(|paths| {
                    svc.spawn_job_lane(&SpawnSpec {
                        name: format!("drv-{name}-job-{jname}"),
                        repo: name.clone(),
                        issue: 0,
                        role: jname.clone(),
                        cwd: paths.worktree,
                        agent: rcfg.agent.clone(),
                        model: rcfg.model.clone(),
                        account: rcfg.account.clone().or_else(|| cfg_all.default_account.clone()),
                        prompt,
                        env: BTreeMap::new(),
                    })
                });
                let (status, detail) = match spawn_res {
                    Ok(lane) => ("spawned".into(), lane.name),
                    Err(e) => ("error".into(), e.to_string()),
                };
                drop(svc.append_event(
                    &name,
                    None,
                    &format!("job-{jname}"),
                    actor,
                    &json!({ "kind": jcfg.kind, "status": status, "detail": detail }),
                ));
                reports.push(JobRunReport {
                    repo: name.clone(),
                    job: jname.clone(),
                    status,
                    detail,
                });
            }
        }
    }
    Ok(reports)
}

/// Generate `~/.config/drover/backup/litestream.yml` replicating `drover.db` + `extra_dbs` (e.g. `anvil.db`) to R2.
pub fn write_litestream_config(cfg: &Config) -> Result<PathBuf> {
    let b = cfg
        .backup
        .as_ref()
        .ok_or_else(|| anyhow!("no [backup] section configured in drover.toml"))?;
    let out_path = home_dir().join(".config/drover/backup/litestream.yml");
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut dbs: Vec<(PathBuf, String)> = vec![(cfg.state_db.clone(), "drover-stream".into())];
    for extra in &b.extra_dbs {
        let p = expand_tilde(extra);
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("extra").to_string();
        dbs.push((p, format!("{stem}-stream")));
    }

    let mut yml = String::from(
        "# Generated by `drover backup install`; `drover backup stream` injects R2 + SSE-C keys via env only.\ndbs:\n",
    );
    for (db_path, prefix) in dbs {
        yml.push_str(&format!(
            "  - path: \"{}\"\n    truncate-page-n: 25450\n    replica:\n      type: s3\n      bucket: \"{}\"\n      path: {}\n      endpoint: \"{}\"\n      region: auto\n      force-path-style: true\n      sync-interval: {}\n      sse-customer-algorithm: AES256\n      sse-customer-key: ${{DROVER_BACKUP_SSE_C_KEY}}\n",
            db_path.display(),
            b.bucket,
            prefix,
            b.endpoint,
            b.sync_interval,
        ));
    }
    std::fs::write(&out_path, yml)?;
    Ok(out_path)
}

/// Run `litestream replicate` with R2 and SSE-C secrets injected only in the child environment.
pub fn run_backup_stream(cfg: &Config) -> Result<()> {
    let b = cfg
        .backup
        .as_ref()
        .ok_or_else(|| anyhow!("no [backup] section configured in drover.toml"))?;
    let cfg_file = write_litestream_config(cfg)?;
    let read_secret = |p: &Path| -> Result<String> {
        let expanded = expand_tilde(p);
        let s = std::fs::read_to_string(&expanded)
            .with_context(|| format!("reading backup secret {}", expanded.display()))?;
        let t = s.trim().to_string();
        if t.is_empty() {
            return Err(anyhow!("backup secret {} is empty", expanded.display()));
        }
        Ok(t)
    };
    let access_key = read_secret(&b.access_key_file)?;
    let secret_key = read_secret(&b.secret_key_file)?;
    let ssec_key = read_secret(&b.ssec_key_file)?;

    let mut backoff = Duration::from_secs(2);
    loop {
        let status = Command::new("litestream")
            .args(["replicate", "-config", &cfg_file.to_string_lossy()])
            .env("LITESTREAM_ACCESS_KEY_ID", &access_key)
            .env("LITESTREAM_SECRET_ACCESS_KEY", &secret_key)
            .env("DROVER_BACKUP_SSE_C_KEY", &ssec_key)
            .status()
            .context("spawning litestream replicate")?;
        if status.success() {
            return Ok(());
        }
        eprintln!("litestream exited ({status}); restarting in {}s", backoff.as_secs());
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}
