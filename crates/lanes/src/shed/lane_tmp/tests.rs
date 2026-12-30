use super::*;
use crate::shed::{LaneRunner, ShedRunner, SpawnSpec, StillOpen};
use anyhow::anyhow;
use shed_client::fake::Server;
use shed_client::proto::flow::Life;
use shed_client::proto::{ErrorCode, Method, RpcError};
use std::os::unix::fs::symlink;
use std::process::Command;

mod ends;

const LANE: &str = "drv-demo-7-impl";

fn spec(name: &str) -> SpawnSpec {
    SpawnSpec {
        name: name.into(),
        repo: "demo".into(),
        issue: 7,
        role: "impl".into(),
        cwd: PathBuf::from("/tmp"),
        agent: "codex".into(),
        model: None,
        effort: None,
        account: None,
        prompt: "go".into(),
        env: BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
        mcp_servers: Vec::new(),
    }
}

fn last_env(server: &Server) -> Result<BTreeMap<String, String>> {
    let run = server.seen().into_iter().rev().find(|(m, _)| *m == Method::Run);
    let env = run.and_then(|(_, params)| params.get("env").cloned());
    Ok(serde_json::from_value(env.ok_or_else(|| anyhow!("no run env"))?)?)
}

fn spawn(server: &Server, runner: &ShedRunner, name: &str) -> Result<PathBuf> {
    runner.spawn_lane(&spec(name))?;
    let env = last_env(server)?;
    Ok(PathBuf::from(env.get("TMPDIR").ok_or_else(|| anyhow!("no TMPDIR"))?))
}

fn set_life(server: &Server, name: &str, life: Life) -> Result<()> {
    server
        .with(|w| w.terminal(name).map(|t| t.flow.state = life))
        .map_err(|e| anyhow!("{e}"))
}

fn age(tmp: &Path) -> Result<()> {
    let root = tmp.parent().ok_or_else(|| anyhow!("no root"))?;
    Ok(File::open(root.join(OWNER))?.set_modified(SystemTime::UNIX_EPOCH)?)
}

fn now() -> Result<SystemTime> {
    let secs = u64::try_from(crate::db::Store::now_ts())?;
    Ok(UNIX_EPOCH + Duration::from_secs(secs))
}

fn end_before(tmp: &Path, ago: Duration) -> Result<()> {
    let root = tmp.parent().ok_or_else(|| anyhow!("no root"))?;
    let ended = now()? - ago;
    Ok(File::open(root.join(ENDED))?.set_modified(ended)?)
}

fn prune(runner: &ShedRunner) -> Result<PrunedLaneTmp> {
    runner.prune_lane_tmp(&|_| false)
}

fn later() -> SystemTime {
    SystemTime::UNIX_EPOCH + START_GRACE
}

fn lane_dirs(server: &Server) -> Result<usize> {
    let base = server.socket().parent().ok_or_else(|| anyhow!("no base"))?;
    let names = fs::read_dir(base)?.collect::<io::Result<Vec<_>>>()?;
    Ok(names
        .iter()
        .filter(|e| e.file_name().to_string_lossy().ends_with("-lane"))
        .count())
}

