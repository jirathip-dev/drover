use super::{gatekeeper_in, Check};
use crate::config::RepoConfig;
use crate::db::StoreAccess;
use crate::drive::fix_check::Report;
use crate::drive::remote::{self, gate_passed, gates_to_repeat, one_gate, Plan, Repeat};
use crate::model::Failed;
use crate::process::{is_timeout, Clock, Limit};
use anyhow::{anyhow, ensure, Result};
use serde_json::{json, Value};
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

const LIST_LIMIT: Duration = Duration::from_secs(60);
const SHELL: [char; 11] = [';', '&', '|', '<', '>', '(', ')', '`', '$', '#', '\n'];

type Ready<'a> = dyn Fn(Option<Limit>) -> Result<()> + 'a;
type RunOnce<'a> = dyn Fn(&str, Option<Limit>) -> Result<(bool, String)> + 'a;

pub(in crate::drive) struct Rounds<'a> {
    pub cfg: &'a RepoConfig,
    pub cwd: &'a Path,
    pub command: &'a str,
    pub limit: Option<Duration>,
    pub ready: &'a Ready<'a>,
    pub run: &'a RunOnce<'a>,
    pub note: &'a dyn Fn(&Repeat<'_>) -> Result<()>,
}

pub(super) struct First<'a> {
    pub run: &'a RunOnce<'a>,
    pub since: Option<i64>,
}

enum Next {
    AllAsked,
    FromReport,
    Gates(Vec<String>),
}

struct Round {
    ok: bool,
    tail: String,
    failed: Failed,
    next: Next,
}

impl Round {
    fn unplanned(ok: bool, tail: String) -> Self {
        Self {
            ok,
            tail,
            failed: Failed::default(),
            next: Next::AllAsked,
        }
    }
}

pub(in crate::drive) struct Ended {
    pub ok: bool,
    pub tail: String,
    pub failed: Failed,
    pub clock: Option<Clock>,
}

pub(in crate::drive) fn event(mut data: Value, repeat: &Repeat<'_>, cfg: &RepoConfig) -> Value {
    if let Some(fields) = data.as_object_mut() {
        fields.insert("failed_gates".into(), json!(shown(repeat.failed, cfg)));
        fields.insert("whole".into(), json!(repeat.gates.is_empty()));
        fields.insert("tail".into(), json!(cfg.scrub(repeat.tail)));
    }
    data
}

fn shown(gates: &[String], cfg: &RepoConfig) -> Vec<String> {
    gates.iter().filter(|g| cfg.scrub(g) == **g).cloned().collect()
}

fn list_command(command: &str) -> Option<String> {
    let env: String = command.split_inclusive(' ').take_while(|w| w.contains('=')).collect();
    let check = command.strip_prefix(&env).filter(|_| !command.contains(SHELL))?;
    let tool = gatekeeper_in(check)?;
    Some(format!("{env}{} list --json", tool.strip_suffix(" check")?))
}

impl Check {
    pub(super) fn note_repeat(
        &self,
        again: &Repeat<'_>,
        cfg: &RepoConfig,
        store: StoreAccess<'_>,
        actor: &str,
    ) -> Result<()> {
        let data = json!({"pr": self.pr, "head_sha": self.head, "runner": self.runner.name});
        let (repo, issue) = (&self.entry.repo, Some(self.entry.issue));
        store.with(|s| s.append_event(repo, issue, "checks-repeat", actor, &event(data, again, cfg)))?;
        Ok(())
    }
}

