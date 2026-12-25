pub(crate) mod check_env;
pub(crate) mod resolve;

use crate::config::{ProviderKind, RepoConfig};
use crate::model::is_forbidden_head_branch;
use crate::process::Stopped;
use anyhow::{anyhow, ensure, Context, Result};
use resolve::{Merging, Prepared, Slot};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct WorktreePaths {
    pub bare: PathBuf,
    pub worktree: PathBuf,
}

pub(crate) const FETCH_BRANCHES: &str = "+refs/heads/*:refs/remotes/origin/*";

pub(crate) fn git_with_auth(cfg: &RepoConfig, args: &[&str], cwd: Option<&Path>) -> Result<String> {
    git_with_stdin(cfg, args, cwd, Stdio::null())
}

pub(crate) fn git_command(cfg: &RepoConfig) -> Result<Command> {
    let mut cmd = Command::new("git");
    if cfg.provider == ProviderKind::Forgejo {
        if let Some(tok) = cfg.load_token()? {
            cmd.arg("-c")
                .arg(format!("http.extraHeader=Authorization: token {tok}"));
        }
    }
    Ok(cmd)
}

fn git_with_stdin(cfg: &RepoConfig, args: &[&str], cwd: Option<&Path>, stdin: Stdio) -> Result<String> {
    let mut cmd = git_command(cfg)?;
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd.stdin(stdin).output().context("running git")?;
    if !out.status.success() {
        return Err(anyhow!(
            "git {} failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub(crate) fn bare_repo_path(work_dir: &Path, repo_name: &str) -> PathBuf {
    work_dir.join(repo_name).join("repo.git")
}

pub fn ensure_bare(work_dir: &Path, repo_name: &str, cfg: &RepoConfig) -> Result<PathBuf> {
    let bare = bare_repo_path(work_dir, repo_name);
    if !bare.exists() {
        if let Some(parent) = bare.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let url = cfg.resolved_clone_url();
        let bare_s = bare.to_string_lossy().into_owned();
        git_with_auth(cfg, &["clone", "--bare", &url, &bare_s], None)?;
    }
    drop(git_with_auth(
        cfg,
        &["fetch", "--prune", "origin", FETCH_BRANCHES],
        Some(&bare),
    ));
    ensure_lane_excludes(&bare);
    Ok(bare)
}

/// Prepare an issue checkout under exclusive access. Drive also checks Shed immediately before a repair.
pub fn ensure_issue_worktree(
    work_dir: &Path,
    repo_name: &str,
    cfg: &RepoConfig,
    issue: u64,
    branch: &str,
) -> Result<WorktreePaths> {
    prepare_issue(work_dir, repo_name, cfg, issue, branch, |_, _| Ok(())).map(|(paths, _)| paths)
}

pub(crate) fn broken_checkout(wt: &Path, bare: &Path) -> Result<bool> {
    let meta = match wt.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    if !meta.is_dir() {
        anyhow::bail!("expected a real worktree directory at {}", wt.display());
    }
    let marker = wt.join(".git");
    if marker.is_symlink() {
        anyhow::bail!("refusing a symlinked Git pointer at {}", wt.display());
    }
    if !marker.try_exists()? {
        return Ok(true);
    }
    let output = Command::new("git")
        .current_dir(wt)
        .env("LC_ALL", "C")
        .args([
            "rev-parse",
            "--is-inside-work-tree",
            "--path-format=absolute",
            "--git-common-dir",
            "--show-toplevel",
            "--absolute-git-dir",
        ])
        .output()?;
    if !output.status.success() {
        let msg = String::from_utf8_lossy(&output.stderr);
        if msg.contains("not a git repository")
            || msg.contains("invalid gitfile format")
            || msg.contains("gitfile does not point to a valid repository")
        {
            return Ok(true);
        }
        anyhow::bail!("cannot verify worktree {}: {}", wt.display(), msg.trim());
    }
    let stdout = String::from_utf8(output.stdout)?;
    let mut lines = stdout.lines();
    let root = wt.canonicalize()?;
    let common = bare.canonicalize()?;
    let (inside, git_common, toplevel, git_dir) = (lines.next(), lines.next(), lines.next(), lines.next());
    let Some(admin) = git_dir
        .map(Path::new)
        .filter(|p| p.starts_with(common.join("worktrees")))
    else {
        anyhow::bail!("refusing unrelated checkout at {}", wt.display());
    };
    let registered = std::fs::read_to_string(admin.join("gitdir"))?;
    if inside != Some("true")
        || git_common.map(Path::new) != Some(&common)
        || toplevel.map(Path::new) != Some(&root)
        || Path::new(registered.trim_end()).canonicalize()? != marker.canonicalize()?
    {
        anyhow::bail!("refusing unrelated checkout at {}", wt.display());
    }
    Ok(false)
}

fn registered_index(bare: &Path, wt: &Path) -> Result<Option<PathBuf>> {
    let registrations = bare.join("worktrees");
    if !registrations.try_exists()? {
        return Ok(None);
    }
    let root = wt.canonicalize()?;
    let mut found = None;
    for item in std::fs::read_dir(registrations)? {
        let entry = item?;
        let admin = entry.path();
        if !entry.file_type()?.is_dir() || !admin.join("gitdir").is_file() {
            continue;
        }
        let backlink = admin.join(std::fs::read_to_string(admin.join("gitdir"))?.trim_end());
        let owner = backlink.parent().and_then(|p| p.canonicalize().ok());
        if !backlink.ends_with(".git") || owner.as_ref() != Some(&root) {
            continue;
        }
        if admin.join("locked").try_exists()? || admin.join("index.lock").try_exists()? {
            anyhow::bail!("worktree repair deferred while {} is locked", wt.display());
        }
        let index = admin.join("index");
        if index.try_exists()? {
            if found.is_some() || !index.symlink_metadata()?.is_file() {
                anyhow::bail!("ambiguous worktree index for {}", wt.display());
            }
            found = Some(index);
        }
    }
    Ok(found)
}

fn save_index(cfg: &RepoConfig, bare: &Path, index: &Path, dir: &Path, name: &str) -> Result<()> {
    let copy = dir.join("index");
    std::fs::copy(index, &copy)?;
    let tree = Command::new("git")
        .current_dir(bare)
        .env("GIT_INDEX_FILE", copy.canonicalize()?)
        .arg("write-tree")
        .output()?;
    if tree.status.success() {
        let backup = format!("refs/drover/{name}-index");
        let sha = String::from_utf8(tree.stdout)?;
        git_with_auth(cfg, &["update-ref", &backup, sha.trim(), ""], Some(bare))?;
    }
    Ok(())
}

fn save_checkout(cfg: &RepoConfig, wt: &Path, bare: &Path, issue: u64, branch: &str) -> Result<PathBuf> {
    let index = registered_index(bare, wt)?;
    for n in 1_u64.. {
        let name = format!("recovered-{issue}-{n}");
        let dir = wt.with_file_name(&name);
        match std::fs::create_dir(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            result => result?,
        }
        if let Some(index) = &index {
            save_index(cfg, bare, index, &dir, &name)?;
        }
        let local = format!("refs/heads/{branch}");
        if let Ok(sha) = git_with_auth(cfg, &["rev-parse", "--verify", &local], Some(bare)) {
            let backup = format!("refs/drover/{name}");
            git_with_auth(cfg, &["update-ref", &backup, sha.trim(), ""], Some(bare))?;
        }
        let saved = dir.join("checkout");
        std::fs::rename(wt, &saved)?;
        git_with_auth(cfg, &["worktree", "prune"], Some(bare))?;
        return Ok(saved);
    }
    anyhow::bail!("no free recovery directory for {}", wt.display())
}

fn movable(cfg: &RepoConfig, wt: &Path, bare: &Path, local: &str, remote: &str) -> bool {
    broken_checkout(wt, bare).is_ok_and(|broken| !broken)
        && is_dirty(cfg, wt).is_ok_and(|dirty| !dirty)
        && pending_operation(cfg, wt).is_ok_and(|marker| marker.is_none())
        && unpushed_commits(cfg, wt, local).is_ok_and(|kept| !kept)
        && git_with_auth(cfg, &["rev-parse", "--verify", remote], Some(wt)).is_ok()
}

fn creatable(cfg: &RepoConfig, wt: &Path, bare: &Path, local: &str, saved: Option<&Path>) -> Result<()> {
    let backup = saved
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .map(|name| format!("refs/drover/{}", name.to_string_lossy()));
    let local_ref = format!("refs/heads/{local}");
    ensure!(
        !ahead_of_remotes(cfg, bare, &[&local_ref], backup.as_deref())?,
        "local branch {local} in {} has commits no remote has; preserve them before rebuilding {}",
        bare.display(),
        wt.display()
    );
    ensure!(!wt.try_exists()?, "{} appeared during preparation", wt.display());
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    Repair,
    Move,
    Create,
}

pub(crate) fn prepare_issue(
    work_dir: &Path,
    repo_name: &str,
    cfg: &RepoConfig,
    issue: u64,
    branch: &str,
    before_change: impl Fn(&Path, Change) -> Result<()>,
) -> Result<(WorktreePaths, Option<PathBuf>)> {
    let bare = ensure_bare(work_dir, repo_name, cfg)?;
    let wt = work_dir.join(repo_name).join(format!("issue-{issue}"));
    let remote_branch = if branch.starts_with("origin/") {
        branch.to_string()
    } else {
        format!("origin/{branch}")
    };
    let local_branch = branch.strip_prefix("origin/").unwrap_or(branch);
    let base_ref = format!("origin/{}", cfg.integration);

    let mut saved = None;
    if broken_checkout(&wt, &bare)? {
        before_change(&wt, Change::Repair)?;
        saved = Some(save_checkout(cfg, &wt, &bare, issue, local_branch)?);
    }
    if wt.try_exists()? {
        let movable = || movable(cfg, &wt, &bare, local_branch, &remote_branch);
        if movable() {
            before_change(&wt, Change::Move)?;
            if movable() {
                drop(git_with_auth(
                    cfg,
                    &["checkout", "-B", local_branch, &remote_branch],
                    Some(&wt),
                ));
            }
        }
    } else {
        let wt_s = wt.to_string_lossy().into_owned();
        let start = if git_with_auth(cfg, &["rev-parse", "--verify", &remote_branch], Some(&bare)).is_ok() {
            remote_branch.clone()
        } else if git_with_auth(cfg, &["rev-parse", "--verify", &base_ref], Some(&bare)).is_ok() {
            base_ref
        } else {
            cfg.integration.clone()
        };
        let creatable = || creatable(cfg, &wt, &bare, local_branch, saved.as_deref());
        creatable()?;
        before_change(&wt, Change::Create)?;
        creatable()?;
        let add = git_with_auth(
            cfg,
            &["worktree", "add", "-B", local_branch, &wt_s, &start],
            Some(&bare),
        );
        if add.is_err() {
            git_with_auth(cfg, &["worktree", "add", "--detach", &wt_s, &start], Some(&bare))?;
        }
    }
    configure_lane_hygiene(&bare, &wt);
    Ok((WorktreePaths { bare, worktree: wt }, saved))
}

pub(crate) fn remote_head(work_dir: &Path, repo_name: &str, cfg: &RepoConfig, branch: &str) -> Result<Option<String>> {
    let bare = ensure_bare(work_dir, repo_name, cfg)?;
    let refname = format!("refs/heads/{branch}");
    let out = git_with_auth(cfg, &["ls-remote", "origin", &refname], Some(&bare))?;
    Ok(out
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .find(|(_, r)| r.trim() == refname)
        .map(|(sha, _)| sha.trim().to_string()))
}

pub(crate) fn delete_remote_branch(work_dir: &Path, repo_name: &str, cfg: &RepoConfig, branch: &str) -> Result<()> {
    if remote_head(work_dir, repo_name, cfg, branch)?.is_none() {
        return Ok(());
    }
    push_delete(cfg, &ensure_bare(work_dir, repo_name, cfg)?, branch)
}

pub(crate) fn push_delete(cfg: &RepoConfig, bare: &Path, branch: &str) -> Result<()> {
    if is_forbidden_head_branch(branch, &cfg.integration) {
        anyhow::bail!("refused to delete protected branch `{branch}`");
    }
    let full = format!("refs/heads/{branch}");
    git_with_auth(cfg, &["push", "origin", "--delete", &full], Some(bare))?;
    Ok(())
}

#[must_use]
pub(crate) fn job_worktree_dir(job: &str) -> String {
    let safe: String = job
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("job-{safe}")
}

pub(crate) fn ensure_job_worktree(
    work_dir: &Path,
    repo_name: &str,
    cfg: &RepoConfig,
    job: &str,
) -> Result<WorktreePaths> {
    let bare = ensure_bare(work_dir, repo_name, cfg)?;
    let wt = work_dir.join(repo_name).join(job_worktree_dir(job));
    let base_ref = format!("origin/{}", cfg.integration);
    if wt.exists() {
        let clean = is_dirty(cfg, &wt).is_ok_and(|dirty| !dirty);
        if clean {
            drop(git_with_auth(cfg, &["checkout", "--detach", &base_ref], Some(&wt)));
        }
    } else {
        let wt_s = wt.to_string_lossy().into_owned();
        let start = if git_with_auth(cfg, &["rev-parse", "--verify", &base_ref], Some(&bare)).is_ok() {
            base_ref
        } else {
            cfg.integration.clone()
        };
        git_with_auth(cfg, &["worktree", "add", "--detach", &wt_s, &start], Some(&bare))?;
    }
    configure_lane_hygiene(&bare, &wt);
    Ok(WorktreePaths { bare, worktree: wt })
}

fn configure_lane_hygiene(bare: &Path, wt: &Path) {
    let claude_dir = wt.join(".claude");
    let settings_path = claude_dir.join("settings.local.json");
    if crate::git_push::is_plain_inside(wt, &settings_path) && std::fs::create_dir_all(&claude_dir).is_ok() {
        let mut obj = std::fs::read_to_string(&settings_path)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&s).ok())
            .unwrap_or_default();
        obj.insert("includeCoAuthoredBy".into(), serde_json::Value::Bool(false));
        if let Ok(text) = serde_json::to_string_pretty(&obj) {
            drop(std::fs::write(&settings_path, format!("{text}\n")));
        }
    }
    ensure_lane_excludes(bare);
}

fn ensure_lane_excludes(bare: &Path) {
    let exclude = bare.join("info").join("exclude");
    if let Some(parent) = exclude.parent() {
        drop(std::fs::create_dir_all(parent));
    }
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    let missing: Vec<&str> = LANE_LOCAL_FILES
        .iter()
        .copied()
        .filter(|f| !existing.lines().any(|l| l.trim() == *f))
        .collect();
    if !missing.is_empty() {
        let mut next = existing;
        if !next.is_empty() && !next.ends_with('\n') {
            next.push('\n');
        }
        for f in missing {
            next.push_str(f);
            next.push('\n');
        }
        drop(std::fs::write(&exclude, next));
    }
}

const LANE_LOCAL_FILES: [&str; 3] = [
    ".claude/settings.local.json",
    crate::drive::LANE_PR_BODY,
    "skills/system/run-workflow/",
];

pub(crate) fn merge_parent(cfg: &RepoConfig, cwd: &Path) -> Result<Option<String>> {
    let name = git_with_auth(cfg, &["rev-parse", "--git-path", "MERGE_HEAD"], Some(cwd))?;
    let path = cwd.join(name.trim_end());
    match std::fs::read_to_string(path) {
        Ok(parent) => Ok(Some(parent.trim_end().to_owned())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn is_dirty(cfg: &RepoConfig, cwd: &Path) -> Result<bool> {
    Ok(!edited_files(cfg, cwd)?.is_empty() || merge_parent(cfg, cwd)?.is_some())
}

pub(crate) fn edited_files(cfg: &RepoConfig, cwd: &Path) -> Result<Vec<String>> {
    let lane_body = format!(":(top,exclude){}", crate::drive::LANE_PR_BODY);
    let gate_dir = format!(":(top,exclude){}", crate::drive::GATE_PR_BODY_DIR);
    let args = [
        "status",
        "--porcelain",
        "--no-renames",
        "-z",
        "--",
        ":/",
        lane_body.as_str(),
        gate_dir.as_str(),
    ];
    let status = git_with_auth(cfg, &args, Some(cwd))?;
    Ok(status
        .split_terminator('\0')
        .map(|line| line.get(3..).unwrap_or(line).to_owned())
        .collect())
}

fn untracked_files(cfg: &RepoConfig, cwd: &Path) -> Result<String> {
    let gate_dir = format!(":(top,exclude){}", crate::drive::GATE_PR_BODY_DIR);
    let args = [
        "ls-files",
        "--others",
        "--exclude-standard",
        "-z",
        "--",
        ":/",
        &gate_dir,
    ];
    git_with_auth(cfg, &args, Some(cwd))
}

const INDEX_LOCK: &str = "index.lock";
const PENDING_OPERATIONS: [&str; 7] = [
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-apply",
    "rebase-merge",
    "sequencer",
    "BISECT_START",
    INDEX_LOCK,
];

pub(crate) fn pending_operation(cfg: &RepoConfig, cwd: &Path) -> Result<Option<&'static str>> {
    let mut args = vec!["rev-parse"];
    for marker in PENDING_OPERATIONS {
        args.extend(["--git-path", marker]);
    }
    let paths = git_with_auth(cfg, &args, Some(cwd))?;
    let paths: Vec<&str> = paths.lines().collect();
    ensure!(
        paths.len() == PENDING_OPERATIONS.len(),
        "cannot resolve Git operation markers"
    );
    for (marker, path) in PENDING_OPERATIONS.into_iter().zip(paths) {
        if cwd.join(path).try_exists()? {
            return Ok(Some(marker));
        }
    }
    Ok(None)
}

pub(crate) fn unpushed_commits(cfg: &RepoConfig, cwd: &Path, branch: &str) -> Result<bool> {
    let name = format!("refs/heads/{branch}");
    ahead_of_remotes(cfg, cwd, &["HEAD", &name], None)
}

pub(crate) fn unpublished_branch(cfg: &RepoConfig, dir: &Path, branch: &str) -> Result<bool> {
    ahead_of_remotes(cfg, dir, &[&format!("refs/heads/{branch}")], None)
}

pub(crate) fn unpushed_commit_times(cfg: &RepoConfig, cwd: &Path) -> Result<Vec<i64>> {
    git_with_auth(cfg, &["log", "--format=%ct", "HEAD", "--not", "--remotes"], Some(cwd))?
        .lines()
        .map(|line| line.trim().parse().map_err(Into::into))
        .collect()
}

fn ahead_of_remotes(cfg: &RepoConfig, dir: &Path, refs: &[&str], also: Option<&str>) -> Result<bool> {
    let exists = |name: &str| -> Result<bool> {
        if name == "HEAD" {
            return Ok(true);
        }
        let tip = git_with_auth(cfg, &["for-each-ref", "--format=%(objectname)", name], Some(dir))?;
        Ok(!tip.trim().is_empty())
    };
    let mut args = vec!["rev-list", "--count"];
    for name in refs {
        if exists(name)? {
            args.push(name);
        }
    }
    if args.len() == 2 {
        return Ok(false);
    }
    args.extend(["--not", "--remotes"]);
    if let Some(name) = also.filter(|name| exists(name).unwrap_or(false)) {
        args.push(name);
    }
    let ahead = git_with_auth(cfg, &args, Some(dir))?;
    Ok(ahead.trim() != "0")
}

pub(crate) fn checked_out_head(cfg: &RepoConfig, cwd: &Path) -> Result<String> {
    let sha = git_with_auth(cfg, &["rev-parse", "--verify", "HEAD"], Some(cwd))?;
    Ok(sha.trim().to_string())
}

pub(crate) fn run_repo_check(cfg: &RepoConfig, cwd: &Path, check_cmd: &str) -> Result<(bool, String)> {
    let permit = cfg.command_pool.as_ref().map(|pool| pool.job("job")).transpose()?;
    let lease = permit.as_ref().map(crate::heavy::commands::Permit::lease);
    let (ok, tail) = run_check_command_leased(cwd, check_cmd, &cfg.lane_env(), lease, None)?;
    Ok((ok, cfg.scrub(&tail)))
}

pub(crate) fn run_repo_command_stdout(cfg: &RepoConfig, cwd: &Path, cmd: &str) -> Result<(bool, String, String)> {
    let permit = cfg.command_pool.as_ref().map(|pool| pool.job("job")).transpose()?;
    let lease = permit.as_ref().map(crate::heavy::commands::Permit::lease);
    let (code, stdout, tail) = run_shell_command(cwd, cmd, &cfg.lane_env(), lease, &Bounds::default())?;
    Ok((code == Some(0), stdout, cfg.scrub(&tail)))
}

const CHECK_PATH_ENV: &str = "DROVER_CHECK_PATH";

fn check_script(check_cmd: &str) -> String {
    format!("if [ -n \"${CHECK_PATH_ENV}\" ]; then PATH=\"${CHECK_PATH_ENV}:$PATH\"; export PATH; fi\n{check_cmd}")
}

/// Run `check_cmd` under `sh -lc` in `cwd` with `env` added; whether it passed, and the last 40 output lines. The check's `PATH` starts with `env`'s `PATH` (else drover's own), whatever the login profile does to it.
pub fn run_check_command(cwd: &Path, check_cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)> {
    run_check_command_leased(cwd, check_cmd, env, None, None)
}

pub(crate) fn run_check_command_leased(
    cwd: &Path,
    check_cmd: &str,
    env: &BTreeMap<String, String>,
    lease: Option<&std::fs::File>,
    limit: Option<std::time::Duration>,
) -> Result<(bool, String)> {
    let (code, tail) = run_check_command_code(cwd, check_cmd, env, lease, &Bounds::within(limit))?;
    Ok((code == Some(0), tail))
}

#[derive(Default)]
pub(crate) struct Bounds<'a> {
    limit: Option<std::time::Duration>,
    stop: Option<&'a dyn Fn() -> bool>,
    hold: Option<&'a std::fs::File>,
}

impl Bounds<'_> {
    pub(crate) fn within(limit: Option<std::time::Duration>) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }
}