#[test]
fn each_lane_gets_a_private_tmpdir_that_goes_a_day_after_the_lane_was_closed_or_killed() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let tmp = spawn(&server, &runner, LANE)?;
    let other = spawn(&server, &runner, "drv-demo-7-fix")?;
    assert_ne!(tmp, other);
    let root = tmp.parent().ok_or_else(|| anyhow!("no root"))?;
    assert_eq!(root.metadata()?.mode() & 0o777, 0o700);
    assert_eq!(fs::read_dir(&tmp)?.count(), 0);
    let host = last_env(&server)?.get(HOST_TMP_ENV).map(PathBuf::from);
    assert_eq!(host.as_deref(), server.socket().parent());

    let outside = server.socket().with_extension("outside");
    fs::create_dir(&outside)?;
    fs::write(outside.join("kept"), "")?;
    symlink(&outside, tmp.join("link"))?;
    fs::create_dir_all(tmp.join("cargo-mutants-1/sealed"))?;
    fs::write(tmp.join("cargo-mutants-1/sealed/file"), "")?;
    fs::set_permissions(tmp.join("cargo-mutants-1/sealed"), Permissions::from_mode(0o500))?;
    let day = i64::try_from(KEPT.as_secs())?;
    for (lane, dir) in [(LANE, &tmp), ("drv-demo-7-fix", &other)] {
        let closed = if lane == LANE {
            runner.close_lane(lane)?
        } else {
            runner.kill_lane(lane)?
        };
        let left = closed.left.folder_until.ok_or_else(|| anyhow!("not told"))?;
        assert!((day - 60..=day).contains(&(left - crate::db::Store::now_ts())));
        end_before(dir, KEPT.saturating_sub(Duration::from_mins(1)))?;
        assert!(prune(&runner)?.removed.is_empty() && dir.is_dir());
        end_before(dir, KEPT)?;
        assert_eq!(prune(&runner)?.removed.len(), 1);
        assert!(!dir.exists() && outside.join("kept").exists());
    }
    assert_eq!(lane_dirs(&server)?, 0);
    Ok(())
}

#[test]
fn an_explicit_repo_tmpdir_is_passed_through_and_never_removed() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let own = server.socket().with_extension("own");
    fs::create_dir(&own)?;
    let mut given = spec(LANE);
    given.env.insert("TMPDIR".into(), own.display().to_string());
    given.env.insert("CARGO_CACHE_RUSTC_INFO".into(), "1".into());
    runner.spawn_lane(&given)?;
    let env = last_env(&server)?;
    for key in ["TMPDIR", "PATH", "CARGO_CACHE_RUSTC_INFO"] {
        assert_eq!(env.get(key), given.env.get(key));
    }
    assert!(!env.contains_key(HOST_TMP_ENV));
    assert_eq!(lane_dirs(&server)?, 0);
    runner.close_lane(LANE)?;
    assert_eq!(prune(&runner)?.removed.len(), 0);
    assert!(own.is_dir());
    Ok(())
}

#[test]
fn a_refused_spawn_or_close_leaves_the_live_lane_its_tmpdir() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let tmp = spawn(&server, &runner, LANE)?;
    assert!(runner.spawn_lane(&spec(LANE)).is_err());
    assert!(tmp.is_dir());
    assert_eq!(lane_dirs(&server)?, 1);

    server.fail(Method::Kill, RpcError::new(ErrorCode::Internal, "busy"));
    server.fail(Method::Rm, RpcError::new(ErrorCode::Internal, "busy"));
    assert!(runner.close_lane(LANE).is_err());
    assert!(tmp.is_dir());
    Ok(())
}

#[test]
fn issue_148_a_lane_that_never_got_its_prompt_is_closed_and_the_name_is_free_again() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    server.fail(Method::Send, RpcError::new(ErrorCode::Internal, "agent did not start"));
    let failed = runner.spawn_lane(&spec(LANE)).map_err(|err| format!("{err:#}"));
    assert!(failed.is_err_and(|err| err.contains("sending prompt to shed lane") && err.contains("agent did not start")));
    assert_eq!(runner.list_lanes(None)?.len(), 0);

    server.handle(Method::Send, |_, _| Ok(serde_json::json!({})));
    assert!(spawn(&server, &runner, LANE)?.is_dir());
    assert_eq!(runner.list_lanes(None)?.len(), 1);
    Ok(())
}

#[test]
fn issue_148_a_failed_start_says_so_when_its_lane_could_not_be_closed_either() -> Result<()> {
    for refused in [Method::Kill, Method::Rm] {
        let server = Server::start()?;
        let runner = ShedRunner::beside(&server);
        server.fail(Method::Send, RpcError::new(ErrorCode::Internal, "agent did not start"));
        server.fail(refused, RpcError::new(ErrorCode::Internal, "busy"));
        let err = runner
            .spawn_lane(&spec(LANE))
            .err()
            .ok_or_else(|| anyhow!("it started"))?;
        let open = err.downcast_ref::<StillOpen>().ok_or_else(|| anyhow!("not told"))?;
        assert!(open.0.contains("busy"), "{open}");
        let told = format!("{err:#}");
        assert!(
            told.contains("could not be closed either") && told.contains("agent did not start"),
            "{told}"
        );
        assert_eq!(runner.list_lanes(None)?.len(), 1);
        assert_eq!(lane_dirs(&server)?, 1);
    }
    Ok(())
}

