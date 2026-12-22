//! Housekeeping tests (#90): orphaned `repo.git/.claude/worktrees/*` pruning, worktree budget accounting,
//! mtime-gated Xcode `DerivedData` cleanup, and `disk-warning` emission.

use super::DummyWorktree;
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::ops::{self, DiskUsage, HeldWorktree, HousekeepReport};
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

fn sh_git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", super::test_git_config())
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
        .output()?;
    if !out.status.success() {
        return Err(anyhow!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn init_bare_with_commit(_root: &Path, bare: &Path) -> Result<()> {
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
                sh_git(
                    &tpl,
                    &["init", "-q", "--bare", "-b", "staging", &origin.to_string_lossy()],
                )?;
                sh_git(&seed, &["init", "-q", "-b", "staging"])?;
                std::fs::write(seed.join(".gitignore"), "target/\n")?;
                std::fs::write(seed.join("README.md"), "hello\n")?;
                sh_git(&seed, &["add", "."])?;
                sh_git(&seed, &["commit", "-q", "-m", "init"])?;
                sh_git(&seed, &["remote", "add", "origin", &origin.to_string_lossy()])?;
                sh_git(&seed, &["push", "-q", "origin", "staging"])?;
                sh_git(
                    &tpl,
                    &[
                        "clone",
                        "-q",
                        "--bare",
                        &origin.to_string_lossy(),
                        &out_bare.to_string_lossy(),
                    ],
                )?;
                sh_git(
                    &out_bare,
                    &["fetch", "-q", "origin", "+refs/heads/*:refs/remotes/origin/*"],
                )?;
                Ok(out_bare)
            };
            build().map_err(|e| format!("{e:#}"))
        })
        .as_ref()
        .map_err(|e| anyhow!("{e}"))?;
    super::copy_dir_all(tpl_bare, bare)
}

/// Seed a real registered, clean and pushed worktree so destructive housekeeping tests exercise ownership.
pub(super) fn managed_worktree(work: &Path, repo: &str, name: &str) -> Result<PathBuf> {
    let bare = work.join(repo).join("repo.git");
    if !bare.exists() {
        std::fs::create_dir_all(work.join(repo))?;
        init_bare_with_commit(&work.join(".seed"), &bare)?;
    }
    let wt = work.join(repo).join(name);
    sh_git(
        &bare,
        &["worktree", "add", "--detach", &wt.to_string_lossy(), "origin/staging"],
    )?;
    Ok(wt)
}

fn add_claude_worktree(bare: &Path, name: &str) -> Result<PathBuf> {
    let claude_wts = bare.join(".claude/worktrees");
    std::fs::create_dir_all(&claude_wts)?;
    let wt = claude_wts.join(name);
    let wt_s = wt.to_string_lossy().into_owned();
    sh_git(bare, &["worktree", "add", "--detach", &wt_s, "origin/staging"])?;
    Ok(wt)
}

fn set_mtime(path: &Path, when: SystemTime) -> Result<()> {
    let f = std::fs::File::open(path)?;
    f.set_modified(when)?;
    Ok(())
}