const HOLD_FD: u8 = 9;

pub(crate) fn run_check_command_code(
    cwd: &Path,
    check_cmd: &str,
    env: &BTreeMap<String, String>,
    lease: Option<&std::fs::File>,
    bounds: &Bounds<'_>,
) -> Result<(Option<i32>, String)> {
    let mut check_env = env.clone();
    let _scratch = check_env::prepare(&mut check_env, cwd)?;
    let (code, _stdout, tail) = run_shell_command(cwd, check_cmd, &check_env, lease, bounds)?;
    Ok((code, tail))
}

fn run_shell_command(
    cwd: &Path,
    cmd: &str,
    env: &BTreeMap<String, String>,
    lease: Option<&std::fs::File>,
    bounds: &Bounds<'_>,
) -> Result<(Option<i32>, String, String)> {
    let path = env.get("PATH").cloned().or_else(|| std::env::var("PATH").ok());
    let (stdin, mut script) = crate::heavy::commands::leased_shell(&check_script(cmd), lease)?;
    let held = bounds.hold.map(std::fs::File::try_clone).transpose()?;
    if held.is_some() {
        script = format!("exec {HOLD_FD}<&2 2>&1\n{script}");
    }
    let mut sh = Command::new("sh");
    sh.args(["-lc", &script])
        .envs(env)
        .envs(path.map(|p| (CHECK_PATH_ENV, p)))
        .current_dir(cwd);
    let out = match bounds.limit {
        Some(limit) => crate::process::run_holding(&mut sh, limit, stdin, held, bounds.stop.unwrap_or(&|| false)),
        None => sh.stdin(stdin).output().map_err(Into::into),
    }
    .with_context(|| format!("running check_cmd `{cmd}` in {}", cwd.display()))?;
    let tail = output_tail(&out);
    Ok((
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        tail,
    ))
}

