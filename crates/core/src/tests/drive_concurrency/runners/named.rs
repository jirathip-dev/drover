use super::slots::{busy_host, row, slots};
use super::{fifo, script, set_pr_head, sh_git, Arc, CheckState, Config, Context, DroverService, Path, PathBuf};
use super::{RepoHost, Result, Rig, RunnerName, Store};
use crate::check_runner::{RUNNER_WAIT, WORKER_WAIT};
use crate::model::RunnerSkip;
use std::cell::Cell;
use std::time::Duration;

const NAME: &str = "nimbus-2";
const ADAPTER: &str = r#"#!/bin/sh
ctl=CTL
[ "$1" = fits ] || exec "$ctl/runners" "$@"
echo "fits names=${DROVER_PRIVATE_NAMES:-none} $3 $(git -C "$5" rev-parse HEAD) $7" >>"$ctl/log"
[ ! -f "$ctl/keep" ] || { cat "$ctl/keep" >&2; exit 75; }
"#;

thread_local!(static REMOTE: Cell<RunnerName> = const { Cell::new(RunnerName::Runners) });

pub(super) fn remote() -> RunnerName {
    REMOTE.get()
}

pub(super) fn by() -> &'static str {
    if remote().is_named() {
        NAME
    } else {
        "runners"
    }
}

pub(super) fn call() -> &'static str {
    if remote().is_named() {
        "run --repo demo --status"
    } else {
        "run --tag linux --shared"
    }
}

pub(super) fn adapter(ctl: &Path) -> Result<PathBuf> {
    let bin = ctl.join(by());
    if remote().is_named() {
        script(&bin, &ADAPTER.replace("CTL", &ctl.display().to_string()))?;
    }
    Ok(bin)
}

fn use_own_runner() -> Result<()> {
    REMOTE.set(RunnerName::try_from(NAME.to_string()).map_err(anyhow::Error::msg)?);
    Ok(())
}

macro_rules! also_with_an_own_runner {
    ($($test:ident)*) => { $(
        #[test]
        fn $test() -> Result<()> {
            use_own_runner()?;
            super::$test()
        }
    )* };
}

also_with_an_own_runner! {
    a_remote_red_uses_a_fix_round_and_a_private_name_never_leaves
    only_the_pr_and_its_base_are_sent_and_every_commit_is_scanned_first
    a_runner_without_a_verdict_falls_back_and_uses_no_fix_round
    a_timeout_stops_the_remote_run_before_the_next_runner_starts
    a_manual_drive_holds_a_slot_for_its_remote_check
    a_local_check_runs_beside_several_remote_ones_without_sharing_a_slot
    moving_a_repo_applies_to_the_next_check_and_keeps_the_running_one
    a_restart_leaves_a_remote_check_in_flight_alone_until_it_ends
    a_shutdown_ends_the_remote_check_and_the_next_drover_starts_it_over
    gates_the_machine_cannot_run_finish_on_the_local_worker
    a_remote_runner_needs_the_owners_switch_the_repo_and_a_provable_gate
}

#[test]
fn a_check_that_belongs_here_takes_a_local_slot_and_is_asked_about_once() -> Result<()> {
    use_own_runner()?;
    let r = Rig::new("named-here", "pass", |cfg| {
        cfg.repo.values_mut().for_each(|r| r.max_in_flight = 2);
    })?;
    std::fs::write(r.ctl.join("keep"), "looking\n400s of results can be reused\n")?;
    fifo(&r.ctl.join("here"))?;
    let issues = [r.building()?, r.building()?];
    r.svc.drive_now(Some("demo"), "test")?;
    let (_, first) = r.open_pr(issues[0], "one", &[])?;
    let (_, second) = r.open_pr(issues[1], "two", &[])?;
    for _ in 0..3 {
        r.start()?;
    }
    let started = r.event("checks-started")?.data;
    assert_eq!(started["runner"], "local");
    assert_eq!(started["skipped"][0]["why"], "400s of results can be reused");
    assert_eq!(r.waiting(issues[1])?, WORKER_WAIT);
    assert_eq!(r.count(&format!("fits names=none demo {second} origin/staging"))?, 1);
    r.let_go("here")?;
    r.svc.wait_check_worker();
    std::fs::remove_file(r.ctl.join("here"))?;
    r.tick()?;
    for head in [first, second] {
        assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    }
    assert_eq!((r.count("runners")?, r.count("fits")?), (0, 2));
    Ok(())
}

