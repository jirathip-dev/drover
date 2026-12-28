use crate::check_runner::Runner;
use crate::config::{RepoConfig, PRIVATE_NAMES_ENV};
use crate::process;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const ANSWER_WITHIN: Duration = Duration::from_secs(10);
const HERE: i32 = 75;
const MAX_WHY: usize = 200;
const KEPT_BYTES: usize = 16 * 1024;

pub(crate) fn stays_here(runner: &Runner, repo: &str, (cfg, cwd): (&RepoConfig, &Path)) -> Option<String> {
    if !runner.name.is_named() {
        return None;
    }
    let mut ask = Command::new(runner.settings.bin());
    ask.args(["fits", "--repo", repo, "--dir"])
        .arg(cwd)
        .args(["--base", &format!("origin/{}", cfg.integration)])
        .envs(&cfg.env)
        .env_remove(PRIVATE_NAMES_ENV)
        .current_dir(cwd);
    let said = process::run_last_lines(&mut ask, ANSWER_WITHIN, KEPT_BYTES).ok()?;
    let why = String::from_utf8_lossy(&said.stderr);
    let why = why.lines().map(str::trim).rfind(|line| !line.is_empty());
    let why: String = cfg
        .scrub(why.unwrap_or("it belongs on this host"))
        .chars()
        .take(MAX_WHY)
        .collect();
    (said.status.code() == Some(HERE)).then_some(why)
}
