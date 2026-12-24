use super::{
    acted, demo_service_with, git, init_git_fixture, interrupt_fix_in, push_change, set_pr_head, sha, strings,
    Interrupted, ScriptedWorktree,
};
use crate::config::{Config, RepoConfig};
use crate::db::Store;
use crate::drive::GitWorktreeManager;
use crate::host::{fake::FakeHost, RepoHost};
use crate::lockfile::wait_within;
use crate::model::IssueStage;
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use crate::tests::{entry, service_on};
use crate::worktree::resolve::{left_at, Merging, Prepared};
use crate::worktree::{ensure_issue_worktree, is_dirty, merge_parent, update_branch, UpdateOutcome};
use anyhow::{anyhow, ensure, Result};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const BRANCH: &str = "drover/issue-1";
const REBUILD: &str = "echo rebuilt > gen.txt; git add gen.txt";
const COMMIT: &str = "git -c user.name=t -c user.email=t@t commit -qm mine";
const LOCK: &str = "touch \"$(git rev-parse --git-path index.lock)\"";
const DOOMED: &str = "DROVER_TEST_DOOMED_UPDATE";

struct Clash {
    tmp: PathBuf,
    seed: PathBuf,
    work: PathBuf,
    wt: PathBuf,
    cfg: RepoConfig,
    head: String,
}

impl Drop for Clash {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.tmp));
    }
}

impl Clash {
    fn new(tag: &str, conflicts: &[&str]) -> Result<Self> {
        let (tmp, seed, work, mut cfg) = init_git_fixture(&format!("resolve-{tag}"))?;
        let git_config = crate::tests::test_git_config().display().to_string();
        cfg.env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
        cfg.env.insert("GIT_CONFIG_GLOBAL".into(), git_config);
        for file in ["gen.txt", "code.txt", "list.txt", "old.txt", "plain.txt"] {
            std::fs::write(seed.join(file), "base\n")?;
        }
        git(&seed, &["add", "."])?;
        push_change(
            &seed,
            "staging",
            "",
            ".gitattributes",
            "gen.txt linguist-generated\nlist.txt linguist-generated=true\nold.txt -linguist-generated\n",
        )?;
        let base = git(&seed, &["rev-parse", "HEAD"])?;
        let mut head = push_change(&seed, BRANCH, &base, "feature.txt", "feature\n")?;
        for file in conflicts {
            head = push_change(&seed, BRANCH, "", file, "from the pr\n")?;
        }
        git(&seed, &["checkout", "-q", "-B", "staging", &base])?;
        for file in conflicts {
            push_change(&seed, "staging", "", file, "from staging\n")?;
        }
        let wt = ensure_issue_worktree(&work, "demo", &cfg, 1, BRANCH)?.worktree;
        Ok(Self {
            tmp,
            seed,
            work,
            wt,
            cfg,
            head,
        })
    }

    fn update(&mut self, cmd: &str) -> Result<UpdateOutcome> {
        self.cfg.resolve_cmd = Some(cmd.into());
        update_branch(&self.cfg, &self.wt, BRANCH, &self.head)
    }

    fn drive_service(&self, mut fleet: Config) -> Result<(DroverService, FakeHost)> {
        let mut repo = self.cfg.clone();
        repo.check_cmd = Some("true".into());
        fleet.repo.insert("demo".into(), repo);
        let host = FakeHost::new();
        let work_dir = self.work.clone();
        let trees = Arc::new(GitWorktreeManager { work_dir });
        let svc = service_on(
            fleet,
            Store::open_memory()?,
            Arc::new(FakeLaneRunner::new()),
            trees,
            &host,
        );
        Ok((svc, host))
    }

    fn one_slot(&mut self) -> Result<(Config, crate::heavy::commands::Pool)> {
        self.cfg.heavy = true;
        let mut fleet = Config {
            state_db: self.tmp.canonicalize()?.join("state.db"),
            heavy_commands: true,
            max_heavy_in_flight: Some(1),
            ..Config::default()
        };
        fleet.repo.insert("demo".into(), self.cfg.clone());
        crate::heavy::commands::configure(&mut fleet, None);
        self.cfg = fleet.repo("demo")?.clone();
        let pool = self.cfg.command_pool.clone().ok_or_else(|| anyhow!("no pool"))?;
        Ok((fleet, pool))
    }