#[test]
fn a_cloud_check_holds_no_command_slot_and_its_fallback_waits_for_one() -> Result<()> {
    use_own_runner()?;
    let mut r = Rig::new("named-commands", "pass", |cfg| {
        let shell = cfg.work_dir.with_file_name("shell");
        drop(script(&shell, "#!/bin/sh\nexec /bin/sh -c \"$2\"\n"));
        cfg.state_db = cfg.work_dir.with_file_name("commands.db");
        (cfg.heavy_commands, cfg.heavy_shells, cfg.max_heavy_in_flight) = (true, vec![shell], Some(1));
        cfg.repo.values_mut().for_each(|r| r.heavy = true);
        let file = cfg.work_dir.with_file_name("commands.toml");
        drop(cfg.save(&file));
        crate::heavy::commands::configure(cfg, Some(&file));
    })?;
    let brief = Duration::from_millis(50);
    r.svc = Arc::new(r.another()?.with_slot(|slot| slot.command_wait = brief));
    let cfg = r.svc.config_snapshot()?;
    let pool = cfg.repo("demo")?.command_pool.clone();
    let taken = pool.map(|p| p.check(99, Duration::ZERO)).transpose()?.flatten();
    assert!(taken.is_some());
    let (_, head) = r.pr("cloud")?;
    r.tick()?;
    assert_eq!((r.state(&head)?, r.count("runners")?), (Some(CheckState::Pass), 1));
    r.mode("unavailable")?;
    let (issue, head) = r.pr("fallback")?;
    r.tick()?;
    r.tick()?;
    assert_eq!(r.waiting(issue)?, crate::heavy::commands::WAIT);
    assert_eq!((r.state(&head)?, r.entry(issue)?.round), (None, 0));
    drop(taken);
    r.tick()?;
    assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    assert_eq!(r.event("checks-pass")?.data["runner"], "local");
    Ok(())
}

fn kept_here(tag: &str) -> Result<(Rig, Arc<DroverService>, u64, String)> {
    use_own_runner()?;
    let r = Rig::new(tag, "pass", |_| {})?;
    edit(&r, |_| {})?;
    let svc = Arc::new(r.another()?.with_config_path(r.dir.join("drover.toml")));
    std::fs::write(r.ctl.join("keep"), "saved here\n")?;
    let (issue, head) = r.pr("evidence")?;
    let host = busy_host(&r.dir)?;
    svc.drive_daemon(None, "tick")?;
    drop(host);
    assert_eq!((r.waiting(issue)?.as_str(), r.count("fits")?), (WORKER_WAIT, 1));
    Ok((r, svc, issue, head))
}

fn edit(r: &Rig, change: impl Fn(&mut Config)) -> Result<()> {
    let mut cfg = r.cfg.clone();
    change(&mut cfg);
    cfg.save(&r.dir.join("drover.toml"))
}

fn without_local(cfg: &mut Config) {
    cfg.repo.values_mut().for_each(|r| r.check_runners = vec![remote()]);
}

#[test]
fn a_choice_for_this_host_that_an_edit_ended_does_not_come_back() -> Result<()> {
    for (tag, off, reason) in [("local-back", false, RUNNER_WAIT), ("on-again", true, WORKER_WAIT)] {
        let (r, svc, issue, head) = kept_here(tag)?;
        let _host = busy_host(&r.dir)?;
        let machine = r.busy_machine(900, "h")?;
        let turned_off = |cfg: &mut Config| cfg.check_runner.values_mut().for_each(|r| r.enabled = false);
        edit(&r, if off { turned_off } else { without_local })?;
        svc.drive_daemon(None, "tick")?;
        assert!(r.waiting(issue)?.starts_with(reason), "{tag}");
        assert_eq!(r.entry(issue)?.workflow.runner_skips, [], "{tag}");
        drop(machine);
        std::fs::remove_file(r.ctl.join("keep"))?;
        edit(&r, |_| {})?;
        svc.drive_daemon(None, "tick")?;
        svc.wait_check_worker();
        assert_eq!(
            (r.state(&head)?, r.count("fits")?),
            (Some(CheckState::Pass), 2),
            "{tag}"
        );
        assert_eq!(r.event("checks-pass")?.data["runner"], NAME, "{tag}");
    }
    Ok(())
}

