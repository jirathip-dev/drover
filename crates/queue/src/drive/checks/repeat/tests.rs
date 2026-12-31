use super::Rounds;
use crate::check_runner::Runner;
use crate::config::runners::{RunnerConfig, RunnerName};
use crate::config::RepoConfig;
use crate::db::{ExpectedPrState, Store, StoreAccess};
use crate::drive::checks::{Check, Ran, Watch};
use crate::drive::remote::{Finished, Remote, Repeat, Request};
use crate::drive::DriveReport;
use crate::host::fake::FakeHost;
use crate::model::{CheckState, IssueStage, RemotePass};
use crate::needs::{self, Need};
use crate::process::{is_timeout, Clock};
use crate::scratch::ScratchDir;
use crate::test_support::sample_entry;
use crate::worktree::manager::{GitWorktreeManager, WorktreeManager};
use crate::worktree::{BaseMissing, Bounds};
use anyhow::{bail, ensure, Context, Result};
use drover_checks::test_support::git;
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

mod chained;
mod handoff;
mod host_error;
mod planning;
mod private;
mod waiting;

const GATEKEEPER: &str = r#"#!/bin/sh
ctl=CTL sharded='' rows='' more='' sep='' first='' late=''
[ ! -f "$ctl/sharded" ] || sharded=$(cat "$ctl/sharded")
jobs() {
  total=1
  [ -z "$sharded" ] || total=2
  printf '{"version":"1.15.0","jobs":[{"leg":"all","shard":"1/%s","gates":[%s]}' "$total" "$rows"
  [ "$total" = 1 ] || printf ',{"leg":"all","shard":"2/2","gates":[%s]}' "$more"
  [ ! -f "$ctl/chained" ] || printf ',{"leg":"first","shard":"1/1","after":null,"gates":[%s]}' "$first"
  [ ! -f "$ctl/chained" ] || printf ',{"leg":"late","shard":"1/1","after":"first","gates":[%s]}' "$late"
  printf ']}'
}
put() {
  [ ! -f "$ctl/chained" ] || case "$gate" in rust/test) first=$1; return ;; swift/test) late=$1; return ;; esac
  rows="$rows$sep$1" sep=,
}
if [ "$1" = list ]; then
  echo list >>"$ctl/lists"
  [ ! -p "$ctl/block" ] || read -r _ <"$ctl/block"
  [ ! -f "$ctl/broken" ] || . "$ctl/broken"
  for gate in core/hygiene core/pin rust/test swift/test; do
    put "{\"gate\":{\"id\":\"$gate\"},\"decision\":\"run\"}"
  done
  [ -z "$sharded" ] || more="{\"gate\":{\"id\":\"$sharded\"},\"decision\":\"run\"}"
  jobs
  exit 0
fi
only='' last='' code=0
mkdir -p target/gatekeeper
row() {
  name=$(echo "$gate" | tr / -)
  [ ! -f "$ctl/$name.says" ] || tee "target/gatekeeper/$name.log" <"$ctl/$name.says"
  case "$1" in
    pass) seen='{"passed":{"slow":false}}' ;;
    red) seen='{"failed":{"exit":1}}' code=1; echo "$gate is red" ;;
    after) seen='{"skipped":"after-failed"}' ;;
    mac) seen='{"failed":{"cannot-run-here":"macos"}}' code=1 ;;
    liar) seen='{"passed":{"slow":false}}' code=1 ;;
    both) seen='{"passed":{"slow":false},"skipped":"after-failed"}' ;;
    fake) seen='{"passed":false}' ;;
    cut) code=1; return 1 ;;
    lost) return 1 ;;
    full) echo "gatekeeper: $gate.log: No space left on device (os error 28)" >&2; exit 2 ;;
  esac
  seen="{\"id\":\"$gate\",\"outcome\":$seen,\"log\":\"target/gatekeeper/$name.log\"}"
}
for word in "$@"; do
  [ "$last" != --gate ] || only=$word
  last=$word
