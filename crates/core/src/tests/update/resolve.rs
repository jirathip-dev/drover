use super::{
    acted, demo_service_with, finish, git, interrupt_fix_in, push_change, seed_shared_file, set_pr_head, sha, strings,
    updated_to, Interrupted, ScriptedWorktree,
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
use crate::worktree::{merge_parent, update_branch, UpdateOutcome};
use anyhow::{anyhow, ensure, Result};
use drover_checks::test_support::{init_git_fixture, Clash, BRANCH, LOCK, REBUILD};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const DOOMED: &str = "DROVER_TEST_DOOMED_UPDATE";

fn drive_service(clash: &Clash, mut fleet: Config) -> Result<(DroverService, FakeHost)> {
    let mut repo = clash.cfg.clone();
    repo.check_cmd = Some("true".into());
    fleet.repo.insert("demo".into(), repo);
    let host = FakeHost::new();
    let work_dir = clash.work.clone();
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
    let (svc, host) = drive_service(&clash, fleet)?;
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
        let (svc, host) = drive_service(&clash, Config::default())?;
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
    clash.cfg.env.insert("TMPDIR".into(), clash.tmp.display().to_string());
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
    let (svc, host) = drive_service(&clash, Config::default())?;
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
    let (svc, host) = drive_service(&clash, Config::default())?;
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
        let Interrupted {
            _tmp, wt, head, svc, ..
        } = interrupt_fix_in("resolve-owner", &["file"], |cfg| {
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
    }
    Ok(())
}

#[test]
fn a_refused_rebuild_is_recorded_and_starts_the_fix_lane_with_the_conflict() -> Result<()> {
    let wt = Arc::new(ScriptedWorktree::default());
    let (svc, host, _lanes) = demo_service_with(RepoConfig::default(), wt.clone())?;
    crate::tests::queued(&svc, &host, "Add widget", "AC")?;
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
        crate::tests::queued(&svc, &host, "Add widget", "AC")?;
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
    assert_eq!((plain.resolve_cmd, plain.rebuild.resolve_timeout_secs), (None, 300));
    let set = parse("resolve_cmd = \"make regen\"\nresolve_timeout_secs = 60")?;
    assert_eq!(
        (set.resolve_cmd.as_deref(), set.rebuild.resolve_timeout_secs),
        (Some("make regen"), 60)
    );
    let files = |list: &str| format!("resolve_cmd = \"make regen\"\nresolve_files = {list}");
    assert_eq!(parse(&files("[\"gen/a.txt\"]"))?.rebuild.resolve_files, ["gen/a.txt"]);
    let orphan = "resolve_files = [\"gen/a.txt\"]".to_string();
    let paths = ["", "/a", "./a", "../a", "gen/"].map(|bad| files(&format!("[\"{bad}\"]")));
    let empty = ["resolve_cmd = \" \"", "resolve_timeout_secs = 0"].map(String::from);
    let premerge = ["premerge_cmd = \" \"", "premerge_timeout_secs = 0"].map(String::from);
    for bad in paths.iter().chain(&empty).chain([&orphan]).chain(&premerge) {
        let err = parse(bad).err().map_or_default(|e| e.to_string());
        let key = if premerge.contains(bad) {
            "premerge_"
        } else {
            "resolve_"
        };
        ensure!(err.contains(&format!("repo.demo.{key}")), "{bad}: {err}");
    }
    let quick = |repo: &RepoConfig| (repo.rebuild.premerge_cmd.clone(), repo.rebuild.premerge_timeout_secs);
    assert_eq!(quick(&parse("")?), (None, 60));
    let set = parse("premerge_cmd = \"make dates\"\npremerge_timeout_secs = 5")?;
    assert_eq!(quick(&set), (Some("make dates".into()), 5));
    Ok(())
}

const LIST: &str = ".drover/arch-baseline.txt";
const GATEKEEPER: &str = r#"#!/bin/sh
[ "$*" = "baseline core/arch" ] || exit 2
while read -r file most; do
    now=$(($(wc -l <"$file")))
    [ "$now" -le "$most" ] || { echo "new $file $now" >&2; exit 1; }
    echo "$file $now"
done <.drover/arch-baseline.txt >list.new && mv list.new .drover/arch-baseline.txt
"#;

struct Listed {
    clash: Clash,
    earlier: String,
}

fn listed(tag: &str, earlier: [&str; 2], later: [&str; 2]) -> Result<Listed> {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, seed, work, mut cfg) = init_git_fixture(&format!("listed-{tag}"))?;
    let ci = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ci/rebuild-arch-baseline.sh");
    for dir in ["ci", ".gatekeeper", ".drover"] {
        std::fs::create_dir_all(seed.join(dir))?;
    }
    std::fs::copy(ci, seed.join("ci/rebuild-arch-baseline.sh"))?;
    std::fs::write(seed.join(".gatekeeper/run"), GATEKEEPER)?;
    std::fs::set_permissions(seed.join(".gatekeeper/run"), std::fs::Permissions::from_mode(0o755))?;
    let change = |branch: &str, from: &str, [a, b]: [&str; 2]| -> Result<String> {
        if !from.is_empty() {
            git(&seed, &["checkout", "-q", "-B", branch, from])?;
        }
        let text = |lines: &str| lines.chars().map(|c| format!("{c}\n")).collect::<String>();
        std::fs::write(seed.join("a.rs"), text(a))?;
        std::fs::write(seed.join("b.rs"), text(b))?;
        git(&seed, &["add", "."])?;
        push_change(
            &seed,
            branch,
            "",
            LIST,
            &format!("a.rs {}\nb.rs {}\n", a.len(), b.len()),
        )
    };
    let base = change("staging", "", ["0123456789", "0123456789"])?;
    let earlier = change(BRANCH, &base, earlier)?;
    let head = change("drover/issue-2", &base, later)?;
    let cmd = "ci/rebuild-arch-baseline.sh";
    cfg.resolve_cmd = Some(cmd.into());
    let wt = work.join("demo/issue-2");
    let clash = Clash {
        tmp,
        seed,
        work,
        wt,
        cfg,
        head,
    };
    Ok(Listed { clash, earlier })
}

#[test]
fn issue_508_the_line_count_list_is_rebuilt_unless_code_conflicts_or_a_file_grew() -> Result<()> {
    let shorter = ["01234567", "0123456789"];
    for (tag, later, refused) in [
        ("alone", ["0123456789", "3456789"], None),
        ("code", ["0123456x", "3456789"], Some("only a conflict in")),
        ("grew", ["ab01234567", "3456789"], Some("new a.rs 10")),
    ] {
        let Listed { clash, earlier } = listed(tag, shorter, later)?;
        git(
            &clash.seed,
            &["push", "-q", "origin", &format!("{earlier}:refs/heads/staging")],
        )?;
        let (svc, host) = drive_service(&clash, Config::default())?;
        host.create_issue("Landed", "AC", &[])?;
        open_changes(&svc, &host, &[(2, clash.head.clone())])?;
        let updated = svc.drive_now(Some("demo"), "test")?;
        let events = svc.recent_events(Some("demo"), 50)?;
        let error = events.iter().find_map(|e| e.data.get("resolve_error")?.as_str());
        assert_eq!(acted(&updated, "pure-update"), refused.is_none(), "{tag}: {updated:?}");
        if let Some(why) = refused {
            assert!(error.is_some_and(|e| e.contains(why)), "{tag}: {error:?}");
            let next = svc.drive_now(Some("demo"), "test")?;
            assert!(acted(&next, "spawned fix round 1"), "{tag}: {next:?}");
            continue;
        }
        let list = git(&clash.wt, &["show", &format!("HEAD:{LIST}")])?;
        assert_eq!((list.as_str(), error), ("a.rs 8\nb.rs 7", None));
    }
    Ok(())
}

#[test]
fn issue_508_a_pr_is_not_held_when_only_a_rebuilt_file_conflicts() -> Result<()> {
    for (files, held) in [(vec![], true), (strings(&[LIST]), false)] {
        let sides = (["01234567", "0123456789"], ["0123456789", "3456789"]);
        let Listed { mut clash, earlier } = listed("held", sides.0, sides.1)?;
        clash.cfg.rebuild.resolve_files = files;
        let (svc, host) = drive_service(&clash, Config::default())?;
        open_changes(&svc, &host, &[(1, earlier), (2, clash.head.clone())])?;
        svc.drive_now(Some("demo"), "test")?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "review lane drv-demo-1-review"), "{reports:?}");
        let waiting = entry(&svc, 2)?.waiting.unwrap_or_default();
        assert_eq!(
            !acted(&reports, "review lane drv-demo-2-review"),
            held,
            "{waiting}: {reports:?}"
        );
        assert_eq!(waiting.starts_with("held behind #1"), held, "{waiting}");
    }
    Ok(())
}

