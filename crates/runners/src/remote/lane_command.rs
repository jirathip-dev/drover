use super::{fact, ran_on, rows, Plan, HYGIENE};
use crate::config::{runners::RunnerName, PRIVATE_NAMES_ENV};
use crate::git_push::Frozen;
use crate::heavy::commands::Call;
use crate::needs::{self, Need};
use crate::process::{self, Stopped};
use crate::scratch::ScratchDir;
use anyhow::{anyhow, ensure, Context, Result};
use drover_base::git;
use serde_json::Value;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const LOST: i32 = 76;
const ENDED_BY_SIGNAL: i32 = 128;
const LIST_WITHIN: Duration = Duration::from_secs(60);
const PINNED: &str = r#"[ -z "${DROVER_HEAVY_HAND_BACK:-}" ] || exec gatekeeper "$@"
exec "$0" "$@""#;

/// Runs `call` on a machine of the `runners` tool and gives its exit code. An error says why it belongs on this host, and means that nothing of it has run, or that `stop` ended it.
pub fn send(call: &Call<'_>, stop: &dyn Fn() -> bool) -> Result<i32> {
    let cfg = call.cfg.repo(call.repo)?;
    let runner = call.cfg.check_runner.get(&RunnerName::Runners);
    let runner = runner.filter(|r| r.enabled && r.repos.iter().any(|name| name == call.repo));
    let runner = runner.context("[check_runner.runners] is off or does not list this repo")?;
    let gates = (call.tool == "gatekeeper").then(|| asked_gates(call.args, &cfg.integration));
    let gates = gates.transpose()?;
    let place = ["rev-parse", "--show-toplevel", "--show-cdup", "--show-prefix"];
    let place = git::raw(Path::new("."), &place)?;
    let mut place = place.lines();
    let mut next = || place.next().unwrap_or_default();
    let (root, up, inside) = (PathBuf::from(next()), next(), next());
    let bare = call.cfg.work_dir.join(call.repo).join("repo.git");
    let sent = Frozen::new(&root, &bare, cfg, call.repo)?;
    let shown = (&*sent.dir.to_string_lossy(), &*root.to_string_lossy());
    let mut command = vec![OsString::from(call.tool)];
    if gates.is_some() {
        let pinned = format!("./{up}{}", needs::path(Need::GatekeeperRun));
        command = ["sh", "-c", PINNED, &pinned].map(OsString::from).into();
    }
    command.extend(call.args.iter().map(|arg| match arg.to_str() {
        Some(text) => text.replace(shown.1, shown.0).into(),
        None => arg.clone(),
    }));
    let folder = sent.dir.join(inside);
    let words: Vec<_> = command.iter().map(|word| word.to_string_lossy()).collect();
    let report = sent.scan(cfg, &format!("{}\n{}", folder.display(), words.join("\n")))?;
    ensure!(
        report.is_clean(),
        "the leak scan found {}, so nothing was sent",
        report.summary()
    );
    ensure!(folder.is_dir(), "the current folder holds no file that would be sent");
    if let Some(gates) = gates {
        gates_may_leave(call, &gates, &sent.dir)?;
    }
    process::go_on(Some(stop))?;
    let scratch = ScratchDir::new("lane-command")?;
    let status = scratch.join("status");
    let mut cmd = Command::new(runner.bin());
    cmd.args(["run", "--tag", "linux", "--or-local", "--status"])
        .arg(&status)
        .arg("--")
        .args(&command)
        .current_dir(&folder)
        .env_remove(PRIVATE_NAMES_ENV)
        .stdin(Stdio::null());
    call.hand_back(&mut cmd)?;
    let ended = process::run_passing_on(&mut cmd, shown, stop);
    let said = std::fs::read_to_string(&status).unwrap_or_default();
    match ended {
        Err(why) if why.is::<Stopped>() => Err(why),
        Err(why) if said.is_empty() && why.is::<std::io::Error>() => Err(why.context("starting `runners`")),
        _ => outcome(&said, || sent.bring_back()),
    }
}

fn lost(why: &anyhow::Error) -> i32 {
    drop(writeln!(
        std::io::stderr(),
        "drover: infrastructure error, not a result of the command: {why:#}. Run it again."
    ));
    LOST
}

fn outcome(said: &str, bring_back: impl FnOnce() -> Result<()>) -> Result<i32> {
    let why = match ran_on(said).and_then(|(_, exit)| Ok(i32::try_from(exit)?)) {
        Ok(exit) => return Ok(bring_back().map_or_else(|why| lost(&why), |()| exit)),
        Err(why) => why,
    };
    let exit = fact(said, "exit").and_then(|exit| exit.parse().ok()).unwrap_or(LOST);
    let handed_back = fact(said, "machine") == Some("local");
    match fact(said, "outcome") {
        Some("not-run") if exit > ENDED_BY_SIGNAL => return Ok(exit),
        Some("not-run" | "needs" | "invalid" | "config" | "usage" | "refused") => {}
        Some("ran") if handed_back => {}
        _ => return Ok(lost(&why)),
    }
    Err(match said.split_once(" why=") {
        Some((_, said)) => anyhow!(said.trim().to_owned()),
        None => why,
    })
}

fn asked_gates(args: &[OsString], integration: &str) -> Result<Vec<String>> {
    let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap_or_default()).collect();
    ensure!(
        args.first() == Some(&"check"),
        "only `gatekeeper check` runs on another machine"
    );
    let unsent = |arg: &&str| arg.starts_with("--pr-body") || arg.starts_with("--base=");
    ensure!(
        !args.iter().any(unsent),
        "a PR body file is not sent, and `--base` needs its value as a word of its own"
    );
    let mut gates = Vec::new();
    for pair in args.windows(2) {
        match pair {
            ["--gate" | "--pack", _] => gates.extend(pair.iter().map(ToString::to_string)),
            ["--base", base] => ensure!(
                base.strip_prefix("origin/") == Some(integration),
                "only origin/{integration} is sent, not {base}"
            ),
            _ => {}
        }
    }
    Ok(gates)
}

fn gates_may_leave(call: &Call<'_>, gates: &[String], dir: &Path) -> Result<()> {
    Plan::pinned(dir).context("planning the gates would build Gatekeeper on this host")?;
    let mut list = Command::new(dir.join(needs::path(Need::GatekeeperRun)));
    list.args(["list", "--json"]).args(gates).current_dir(dir);
    call.unwrapped(&mut list)?;
    let plan = process::run_ok(&mut list, LIST_WITHIN, "gatekeeper list")?;
    for row in rows(&serde_json::from_str(&plan)?)? {
        let text = |at: &str| row.pointer(at).and_then(Value::as_str).unwrap_or_default();
        let (id, platform) = (text("/gate/id"), text("/gate/platform"));
        ensure!(
            id != HYGIENE,
            "{HYGIENE} needs the private names of this host; name other gates with --gate"
        );
        ensure!(platform == "linux", "{id} does not run on Linux");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