fn set_tree_mtime(root: &Path, when: SystemTime) -> Result<()> {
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

fn fake_now() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

#[test]
fn housekeep_prunes_orphaned_claude_worktrees_and_counts_them_in_budget() -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("drover-hk-claude-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let work = tmp.join("work");
    let bare = work.join("demo/repo.git");
    std::fs::create_dir_all(work.join("demo"))?;
    init_bare_with_commit(&tmp, &bare)?;

    let orphan = add_claude_worktree(&bare, "agent-orphan")?;
    let live = add_claude_worktree(&bare, "agent-live")?;
    std::fs::create_dir_all(orphan.join("target"))?;
    std::fs::write(orphan.join("target/artifact.bin"), vec![b'x'; 8192])?;

    let store = Store::open_memory()?;
    let cfg = Config {
        work_dir: work.clone(),
        derived_data_max_age_hours: 0,
        ..Config::default()
    };
    let rep = ops::housekeep(&cfg, &store, std::slice::from_ref(&live), "test")?;

    assert_eq!(
        rep.removed_worktrees,
        vec!["demo/repo.git/.claude/worktrees/agent-orphan".to_string()]
    );
    assert!(rep.held.is_empty(), "clean orphan should not be held: {:?}", rep.held);
    assert!(!orphan.exists(), "orphaned subagent worktree must be removed");
    assert!(live.exists(), "live lane subagent worktree must be kept");
    assert!(
        rep.bytes_before > rep.bytes_after,
        "worktree budget calculation must include repo.git/.claude/worktrees (before={} after={})",
        rep.bytes_before,
        rep.bytes_after
    );

    let wt_list = sh_git(&bare, &["worktree", "list", "--porcelain"])?;
    assert!(!wt_list.contains("agent-orphan"), "orphan pruned from git: {wt_list}");
    assert!(
        wt_list.contains("agent-live"),
        "live worktree still registered: {wt_list}"
    );

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn housekeep_holds_dirty_unpushed_and_unreadable_claude_worktrees() -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("drover-hk-claude-hold-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let work = tmp.join("work");
    let bare = work.join("demo/repo.git");
    std::fs::create_dir_all(work.join("demo"))?;
    init_bare_with_commit(&tmp, &bare)?;

    let clean = add_claude_worktree(&bare, "agent-clean")?;
    let dirty = add_claude_worktree(&bare, "agent-dirty")?;
    let unpushed = add_claude_worktree(&bare, "agent-unpushed")?;
    let broken = bare.join(".claude/worktrees/agent-broken");
    std::fs::create_dir_all(clean.join("target"))?;
    std::fs::write(clean.join("target/build.o"), vec![b'b'; 4096])?;
    std::fs::write(dirty.join("wip.txt"), "unsaved\n")?;
    sh_git(&unpushed, &["commit", "--allow-empty", "-m", "subagent wip"])?;
    std::fs::create_dir_all(&broken)?;

    let cfg = Config {
        work_dir: work,
        derived_data_max_age_hours: 0,
        ..Config::default()
    };
    let rep = ops::housekeep(&cfg, &Store::open_memory()?, &[], "test")?;

    assert_eq!(
        rep.removed_worktrees,
        vec!["demo/repo.git/.claude/worktrees/agent-clean".to_string()]
    );
    let held = |name: &str, why: &str| HeldWorktree {
        target: format!("demo/repo.git/.claude/worktrees/{name}"),
        why: why.into(),
    };
    assert_eq!(
        rep.held,
        vec![
            held("agent-broken", "not a readable git worktree"),
            held("agent-dirty", "uncommitted changes"),
            held("agent-unpushed", "1 commit(s) not on origin"),
        ]
    );
    assert!(!clean.exists() && dirty.exists() && unpushed.exists() && broken.exists());
    let wt_list = sh_git(&bare, &["worktree", "list", "--porcelain"])?;
    assert!(!wt_list.contains("agent-clean") && wt_list.contains("agent-dirty") && wt_list.contains("agent-unpushed"));

    assert!(serde_json::to_value(&rep)?.get("held").is_some());
    assert!(serde_json::to_value(HousekeepReport::default())?.get("held").is_none());

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn housekeep_runs_standalone_git_worktree_prune_when_no_dirs_are_removed() -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("drover-hk-prune-only-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let work = tmp.join("work");
    let bare = work.join("demo/repo.git");
    std::fs::create_dir_all(work.join("demo"))?;
    init_bare_with_commit(&tmp, &bare)?;

    // Register a subagent worktree and delete its directory manually so housekeep removes 0 directories,
    // exercising the standalone `git worktree prune` call.
    let dangling = add_claude_worktree(&bare, "agent-dangling")?;
    std::fs::remove_dir_all(&dangling)?;
    let before_list = sh_git(&bare, &["worktree", "list", "--porcelain"])?;
    assert!(
        before_list.contains("agent-dangling"),
        "precondition: dangling metadata must exist before housekeep: {before_list}"
    );

    let store = Store::open_memory()?;
    let cfg = Config {
        work_dir: work.clone(),
        derived_data_max_age_hours: 0,
        ..Config::default()
    };
    let rep = ops::housekeep(&cfg, &store, &[], "test")?;
    assert!(
        rep.removed_worktrees.is_empty(),
        "no worktree dirs should be removed: {:?}",
        rep.removed_worktrees
    );

    let after_list = sh_git(&bare, &["worktree", "list", "--porcelain"])?;
    assert!(
        !after_list.contains("agent-dangling"),
        "dangling metadata must be pruned by standalone git worktree prune: {after_list}"
    );

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn housekeep_skips_subagent_worktrees_during_shed_outage() -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("drover-hk-shed-outage-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let work = tmp.join("work");
    let bare = work.join("demo/repo.git");
    let completed_issue = managed_worktree(&work, "demo", "issue-99")?;

    let in_use = add_claude_worktree(&bare, "agent-in-use")?;

    let host = FakeHost::new();
    let lanes = Arc::new(FakeLaneRunner::new());
    lanes.with_state(|s| s.fail_list = true)?;
    let mut repos = BTreeMap::new();
    let _ = repos.insert(
        "demo".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "example/demo".into(),
            ..RepoConfig::default()
        },
    );
    let cfg = Config {
        repo: repos,
        work_dir: work,
        derived_data_max_age_hours: 0,
        ..Config::default()
    };
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        lanes.clone(),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    );

    let outage_rep = svc.housekeep("test")?;
    assert_eq!(last_housekeep(&svc)?, "inventory-unavailable");
    assert!(
        in_use.exists(),
        "shed outage must not remove subagent worktrees under repo.git/.claude/worktrees"
    );
    assert_eq!(outage_rep.removed_worktrees, Vec::<String>::new());
    assert!(completed_issue.exists(), "no issue eviction without the Shed inventory");

    // Once shed recovers with no live lanes, the orphaned subagent worktree is pruned normally.
    lanes.with_state(|s| s.fail_list = false)?;
    let recovered_rep = svc.housekeep("test")?;
    assert_eq!(
        recovered_rep.removed_worktrees,
        vec![
            "demo/issue-99".to_string(),
            "demo/repo.git/.claude/worktrees/agent-in-use".to_string()
        ]
    );
    assert!(!completed_issue.exists());
    assert!(!in_use.exists());

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn housekeep_protects_recent_claude_worktree_when_parent_lane_is_live() -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("drover-hk-claude-parent-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let work = tmp.join("work");
    let bare = work.join("demo/repo.git");
    let issue_wt = work.join("demo/issue-10");
    std::fs::create_dir_all(&issue_wt)?;
    init_bare_with_commit(&tmp, &bare)?;

    let now = fake_now();
    let fresh = add_claude_worktree(&bare, "agent-fresh")?;
    let deep = add_claude_worktree(&bare, "agent-deep")?;
    let stale = add_claude_worktree(&bare, "agent-stale")?;
    // Use a gitignored path so `worktree_hold` would NOT hold `deep`; only the full-tree mtime check protects it.
    std::fs::create_dir_all(deep.join("target/a/b/c/d"))?;
    std::fs::write(deep.join("target/a/b/c/d/edit.o"), b"obj")?;
    let five_mins_ago = now
        .checked_sub(Duration::from_mins(5))
        .ok_or_else(|| anyhow!("clock underflow"))?;
    let three_hours_ago = now
        .checked_sub(Duration::from_hours(3))
        .ok_or_else(|| anyhow!("clock underflow"))?;
    set_tree_mtime(&fresh, five_mins_ago)?;
    // Deeply nested artifact is recent, while every ancestor directory and its gitdir look 3h old.
    set_tree_mtime(&deep, three_hours_ago)?;
    set_tree_mtime(&bare.join("worktrees/agent-deep"), three_hours_ago)?;
    set_mtime(&deep.join("target/a/b/c/d/edit.o"), five_mins_ago)?;
    set_tree_mtime(&stale, three_hours_ago)?;
    set_tree_mtime(&bare.join("worktrees/agent-stale"), three_hours_ago)?;

    let store = Store::open_memory()?;
    store.queue_add("demo", 10, Some("Active"), None, "test")?;
    let cfg = Config {
        work_dir: work.clone(),
        derived_data_max_age_hours: 0,
        ..Config::default()
    };
    let rep = ops::housekeep_at(&cfg, &store, Some(std::slice::from_ref(&issue_wt)), "test", now)?;

    assert_eq!(
        rep.removed_worktrees,
        vec!["demo/repo.git/.claude/worktrees/agent-stale".to_string()]
    );
    assert!(rep.held.is_empty(), "no clean worktree should be held: {:?}", rep.held);
    assert!(
        fresh.exists(),
        "recent subagent worktree kept while parent lane is live"
    );
    assert!(
        deep.exists(),
        "subagent worktree with a deeply nested recent edit kept while parent lane is live"
    );
    assert!(
        !stale.exists(),
        "stale subagent worktree pruned even while parent lane is live"
    );

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

/// A service over `work` whose only live lane runs in `lane_cwd`.
fn service_with_live_lane(work: PathBuf, lane_cwd: &Path) -> Result<DroverService> {
    let host = FakeHost::new();
    let lanes = Arc::new(FakeLaneRunner::new());
    lanes.with_state(|s| {
        s.lanes.insert(
            "drv-demo-10-impl".into(),
            crate::model::LaneInfo {
                name: "drv-demo-10-impl".into(),
                repo: Some("demo".into()),
                issue: Some(10),
                state: "running".into(),
                cwd: lane_cwd.to_string_lossy().into_owned(),
                ..crate::model::LaneInfo::default()
            },
        )
    })?;
    let repo = RepoConfig {
        provider: ProviderKind::Forgejo,
        slug: "example/demo".into(),
        ..RepoConfig::default()
    };
    let store = Store::open_memory()?;
    store.queue_add("demo", 10, Some("Active"), None, "test")?;
    Ok(DroverService::with_components(
        Config {
            repo: BTreeMap::from([("demo".to_string(), repo)]),
            work_dir: work,
            derived_data_max_age_hours: 0,
            ..Config::default()
        },
        store,
        lanes,
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    ))
}

/// The service rechecks ownership at eviction with the same activity-grace policy as the scan, so a live lane
/// elsewhere in the repository does not keep a stale subagent worktree forever.
#[test]
fn service_housekeep_prunes_stale_claude_worktree_while_parent_lane_is_live() -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("drover-hk-svc-parent-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let work = tmp.join("work");
    let bare = work.join("demo/repo.git");
    let issue_wt = work.join("demo/issue-10");
    std::fs::create_dir_all(&issue_wt)?;
    init_bare_with_commit(&tmp, &bare)?;
    let fresh = add_claude_worktree(&bare, "agent-fresh")?;
    let stale = add_claude_worktree(&bare, "agent-stale")?;
    // Long before any real clock: stale whenever the test runs. `fresh` keeps its creation time.
    set_tree_mtime(&stale, fake_now())?;
    set_tree_mtime(&bare.join("worktrees/agent-stale"), fake_now())?;

    let rep = service_with_live_lane(work, &issue_wt)?.housekeep("test")?;
    assert_eq!(
        rep.removed_worktrees,
        vec!["demo/repo.git/.claude/worktrees/agent-stale".to_string()]
    );
    assert!(
        !stale.exists(),
        "stale subagent worktree pruned while a parent lane is live"
    );
    assert!(
        fresh.exists(),
        "recent subagent worktree kept while a parent lane is live"
    );
    assert!(issue_wt.exists(), "live lane checkout kept");

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

fn write_deep_file_with_mtimes(
    root: &Path,
    rel_file: &str,
    file_mtime: SystemTime,
    dir_mtime: SystemTime,
) -> Result<()> {
    let file_path = root.join(rel_file);
    let parent = file_path
        .parent()
        .ok_or_else(|| anyhow!("missing parent for {rel_file}"))?;
    std::fs::create_dir_all(parent)?;
    std::fs::write(&file_path, b"artifact")?;
    set_mtime(&file_path, file_mtime)?;
    let mut cur = Some(parent);
    while let Some(dir) = cur {
        set_mtime(dir, dir_mtime)?;
        if dir == root {
            break;
        }
        cur = dir.parent();
    }
    Ok(())
}

#[test]
fn housekeep_prunes_stale_derived_data_and_keeps_recent_dirs() -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("drover-hk-dd-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let work = tmp.join("work");
    let dd = tmp.join("DerivedData");
    std::fs::create_dir_all(&work)?;
    std::fs::create_dir_all(&dd)?;

    let now = fake_now();
    let old_time = now
        .checked_sub(Duration::from_hours(48))
        .ok_or_else(|| anyhow!("clock underflow"))?;
    let recent_time = now
        .checked_sub(Duration::from_hours(12))
        .ok_or_else(|| anyhow!("clock underflow"))?;
    let active_time = now
        .checked_sub(Duration::from_mins(10))
        .ok_or_else(|| anyhow!("clock underflow"))?;

    let old_app = dd.join("OldApp-aaa");
    std::fs::create_dir_all(old_app.join("Build"))?;
    set_mtime(&old_app.join("Build"), old_time)?;
    set_mtime(&old_app, old_time)?;

    // Top-level dir is old, but a Build subdir was touched 10 minutes ago -> active build, must stay.
    let active_app = dd.join("ActiveBuild-bbb");
    std::fs::create_dir_all(active_app.join("Build"))?;
    set_mtime(&active_app.join("Build"), active_time)?;
    set_mtime(&active_app, old_time)?;

    let recent_app = dd.join("RecentApp-ccc");
    std::fs::create_dir_all(&recent_app)?;
    set_mtime(&recent_app, recent_time)?;

    let fresh_app = dd.join("JustNow-ddd");
    std::fs::create_dir_all(&fresh_app)?;
    set_mtime(&fresh_app, now)?;

    let hidden_old = dd.join(".hidden-old");
    std::fs::create_dir_all(&hidden_old)?;
    set_mtime(&hidden_old, old_time)?;

    let stale_file = dd.join("stale-file.txt");
    std::fs::write(&stale_file, "keep")?;
    set_mtime(&stale_file, old_time)?;

    let store = Store::open_memory()?;
    let cfg = Config {
        work_dir: work,
        derived_data_max_age_hours: 24,
        derived_data_dir: Some(dd.clone()),
        ..Config::default()
    };
    let rep = ops::housekeep_at(&cfg, &store, Some(&[]), "test", now)?;

    assert_eq!(rep.removed_derived_data, vec!["OldApp-aaa".to_string()]);
    assert!(!old_app.exists(), "stale DerivedData dir must be removed");
    assert!(
        active_app.exists(),
        "dir with recently-touched Build subdir must be kept"
    );
    assert!(recent_app.exists(), "dir younger than threshold must be kept");
    assert!(fresh_app.exists(), "fresh dir must be kept");
    assert!(hidden_old.exists(), "dotfile dir must be kept");
    assert!(stale_file.exists(), "plain files must be kept");

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn derived_data_pruning_checks_deeply_nested_file_mtimes() -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("drover-hk-dd-deep-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let dd = tmp.join("DerivedData");
    std::fs::create_dir_all(&dd)?;

    let now = fake_now();
    let old_time = now
        .checked_sub(Duration::from_hours(48))
        .ok_or_else(|| anyhow!("clock underflow"))?;
    let active_time = now
        .checked_sub(Duration::from_mins(10))
        .ok_or_else(|| anyhow!("clock underflow"))?;

    let deep_rel = "Build/Intermediates.noindex/App.build/Debug/Objects-normal/arm64/main.o";
    let stale_app = dd.join("DeepOldApp-aaa");
    write_deep_file_with_mtimes(&stale_app, deep_rel, old_time, old_time)?;

    // Every ancestor directory looks 48h old, while an incremental build wrote a deep object file 10m ago.
    let active_app = dd.join("DeepActiveBuild-bbb");
    write_deep_file_with_mtimes(&active_app, deep_rel, active_time, old_time)?;

    let removed = ops::prune_derived_data(&dd, 24, now);
    assert_eq!(removed, vec!["DeepOldApp-aaa".to_string()]);
    assert!(!stale_app.exists(), "fully stale deep DerivedData dir must be removed");
    assert!(
        active_app.exists(),
        "DerivedData dir with a deeply nested recent file must be kept"
    );

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn derived_data_pruning_respects_disable_and_one_hour_floor() -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("drover-hk-dd-floor-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp));
    let dd = tmp.join("DerivedData");
    std::fs::create_dir_all(&dd)?;

    let now = fake_now();
    let thirty_mins_ago = now
        .checked_sub(Duration::from_mins(30))
        .ok_or_else(|| anyhow!("clock underflow"))?;
    let two_hours_ago = now
        .checked_sub(Duration::from_hours(2))
        .ok_or_else(|| anyhow!("clock underflow"))?;

    let under_hour = dd.join("UnderHour-1");
    let over_hour = dd.join("OverHour-2");
    std::fs::create_dir_all(&under_hour)?;
    std::fs::create_dir_all(&over_hour)?;
    set_mtime(&under_hour, thirty_mins_ago)?;
    set_mtime(&over_hour, two_hours_ago)?;

    // 0 disables pruning completely.
    assert_eq!(ops::prune_derived_data(&dd, 0, now), Vec::<String>::new());
    assert!(over_hour.exists());

    // 1-hour threshold removes 2h-old dir, never touching <1h-old dir.
    let removed = ops::prune_derived_data(&dd, 1, now);
    assert_eq!(removed, vec!["OverHour-2".to_string()]);
    assert!(
        under_hour.exists(),
        "dir modified within last hour must never be touched"
    );
    assert!(!over_hour.exists());

    drop(std::fs::remove_dir_all(&tmp));
    Ok(())
}

#[test]
fn disk_warning_parses_df_and_emits_only_above_85_percent() -> Result<()> {
    let mac_out = "Filesystem   1024-blocks      Used Available Capacity  Mounted on\n\
                   /dev/disk3s5   482746452 370382872  68140204    86%    /System/Volumes/Data\n";
    assert_eq!(
        ops::parse_df_pk(mac_out),
        Some(DiskUsage {
            used_pct: 86,
            total_bytes: 482_746_452 * 1024,
            available_bytes: 68_140_204 * 1024,
        })
    );

    let linux_spaces = "Filesystem     1024-blocks      Used Available Capacity Mounted on\n\
                        map auto_home     1000000    910000     90000      91% /Volumes/My Drive\n";
    assert_eq!(
        ops::parse_df_pk(linux_spaces),
        Some(DiskUsage {
            used_pct: 91,
            total_bytes: 1_000_000 * 1024,
            available_bytes: 90_000 * 1024,
        })
    );
    assert_eq!(ops::parse_df_pk("header only\n"), None);

    let store = Store::open_memory()?;
    let work = Path::new("/tmp/work");

    // 85% does not exceed 85%.
    let at_threshold = DiskUsage {
        used_pct: 85,
        total_bytes: 1000,
        available_bytes: 150,
    };
    assert!(!ops::maybe_emit_disk_warning(&store, work, at_threshold, "test"));
    assert_eq!(store.recent_events(None, 10)?.len(), 0);

    // 86% exceeds 85% and emits `disk-warning`.
    let above = DiskUsage {
        used_pct: 86,
        total_bytes: 1000,
        available_bytes: 140,
    };
    assert!(ops::maybe_emit_disk_warning(&store, work, above, "test"));
    let evs = store.recent_events(None, 10)?;
    let ev = evs.first().ok_or_else(|| anyhow!("expected disk-warning event"))?;
    assert_eq!(ev.kind, "disk-warning");
    assert_eq!(ev.data.get("used_pct").and_then(serde_json::Value::as_u64), Some(86));
    assert_eq!(
        ev.data.get("threshold_pct").and_then(serde_json::Value::as_u64),
        Some(85)
    );
    assert_eq!(
        ev.data.get("available_bytes").and_then(serde_json::Value::as_u64),
        Some(140)
    );
    Ok(())
}

// A fixture owns its own Cargo paths, even when the test binary uses a shared target: a private empty HOME and
// none of the host's Cargo variables.
fn reclaim_fixture(
    cfg: &Config,
    store: crate::db::StoreAccess<'_>,
    lanes: impl FnOnce() -> Option<Vec<PathBuf>>,
    probe: impl FnMut() -> Option<DiskUsage>,
    now: SystemTime,
) -> crate::disk::Pressure {
    crate::disk::reclaim(cfg, store, lanes, probe, now, &|key| fixture_env(cfg, key))
}

fn fixture_env(cfg: &Config, key: &str) -> Option<std::ffi::OsString> {
    (key == "HOME").then(|| cfg.work_dir.with_file_name("home").into_os_string())
}

fn sweep_time() -> SystemTime {
    fake_now() + Duration::from_secs(3600)
}

fn disk_fixture(root: &Path) -> Config {
    Config {
        work_dir: root.join("work"),
        repo: BTreeMap::from([("demo".into(), RepoConfig::default())]),
        derived_data_max_age_hours: 0,
        ..Config::default()
    }
}

fn cache_fixture(cfg: &Config, name: &str) -> Result<PathBuf> {
    let wt = managed_worktree(&cfg.work_dir, "demo", name)?;
    let profile = wt.join("target/debug");
    let cache = profile.join("incremental");
    let session = cache.join("app-abc/s-xyz");
    std::fs::create_dir_all(&session)?;
    std::fs::write(profile.join(".cargo-lock"), "")?;
    std::fs::write(profile.join("libapp.rlib"), "reuse")?;
    std::fs::create_dir_all(wt.join("target/gatekeeper"))?;
    std::fs::write(wt.join("target/gatekeeper/report.json"), "keep")?;
    std::fs::write(cache.join("app-abc/s-xyz.lock"), "")?;
    std::fs::write(session.join("one.o"), "compiled")?;
    std::fs::write(session.join("dep-graph.bin"), "graph")?;
    set_tree_mtime(&cache, fake_now())?;
    Ok(wt)
}

fn space(gib: u64) -> DiskUsage {
    DiskUsage {
        available_bytes: gib << 30,
        total_bytes: 500 << 30,
        used_pct: 95,
    }
}

#[test]
fn reserve_rechecks_the_volume_and_stops_after_the_oldest_safe_cache() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-reserve")?;
    let mut cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let older = cache_fixture(&cfg, "issue-2")?;
    let newer = cache_fixture(&cfg, "issue-1")?;
    set_mtime(
        &newer.join("target/debug/incremental"),
        fake_now() + Duration::from_secs(1),
    )?;
    let mut readings = [31, 32].into_iter();
    set_mtime(
        &older.join("target/debug/incremental/app-abc/s-xyz/one.o"),
        sweep_time() - Duration::from_secs(301),
    )?;
    let result = reclaim_fixture(&cfg, db, || Some(vec![]), || readings.next().map(space), sweep_time());
    assert_eq!(result.removed, ["demo/issue-2/target/debug/incremental"]);
    assert_eq!(result.wait, None);
    assert!(readings.next().is_none());
    assert!(!older.join("target/debug/incremental").exists());
    assert_eq!(
        std::fs::read_to_string(older.join("target/gatekeeper/report.json"))?,
        "keep"
    );
    assert_eq!(
        std::fs::read_to_string(older.join("target/debug/libapp.rlib"))?,
        "reuse"
    );
    assert!(newer.join("target/debug/incremental").exists());
    let probe = || {
        Some(DiskUsage {
            total_bytes: 10 << 30,
            ..space(1)
        })
    };
    assert!(reclaim_fixture(&cfg, db, || None, probe, sweep_time()).wait.is_none());
    cfg.min_free_disk_gb = Some(2);
    let no_lanes = reclaim_fixture(&cfg, db, || None, probe, sweep_time());
    assert!(no_lanes.wait.is_some_and(|s| s.contains("inventory unavailable")));
    assert!(newer.join("target/debug/incremental").exists());
    let mut missed = [space(1)].into_iter();
    let lost = reclaim_fixture(&cfg, db, || Some(vec![]), || missed.next(), sweep_time());
    assert_eq!(lost.removed.len(), 1);
    assert!(lost.wait.is_some_and(|s| s.contains("cannot recheck")));
    assert!(reclaim_fixture(&cfg, db, || None, || None, sweep_time()).wait.is_some());
    cfg.min_free_disk_gb = Some(0);
    assert!(reclaim_fixture(&cfg, db, || None, || None, sweep_time()).wait.is_none());
    Ok(())
}

#[test]
fn pressure_keeps_a_locked_rustc_session() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("pressure-rustc-session")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let wt = cache_fixture(&cfg, "issue-3")?;
    let cache = wt.join("target/debug/incremental");
    let marker = cache.join("app-abc/s-xyz.lock");
    let lock = std::fs::File::open(&marker)?;
    lock.try_lock()?;
    let reclaim = || reclaim_fixture(&cfg, db, || Some(vec![]), || Some(space(1)), sweep_time());
    assert_eq!(reclaim().removed, Vec::<String>::new());
    assert!(marker.is_file() && cache.join("app-abc/s-xyz/one.o").is_file());
    lock.unlock()?;
    assert_eq!(reclaim().removed.len(), 1);
    assert!(!cache.exists());
    Ok(())
}

#[test]
fn pressure_keeps_debug_while_a_sibling_builds() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("pressure-other-profile")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let wt = cache_fixture(&cfg, "issue-3")?;
    let cache = wt.join("target/debug/incremental");
    let reclaim = || reclaim_fixture(&cfg, db, || Some(vec![]), || Some(space(1)), sweep_time());
    for profile in ["release", "aarch64-apple-darwin/bench"] {
        let sibling = wt.join("target").join(profile);
        std::fs::create_dir_all(&sibling)?;
        let lock = std::fs::File::create(sibling.join(".cargo-build-lock"))?;
        lock.try_lock()?;
        assert_eq!(reclaim().removed, Vec::<String>::new());
        assert!(cache.is_dir());
        lock.unlock()?;
    }
    assert_eq!(reclaim().removed.len(), 1);
    assert!(!cache.exists());
    Ok(())
}

#[test]
fn checkout_reclamation_holds_every_build_lock_until_drop() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("all-checkout-locks")?;
    let cfg = disk_fixture(&tmp);
    let wt = cache_fixture(&cfg, "issue-3")?;
    let release = wt.join("target/release");
    std::fs::create_dir_all(&release)?;
    let build = std::fs::File::create(release.join(".cargo-artifact-lock"))?;
    let session = std::fs::File::open(wt.join("target/debug/incremental/app-abc/s-xyz.lock"))?;
    let held = crate::disk::checkout_locks(&wt).ok_or_else(|| anyhow::anyhow!("idle checkout refused"))?;
    assert!(matches!(build.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
    assert!(matches!(session.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
    drop(held);
    build.try_lock()?;
    session.try_lock()?;
    Ok(())
}

#[test]
fn disk_pressure_keeps_busy_or_unverified_outputs() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-protect")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let wt = cache_fixture(&cfg, "issue-3")?;
    let cache = wt.join("target/debug/incremental");
    let assert_kept = |paths| {
        let result = reclaim_fixture(&cfg, db, || Some(paths), || Some(space(1)), sweep_time());
        assert!(result.wait.is_some() && result.removed.is_empty() && cache.exists());
    };
    assert_kept(vec![wt.join("src")]);
    let sleeping = crate::model::LaneInfo {
        state: "asleep".into(),
        repo: Some("demo".into()),
        issue: Some(3),
        ..crate::model::LaneInfo::default()
    };
    assert_kept(crate::disk::lane_paths(&cfg.work_dir, [&sleeping].into_iter()));
    for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
        let lock = std::fs::File::create(wt.join("target/debug").join(name))?;
        lock.try_lock()?;
        assert_kept(vec![]);
    }
    set_mtime(
        &cache.join("app-abc/s-xyz/one.o"),
        sweep_time() - Duration::from_secs(300),
    )?;
    assert_kept(vec![]);
    let unexpected = cache.join("app-abc/s-xyz/report.json");
    std::fs::write(&unexpected, "keep")?;
    set_tree_mtime(&cache, fake_now())?;
    assert_kept(vec![]);
    std::fs::remove_file(unexpected)?;
    set_tree_mtime(&cache, fake_now())?;
    std::fs::write(wt.join("README.md"), "local")?;
    assert_kept(vec![]);
    sh_git(&wt, &["commit", "-am", "local"])?;
    assert_kept(vec![]);
    sh_git(&wt, &["checkout", "--detach", "origin/staging"])?;
    sh_git(&wt, &["add", "-f", "target/debug/incremental/app-abc/s-xyz/one.o"])?;
    sh_git(&wt, &["commit", "-m", "track compiler file"])?;
    sh_git(&wt, &["update-ref", "refs/remotes/origin/fixture", "HEAD"])?;
    assert_kept(vec![]);
    Ok(())
}

// A tracked `Target/` differs from `target/` only in case. On a case-insensitive volume it is the very directory
// the cache lives in, and Git reports a clean checkout, so the tracked check must ignore case on every volume.
#[test]
fn pressure_keeps_a_target_tracked_under_another_case() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-icase")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let wt = cache_fixture(&cfg, "issue-3")?;
    let tracked = wt.join("Target/debug/tracked.rlib");
    std::fs::create_dir_all(tracked.parent().ok_or_else(|| anyhow!("parent"))?)?;
    std::fs::write(&tracked, "!<arch>\ntracked")?;
    sh_git(&wt, &["add", "-f", "Target/debug/tracked.rlib"])?;
    sh_git(&wt, &["commit", "-m", "track a library under another case"])?;
    sh_git(&wt, &["update-ref", "refs/remotes/origin/fixture", "HEAD"])?;
    assert_eq!(sh_git(&wt, &["status", "--porcelain"])?.trim(), "");
    assert_eq!(sh_git(&wt, &["ls-files", "--", "target/"])?.trim(), "");
    let result = reclaim_fixture(
        &cfg,
        crate::db::StoreAccess::Direct(&store),
        || Some(vec![]),
        || Some(space(1)),
        sweep_time(),
    );
    assert!(result.wait.is_some() && result.removed.is_empty());
    assert!(wt.join("target/debug/incremental").exists() && tracked.is_file());
    Ok(())
}

#[cfg(unix)]
#[test]
fn pressure_skips_linked_targets_and_links_inside_the_cache() -> Result<()> {
    use std::os::unix::fs::symlink;
    let tmp = crate::scratch::ScratchDir::new("disk-links")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let wt = cache_fixture(&cfg, "issue-1")?;
    let other = cache_fixture(&cfg, "issue-2")?;
    let shared = tmp.join("shared");
    std::fs::rename(wt.join("target"), &shared)?;
    symlink(&shared, wt.join("target"))?;
    let cache = other.join("target/debug/incremental");
    symlink(&shared, cache.join("app-abc/s-xyz/other.o"))?;
    set_tree_mtime(&cache, fake_now())?;
    let result = reclaim_fixture(
        &cfg,
        crate::db::StoreAccess::Direct(&store),
        || Some(vec![]),
        || Some(space(1)),
        sweep_time(),
    );
    assert!(result.wait.is_some() && result.removed.is_empty());
    assert!(shared.join("debug/incremental").exists() && cache.exists());
    Ok(())
}

#[test]
fn housekeep_defers_to_drive_and_protects_both_sides_of_a_ratchet() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-drive")?;
    let mut cfg = disk_fixture(&tmp);
    cfg.min_free_disk_gb = Some(u64::MAX);
    let wt = cache_fixture(&cfg, "issue-7")?;
    let base = cache_fixture(&cfg, "issue-7-ratchet-base")?;
    let lock_path = tmp.join("drive.lock");
    let lock = std::fs::File::create(&lock_path)?;
    lock.try_lock()?;
    let lanes = Arc::new(FakeLaneRunner::new());
    let svc = DroverService::with_components(
        cfg.clone(),
        Store::open_memory()?,
        lanes,
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(|_| Ok(Box::new(FakeHost::new()))),
    )
    .with_drive_lock_for_test(lock_path);
    let held = svc.housekeep_with_budget_for_test("test", 1, &mut |_| {}, &mut |_| {})?;
    assert!(held.removed_worktrees.is_empty() && held.removed_caches.is_empty());
    assert_eq!(last_housekeep(&svc)?, "busy");
    drop(lock);
    let held = ops::housekeep(&cfg, &Store::open_memory()?, &[wt.join("src")], "test")?;
    assert!(held.removed_worktrees.is_empty() && held.removed_caches.is_empty());
    for dir in [&wt, &base] {
        assert!(dir.join("target/debug/incremental").exists());
    }
    let command = std::fs::File::open(wt.join("target/debug/.cargo-lock"))?;
    command.try_lock()?;
    let held = svc.housekeep("test")?;
    assert!(wt.join("target/debug/incremental").exists());
    assert!(!base.exists());
    assert_eq!(held.removed_worktrees, ["demo/issue-7-ratchet-base"]);
    drop(command);
    let done = svc.housekeep("test")?;
    assert_eq!(done.removed_worktrees, ["demo/issue-7"]);
    assert!(!wt.exists() && !base.exists());
    Ok(())
}

#[test]
fn housekeep_holds_local_work_on_both_orphan_and_budget_paths() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-holds")?;
    let cfg = disk_fixture(&tmp);
    let dirty = managed_worktree(&cfg.work_dir, "demo", "issue-5")?;
    std::fs::write(dirty.join("untracked"), "local")?;
    let unpushed = managed_worktree(&cfg.work_dir, "demo", "issue-3-ratchet-base")?;
    sh_git(&unpushed, &["commit", "--allow-empty", "-m", "local"])?;
    let active = managed_worktree(&cfg.work_dir, "demo", "issue-4")?;
    let job = managed_worktree(&cfg.work_dir, "demo", "job-audit")?;
    std::fs::write(active.join("README.md"), "local")?;
    sh_git(&job, &["commit", "--allow-empty", "-m", "local"])?;
    let unknown = cfg.work_dir.join("demo/issue-33");
    std::fs::create_dir_all(&unknown)?;
    let store = Store::open_memory()?;
    store.queue_add("demo", 4, None, None, "test")?;
    let svc = DroverService::with_components(
        cfg,
        store,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(|_| Ok(Box::new(FakeHost::new()))),
    );
    let report = svc.housekeep_with_budget_for_test("test", 1, &mut |_| {}, &mut |_| {})?;
    assert_eq!(report.held.len(), 5, "{report:?}");
    assert_eq!(report.removed_worktrees, Vec::<String>::new());
    for wt in [dirty, unpushed, active, job, unknown] {
        assert!(wt.exists(), "lost {}", wt.display());
    }
    Ok(())
}

#[test]
fn pressure_respects_registered_lanes_and_shared_target_overrides() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-external")?;
    let mut cfg = disk_fixture(&tmp);
    let wt = cache_fixture(&cfg, "issue-14")?;
    let store = Store::open_memory()?;
    store.queue_add("demo", 14, None, None, "test")?;
    let mut row = store
        .queue_get("demo", 14)?
        .ok_or_else(|| anyhow!("missing queue row"))?;
    row.lane = Some("drv-demo-14-impl".into());
    assert!(store.queue_save_drive(&row)?);
    let sweep = |config: &Config| {
        reclaim_fixture(
            config,
            crate::db::StoreAccess::Direct(&store),
            || Some(vec![]),
            || Some(space(1)),
            sweep_time(),
        )
    };
    assert!(sweep(&cfg).wait.is_some());
    assert!(wt.join("target/debug/incremental").exists());
    row.lane = None;
    assert!(store.queue_save_drive(&row)?);
    let repo = cfg.repo.get_mut("demo").ok_or_else(|| anyhow!("missing demo repo"))?;
    repo.env.insert("CARGO_TARGET_DIR".into(), "shared".into());
    assert!(sweep(&cfg).wait.is_some());
    assert!(wt.join("target/debug/incremental").exists());
    cfg.repo.insert("demo".into(), RepoConfig::default());
    assert_eq!(sweep(&cfg).removed, ["demo/issue-14/target/debug/incremental"]);
    Ok(())
}

fn budget_service(cfg: Config, store: Store) -> DroverService {
    DroverService::with_components(
        cfg,
        store,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(|_| Ok(Box::new(FakeHost::new()))),
    )
}

#[test]
fn eviction_waits_for_a_release_or_cross_target_build() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-release")?;
    let mut cfg = disk_fixture(&tmp);
    cfg.min_free_disk_gb = Some(0);
    let wt = managed_worktree(&cfg.work_dir, "demo", "job-audit")?;
    let svc = budget_service(cfg, Store::open_memory()?);
    for profile in ["target/release", "target/wasm32-unknown-unknown/bench"] {
        std::fs::create_dir_all(wt.join(profile))?;
        let lock = wt.join(profile).join(".cargo-lock");
        std::fs::write(&lock, "")?;
        let build = std::fs::File::open(&lock)?;
        build.try_lock()?;
        let report = svc.housekeep_with_budget_for_test("test", 1, &mut |_| {}, &mut |_| {})?;
        assert!(report.removed_worktrees.is_empty(), "{profile}: {report:?}");
        assert!(wt.exists(), "{profile} build lost its checkout");
        drop(build);
        std::fs::remove_dir_all(wt.join("target"))?;
    }
    std::fs::create_dir_all(wt.join("target/release"))?;
    std::fs::write(wt.join("target/release/.cargo-lock"), "")?;
    let report = svc.housekeep_with_budget_for_test("test", 1, &mut |_| {}, &mut |_| {})?;
    assert_eq!(report.removed_worktrees.len(), 1, "{report:?}");
    assert!(!wt.exists());
    Ok(())
}