#[test]
fn a_respawn_gets_a_new_tmpdir_and_a_lost_answer_keeps_the_new_one() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let old = spawn(&server, &runner, LANE)?;
    set_life(&server, LANE, Life::Asleep)?;
    let new = spawn(&server, &runner, LANE)?;
    assert_ne!(old, new);
    end_before(&old, KEPT)?;
    age(&new)?;
    assert_eq!(prune(&runner)?.removed.len(), 1);
    assert!(!old.exists() && new.is_dir());
    assert_eq!(lane_dirs(&server)?, 1);

    server.hang_up(Method::Run);
    assert!(runner.spawn_lane(&spec("drv-demo-8-impl")).is_err());
    let lost = last_env(&server)?;
    let lost = Path::new(lost.get("TMPDIR").ok_or_else(|| anyhow!("no TMPDIR"))?);
    assert!(prune(&runner)?.removed.is_empty() && lost.is_dir());
    age(lost)?;
    assert!(prune(&runner)?.removed.is_empty() && lost.is_dir());
    end_before(lost, KEPT)?;
    assert_eq!(prune(&runner)?.removed.len(), 1);
    assert!(new.is_dir() && !lost.exists());
    Ok(())
}

#[test]
fn pruning_removes_only_dirs_whose_lane_is_gone_for_a_day() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let mut alive = Vec::new();
    for (name, life) in [
        ("drv-demo-1-impl", Life::Running),
        ("drv-demo-2-impl", Life::Asleep),
        ("drv-demo-3-impl", Life::Done),
    ] {
        alive.push(spawn(&server, &runner, name)?);
        set_life(&server, name, life)?;
    }
    let mut dead = Vec::new();
    for (name, life) in [("drv-demo-4-impl", Life::Exited), ("drv-demo-5-impl", Life::Gone)] {
        dead.push(spawn(&server, &runner, name)?);
        set_life(&server, name, life)?;
    }
    dead.push(spawn(&server, &runner, LANE)?);
    server.with(|w| w.terminals.remove(LANE));

    for dir in alive.iter().chain(&dead) {
        age(dir)?;
    }
    assert!(runner
        .tmp
        .prune(later(), &|_| true, || Err(anyhow!("shed is down")))
        .is_err());
    assert!(dead.iter().all(|dir| dir.is_dir()));

    assert_eq!(prune(&runner)?.removed.len(), 0);
    for dir in &dead {
        end_before(dir, KEPT)?;
    }
    assert_eq!(prune(&runner)?.removed.len(), 3);
    for dir in &alive {
        let root = dir.parent().ok_or_else(|| anyhow!("no root"))?;
        assert!(
            root.join(OWNER).metadata()?.modified()? > later(),
            "live record not refreshed"
        );
    }
    assert!(alive.iter().all(|dir| dir.is_dir()));
    assert!(!dead.iter().any(|dir| dir.exists()));
    assert_eq!(prune(&runner)?.removed.len(), 0);
    Ok(())
}

#[test]
fn issue_488_a_lane_missing_from_one_list_gets_its_full_day_after_it_really_ended() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let tmp = spawn(&server, &runner, LANE)?;
    age(&tmp)?;
    runner.tmp.prune(now()?, &|_| true, || Ok(Vec::new()))?;
    end_before(&tmp, KEPT)?;
    assert_eq!(prune(&runner)?.removed.len(), 0, "the lane is back in the list");
    runner.close_lane(LANE)?;
    assert_eq!(prune(&runner)?.removed.len(), 0, "it ended just now");

    let again = spawn(&server, &runner, LANE)?;
    let owner = again.with_file_name(OWNER);
    File::open(owner)?.set_modified(now()? - START_GRACE)?;
    runner.tmp.prune(now()?, &|_| true, || Ok(Vec::new()))?;
    end_before(&again, KEPT_ON_LOW_DISK)?;
    runner.kill_lane(LANE)?;
    let pruned = runner.prune_lane_tmp(&|_| true)?;
    assert_eq!(pruned.removed.len(), 0, "killed before another list had it");
    assert!(tmp.is_dir() && again.is_dir());
    Ok(())
}

