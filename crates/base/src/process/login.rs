use std::collections::BTreeMap;
use std::process::Command;

const CHECK_PATH_ENV: &str = "DROVER_CHECK_PATH";

/// The last line of the `outer` script of `login_shell`. It starts the command.
pub const LOGIN: &str = "exec sh -lc \"$1\"";

fn with_check_path(cmd: &str) -> String {
    format!("if [ -n \"${CHECK_PATH_ENV}\" ]; then PATH=\"${CHECK_PATH_ENV}:$PATH\"; export PATH; fi\n{cmd}")
}

/// The shell of a repo's check: `outer` runs first and ends with `LOGIN`, which runs `cmd` in a login shell with `env` added. The `PATH` of `cmd` starts with `env`'s `PATH` (else drover's own), whatever the login profile does to it.
pub fn login_shell(outer: &str, cmd: &str, env: &BTreeMap<String, String>) -> Command {
    let path = env.get("PATH").cloned().or_else(|| std::env::var("PATH").ok());
    let mut sh = Command::new("sh");
    sh.args(["-c", outer, "sh", &with_check_path(cmd)])
        .envs(env)
        .envs(path.map(|p| (CHECK_PATH_ENV, p)));
    sh
}