#[test]
fn eviction_waits_for_a_nested_cargo_build_without_a_root_target() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-nested")?;
    let mut cfg = disk_fixture(&tmp);
    cfg.min_free_disk_gb = Some(0);
    let wt = managed_worktree(&cfg.work_dir, "demo", "job-nested")?;
    let svc = budget_service(cfg, Store::open_memory()?);
    let profile = wt.join("backend/target/debug");
    std::fs::create_dir_all(&profile)?;
    std::fs::write(profile.join(".cargo-lock"), "")?;
    assert!(!wt.join("target").exists());
    let build = std::fs::File::open(profile.join(".cargo-lock"))?;
    build.try_lock()?;
    let report = svc.housekeep_with_budget_for_test("test", 1, &mut |_| {}, &mut |_| {})?;
    assert!(report.removed_worktrees.is_empty(), "{report:?}");
    assert!(
        profile.join(".cargo-lock").is_file(),
        "the nested build lost its checkout"
    );
    drop(build);
    let report = svc.housekeep_with_budget_for_test("test", 1, &mut |_| {}, &mut |_| {})?;
    assert_eq!(report.removed_worktrees.len(), 1, "{report:?}");
    assert!(!wt.exists());
    Ok(())
}

#[test]
fn issue_eviction_rechecks_unpublished_commits_after_the_scan() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-issue-race")?;
    let mut cfg = disk_fixture(&tmp);
    cfg.min_free_disk_gb = Some(0);
    let wt = managed_worktree(&cfg.work_dir, "demo", "issue-8")?;
    let svc = budget_service(cfg, Store::open_memory()?);
    let report = svc.housekeep_with_budget_for_test(
        "test",
        1,
        &mut |claim| {
            if claim == wt {
                drop(sh_git(claim, &["commit", "--allow-empty", "-m", "unpublished"]));
            }
        },
        &mut |_| {},
    )?;
    assert!(report.removed_worktrees.is_empty(), "{report:?}");
    assert_eq!(sh_git(&wt, &["log", "-1", "--format=%s"])?.trim(), "unpublished");
    Ok(())
}

