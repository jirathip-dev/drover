use super::{branch_prunable, lane_prunable, worktree_hold, WIP_STALE_DAYS};
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::drive::GitWorktreeManager;
use crate::host::fake::FakeHost;
use crate::model::{HostPr, IssueStage, LaneInfo, QueueEntry};
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

fn lane(name: &str, issue: u64, state: &str) -> LaneInfo {
    LaneInfo {
        name: name.into(),
        repo: Some("demo".into()),
        issue: Some(issue),
        role: Some("impl".into()),
        state: state.into(),
        cwd: String::new(),
        exit: None,
        acp: None,
        account: None,
        ..LaneInfo::default()
    }
}

fn entry(issue: u64, stage: IssueStage, lane: Option<&str>) -> QueueEntry {
    QueueEntry {
        repo: "demo".into(),
        issue,
        position: 0,
        stage,
        round: 0,
        blocked_by: vec![],
        lane: lane.map(Into::into),
        pr_number: None,
        pr_url: None,
        pr_draft: false,
        issue_url: None,
        title: None,
        head_sha: None,
        failed_heads: vec![],
        last_verdict: None,
        waiting: None,
        updated_at: 0,
        workflow: crate::model::WorkflowState::default(),
    }
}

fn pr(number: u64, head: &str) -> HostPr {
    HostPr {
        number,
        issue: None,
        title: String::new(),
        body: String::new(),
        state: "open".into(),
        head_branch: head.into(),
        head_sha: "0".repeat(40),
        base_branch: "staging".into(),
        same_repo: true,
        mergeable: true,
        draft: false,
        author: None,
        updated_at: 0,
        url: String::new(),
    }
}

#[test]
fn lanes_are_pruned_only_when_dead_and_unneeded() {
    let entries = [
        entry(1, IssueStage::Merged, Some("drv-demo-1-impl")),
        entry(2, IssueStage::Fix, Some("drv-demo-2-fix")),
    ];
    let merged = lane_prunable(&lane("drv-demo-1-impl", 1, "exited"), &entries);
    assert!(merged.is_some_and(|w| w.contains("merged")));
    assert_eq!(
        lane_prunable(&lane("drv-demo-2-fix", 2, "exited"), &entries),
        None,
        "drive still harvests it"
    );
    assert_eq!(
        lane_prunable(&lane("drv-demo-9-impl", 9, "running"), &entries),
        None,
        "live lanes stay"
    );
    assert_eq!(
        lane_prunable(&lane("drv-demo-9-impl", 9, "done"), &entries),
        None,
        "an issue drover never queued: its output may be unread"
    );
}

#[test]
fn lanes_whose_output_may_be_unread_are_kept() {
    let entries = [
        entry(3, IssueStage::Impl, None),
        entry(4, IssueStage::Review, Some("drv-demo-4-rev")),
    ];
    assert_eq!(
        lane_prunable(&lane("drv-demo-3-impl", 3, "exited"), &entries),
        None,
        "drive spawned it but has not recorded it yet"
    );
    let moved = lane_prunable(&lane("drv-demo-4-impl", 4, "exited"), &entries);
    assert!(moved.is_some_and(|w| w.contains("moved on to drv-demo-4-rev")));
    let mut job = lane("drv-demo-nightly", 0, "exited");
    job.issue = None;
    assert_eq!(lane_prunable(&job, &entries), None, "no issue: not drover's to judge");
}

#[test]
fn branches_are_pruned_by_issue_state_open_prs_and_wip_age() {
    let now = 100 * 86_400;
    let entries = [entry(1, IssueStage::Merged, None), entry(2, IssueStage::Impl, None)];
    let prs = [pr(30, "drover/issue-3"), pr(31, "wip/kept")];
    let lanes = [lane("drv-demo-4-impl", 4, "working")];
    let judge = |b: &str, ts: i64| branch_prunable("demo", b, ts, now, WIP_STALE_DAYS, &prs, &entries, &lanes);
    assert!(judge("drover/issue-1", now).is_some_and(|w| w.contains("merged")));
    assert_eq!(judge("drover/issue-2", now), None, "in flight");
    assert_eq!(judge("drover/issue-3", now), None, "open PR");
    assert_eq!(judge("drover/issue-4", now), None, "live lane");
    assert!(judge("drover/issue-5", now).is_some_and(|w| w.contains("not queued")));
    assert!(judge("wip/old", now - 20 * 86_400).is_some_and(|w| w.contains("20 days")));
    assert_eq!(judge("wip/new", now - 86_400), None);
    assert_eq!(judge("wip/kept", 0), None, "open PR");
    assert_eq!(judge("feature/x", 0), None, "not drover's");
}

