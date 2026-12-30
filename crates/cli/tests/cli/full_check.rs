#![cfg(unix)]
use anyhow::{ensure, Context, Result};
use drover_core::config::Config;
use drover_core::heavy::commands::Turns;
use drover_core::scratch::ScratchDir;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const SUITE: &str = "sh -c 'echo started; read -r _; echo ended >>log; exit 3'";

struct Lane(Child);

impl Lane {
    fn start(dir: &Path, turns: &Turns, role: &str, issue: u64) -> Result<Self> {
        let bin = Path::new(env!("CARGO_BIN_EXE_drover")).parent().context("no folder")?;
        let path = std::env::var_os("PATH").context("no PATH")?;
        let path = std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&path)))?;
        let child = Command::new("sh")
            .args(["-c", &format!("exec {} {SUITE}", turns.lane_prefix(role, issue))])
            .current_dir(dir)
            .env("PATH", path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        Ok(Self(child))
    }

    fn told(&mut self) -> Result<String> {
        let mut line = String::new();
        BufReader::new(self.0.stderr.as_mut().context("no stderr")?).read_line(&mut line)?;
        Ok(line)
    }

    fn started(&mut self) -> Result<()> {
        let mut line = String::new();
        BufReader::new(self.0.stdout.as_mut().context("no stdout")?).read_line(&mut line)?;
        ensure!(line == "started\n", "{line:?}");
        Ok(())
    }

    fn finish(mut self) -> Result<Option<i32>> {
        self.0.stdin.take().context("no stdin")?.write_all(b"\n")?;
        Ok(self.0.wait()?.code())
    }
}

fn turns(dir: &Path) -> Result<Turns> {
    let config = dir.join("drover.toml");
    let state = dir.join("state.db");
    std::fs::write(
        &config,
        format!(
            "state_db = \"{}\"\n[repo.app]\nprovider = \"anvil\"\nslug = \"app\"\n",
            state.display()
        ),
    )?;
    let turns = Config::load(&config)?.repo("app")?.rounds.turns.clone();
    turns.context("no turns")
}

#[test]
fn issue_527_the_full_checks_of_two_lanes_run_one_after_the_other() -> Result<()> {
    let dir = ScratchDir::new("full-check")?;
    let turns = turns(&dir)?;
    let mut first = Lane::start(&dir, &turns, "fix", 1)?;
    first.started()?;
    let mut second = Lane::start(&dir, &turns, "fix", 2)?;
    let told = second.told()?;
    assert!(told.contains("fix lane of app#1"), "{told}");
    assert!(turns.wait("check", Some(3), Duration::ZERO, &|| Ok(()))?.is_none());
    assert_eq!(first.finish()?, Some(3), "the exit code of the command");
    second.started()?;
    assert_eq!(std::fs::read_to_string(dir.join("log"))?, "ended\n", "both ran at once");
    assert_eq!(second.finish()?, Some(3));
    assert!(turns.wait("check", Some(3), Duration::ZERO, &|| Ok(()))?.is_some());
    Ok(())
}

#[test]
fn issue_527_a_lane_that_ends_gives_its_turn_or_its_place_back() -> Result<()> {
    let dir = ScratchDir::new("full-check-end")?;
    let turns = turns(&dir)?;
    let mut first = Lane::start(&dir, &turns, "impl", 1)?;
    first.started()?;
    let mut second = Lane::start(&dir, &turns, "impl", 2)?;
    second.told()?;
    for (mut lane, code) in [(second, Some(143)), (first, Some(143))] {
        let _open = lane.0.stdin.take();
        let pid = lane.0.id().to_string();
        ensure!(Command::new("kill").arg(&pid).status()?.success(), "kill {pid}");
        assert_eq!(lane.0.wait()?.code(), code);
    }
    assert!(turns.wait("fix", Some(3), Duration::ZERO, &|| Ok(()))?.is_some());
    assert!(!dir.join("log").exists(), "a stopped check went on");
    Ok(())
}

#[test]
fn issue_527_a_check_whose_wrapper_was_killed_keeps_its_turn_until_it_ends() -> Result<()> {
    let dir = ScratchDir::new("full-check-killed")?;
    let turns = turns(&dir)?;
    let mut lane = Lane::start(&dir, &turns, "fix", 1)?;
    lane.started()?;
    let mut stdin = lane.0.stdin.take().context("no stdin")?;
    lane.0.kill()?;
    lane.0.wait()?;
    let turn = |wait| turns.wait("fix", Some(2), wait, &|| Ok(()));
    assert!(turn(Duration::ZERO)?.is_none(), "another check started beside it");
    stdin.write_all(b"\n")?;
    let next = turn(Duration::from_secs(20))?;
    assert!(next.is_some(), "its turn never ended");
    assert_eq!(std::fs::read_to_string(dir.join("log"))?, "ended\n");
    Ok(())
}