#[cfg(unix)]
#[test]
fn linked_profile_with_an_external_build_protects_the_whole_checkout() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-linked-profile")?;
    let mut cfg = disk_fixture(&tmp);
    cfg.min_free_disk_gb = Some(0);
    let wt = managed_worktree(&cfg.work_dir, "demo", "issue-5")?;
    let build = tmp.join("private-output");
    std::fs::create_dir_all(&build)?;
    std::fs::create_dir_all(wt.join("target"))?;
    std::os::unix::fs::symlink(&build, wt.join("target/release"))?;
    let file = std::fs::File::create(build.join(".cargo-lock"))?;
    file.try_lock()?;
    let svc = budget_service(cfg, Store::open_memory()?);
    let report = svc.housekeep("test")?;
    assert_eq!(report.removed_worktrees, Vec::<String>::new());
    assert!(wt.exists() && build.join(".cargo-lock").exists());
    Ok(())
}

#[test]
fn job_eviction_rechecks_git_after_claiming_the_worktree() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-job-race")?;
    let mut cfg = disk_fixture(&tmp);
    cfg.min_free_disk_gb = Some(0);
    let wt = managed_worktree(&cfg.work_dir, "demo", "job-audit")?;
    let svc = budget_service(cfg, Store::open_memory()?);
    let job = wt.clone();
    let report = svc.housekeep_with_budget_for_test("test", 1, &mut |_| {}, &mut |claimed| {
        if claimed == job {
            drop(sh_git(claimed, &["commit", "--allow-empty", "-m", "late job commit"]));
        }
    })?;
    assert!(report.removed_worktrees.is_empty(), "{report:?}");
    assert_eq!(sh_git(&wt, &["log", "-1", "--format=%s"])?.trim(), "late job commit");
    Ok(())
}