pub(crate) fn output_tail(out: &std::process::Output) -> String {
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.is_empty() {
        combined.push('\n');
        combined.push_str(&err);
    }
    combined
        .lines()
        .rev()
        .take(40)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

/// What git knows about one PR head relative to `origin/<integration>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BranchFacts {
    /// `origin/<integration>` has commits the head lacks.
    pub behind: bool,
    /// Files the PR changes since its merge base with `origin/<integration>`.
    pub files: Vec<String>,
}

/// Result of merging `origin/<integration>` into a PR branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    Updated {
        head: String,
        files: Vec<String>,
        rebuilt: Vec<String>,
    },
    UpToDate,
    Conflict {
        files: Vec<String>,
        refused: Option<String>,
    },
    NoCapacity,
}

impl UpdateOutcome {
    pub(crate) fn ran_resolve_cmd(&self) -> bool {
        match self {
            Self::Updated { rebuilt, .. } => !rebuilt.is_empty(),
            Self::Conflict { refused, .. } => refused.is_some(),
            Self::UpToDate | Self::NoCapacity => false,
        }
    }
}

pub(crate) fn heads_merge_cleanly(work_dir: &Path, repo_name: &str, earlier: &str, later: &str) -> bool {
    if [earlier, later]
        .iter()
        .any(|head| head.parse::<drover_laws::merge::Sha>().is_err())
    {
        return false;
    }
    merge_tree(&work_dir.join(repo_name).join("repo.git"), earlier, later) == Some(0)
}