impl Rounds<'_> {
    pub(in crate::drive) fn go(&self, only: Option<&[String]>, clock: Option<Clock>, repeats: u32) -> Result<Ended> {
        self.go_from(None, only, clock, repeats)
    }

    pub(super) fn go_from(
        &self,
        first: Option<&First<'_>>,
        only: Option<&[String]>,
        mut clock: Option<Clock>,
        repeats: u32,
    ) -> Result<Ended> {
        let plan = OnceCell::new();
        let mut round = self.once(first, only, clock.as_ref(), &plan)?;
        for _ in 0..repeats {
            if round.ok {
                break;
            }
            clock = self.limit.map(Clock::start);
            let gates = self.next(round.next, only, clock.as_ref(), &plan)?;
            (self.note)(&Repeat {
                failed: &round.failed.gates,
                gates: gates.as_deref().unwrap_or_default(),
                tail: &round.tail,
            })?;
            round = self.once(None, gates.as_deref(), clock.as_ref(), &plan)?;
        }
        Ok(Ended {
            ok: round.ok,
            tail: round.tail,
            failed: Failed {
                gates: shown(&round.failed.gates, self.cfg),
                tests: round.failed.tests,
            },
            clock,
        })
    }

    fn ready(&self, clock: Option<&Clock>) -> Result<Option<Limit>> {
        let left = || clock.map(Clock::left).transpose();
        (self.ready)(left()?)?;
        left()
    }

    fn plan<'p>(&self, clock: Option<&Clock>, known: &'p OnceCell<Plan>) -> Result<Result<&'p Plan>> {
        if let Some(plan) = known.get() {
            return Ok(Ok(plan));
        }
        let left = self.ready(clock)?;
        let plan = self.list(left.map_or(LIST_LIMIT.into(), |left| left.at_most(LIST_LIMIT)))?;
        clock.map(Clock::left).transpose()?;
        Ok(plan.map(|plan| known.get_or_init(|| plan)))
    }

    fn list(&self, limit: Limit) -> Result<Result<Plan>> {
        let Some(list) = list_command(self.command) else {
            return Ok(Err(anyhow!("the check command is not one plain Gatekeeper call")));
        };
        if let Err(why) = remote::remove(&self.cwd.join(remote::PLAN)) {
            return Ok(Err(why));
        }
        let list = format!("mkdir -p {} && {list} >{}", crate::needs::GATE_DIR, remote::PLAN);
        match (self.run)(&list, Some(limit)) {
            Ok((true, _)) => Ok(Plan::listed(self.cwd)),
            Ok((false, tail)) => Ok(Err(anyhow!("`gatekeeper list` failed: {tail}"))),
            Err(why) if is_timeout(&why) => Ok(Err(why)),
            Err(why) => Err(why),
        }
    }

    fn next(
        &self,
        next: Next,
        asked: Option<&[String]>,
        clock: Option<&Clock>,
        known: &OnceCell<Plan>,
    ) -> Result<Option<Vec<String>>> {
        Ok(match next {
            Next::AllAsked => asked.map(<[String]>::to_vec),
            Next::Gates(gates) => Some(gates),
            Next::FromReport => {
                let plan = self.plan(clock, known)?;
                plan.and_then(|plan| gates_to_repeat(self.cwd, plan)).ok().flatten()
            }
        })
    }

    fn alone(&self, gate: &str, plan: &Plan, left: Option<Limit>) -> Result<(Result<bool>, String, Failed)> {
        let report = Report::before(self.cwd);
        let (ok, tail) = (self.run)(&one_gate(self.command, gate), left)?;
        let seen = || {
            ensure!(report.fresh, "an old report is in the way");
            gate_passed(self.cwd, plan, gate, ok)
        };
        Ok((seen(), tail, report.failed(self.cfg)))
    }

    fn once(
        &self,
        first: Option<&First<'_>>,
        only: Option<&[String]>,
        clock: Option<&Clock>,
        known: &OnceCell<Plan>,
    ) -> Result<Round> {
        let Some(gates) = only else {
            let run = first.map_or(self.run, |first| first.run);
            let (report, left) = match first.and_then(|first| first.since) {
                Some(since) => (Report::since(self.cwd, since), None),
                None => (Report::before(self.cwd), self.ready(clock)?),
            };
            let (ok, tail) = run(self.command, left)?;
            let narrow = !ok && report.came_back() && list_command(self.command).is_some();
            return Ok(Round {
                ok,
                tail,
                failed: if ok { Failed::default() } else { report.failed(self.cfg) },
                next: if narrow { Next::FromReport } else { Next::AllAsked },
            });
        };
        if gates.is_empty() {
            return Ok(Round::unplanned(true, String::new()));
        }
        let plan = match self.plan(clock, known)? {
            Ok(plan) => plan,
            Err(why) => {
                let tail = format!("{} did not run: no plan for their order: {why:#}", gates.join(", "));
                return Ok(Round::unplanned(false, tail));
            }
        };
        let (mut passed, mut red, mut failed, mut tests) = (Vec::new(), Vec::new(), Vec::new(), BTreeMap::new());
        let mut unclear = false;
        for gate in gates {
            if plan.is_blocked(gate, &failed) {
                red.push(format!("{gate} did not run: a gate it runs after failed"));
                continue;
            }
            let (seen, tail, named) = self.alone(gate, plan, self.ready(clock)?)?;
            match seen {
                Ok(true) => {
                    passed.push(tail);
                    continue;
                }
                Ok(false) => red.push(tail),
                Err(why) => {
                    unclear = true;
                    red.push(format!("{tail}\n{gate} does not count as passed: {why:#}"));
                }
            }
            failed.push(gate.clone());
            tests.extend(named.tests);
        }
        let ok = failed.is_empty();
        let chained = failed.iter().any(|gate| plan.is_chained(gate));
        Ok(Round {
            ok,
            tail: if ok { passed } else { red }.join("\n"),
            next: if unclear || chained {
                Next::AllAsked
            } else {
                Next::Gates(failed.clone())
            },
            failed: Failed { gates: failed, tests },
        })
    }
}

#[cfg(test)]
pub(in crate::drive) mod tests;