#[test]
fn budget_trim_counts_sibling_captures_freed_with_a_checkout() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-budget-har")?;
    let mut cfg = disk_fixture(&tmp);
    cfg.min_free_disk_gb = Some(0);
    let older = managed_worktree(&cfg.work_dir, "demo", "issue-1")?;
    let newer = managed_worktree(&cfg.work_dir, "demo", "issue-2")?;
    let har = cfg.work_dir.join("demo/issue-1-har");
    std::fs::create_dir_all(&har)?;
    std::fs::write(har.join("capture.har"), vec![0_u8; 4 << 20])?;
    set_mtime(&older, fake_now())?;
    set_mtime(&newer, fake_now() + Duration::from_secs(60))?;
    let store = Store::open_memory()?;
    store.queue_add("demo", 1, None, None, "test")?;
    store.queue_add("demo", 2, None, None, "test")?;
    let budget = ops::dir_size_bytes(&cfg.work_dir).saturating_sub(2 << 20);
    let svc = budget_service(cfg, store);
    let report = svc.housekeep_with_budget_for_test("test", budget, &mut |_| {}, &mut |_| {})?;
    assert_eq!(report.removed_worktrees.len(), 1, "{report:?}");
    assert!(!older.exists() && !har.exists());
    assert!(newer.exists(), "evicted past the budget");
    assert!(report.bytes_after <= budget);
    Ok(())
}