    fn published(&self) -> Result<String> {
        git(&self.tmp.join("origin.git"), &["rev-parse", BRANCH])
    }

    fn assert_untouched(&self, why: &str) -> Result<()> {
        assert_eq!(git(&self.wt, &["status", "--porcelain"])?, "", "{why}");
        assert!(!is_dirty(&self.cfg, &self.wt)?, "{why}");
        assert_eq!(left_at(&self.wt), None, "{why}");
        assert_eq!(merge_parent(&self.cfg, &self.wt)?, None, "{why}");
        assert_eq!(git(&self.wt, &["symbolic-ref", "--short", "HEAD"])?, BRANCH, "{why}");
        assert_eq!(git(&self.wt, &["rev-parse", "HEAD"])?, self.head, "{why}");
        assert_eq!(self.published()?, self.head, "{why}");
        Ok(())
    }

    fn assert_refused(&mut self, cmd: &str, files: &[&str], expected: &str) -> Result<()> {
        let UpdateOutcome::Conflict {
            files: named,
            refused: Some(why),
        } = self.update(cmd)?
        else {
            return Err(anyhow!("`{cmd}` was not refused"));
        };
        assert_eq!(named, strings(files), "{cmd}");
        assert!(why.contains(expected), "{cmd}: {why}");
        self.assert_untouched(cmd)
    }
}

fn open_changes(svc: &DroverService, host: &FakeHost, heads: &[(u64, String)]) -> Result<()> {
    for (issue, _) in heads {
        host.create_issue("Change", "AC", &[])?;
        svc.queue_add("demo", *issue, "test")?;
    }
    for (issue, head) in heads {
        let branch = format!("drover/issue-{issue}");
        let pr = host.create_pr("Change", &format!("Closes #{issue}"), &branch, "staging")?;
        set_pr_head(host, pr.number, head)?;
    }
    Ok(())
}

#[test]
fn a_rebuilt_conflict_is_committed_and_pushed_as_a_merge() -> Result<()> {
    let mut clash = Clash::new("success", &["gen.txt"])?;
    let tip = git(&clash.seed, &["rev-parse", "staging"])?;
    let got = clash.update(&format!("{REBUILD}; echo rebuilt > list.txt; git add list.txt"))?;
    let UpdateOutcome::Updated { head, files, rebuilt } = got else {
        return Err(anyhow!("not merged: {got:?}"));
    };
    assert_eq!(
        (files, rebuilt),
        (strings(&["gen.txt"]), strings(&["gen.txt", "list.txt"]))
    );
    assert_eq!(clash.published()?, head);
    assert_eq!(
        git(&clash.wt, &["show", "-s", "--format=%P", "HEAD"])?,
        format!("{} {tip}", clash.head)
    );
    assert_eq!(
        git(&clash.wt, &["show", "-s", "--format=%B", "HEAD"])?,
        format!("Merge origin/staging into {BRANCH}")
    );
    assert_eq!(git(&clash.wt, &["show", "HEAD:gen.txt"])?, "rebuilt");
    assert!(!is_dirty(&clash.cfg, &clash.wt)? && left_at(&clash.wt).is_none());
    clash.head = head;
    ensure_issue_worktree(&clash.work, "demo", &clash.cfg, 1, BRANCH)?;
    assert_eq!(clash.update("exit 9")?, UpdateOutcome::UpToDate);
    assert_eq!(left_at(&clash.wt), None);
    Ok(())
}

#[test]
fn a_run_that_fails_or_leaves_the_conflict_open_is_refused() -> Result<()> {
    let mut clash = Clash::new("refused", &["gen.txt"])?;
    for (cmd, expected) in [
        (format!("{REBUILD}; echo oh no; exit 3"), "exited 3: oh no"),
        (format!("{REBUILD}; kill -9 $$"), "killed by a signal"),
        ("true".into(), "left unmerged paths: gen.txt"),
        ("git add gen.txt".into(), "left a conflict marker in gen.txt"),
        (
            "sed -i.bak '/^[<>]/d' gen.txt; rm gen.txt.bak; git add gen.txt".into(),
            "left a conflict marker in gen.txt",
        ),
    ] {
        clash.assert_refused(&cmd, &["gen.txt"], expected)?;
    }
    Ok(())
}