pub(crate) fn conflicts_with_integration(
    work_dir: &Path,
    repo_name: &str,
    cfg: &RepoConfig,
    head: &str,
) -> Result<bool> {
    ensure!(
        head.parse::<drover_laws::merge::Sha>().is_ok(),
        "invalid PR head `{head}`"
    );
    let bare = ensure_bare(work_dir, repo_name, cfg)?;
    let tip = format!("refs/remotes/origin/{}", cfg.integration);
    match merge_tree(&bare, &tip, head) {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => anyhow::bail!("git merge-tree could not compare {head} with {tip}"),
    }
}

pub(crate) fn changed_lines(work_dir: &Path, repo_name: &str, cfg: &RepoConfig, head: &str) -> Result<usize> {
    ensure!(
        head.parse::<drover_laws::merge::Sha>().is_ok(),
        "invalid PR head `{head}`"
    );
    let bare = ensure_bare(work_dir, repo_name, cfg)?;
    let range = format!("origin/{}...{head}", cfg.integration);
    let stat = git_with_auth(cfg, &["diff", "--numstat", "--no-renames", &range], Some(&bare))?;
    Ok(stat.lines().map(numstat_lines).fold(0, usize::saturating_add))
}

pub(crate) fn law_list_change(
    work_dir: &Path,
    repo_name: &str,
    cfg: &RepoConfig,
    head: &str,
) -> Result<Option<crate::ratchet::invariants::LawListChange>> {
    ensure!(
        head.parse::<drover_laws::merge::Sha>().is_ok(),
        "invalid PR head `{head}`"
    );
    let bare = ensure_bare(work_dir, repo_name, cfg)?;
    let tip = format!("refs/remotes/origin/{}", cfg.integration);
    crate::ratchet::lab::law_change_between(&bare, &tip, head)
}