#[test]
fn housekeeping_reports_the_disk_wait_from_the_final_free_space() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-settle")?;
    let now = fake_now();
    let dd = tmp.join("DerivedData");
    let cfg = Config {
        work_dir: tmp.join("work"),
        derived_data_max_age_hours: 24,
        derived_data_dir: Some(dd.clone()),
        ..Config::default()
    };
    let store = Store::open_memory()?;
    // Only DerivedData cleanup frees space here: the cache pass finds nothing and reports a wait.
    for (last, expect) in [
        (Some(space(100)), None),
        (
            Some(space(2)),
            Some("low disk space: 2048 MiB free, 32768 MiB reserved; no more safe idle caches"),
        ),
        (
            None,
            Some("low disk space: 1024 MiB free, 32768 MiB reserved; no more safe idle caches"),
        ),
    ] {
        let old_app = dd.join("OldApp-aaa");
        std::fs::create_dir_all(&old_app)?;
        set_mtime(&old_app, now - Duration::from_hours(48))?;
        let mut readings = vec![last, Some(space(1))];
        let rep = ops::housekeep_probed(&cfg, &store, Some(&[]), "test", now, &mut || readings.pop().flatten())?;
        assert_eq!(rep.removed_derived_data, ["OldApp-aaa"]);
        assert!(readings.is_empty(), "measured before and after cleanup");
        assert_eq!(rep.disk_wait.as_deref(), expect, "final reading {last:?}");
    }
    Ok(())
}

const LIBRARY: &str = "libdemo-0123456789abcdef.rlib";
fn library_fixture(cfg: &Config, name: &str) -> Result<PathBuf> {
    let wt = managed_worktree(&cfg.work_dir, "demo", name)?;
    let profile = wt.join("target/debug");
    let deps = profile.join("deps");
    std::fs::create_dir_all(&deps)?;
    std::fs::write(profile.join(".cargo-lock"), "")?;
    std::fs::write(deps.join(LIBRARY), b"!<arch>\ncompiled")?;
    std::fs::write(
        deps.join("demo-0123456789abcdef.d"),
        format!("target/debug/deps/{LIBRARY}: src/lib.rs\n"),
    )?;
    std::fs::write(deps.join("libkeep-0123456789abcdef.rlib"), b"!<arch>\nno dep-info")?;
    std::fs::write(deps.join("report.json"), "evidence")?;
    set_tree_mtime(&profile, fake_now())?;
    Ok(wt)
}

#[test]
fn host_cargo_overrides_protect_idle_libraries() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-host-env")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let library = library_fixture(&cfg, "issue-1")?
        .join("target/debug/deps")
        .join(LIBRARY);
    let home = tmp.join("cargo-home");
    std::fs::create_dir_all(&home)?;
    std::fs::write(home.join("config.toml"), "[build]\ntarget-dir = 'shared'\n")?;
    for key in [
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
        "CARGO_HOME",
    ] {
        let env = |name: &str| {
            (name == key)
                .then(|| home.clone().into_os_string())
                .or_else(|| fixture_env(&cfg, name))
        };
        let result = crate::disk::reclaim(&cfg, db, || Some(vec![]), || Some(space(1)), sweep_time(), &env);
        assert!(result.removed.is_empty() && library.is_file(), "{key}");
    }
    let result = reclaim_fixture(&cfg, db, || Some(vec![]), || Some(space(1)), sweep_time());
    assert_eq!(result.removed.len(), 1);
    assert!(!library.exists());
    Ok(())
}

// TOML lets a key be quoted, escaped, dotted or inlined. Each spelling below makes Cargo redirect its outputs or
// load more configuration, and unparseable configuration is ambiguous. Plain settings are a positive control.
#[test]
fn every_toml_spelling_of_a_cargo_redirect_protects_libraries() -> Result<()> {
    for (name, config, kept) in [
        ("escaped key", "[build]\n\"target\\u002Ddir\" = 'other'\n", true),
        ("inline table", "build = { \"build\\u002ddir\" = 'shared' }\n", true),
        ("dotted key", "build.target-dir = 'shared'\n", true),
        ("env", "[env]\n\"CARGO_BUILD_BUILD_D\\u0049R\" = 'other'\n", true),
        ("alias", "[alias]\nb = ['build', '--target-dir', 'shared']\n", true),
        ("escaped include", "\"in\\u0063lude\" = ['other.toml']\n", true),
        ("invalid", "[build\n", true),
        ("plain", "[net]\noffline = true\n", false),
    ] {
        let tmp = crate::scratch::ScratchDir::new("disk-toml")?;
        let cfg = disk_fixture(&tmp);
        let store = Store::open_memory()?;
        let db = crate::db::StoreAccess::Direct(&store);
        let library = library_fixture(&cfg, "issue-1")?
            .join("target/debug/deps")
            .join(LIBRARY);
        let cargo = tmp.join("home/.cargo");
        std::fs::create_dir_all(&cargo)?;
        std::fs::write(cargo.join("config.toml"), config)?;
        let result = reclaim_fixture(&cfg, db, || Some(vec![]), || Some(space(1)), sweep_time());
        assert_eq!(library.is_file(), kept, "{name}");
        assert_eq!(result.removed.is_empty(), kept, "{name}");
    }
    Ok(())
}

const UNIT: &str = "0123456789abcdef";
// The installed Cargo keeps each unit in `build/<package>/<hash>/` with `out/` and `fingerprint/`.
fn build_layout_fixture(cfg: &Config, name: &str) -> Result<PathBuf> {
    let wt = managed_worktree(&cfg.work_dir, "demo", name)?;
    let profile = wt.join("target/debug");
    let unit = profile.join("build/demo-lib").join(UNIT);
    let out = unit.join("out");
    std::fs::create_dir_all(&out)?;
    std::fs::create_dir_all(unit.join("fingerprint"))?;
    std::fs::write(unit.join("fingerprint/lib-demo"), "fingerprint")?;
    std::fs::write(profile.join(".cargo-lock"), "")?;
    std::fs::write(out.join(LIBRARY), b"!<arch>\ncompiled")?;
    std::fs::write(out.join(format!("libdemo-{UNIT}.rmeta")), b"rust\0\0\0meta")?;
    let mut info = String::new();
    for file in [
        LIBRARY.to_owned(),
        format!("libdemo-{UNIT}.rmeta"),
        "libdemo-1111111111111111.rlib".into(),
    ] {
        info.push_str(&format!("{}: src/lib.rs\n\n", out.join(file).display()));
    }
    std::fs::write(out.join(format!("demo-{UNIT}.d")), info)?;
    std::fs::write(out.join("libdemo-1111111111111111.rlib"), b"!<arch>\nother unit")?;
    let script = profile.join("build/demo-lib/fedcba9876543210");
    std::fs::create_dir_all(script.join("out"))?;
    std::fs::create_dir_all(script.join("fingerprint"))?;
    std::fs::write(script.join("out/build_script_build"), "binary")?;
    std::fs::create_dir_all(profile.join("build/demo-lib/aaaaaaaaaaaaaaaa/run"))?;
    std::fs::write(
        profile.join("build/demo-lib/aaaaaaaaaaaaaaaa/run/stdout"),
        "cargo:rerun-if-changed=x",
    )?;
    set_tree_mtime(&profile, fake_now())?;
    Ok(wt)
}

#[test]
fn idle_libraries_in_the_build_unit_layout_keep_out_fingerprints_and_scripts() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-build-layout")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let wt = build_layout_fixture(&cfg, "issue-1")?;
    let build = wt.join("target/debug/build/demo-lib");
    let out = build.join(UNIT).join("out");
    let report = reclaim_fixture(&cfg, db, || Some(vec![]), || Some(space(1)), sweep_time());
    assert_eq!(report.removed, ["demo/issue-1/target/debug/build"]);
    assert!(!out.join(LIBRARY).exists() && !out.join(format!("libdemo-{UNIT}.rmeta")).exists());
    for kept in [
        out.join(format!("demo-{UNIT}.d")),
        out.join("libdemo-1111111111111111.rlib"),
        build.join(UNIT).join("fingerprint/lib-demo"),
        build.join("fedcba9876543210/out/build_script_build"),
        build.join("aaaaaaaaaaaaaaaa/run/stdout"),
        wt.join("target/debug/.cargo-lock"),
    ] {
        assert!(kept.is_file(), "{}", kept.display());
    }
    assert!(out.is_dir());
    Ok(())
}

#[cfg(unix)]
#[test]
fn build_unit_layout_skips_linked_ancestors_and_locked_profiles() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-build-links")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let wt = build_layout_fixture(&cfg, "issue-1")?;
    let build = wt.join("target/debug/build");
    let elsewhere = tmp.join("elsewhere");
    std::fs::rename(build.join("demo-lib"), &elsewhere)?;
    std::os::unix::fs::symlink(&elsewhere, build.join("demo-lib"))?;
    set_mtime(&build, fake_now())?;
    let run = || reclaim_fixture(&cfg, db, || Some(vec![]), || Some(space(1)), sweep_time());
    assert!(run().removed.is_empty() && elsewhere.join(UNIT).join("out").join(LIBRARY).is_file());
    std::fs::remove_file(build.join("demo-lib"))?;
    std::fs::rename(&elsewhere, build.join("demo-lib"))?;
    set_mtime(&build, fake_now())?;
    let lock = std::fs::File::open(wt.join("target/debug/.cargo-lock"))?;
    lock.try_lock()?;
    assert_eq!(run().removed, Vec::<String>::new());
    lock.unlock()?;
    assert_eq!(run().removed, ["demo/issue-1/target/debug/build"]);
    Ok(())
}