#[test]
fn issue_488_a_lane_killed_while_housekeeping_looks_at_other_dirs_keeps_its_dir() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let mut dirs = Vec::new();
    for name in [LANE, "drv-demo-8-impl"] {
        let tmp = spawn(&server, &runner, name)?;
        fs::write(
            tmp.join("data"),
            vec![1_u8; if name == LANE { 1 << 10 } else { 1 << 20 }],
        )?;
        runner.close_lane(name)?;
        end_before(&tmp, KEPT_ON_LOW_DISK)?;
        dirs.push(tmp);
    }
    let ends_meanwhile = |dir: &Path| {
        let own = dirs
            .iter()
            .filter(|tmp| tmp.parent().and_then(Path::file_name) == dir.file_name());
        own.for_each(|tmp| drop(end_before(tmp, Duration::ZERO)));
        true
    };
    let pruned = runner.prune_lane_tmp(&ends_meanwhile)?;
    assert_eq!((pruned.removed.len(), lane_dirs(&server)?), (0, 2));
    assert_eq!(runner.prune_lane_tmp(&|_| false)?.held.len(), 0);
    Ok(())
}

#[test]
fn pruning_skips_dirs_it_cannot_prove_are_its_own() -> Result<()> {
    let server = Server::start()?;
    let base = server
        .socket()
        .parent()
        .ok_or_else(|| anyhow!("no base"))?
        .to_path_buf();
    let lanes = LaneTmp::in_base(server.socket(), base.clone(), base.clone());
    let elsewhere = LaneTmp::in_base(&base.join("other.sock"), base.clone(), base.clone());
    let make = |from: &LaneTmp| -> Result<Fresh> {
        let mut env = spec(LANE).env;
        from.create(LANE, &base, &mut env)?
            .ok_or_else(|| anyhow!("not isolated"))
    };
    let starting = make(&lanes)?;
    make(&elsewhere)?.keep();
    fs::create_dir(base.join("drv-1-1-lane"))?;
    let target = ScratchDir::new("lane-target")?;
    let owner = Owner {
        socket: server.socket().to_path_buf(),
        lane: LANE.into(),
    };
    fs::write(target.join(OWNER), serde_json::to_vec(&owner)?)?;
    symlink(&target, base.join("drv-1-2-lane"))?;
    let linked_record = base.join("drv-1-3-lane");
    fs::create_dir(&linked_record)?;
    symlink(target.join(OWNER), linked_record.join(OWNER))?;

    age(&starting.root.join(TMP))?;
    assert_eq!(lanes.prune(later(), &|_| true, || Ok(Vec::new()))?.removed.len(), 0);
    assert_eq!(lane_dirs(&server)?, 5);
    assert!(target.join(OWNER).is_file());

    let started = starting.root.canonicalize()?;
    starting.keep();
    let first = lanes.prune(later(), &|_| true, || Ok(Vec::new()))?;
    assert_eq!(first.removed.len(), 0);
    let pruned = lanes.prune(later() + KEPT, &|_| false, || Ok(Vec::new()))?;
    assert_eq!(pruned.removed, [started.display().to_string()]);
    assert_eq!(lane_dirs(&server)?, 4);
    Ok(())
}

