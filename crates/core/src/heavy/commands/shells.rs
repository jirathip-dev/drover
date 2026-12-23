use super::launch::{text, Env, BIN, LEASE, REPO, TOOLS};
use super::{nonce, Pool};
use crate::config::Config;
use crate::db::Store;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use std::{env, fs};

const NAMES: [&str; 3] = ["zsh", "bash", "sh"];
const FLAGS: [&str; 2] = ["-c", "-lc"];
const MARK: &str = "drover-wrapper ";
const FRESH_SECS: i64 = 600;
const FAILED_SECS: i64 = 60;
const PROBE_LIMIT: Duration = Duration::from_secs(30);
const ZDOTDIR: &str = "ZDOTDIR";
const BASH_ENV: &str = "BASH_ENV";
const PREVIOUS_ZDOTDIR: &str = "DROVER_PREVIOUS_ZDOTDIR";
const PREVIOUS_BASH_ENV: &str = "DROVER_PREVIOUS_BASH_ENV";
const HEAVY_ZDOTDIR: &str = "DROVER_HEAVY_ZDOTDIR";
const HEAVY_SH: &str = "DROVER_HEAVY_SH";
const SH_FUNCTION: &str = "BASH_FUNC_[%%";

const FRONT: &str = r#"case "$PATH" in
    "$DROVER_HEAVY_BIN":*) ;;
    *) export PATH="$DROVER_HEAVY_BIN:$PATH" ;;
esac
"#;
const ON_COMMAND: &str =
    r#"trap 'case "$PATH" in "$DROVER_HEAVY_BIN":*) ;; *) PATH="$DROVER_HEAVY_BIN:$PATH"; trap - DEBUG ;; esac' DEBUG"#;
const BASH_PREVIOUS: &str = r#"if [ -n "${DROVER_PREVIOUS_BASH_ENV:-}" ] && [ -r "$DROVER_PREVIOUS_BASH_ENV" ]; then
    . "$DROVER_PREVIOUS_BASH_ENV"