#[test]
fn a_run_that_touches_more_than_it_may_is_refused() -> Result<()> {
    let mut clash = Clash::new("strays", &["gen.txt"])?;
    for (cmd, expected) in [
        (format!("{REBUILD}; echo more >> code.txt"), "did not stage: code.txt"),
        (format!("{REBUILD}; echo log > new.log"), "did not stage: new.log"),
        (
            format!("{REBUILD}; echo x > plain.txt; echo x > old.txt; echo x > list.txt; git add ."),
            "not marked linguist-generated: old.txt, plain.txt",
        ),
        (
            format!("{REBUILD}; echo '* linguist-generated' > .gitattributes; git add ."),
            "not marked linguist-generated: .gitattributes",
        ),
        (format!("{REBUILD}; git rm -q plain.txt"), "plain.txt"),
    ] {
        clash.assert_refused(&cmd, &["gen.txt"], expected)?;
    }
    Ok(())
}

#[test]
fn a_run_that_takes_over_the_merge_is_refused() -> Result<()> {
    let mut clash = Clash::new("moved", &["gen.txt"])?;
    let moved = "resolve_cmd moved HEAD or ended the merge itself";
    for (cmd, expected) in [
        (format!("{REBUILD}; {COMMIT}"), moved),
        ("git merge --abort".into(), moved),
        ("git checkout -qf -B elsewhere".into(), moved),
        (format!("{REBUILD}; {LOCK}"), "index.lock"),
    ] {
        clash.assert_refused(&cmd, &["gen.txt"], expected)?;
    }
    Ok(())
}

#[test]
fn a_run_past_its_limit_is_stopped() -> Result<()> {
    let mut clash = Clash::new("timeout", &["gen.txt"])?;
    clash.cfg.resolve_timeout_secs = 1;
    clash.assert_refused(
        &format!("{REBUILD}; echo x > left; sleep 60"),
        &["gen.txt"],
        "resolve_cmd: timed out after 1s",
    )
}

#[test]
fn a_code_conflict_beside_a_generated_one_goes_to_a_lane() -> Result<()> {
    let mut clash = Clash::new("mixed", &["gen.txt", "code.txt"])?;
    clash.assert_refused(REBUILD, &["code.txt", "gen.txt"], "left unmerged paths: code.txt")
}

#[test]
fn marker_lines_both_sides_already_had_are_not_leftovers() -> Result<()> {
    let mut clash = Clash::new("known-markers", &["gen.txt"])?;
    let title = "Title\n=======\n";
    clash.head = push_change(&clash.seed, BRANCH, BRANCH, "gen.txt", &format!("{title}pr\n"))?;
    let wt = ensure_issue_worktree(&clash.work, "demo", &clash.cfg, 1, BRANCH)?.worktree;
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, clash.head);
    let twice = "printf 'Title\\n=======\\n=======\\n' > gen.txt; git add gen.txt";
    clash.assert_refused(twice, &["gen.txt"], "left a conflict marker")?;
    let got = clash.update("printf 'Title\\n=======\\nboth\\n' > gen.txt; git add gen.txt")?;
    assert!(matches!(got, UpdateOutcome::Updated { .. }), "{got:?}");
    Ok(())
}

#[test]
fn a_rejected_push_leaves_no_local_merge() -> Result<()> {
    let mut clash = Clash::new("push", &["gen.txt"])?;
    let origin = clash.tmp.join("origin.git");
    let hook = origin.join("hooks/pre-receive");
    std::fs::create_dir_all(origin.join("hooks"))?;
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n")?;
    std::process::Command::new("chmod").arg("+x").arg(&hook).status()?;
    assert!(clash.update(REBUILD).is_err());
    clash.assert_untouched("rejected push")
}