done
echo "${MACHINE:-here} ${only:-all}" >>"$ctl/log"
[ ! -f "$ctl/waits" ] || { : >"$DROVER_CHECK_WAITING"; sleep "$(cat "$ctl/waits")"; rm "$DROVER_CHECK_WAITING"; }
for gate in core/hygiene core/pin rust/test swift/test; do
  [ -z "$only" ] || [ "$only" = "$gate" ] || continue
  plan=$ctl/$(basename "$(dirname "$gate")")-$(basename "$gate") says=pass
  if [ -s "$plan" ]; then
    says=$(head -n 1 "$plan")
    tail -n +2 "$plan" >"$plan.next" && mv "$plan.next" "$plan"
  fi
  [ -z "${MACHINE:-}" ] || [ "$gate" != core/hygiene ] || says=red
  ! row "${says%+*}" || put "$seen"
  [ "$gate" != "$sharded" ] || ! row "${says#*+}" || more=$seen
done
[ -z "$only" ] || [ "$only" = "$sharded" ] || sharded=''
jobs >target/gatekeeper/report.json
exit "$code"
"#;

const RUNNERS: &str = r#"#!/bin/sh
while [ "$1" != -- ]; do
  case "$1" in --status) status=$2 ;; --dir) dir=$2 ;; --out) outs="${outs:-} $2 " ;; esac
  shift