fn restarted(r: &Rig, change: impl Fn(&mut Config)) -> Result<Arc<DroverService>> {
    let mut cfg = r.cfg.clone();
    change(&mut cfg);
    let next = Rig::service(&r.dir, &cfg, &r.host, &r.lanes, r.measure, &r.limits)?;
    Ok(Arc::new(next.with_config_path(r.dir.join("drover.toml"))))
}

#[test]
fn a_choice_that_an_edit_of_a_paused_repo_ended_does_not_come_back() -> Result<()> {
    let paused_without_local = |cfg: &mut Config| {
        without_local(cfg);
        cfg.repo.values_mut().for_each(|r| r.paused = true);
    };
    for (tag, restarts) in [("paused-edit", 0), ("paused-restart", 1), ("paused-restarts", 2)] {
        let (r, mut svc, issue, head) = kept_here(tag)?;
        std::fs::remove_file(r.ctl.join("keep"))?;
        edit(&r, paused_without_local)?;
        if restarts > 0 {
            svc = restarted(&r, paused_without_local)?;
        }
        svc.drive_daemon(None, "tick")?;
        assert_eq!(r.entry(issue)?.workflow.runner_skips, [], "{tag}");
        let _host = busy_host(&r.dir)?;
        edit(&r, |_| {})?;
        if restarts > 1 {
            svc = restarted(&r, |_| {})?;
        }
        svc.drive_daemon(None, "tick")?;
        svc.wait_check_worker();
        let went = (r.state(&head)?, r.count("fits")?);
        assert_eq!(went, (Some(CheckState::Pass), 2), "{tag}");
        assert_eq!(r.event("checks-pass")?.data["runner"], NAME, "{tag}");
    }
    Ok(())
}

#[test]
fn a_manual_check_records_where_it_runs_and_why() -> Result<()> {
    use_own_runner()?;
    for (tag, keep, why, starts) in [
        ("manual-kept", true, "saved here", 1),
        ("manual-fallback", false, "no VM created: over usd_month", 2),
    ] {
        let r = Rig::new(tag, "unavailable", |_| {})?;
        if keep {
            std::fs::write(r.ctl.join("keep"), "saved here\n")?;
        }
        let (issue, head) = r.pr("evidence")?;
        r.svc.drive_now(Some("demo"), "test")?;
        assert_eq!(r.state(&head)?, Some(CheckState::Pass), "{tag}");
        assert_eq!(r.entry(issue)?.workflow.runner_skips, [], "{tag}");
        let started = r.event("checks-started")?;
        let skipped = serde_json::json!([{"runner": NAME, "why": why}]);
        let number = r.entry(issue)?.pr_number;
        let expected = serde_json::json!({"pr": number, "head_sha": head, "runner": "local", "skipped": skipped});
        assert_eq!((started.issue, started.data), (Some(issue), expected), "{tag}");
        let all = r.svc.recent_events(Some("demo"), 200)?;
        assert_eq!(
            all.iter().filter(|e| e.kind == "checks-started").count(),
            starts,
            "{tag}"
        );
    }
    Ok(())
}

#[test]
fn both_calls_run_the_owners_program_and_never_one_from_the_commit() -> Result<()> {
    use_own_runner()?;
    let r = Rig::new("named-program", "pass", |_| {})?;
    let (ctl, bin) = (r.ctl.display(), r.ctl.join(NAME));
    let logged = |then: &str| format!("#!/bin/sh\necho \"called $0 $1\" >>{ctl}/log\n{then}\n");
    script(
        &bin,
        &logged(&format!("[ \"$1\" = fits ] || exec {ctl}/runners \"$@\"")),
    )?;
    edit(&r, |_| {})?;
    let svc = Arc::new(r.another()?.with_config_path(r.dir.join("drover.toml")));
    let (issue, _) = r.pr("evidence")?;
    let wt = r.dir.join(format!("wt-{issue}"));
    script(&wt.join(NAME), &logged("exit 75"))?;
    sh_git(&wt, &["add", "."])?;
    sh_git(&wt, &["commit", "-qm", "a program of the same name"])?;
    let head = sh_git(&wt, &["rev-parse", "HEAD"])?;
    let number = r.host.list_open_prs()?.first().context("open PR")?.number;
    set_pr_head(&r.host, number, &head)?;
    edit(&r, |cfg| {
        let bin = Some(Path::new(".").join(NAME));
        cfg.check_runner.values_mut().for_each(|r| r.bin.clone_from(&bin));
    })?;
    svc.drive_daemon(None, "tick")?;
    svc.wait_check_worker();
    let error = r.event("check-runners-invalid")?.data["error"].to_string();
    assert!(error.contains("bin must be a full path"), "{error}");
    let log = r.log()?;
    let called: Vec<_> = log.iter().filter(|l| l.starts_with("called ")).collect();
    let own = |call: &str| format!("called {} {call}", bin.display());
    assert_eq!(called, [&own("fits"), &own("run")]);
    assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    Ok(())
}