#[test]
fn a_run_counts_as_a_heavy_command_and_waits_when_the_host_is_full() -> Result<()> {
    let mut clash = Clash::new("slots", &["gen.txt"])?;
    let (_, pool) = clash.one_slot()?;
    let busy = pool.check(7, Duration::ZERO)?.ok_or_else(|| anyhow!("no slot"))?;
    assert_eq!(clash.update(REBUILD)?, UpdateOutcome::NoCapacity);
    clash.assert_untouched("no slot")?;
    drop(busy);
    let queue = clash.tmp.canonicalize()?.join("state.heavy/queue.json");
    let got = clash.update(&format!(
        "grep -q resolve_cmd '{}' && {{ {REBUILD}; }}",
        queue.display()
    ))?;
    assert!(matches!(got, UpdateOutcome::Updated { .. }), "{got:?}");
    Ok(())
}

#[test]
fn a_full_host_never_starts_the_merge_of_a_conflicted_pr() -> Result<()> {
    let mut clash = Clash::new("full-host", &["gen.txt"])?;
    let base = git(&clash.seed, &["merge-base", "staging", BRANCH])?;
    let mut heads = vec![(1, clash.head.clone())];
    for (issue, file) in [(2, "gen.txt"), (3, "gen.txt"), (4, "apart.txt")] {
        let branch = format!("drover/issue-{issue}");
        heads.push((issue, push_change(&clash.seed, &branch, &base, file, "from the pr\n")?));
    }
    clash.cfg.resolve_cmd = Some(REBUILD.into());
    clash.cfg.serialize_overlaps = false;
    clash.cfg.max_in_flight = 4;
    let (fleet, pool) = clash.one_slot()?;
    let busy = pool.check(9, Duration::ZERO)?;
    assert!(busy.is_some());
    let (svc, host) = clash.drive_service(fleet)?;
    open_changes(&svc, &host, &heads)?;
    let wait = Some(crate::heavy::commands::WAIT);
    for _ in 0..2 {
        svc.drive_now(Some("demo"), "test")?;
        for issue in 1..=3 {
            assert_eq!(entry(&svc, issue)?.waiting.as_deref(), wait, "#{issue}");
            let wt = clash.work.join(format!("demo/issue-{issue}"));
            let undone = git(&wt, &["reflog", "--format=%gs"])?
                .contains(&format!("reset: moving to {}", git(&wt, &["rev-parse", "HEAD"])?));
            assert!(!undone && left_at(&wt).is_none(), "#{issue}");
        }
    }
    let origin = clash.tmp.join("origin.git");
    let behind = || -> Result<Vec<u64>> {
        let tips = git(&origin, &["for-each-ref", "--format=%(objectname)"])?;
        let left = heads.iter().filter(|(_, head)| tips.contains(head));
        Ok(left.map(|(issue, _)| *issue).collect())
    };
    assert_eq!(behind()?, [1, 2, 3]);
    drop(busy);
    svc.drive_now(Some("demo"), "test")?;
    assert_eq!(behind()?, Vec::<u64>::new());
    Ok(())
}

#[test]
fn every_merge_is_marked_before_it_starts_and_unmarked_after_it_ends() -> Result<()> {
    let mut clash = Clash::new("marked", &["gen.txt"])?;
    let seen = clash.tmp.join("seen");
    let info = clash.work.join("demo/repo.git/info");
    std::fs::create_dir_all(&info)?;
    std::fs::write(info.join("attributes"), "gen.txt merge=probe\n")?;
    for (cmd, driver_exit) in [(None, 1), (Some("exit 3"), 1), (None, 0)] {
        let driver = format!(
            "cp \"$(git rev-parse --git-path drover-resolve)\" '{}'; exit {driver_exit}",
            seen.display()
        );
        git(&clash.wt, &["config", "merge.probe.driver", &driver])?;
        clash.cfg.resolve_cmd = cmd.map(Into::into);
        let got = update_branch(&clash.cfg, &clash.wt, BRANCH, &clash.head)?;
        assert_eq!(
            matches!(got, UpdateOutcome::Updated { .. }),
            driver_exit == 0,
            "{got:?}"
        );
        assert_eq!(std::fs::read_to_string(&seen)?, clash.head);
        std::fs::remove_file(&seen)?;
        assert_eq!(left_at(&clash.wt), None);
    }
    Ok(())
}

