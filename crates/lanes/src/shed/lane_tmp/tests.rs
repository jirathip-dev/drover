use super::*;
use crate::shed::{LaneRunner, ShedRunner, SpawnSpec, StillOpen};
use anyhow::anyhow;
use shed_client::fake::Server;
use shed_client::proto::flow::Life;
use shed_client::proto::{ErrorCode, Method, RpcError};
use std::os::unix::fs::symlink;
use std::process::Command;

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
fn each_lane_gets_a_private_tmpdir_that_closing_or_killing_it_removes() -> Result<()> {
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
    runner.close_lane(LANE)?;
    assert!(!root.exists() && outside.join("kept").exists());
    assert!(other.is_dir());

    runner.kill_lane("drv-demo-7-fix")?;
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
    assert_eq!(runner.prune_lane_tmp()?.removed.len(), 0);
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
    assert_eq!(lane_dirs(&server)?, 0);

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
fn a_respawn_replaces_the_previous_tmpdir_and_a_lost_answer_keeps_the_new_one() -> Result<()> {
    let server = Server::start()?;
    let runner = ShedRunner::beside(&server);
    let old = spawn(&server, &runner, LANE)?;
    set_life(&server, LANE, Life::Asleep)?;
    let new = spawn(&server, &runner, LANE)?;
    assert!(!old.exists() && new.is_dir());
    assert_eq!(lane_dirs(&server)?, 1);

    server.hang_up(Method::Run);
    assert!(runner.spawn_lane(&spec("drv-demo-8-impl")).is_err());
    let lost = last_env(&server)?;
    let lost = Path::new(lost.get("TMPDIR").ok_or_else(|| anyhow!("no TMPDIR"))?);
    assert!(runner.prune_lane_tmp()?.removed.is_empty() && lost.is_dir());
    age(lost)?;
    assert_eq!(runner.prune_lane_tmp()?.removed.len(), 1);
    assert!(new.is_dir() && !lost.exists());
    Ok(())
}

#[test]
fn pruning_removes_only_dirs_whose_lane_is_no_longer_alive() -> Result<()> {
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
    assert!(runner.tmp.prune(later(), || Err(anyhow!("shed is down"))).is_err());
    assert!(dead.iter().all(|dir| dir.is_dir()));

    assert_eq!(runner.prune_lane_tmp()?.removed.len(), 3);
    for dir in &alive {
        let root = dir.parent().ok_or_else(|| anyhow!("no root"))?;
        assert!(
            root.join(OWNER).metadata()?.modified()? > later(),
            "live record not refreshed"
        );
    }
    assert!(alive.iter().all(|dir| dir.is_dir()));
    assert!(!dead.iter().any(|dir| dir.exists()));
    assert_eq!(runner.prune_lane_tmp()?.removed.len(), 0);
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
    assert_eq!(lanes.prune(later(), || Ok(Vec::new()))?.removed.len(), 0);
    assert_eq!(lane_dirs(&server)?, 5);
    assert!(target.join(OWNER).is_file());

    let started = starting.root.canonicalize()?;
    starting.keep();
    let pruned = lanes.prune(later(), || Ok(Vec::new()))?;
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
    runner.close_lane(LANE)?;
    runner.close_lane("drv-demo-8-impl")?;
    assert_eq!(lane_dirs(&server)?, 0);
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
        assert_eq!(cleaner.claim(LANE).remove().removed.len(), 1);
        assert_eq!(fs::read_dir(base)?.count(), 1);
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
