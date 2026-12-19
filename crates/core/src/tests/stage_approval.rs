//! Pre-impl stages run in `roles` order and pause on an owner approval ask with their mockups attached (#25).

use super::{acted, answer_stage, demo_service, demo_service_with, finish, stage_ask};
use crate::config::RepoConfig;
use crate::drive::WorktreeManager;
use crate::host::RepoHost;
use crate::model::{IssueStage, QueueEntry};
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Every issue worktree is one real folder.
struct DirWorktree {
    dir: PathBuf,
}

impl WorktreeManager for DirWorktree {
    fn prepare(&self, _repo_name: &str, _cfg: &RepoConfig, _issue: u64, _branch: &str) -> Result<PathBuf> {
        Ok(self.dir.clone())
    }

    fn run_checks(&self, _cwd: &Path, _check_cmd: &str, _env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, "ok".into()))
    }

    fn prepare_job(&self, _repo_name: &str, _cfg: &RepoConfig, _job: &str) -> Result<PathBuf> {
        Ok(self.dir.clone())
    }
}

/// A fresh, empty temp folder for test `name`.
fn tmpdir(name: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("drv-approval-{}-{name}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn roles(items: &[&str]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

fn entry(svc: &DroverService, issue: u64) -> Result<QueueEntry> {
    svc.queue_list(Some("demo"), true)?
        .into_iter()
        .find(|e| e.issue == issue)
        .ok_or_else(|| anyhow!("#{issue} not queued"))
}

/// The prompt of the latest lane spawned for `role`.
fn last_prompt(lanes: &FakeLaneRunner, role: &str) -> Result<String> {
    lanes.with_state(|s| {
        s.spawned
            .iter()
            .rev()
            .find(|l| l.role == role)
            .map_or_default(|l| l.prompt.clone())
    })
}

fn spawned(lanes: &FakeLaneRunner, role: &str) -> Result<usize> {
    lanes.with_state(|s| s.spawned.iter().filter(|l| l.role == role).count())
}

/// A `docs/design` folder in `dir` with two PNG mockups, a non-image and (on unix) a symlink out of the worktree.
/// Returns the folder and the images an approval ask should attach, sorted.
fn seed_mockups(dir: &Path) -> Result<Vec<String>> {
    let design = dir.join("docs/design");
    std::fs::create_dir_all(&design)?;
    std::fs::write(design.join("home.png"), b"\x89PNG home")?;
    std::fs::write(design.join("Board.PNG"), b"\x89PNG board")?;
    std::fs::write(design.join("notes.md"), "not an image")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc/hosts", design.join("escape.png"))?;
    Ok(["Board.PNG", "home.png"]
        .iter()
        .map(|f| design.join(f).to_string_lossy().into_owned())
        .collect())
}

/// A service whose worktree is `dir`, with `roles`, and one queued issue labelled for both pre-impl stages.
fn queued_board(dir: &Path, stage_roles: &[&str]) -> Result<(DroverService, Arc<FakeLaneRunner>, u64)> {
    let (svc, host, lanes) = demo_service_with(
        RepoConfig {
            roles: roles(stage_roles),
            ..RepoConfig::default()
        },
        Arc::new(DirWorktree { dir: dir.to_path_buf() }),
    )?;
    let issue = host.create_issue("Add board", "AC: board shows", &roles(&["design", "architect"]))?;
    svc.queue_add("demo", issue.number, "test")?;
    Ok((svc, lanes, issue.number))
}

#[test]
fn architect_runs_before_design_when_listed_first_and_waits_for_approval_with_mockups() -> Result<()> {
    let dir = tmpdir("order")?;
    let expect = seed_mockups(&dir)?;
    let (svc, lanes, n) = queued_board(&dir, &["architect", "design", "impl", "rev"])?;

    // `roles` lists architect first, so it runs first.
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "spawned architect lane"), "{reports:?}");
    assert!(!acted(&reports, "spawned design lane"));
    assert!(last_prompt(&lanes, "architect")?.contains("docs/design/"));

    // A finished architect lane opens an approval ask with the mockups; the issue waits on it.
    finish(&lanes, &format!("drv-demo-{n}-architect"), "Plan: a board module.")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "architect stage awaits owner approval"), "{reports:?}");
    assert!(!acted(&reports, "spawned"), "{reports:?}");
    let ask = stage_ask(&svc, n, "architect")?;
    assert_eq!(
        ask.options,
        roles(&["Approve and continue", "Request revisions", "Park issue"])
    );
    assert!(ask.question.contains("Plan: a board module."), "{}", ask.question);
    assert_eq!(ask.images, expect, "pngs only, sorted, never a symlink");
    assert_eq!(entry(&svc, n)?.stage, IssueStage::WaitingAsk);
    assert!(!acted(&svc.drive_now(Some("demo"), "test")?, "spawned"));

    // Approval moves on to the next stage in `roles` order: design, with the architect notes.
    let reports = answer_stage(&svc, n, "architect", "Approve and continue")?;
    assert!(acted(&reports, "spawned design lane"), "{reports:?}");
    assert!(last_prompt(&lanes, "design")?.contains("Plan: a board module."));
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn feedback_reruns_the_stage_with_it_and_approval_then_starts_impl() -> Result<()> {
    let dir = tmpdir("feedback")?;
    let (svc, lanes, n) = queued_board(&dir, &["design", "impl", "rev"])?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned design lane"));

    // Free-text feedback reruns design with that feedback and its previous notes in the prompt.
    finish(&lanes, &format!("drv-demo-{n}-design"), "Design: a grid of cards.")?;
    assert!(acted(
        &svc.drive_now(Some("demo"), "test")?,
        "design stage awaits owner approval"
    ));
    let reports = answer_stage(&svc, n, "design", "Use a list on phones")?;
    assert!(acted(&reports, "spawned design lane"), "{reports:?}");
    let rerun = last_prompt(&lanes, "design")?;
    assert!(rerun.contains("Owner feedback on the previous design notes"), "{rerun}");
    assert!(rerun.contains("Use a list on phones"), "{rerun}");
    assert!(rerun.contains("Design: a grid of cards."), "{rerun}");
    assert_eq!(entry(&svc, n)?.workflow.done, Vec::<String>::new());
    assert_eq!(spawned(&lanes, "impl")?, 0);

    // The revised design is approved (by option number): impl starts with its notes and no stale feedback.
    finish(&lanes, &format!("drv-demo-{n}-design"), "Design: list on phones.")?;
    assert!(acted(
        &svc.drive_now(Some("demo"), "test")?,
        "design stage awaits owner approval"
    ));
    let reports = answer_stage(&svc, n, "design", "1")?;
    assert!(acted(&reports, "spawned impl lane"), "{reports:?}");
    let impl_prompt = last_prompt(&lanes, "impl")?;
    assert!(impl_prompt.contains("Design: list on phones."), "{impl_prompt}");
    assert!(!impl_prompt.contains("Owner feedback"), "{impl_prompt}");
    assert!(!entry(&svc, n)?.workflow.notes.contains_key("design-feedback"));
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn request_revisions_reruns_the_stage_and_park_parks_it() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        roles: roles(&["impl", "rev", "design"]),
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Add gadget", "AC: gadget works", &roles(&["design"]))?;
    let n = issue.number;
    svc.queue_add("demo", n, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned design lane"));
    finish(&lanes, &format!("drv-demo-{n}-design"), "Design v1.")?;
    let reports = svc.drive_now(Some("demo"), "test")?;
    assert!(acted(&reports, "with 0 image(s)"), "no mockups: {reports:?}");

    let reports = answer_stage(&svc, n, "design", "Request revisions")?;
    assert!(acted(&reports, "spawned design lane"), "{reports:?}");
    assert!(last_prompt(&lanes, "design")?.contains("The owner requested revisions"));

    finish(&lanes, &format!("drv-demo-{n}-design"), "Design v2.")?;
    assert!(acted(
        &svc.drive_now(Some("demo"), "test")?,
        "design stage awaits owner approval"
    ));
    let reports = answer_stage(&svc, n, "design", "Park issue")?;
    assert!(!acted(&reports, "spawned"), "{reports:?}");
    assert_eq!(entry(&svc, n)?.stage, IssueStage::Parked);
    assert_eq!(spawned(&lanes, "impl")?, 0);
    Ok(())
}

#[test]
fn approval_off_or_no_pre_impl_stage_never_pauses() -> Result<()> {
    // `approve_pre_impl = false`: a finished design lane goes straight on to impl.
    let (svc, host, lanes) = demo_service(RepoConfig {
        roles: roles(&["impl", "rev", "design"]),
        approve_pre_impl: false,
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Add gadget", "AC: gadget works", &roles(&["design"]))?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned design lane"));
    assert!(!last_prompt(&lanes, "design")?.contains("docs/design/"));
    finish(&lanes, &format!("drv-demo-{}-design", issue.number), "Design.")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    assert_eq!(svc.list_asks(Some("demo"), true)?, Vec::new());

    // Default roles (impl, rev): fully autonomous, no approval card on the way to review.
    let (svc, host, lanes) = demo_service(RepoConfig::default())?;
    let issue = host.create_issue("Parse rows", "AC: rows parse", &roles(&["design"]))?;
    svc.queue_add("demo", issue.number, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned impl lane"));
    host.create_pr("Parse rows", "Fixes #1", "drover/issue-1", "staging")?;
    finish(&lanes, "drv-demo-1-impl", "done")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
    assert_eq!(svc.list_asks(Some("demo"), true)?, Vec::new());
    Ok(())
}

#[test]
fn a_hand_made_ask_of_stage_kind_never_reopens_the_stage() -> Result<()> {
    let (svc, host, lanes) = demo_service(RepoConfig {
        roles: roles(&["impl", "rev", "design"]),
        ..RepoConfig::default()
    })?;
    let issue = host.create_issue("Add gadget", "AC: gadget works", &roles(&["design"]))?;
    let n = issue.number;
    svc.queue_add("demo", n, "test")?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned design lane"));
    finish(&lanes, &format!("drv-demo-{n}-design"), "Design.")?;
    assert!(acted(
        &svc.drive_now(Some("demo"), "test")?,
        "design stage awaits owner approval"
    ));
    assert_eq!(entry(&svc, n)?.stage, IssueStage::WaitingAsk);
    // Someone opens and answers their own `design` ask while drive's approval card is open.
    let ask = svc.create_ask(
        "demo",
        Some(n),
        "design",
        "Thoughts?",
        &roles(&["Approve and continue", "Request revisions"]),
        "owner",
    )?;
    svc.answer_ask(&ask.id, "Request revisions", "owner")?;
    assert_eq!(entry(&svc, n)?.workflow.done, roles(&["design"]));
    // Drive's own card still gates the issue.
    assert!(!acted(&svc.drive_now(Some("demo"), "test")?, "spawned"));
    assert!(acted(
        &answer_stage(&svc, n, "design", "Approve and continue")?,
        "spawned impl lane"
    ));
    Ok(())
}
