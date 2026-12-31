use super::super::Permit;
use super::{Turns, CHECK, ENDED_BY_TERM, TURN_WAIT};
use crate::config::{Config, RepoConfig};
use crate::lockfile::wait_within;
use crate::process::running::RECORD;
use crate::process::Stopped;
use crate::scratch::ScratchDir;
use anyhow::{anyhow, Context, Result};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn load(dir: &ScratchDir, more: &str) -> Result<Config> {
    let path = dir.join("drover.toml");
    let repo = |name: &str| format!("[repo.{name}]\nprovider = \"anvil\"\nslug = \"{name}\"\n");
    let state = dir.join("state.db");
    let top = if more.contains("state_db") {
        String::new()
    } else {
        format!("state_db = \"{}\"\n", state.display())
    };
    std::fs::write(&path, format!("{top}{more}\n{}{}", repo("app"), repo("web")))?;
    Config::load(&path)
}

fn turns<'a>(cfg: &'a Config, repo: &str) -> Result<&'a Turns> {
    cfg.repo(repo)?.rounds.turns.as_ref().context("no turns")
}

fn ask(turns: &Turns, role: &str, issue: u64) -> Result<Option<Permit>> {
    turns.wait(role, Some(issue), Duration::ZERO, &|| Ok(()))
}

#[test]
fn issue_527_every_repo_and_role_shares_the_turns_of_the_host() -> Result<()> {
    let dir = ScratchDir::new("turns")?;
    let cfg = load(&dir, "")?;
    let (app, web) = (turns(&cfg, "app")?, turns(&cfg, "web")?);
    let first = ask(app, "fix", 1)?.context("no first turn")?;
    assert!(ask(app, "fix", 2)?.is_none(), "a second lane of the repo");
    assert!(ask(app, CHECK, 1)?.is_none(), "an official check");
    assert!(ask(web, "impl", 3)?.is_none(), "another repo");
    drop(first);
    assert!(ask(web, CHECK, 3)?.is_some(), "the turn ended");

    let two = load(&dir, "[check_runner.local]\nmax_running = 2\n")?;
    let held = [ask(turns(&two, "app")?, "fix", 1)?, ask(turns(&two, "web")?, CHECK, 2)?];
    assert!(held.iter().all(Option::is_some), "a host that takes two checks");
    assert!(ask(turns(&two, "app")?, "fix", 3)?.is_none());
    Ok(())
}

#[test]
fn a_config_without_a_file_or_with_a_relative_database_has_no_turns() -> Result<()> {
    let dir = ScratchDir::new("no-turns")?;
    assert!(load(&dir, "state_db = \"state.db\"\n")?
        .repo("app")?
        .rounds
        .turns
        .is_none());
    assert!(RepoConfig::default().rounds.turns.is_none());
    Ok(())
}

#[test]
fn a_waiting_check_names_what_it_waits_for_and_a_wait_ends_with_its_stop() -> Result<()> {
    let dir = ScratchDir::new("turn-names")?;
    let cfg = load(&dir, "")?;
    let app = turns(&cfg, "app")?;
    let _lane = ask(turns(&cfg, "web")?, "fix", 5)?.context("no turn")?;
    assert_eq!(app.holds_up(1), None, "nothing waits");
    let told = RefCell::new(None);
    let look = || {
        told.replace(app.holds_up(1));
        Err(Stopped.into())
    };
    let ended = app.wait(CHECK, Some(1), Duration::MAX, &look).err();
    assert!(ended.is_some_and(|err| err.is::<Stopped>()));
    let pid = std::process::id();
    let want = format!("{TURN_WAIT} (fix lane of web#5, process {pid})");
    assert_eq!(told.take(), Some(want));
    assert_eq!(app.holds_up(1), None, "the wait is over");
    Ok(())
}

#[test]
fn a_command_runs_in_its_turn_and_its_end_is_the_exit_code() -> Result<()> {
    let dir = ScratchDir::new("turn-run")?;
    let cfg = load(&dir, "")?;
    let app = turns(&cfg, "app")?;
    let run = |script: &str, stop: bool| {
        let command = ["sh", "-c", script].map(OsString::from);
        app.run("fix", Some(1), &command, &|| stop, &|_| ())
    };
    assert_eq!(run("exit 7", false)?, 7);
    assert_eq!(run("kill -KILL $$", false)?, 137);
    assert_eq!(run("exit 7", true)?, ENDED_BY_TERM, "stopped before its turn");
    assert!(ask(app, "fix", 2)?.is_some(), "every turn ended");
    assert!(app.run("fix", None, &[], &|| false, &|_| ()).is_err());
    Ok(())
}

#[test]
fn a_lane_is_told_the_config_file_only_when_it_is_not_the_usual_one() -> Result<()> {
    let dir = ScratchDir::new("turn it's")?;
    let cfg = load(&dir, "")?;
    let file = dir.join("drover.toml").display().to_string().replace('\'', r"'\''");
    let want = format!("drover --config '{file}' full-check --repo app --issue 7 --role fix --");
    assert_eq!(turns(&cfg, "app")?.lane_prefix("fix", 7), want);
    let usual = Turns {
        config: Config::default_path(),
        ..turns(&cfg, "app")?.clone()
    };
    let want = "drover full-check --repo app --issue 7 --role impl --";
    assert_eq!(usual.lane_prefix("impl", 7), want);
    Ok(())
}

const LONG: Duration = Duration::from_secs(20);

fn appears(file: &Path) -> Result<()> {
    let look = || file.try_exists().map(|there| there.then_some(()));
    wait_within(LONG, look)?.with_context(|| format!("no {}", file.display()))
}

struct Running {
    check: Child,
    record: String,
}