#[test]
fn issue_507_a_pr_with_passed_checks_goes_ahead_of_one_in_a_fix_lane() -> Result<()> {
    let wt = Arc::new(ScriptedWorktree::default());
    let (svc, host, lanes) = demo_service_with(RepoConfig::default(), wt.clone())?;
    let (first, second) = seed_shared_file(&svc, &host, &lanes, &wt)?;
    host.post_commit_status(&first.head_sha, "failure", "drover/checks", "failed")?;
    let tick = || svc.drive_now(Some("demo"), "test");
    let passed = || svc.with_store_ro(|s| s.events_of_kinds("demo", &["passed-over"]))?;
    assert!(acted(&tick()?, "spawned fix round 1"));
    let updated = sha('d');
    wt.set_behind(&second.head_sha, true)?;
    wt.set_outcome(updated_to(&updated, &[]))?;
    assert!(acted(&tick()?, "pure-update"));
    set_pr_head(&host, second.number, &updated)?;
    wt.set_behind(&updated, false)?;
    assert!(acted(&tick()?, "checks passed"));
    assert_eq!(passed()?, []);
    for _ in 0..2 {
        let reports = tick()?;
        assert!(acted(&reports, "spawned review lane drv-demo-2-review"), "{reports:?}");
        let events = passed()?;
        let told: Vec<_> = events.iter().map(|e| (e.issue, &e.data)).collect();
        let data = serde_json::json!({"peer": 1, "stage": "fix", "round": 1, "files": ["src/lib.rs"],
            "pr": second.number, "head_sha": updated});
        assert_eq!(told, [(Some(2), &data)]);
        lanes.with_state(|s| s.lanes.remove("drv-demo-2-review"))?;
        let mut ahead = entry(&svc, 1)?;
        ahead.round += 1;
        svc.with_store_ro(|s| s.queue_upsert(&ahead))??;
    }
    tick()?;
    finish(&lanes, "drv-demo-2-review", "VERDICT: PASS")?;
    assert!(acted(&tick()?, "merged PR"));

    let (fixed, merged) = (sha('e'), sha('f'));
    finish(&lanes, "drv-demo-1-fix", "done")?;
    set_pr_head(&host, first.number, &fixed)?;
    wt.set_behind(&fixed, true)?;
    wt.set_outcome(updated_to(&merged, &[]))?;
    assert!(acted(&tick()?, "pure-update"));
    set_pr_head(&host, first.number, &merged)?;
    wt.set_behind(&merged, false)?;
    let checked = tick()?;
    assert!(
        acted(&checked, "checks passed") && !acted(&checked, "review lane"),
        "{checked:?}"
    );
    assert!(acted(&tick()?, "spawned review lane drv-demo-1-review"));
    Ok(())
}
