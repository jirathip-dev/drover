use crate::process::run_ok;
use anyhow::Result;
use serde_json::Value;
use shed_client::proto::TerminalInfo;
use std::cell::OnceCell;
use std::collections::{BTreeSet, VecDeque};
use std::process::Command;
use std::time::Duration;

pub(super) const RUNNING: &str = "running: ";
const LIMIT_SECS: i64 = 60 * 60;
const PS_TIMEOUT: Duration = Duration::from_secs(5);
const FILE_WATCHER: &str = " fsmonitor--daemon run";
const INTERPRETERS: [&str; 9] = ["node", "bun", "deno", "python", "ruby", "perl", "sh", "bash", "zsh"];

#[derive(Debug)]
pub(super) struct Process {
    pub pid: i32,
    ppid: i32,
    pgid: i32,
    command: String,
}

impl Process {
    fn parse(line: &str) -> Option<Self> {
        let mut rest = line;
        let mut field = || {
            let (field, tail) = rest.trim_start().split_once(' ')?;
            rest = tail;
            Some(field)
        };
        let (pid, parent, group, stat) = (field()?, field()?, field()?, field()?);
        (!stat.starts_with('Z')).then_some(Self {
            pid: pid.parse().ok()?,
            ppid: parent.parse().ok()?,
            pgid: group.parse().ok()?,
            command: rest.trim().to_string(),
        })
    }

    fn program(&self) -> Option<&str> {
        self.command.split_whitespace().next()
    }
}

#[derive(Debug, Default)]
pub(super) struct Processes(OnceCell<Vec<Process>>);

impl Processes {
    fn all(&self) -> &[Process] {
        self.0.get_or_init(|| read_processes().unwrap_or_default())
    }

    pub fn tree(&self, root: i32) -> Vec<&Process> {
        let all = self.all();
        let mut queue: VecDeque<&Process> = all.iter().filter(|p| p.pid == root).collect();
        queue.extend(all.iter().filter(|p| p.pgid == root && p.pid != root));
        let mut seen: BTreeSet<i32> = queue.iter().map(|p| p.pid).collect();
        let mut tree = Vec::new();
        while let Some(parent) = queue.pop_front() {
            queue.extend(all.iter().filter(|p| p.ppid == parent.pid && seen.insert(p.pid)));
            tree.push(parent);
        }
        tree
    }
}

fn read_processes() -> Result<Vec<Process>> {
    let mut ps = Command::new("ps");
    ps.env("LC_ALL", "C")
        .args(["-axww", "-o", "pid=,ppid=,pgid=,stat=,args="]);
    let listed = run_ok(&mut ps, PS_TIMEOUT, "listing processes")?;
    Ok(listed.lines().filter_map(Process::parse).collect())
}

pub(super) fn background_child(t: &TerminalInfo) -> Option<&str> {
    let reported = t.reported.as_ref().filter(|r| r.state == "running")?;
    reported.note.as_deref()?.strip_prefix(RUNNING)
}

fn program_name(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    let plain = name.trim_end_matches(|c: char| c == '.' || c.is_ascii_digit());
    let interpreter = INTERPRETERS.iter().find(|known| plain.eq_ignore_ascii_case(known));
    interpreter.map_or(name, |known| known)
}

fn runs(program: &str, launched: &str) -> bool {
    let same = |path: &str| !path.contains(char::is_whitespace) && program_name(path) == program_name(program);
    let script = || {
        let (interpreter, path) = launched.split_once(' ')?;
        let known = INTERPRETERS.contains(&program_name(interpreter));
        Some(known && path.contains('/') && (path == program || same(path)))
    };
    launched == program || same(launched) || script().unwrap_or(false)
}

fn runs_package(args: &[&str], command: &str) -> bool {
    let named = args.iter().skip_while(|arg| arg.starts_with('-'));
    let named: Vec<&str> = named.copied().collect();
    !named.is_empty() && command.strip_prefix("npm exec ") == Some(named.join(" ").as_str())
}

fn starts_server(server: &Value, command: &str) -> bool {
    let program = server.get("command").and_then(Value::as_str).unwrap_or_default();
    let args = server.get("args").and_then(Value::as_array).into_iter().flatten();
    let args: Vec<&str> = args.filter_map(Value::as_str).collect();
    let tail: String = args.iter().map(|arg| format!(" {arg}")).collect();
    let launched = command.strip_suffix(tail.as_str());
    let direct = !program.is_empty() && launched.is_some_and(|launched| runs(program, launched));
    direct
        || match program_name(program) {
            "npx" => runs_package(&args, command),
            "uvx" => launched
                .and_then(|launched| launched.strip_suffix(" tool uvx"))
                .is_some_and(|launched| runs("uv", launched)),
            _ => false,
        }
}

fn is_mcp_server(t: &TerminalInfo, command: &str) -> bool {
    let servers = t.session.as_ref().map_or(&[][..], |s| s.mcp_servers.as_slice());
    servers.iter().any(|server| starts_server(server, command))
}

fn is_helper(t: &TerminalInfo, command: &str) -> bool {
    command.ends_with(FILE_WATCHER) || is_mcp_server(t, command)
}

fn without_age(child: &str) -> &str {
    child.rsplit_once(" (").map_or(child, |(command, _age)| command).trim()
}

fn works_beside_helper(t: &TerminalInfo, child: &str, processes: &Processes) -> Option<bool> {
    let shown = without_age(child);
    let tree = processes.tree(t.pid?);
    let helper = tree
        .iter()
        .find(|p| !shown.is_empty() && p.command.starts_with(shown) && is_helper(t, &p.command))?;
    let mut agent = BTreeSet::new();
    let mut programs = BTreeSet::new();
    let mut above = helper.ppid;
    while let Some(p) = tree.iter().find(|p| p.pid == above) {
        if !agent.insert(p.pid) {
            break;
        }
        programs.extend(p.program());
        above = p.ppid;
    }
    let inside: BTreeSet<i32> = tree.iter().map(|p| p.pid).collect();
    for p in tree {
        let top = agent.contains(&p.ppid) || !inside.contains(&p.ppid);
        if agent.contains(&p.pid) || !top || is_helper(t, &p.command) {
            continue;
        }
        if p.program().is_none_or(|program| !programs.contains(program)) {
            return Some(true);
        }
        agent.insert(p.pid);
    }
    Some(false)
}

pub(super) fn background_held(t: &TerminalInfo, now: i64, processes: &Processes) -> bool {
    let builds = matches!(t.labels.get("role").map(String::as_str), Some("impl" | "fix"));
    let recent = t
        .session
        .as_ref()
        .and_then(|s| s.turn_ended)
        .and_then(|ts| i64::try_from(ts).ok())
        .is_some_and(|ended| now.saturating_sub(ended) < LIMIT_SECS);
    builds
        && t.live()
        && recent
        && background_child(t).is_some_and(|child| {
            works_beside_helper(t, child, processes).unwrap_or_else(|| !is_mcp_server(t, without_age(child)))
        })
}

#[cfg(test)]
mod tests;