impl Running {
    fn start(permit: &Permit) -> Result<Self> {
        let mut env = BTreeMap::new();
        permit.mark_turn(&mut env);
        let mut sh = Command::new("sh");
        sh.args(["-c", &format!("{RECORD}read -r _")]).envs(env);
        let check = sh.stdin(Stdio::piped()).process_group(0).spawn()?;
        appears(&permit.holder)?;
        let record = std::fs::read_to_string(&permit.holder)?;
        Ok(Self { check, record })
    }

    fn end(mut self) -> Result<()> {
        drop(self.check.stdin.take());
        self.check.wait()?;
        Ok(())
    }
}

#[test]
fn issue_527_a_check_keeps_its_turn_while_drover_restarts() -> Result<()> {
    let dir = ScratchDir::new("turn-restart")?;
    let cfg = load(&dir, "")?;
    let (app, web) = (turns(&cfg, "app")?, turns(&cfg, "web")?);
    let permit = ask(app, CHECK, 1)?.context("no turn")?;
    let running = Running::start(&permit)?;
    let group = running.check.id();
    drop(permit);
    assert!(ask(web, "fix", 2)?.is_none(), "a lane got the turn of a running check");
    let taken = app.take_back(1, &running.record)?.context("the check has ended")?;
    assert!(taken.within);
    assert_eq!(app.split()?.0.len(), 1, "the check has one turn, not two");
    let told = RefCell::new(None);
    let look = || {
        told.replace(app.holds_up(3));
        Err(Stopped.into())
    };
    assert!(app.wait(CHECK, Some(3), LONG, &look).is_err());
    let want = format!("{TURN_WAIT} (check of app#1, process group {group})");
    assert_eq!(told.take(), Some(want));
    let record = running.record.clone();
    running.end()?;
    assert!(ask(web, "fix", 2)?.is_none(), "the rest of the check keeps the turn");
    drop(taken);
    assert!(ask(web, "fix", 2)?.is_some(), "its turn ended");
    assert!(app.take_back(1, &record)?.is_none(), "it has ended");
    Ok(())
}

#[test]
fn issue_527_a_running_check_without_a_turn_counts_beside_the_lane_that_holds_it() -> Result<()> {
    let dir = ScratchDir::new("turn-beyond")?;
    let cfg = load(&dir, "")?;
    let app = turns(&cfg, "app")?;
    let lost = ask(app, CHECK, 1)?.context("no turn")?;
    let running = Running::start(&lost)?;
    std::fs::remove_file(&lost.holder)?;
    drop(lost);
    let lane = ask(app, "fix", 2)?.context("no turn for the lane")?;
    let taken = app.take_back(1, &running.record)?.context("the check has ended")?;
    assert!(!taken.within, "the lane has the only turn");
    drop(lane);
    assert!(ask(app, "fix", 3)?.is_none(), "a lane started beside the check");
    drop(taken);
    assert!(ask(app, "fix", 3)?.is_none(), "the next restart lost the check");
    running.end()?;
    assert!(ask(app, "fix", 3)?.is_some());
    Ok(())
}

#[test]
fn issue_527_a_changed_limit_counts_for_a_check_that_waits_already() -> Result<()> {
    let dir = ScratchDir::new("turn-limit")?;
    let slots = |n: usize| format!("[check_runner.local]\nmax_running = {n}\n");
    let cfg = load(&dir, "")?;
    let app = turns(&cfg, "app")?;
    let first = ask(app, "fix", 1)?.context("no turn")?;
    let more = || load(&dir, &slots(2)).map(drop);
    let second = app.wait(CHECK, Some(2), LONG, &more)?;
    let second = RefCell::new(Some(second.context("the higher limit does not count")?));

    let (first, looks) = (RefCell::new(Some(first)), Cell::new(0));
    let fewer = || {
        looks.set(looks.get() + 1);
        match looks.get() {
            1 => drop(load(&dir, &slots(1))?),
            2 => drop(first.take()),
            3 => std::fs::write(dir.join("drover.toml"), "[check_runner.local")?,
            5 => drop(second.take()),
            _ => {}
        }
        Ok(())
    };
    let third = app.wait("fix", Some(3), LONG, &fewer)?;
    assert!(third.is_some());
    assert_eq!(looks.get(), 5, "it started beside another check");
    Ok(())
}

#[test]
fn issue_527_a_stopped_check_keeps_its_turn_until_all_it_started_has_ended() -> Result<()> {
    let dir = ScratchDir::new("turn-stop")?;
    let cfg = load(&dir, "")?;
    let app = turns(&cfg, "app")?;
    let [ready, asked, go] = ["ready", "asked", "go"].map(|name| dir.join(name));
    assert!(Command::new("mkfifo").arg(&go).status()?.success());
    let worker = format!(
        "trap 'echo >{}; read -r _ <{}; exit' TERM; echo >{}; while :; do sleep 0.1; done",
        asked.display(),
        go.display(),
        ready.display()
    );
    let command = ["sh", "-c", &format!("({worker}) & wait")].map(OsString::from);
    std::thread::scope(|scope| {
        let looks = scope.spawn(|| -> Result<bool> {
            appears(&asked)?;
            let free = ask(app, "fix", 2).map(|turn| turn.is_some());
            std::fs::write(&go, "\n")?;
            free
        });
        let code = app.run("fix", Some(1), &command, &|| ready.exists(), &|_| ())?;
        assert_eq!(code, ENDED_BY_TERM);
        let free = looks.join().map_err(|_| anyhow!("the look panicked"))??;
        assert!(!free, "another check started beside the worker");
        assert!(ask(app, "fix", 2)?.is_some(), "the turn ended");
        Ok(())
    })
}
