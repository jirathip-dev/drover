use crate::check_runner::Runner;
use crate::config::{RepoConfig, PRIVATE_NAMES_ENV};
use crate::model::RemotePass;
use crate::needs::{self, Need};
use crate::process::{self, Clock};
use crate::ratchet::check::Lab;
use crate::ratchet::invariants::LawListChange;
use crate::ratchet::measure::NetworkAb;
use crate::ratchet::recipe::{Metric, Network, Resolved};
use crate::worktree::{manager::WorktreeManager, Bounds};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

mod outgoing;
#[cfg(test)]
mod tests;

pub const REPORT: &str = "target/gatekeeper/report.json";
const RECEIPT: &str = "target/gatekeeper/drover-run.json";
const STATUS: &str = "target/gatekeeper/drover-runner.status";
const BODY_ENV: &str = "DROVER_PR_BODY";
const HYGIENE: &str = "core/hygiene";

const SCRIPT: &str = r#"set -u
head=$1 base=$2 run=$3 gate=$4 out=target/gatekeeper
mkdir -p "$out" && rm -f "$out/report.json" "$out/drover-run.json" || exit 1
if [ "$(git rev-parse HEAD)" != "$head" ] || ! git diff --quiet HEAD --; then
  echo "drover: this machine does not hold commit $head" >&2
  exit 1
fi
printf %s "$DROVER_PR_BODY" >"$out/pr-body.md" || exit 1
unset DROVER_PR_BODY
code=0
GATEKEEPER_HEAD=$head $gate --base "origin/$base" --pr-body "$out/pr-body.md" || code=$?
printf '{"run":"%s","head":"%s","exit":%s}\n' "$run" "$(git rev-parse HEAD)" "$code" >"$out/drover-run.json"
exit "$code"
"#;

pub enum Finished {
    Red(String, Vec<String>, Option<RemotePass>),
    Passed(RemotePass, String),
}

pub struct Request<'a> {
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
}

#[derive(Debug, PartialEq, Eq)]
struct Plan {
    version: String,
    gates: BTreeMap<String, bool>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Judged {
    failed: Vec<String>,
    passed: Vec<String>,
    left: Vec<String>,
}

impl Plan {
    fn read(cwd: &Path, limit: Duration, stop: &dyn Fn() -> bool) -> Result<Self> {
        let config = std::fs::read_to_string(cwd.join(needs::path(Need::GatekeeperConfig)))?;
        let version = toml::from_str::<toml::Value>(&config)?
            .get("pin")
            .and_then(|pin| pin.get("version")?.as_str().map(String::from))
            .context("the repo pins no Gatekeeper release")?;
        let mut list = Command::new(cwd.join(needs::path(Need::GatekeeperRun)));
        list.args(["list", "--json"]).current_dir(cwd);
        let out = process::run_until(&mut list, limit, Stdio::null(), stop)?;
        ensure!(out.status.success(), "`gatekeeper list` failed");
        Self::parse(version, &serde_json::from_slice(&out.stdout)?)
    }

    fn parse(version: String, list: &Value) -> Result<Self> {
        let mut gates = BTreeMap::new();
        for row in rows(list)? {
            let id = row
                .pointer("/gate/id")
                .and_then(Value::as_str)
                .context("unnamed gate")?;
            ensure!(is_gate_id(id), "unexpected gate name");
            gates.insert(id.to_string(), row.get("decision") == Some(&json!("run")));
        }
        ensure!(!gates.is_empty(), "Gatekeeper plans no gate");
        Ok(Self { version, gates })
    }

    fn judge(&self, report: &Value, exit: i64) -> Result<Judged> {
        ensure!(
            report.get("version").and_then(Value::as_str) == Some(self.version.as_str()),
            "the report is not from Gatekeeper {}",
            self.version
        );
        let mut judged = Judged::default();
        let mut failed = false;
        let mut missing = self.gates.clone();
        for row in rows(report)? {
            let id = row
                .get("id")
                .and_then(Value::as_str)
                .context("unnamed gate in the report")?;
            ensure!(self.gates.contains_key(id), "the report has an unplanned gate");
            missing.remove(id);
            let outcome = row.get("outcome").context("a gate without an outcome")?;
            let seen = Seen::of(outcome).with_context(|| format!("{id} has no usable outcome"))?;
            failed |= matches!(seen, Seen::Red | Seen::WrongHost);
            match seen {
                _ if id == HYGIENE => {}
                Seen::Red => judged.failed.push(id.into()),
                Seen::Passed => judged.passed.push(id.into()),
                Seen::WrongHost | Seen::After => judged.left.push(id.into()),
                Seen::NotRun => {}
            }
        }
        ensure!(missing.is_empty(), "partial report: {} gate(s) missing", missing.len());
        ensure!(failed == (exit != 0), "the report and exit code {exit} disagree");
        Ok(judged)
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

enum Seen {
    Passed,
    Red,
    WrongHost,
    After,
    NotRun,
}

impl Seen {
    fn of(outcome: &Value) -> Result<Self> {
        if outcome == "over-budget" {
            return Ok(Self::Red);
        }
        let (kind, detail) = outcome
            .as_object()
            .and_then(|o| o.iter().next())
            .context("unknown outcome")?;
        Ok(match kind.as_str() {
            "passed" | "cached" => Self::Passed,
            "skipped" if detail == "after-failed" => Self::After,
            "off" | "skipped" => Self::NotRun,
            "failed" if detail.get("cannot-run-here").is_some() => Self::WrongHost,
            "failed" if detail.get("missing-tool").is_some() => bail!("the machine lacks its tool"),
            "failed" => Self::Red,
            _ => bail!("unknown outcome"),
        })
    }
}

fn ran_on(status: &str) -> Result<(String, i64)> {
    let (facts, why) = status.split_once(" why=").unwrap_or((status, ""));
    let fact = |name: &str| {
        facts
            .split_whitespace()
            .find_map(|w| w.strip_prefix(name)?.strip_prefix('='))
    };
    let outcome = fact("outcome").context("`runners` left no outcome")?;
    let said = if why.trim().is_empty() { outcome } else { why.trim() };
    ensure!(outcome == "ran", "{said}");
    let machine = fact("machine").context("`runners` named no machine")?;
    ensure!(machine != "local", "`runners` used this host");
    Ok((machine.into(), fact("exit").context("no exit code")?.parse()?))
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
        })
    }

