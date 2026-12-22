mod check_env;

use crate::config::{ProviderKind, RepoConfig};
use anyhow::{anyhow, ensure, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct WorktreePaths {
    pub bare: PathBuf,
    pub worktree: PathBuf,
}

pub(crate) fn git_with_auth(cfg: &RepoConfig, args: &[&str], cwd: Option<&Path>) -> Result<String> {
    let mut cmd = Command::new("git");
    if cfg.provider == ProviderKind::Forgejo {
        if let Some(tok) = cfg.load_token()? {
            cmd.arg("-c")
                .arg(format!("http.extraHeader=Authorization: token {tok}"));
        }
    }
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd.output().context("running git")?;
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

pub fn ensure_bare(work_dir: &Path, repo_name: &str, cfg: &RepoConfig) -> Result<PathBuf> {
    let bare = work_dir.join(repo_name).join("repo.git");
    if !bare.exists() {
        if let Some(parent) = bare.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let url = cfg.resolved_clone_url();
        let bare_s = bare.to_string_lossy().into_owned();
        git_with_auth(cfg, &["clone", "--bare", &url, &bare_s], None)?;
    }
    // Always refresh refs/remotes/origin/* so `origin/<integration>` and pushed PR branches exist.
    drop(git_with_auth(
        cfg,
        &["fetch", "--prune", "origin", "+refs/heads/*:refs/remotes/origin/*"],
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

/// Check the marker explicitly: otherwise git may happily answer for an enclosing repository.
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
    // A copied pointer can refer to a different issue's index in the same bare repository.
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

/// The checkout can be missing its pointer while the bare repo still has a private index.
/// Match by the backlink, never by the worktree name (Git can suffix it to avoid a collision).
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

/// Keep the raw index even when it contains unmerged entries. Pin a writable tree against Git GC.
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

/// Reserve a new sibling directory for each repair. Keep untracked and modified files out of the
/// housekeeping namespace and pin the local branch tip before `worktree add -B` could reset it.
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

/// Whether the registered checkout `wt` may move to `remote`: no edit, pending operation or commit no
/// remote has (on `HEAD` or `local`) would be lost, and the remote branch exists.
fn movable(cfg: &RepoConfig, wt: &Path, bare: &Path, local: &str, remote: &str) -> bool {
    broken_checkout(wt, bare).is_ok_and(|broken| !broken)
        && is_dirty(cfg, wt).is_ok_and(|dirty| !dirty)
        && pending_operation(cfg, wt).is_ok_and(|marker| marker.is_none())
        && unpushed_commits(cfg, wt, local).is_ok_and(|kept| !kept)
        && git_with_auth(cfg, &["rev-parse", "--verify", remote], Some(wt)).is_ok()
}

/// `worktree add -B` resets an existing local branch: refuse one holding commits that neither a remote
/// nor the backup of a just-saved checkout (`saved`, see [`save_checkout`]) has, and a checkout that appeared.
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

/// A change [`prepare_issue`] is about to make to an existing checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    /// Save a broken checkout aside and rebuild it.
    Repair,
    /// Move a clean checkout to the published branch head.
    Move,
    /// Create a missing checkout.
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
        // If worktree is clean and origin/<branch> exists, advance it to the exact pushed head. The lane
        // lookup takes time and an editor may commit or start an operation meanwhile, so check again after it.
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

/// The commit remote branch `branch` of `repo_name` points at (`git ls-remote`), or `None` when it does not exist.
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

/// Delete remote branch `branch` of `repo_name`; one that is already gone is left alone.
pub(crate) fn delete_remote_branch(work_dir: &Path, repo_name: &str, cfg: &RepoConfig, branch: &str) -> Result<()> {
    if remote_head(work_dir, repo_name, cfg, branch)?.is_none() {
        return Ok(());
    }
    let bare = ensure_bare(work_dir, repo_name, cfg)?;
    git_with_auth(cfg, &["push", "origin", "--delete", branch], Some(&bare))?;
    Ok(())
}

/// Directory name of scheduled job `job`'s worktree: `job-<job>`, with anything but `[A-Za-z0-9_-]` turned into `_`.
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

/// Scheduled job `job`'s own worktree, `<work_dir>/<repo>/job-<job>`, detached at `origin/<integration>`.
///
/// Each job gets its own directory, so jobs never share (or fight over) one checkout. A clean existing worktree is
/// moved to the latest `origin/<integration>`; a dirty one is left as the last run left it.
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
    if std::fs::create_dir_all(&claude_dir).is_ok() {
        let settings_path = claude_dir.join("settings.local.json");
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
    // Lane-local files: a committed `.drover/pr-body.md` would reach every later lane's PR body, and
    // harness-injected untracked files like `antigravity-acp`'s `skills/system/run-workflow/SKILL.md`
    // must never stall `is_dirty` or `update_branch`.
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

/// Files and directories each lane worktree keeps to itself, never committed: listed in the bare repo's `info/exclude`.
const LANE_LOCAL_FILES: [&str; 3] = [
    ".claude/settings.local.json",
    crate::drive::LANE_PR_BODY,
    "skills/system/run-workflow/",
];

/// A fully staged resolution can even have the same tree as HEAD. Never check out over its merge state.
pub(crate) fn merge_parent(cfg: &RepoConfig, cwd: &Path) -> Result<Option<String>> {
    let name = git_with_auth(cfg, &["rev-parse", "--git-path", "MERGE_HEAD"], Some(cwd))?;
    let path = cwd.join(name.trim_end());
    match std::fs::read_to_string(path) {
        Ok(parent) => Ok(Some(parent.trim_end().to_owned())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Whether worktree `cwd` has a pending merge, tracked or non-excluded untracked changes. Files drover itself
/// writes into the worktree (the lane PR body and the gatekeeper body files) never count, even without an ignore rule.
pub(crate) fn is_dirty(cfg: &RepoConfig, cwd: &Path) -> Result<bool> {
    let lane_body = format!(":(top,exclude){}", crate::drive::LANE_PR_BODY);
    let gate_dir = format!(":(top,exclude){}", crate::drive::GATE_PR_BODY_DIR);
    let args = [
        "status",
        "--porcelain",
        "--",
        ":/",
        lane_body.as_str(),
        gate_dir.as_str(),
    ];
    let status = git_with_auth(cfg, &args, Some(cwd))?;
    Ok(!status.trim().is_empty() || merge_parent(cfg, cwd)?.is_some())
}

/// Git state, besides a merge, that moving `HEAD` would cancel or corrupt.
const PENDING_OPERATIONS: [&str; 7] = [
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-apply",
    "rebase-merge",
    "sequencer",
    "BISECT_START",
    "index.lock",
];

/// The first pending non-merge operation in worktree `cwd` (see [`merge_parent`] for merges), if any.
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

/// Whether `HEAD` or local `branch` in `cwd` holds commits that no remote-tracking ref has, so
/// moving the checkout would strand them. A tip that is an ancestor of a published ref is safe.
pub(crate) fn unpushed_commits(cfg: &RepoConfig, cwd: &Path, branch: &str) -> Result<bool> {
    let name = format!("refs/heads/{branch}");
    ahead_of_remotes(cfg, cwd, &["HEAD", &name], None)
}

/// Whether local `branch` in repository `dir` (a worktree or the bare mirror) holds commits no remote has.
pub(crate) fn unpublished_branch(cfg: &RepoConfig, dir: &Path, branch: &str) -> Result<bool> {
    ahead_of_remotes(cfg, dir, &[&format!("refs/heads/{branch}")], None)
}

/// Whether any existing ref in `refs` (in repository `dir`) holds commits that no remote-tracking ref,
/// nor `also` when it exists, has. Missing refs are skipped; `HEAD` is always resolved.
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

/// Exact commit SHA currently checked out at `HEAD` in worktree `cwd`.
pub(crate) fn checked_out_head(cfg: &RepoConfig, cwd: &Path) -> Result<String> {
    let sha = git_with_auth(cfg, &["rev-parse", "--verify", "HEAD"], Some(cwd))?;
    Ok(sha.trim().to_string())
}

/// Run `cfg`'s check command `check_cmd` in `cwd` with the repo's [`RepoConfig::lane_env`]; the returned tail
/// has the repo's private names scrubbed.
pub(crate) fn run_repo_check(cfg: &RepoConfig, cwd: &Path, check_cmd: &str) -> Result<(bool, String)> {
    let permit = cfg.command_pool.as_ref().map(|pool| pool.job("job")).transpose()?;
    let lease = permit.as_ref().map(crate::heavy::commands::Permit::lease);
    let (ok, tail) = run_check_command_leased(cwd, check_cmd, &cfg.lane_env(), lease)?;
    Ok((ok, cfg.scrub(&tail)))
}

/// Run a repo job command and return `(ok, full_stdout, scrubbed_tail)` so JSONL item jobs are never truncated.
pub(crate) fn run_repo_command_stdout(cfg: &RepoConfig, cwd: &Path, cmd: &str) -> Result<(bool, String, String)> {
    let permit = cfg.command_pool.as_ref().map(|pool| pool.job("job")).transpose()?;
    let lease = permit.as_ref().map(crate::heavy::commands::Permit::lease);
    let (ok, stdout, tail) = run_shell_command(cwd, cmd, &cfg.lane_env(), lease)?;
    Ok((ok, stdout, cfg.scrub(&tail)))
}

/// The variable [`run_check_command`] hands the caller's `PATH` to its shell in.
const CHECK_PATH_ENV: &str = "DROVER_CHECK_PATH";

/// The `sh -lc` script for `check_cmd`: it first puts drover's own `PATH` (in [`CHECK_PATH_ENV`]) back in front.
/// A login shell's profile can reorder `PATH` (macOS `path_helper` moves `/usr/bin` first, so `python3` is the
/// system 3.9 without `tomllib` instead of Homebrew's), and the check must see the tools drover was started with.
fn check_script(check_cmd: &str) -> String {
    format!("if [ -n \"${CHECK_PATH_ENV}\" ]; then PATH=\"${CHECK_PATH_ENV}:$PATH\"; export PATH; fi\n{check_cmd}")
}

/// Run `check_cmd` under `sh -lc` in `cwd` with `env` added; whether it passed, and the last 40 output lines.
/// The check's `PATH` starts with `env`'s `PATH` (else drover's own), whatever the login profile does to it.
pub fn run_check_command(cwd: &Path, check_cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)> {
    run_check_command_leased(cwd, check_cmd, env, None)
}

/// [`run_check_command`] holding a heavy command lease: the check keeps a duplicate of the locked `lease` file (see
/// [`crate::heavy::commands::leased_shell`]), so the reservation lasts as long as the check and its children run,
/// even when drover itself exits first.
pub(crate) fn run_check_command_leased(
    cwd: &Path,
    check_cmd: &str,
    env: &BTreeMap<String, String>,
    lease: Option<&std::fs::File>,
) -> Result<(bool, String)> {
    // Synchronous checks (including mutation tests) can leave large copies behind on failure. Keep an explicit
    // repo TMPDIR caller-owned. Never sweep the system temp folder or change the parent process's environment.
    let mut check_env = env.clone();
    let _scratch = check_env::prepare(&mut check_env, cwd)?;
    let (ok, _stdout, tail) = run_shell_command(cwd, check_cmd, &check_env, lease)?;
    Ok((ok, tail))
}

fn run_shell_command(
    cwd: &Path,
    cmd: &str,
    env: &BTreeMap<String, String>,
    lease: Option<&std::fs::File>,
) -> Result<(bool, String, String)> {
    let path = env.get("PATH").cloned().or_else(|| std::env::var("PATH").ok());
    let (stdin, script) = crate::heavy::commands::leased_shell(&check_script(cmd), lease)?;
    let out = Command::new("sh")
        .args(["-lc", &script])
        .stdin(stdin)
        .envs(env)
        .envs(path.map(|p| (CHECK_PATH_ENV, p)))
        .current_dir(cwd)
        .output()
        .with_context(|| format!("running check_cmd `{cmd}` in {}", cwd.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut combined = stdout.clone();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.is_empty() {
        combined.push('\n');
        combined.push_str(&err);
    }
    let tail = combined
        .lines()
        .rev()
        .take(40)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    Ok((out.status.success(), stdout, tail))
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
    /// A merge commit was pushed; the PR's new head and the files modified on both the PR and integration since their
    /// merge base (empty when the two sides changed disjoint files).
    Updated { head: String, files: Vec<String> },
    /// The branch already contains `origin/<integration>`.
    UpToDate,
    /// The merge conflicted in these files and was aborted.
    Conflict { files: Vec<String> },
}

/// Probe only the bare cache populated by [`branch_facts`]. Do not fetch, check out a branch or use
/// a lane's index. A missing commit, conflict or unsupported Git leaves the review hold in place.
pub(crate) fn heads_merge_cleanly(work_dir: &Path, repo_name: &str, earlier: &str, later: &str) -> bool {
    if [earlier, later]
        .iter()
        .any(|head| head.parse::<drover_laws::merge::Sha>().is_err())
    {
        return false;
    }
    Command::new("git")
        .current_dir(work_dir.join(repo_name).join("repo.git"))
        .env("GIT_DIR", ".")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["merge-tree", "--write-tree", "--quiet", earlier, later])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Refresh `origin/*` once, then read [`BranchFacts`] for each head SHA. Heads git cannot resolve are left out.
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

/// Files modified on both `base` and `head` since their merge base (sorted, deduplicated).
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

/// Checked right before an update resets `branch`: someone may have edited, committed or started a Git
/// operation in `cwd` since routing. Any of those would be lost or cancelled by the reset.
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

/// Merge `origin/<integration>` into `branch` at `head` in the clean worktree `cwd` and push it.
/// `cwd` must come from [`ensure_issue_worktree`], which has just refreshed `origin/*`.
///
/// A merge (not a rebase) never rewrites pushed history, so no force-push is needed.
pub(crate) fn update_branch(cfg: &RepoConfig, cwd: &Path, branch: &str, head: &str) -> Result<UpdateOutcome> {
    ensure_resettable(cfg, cwd, branch)?;
    git_with_auth(cfg, &["checkout", "-B", branch, head], Some(cwd))?;
    let base = format!("origin/{}", cfg.integration);
    let shared_files = shared_changed_files(cfg, cwd, &base, head);
    let msg = format!("Merge {base} into {branch}");
    let has_name = git_with_auth(cfg, &["config", "--get", "user.name"], Some(cwd)).is_ok_and(|s| !s.trim().is_empty());
    let has_email =
        git_with_auth(cfg, &["config", "--get", "user.email"], Some(cwd)).is_ok_and(|s| !s.trim().is_empty());
    let merged = if has_name && has_email {
        git_with_auth(cfg, &["merge", "--no-edit", "-m", &msg, &base], Some(cwd))
    } else {
        git_with_auth(
            cfg,
            &[
                "-c",
                "user.name=drover",
                "-c",
                "user.email=drover@localhost",
                "merge",
                "--no-edit",
                "-m",
                &msg,
                &base,
            ],
            Some(cwd),
        )
    };
    if let Err(err) = merged {
        // NUL-delimited, so a non-ASCII name stays raw instead of Git's quoted form.
        let files =
            git_with_auth(cfg, &["diff", "--name-only", "-z", "--diff-filter=U"], Some(cwd)).unwrap_or_default();
        drop(git_with_auth(cfg, &["merge", "--abort"], Some(cwd)));
        let files: Vec<String> = files.split_terminator('\0').map(ToString::to_string).collect();
        return if files.is_empty() {
            Err(err)
        } else {
            Ok(UpdateOutcome::Conflict { files })
        };
    }
    let new_head = git_with_auth(cfg, &["rev-parse", "HEAD"], Some(cwd))?
        .trim()
        .to_string();
    if new_head.eq_ignore_ascii_case(head) {
        return Ok(UpdateOutcome::UpToDate);
    }
    git_with_auth(
        cfg,
        &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        Some(cwd),
    )?;
    Ok(UpdateOutcome::Updated {
        head: new_head,
        files: shared_files,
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

    /// A `python3` first on the caller's `PATH` is the one the check runs, even after the login profile (macOS
    /// `path_helper` puts `/usr/bin` first).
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

        // A later run moves a clean job worktree to the new integration head.
        let next = commit(&src, "two")?;
        let again = ensure_job_worktree(&work, "demo", &cfg, "audit")?;
        assert_eq!(git(&again.worktree, &["rev-parse", "HEAD"])?, next);
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }
}
