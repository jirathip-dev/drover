use crate::check_runner::Runner;
use crate::config::{RepoConfig, PRIVATE_NAMES_ENV};
use crate::model::{Failed, RemotePass};
use crate::needs::{self, Need};
use crate::process::{
    self,
    running::{Running, RECORD},
    Clock,
};
use crate::ratchet::check::Lab;
use crate::ratchet::invariants::LawListChange;
use crate::ratchet::lower_counts::Names;
use crate::ratchet::recipe::{Metric, Resolved};
use crate::worktree::{manager::WorktreeManager, Bounds};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

mod failed;
pub mod lane_command;
mod outcome;
mod outgoing;
mod repeat;
#[cfg(test)]
mod tests;

pub use failed::{failed_in, MOST_TESTS};
use outcome::Seen;
pub use repeat::{gate_passed, gates_to_repeat, Repeat};

pub const REPORT: &str = "target/gatekeeper/report.json";
pub const PLAN: &str = "target/gatekeeper/drover-plan.json";
const RECEIPT: &str = "target/gatekeeper/drover-run.json";
const STATUS: &str = "target/gatekeeper/drover-runner.status";
const BODY_ENV: &str = "DROVER_PR_BODY";
const HYGIENE: &str = "core/hygiene";
const NO_OUTCOME: &str = "the runner left no outcome";

const SCRIPT: &str = r#"set -u
head=$1 base=$2 run=$3 check=$4 out=target/gatekeeper
shift 4
mkdir -p "$out" && rm -f "$out/report.json" "$out/drover-run.json" "$out/drover-failed.txt" || exit 1
if [ "$(git rev-parse HEAD)" != "$head" ] || ! git diff --quiet HEAD --; then
  echo "drover: this machine does not hold commit $head" >&2
  exit 1
fi
printf %s "$DROVER_PR_BODY" >"$out/pr-body.md" || exit 1
unset DROVER_PR_BODY
code=0
check() {
  GATEKEEPER_HEAD=$head $check --base "origin/$base" --pr-body "$out/pr-body.md" "$@"
}
if [ "$#" = 0 ]; then
  check || code=$?
else
  all='' sep='['
  for gate in "$@"; do
    rm -f "$out/report.json"
    one=0
    check --gate "$gate" || one=$?
    [ "$one" = 0 ] || code=$one
    [ -f "$out/report.json" ] || { all=''; break; }
    all="$all$sep{\"gate\":\"$gate\",\"exit\":$one,\"report\":$(cat "$out/report.json")}" sep=,
  done
  [ -z "$all" ] || printf '%s]' "$all" >"$out/report.json"