    fn sendable(&self) -> Result<()> {
        let c = &self.request;
        let seen = self.worktrees.checkout_within(self.cfg, c.cwd, &self.bounds()?)?;
        ensure!(seen.head.is_none_or(|h| h == c.head), "the worktree left the PR head");
        ensure!(seen.dirty != Some(true), "the worktree has uncommitted changes");
        let sent = format!("{}\n{}", self.cfg.integration, c.body);
        ensure!(self.cfg.scrub(&sent) == sent, "the PR body holds a private name");
        Ok(())
    }

    pub fn run(&self) -> Result<Finished> {
        self.sendable()?;
        let plan = Plan::read(self.request.cwd, self.clock.left()?, self.stop)?;
        let mut here = Vec::new();
        if plan.gates.get(HYGIENE) == Some(&true) {
            let (cwd, gate) = (self.request.cwd, one_gate(self.request.command, HYGIENE));
            let env = self.cfg.lane_env();
            let (ok, tail) = self
                .worktrees
                .run_checks_limited(cwd, &gate, &env, None, &self.bounds()?)?;
            if !ok {
                let tail = format!("{tail}\n{HYGIENE} failed on this host, nothing was sent");
                return Ok(Finished::Red(tail, vec![HYGIENE.into()], None));
            }
            here.push(HYGIENE.to_string());
        }
        let dir = self.outgoing()?;
        let mut retries = self.cfg.ci_flaky_retries;
        loop {
            let (judged, machine, tail) = self.once(&plan, &dir.canonicalize()?)?;
            let red = !judged.failed.is_empty();
            if red && retries > 0 {
                retries = retries.saturating_sub(1);
                continue;
            }
            let pass = RemotePass {
                runner: self.runner.name,
                machine,
                head: self.request.head.into(),
                base: self.cfg.integration.clone(),
                body_digest: crate::check_runner::digest(self.request.body),
                passed: judged.passed,
                here,
                left: if red { Vec::new() } else { judged.left },
            };
            return Ok(if red {
                Finished::Red(tail, judged.failed, Some(pass))
            } else {
                Finished::Passed(pass, tail)
            });
        }
    }

    fn once(&self, plan: &Plan, dir: &Path) -> Result<(Judged, String, String)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let c = &self.request;
        let [report, receipt, status] = [REPORT, RECEIPT, STATUS].map(|f| dir.join(f));
        std::fs::create_dir_all(dir.join(crate::needs::GATE_DIR))?;
        for stale in [&report, &receipt, &status] {
            remove(stale)?;
        }
        let run = format!(
            "{}-{}-{}",
            std::process::id(),
            crate::db::Store::now_ts(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let (stdin, script) = crate::heavy::commands::leased_shell("exec \"$@\"", self.slot)?;
        let tag = self.runner.settings.tag.unwrap_or_default().as_str();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script, "drover-check"])
            .arg(self.runner.settings.bin())
            .args(["run", "--tag", tag, "--shared", "--status"])
            .arg(&status)
            .arg("--dir")
            .arg(dir)
            .args(["--env", BODY_ENV, "--out", REPORT, "--out", RECEIPT, "--"])
            .args(["sh", "-c", SCRIPT, "drover-check", c.head, &self.cfg.integration, &run])
            .arg(needs::gatekeeper_check_cmd())
            .env(BODY_ENV, c.body)
            .env_remove(PRIVATE_NAMES_ENV)
            .current_dir(dir);
        let out = process::run_until(&mut cmd, self.clock.left()?, stdin, self.stop)?;
        let said = std::fs::read_to_string(&status).context("`runners` left no outcome")?;
        let (machine, exit) = ran_on(&said)?;
        let proof = read_json(&receipt, "receipt")?;
        ensure!(
            proof == json!({"run": run, "head": c.head, "exit": exit}),
            "{machine} did not check commit {}",
            c.head
        );
        let judged = plan.judge(&read_json(&report, "Gatekeeper report")?, exit)?;
        let tail = crate::worktree::output_tail(&out);
        let tail = tail.replace(&*dir.to_string_lossy(), &c.cwd.to_string_lossy());
        Ok((judged, machine, tail))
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
    fn ab_network(&mut self, _job: &str, _net: &Network) -> Result<NetworkAb> {
        self.must_measure = true;
        bail!("measured by the local check worker")
    }
    fn law_list_change(&mut self) -> Result<Option<LawListChange>> {
        self.lab.law_list_change()
    }
}