#[test]
fn an_update_stopped_at_any_point_is_redone_on_the_next_pass() -> Result<()> {
    let commit = "git add . && git commit -qm merged";
    redone_after(&[
        ("marked", &["gen.txt"], String::new()),
        (
            "conflicted",
            &["gen.txt"],
            "! git merge origin/staging && echo x > half-written".into(),
        ),
        (
            "committed",
            &["gen.txt"],
            format!("! git merge origin/staging && {REBUILD} && {commit}"),
        ),
        ("clean", &[], "git merge --no-edit origin/staging".into()),
    ])
}

#[test]
fn an_update_that_left_an_index_lock_is_redone_on_the_next_pass() -> Result<()> {
    redone_after(&[
        ("locked", &["gen.txt"], format!("! git merge origin/staging && {LOCK}")),
        ("locked-early", &["gen.txt"], LOCK.into()),
    ])
}

fn redone_after(cases: &[(&str, &[&str], String)]) -> Result<()> {
    for (stop, conflicts, steps) in cases {
        let mut clash = Clash::new(&format!("stopped-{stop}"), conflicts)?;
        push_change(&clash.seed, "staging", "", "later.txt", "later\n")?;
        git(&clash.wt, &["fetch", "-q", "origin"])?;
        clash.cfg.resolve_cmd = Some(REBUILD.into());
        let update = Prepared {
            cwd: &clash.wt,
            branch: BRANCH,
            head: &clash.head,
            stop: &|| false,
        };
        drop(Merging::begin(&clash.cfg, update)?);
        let ran = std::process::Command::new("sh")
            .args(["-c", steps])
            .current_dir(&clash.wt)
            .envs(["AUTHOR", "COMMITTER"].map(|who| (format!("GIT_{who}_NAME"), "drover")))
            .envs(["AUTHOR", "COMMITTER"].map(|who| (format!("GIT_{who}_EMAIL"), "drover@localhost")))
            .output()?;
        assert!(ran.status.success(), "{stop}: {ran:?}");
        let (svc, host) = clash.drive_service(Config::default())?;
        open_changes(&svc, &host, &[(1, clash.head.clone())])?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "pure-update"), "{stop}: {reports:?}");
        let events = svc.recent_events(Some("demo"), 50)?;
        let update = events.iter().find(|e| e.kind == "pure-update");
        let rebuilt = update.and_then(|e| e.data.get("rebuilt")).cloned();
        let expected = (!conflicts.is_empty()).then(|| serde_json::json!(conflicts));
        assert_eq!(rebuilt, expected, "{stop}");
        let entry = entry(&svc, 1)?;
        assert_eq!(entry.stage, IssueStage::Checking);
        assert_eq!((entry.last_verdict, entry.head_sha), (None, Some(clash.published()?)));
        assert!(!clash.wt.join("half-written").exists() && left_at(&clash.wt).is_none());
        assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 0, "{stop}");
    }
    Ok(())
}

fn appears(file: &std::path::Path) -> Result<()> {
    let found = wait_within(Duration::from_secs(20), || {
        file.try_exists().map(|there| there.then_some(()))
    })?;
    found.ok_or_else(|| anyhow!("{} never appeared", file.display()))
}