fn numstat_lines(line: &str) -> usize {
    let mut cells = line.splitn(3, '\t');
    let mut count = || cells.next().and_then(|c| c.trim().parse::<usize>().ok()).unwrap_or(0);
    let changed = count().saturating_add(count());
    let file = cells
        .next()
        .unwrap_or_default()
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or_default();
    if LOCKFILES.contains(&file) {
        0
    } else {
        changed
    }
}

const LOCKFILES: [&str; 5] = [
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "Package.resolved",
];

fn merge_tree(dir: &Path, ours: &str, theirs: &str) -> Option<i32> {
    let git_dir = if dir.join(".git").exists() { ".git" } else { "." };
    Command::new("git")
        .current_dir(dir)
        .env("GIT_DIR", git_dir)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["merge-tree", "--write-tree", "--quiet", ours, theirs])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()
        .and_then(|status| status.code())
}

pub(crate) fn branch_facts(
    work_dir: &Path,
    repo_name: &str,
    cfg: &RepoConfig,
    heads: &[String],
) -> Result<std::collections::HashMap<String, BranchFacts>> {
    let bare = ensure_bare(work_dir, repo_name, cfg)?;
    let integration = format!("origin/{}", cfg.integration);
    let mut out = std::collections::HashMap::new();
    for head in heads {
        let Ok(count) = git_with_auth(
            cfg,
            &["rev-list", "--count", &format!("{head}..{integration}")],
            Some(&bare),
        ) else {
            continue;
        };
        let Ok(files) = git_with_auth(
            cfg,
            &["diff", "--name-only", &format!("{integration}...{head}")],
            Some(&bare),
        ) else {
            continue;
        };
        out.insert(
            head.clone(),
            BranchFacts {
                behind: count.trim().parse::<u64>().is_ok_and(|n| n > 0),
                files: non_empty_lines(&files),
            },
        );
    }
    Ok(out)
}

