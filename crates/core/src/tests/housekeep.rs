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
    let completed_issue = work.join("demo/issue-99");
    std::fs::create_dir_all(&completed_issue)?;
    init_bare_with_commit(&tmp, &bare)?;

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
    assert!(
        in_use.exists(),
        "shed outage must not remove subagent worktrees under repo.git/.claude/worktrees"
    );
    assert_eq!(outage_rep.removed_worktrees, vec!["demo/issue-99".to_string()]);
    assert!(!completed_issue.exists(), "completed issue worktree still pruned");

    // Once shed recovers with no live lanes, the orphaned subagent worktree is pruned normally.
    lanes.with_state(|s| s.fail_list = false)?;
    let recovered_rep = svc.housekeep("test")?;
    assert_eq!(
        recovered_rep.removed_worktrees,
        vec!["demo/repo.git/.claude/worktrees/agent-in-use".to_string()]
    );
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