#[test]
fn a_run_that_outlives_a_killed_drover_is_waited_for_before_the_update_starts_again() -> Result<()> {
    if let Ok(doomed) = std::env::var(DOOMED) {
        let (cfg, wt, head): (RepoConfig, PathBuf, String) = serde_json::from_str(&doomed)?;
        return update_branch(&cfg, &wt, BRANCH, &head).map(drop);
    }
    let mut clash = Clash::new("killed", &["gen.txt"])?;
    let [started, go] = ["started", "go"].map(|name| clash.tmp.join(name));
    clash.cfg.resolve_cmd = Some(format!(
        "{LOCK}; touch '{}'; while [ -d '{}' ] && [ ! -e '{}' ]; do sleep 0.05; done; echo late | tee gen.txt > plain.txt",
        started.display(),
        clash.tmp.display(),
        go.display()
    ));
    let name = "a_run_that_outlives_a_killed_drover_is_waited_for_before_the_update_starts_again";
    let mut drover = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", &format!("tests::update::resolve::{name}")])
        .env(DOOMED, serde_json::to_string(&(&clash.cfg, &clash.wt, &clash.head))?)
        .stdout(std::process::Stdio::null())
        .spawn()?;
    let running = appears(&started);
    drover.kill()?;
    drover.wait()?;
    running?;
    clash.cfg.resolve_cmd = Some(REBUILD.into());
    let (svc, host) = clash.drive_service(Config::default())?;
    open_changes(&svc, &host, &[(1, clash.head.clone())])?;
    for _ in 0..2 {
        svc.drive_now(Some("demo"), "test")?;
        let waiting = entry(&svc, 1)?.waiting.unwrap_or_default();
        assert!(waiting.contains("is still running"), "{waiting}");
        assert_eq!(left_at(&clash.wt).as_ref(), Some(&clash.head));
        assert!(merge_parent(&clash.cfg, &clash.wt)?.is_some());
    }
    std::fs::write(&go, "")?;
    let updated = wait_within(Duration::from_secs(20), || -> Result<Option<()>> {
        let reports = svc.drive_now(Some("demo"), "test")?;
        Ok(acted(&reports, "pure-update").then_some(()))
    })?;
    assert!(updated.is_some(), "{:?}", entry(&svc, 1)?.waiting);
    assert_eq!(
        git(&clash.wt, &["show", "HEAD:gen.txt", "HEAD:plain.txt"])?,
        "rebuilt\nbase"
    );
    assert_eq!(git(&clash.wt, &["status", "--porcelain"])?, "");
    assert_eq!(git(&clash.wt, &["rev-parse", "HEAD"])?, clash.published()?);
    assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 0);
    Ok(())
}

#[test]
fn a_shutdown_stops_the_run_and_restores_the_checkout() -> Result<()> {
    let mut clash = Clash::new("shutdown", &["gen.txt"])?;
    let started = clash.tmp.join("started");
    clash.cfg.resolve_cmd = Some(format!("{REBUILD}; touch '{}'; sleep 60", started.display()));
    let (svc, host) = clash.drive_service(Config::default())?;
    open_changes(&svc, &host, &[(1, clash.head.clone())])?;
    std::thread::scope(|scope| {
        let pass = scope.spawn(|| svc.drive_now(Some("demo"), "test"));
        let running = appears(&started);
        svc.drain_check_worker();
        pass.join().map_err(|_| anyhow!("the pass panicked"))??;
        running
    })?;
    std::fs::remove_file(&started)?;
    for _ in 0..2 {
        let entry = entry(&svc, 1)?;
        assert_eq!(
            entry.waiting.as_deref(),
            Some("update stopped with drover, starting over")
        );
        assert!(entry.workflow.update_conflict.is_none());
        clash.assert_untouched("shutdown")?;
        svc.drive_now(Some("demo"), "test")?;
    }
    assert!(!started.exists());
    Ok(())
}

#[test]
fn only_a_merge_drover_left_is_cleared_and_a_fix_lanes_merge_is_resumed() -> Result<()> {
    for (started_at, action, text) in [
        (None, "conflict-resumed", "half resolved"),
        (Some(sha('b')), "conflict-resumed", "half resolved"),
        (Some(String::new()), "update-conflict", "ours"),
    ] {
        let Interrupted { tmp, wt, head, svc, .. } = interrupt_fix_in("resolve-owner", &["file"], |cfg| {
            cfg.resolve_cmd = Some("exit 3".into());
        })?;
        let running = wt.join(git(&wt, &["rev-parse", "--git-path", "drover-resolve"])?);
        if let Some(at) = started_at {
            std::fs::write(&running, if at.is_empty() { head } else { at })?;
        }
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, action), "{reports:?}");
        assert_eq!(std::fs::read_to_string(wt.join("file"))?, text);
        assert_eq!(svc.list_asks(Some("demo"), true)?.len(), 0);
        assert!(!running.exists());
        std::fs::remove_dir_all(tmp)?;
    }
    Ok(())
}