#[test]
fn dep_info_must_name_this_exact_output() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-dep-info")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let wt = library_fixture(&cfg, "issue-1")?;
    let deps = wt.join("target/debug/deps");
    let other = cfg.work_dir.join("demo/issue-2/target/debug/deps").join(LIBRARY);
    let run = |info: String| -> Result<bool> {
        std::fs::write(deps.join("demo-0123456789abcdef.d"), info)?;
        set_tree_mtime(&wt.join("target"), fake_now())?;
        let report = reclaim_fixture(&cfg, db, || Some(vec![]), || Some(space(1)), sweep_time());
        Ok(!report.removed.is_empty())
    };
    for foreign in [
        format!("{}: src/lib.rs\n", other.display()),
        format!("other/target/debug/deps/{LIBRARY}: src/lib.rs\n"),
        format!("src/lib.rs: target/debug/deps/{LIBRARY}\n"),
        format!("debug/deps/{LIBRARY}: src/lib.rs\n"),
        format!("{}x: src/lib.rs\n", deps.join(LIBRARY).display()),
        // rustc writes an empty rule for every file it read, such as an `include_bytes!` input.
        format!("{}:\n", deps.join(LIBRARY).display()),
        format!("{}:   \n", deps.join(LIBRARY).display()),
        format!("{0}: src/lib.rs\n{0}:\n", deps.join(LIBRARY).display()),
        format!("{0}: src/lib.rs\n{0}:  \n", deps.join(LIBRARY).display()),
        format!(
            "target/debug/deps/libother-0123456789abcdef.rmeta: src/lib.rs {}\n",
            deps.join(LIBRARY).display()
        ),
    ] {
        assert!(!run(foreign.clone())?, "{foreign}");
        assert!(deps.join(LIBRARY).is_file());
    }
    assert!(run(format!("{}: src/lib.rs\n", deps.join(LIBRARY).display()))?);
    assert!(!deps.join(LIBRARY).exists());
    Ok(())
}

#[test]
fn housekeeping_surfaces_drive_lock_faults_instead_of_reporting_busy() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-lock-fault")?;
    let cfg = disk_fixture(&tmp);
    let wt = cache_fixture(&cfg, "issue-7-ratchet-base")?;
    let unusable = tmp.join("drive.lock");
    std::fs::create_dir_all(&unusable)?;
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(DummyWorktree { checks_ok: true }),
        Arc::new(|_| Ok(Box::new(FakeHost::new()))),
    )
    .with_drive_lock_for_test(unusable);
    let err = svc
        .housekeep_with_budget_for_test("test", 1, &mut |_| {}, &mut |_| {})
        .err()
        .map(|e| format!("{e:#}"));
    assert!(err.is_some_and(|e| e.contains("drive.lock")));
    assert_ne!(last_housekeep(&svc)?, "busy");
    assert!(wt.exists());
    Ok(())
}

#[test]
fn idle_libraries_without_incremental_stop_at_the_reserve_and_keep_evidence() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-outputs")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let first = library_fixture(&cfg, "issue-1")?.join("target/debug/deps");
    let second = library_fixture(&cfg, "issue-2")?.join("target/debug/deps");
    let mut usage = [space(1), space(32)].into_iter();
    let report = reclaim_fixture(&cfg, db, || Some(vec![]), || usage.next(), sweep_time());
    assert!(report.wait.is_none());
    assert_eq!(report.removed, ["demo/issue-1/target/debug/deps"]);
    assert!(!first.join(LIBRARY).exists());
    assert!(first.join("libkeep-0123456789abcdef.rlib").is_file());
    assert_eq!(std::fs::read_to_string(first.join("report.json"))?, "evidence");
    assert!(first.join("../.cargo-lock").is_file() && second.join(LIBRARY).is_file());
    Ok(())
}

#[test]
fn fallback_is_bounded_and_incremental_goes_first() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-limit")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    for n in 1..=4 {
        library_fixture(&cfg, &format!("issue-{n}"))?;
    }
    cache_fixture(&cfg, "issue-5")?;
    let mut probes = 0;
    let report = reclaim_fixture(
        &cfg,
        db,
        || Some(vec![]),
        || {
            probes += 1;
            Some(space(1))
        },
        sweep_time(),
    );
    assert_eq!(
        report.removed.first().map(String::as_str),
        Some("demo/issue-5/target/debug/incremental")
    );
    assert_eq!(probes, 5);
    assert!(report.wait.is_some_and(|msg| msg.contains("limit reached")));
    assert!(cfg
        .work_dir
        .join("demo/issue-4/target/debug/deps")
        .join(LIBRARY)
        .exists());
    Ok(())
}

#[test]
fn library_reclamation_requires_exclusive_known_published_ownership() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-lib-owners")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let wt = library_fixture(&cfg, "issue-1-ratchet-base")?;
    let lib = wt.join("target/debug/deps").join(LIBRARY);
    let kept = |paths| {
        let report = reclaim_fixture(&cfg, db, || paths, || Some(space(1)), sweep_time());
        assert!(report.removed.is_empty() && report.wait.is_some() && lib.is_file());
    };
    kept(None);
    kept(Some(vec![wt.with_file_name("issue-1").join("src")]));
    let lock = std::fs::File::open(wt.join("target/debug/.cargo-lock"))?;
    lock.try_lock()?;
    kept(Some(vec![]));
    lock.unlock()?;
    std::fs::write(&lib, "not compiler output")?;
    set_tree_mtime(&wt.join("target"), fake_now())?;
    kept(Some(vec![]));
    std::fs::write(&lib, b"!<arch>\ncompiled")?;
    set_tree_mtime(&wt.join("target"), fake_now())?;
    std::fs::write(wt.join("README.md"), "local")?;
    kept(Some(vec![]));
    sh_git(&wt, &["commit", "-am", "unpushed"])?;
    kept(Some(vec![]));
    Ok(())
}

#[test]
fn repeated_housekeeping_reports_distinguish_busy_skipped_held_low_disk_and_empty() -> Result<()> {
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let mut report = HousekeepReport::default();
    for (busy, listed, expected) in [
        (true, false, "busy"),
        (false, false, "inventory-unavailable"),
        (false, true, "no-op"),
        (false, true, "low-disk"),
        (false, true, "held"),
    ] {
        if expected == "low-disk" {
            report.disk_wait = Some("low disk space: 1 GiB free".into());
        }
        if expected == "held" {
            report.budget_bytes = 1;
            report.bytes_after = 2;
        }
        for _ in 0..2 {
            ops::record_housekeep(db, "daemon", &report, busy, listed)?;
        }
        let latest = store.recent_events(None, 1)?;
        assert_eq!(
            latest
                .first()
                .and_then(|e| e.data.get("outcome"))
                .and_then(serde_json::Value::as_str),
            Some(expected)
        );
        let wait = latest
            .first()
            .and_then(|e| e.data.get("disk_wait"))
            .and_then(serde_json::Value::as_str);
        assert_eq!(wait, report.disk_wait.as_deref(), "{expected}");
    }
    assert_eq!(store.recent_events(None, 10)?.len(), 5);
    Ok(())
}

// A held pass hides `low-disk` in the outcome, so newly unresolved disk pressure must still be recorded.
#[test]
fn a_held_pass_that_gains_a_disk_wait_is_not_coalesced() -> Result<()> {
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let mut report = HousekeepReport {
        budget_bytes: 1,
        bytes_after: 2,
        ..HousekeepReport::default()
    };
    ops::record_housekeep(db, "daemon", &report, false, true)?;
    report.disk_wait = Some("low disk space: 1 MiB free".into());
    ops::record_housekeep(db, "daemon", &report, false, true)?;
    ops::record_housekeep(db, "daemon", &report, false, true)?;
    let events = store.recent_events(None, 10)?;
    assert_eq!(
        events.len(),
        2,
        "the second held pass carries a new disk wait; the third repeats it"
    );
    let waits: Vec<_> = events
        .iter()
        .map(|e| e.data.get("disk_wait").and_then(serde_json::Value::as_str))
        .collect();
    assert!(waits.contains(&Some("low disk space: 1 MiB free")) && waits.contains(&None));
    assert!(events
        .iter()
        .all(|e| e.data.get("outcome").and_then(serde_json::Value::as_str) == Some("held")));
    Ok(())
}

#[test]
fn housekeeping_schedule_uses_the_last_pass_and_retries_only_deferrals_early() -> Result<()> {
    let store = Store::open_memory()?;
    let now = 10_000;
    assert!(ops::housekeep_due(&store, now)?);
    for (outcome, gap) in [
        ("busy", 300),
        ("inventory-unavailable", 300),
        ("held", 3600),
        ("low-disk", 3600),
        ("reclaimed", 3600),
        ("no-op", 3600),
    ] {
        let data = serde_json::json!({ "outcome": outcome });
        store.append_event_at(now, "drover", None, "housekeep", "daemon", &data)?;
        store.append_event_at(now + 1, "other", None, "housekeep", "cli", &data)?;
        store.append_event_at(now + 2, "drover", None, "disk-reclaimed", "daemon", &data)?;
        assert!(!ops::housekeep_due(&store, now + gap - 1)?, "{outcome}");
        assert!(ops::housekeep_due(&store, now + gap)?, "{outcome}");
    }
    store.append_event_at(now, "drover", None, "housekeep", "cli", &serde_json::json!({}))?;
    assert!(!ops::housekeep_due(&store, now + 3599)?);
    assert!(ops::housekeep_due(&store, now + 3600)?);
    Ok(())
}