done
shift
cd "$dir" || exit 1
MACHINE=boat "$@"
code=$?
for f in target/gatekeeper/*; do
  case "$outs" in *" $f "*) ;; *) rm -rf "$f" ;; esac
done
echo "outcome=ran machine=boat exit=$code" >"$status"
exit "$code"
"#;

pub(in crate::drive) struct Rig {
    dir: ScratchDir,
    pub store: Store,
    pub cfg: RepoConfig,
    pub cwd: PathBuf,
    pub head: String,
    pub trees: GitWorktreeManager,
    host: FakeHost,
    remote_pass: RefCell<Option<RemotePass>>,
}

fn script(path: &Path, body: &str) -> Result<()> {
    std::fs::write(path, body)?;
    Ok(std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?)
}

impl Rig {
    pub(in crate::drive) fn new(gates: &[(&str, &str)]) -> Result<Self> {
        let dir = ScratchDir::new("repeat")?;
        let cwd = dir.join("wt");
        std::fs::create_dir_all(cwd.join(needs::path(Need::GatekeeperRun)).with_file_name(""))?;
        for (gate, says) in gates {
            std::fs::write(dir.join(gate.replace('/', "-")), says.replace(' ', "\n") + "\n")?;
        }
        let at = dir.display().to_string();
        script(&dir.join("runners"), RUNNERS)?;
        script(
            &cwd.join(needs::path(Need::GatekeeperRun)),
            &GATEKEEPER.replace("CTL", &at),
        )?;
        std::fs::write(
            cwd.join(needs::path(Need::GatekeeperConfig)),
            "[pin]\nversion = \"1.15.0\"\n",
        )?;
        std::fs::write(cwd.join(".gitignore"), "target/\n")?;
        git(&cwd, &["init", "-q", "-b", "staging"])?;
        git(&cwd, &["add", "."])?;
        git(&cwd, &["commit", "-qm", "init"])?;
        git(&cwd, &["update-ref", "refs/remotes/origin/staging", "staging"])?;
        git(&cwd, &["checkout", "-qb", "drover/issue-1"])?;
        git(&cwd, &["commit", "-qm", "change", "--allow-empty"])?;
        Ok(Self {
            store: Store::open(&dir.join("state.db"))?,
            cfg: RepoConfig {
                ci_flaky_retries: 1,
                ..RepoConfig::default()
            },
            head: git(&cwd, &["rev-parse", "HEAD"])?.trim().to_string(),
            trees: GitWorktreeManager {
                work_dir: dir.to_path_buf(),
            },
            host: FakeHost::new(),
            remote_pass: RefCell::default(),
            cwd,
            dir,
        })
    }

    pub(in crate::drive) fn block_the_plan(&self) -> Result<PathBuf> {
        let made = Command::new("mkfifo").arg(self.dir.join("block")).status()?;
        ensure!(made.success(), "mkfifo");
        Ok(self.dir.join("lists"))
    }

    pub(in crate::drive) fn break_the_plan(&self, how: &str) -> Result<()> {
        Ok(std::fs::write(self.dir.join("broken"), how)?)
    }

    pub(in crate::drive) fn logs(&self, gate: &str, log: &str) -> Result<()> {
        let says = format!("{}.says", gate.replace('/', "-"));
        Ok(std::fs::write(self.dir.join(says), log)?)
    }

    fn shard(&self, gate: &str) -> Result<()> {
        Ok(std::fs::write(self.dir.join("sharded"), gate)?)
    }

    fn install(&mut self) -> Result<String> {
        let bin = self.dir.join("bin");
        std::fs::create_dir(&bin)?;
        std::fs::rename(self.cwd.join(needs::path(Need::GatekeeperRun)), bin.join("gatekeeper"))?;
        git(&self.cwd, &["commit", "-qam", "use the installed one"])?;
        self.head = git(&self.cwd, &["rev-parse", "HEAD"])?.trim().to_string();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH")?);
        self.cfg.env.insert("PATH".into(), path);
        Ok(format!("GATEKEEPER_HEAD='{}' gatekeeper check", self.head))
    }

    fn runner(&self, name: RunnerName) -> Runner {
        let settings = RunnerConfig {
            bin: Some(self.dir.join("runners")),
            timeout_secs: Some(600),
            ..RunnerConfig::default()
        };
        Runner { name, settings }
    }

    pub(in crate::drive) fn command(&self) -> String {
        format!("GATEKEEPER_HEAD='{}' {}", self.head, needs::gatekeeper_check_cmd())
    }

    pub(in crate::drive) fn check(&self, name: RunnerName, command: String) -> Result<CheckState> {
        self.verdict(name, command)?.map_err(anyhow::Error::msg)
    }

    fn verdict(&self, name: RunnerName, command: String) -> Result<Result<CheckState, String>> {
        let store = StoreAccess::Direct(&self.store);
        let mut entry = sample_entry(1, IssueStage::Checking);
        entry.pr_number = Some(10);
        entry.workflow.remote_pass = self.remote_pass.borrow().clone();
        self.store.queue_upsert(&entry)?;
        let expected = ExpectedPrState::from_entry(&entry);
        let mut check = Check {
            entry,
            pr: 10,
            head: self.head.clone(),
            branch: "drover/issue-1".into(),
            cwd: self.cwd.clone(),
            body: "Fixes #1".into(),
            refused: Vec::new(),
            command,
            overflow: false,
            retry: false,
            runner: self.runner(name),
            kept: crate::drive::checks::note::Kept::default(),
        };
        check.reserve(store, &expected)?;
        let watch = Watch {
            slot: None,
            stop: &|| false,
            outdated: None,
        };
        let expected = ExpectedPrState::from_entry(&check.entry);
        let result = match check.run(&self.cfg, store, &self.trees, "test", Duration::ZERO, &watch)? {
            Ran::Done(result) => *result,
            Ran::Held(held) => {
                let mut entry = check.entry.clone();
                let (_, why) = check.hold(held, &mut entry);
                self.remote_pass.replace(entry.workflow.remote_pass);
                return Ok(Err(why.to_string()));
            }
            Ran::NoCapacity(why) => bail!("no capacity: {why}"),
        };
        let (mut opened, mut report) = (Vec::new(), DriveReport::default());
        check.publish(
            result,
            &self.cfg,
            store,
            &self.host,
            &expected,
            "test",
            &mut opened,
            &mut report,
        )?;
        let state = self.host.with_state(|s| s.checks.get(&self.head).copied())?;
        state.context("no status on the head").map(Ok)
    }

    pub(in crate::drive) fn log(&self) -> Result<Vec<String>> {
        let log = std::fs::read_to_string(self.dir.join("log"))?;
        Ok(log.lines().map(String::from).collect())
    }

    fn lists(&self) -> Result<usize> {
        let seen = std::fs::read_to_string(self.dir.join("lists"))?;
        Ok(seen.lines().count())
    }

    pub(in crate::drive) fn events(&self, kind: &str) -> Result<Vec<Value>> {
        let mut found = self.store.recent_events(Some("demo"), 100)?;
        found.retain(|e| e.kind == kind);
        Ok(found.into_iter().map(|e| e.data).collect())
    }
}

#[test]
fn issue_440_a_repeat_runs_only_the_failed_gate_and_its_pass_counts_for_the_head() -> Result<()> {
    for (name, log) in [
        (RunnerName::Local, &["here all", "here rust/test"][..]),
        (
            RunnerName::Runners,
            &["here core/hygiene", "boat all", "boat rust/test"][..],
        ),
    ] {
        let rig = Rig::new(&[("rust/test", "red pass")])?;
        assert_eq!(rig.check(name, rig.command())?, CheckState::Pass);
        assert_eq!(rig.log()?, log);
        let repeats = rig.events("checks-repeat")?;
        let [repeat] = &repeats[..] else { bail!("{repeats:?}") };
        assert_eq!(repeat["failed_gates"], json!(["rust/test"]));
        assert_eq!(
            (&repeat["head_sha"], &repeat["whole"]),
            (&json!(rig.head), &json!(false))
        );
        assert!(repeat["tail"].as_str().is_some_and(|t| t.contains("rust/test is red")));
        let passed = rig.events("checks-pass")?;
        assert_eq!(passed.len(), 1);
        if name == RunnerName::Runners {
            assert_eq!(
                passed[0]["gates"]["remote"],
                json!(["core/pin", "rust/test", "swift/test"])
            );
        }
    }
    Ok(())
}

fn repeats_a_sharded_gate_once(name: RunnerName, says: &str, want: CheckState) -> Result<()> {
    let rig = Rig::new(&[("rust/test", says)])?;
    rig.shard("rust/test")?;
    assert_eq!(rig.check(name, rig.command())?, want, "{says}");
    let runs = rig.log()?.iter().filter(|l| l.ends_with(" rust/test")).count();
    assert_eq!(runs, 1, "{says}");
    assert_eq!(rig.events("checks-repeat")?[0]["failed_gates"], json!(["rust/test"]));
    Ok(())
}

#[test]
fn issue_440_a_sharded_gate_passes_its_local_repeat_with_all_shards() -> Result<()> {
    repeats_a_sharded_gate_once(RunnerName::Local, "red+pass pass+pass", CheckState::Pass)?;
    repeats_a_sharded_gate_once(RunnerName::Local, "red+red pass+pass", CheckState::Pass)
}

#[test]
fn issue_440_a_sharded_gate_passes_its_remote_repeat_with_all_shards() -> Result<()> {
    repeats_a_sharded_gate_once(RunnerName::Runners, "red+pass pass+pass", CheckState::Pass)?;
    repeats_a_sharded_gate_once(RunnerName::Runners, "red+red pass+pass", CheckState::Pass)
}

#[test]
fn issue_440_one_red_shard_fails_a_local_repeat() -> Result<()> {
    repeats_a_sharded_gate_once(RunnerName::Local, "pass+red pass+red", CheckState::Fail)?;
    repeats_a_sharded_gate_once(RunnerName::Local, "pass+red red+pass", CheckState::Fail)
}

#[test]
fn issue_440_one_red_shard_fails_a_remote_repeat() -> Result<()> {
    repeats_a_sharded_gate_once(RunnerName::Runners, "pass+red pass+red", CheckState::Fail)?;
    repeats_a_sharded_gate_once(RunnerName::Runners, "pass+red red+pass", CheckState::Fail)
}

#[test]
fn issue_440_a_gate_without_shards_repeats_alone_beside_a_sharded_one() -> Result<()> {
    for name in [RunnerName::Local, RunnerName::Runners] {
        let rig = Rig::new(&[("core/pin", "red pass")])?;
        rig.shard("rust/test")?;
        assert_eq!(rig.check(name, rig.command())?, CheckState::Pass);
        assert!(rig.log()?.last().is_some_and(|l| l.ends_with(" core/pin")));
        assert_eq!(rig.events("checks-repeat")?[0]["whole"], json!(false));
    }
    Ok(())
}

#[test]
fn issue_440_a_missing_shard_is_no_local_pass_and_allows_no_selective_repeat() -> Result<()> {
    let rig = Rig::new(&[("rust/test", "red+pass pass+lost")])?;
    rig.shard("rust/test")?;
    assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Fail);
    assert_eq!(rig.log()?, ["here all", "here rust/test"]);
    let rig = Rig::new(&[("core/pin", "red pass"), ("rust/test", "pass+lost pass+pass")])?;
    rig.shard("rust/test")?;
    assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Pass);
    assert_eq!(rig.log()?, ["here all", "here all"]);
    Ok(())
}

#[test]
fn issue_440_a_missing_shard_gives_no_remote_verdict() -> Result<()> {
    for (pin, test) in [("pass", "red+pass pass+lost"), ("red", "pass+lost")] {
        let rig = Rig::new(&[("core/pin", pin), ("rust/test", test)])?;
        rig.shard("rust/test")?;
        assert!(
            rig.verdict(RunnerName::Runners, rig.command())?.is_err(),
            "{pin} {test}"
        );
    }
    Ok(())
}

#[test]
fn issue_440_an_installed_gatekeeper_repeats_only_the_failed_gate() -> Result<()> {
    let mut rig = Rig::new(&[("rust/test", "red pass")])?;
    let command = rig.install()?;
    assert!(!rig.cwd.join(needs::path(Need::GatekeeperRun)).exists());
    assert_eq!(rig.check(RunnerName::Local, command)?, CheckState::Pass);
    assert_eq!(rig.log()?, ["here all", "here rust/test"]);
    assert_eq!(rig.events("checks-repeat")?[0]["whole"], json!(false));
    Ok(())
}

#[test]
fn a_gate_that_stays_red_fails_the_check_and_is_the_only_one_named() -> Result<()> {
    for name in [RunnerName::Local, RunnerName::Runners] {
        let mut rig = Rig::new(&[("core/pin", "red pass"), ("rust/test", "red red red")])?;
        rig.cfg.ci_flaky_retries = 2;
        assert_eq!(rig.check(name, rig.command())?, CheckState::Fail);
        let mut log = rig.log()?;
        log.retain(|l| !l.ends_with("hygiene"));
        let gates: Vec<_> = log.iter().filter_map(|l| l.split(' ').nth(1)).collect();
        assert_eq!(gates, ["all", "core/pin", "rust/test", "rust/test"]);
        let failed: Vec<_> = rig.events("checks-repeat")?;
        let failed: Vec<_> = failed.iter().map(|e| &e["failed_gates"]).collect();
        assert_eq!(failed.len(), 2);
        assert!(failed.contains(&&json!(["core/pin", "rust/test"])) && failed.contains(&&json!(["rust/test"])));
        assert_eq!(rig.events("checks-fail")?[0]["failed_gates"], json!(["rust/test"]));
    }
    Ok(())
}

#[test]
fn the_whole_check_runs_again_when_the_report_or_the_command_leaves_doubt() -> Result<()> {
    let plain = Rig::new(&[])?.command();
    for (swift, more) in [("cut pass", ""), ("mac pass", ""), ("pass", " && true")] {
        let rig = Rig::new(&[("rust/test", "red pass"), ("swift/test", swift)])?;
        let command = format!("{}{more}", rig.command());
        assert_ne!(command, plain);
        assert_eq!(rig.check(RunnerName::Local, command)?, CheckState::Pass);
        assert_eq!(rig.log()?, ["here all", "here all"], "{swift}{more}");
        let repeat = &rig.events("checks-repeat")?[0];
        assert_eq!(repeat["whole"], json!(true));
        assert!(repeat["failed_gates"].to_string().contains("rust/test"));
    }
    Ok(())
}

#[test]
fn a_local_repeat_without_a_passing_report_is_no_pass() -> Result<()> {
    for says in ["after", "liar", "cut", "both", "fake"] {
        let rig = Rig::new(&[("rust/test", &format!("red {says}"))])?;
        assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Fail, "{says}");
        assert_eq!(rig.log()?, ["here all", "here rust/test"]);
        let fail = &rig.events("checks-fail")?[0];
        assert_eq!(fail["failed_gates"], json!(["rust/test"]), "{says}");
        let tail = fail["tail"].as_str().context("a tail")?;
        assert!(tail.contains("rust/test does not count as passed"), "{tail}");
    }
    let mut rig = Rig::new(&[("rust/test", "red after pass")])?;
    rig.cfg.ci_flaky_retries = 2;
    assert_eq!(rig.check(RunnerName::Local, rig.command())?, CheckState::Pass);
    assert_eq!(rig.log()?, ["here all", "here rust/test", "here all"]);
    Ok(())
}

#[test]
fn a_remote_repeat_with_a_report_that_disagrees_gives_no_verdict() -> Result<()> {
    for (pin, rust) in [
        ("red liar pass", "red red pass"),
        ("red pass", "red after"),
        ("red pass", "red both"),
        ("red pass", "red fake"),
    ] {
        let mut rig = Rig::new(&[("core/pin", pin), ("rust/test", rust)])?;
        rig.cfg.ci_flaky_retries = 2;
        let verdict = rig.verdict(RunnerName::Runners, rig.command())?;
        assert!(verdict.is_err(), "{pin}, {rust}: {verdict:?}");
        assert_eq!(rig.log()?.iter().filter(|l| *l == "boat rust/test").count(), 1);
    }
    Ok(())
}

#[test]
fn the_gates_are_planned_only_for_a_repeat() -> Result<()> {
    for (retries, says, lists) in [(0, "red", 0), (1, "red red", 1), (1, "pass", 0)] {
        let mut rig = Rig::new(&[("rust/test", says)])?;
        rig.cfg.ci_flaky_retries = retries;
        rig.check(RunnerName::Local, rig.command())?;
        let seen = std::fs::read_to_string(rig.dir.join("lists")).unwrap_or_default();
        assert_eq!(seen.lines().count(), lists, "{retries} {says}");
    }
    Ok(())
}

#[test]
fn planning_a_repeat_ends_with_the_time_limit_of_that_repeat() -> Result<()> {
    let rig = Rig::new(&[("rust/test", "red")])?;
    let planning = rig.block_the_plan()?;
    let (runs, notes) = (Cell::new(0), Cell::new(0));
    let rounds = Rounds {
        cfg: &rig.cfg,
        cwd: &rig.cwd,
        command: &rig.command(),
        limit: Some(Duration::from_secs(1)),
        ready: &|_| Ok(()),
        run: &|command, left| {
            runs.set(runs.get() + u32::from(!command.contains(" list ")));
            rig.trees
                .run_checks_limited(&rig.cwd, command, &rig.cfg.lane_env()?, None, &Bounds::within(left))
        },
        note: &|_| {
            notes.set(notes.get() + 1);
            Ok(true)
        },
    };
    let ended = rounds.go(None, Some(Clock::start(Duration::from_secs(600))), 1);
    assert!(ended.is_err_and(|e| is_timeout(&e)));
    assert_eq!((runs.get(), notes.get()), (1, 0));
    assert!(planning.exists());
    Ok(())
}

#[test]
fn issue_440_a_local_repeat_does_not_share_the_first_time_limit() -> Result<()> {
    let rig = Rig::new(&[])?;
    let (limit, almost_over) = (Duration::from_secs(600), Duration::from_secs(60));
    let seen = RefCell::new(Vec::new());
    let rounds = Rounds {
        cfg: &rig.cfg,
        cwd: &rig.cwd,
        command: "make check",
        limit: Some(limit),
        ready: &|_| Ok(()),
        run: &|_, left| {
            seen.borrow_mut().extend(left.map(|left| left.run));
            Ok((seen.borrow().len() > 1, String::new()))
        },
        note: &|_| Ok(true),
    };
    let ended = rounds.go(None, Some(Clock::start(almost_over)), 1)?;
    let seen = seen.borrow();
    assert!(ended.ok && seen.len() == 2, "{seen:?}");
    assert!(seen[0] <= almost_over && seen[1] > almost_over, "{seen:?}");
    assert!(ended.clock.context("a clock")?.left()?.run > almost_over);
    Ok(())
}

fn too_slow(err: &anyhow::Error) -> bool {
    is_timeout(err) || err.is::<BaseMissing>()
}

fn slow_first_run(secs: u64) -> Result<bool> {
    let rig = Rig::new(&[("rust/test", "red pass")])?;
    let runner = rig.runner(RunnerName::Runners);
    let limit = Duration::from_secs(secs);
    let first = Clock::start(limit);
    let (_open, never) = mpsc::channel::<()>();
    let wait_until_over = |_: &Repeat<'_>| {
        while let Ok(left) = first.left() {
            assert!(never.recv_timeout(left.run).is_err());
        }
        Ok(true)
    };
    let remote = Remote {
        request: Request {
            repo: "demo",
            cwd: &rig.cwd,
            head: &rig.head,
            body: "Fixes #1",
            command: &rig.command(),
        },
        runner: &runner,
        cfg: &rig.cfg,
        worktrees: &rig.trees,
        slot: None,
        stop: &|| false,
        clock: Clock::start(limit),
        limit: Duration::from_secs(600),
        note: &wait_until_over,
    };
    match remote.run() {
        Ok(Finished::Passed(pass, ..)) => {
            assert_eq!(pass.passed, ["core/pin", "rust/test", "swift/test"]);
            Ok(true)
        }
        Ok(Finished::Red(tail, ..)) => bail!("still red: {tail}"),
        Err(err) if too_slow(&err) && !rig.log().is_ok_and(|log| log.iter().any(|l| l == "boat rust/test")) => {
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

#[test]
fn issue_440_a_slow_first_run_does_not_make_a_remote_repeat_time_out() -> Result<()> {
    for secs in [2, 10, 50] {
        if slow_first_run(secs)? {
            return Ok(());
        }
    }
    bail!("the first run never finished within its limit")
}