fn non_empty_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToString::to_string)
        .collect()
}

pub(crate) fn shared_changed_files(cfg: &RepoConfig, cwd: &Path, base: &str, head: &str) -> Vec<String> {
    let diff = |range: &str| {
        git_with_auth(
            cfg,
            &["-c", "core.quotePath=false", "diff", "--name-only", range],
            Some(cwd),
        )
        .map_or_default(|s| non_empty_lines(&s))
    };
    let base_files: std::collections::BTreeSet<String> = diff(&format!("{head}...{base}")).into_iter().collect();
    diff(&format!("{base}...{head}"))
        .into_iter()
        .filter(|f| base_files.contains(f))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn ensure_resettable(cfg: &RepoConfig, cwd: &Path, branch: &str) -> Result<()> {
    ensure!(
        !is_dirty(cfg, cwd)?,
        "worktree {} has uncommitted changes",
        cwd.display()
    );
    if let Some(marker) = pending_operation(cfg, cwd)? {
        anyhow::bail!("worktree {} has a pending Git operation ({marker})", cwd.display());
    }
    ensure!(
        !unpushed_commits(cfg, cwd, branch)?,
        "worktree {} has local commits no remote has",
        cwd.display()
    );
    Ok(())
}

fn committer(cfg: &RepoConfig, cwd: &Path) -> Vec<&'static str> {
    let is_set = |key| git_with_auth(cfg, &["config", "--get", key], Some(cwd)).is_ok_and(|s| !s.trim().is_empty());
    if is_set("user.name") && is_set("user.email") {
        Vec::new()
    } else {
        vec!["-c", "user.name=drover", "-c", "user.email=drover@localhost"]
    }
}

fn abort_merge(cfg: &RepoConfig, cwd: &Path) {
    drop(git_with_auth(cfg, &["merge", "--abort"], Some(cwd)));
}

fn start_merge(cfg: &RepoConfig, cwd: &Path, args: &[&str], stdin: Stdio) -> Result<Vec<String>> {
    let mut cmd = committer(cfg, cwd);
    cmd.extend(["merge", "--no-edit"]);
    cmd.extend(args);
    let Err(err) = git_with_stdin(cfg, &cmd, Some(cwd), stdin) else {
        return Ok(Vec::new());
    };
    let files = git_with_auth(cfg, &["diff", "--name-only", "-z", "--diff-filter=U"], Some(cwd)).unwrap_or_default();
    if files.is_empty() {
        abort_merge(cfg, cwd);
        return Err(err);
    }
    Ok(files.split_terminator('\0').map(ToString::to_string).collect())
}

pub(crate) fn merge_into_head(cfg: &RepoConfig, cwd: &Path, args: &[&str]) -> Result<Vec<String>> {
    let files = start_merge(cfg, cwd, args, Stdio::null())?;
    if !files.is_empty() {
        abort_merge(cfg, cwd);
    }
    Ok(files)
}

pub(crate) fn update_branch(cfg: &RepoConfig, cwd: &Path, branch: &str, head: &str) -> Result<UpdateOutcome> {
    let stop = &|| false;
    update_prepared(
        cfg,
        &Prepared {
            cwd,
            branch,
            head,
            stop,
        },
    )
}