#[test]
fn a_restart_recovers_an_overdue_busy_pass_then_respects_the_new_cooldown() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("housekeep-restart")?;
    let mut cfg = disk_fixture(&tmp);
    cfg.min_free_disk_gb = Some(0);
    let path = tmp.join("state.db");
    let lanes = Arc::new(FakeLaneRunner::new());
    let restart = || -> Result<_> {
        Ok(DroverService::with_components(
            cfg.clone(),
            Store::open(&path)?,
            lanes.clone(),
            Arc::new(DummyWorktree { checks_ok: true }),
            Arc::new(|_| Ok(Box::new(FakeHost::new()))),
        ))
    };
    Store::open(&path)?.append_event_at(
        Store::now_ts() - 301,
        "drover",
        None,
        "housekeep",
        "daemon",
        &serde_json::json!({"outcome":"busy"}),
    )?;
    let first = cache_fixture(&cfg, "issue-7")?;
    let svc = restart()?;
    svc.housekeep_if_due()?;
    assert!(!first.exists());
    assert_eq!(last_housekeep(&svc)?, "reclaimed");
    drop(svc);
    let next = cache_fixture(&cfg, "issue-8")?;
    let svc = restart()?;
    svc.housekeep_if_due()?;
    assert!(next.exists());
    svc.housekeep("cli")?;
    assert!(!next.exists());
    Ok(())
}

#[test]
fn a_future_housekeeping_timestamp_cannot_suppress_the_next_result() -> Result<()> {
    let store = Store::open_memory()?;
    let now = Store::now_ts();
    store.append_event_at(
        now + 3600,
        "drover",
        None,
        "housekeep",
        "daemon",
        &serde_json::json!({"outcome":"no-op"}),
    )?;
    assert!(ops::housekeep_due(&store, now)?);
    ops::record_housekeep(
        crate::db::StoreAccess::Direct(&store),
        "daemon",
        &HousekeepReport::default(),
        false,
        true,
    )?;
    assert!(!ops::housekeep_due(&store, Store::now_ts())?);
    Ok(())
}

fn last_housekeep(svc: &DroverService) -> Result<String> {
    let events = svc.with_store(|store| store.list_events(Some("drover"), None, &["housekeep".into()], 1))?;
    Ok(events
        .first()
        .and_then(|e| e.data.get("outcome"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .into())
}

#[cfg(unix)]
#[test]
fn fallback_rejects_shared_outputs_links_and_failed_remeasurement() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("shared-deps")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let first = library_fixture(&cfg, "issue-1")?;
    let deps = first.join("target/debug/deps");
    let other = library_fixture(&cfg, "issue-2")?;
    let linked = other.join("target/debug/deps").join(LIBRARY);
    std::fs::hard_link(&linked, tmp.join("external"))?;
    let config = cfg.work_dir.join(".cargo/config.toml");
    std::fs::create_dir_all(cfg.work_dir.join(".cargo"))?;
    std::fs::write(&config, "[build]\ntarget-dir = 'shared'")?;
    let run = || {
        let mut usage = Some(space(1));
        reclaim_fixture(&cfg, db, || Some(vec![]), || usage.take(), sweep_time())
    };
    assert_eq!(run().removed, Vec::<String>::new());
    std::fs::remove_file(config)?;
    std::os::unix::fs::symlink(tmp.join("external"), deps.join("symlink"))?;
    set_mtime(&deps, fake_now())?;
    assert_eq!(run().removed, Vec::<String>::new());
    std::fs::remove_file(deps.join("symlink"))?;
    set_mtime(&deps, fake_now())?;
    let report = run();
    assert!(report.wait.is_some_and(|msg| msg.contains("cannot recheck")));
    assert_eq!(report.removed.len(), 1);
    assert!(!deps.join(LIBRARY).exists() && linked.is_file());
    Ok(())
}

#[test]
fn one_cleanup_limit_covers_both_cargo_layouts() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("disk-host-mixed")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    for n in 1..=3 {
        library_fixture(&cfg, &format!("issue-{n}"))?;
    }
    build_layout_fixture(&cfg, "issue-4")?;
    let report = reclaim_fixture(&cfg, db, || Some(vec![]), || Some(space(1)), sweep_time());
    assert_eq!(report.removed.len(), 3, "{:?}", report.removed);
    Ok(())
}

// Checks and lanes run with `[repo.<name>.env]` over the host environment, so a repository Cargo home or HOME
// with a shared-directory redirect, or a relative or empty home, keeps every library.
#[test]
fn repository_cargo_homes_protect_idle_libraries() -> Result<()> {
    for (n, (key, value)) in [
        ("CARGO_HOME", "abs"),
        ("HOME", "abs"),
        ("CARGO_HOME", "target/alternate"),
        ("HOME", "target/alternate"),
        ("CARGO_HOME", ""),
    ]
    .into_iter()
    .enumerate()
    {
        let tmp = crate::scratch::ScratchDir::new("disk-repo-env")?;
        let mut cfg = disk_fixture(&tmp);
        let store = Store::open_memory()?;
        let db = crate::db::StoreAccess::Direct(&store);
        let wt = library_fixture(&cfg, &format!("issue-{}", n + 1))?;
        let library = wt.join("target/debug/deps").join(LIBRARY);
        let home = if value == "abs" {
            tmp.join("other")
        } else {
            wt.join(value)
        };
        let cargo = if key == "HOME" {
            home.join(".cargo")
        } else {
            home.clone()
        };
        // An empty home has no config of its own and is refused by itself.
        if !value.is_empty() {
            std::fs::create_dir_all(&cargo)?;
            std::fs::write(cargo.join("config.toml"), "[build]\ntarget-dir = 'shared'\n")?;
        }
        let setting = if value == "abs" {
            home.display().to_string()
        } else {
            value.to_owned()
        };
        cfg.repo
            .get_mut("demo")
            .ok_or_else(|| anyhow!("demo missing"))?
            .env
            .insert(key.into(), setting);
        set_tree_mtime(&wt.join("target/debug"), fake_now())?;
        let report = reclaim_fixture(&cfg, db, || Some(vec![]), || Some(space(1)), sweep_time());
        assert!(report.removed.is_empty() && library.is_file(), "{key}={value}");
        cfg.repo
            .get_mut("demo")
            .ok_or_else(|| anyhow!("demo missing"))?
            .env
            .clear();
        let report = reclaim_fixture(&cfg, db, || Some(vec![]), || Some(space(1)), sweep_time());
        assert_eq!(report.removed.len(), 1, "control for {key}={value}");
        assert!(!library.exists());
    }
    Ok(())
}

// A binary and a path dependency library, the smallest project with a reusable rlib.
fn consumer_project(project: &Path) -> Result<()> {
    use std::fs;
    fs::create_dir_all(project.join("src"))?;
    fs::create_dir_all(project.join("producer/src"))?;
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname='consumer'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nproducer={path='producer'}\n[workspace]\n",
    )?;
    fs::write(
        project.join("producer/Cargo.toml"),
        "[package]\nname='producer'\nversion='0.1.0'\nedition='2021'\n",
    )?;
    fs::write(project.join("producer/src/lib.rs"), "pub fn val() -> u32 { 101 }\n")?;
    fs::write(
        project.join("src/main.rs"),
        "fn main() { println!(\"{}\", producer::val()); }\n",
    )?;
    Ok(())
}

// A real offline build reuses nothing it should not: reclaimed libraries are rebuilt identically and unrelated
// files in the profile and the checkout stay untouched.
#[test]
fn private_cargo_can_rebuild_after_reclamation() -> Result<()> {
    use std::fs;
    let tmp = crate::scratch::ScratchDir::new("disk-real-cargo")?;
    let cfg = disk_fixture(&tmp);
    let store = Store::open_memory()?;
    let db = crate::db::StoreAccess::Direct(&store);
    let wt = managed_worktree(&cfg.work_dir, "demo", "issue-99")?;
    let project = tmp.join("consumer");
    let target = wt.join("target");
    let debug = target.join("debug");
    consumer_project(&project)?;
    let build = || -> Result<()> {
        let result = Command::new("cargo")
            .current_dir(&project)
            .args(["run", "--offline", "--jobs", "1", "--target-dir"])
            .arg(&target)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .env("CARGO_INCREMENTAL", "0")
            .env("RUSTC_WRAPPER", "")
            .env("CARGO_HOME", tmp.join("cargo-home"))
            .output()?;
        anyhow::ensure!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "101");
        Ok(())
    };
    build()?;
    let found = Command::new("find")
        .arg(&debug)
        .args(["-name", "libproducer-*.rlib"])
        .output()?;
    let libs: Vec<PathBuf> = String::from_utf8_lossy(&found.stdout)
        .lines()
        .map(PathBuf::from)
        .collect();
    assert_ne!(libs, Vec::<PathBuf>::new());
    let original = libs.iter().map(fs::read).collect::<std::io::Result<Vec<_>>>()?;
    fs::write(debug.join("unscheduled.txt"), "sentinel")?;
    set_tree_mtime(&debug, fake_now())?;
    let result = reclaim_fixture(&cfg, db, || Some(vec![]), || Some(space(1)), sweep_time());
    assert!(!result.removed.is_empty(), "{:?}", result.wait);
    assert!(libs.iter().any(|lib| !lib.exists()));
    assert_eq!(fs::read_to_string(debug.join("unscheduled.txt"))?, "sentinel");
    build()?;
    for (lib, before) in libs.iter().zip(original) {
        assert_eq!(fs::read(lib)?.len(), before.len());
    }
    assert_eq!(sh_git(&wt, &["status", "--porcelain"])?, "");
    Ok(())
}