#[test]
fn a_cache_server_started_by_a_lane_keeps_the_host_tmpdir() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let host = server.socket().parent().ok_or_else(|| anyhow!("no base"))?;
    let bin = host.join("cache-bin");
    fs::create_dir(&bin)?;
    let cache = bin.join("sccache");
    fs::write(
        &cache,
        "#!/bin/sh\nprintf '%s\\n' \"$TMPDIR${CARGO_CACHE_RUSTC_INFO+set}\"\n",
    )?;
    fs::set_permissions(&cache, Permissions::from_mode(0o700))?;
    let mut given = spec(LANE);
    given
        .env
        .insert("PATH".into(), format!("{}:/usr/bin:/bin", bin.display()));
    given.env.insert("RUSTC_WRAPPER".into(), cache.display().to_string());
    runner.spawn_lane(&given)?;
    let env = last_env(&server)?;
    let tmp = env.get("TMPDIR").ok_or_else(|| anyhow!("no TMPDIR"))?;
    let wrapper = env.get("RUSTC_WRAPPER").ok_or_else(|| anyhow!("no wrapper"))?;
    assert!(!Path::new(wrapper).starts_with(tmp) && Path::new(wrapper) != cache);
    given.name = "drv-demo-8-impl".into();
    given.env.insert("RUSTC_WRAPPER".into(), "sccache".into());
    runner.spawn_lane(&given)?;
    let by_name = last_env(&server)?;
    let named = by_name.get("RUSTC_WRAPPER").ok_or_else(|| anyhow!("no wrapper"))?;
    let out = Command::new("/bin/sh")
        .args(["-c", "sccache && PATH=\"$REAL:$PATH\" && \"$RUSTC_WRAPPER\" && $NAMED"])
        .env("REAL", &bin)
        .env("NAMED", named)
        .envs(&env)
        .output()?;
    let seen = String::from_utf8(out.stdout)?;
    let host = host.display().to_string();
    assert_eq!(seen.lines().collect::<Vec<_>>(), [host.as_str(); 3]);
    Ok(())
}

#[test]
fn drover_processes_with_different_tmpdirs_clean_each_others_lanes() -> Result<()> {
    let home = ScratchDir::new("lane-bases")?;
    let (daemon_tmp, cli_tmp) = (home.join("daemon"), home.join("cli"));
    fs::create_dir(&daemon_tmp)?;
    fs::create_dir(&cli_tmp)?;
    let known = home.join("drover.lane-tmp");
    let process =
        |base: &Path| LaneTmp::in_base(&home.join("shed.sock"), base.into(), base.into()).sharing_bases(known.clone());
    let (daemon, cli) = (process(&daemon_tmp), process(&cli_tmp));
    for (maker, base, cleaner) in [(&daemon, &daemon_tmp, &cli), (&cli, &cli_tmp, &daemon)] {
        for lane in [LANE, "drv-demo-8-impl"] {
            let made = maker.create(lane, &home, &mut spec(lane).env)?;
            made.ok_or_else(|| anyhow!("not isolated"))?.keep();
        }
        assert!(cleaner.claim(LANE).end(now()?).is_some());
        let ended = fs::read_dir(base)?.filter_map(|dir| dir.ok()?.path().join(ENDED).metadata().ok());
        assert_eq!(ended.count(), 1);
    }
    assert_eq!(fs::read_to_string(&known)?.lines().count(), 2);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn a_lane_tmpdir_leaves_room_for_nested_sockets() -> Result<()> {
    let base = short_base(std::env::temp_dir())?;
    let lanes = LaneTmp::in_base(Path::new("/example/shed.sock"), base.clone(), base);
    let mut env = spec(LANE).env;
    let _fresh = lanes.create(LANE, Path::new("/"), &mut env)?;
    let tmp = env.get("TMPDIR").ok_or_else(|| anyhow!("no TMPDIR"))?;
    let nested = Path::new(tmp).canonicalize()?.join("shed-machines-12345/remote");
    fs::create_dir_all(&nested)?;
    let _server = std::os::unix::net::UnixListener::bind(nested.join("shed.sock"))?;
    Ok(())
}

#[test]
fn issue_488_low_disk_takes_the_biggest_dirs_first_from_an_hour_after_their_run() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let mut dirs = Vec::new();
    for (n, (minutes, kib)) in [(59, 900), (61, 200), (61, 800), (61, 400)].into_iter().enumerate() {
        let name = format!("drv-demo-{n}-impl");
        let tmp = spawn(&server, &runner, &name)?;
        fs::write(tmp.join("data"), vec![1_u8; kib << 10])?;
        runner.close_lane(&name)?;
        end_before(&tmp, Duration::from_mins(minutes))?;
        dirs.push(tmp);
    }
    let left = || dirs.iter().map(|dir| dir.is_dir()).collect::<Vec<_>>();
    assert_eq!(prune(&runner)?.removed.len(), 0);
    assert_eq!(left(), [true; 4]);

    let pruned = runner.prune_lane_tmp(&|_| dirs.iter().filter(|dir| dir.is_dir()).count() > 2)?;
    assert_eq!(left(), [true, true, false, false]);
    let sizes: Vec<u64> = pruned.early.iter().map(|dir| dir.bytes >> 10).collect();
    assert!(matches!(sizes[..], [800..900, 400..500]), "{sizes:?}");
    assert_eq!(pruned.removed.len(), 2);
    assert!(pruned.early.iter().all(|dir| dir.dir.starts_with("drv-")));

    runner.prune_lane_tmp(&|_| true)?;
    assert_eq!(left(), [true, false, false, false]);
    Ok(())
}