pub(crate) fn update_prepared(cfg: &RepoConfig, update: &Prepared<'_>) -> Result<UpdateOutcome> {
    let Prepared {
        cwd,
        branch,
        head,
        stop,
    } = *update;
    if is_forbidden_head_branch(branch, &cfg.integration) {
        anyhow::bail!("refused to update forbidden head branch `{branch}`");
    }
    if stop() {
        return Err(Stopped.into());
    }
    ensure_resettable(cfg, cwd, branch)?;
    git_with_auth(cfg, &["checkout", "-B", branch, head], Some(cwd))?;
    let base = format!("origin/{}", cfg.integration);
    let slot = resolve::slot(cfg, cwd, &base)?;
    if matches!(slot, Slot::Full) {
        return Ok(UpdateOutcome::NoCapacity);
    }
    let merging = Merging::begin(cfg, *update)?;
    let outcome = merge_and_push(&merging, &base, &slot);
    if matches!(outcome, Ok(UpdateOutcome::Updated { .. } | UpdateOutcome::UpToDate)) {
        merging.finish()?;
    } else {
        merging.undo()?;
    }
    outcome
}

fn merge_and_push(merging: &Merging<'_>, base: &str, slot: &Slot) -> Result<UpdateOutcome> {
    let cfg = merging.cfg;
    let Prepared {
        cwd,
        branch,
        head,
        stop,
    } = merging.update;
    let shared_files = shared_changed_files(cfg, cwd, base, head);
    let msg = format!("Merge {base} into {branch}");
    let files = start_merge(cfg, cwd, &["-m", &msg, base], merging.held()?)?;
    let mut rebuilt = Vec::new();
    if !files.is_empty() {
        let resolved = cfg.resolve_cmd.as_ref().map(|cmd| merging.resolve(cmd, &files, slot));
        match resolved {
            Some(Ok(changed)) => rebuilt = changed,
            Some(Err(_)) if stop() => return Err(Stopped.into()),
            refused => {
                let refused = refused.and_then(Result::err);
                return Ok(UpdateOutcome::Conflict { files, refused });
            }
        }
    }
    let new_head = checked_out_head(cfg, cwd)?;
    if new_head.eq_ignore_ascii_case(head) {
        return Ok(UpdateOutcome::UpToDate);
    }
    merging.git(&["push", "origin", &format!("HEAD:refs/heads/{branch}")])?;
    Ok(UpdateOutcome::Updated {
        head: new_head,
        files: shared_files,
        rebuilt,
    })
}

#[cfg(test)]
mod hygiene_tests {
    use super::*;

    #[test]
    fn configure_lane_hygiene_disables_coauthored_by_and_excludes_file() -> Result<()> {
        let root = std::env::temp_dir().join(format!("drover-hygiene-test-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let bare = root.join("repo.git");
        let wt = root.join("issue-1");
        std::fs::create_dir_all(&bare)?;
        std::fs::create_dir_all(&wt)?;

        configure_lane_hygiene(&bare, &wt);
        configure_lane_hygiene(&bare, &wt);

        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(wt.join(".claude/settings.local.json"))?)?;
        assert_eq!(
            settings.get("includeCoAuthoredBy"),
            Some(&serde_json::Value::Bool(false))
        );

        let exclude = std::fs::read_to_string(bare.join("info/exclude"))?;
        for file in [
            ".claude/settings.local.json",
            ".drover/pr-body.md",
            "skills/system/run-workflow/",
        ] {
            assert_eq!(exclude.lines().filter(|l| l.trim() == file).count(), 1, "{file}");
        }
        let host_file = root.join("host.json");
        std::fs::write(&host_file, "host only")?;
        std::fs::remove_file(wt.join(".claude/settings.local.json"))?;
        std::os::unix::fs::symlink(&host_file, wt.join(".claude/settings.local.json"))?;
        configure_lane_hygiene(&bare, &wt);
        assert_eq!(
            std::fs::read_to_string(&host_file)?,
            "host only",
            "a committed link is not followed"
        );
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }
}

#[cfg(test)]
mod check_path_tests {
    use super::*;

    #[test]
    fn cleans_only_its_own_check_scratch_on_success_and_failure() -> Result<()> {
        let cwd = crate::scratch::ScratchDir::new("owner")?;
        for code in [0, 1] {
            let cmd = format!(r#"mkdir "$TMPDIR/cargo-mutants" && echo "$TMPDIR" && exit {code}"#);
            let env = BTreeMap::from([("HOME".into(), cwd.display().to_string())]);
            let (ok, tail) = run_check_command(&cwd, &cmd, &env)?;
            assert_eq!(ok, code == 0);
            let dir = Path::new(tail.trim());
            assert!(dir.is_absolute());
            assert_eq!(dir.parent(), crate::scratch::ScratchDir::for_check()?.parent());
            assert!(!dir.exists(), "{tail}");
        }
        let env = BTreeMap::from([("TMPDIR".into(), cwd.display().to_string())]);
        let (ok, _) = run_check_command(&cwd, r#"touch "$TMPDIR/owned" && exit 7"#, &env)?;
        assert!(!ok && cwd.join("owned").exists());
        Ok(())
    }

    #[test]
    fn a_check_runs_the_callers_path_first() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drover-check-path-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin)?;
        std::fs::write(bin.join("python3"), "#!/bin/sh\necho brew-python\n")?;
        let status = Command::new("chmod").arg("+x").arg(bin.join("python3")).status()?;
        assert!(status.success());

        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), format!("{}:/usr/bin:/bin", bin.display()));
        let (ok, tail) = run_check_command(&dir, "python3", &env)?;
        assert!(ok, "{tail}");
        assert_eq!(tail.trim(), "brew-python");
        let (ok, tail) = run_check_command(&dir, "exit 3", &env)?;
        assert!(!ok, "{tail}");
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }
}