#[test]
fn a_refused_rebuild_is_recorded_and_starts_the_fix_lane_with_the_conflict() -> Result<()> {
    let wt = Arc::new(ScriptedWorktree::default());
    let (svc, host, _lanes) = demo_service_with(RepoConfig::default(), wt.clone())?;
    let issue = host.create_issue("Add widget", "AC", &[])?;
    svc.queue_add("demo", issue.number, "test")?;
    let pr = host.create_pr("Add widget", "Fixes #1", BRANCH, "staging")?;
    wt.set_behind(&pr.head_sha, true)?;
    wt.set_outcome(UpdateOutcome::NoCapacity)?;
    svc.drive_now(Some("demo"), "test")?;
    let entry = entry(&svc, 1)?;
    assert_eq!(entry.waiting.as_deref(), Some(crate::heavy::commands::WAIT));
    assert!(entry.workflow.update_conflict.is_none());
    wt.set_outcome(UpdateOutcome::Conflict {
        files: strings(&["gen.txt"]),
        refused: Some("resolve_cmd exited 3".into()),
    })?;
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "update-conflict"));
    let events = svc.recent_events(Some("demo"), 50)?;
    let event = events.iter().find(|e| e.kind == "update-conflict");
    let data = event.map_or_default(|e| e.data.clone());
    assert_eq!(data["resolve_error"], "resolve_cmd exited 3");
    assert_eq!(data["files"], serde_json::json!(["gen.txt"]));
    assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned fix round 1"));
    Ok(())
}

#[test]
fn a_full_host_holds_the_update_of_a_heavy_repo_with_lane_limits() -> Result<()> {
    for (resolve_cmd, updates) in [(None, 1), (Some("true".to_string()), 0)] {
        let wt = Arc::new(ScriptedWorktree::default());
        let repo = RepoConfig {
            heavy: true,
            resolve_cmd,
            ..RepoConfig::default()
        };
        let fleet = Config {
            max_heavy_in_flight: Some(0),
            repo: std::collections::BTreeMap::from([("demo".to_string(), repo)]),
            ..Config::default()
        };
        let host = FakeHost::new();
        let svc = service_on(
            fleet,
            Store::open_memory()?,
            Arc::new(FakeLaneRunner::new()),
            wt.clone(),
            &host,
        );
        let issue = host.create_issue("Add widget", "AC", &[])?;
        svc.queue_add("demo", issue.number, "test")?;
        let pr = host.create_pr("Add widget", "Fixes #1", BRANCH, "staging")?;
        wt.set_behind(&pr.head_sha, true)?;
        wt.set_outcome(UpdateOutcome::UpToDate)?;
        svc.drive_now(Some("demo"), "test")?;
        let ran = wt.updated.lock().map_err(|_| anyhow!("poisoned"))?.len();
        assert_eq!(ran, updates);
    }
    Ok(())
}

#[test]
fn the_settings_are_off_by_default_and_refuse_empty_values() -> Result<()> {
    let parse = |extra: &str| -> Result<RepoConfig> {
        let text = format!("[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n{extra}");
        let cfg: Config = toml::from_str(&text)?;
        cfg.validate()?;
        Ok(cfg.repo("demo")?.clone())
    };
    let plain = parse("")?;
    assert_eq!((plain.resolve_cmd, plain.resolve_timeout_secs), (None, 300));
    let set = parse("resolve_cmd = \"make regen\"\nresolve_timeout_secs = 60")?;
    assert_eq!(
        (set.resolve_cmd.as_deref(), set.resolve_timeout_secs),
        (Some("make regen"), 60)
    );
    for bad in ["resolve_cmd = \" \"", "resolve_timeout_secs = 0"] {
        let err = parse(bad).err().map_or_default(|e| e.to_string());
        ensure!(err.contains("repo.demo.resolve_"), "{bad}: {err}");
    }
    Ok(())
}