fi
grep -HE -m 200 '^(failed|flaky): ' "$out"/*.log >"$out/drover-failed.txt" 2>/dev/null || :
printf '{"run":"%s","head":"%s","exit":%s}\n' "$run" "$(git rev-parse HEAD)" "$code" >"$out/drover-run.json"
exit "$code"
"#;

pub enum Finished {
    Red(String, Failed, Option<RemotePass>),
    Passed(RemotePass, String, Clock),
}

pub struct Request<'a> {
    pub repo: &'a str,
    pub cwd: &'a Path,
    pub head: &'a str,
    pub body: &'a str,
    pub command: &'a str,
}

pub struct Remote<'a> {
    pub request: Request<'a>,
    pub runner: &'a Runner,
    pub cfg: &'a RepoConfig,
    pub worktrees: &'a dyn WorktreeManager,
    pub slot: Option<&'a File>,
    pub stop: &'a dyn Fn() -> bool,
    pub clock: Clock,
    pub limit: Duration,
    /// Records a repeat. `false` means that the red round stands and nothing runs again.
    pub note: &'a dyn Fn(&Repeat<'_>) -> Result<bool>,
}

type Shards = BTreeSet<(String, String)>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Planned {
    runs: bool,
    shards: Shards,
}

impl Planned {
    fn alone(&self) -> Self {
        let mut alone = self.clone();
        if self.shards.len() == 1 {
            let first = |(leg, shard): &(String, String)| shard.starts_with("1/").then(|| (leg.clone(), "1/1".into()));
            alone.shards = self.shards.iter().filter_map(first).collect();
        }
        alone
    }
}

/// The pinned Gatekeeper version and every gate it plans, with the shards of each and the legs that wait for another.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    version: String,
    gates: BTreeMap<String, Planned>,
    after: BTreeMap<String, String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Judged {
    failed: Vec<String>,
    passed: Vec<String>,
    after: Vec<String>,
    elsewhere: Vec<String>,
    tests: BTreeMap<String, Vec<String>>,
}

impl Plan {
    fn pinned(cwd: &Path) -> Result<String> {
        let config = std::fs::read_to_string(cwd.join(needs::path(Need::GatekeeperConfig)))?;
        toml::from_str::<toml::Value>(&config)?
            .get("pin")
            .and_then(|pin| pin.get("version")?.as_str().map(String::from))
            .context("the repo pins no Gatekeeper release")
    }

    /// The plan in `cwd` that the check's own Gatekeeper wrote to `PLAN`.
    pub fn listed(cwd: &Path) -> Result<Self> {
        Self::parse(Self::pinned(cwd)?, &read_json(&cwd.join(PLAN), "Gatekeeper plan")?)
    }

    fn read(remote: &Remote<'_>) -> Result<Self> {
        let cwd = remote.request.cwd;
        let version = Self::pinned(cwd)?;
        let out = remote.recorded(|list| {
            list.arg(cwd.join(needs::path(Need::GatekeeperRun)));
            list.args(["list", "--json"]).current_dir(cwd);
        })?;
        ensure!(out.status.success(), "`gatekeeper list` failed");
        Self::parse(version, &serde_json::from_slice(&out.stdout)?)
    }

    fn parse(version: String, list: &Value) -> Result<Self> {
        let mut gates = BTreeMap::<String, Planned>::new();
        for (shard, row) in sharded_rows(list)? {
            let id = row
                .pointer("/gate/id")
                .and_then(Value::as_str)
                .context("unnamed gate")?;
            ensure!(is_gate_id(id), "unexpected gate name");
            let planned = gates.entry(id.to_string()).or_default();
            planned.runs |= row.get("decision") == Some(&json!("run"));
            ensure!(planned.shards.insert(shard), "{id} is planned twice in one shard");
        }
        ensure!(!gates.is_empty(), "Gatekeeper plans no gate");
        let jobs = list.get("jobs").and_then(Value::as_array).into_iter().flatten();
        let name = |job: &Value, key: &str| job.get(key)?.as_str().map(String::from);
        let after = jobs
            .filter_map(|job| name(job, "leg").zip(name(job, "after")))
            .collect();
        Ok(Self { version, gates, after })
    }

    fn judge(&self, report: &Value, exit: i64) -> Result<Judged> {
        ensure!(
            report.get("version").and_then(Value::as_str) == Some(self.version.as_str()),
            "the report is not from Gatekeeper {}",
            self.version
        );
        let mut found = BTreeMap::<&str, (Shards, Seen)>::new();
        for (shard, row) in sharded_rows(report)? {
            let id = row
                .get("id")
                .and_then(Value::as_str)
                .context("unnamed gate in the report")?;
            ensure!(self.gates.contains_key(id), "the report has an unplanned gate");
            let outcome = row.get("outcome").context("a gate without an outcome")?;
            let seen = Seen::of(outcome).with_context(|| format!("{id} has no usable outcome"))?;
            let (shards, worst) = found.entry(id).or_insert_with(|| (Shards::new(), Seen::EmptyShard));
            ensure!(shards.insert(shard), "the report has {id} twice in one shard");
            *worst = seen.max(*worst);
        }
        let whole = |id: &str, planned: &Planned| found.get(id).is_some_and(|(seen, _)| *seen == planned.shards);
        let missing = self.gates.iter().filter(|(id, planned)| !whole(id, planned)).count();
        ensure!(
            missing == 0,
            "partial report: {missing} gate(s) missing or without all shards"
        );
        let mut judged = Judged::default();
        for (id, (_, worst)) in found {
            match worst {
                Seen::Red => judged.failed.push(id.into()),
                Seen::Passed => judged.passed.push(id.into()),
                Seen::WrongHost => judged.elsewhere.push(id.into()),
                Seen::After => judged.after.push(id.into()),
                Seen::NotRun | Seen::EmptyShard => {}
            }
        }
        let failed = !(judged.failed.is_empty() && judged.elsewhere.is_empty());
        ensure!(failed == (exit != 0), "the report and exit code {exit} disagree");
        Ok(judged)
    }
}

impl Judged {
    fn without_hygiene(mut self) -> Self {
        for gates in [&mut self.failed, &mut self.passed, &mut self.after, &mut self.elsewhere] {
            gates.retain(|g| g != HYGIENE);
        }
        self
    }
}

pub fn one_gate(command: &str, gate: &str) -> String {
    format!("{command} --gate '{gate}'")
}

pub fn is_gate_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
}

pub fn rows(doc: &Value) -> Result<impl Iterator<Item = &Value>> {
    let jobs = doc
        .get("jobs")
        .and_then(Value::as_array)
        .context("no Gatekeeper jobs")?;
    let gates: Option<Vec<_>> = jobs.iter().map(|j| j.get("gates")?.as_array()).collect();
    Ok(gates.context("a Gatekeeper job without gates")?.into_iter().flatten())
}

fn sharded_rows(doc: &Value) -> Result<Vec<((String, String), &Value)>> {
    let mut all = Vec::new();
    for job in doc
        .get("jobs")
        .and_then(Value::as_array)
        .context("no Gatekeeper jobs")?
    {
        let name = |key: &str| job.get(key).and_then(Value::as_str);
        let (leg, shard) = name("leg")
            .zip(name("shard"))
            .context("a Gatekeeper job without a shard")?;
        let gates = job.get("gates").and_then(Value::as_array);
        let gates = gates.context("a Gatekeeper job without gates")?;
        all.extend(gates.iter().map(|gate| ((leg.into(), shard.into()), gate)));
    }
    Ok(all)
}

fn fact<'a>(status: &'a str, name: &str) -> Option<&'a str> {
    let facts = status.split(" why=").next()?;
    let mut words = facts.split_whitespace();
    words.find_map(|w| w.strip_prefix(name)?.strip_prefix('='))
}

fn ran_on(status: &str) -> Result<(String, i64)> {
    let why = status.split_once(" why=").map_or("", |(_, why)| why.trim());
    let outcome = fact(status, "outcome").context(NO_OUTCOME)?;
    let said = if why.is_empty() { outcome } else { why };
    ensure!(outcome == "ran", "{said}");
    let machine = fact(status, "machine").context("the runner named no machine")?;
    ensure!(machine != "local", "the runner used this host");
    Ok((machine.into(), fact(status, "exit").context("no exit code")?.parse()?))
}

pub fn remove(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

pub fn read_json(path: &Path, what: &str) -> Result<Value> {
    let raw = std::fs::read(path).with_context(|| format!("no {what} came back"))?;
    serde_json::from_slice(&raw).with_context(|| format!("the {what} is cut short"))
}

impl Remote<'_> {
    fn bounds(&self) -> Result<Bounds<'_>> {
        Ok(Bounds {
            limit: Some(self.clock.left()?),
            stop: Some(self.stop),
            hold: None,
            keep: None,
        })
    }

    fn sendable(&self) -> Result<()> {
        let c = &self.request;
        let seen = self.worktrees.checkout_within(self.cfg, c.cwd, &self.bounds()?)?;
        ensure!(seen.head.is_none_or(|h| h == c.head), "the worktree left the PR head");
        ensure!(seen.dirty != Some(true), "the worktree has uncommitted changes");
        let sent = format!("{}\n{}", self.cfg.integration, c.body);
        ensure!(
            self.cfg.scrub_outgoing(&sent)? == sent,
            "the PR body holds a private name"
        );
        Ok(())
    }

    fn repeats(&self, judged: &Judged, gates: &[String], tail: &str) -> Result<bool> {
        let failed = &judged.failed;
        (self.note)(&Repeat { failed, gates, tail })
    }

    pub fn run(mut self) -> Result<Finished> {
        self.sendable()?;
        let plan = Plan::read(&self)?;
        let mut here = Vec::new();
        if plan.gates.get(HYGIENE).is_some_and(|planned| planned.runs) {
            let (cwd, gate) = (self.request.cwd, one_gate(self.request.command, HYGIENE));
            let env = self.cfg.lane_env()?;
            self.worktrees.confirm_base(self.cfg, cwd, &self.bounds()?)?;
            let (ok, tail) = self
                .worktrees
                .run_checks_limited(cwd, &gate, &env, None, &self.bounds()?)?;
            if !ok {
                let tail = format!("{tail}\n{HYGIENE} failed on this host, nothing was sent");
                return Ok(Finished::Red(tail, vec![HYGIENE.into()].into(), None));
            }
            here.push(HYGIENE.to_string());
        }
        self.worktrees
            .confirm_base(self.cfg, self.request.cwd, &self.bounds()?)?;
        let dir = self.outgoing()?;
        let at = dir.canonicalize()?;
        let (mut judged, mut machine, mut tail) = self.once(&plan, &[], &at)?;
        for _ in 0..self.cfg.ci_flaky_retries {
            if judged.failed.is_empty() {
                break;
            }
            let gates = judged.repeat(&plan).unwrap_or_default();
            if !self.repeats(&judged, &gates, &tail)? {
                break;
            }
            self.clock = Clock::start(self.limit);
            let (next, on, said) = self.once(&plan, &gates, &at)?;
            tail = said;
            if gates.is_empty() {
                (judged, machine) = (next, on);
            } else {
                judged = judged.then(next);
                if !machine.split(", ").any(|m| m == on) {
                    machine = format!("{machine}, {on}");
                }
            }
        }
        let red = !judged.failed.is_empty();
        let left = judged.elsewhere.into_iter().chain(judged.after);
        let pass = RemotePass {
            runner: self.runner.name,
            machine: self.cfg.scrub(&machine),
            head: self.request.head.into(),
            base: self.cfg.integration.clone(),
            body_digest: crate::check_runner::digest(self.request.body),
            passed: judged.passed,
            here,
            left: if red { Vec::new() } else { left.collect() },
        };
        Ok(if red {
            Finished::Red(tail, Failed::new(judged.failed, judged.tests), Some(pass))
        } else {
            Finished::Passed(pass, tail, self.clock)
        })
    }

    fn recorded(&self, call: impl FnOnce(&mut Command)) -> Result<Output> {
        let (stdin, script) = crate::heavy::commands::leased_shell(&format!("{RECORD}exec \"$@\""), self.slot)?;
        let running = Running::begin(self.request.cwd)?;
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script, "drover-check"]);
        call(&mut cmd);
        cmd.envs(running.envs());
        let out = process::run_until(&mut cmd, self.clock.left()?, stdin, self.stop)?;
        running.started(&out)?;
        Ok(out)
    }

    fn once(&self, plan: &Plan, gates: &[String], dir: &Path) -> Result<(Judged, String, String)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let c = &self.request;
        let [report, receipt, status, names] = [REPORT, RECEIPT, STATUS, failed::NAMES].map(|f| dir.join(f));
        std::fs::create_dir_all(dir.join(crate::needs::GATE_DIR))?;
        for stale in [&report, &receipt, &status, &names] {
            remove(stale)?;
        }
        let run = format!(
            "{}-{}-{}",
            std::process::id(),
            crate::db::Store::now_ts(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let out = self.recorded(|cmd| {
            cmd.arg(self.runner.settings.bin()).arg("run");
            if self.runner.name.is_named() {
                cmd.envs(&self.cfg.env).args(["--repo", c.repo]);
            } else {
                let tag = self.runner.settings.tag.unwrap_or_default().as_str();
                cmd.args(["--tag", tag, "--shared"]);
            }
            cmd.arg("--status")
                .arg(&status)
                .arg("--dir")
                .arg(dir)
                .args(["--env", BODY_ENV])
                .args(failed::outs(self.cfg))
                .arg("--")
                .args(["sh", "-c", SCRIPT, "drover-check", c.head, &self.cfg.integration, &run])
                .arg(needs::gatekeeper_check_cmd())
                .args(gates)
                .env(BODY_ENV, c.body)
                .env_remove(PRIVATE_NAMES_ENV)
                .current_dir(dir);
        })?;
        let said = std::fs::read_to_string(&status).context(NO_OUTCOME)?;
        let (machine, exit) = ran_on(&said)?;
        let proof = read_json(&receipt, "receipt")?;
        ensure!(
            proof == json!({"run": run, "head": c.head, "exit": exit}),
            "{machine} did not check commit {}",
            c.head
        );
        let report = read_json(&report, "Gatekeeper report")?;
        let mut judged = if gates.is_empty() {
            plan.judge(&report, exit)?.without_hygiene()
        } else {
            repeat::judge_each(plan, gates, &report, exit)?
        };
        let names = std::fs::read(&names).unwrap_or_default();
        judged.tests = failed::sent_back(self.cfg, &report, &String::from_utf8_lossy(&names));
        judged.tests.retain(|gate, _| judged.failed.contains(gate));
        let tail = crate::worktree::output_tail(&out);
        let tail = tail.replace(&*dir.to_string_lossy(), &c.cwd.to_string_lossy());
        Ok((judged, machine, tail))
    }
}

/// The pass with the private names of `cfg` taken out of its machine id, which the adapter chose.
pub fn scrubbed(pass: RemotePass, cfg: &RepoConfig) -> RemotePass {
    RemotePass {
        machine: cfg.scrub(&pass.machine),
        ..pass
    }
}

pub fn where_ran(pass: &RemotePass) -> String {
    let here: Vec<_> = pass.here.iter().chain(&pass.left).map(String::as_str).collect();
    format!(
        "gates passed on {} ({}): {}; gates run on this host: {} (a remote {HYGIENE} failure does not count)",
        pass.machine,
        pass.runner.as_str(),
        pass.passed.join(", "),
        if here.is_empty() {
            "none".into()
        } else {
            here.join(", ")
        }
    )
}

pub struct ReadingLab {
    pub lab: Box<dyn Lab>,
    pub must_measure: bool,
}

impl ReadingLab {
    pub fn as_lab(&mut self) -> &mut (dyn Lab + 'static) {
        self
    }
}

impl Lab for ReadingLab {
    fn base_sha(&mut self) -> Result<String> {
        self.lab.base_sha()
    }
    fn host(&self) -> String {
        self.lab.host()
    }
    fn mask(&self, text: &str) -> String {
        self.lab.mask(text)
    }
    fn resolve(&mut self, job: &str) -> Result<Resolved> {
        self.lab.resolve(job)
    }
    fn changed_files(&mut self) -> Result<Vec<String>> {
        self.lab.changed_files()
    }
    fn ab(&mut self, _metric: &Metric) -> Result<(Vec<f64>, Vec<f64>)> {
        self.must_measure = true;
        bail!("measured by the local check worker")
    }
    fn names(&mut self, metric: &Metric) -> Result<Option<Names>> {
        self.lab.names(metric)
    }
    fn law_list_change(&mut self) -> Result<Option<LawListChange>> {
        self.lab.law_list_change()
    }
}