#[cfg(test)]
mod job_worktree_tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> Result<String> {
        let out = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", crate::tests::test_git_config())
            .args(args)
            .current_dir(dir)
            .output()?;
        if !out.status.success() {
            return Err(anyhow!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr)));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn commit(dir: &Path, msg: &str) -> Result<String> {
        git(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                msg,
            ],
        )?;
        git(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn job_dir_names_are_safe() {
        assert_eq!(job_worktree_dir("deps-audit"), "job-deps-audit");
        assert_eq!(job_worktree_dir("../x y"), "job-___x_y");
    }

    #[test]
    fn each_job_gets_its_own_worktree_at_the_integration_head() -> Result<()> {
        let root = std::env::temp_dir().join(format!("drover-job-wt-test-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let src = root.join("src");
        std::fs::create_dir_all(&src)?;
        git(&src, &["init", "-q", "-b", "staging"])?;
        let head = commit(&src, "one")?;
        let cfg = RepoConfig {
            clone_url: Some(src.to_string_lossy().into_owned()),
            ..RepoConfig::default()
        };
        let work = root.join("work");

        let a = ensure_job_worktree(&work, "demo", &cfg, "audit")?;
        let b = ensure_job_worktree(&work, "demo", &cfg, "docs")?;
        assert_eq!(a.worktree, work.join("demo/job-audit"));
        assert_eq!(b.worktree, work.join("demo/job-docs"));
        assert!(
            !work.join("demo/issue-0").exists(),
            "jobs never use the issue-0 worktree"
        );
        assert_eq!(git(&a.worktree, &["rev-parse", "HEAD"])?, head);
        assert_eq!(git(&b.worktree, &["rev-parse", "HEAD"])?, head);

        let next = commit(&src, "two")?;
        let again = ensure_job_worktree(&work, "demo", &cfg, "audit")?;
        assert_eq!(git(&again.worktree, &["rev-parse", "HEAD"])?, next);
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn bug_202_the_law_list_is_read_from_the_commits_and_never_guessed() -> Result<()> {
        let tmp = crate::scratch::ScratchDir::new("law-list")?;
        let (src, work) = (tmp.join("src"), tmp.join("work"));
        let gates = src.join(crate::ratchet::invariants::gates_dir());
        std::fs::create_dir_all(&gates)?;
        git(&src, &["init", "-q", "-b", "staging"])?;
        let law = |file: &str, about: &str| std::fs::write(gates.join(file), format!("about = \"{about}\"\n[law]\n"));
        law("a.toml", "one")?;
        git(&src, &["add", "."])?;
        commit(&src, "base")?;
        git(&src, &["checkout", "-q", "-b", "drover/issue-9"])?;
        let same = commit(&src, "no law change")?;
        law("b.toml", "two")?;
        git(&src, &["add", "."])?;
        let head = commit(&src, "new law")?;
        git(&src, &["checkout", "-q", "staging"])?;
        law("c.toml", "three")?;
        git(&src, &["add", "."])?;
        commit(&src, "someone else's law")?;
        let mut cfg = RepoConfig {
            clone_url: Some(src.to_string_lossy().into_owned()),
            ..RepoConfig::default()
        };

        assert_eq!(law_list_change(&work, "demo", &cfg, &same)?, None);
        let change = law_list_change(&work, "demo", &cfg, &head)?.context("no change found")?;
        assert_eq!((change.added, change.removed), (vec!["two".to_string()], Vec::new()));
        for unreadable in ["--output=x", &"d".repeat(40)] {
            assert!(law_list_change(&work, "demo", &cfg, unreadable).is_err());
        }
        cfg.integration = "gone".into();
        assert!(law_list_change(&work, "demo", &cfg, &head).is_err());
        Ok(())
    }

    #[test]
    fn changed_lines_count_the_branch_alone_without_lockfiles() -> Result<()> {
        let root = std::env::temp_dir().join(format!("drover-changed-lines-test-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let src = root.join("src");
        std::fs::create_dir_all(src.join("app"))?;
        git(&src, &["init", "-q", "-b", "staging"])?;
        std::fs::write(src.join("a.txt"), "one\ntwo\nthree\n")?;
        git(&src, &["add", "."])?;
        commit(&src, "base")?;
        git(&src, &["checkout", "-q", "-b", "drover/issue-9"])?;
        std::fs::write(src.join("a.txt"), "one\n2\nthree\n")?;
        std::fs::write(src.join("b.txt"), "new\nlines\n")?;
        std::fs::write(src.join("app/pnpm-lock.yaml"), "x\n".repeat(500))?;
        git(&src, &["add", "."])?;
        let head = commit(&src, "work")?;
        git(&src, &["checkout", "-q", "staging"])?;
        std::fs::write(src.join("c.txt"), "later\n".repeat(50))?;
        git(&src, &["add", "."])?;
        commit(&src, "someone else's work")?;
        let cfg = RepoConfig {
            clone_url: Some(src.to_string_lossy().into_owned()),
            ..RepoConfig::default()
        };

        assert_eq!(changed_lines(&root.join("work"), "demo", &cfg, &head)?, 4);
        assert!(changed_lines(&root.join("work"), "demo", &cfg, "--output=x").is_err());
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }
}