#[test]
fn issue_488_a_dir_that_a_process_names_or_has_open_stays_even_on_low_disk() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    for (named, ago) in [
        (true, KEPT),
        (false, KEPT),
        (true, KEPT_ON_LOW_DISK),
        (false, KEPT_ON_LOW_DISK),
    ] {
        let tmp = spawn(&server, &runner, LANE)?;
        runner.close_lane(LANE)?;
        end_before(&tmp, ago)?;
        let mut user = Command::new("/bin/sh");
        user.args(["-c", "read line"]).stdin(std::process::Stdio::piped());
        if named {
            user.arg(tmp.join("script"));
        } else {
            user.stdout(File::create(tmp.join("log"))?);
        }
        let mut user = user.spawn()?;
        let pruned = runner.prune_lane_tmp(&|_| true)?;
        drop(user.stdin.take());
        user.wait()?;
        assert!(tmp.is_dir() && pruned.removed.is_empty() && pruned.early.is_empty());
        let why = pruned.held.first().map(|held| held.why.as_str());
        assert!(why.is_some_and(|why| why.starts_with("a process names")), "{why:?}");
        assert_eq!(runner.prune_lane_tmp(&|_| true)?.removed.len(), 1);
    }
    Ok(())
}

#[test]
fn a_listing_without_the_dir_that_drover_holds_open_is_not_trusted() -> Result<()> {
    let base = ScratchDir::new("lane-users")?;
    assert!(users::in_use(&base).is_err());
    let _open = File::open(&base)?;
    assert!(!users::in_use(&base)?);
    Ok(())
}

#[test]
fn issue_488_waiting_dirs_do_not_use_up_the_open_files_of_drover() -> Result<()> {
    use rustix::process::{getrlimit, setrlimit, Resource};
    let base = ScratchDir::new("lane-many")?;
    let lanes = LaneTmp::in_base(&base.join("shed.sock"), base.to_path_buf(), base.to_path_buf());
    for n in 0..12 {
        let made = lanes.create(&format!("drv-demo-{n}-impl"), &base, &mut spec(LANE).env)?;
        made.ok_or_else(|| anyhow!("not isolated"))?.keep();
    }
    for dir in lanes.dirs() {
        File::create(dir.join(ENDED))?.set_modified(UNIX_EPOCH)?;
    }
    let mut limit = getrlimit(Resource::Nofile);
    limit.current = Some(u64::try_from(fs::read_dir("/dev/fd")?.count())? + 9);
    setrlimit(Resource::Nofile, limit)?;
    let pruned = lanes.prune(now()?, &|_| false, || Ok(Vec::new()))?;
    assert_eq!((pruned.removed.len(), pruned.held.len()), (12, 0));
    Ok(())
}