fn sh_git(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let out = Command::new("git")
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
        .envs(env.iter().copied())
        .output()?;
    if !out.status.success() {
        return Err(anyhow!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn build_origin_template() -> Result<PathBuf> {
    let tpl_root = std::env::temp_dir().join(format!("drover-clean-tpl-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tpl_root));
    let origin = tpl_root.join("origin.git");
    let seed = tpl_root.join("seed");
    std::fs::create_dir_all(&seed)?;
    sh_git(
        &tpl_root,
        &["init", "-q", "--bare", "-b", "staging", &origin.to_string_lossy()],
        &[],
    )?;
    sh_git(&seed, &["init", "-q", "-b", "staging"], &[])?;
    std::fs::write(seed.join("a.txt"), "a\n")?;
    sh_git(&seed, &["add", "."], &[])?;
    sh_git(&seed, &["commit", "-q", "-m", "init"], &[])?;
    sh_git(&seed, &["remote", "add", "origin", &origin.to_string_lossy()], &[])?;
    sh_git(
        &seed,
        &[
            "push",
            "-q",
            "origin",
            "staging:refs/heads/staging",
            "staging:refs/heads/drover/issue-1",
            "staging:refs/heads/drover/issue-2",
            "staging:refs/heads/drover/issue-3",
            "staging:refs/heads/drover/issue-6",
            "staging:refs/heads/drover/issue-7",
            "staging:refs/heads/wip/new",
        ],
        &[],
    )?;
    let old = [
        ("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z"),
        ("GIT_AUTHOR_DATE", "2020-01-01T00:00:00Z"),
    ];
    sh_git(&seed, &["commit", "-q", "--allow-empty", "-m", "old wip"], &old)?;
    sh_git(&seed, &["push", "-q", "origin", "HEAD:refs/heads/wip/old"], &[])?;
    sh_git(&seed, &["reset", "-q", "--hard", "HEAD~1"], &[])?;
    sh_git(&seed, &["commit", "-q", "--allow-empty", "-m", "unmerged work"], &[])?;
    sh_git(&seed, &["push", "-q", "origin", "HEAD:refs/heads/drover/issue-8"], &[])?;
    Ok(origin)
}

/// An origin with `staging`, `drover/issue-{1,2,3,6,7}` at `staging`, `drover/issue-8` one commit past it, an
/// old and a new `wip/` branch; drover's bare clone of
/// it; and worktrees for issues 1 (clean), 2 (in flight) and 4 (dirty).
fn fixture(root: &Path) -> Result<(PathBuf, PathBuf)> {
    static ORIGIN_TPL: std::sync::OnceLock<std::result::Result<PathBuf, String>> = std::sync::OnceLock::new();
    let tpl_origin = ORIGIN_TPL
        .get_or_init(|| build_origin_template().map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow!("{e}"))?;

    let origin = root.join("origin.git");
    let work = root.join("work");
    crate::tests::copy_dir_all(tpl_origin, &origin)?;

    let bare = work.join("demo").join("repo.git");
    std::fs::create_dir_all(work.join("demo"))?;
    sh_git(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            &origin.to_string_lossy(),
            &bare.to_string_lossy(),
        ],
        &[],
    )?;
    sh_git(
        &bare,
        &["fetch", "-q", "origin", "+refs/heads/*:refs/remotes/origin/*"],
        &[],
    )?;
    for n in [1, 2, 4] {
        let wt = work.join("demo").join(format!("issue-{n}"));
        sh_git(
            &bare,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                &wt.to_string_lossy(),
                "origin/staging",
            ],
            &[],
        )?;
    }
    std::fs::write(work.join("demo/issue-4/scratch.txt"), "unsaved\n")?;
    Ok((origin, work))
}

/// A service over [`fixture`]'s repo: fake host (PR #30 on `drover/issue-3`; unqueued issues 6 open, 7 closed),
/// fake lanes (1 and 2 exited, 5 running), and queue entries 1 (merged), 2 (fix, still owning its lane) and 8
/// (closed without merging).
fn clean_service(origin: &Path, work: &Path) -> Result<(DroverService, Arc<FakeLaneRunner>)> {
    let work = work.to_path_buf();

    let mut repos = BTreeMap::new();
    repos.insert(
        "demo".to_string(),
        RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: "t/demo".into(),
            clone_url: Some(origin.to_string_lossy().into_owned()),
            ..RepoConfig::default()
        },
    );
    let cfg = Config {
        repo: repos,
        work_dir: work.clone(),
        ..Config::default()
    };
    let host = FakeHost::new();
    host.with_state(|s| {
        s.prs.insert(30, pr(30, "drover/issue-3"));
        for (n, state) in [(6, "open"), (7, "closed")] {
            s.issues.insert(
                n,
                crate::model::HostIssue {
                    number: n,
                    title: format!("unqueued {n}"),
                    body: String::new(),
                    state: state.into(),
                    labels: vec![],
                    url: String::new(),
                    created_at: 0,
                },
            );
        }
    })?;
    let lanes = Arc::new(FakeLaneRunner::new());
    lanes.with_state(|s| {
        for l in [
            lane("drv-demo-1-impl", 1, "exited"),
            lane("drv-demo-2-fix", 2, "exited"),
            lane("drv-demo-5-impl", 5, "running"),
        ] {
            s.lanes.insert(l.name.clone(), l);
        }
    })?;
    let svc = DroverService::with_components(
        cfg,
        Store::open_memory()?,
        lanes.clone(),
        Arc::new(GitWorktreeManager { work_dir: work.clone() }),
        Arc::new(move |_| Ok(Box::new(host.clone()))),
    );
    svc.with_store(|s| {
        s.queue_upsert(&entry(1, IssueStage::Merged, Some("drv-demo-1-impl")))?;
        s.queue_upsert(&entry(2, IssueStage::Fix, Some("drv-demo-2-fix")))?;
        s.queue_upsert(&entry(8, IssueStage::Closed, None))
    })?;

    Ok((svc, lanes))
}

fn names(items: &[super::CleanItem]) -> Vec<String> {
    items.iter().map(|i| i.target.clone()).collect()
}

/// [`clean_service`]'s dry run lists exactly what `--yes` would prune, and the holds, and removes nothing.
fn assert_dry_run(dry: &super::CleanReport, work: &Path) {
    assert!(dry.dry_run);
    assert_eq!(names(&dry.lanes), vec!["drv-demo-1-impl".to_string()]);
    assert_eq!(dry.worktrees.len(), 1);
    assert!(dry.worktrees.iter().all(|i| i.target.ends_with("issue-1") && !i.done));
    assert!(dry
        .held
        .iter()
        .any(|i| i.target.ends_with("issue-4") && i.why.contains("uncommitted")));
    assert_eq!(
        names(&dry.branches),
        vec![
            "drover/issue-1".to_string(),
            "drover/issue-7".to_string(),
            "wip/old".to_string()
        ]
    );
    assert!(dry
        .held
        .iter()
        .any(|i| i.target == "drover/issue-6" && i.why.contains("open but not queued")));
    assert!(dry
        .held
        .iter()
        .any(|i| i.target == "drover/issue-8" && i.why.contains("commits not on `staging`")));
    assert!(work.join("demo/issue-1").exists(), "a dry run removes nothing");
}

#[test]
fn clean_dry_runs_then_prunes_lanes_worktrees_and_remote_branches() -> Result<()> {
    let root = std::env::temp_dir().join(format!("drv-clean-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    std::fs::create_dir_all(&root)?;
    let (origin, work) = fixture(&root)?;
    let (svc, lanes) = clean_service(&origin, &work)?;

    assert_dry_run(&svc.clean(None, false, WIP_STALE_DAYS, "test")?, &work);
    assert_eq!(lanes.with_state(|s| s.lanes.len())?, 3);

    let done = svc.clean(Some("demo"), true, WIP_STALE_DAYS, "test")?;
    assert!(done
        .lanes
        .iter()
        .chain(&done.worktrees)
        .chain(&done.branches)
        .all(|i| i.done && i.error.is_none()));
    assert!(!work.join("demo/issue-1").exists());
    assert!(work.join("demo/issue-2").exists() && work.join("demo/issue-4").exists());
    let left: Vec<String> = lanes.with_state(|s| s.lanes.keys().cloned().collect())?;
    assert_eq!(left, vec!["drv-demo-2-fix".to_string(), "drv-demo-5-impl".to_string()]);
    let heads = sh_git(
        &origin,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads/"],
        &[],
    )?;
    let heads: Vec<&str> = heads.lines().collect();
    assert_eq!(
        heads,
        vec![
            "drover/issue-2",
            "drover/issue-3",
            "drover/issue-6",
            "drover/issue-8",
            "staging",
            "wip/new"
        ]
    );

    lanes.with_state(|s| s.fail_list = true)?;
    assert!(
        svc.clean(None, true, WIP_STALE_DAYS, "test").is_err(),
        "no lane listing, no clean"
    );
    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

#[test]
fn worktree_hold_fails_closed_when_unpushed_work_cant_be_checked() -> Result<()> {
    let root = std::env::temp_dir().join(format!("drv-clean-hold-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    let wt = root.join("wt");
    std::fs::create_dir_all(&wt)?;
    sh_git(&wt, &["init", "-b", "main"], &[])?;
    sh_git(&wt, &["commit", "--allow-empty", "-m", "local only"], &[])?;
    let hold = worktree_hold(&wt, None);
    assert!(
        hold.as_deref().is_some_and(|w| w.contains("could not check")),
        "no origin remote: {hold:?}"
    );

    let unborn = root.join("unborn");
    std::fs::create_dir_all(&unborn)?;
    sh_git(&unborn, &["init", "-b", "main"], &[])?;
    sh_git(
        &unborn,
        &["remote", "add", "origin", &root.join("nowhere").to_string_lossy()],
        &[],
    )?;
    let hold = worktree_hold(&unborn, None);
    assert!(
        hold.as_deref().is_some_and(|w| w.contains("could not check")),
        "unreadable HEAD: {hold:?}"
    );
    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

#[test]
fn worktree_hold_releases_a_squash_merged_head_once_its_branch_is_pruned() -> Result<()> {
    let root = std::env::temp_dir().join(format!("drv-clean-squash-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    let origin = root.join("origin.git");
    let wt = root.join("wt");
    std::fs::create_dir_all(&origin)?;
    std::fs::create_dir_all(&wt)?;
    sh_git(&origin, &["init", "--bare", "-b", "staging"], &[])?;
    sh_git(&wt, &["init", "-b", "staging"], &[])?;
    sh_git(&wt, &["remote", "add", "origin", &origin.to_string_lossy()], &[])?;
    sh_git(&wt, &["commit", "--allow-empty", "-m", "base"], &[])?;
    sh_git(&wt, &["push", "origin", "staging"], &[])?;
    // The PR's commit, squash-merged on the host and its branch since pruned: on no origin ref.
    sh_git(&wt, &["commit", "--allow-empty", "-m", "the fix"], &[])?;
    let head = sh_git(&wt, &["rev-parse", "HEAD"], &[])?.trim().to_string();

    let hold = worktree_hold(&wt, None);
    assert!(
        hold.as_deref().is_some_and(|w| w.contains("1 commit(s) not on origin")),
        "{hold:?}"
    );
    assert_eq!(worktree_hold(&wt, Some(&head)), None, "the merged head is on the host");
    assert!(
        worktree_hold(&wt, Some("0123abc")).is_some(),
        "another head is still held"
    );
    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

fn add_claude_worktree(bare: &Path, name: &str) -> Result<PathBuf> {
    let claude_wts = bare.join(".claude/worktrees");
    std::fs::create_dir_all(&claude_wts)?;
    let wt = claude_wts.join(name);
    let wt_s = wt.to_string_lossy().into_owned();
    sh_git(bare, &["worktree", "add", "--detach", &wt_s, "origin/staging"], &[])?;
    Ok(wt)
}

#[test]
fn clean_prunes_orphaned_claude_worktrees_on_apply_only() -> Result<()> {
    let root = std::env::temp_dir().join(format!("drv-clean-claude-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    std::fs::create_dir_all(&root)?;
    let (origin, work) = fixture(&root)?;
    let bare = work.join("demo/repo.git");
    let orphan = add_claude_worktree(&bare, "agent-orphan")?;
    let live = add_claude_worktree(&bare, "agent-live")?;

    let (svc, lanes) = clean_service(&origin, &work)?;
    lanes.with_state(|s| {
        let mut l = lane("drv-demo-sub", 99, "running");
        l.cwd = live.to_string_lossy().into_owned();
        s.lanes.insert(l.name.clone(), l);
    })?;

    let dry = svc.clean(Some("demo"), false, WIP_STALE_DAYS, "test")?;
    assert!(dry
        .worktrees
        .iter()
        .any(|i| i.target.ends_with("agent-orphan") && !i.done));
    assert!(!dry.worktrees.iter().any(|i| i.target.ends_with("agent-live")));
    assert!(orphan.exists(), "dry run removes nothing");

    let done = svc.clean(Some("demo"), true, WIP_STALE_DAYS, "test")?;
    assert!(done
        .worktrees
        .iter()
        .any(|i| i.target.ends_with("agent-orphan") && i.done && i.error.is_none()));
    assert!(!orphan.exists() && live.exists());
    let wt_list = sh_git(&bare, &["worktree", "list", "--porcelain"], &[])?;
    assert!(!wt_list.contains("agent-orphan") && wt_list.contains("agent-live"));

    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

#[test]
fn clean_holds_dirty_and_unpushed_claude_worktrees() -> Result<()> {
    let root = std::env::temp_dir().join(format!("drv-clean-claude-hold-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    std::fs::create_dir_all(&root)?;
    let (origin, work) = fixture(&root)?;
    let bare = work.join("demo/repo.git");

    let clean_wt = add_claude_worktree(&bare, "agent-clean")?;
    let dirty_wt = add_claude_worktree(&bare, "agent-dirty")?;
    let unpushed_wt = add_claude_worktree(&bare, "agent-unpushed")?;
    std::fs::write(dirty_wt.join("wip.txt"), "unsaved\n")?;
    sh_git(&unpushed_wt, &["commit", "--allow-empty", "-m", "subagent wip"], &[])?;

    let (svc, _lanes) = clean_service(&origin, &work)?;
    let done = svc.clean(Some("demo"), true, WIP_STALE_DAYS, "test")?;

    assert!(done
        .worktrees
        .iter()
        .any(|i| i.target.ends_with("agent-clean") && i.done && i.error.is_none()));
    assert!(!done.worktrees.iter().any(|i| i.target.ends_with("agent-dirty")));
    assert!(!done.worktrees.iter().any(|i| i.target.ends_with("agent-unpushed")));
    assert!(
        done.held
            .iter()
            .any(|i| i.target.ends_with("agent-dirty") && i.why.contains("uncommitted changes")),
        "dirty subagent worktree must be held: {:?}",
        done.held
    );
    assert!(
        done.held
            .iter()
            .any(|i| i.target.ends_with("agent-unpushed") && i.why.contains("1 commit(s) not on origin")),
        "unpushed subagent worktree must be held: {:?}",
        done.held
    );
    assert!(!clean_wt.exists(), "clean orphaned subagent worktree must be removed");
    assert!(dirty_wt.exists(), "dirty subagent worktree must be kept");
    assert!(unpushed_wt.exists(), "unpushed subagent worktree must be kept");

    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

#[test]
fn worktree_hold_keeps_edits_hidden_by_index_flags() -> Result<()> {
    let root = std::env::temp_dir().join(format!("drv-clean-hidden-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    let origin = root.join("origin.git");
    let wt = root.join("wt");
    std::fs::create_dir_all(&origin)?;
    std::fs::create_dir_all(&wt)?;
    sh_git(&origin, &["init", "--bare", "-b", "staging"], &[])?;
    sh_git(&wt, &["init", "-b", "staging"], &[])?;
    sh_git(&wt, &["remote", "add", "origin", &origin.to_string_lossy()], &[])?;
    std::fs::write(wt.join("a.txt"), "base\n")?;
    std::fs::write(wt.join("b.txt"), "base\n")?;
    sh_git(&wt, &["add", "."], &[])?;
    sh_git(&wt, &["commit", "-m", "base"], &[])?;
    sh_git(&wt, &["push", "origin", "staging"], &[])?;
    assert_eq!(worktree_hold(&wt, None), None, "clean and pushed");

    for (flag, file) in [("--assume-unchanged", "a.txt"), ("--skip-worktree", "b.txt")] {
        sh_git(&wt, &["update-index", flag, file], &[])?;
        std::fs::write(wt.join(file), "local edit\n")?;
        let status = sh_git(&wt, &["status", "--porcelain"], &[])?;
        assert!(status.trim().is_empty(), "git status hides the {flag} edit: {status:?}");
        let hold = worktree_hold(&wt, None);
        assert!(
            hold.as_deref()
                .is_some_and(|w| w.contains("assume-unchanged or skip-worktree")),
            "{flag}: {hold:?}"
        );
        sh_git(&wt, &["update-index", &flag.replacen("--", "--no-", 1), file], &[])?;
        sh_git(&wt, &["checkout", "--", file], &[])?;
        assert_eq!(worktree_hold(&wt, None), None, "{flag} cleared");
    }
    drop(std::fs::remove_dir_all(&root));
    Ok(())
}