fi
"#;
const SH_STARTUP: &str = r#"() {  if [[ :$SHELLOPTS: != *:posix:* ]]; then
    if [[ ${BASH##*/} = sh ]]; then
        set -T
        trap 'if [[ :$SHELLOPTS: = *:posix:* ]]; then trap - DEBUG; set +T; PATH="$DROVER_HEAVY_BIN:$PATH"; fi' DEBUG
    fi
fi
builtin [ "$@"
}"#;
const ZSH_FILES: [&str; 5] = [".zshenv", ".zprofile", ".zshrc", ".zlogin", ".zlogout"];
const ZSH_HEAD: &str = r#"trap - DEBUG
unset ZDOTDIR
if (( ${+DROVER_PREVIOUS_ZDOTDIR} )); then
    export ZDOTDIR="$DROVER_PREVIOUS_ZDOTDIR"
elif (( ${+_drover_zdotdir} )); then
    ZDOTDIR="$_drover_zdotdir"
fi
"#;
const ZSH_TAIL: &str = r#"unset DROVER_PREVIOUS_ZDOTDIR _drover_zdotdir
if (( ${+ZDOTDIR} )); then
    if [[ "${(t)ZDOTDIR}" == *export* ]]; then
        export DROVER_PREVIOUS_ZDOTDIR="$ZDOTDIR"
    else
        _drover_zdotdir="$ZDOTDIR"
    fi
fi
export ZDOTDIR="$DROVER_HEAVY_ZDOTDIR"
"#;
const ZSH_SH: &str = r#"function sh /bin/sh {
    /usr/bin/env "BASH_FUNC_[%%=$DROVER_HEAVY_SH" /bin/sh "$@"
}
"#;
const ZSH_HISTORY: &str = r#"if [[ "${HISTFILE-}" == "$DROVER_HEAVY_ZDOTDIR"/* ]]; then
    HISTFILE="${ZDOTDIR-$HOME}/${HISTFILE##*/}"
fi
"#;

#[derive(Serialize, Deserialize)]
struct Verified {
    key: u64,
    at: i64,
    bypass: Vec<String>,
}

fn bash_hook() -> String {
    format!("{BASH_PREVIOUS}{FRONT}case \"$-\" in\n    *c*) {ON_COMMAND} ;;\n    *) unset -f [ ;;\nesac\n")
}

fn zsh_hook(file: &str) -> String {
    let history = if file == ".zshrc" { ZSH_HISTORY } else { "" };
    let shell = if file == ".zshenv" { ZSH_SH } else { "" };
    format!(
        "{ZSH_HEAD}{history}if [[ -r \"${{ZDOTDIR-$HOME}}/{file}\" ]]; then\n    . \"${{ZDOTDIR-$HOME}}/{file}\"\nfi\n\
         {ZSH_TAIL}{FRONT}{shell}if (( ${{+ZSH_EXECUTION_STRING}} )); then\n    {ON_COMMAND}\nfi\n"
    )
}

fn replace(path: &Path, body: &str) -> Result<()> {
    ensure!(!path.is_symlink(), "unexpected link at {}", path.display());
    if fs::read_to_string(path).is_ok_and(|now| now == body) {
        return Ok(());
    }
    let next = path.with_file_name(format!("next-{}", nonce()?));
    fs::write(&next, body)?;
    fs::rename(&next, path).with_context(|| format!("writing {}", path.display()))
}

fn redirect(values: &mut Env, name: &str, saved: &str, ours: &Path) -> Result<()> {
    let previous = values
        .get(name)
        .cloned()
        .or_else(|| env::var(name).ok())
        .filter(|p| Path::new(p) != ours)
        .or_else(|| env::var(saved).ok());
    if let Some(previous) = previous {
        values.insert(saved.into(), previous);
    }
    values.insert(name.into(), text(ours)?);
    Ok(())
}

pub(super) fn hook(pool: &Pool, values: &mut Env) -> Result<()> {
    let bash = pool.root.join("path.bash");
    replace(&bash, &bash_hook())?;
    let zsh = pool.root.join("zsh");
    fs::create_dir_all(&zsh)?;
    for file in ZSH_FILES {
        replace(&zsh.join(file), &zsh_hook(file))?;
    }
    redirect(values, BASH_ENV, PREVIOUS_BASH_ENV, &bash)?;
    redirect(values, ZDOTDIR, PREVIOUS_ZDOTDIR, &zsh)?;
    values.insert(HEAVY_ZDOTDIR.into(), text(&zsh)?);
    values.insert(HEAVY_SH.into(), SH_STARTUP.into());
    values.insert(SH_FUNCTION.into(), SH_STARTUP.into());
    values.insert("SHLVL".into(), "1".into());
    Ok(())
}

fn lane_var(lane: &Env, name: &str) -> Option<String> {
    lane.get(name).cloned().or_else(|| env::var(name).ok())
}

fn runs(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn lane_shells(lane: &Env) -> BTreeSet<PathBuf> {
    let path = lane_var(lane, "PATH").unwrap_or_default();
    let mut found = BTreeSet::new();
    for dir in std::iter::once(PathBuf::from("/bin")).chain(env::split_paths(&path)) {
        let Some(dir) = dir.is_absolute().then(|| dir.canonicalize().ok()).flatten() else {
            continue;
        };
        found.extend(NAMES.iter().map(|name| dir.join(name)).filter(|p| runs(p)));
    }
    let own = lane_var(lane, "SHELL").map(PathBuf::from);
    found.extend(
        own.filter(|p| p.is_absolute() && runs(p) && (p.ends_with("fish") || NAMES.iter().any(|n| p.ends_with(n)))),
    );
    found
}

fn probe(shell: &Path, flag: &str, lane: &Env, dir: &Path, limit: Duration) -> Result<Vec<String>> {
    let script: String = TOOLS
        .iter()
        .map(|tool| format!("printf '\\n{MARK}%s\\n' \"$(command -v {tool})\"\n"))
        .collect();
    let (stdin, peer) = UnixStream::pair()?;
    drop(peer);
    let mut cmd = Command::new(shell);
    cmd.args([flag, &script]).current_dir(dir).env_remove(LEASE).envs(lane);
    let out = crate::process::run_group_stdout(&mut cmd, limit, Stdio::from(OwnedFd::from(stdin)))?;
    let found: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix(MARK).map(str::to_owned))
        .collect();
    if found.len() != TOOLS.len() {
        bail!("it answered for {} of {} tools", found.len(), TOOLS.len());
    }
    Ok(found)
}

pub(super) fn bypass(shell: &Path, flag: &str, lane: &Env, dir: &Path, limit: Duration) -> Option<String> {
    let name = format!("`{} {flag}`", shell.display());
    let ask = || probe(shell, flag, lane, dir, limit);
    let found = match ask().or_else(|e| if crate::process::is_timeout(&e) { ask() } else { Err(e) }) {
        Ok(found) => found,
        Err(e) => return Some(format!("{name} could not be checked: {e:#}")),
    };
    let bin = Path::new(lane.get(BIN)?);
    let missed: Vec<(&str, &String)> = TOOLS
        .iter()
        .copied()
        .zip(&found)
        .filter(|(tool, at)| Path::new(at) != bin.join(tool))
        .collect();
    let (_, first) = missed.first()?;
    let tools: Vec<&str> = missed.iter().map(|(tool, _)| *tool).collect();
    let first = if first.is_empty() { "nothing" } else { first.as_str() };
    Some(format!(
        "{name} bypasses the wrappers for {} (it finds {first})",
        tools.join(", ")
    ))
}

fn stamp(path: &Path) -> Option<(i64, i64, u64)> {
    path.metadata().ok().map(|m| (m.mtime(), m.mtime_nsec(), m.size()))
}

fn key(lanes: &[Env], shells: &[(PathBuf, &Env)]) -> Result<u64> {
    let mut state = DefaultHasher::new();
    let exe = env::current_exe()?;
    (&exe, stamp(&exe)).hash(&mut state);
    lanes.hash(&mut state);
    for (shell, _) in shells {
        (shell, stamp(shell)).hash(&mut state);
    }
    for name in ["HOME", "PATH", "SHELL", "ENV", "XDG_CONFIG_HOME"] {
        env::var_os(name).hash(&mut state);
    }
    let system = ["profile", "bashrc", "paths", "paths.d", "zshenv", "zprofile", "zlogin"];
    for file in system {
        stamp(&Path::new("/etc").join(file)).hash(&mut state);
    }
    for lane in lanes {
        for dir in ["HOME", PREVIOUS_ZDOTDIR]
            .iter()
            .filter_map(|name| lane_var(lane, name))
        {
            for file in ZSH_FILES
                .iter()
                .chain(&[".profile", ".bash_profile", ".bash_login", ".bashrc"])
            {
                stamp(&Path::new(&dir).join(file)).hash(&mut state);
            }
        }
    }
    Ok(state.finish())
}

fn verify(cfg: &Config, failed_secs: i64) -> Result<Vec<String>> {
    let mut lanes: Vec<Env> = Vec::new();
    for repo in cfg.repo.values() {
        if repo.command_pool.as_ref().is_some_and(|pool| pool.config.is_some()) {
            let mut lane = repo.agent_env("check", None)?;
            lane.remove(REPO);
            if !lanes.contains(&lane) {
                lanes.push(lane);
            }
        }
    }
    if lanes.is_empty() {
        return Ok(Vec::new());
    }
    let mut shells = Vec::new();
    for lane in &lanes {
        if cfg.heavy_shells.is_empty() {
            shells.extend(lane_shells(lane).into_iter().map(|shell| (shell, lane)));
        } else {
            shells.extend(cfg.heavy_shells.iter().map(|shell| (shell.clone(), lane)));
        }
    }
    ensure!(!shells.is_empty(), "no zsh, bash or sh to check");
    let root = cfg.state_db.with_extension("heavy");
    let record = root.join("shells.json");
    let key = key(&lanes, &shells)?;
    let verified = fs::read(&record)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Verified>(&raw).ok());
    if let Some(v) = verified.filter(|v| v.key == key) {
        let keep = if v.bypass.is_empty() { FRESH_SECS } else { failed_secs };
        if (v.at..v.at.saturating_add(keep)).contains(&Store::now_ts()) {
            return Ok(v.bypass);
        }
    }
    let found: BTreeSet<String> = std::thread::scope(|scope| {
        let probes: Vec<_> = shells
            .iter()
            .flat_map(|(shell, lane)| FLAGS.map(|flag| (shell, flag, *lane)))
            .map(|(shell, flag, lane)| {
                let root = &root;
                scope.spawn(move || bypass(shell, flag, lane, root, PROBE_LIMIT))
            })
            .collect();
        probes
            .into_iter()
            .filter_map(|p| p.join().unwrap_or_else(|_| Some("a shell check stopped early".into())))
            .collect()
    });
    let verified = Verified {
        key,
        at: Store::now_ts(),
        bypass: found.into_iter().collect(),
    };
    replace(&record, &serde_json::to_string(&verified)?)?;
    Ok(verified.bypass)
}

fn reasons(cfg: &Config, failed_secs: i64) -> Vec<String> {
    verify(cfg, failed_secs).unwrap_or_else(|e| vec![format!("the shell check failed: {e:#}")])
}

pub(crate) fn bypasses(cfg: &Config) -> Vec<String> {
    reasons(cfg, 0)
}

pub(super) fn recent_bypasses(cfg: &Config) -> Vec<String> {
    reasons(cfg, FAILED_SECS)
}

fn report_file(cfg: &Config) -> PathBuf {
    cfg.state_db.with_extension("heavy").join("reported.json")
}

pub(crate) fn reported(cfg: &Config, report: &str) -> bool {
    fs::read_to_string(report_file(cfg)).is_ok_and(|last| last == report)
}

pub(crate) fn remember_report(cfg: &Config, report: Option<&str>) -> Result<()> {
    let file = report_file(cfg);
    match report {
        Some(report) => replace(&file, report),
        None if file.try_exists()? => Ok(fs::remove_file(file)?),
        None => Ok(()),
    }
}