#[test]
fn a_new_repo_whose_lanes_would_share_their_names_is_not_taken_over() -> Result<()> {
    let r = Rig::new("same-lane-names", "pass", |_| {})?;
    let path = r.dir.join("drover.toml");
    let mut cfg = r.cfg.clone();
    let demo = cfg.repo.get("demo").context("no repo")?.clone();
    cfg.repo.insert("a.b".into(), demo.clone());
    cfg.save(&path)?;
    let svc = Arc::new(r.another()?.with_config_path(path.clone()));
    cfg.repo.insert("a-b".into(), demo);
    cfg.save(&path)?;
    svc.drive_daemon(None, "tick")?;
    let error = r.event("check-runners-invalid")?.data["error"].to_string();
    assert!(error.contains("`a.b`") && error.contains("`a-b`"), "{error}");
    assert!(!svc.read_cfg()?.repo.contains_key("a-b"));
    Ok(())
}

#[test]
fn a_failed_runner_that_is_busy_too_keeps_its_reason() -> Result<()> {
    use_own_runner()?;
    let r = Rig::new("named-failed-busy", "unavailable", without_local)?;
    let (issue, _) = r.pr("evidence")?;
    r.tick()?;
    let _machine = r.busy_machine(900, "h")?;
    r.tick()?;
    let why = format!("no check runner can take this PR: {NAME}: no VM created: over usd_month");
    assert_eq!(r.waiting(issue)?, why);
    assert_eq!(slots(&r.svc)?, [row("Host", 0, 0), row(NAME, 1, 0)]);
    Ok(())
}

#[test]
fn a_check_kept_here_goes_to_its_runner_once_an_edit_removes_local() -> Result<()> {
    let (r, svc, _, head) = kept_here("named-moved")?;
    let _host = busy_host(&r.dir)?;
    edit(&r, without_local)?;
    svc.drive_daemon(None, "tick")?;
    svc.wait_check_worker();
    assert_eq!((r.state(&head)?, r.count("fits")?), (Some(CheckState::Pass), 1));
    let started = r.event("checks-started")?.data;
    assert_eq!(
        (&started["runner"], &started["skipped"]),
        (&NAME.into(), &serde_json::json!([]))
    );
    Ok(())
}

#[test]
fn a_started_check_names_only_the_runners_left_out_for_this_commit_now() -> Result<()> {
    use_own_runner()?;
    let r = Rig::new("named-skipped", "pass", |cfg| {
        let settings = cfg.check_runner.values().next().cloned().unwrap_or_default();
        cfg.check_runner.insert(RunnerName::Runners, settings);
        let list = [RunnerName::Runners, remote(), RunnerName::Local];
        cfg.repo.values_mut().for_each(|r| r.check_runners = list.to_vec());
    })?;
    let (issue, head) = r.pr("evidence")?;
    let mut entry = r.entry(issue)?;
    let later = Store::now_ts().saturating_add(900);
    entry.workflow.runner_skips = vec![
        RunnerSkip::new(remote(), &head, 1, "expired".into()),
        RunnerSkip::new(remote(), "older", later, "older commit".into()),
        RunnerSkip::new(RunnerName::Runners, &head, later, "no VM".into()),
    ];
    assert!(Store::open(&r.dir.join("state.db"))?.queue_save_drive(&entry)?);
    r.tick()?;
    let started = r.event("checks-started")?.data;
    let skipped = serde_json::json!([{"runner": "runners", "why": "no VM"}]);
    assert_eq!((&started["runner"], &started["skipped"]), (&NAME.into(), &skipped));
    Ok(())
}
