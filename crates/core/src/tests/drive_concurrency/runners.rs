use super::{set_pr_head, sh_git, temp_dir, test_repo_cfg};
use crate::config::runners::{RunnerConfig, RunnerName};
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::drive::{GitWorktreeManager, WorktreeManager};
use crate::host::{fake::FakeHost, RepoHost};
use crate::model::{CheckState, EventRecord, IssueStage, QueueEntry};
use crate::ratchet::check::Lab;
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use crate::tests::finish;
use crate::worktree::{Bounds, Checkout};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
mod outdated;

const NAME: &str = "quillmoor";

const GATEKEEPER: &str = r#"#!/bin/sh
ctl=CTL
if [ "$1" = list ]; then
  echo '{"jobs":[{"leg":"all","shard":"1/1","gates":[{"gate":{"id":"core/hygiene"},"decision":"run"},{"gate":{"id":"core/pin"},"decision":"run"},{"gate":{"id":"swift/test"},"decision":"run"},{"gate":{"id":"rust/deep"},"decision":{"skip":"nightly"}}]}]}'
  [ ! -p "$ctl/list" ] || read -r _ <"$ctl/list"; exit 0
fi
{ cat target/gatekeeper/pr-body.md; echo; } >>"$ctl/bodies"
if [ -z "${ON_MACHINE:-}" ]; then
  echo "here $*" >>"$ctl/log"
  [ -n "${DROVER_PRIVATE_NAMES:-}" ] || exit 9
  case "$*" in
    *core/pr-body*)
      code=0 seen='{"passed":{}}'
      grep -q "For humans" target/gatekeeper/pr-body.early.md || code=1 seen='{"failed":{"exit":1}}'
      printf '{"jobs":[{"gates":[{"id":"core/pr-body","outcome":%s}]}]}' "$seen" >target/gatekeeper/report.json; exit $code ;;
    *core/hygiene*) [ ! -p "$ctl/hygiene" ] || read -r _ <"$ctl/hygiene"; [ ! -f "$ctl/hygiene-red" ] ;;
    *swift/test*) echo '{"version":"1.15.0","jobs":[{"leg":"all","shard":"1/1","gates":[{"id":"swift/test","outcome":{"passed":{"slow":false}}}]}]}' >target/gatekeeper/report.json ;;
    *) [ ! -f "$ctl/here-red" ] || exit 1; [ ! -p "$ctl/here" ] || read -r _ <"$ctl/here" ;;
  esac
  exit $?
fi
echo "remote head=$GATEKEEPER_HEAD names=${DROVER_PRIVATE_NAMES:-none} body=$(cat target/gatekeeper/pr-body.md) $*" >>"$ctl/log"
mode=$(cat "$ctl/mode") version=1.15.0 pin='{"passed":{"slow":false}}' swift=$pin code=1
case "$mode" in
  red) pin='{"failed":{"exit":1}}' ;;
  tool) pin='{"failed":{"missing-tool":"jscpd"}}' ;;
  mac) swift='{"failed":{"cannot-run-here":"macos"}}' ;;
  version) version=1.14.0 ;;
  liar) code=0 ;;
  fades) [ ! -f "$ctl/faded" ] || exit 1; touch "$ctl/faded"; pin='{"failed":{"exit":1}}' ;;
esac
rest=',{"id":"swift/test","outcome":'$swift'},{"id":"rust/deep","outcome":{"skipped":"nightly"}}'
[ "$mode" != partial ] || rest=
[ "$mode" != missing ] || exit 1
printf '{"version":"%s","jobs":[{"leg":"all","shard":"1/1","gates":[{"id":"core/hygiene","outcome":{"failed":{"exit":1}}},{"id":"core/pin","outcome":%s}%s]}]}' \
  "$version" "$pin" "$rest" >target/gatekeeper/report.json
[ "$mode" != torn ] || printf '{"version":' >target/gatekeeper/report.json
exit "$code"
"#;

const RUNNERS: &str = r#"#!/bin/sh
ctl=CTL
mode=$(cat "$ctl/mode")
[ -e /dev/fd/8 ] && slot=held || slot=lost
echo "runners slot=$slot names=${DROVER_PRIVATE_NAMES:-none} $1 $2 $3 $4" >>"$ctl/log"
while [ "$1" != -- ]; do
  case "$1" in --status) status=$2 ;; --dir) dir=$2 ;; esac
  shift
done
shift
gate="$ctl/machine-wt-$(ls "$dir" | sed -n 's/^change-//p')"
[ ! -p "$gate" ] || read -r _ <"$gate"
case "$mode" in
  unavailable) echo "outcome=not-run exit=75 why=no VM created: over usd_month" >"$status"; exit 75 ;;
  lost) echo "outcome=lost exit=76 machine=boat why=no result from boat" >"$status"; exit 76 ;;
  local) echo "outcome=ran machine=local exit=0 why=no machine" >"$status"; exit 0 ;;
esac
box=$(mktemp -d "$ctl/box.XXXXXX")
key=$(basename "$box")
git -C "$dir" push -q --no-verify --prune "$ctl/store.git" \
  "+$(git -C "$dir" rev-parse HEAD):refs/runners/$key" "+refs/remotes/origin/*:refs/origin/$key/*" || exit 1
git init -q "$box/src" && cd "$box/src" || exit 1
git fetch -q "$ctl/store.git" "refs/runners/$key" && git checkout -q --detach FETCH_HEAD
[ "$mode" != wrong ] || git checkout -q --detach HEAD~1
ON_MACHINE=1 "$@"
code=$?
for f in report.json drover-run.json; do
  [ ! -f "target/gatekeeper/$f" ] || cp "target/gatekeeper/$f" "$dir/target/gatekeeper/$f"
done
echo "outcome=ran machine=boat exit=$code" >"$status"
exit "$code"
"#;

#[derive(Clone, Copy, PartialEq)]
enum Measure {
    Nothing,
    Fake,
    Hangs,
}

struct Trees {
    git: GitWorktreeManager,
    measure: Measure,
    limits: Arc<Mutex<Vec<Duration>>>,
}

impl WorktreeManager for Trees {
    fn prepare(&self, _: &str, _: &RepoConfig, issue: u64, _: &str) -> Result<PathBuf> {
        Ok(self.git.work_dir.join(format!("wt-{issue}")))
    }
    fn run_checks(&self, cwd: &Path, cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        self.run_checks_limited(cwd, cmd, env, None, &Bounds::default())
    }
    fn run_checks_limited(
        &self,
        cwd: &Path,
        cmd: &str,
        env: &BTreeMap<String, String>,
        lease: Option<&std::fs::File>,
        bounds: &Bounds<'_>,
    ) -> Result<(bool, String)> {
        if let Ok(mut limits) = self.limits.lock() {
            limits.extend(bounds.limit);
        }
        self.git.run_checks_limited(cwd, cmd, env, lease, bounds)
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        Ok(self.git.work_dir.clone())
    }
    fn checked_out_head(&self, _: &RepoConfig, cwd: &Path) -> Result<Option<String>> {
        cwd.exists().then(|| sh_git(cwd, &["rev-parse", "HEAD"])).transpose()
    }
    fn checkout_within(&self, cfg: &RepoConfig, cwd: &Path, bounds: &Bounds<'_>) -> Result<Checkout> {
        self.git.checkout_within(cfg, cwd, bounds)
    }
    fn ratchet_lab(&self, cfg: &RepoConfig, cwd: &Path, bugs: BTreeSet<u64>) -> Option<Box<dyn Lab>> {
        if self.measure == Measure::Hangs {
            return self.git.ratchet_lab(cfg, cwd, bugs);
        }
        let recipe = "[[metric]]
name = \"wall\"
unit = \"ms\"
better = \"lower\"
measure = \"true\"
guard = \"pr\"
paths = [\"**\"]
";
        (self.measure == Measure::Fake).then(|| -> Box<dyn Lab> {
            Box::new(drover_ratchet::test_support::FakeLab {
                recipes: [("speed-build".to_string(), recipe.to_string())].into(),
                values: BTreeMap::new(),
                changed: vec!["a.rs".into()],
                measured: Vec::new(),
                broken: Vec::new(),
                network_ab: None,
                law_change: None,
            })
        })
    }
}

struct Rig {
    dir: PathBuf,
    ctl: PathBuf,
    cfg: Config,
    host: FakeHost,
    lanes: Arc<FakeLaneRunner>,
    svc: Arc<DroverService>,
    measure: Measure,
    limits: Arc<Mutex<Vec<Duration>>>,
}

fn script(path: &Path, body: &str) -> Result<()> {
    std::fs::write(path, body)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn fifo(path: &Path) -> Result<()> {
    anyhow::ensure!(Command::new("mkfifo").arg(path).status()?.success(), "mkfifo");
    Ok(())
}

impl Rig {
    fn new(tag: &str, mode: &str, edit: impl FnOnce(&mut Config)) -> Result<Self> {
        Self::measuring(tag, mode, Measure::Nothing, edit)
    }

    fn repo(dir: &Path, ctl: &Path, measure: Measure) -> Result<()> {
        let at = ctl.display().to_string();
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".gatekeeper"))?;
        sh_git(&repo, &["init", "-q", "-b", "staging"])?;
        std::fs::write(repo.join(".gatekeeper/config.toml"), "[pin]\nversion = \"1.15.0\"\n")?;
        std::fs::write(repo.join(".gitignore"), "target/\n")?;
        script(&repo.join(".gatekeeper/run"), &GATEKEEPER.replace("CTL", &at))?;
        if measure == Measure::Hangs {
            std::fs::create_dir_all(repo.join(".drover/ratchet"))?;
            let hang = format!("[[metric]]\nname = \"wall\"\nunit = \"ms\"\nbetter = \"lower\"\nmeasure = \"cat {at}/measure\"\nguard = \"pr\"\npaths = [\"**\"]\n");
            std::fs::write(repo.join(".drover/ratchet/speed-build.toml"), hang)?;
            fifo(&ctl.join("measure"))?;
        }
        sh_git(&repo, &["add", "."])?;
        sh_git(&repo, &["commit", "-qm", "init"])?;
        sh_git(&repo, &["update-ref", "refs/remotes/origin/staging", "staging"])?;
        sh_git(ctl, &["init", "-q", "--bare", "store.git"])?;
        Ok(())
    }

    fn measuring(tag: &str, mode: &str, measure: Measure, edit: impl FnOnce(&mut Config)) -> Result<Self> {
        let dir = temp_dir(tag)?.canonicalize()?;
        let ctl = dir.join("ctl");
        std::fs::create_dir_all(&ctl)?;
        std::fs::write(ctl.join("mode"), mode)?;
        std::fs::write(ctl.join("log"), "")?;
        let at = ctl.display().to_string();
        script(&ctl.join("runners"), &RUNNERS.replace("CTL", &at))?;
        Self::repo(&dir, &ctl, measure)?;
        let mut cfg = Config {
            work_dir: dir.join("work"),
            ..Config::default()
        };
        cfg.repo.insert(
            "demo".into(),
            RepoConfig {
                check_cmd: Some("./.gatekeeper/run check".into()),
                check_runners: vec![RunnerName::Runners, RunnerName::Local],
                private_names: vec![NAME.into()],
                ci_flaky_retries: 0,
                ..test_repo_cfg()
            },
        );
        cfg.check_runner.insert(
            RunnerName::Runners,
            RunnerConfig {
                enabled: true,
                repos: vec!["demo".into()],
                bin: Some(ctl.join("runners")),
                ..RunnerConfig::default()
            },
        );
        edit(&mut cfg);
        let host = FakeHost::new();
        let lanes = Arc::new(FakeLaneRunner::new());
        let limits = Arc::default();
        let svc = Arc::new(Self::service(&dir, &cfg, &host, &lanes, measure, &limits)?);
        Ok(Self {
            dir,
            ctl,
            cfg,
            host,
            lanes,
            svc,
            measure,
            limits,
        })
    }

    fn service(
        dir: &Path,
        cfg: &Config,
        host: &FakeHost,
        lanes: &Arc<FakeLaneRunner>,
        measure: Measure,
        limits: &Arc<Mutex<Vec<Duration>>>,
    ) -> Result<DroverService> {
        let host = host.clone();
        Ok(DroverService::with_components(
            cfg.clone(),
            Store::open(&dir.join("state.db"))?,
            lanes.clone(),
            Arc::new(Trees {
                git: GitWorktreeManager {
                    work_dir: dir.to_path_buf(),
                },
                measure,
                limits: Arc::clone(limits),
            }),
            Arc::new(move |_| Ok(Box::new(host.clone()))),
        ))
    }

    fn restarted(&self) -> Result<Arc<DroverService>> {
        self.another().map(Arc::new)
    }

    fn another(&self) -> Result<DroverService> {
        Self::service(
            &self.dir,
            &self.cfg,
            &self.host,
            &self.lanes,
            self.measure,
            &self.limits,
        )
    }

    fn busy_machine(&self, issue: u64, head: &str) -> Result<std::fs::File> {
        let slot = crate::lockfile::open(&self.dir.join("state.ci-runners-0.lock"))?;
        slot.try_lock()?;
        slot.set_len(0)?;
        let claim = serde_json::json!({
            "repo": "demo", "issue": issue, "pr": issue, "branch": format!("drover/issue-{issue}"), "head": head,
            "heavy": false, "overflow": false, "runner": "runners",
        });
        serde_json::to_writer(&slot, &claim)?;
        Ok(slot)
    }

    fn sent(&self) -> Result<String> {
        let all = ["cat-file", "--batch-all-objects", "--batch"];
        Ok(sh_git(&self.ctl.join("store.git"), &all)?.to_lowercase())
    }

    fn pr(&self, body: &str) -> Result<(u64, String)> {
        self.pr_after(body, &[])
    }

    fn pr_after(&self, body: &str, past: &[(&str, &str)]) -> Result<(u64, String)> {
        let issue = self.building()?;
        self.svc.drive_now(Some("demo"), "test")?;
        self.open_pr(issue, body, past)
    }

    fn building(&self) -> Result<u64> {
        let issue = self.host.create_issue("Work", "Body", &[])?.number;
        self.svc.queue_add("demo", issue, "test")?;
        Ok(issue)
    }

    fn open_pr(&self, issue: u64, body: &str, past: &[(&str, &str)]) -> Result<(u64, String)> {
        let branch = format!("drover/issue-{issue}");
        let wt = self.dir.join(format!("wt-{issue}"));
        let repo = self.dir.join("repo");
        sh_git(&repo, &["worktree", "add", "-q", "-b", &branch, &wt.to_string_lossy()])?;
        for (file, text) in past {
            std::fs::write(wt.join(file), text)?;
            sh_git(&wt, &["add", "."])?;
            sh_git(&wt, &["commit", "-qm", "draft"])?;
            std::fs::remove_file(wt.join(file))?;
        }
        std::fs::write(wt.join(format!("change-{issue}")), "x")?;
        sh_git(&wt, &["add", "."])?;
        sh_git(&wt, &["commit", "-qm", "change"])?;
        let head = sh_git(&wt, &["rev-parse", "HEAD"])?;
        let pr = self
            .host
            .create_pr("PR", &format!("Fixes #{issue} {body}"), &branch, "staging")?;
        set_pr_head(&self.host, pr.number, &head)?;
        finish(&self.lanes, &format!("drv-demo-{issue}-impl"), "done")?;
        Ok((issue, head))
    }

    fn leave_body(&self, issue: u64) -> Result<String> {
        let lane = self.dir.join(format!("wt-{issue}/.drover"));
        std::fs::create_dir_all(&lane)?;
        let body = format!("Fixes #{issue} NEWBODY");
        std::fs::write(lane.join("pr-body.md"), &body)?;
        Ok(body)
    }

    fn bodies(&self) -> Result<Vec<String>> {
        let all = std::fs::read_to_string(self.ctl.join("bodies"))?;
        Ok(all.lines().map(String::from).collect())
    }

    fn start(&self) -> Result<()> {
        self.svc.drive_daemon(None, "tick").map(drop)
    }

    fn tick(&self) -> Result<()> {
        self.start()?;
        self.svc.wait_check_worker();
        Ok(())
    }

    fn mode(&self, mode: &str) -> Result<()> {
        Ok(std::fs::write(self.ctl.join("mode"), mode)?)
    }

    fn let_go(&self, name: &str) -> Result<()> {
        let path = self.ctl.join(name);
        std::fs::write(&path, "go\n")?;
        Ok(())
    }

    fn log(&self) -> Result<Vec<String>> {
        let log = std::fs::read_to_string(self.ctl.join("log"))?;
        Ok(log.lines().map(String::from).collect())
    }

    fn count(&self, start: &str) -> Result<usize> {
        Ok(self.log()?.iter().filter(|l| l.starts_with(start)).count())
    }

    fn state(&self, head: &str) -> Result<Option<CheckState>> {
        self.host.with_state(|s| s.checks.get(head).copied())
    }

    fn entry(&self, issue: u64) -> Result<QueueEntry> {
        let all = self.svc.queue_list(Some("demo"), false)?;
        all.into_iter().find(|q| q.issue == issue).context("queued")
    }

    fn waiting(&self, issue: u64) -> Result<String> {
        Ok(self.entry(issue)?.waiting.unwrap_or_default())
    }

    fn event(&self, kind: &str) -> Result<EventRecord> {
        let all = self.svc.recent_events(Some("demo"), 200)?;
        all.into_iter()
            .find(|e| e.kind == kind)
            .with_context(|| format!("no {kind}"))
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

#[test]
fn a_remote_pass_counts_for_the_commit_and_keeps_private_names_here() -> Result<()> {
    let r = Rig::new("runner-pass", "pass", |_| {})?;
    let (issue, head) = r.pr("evidence")?;
    r.tick()?;
    assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    let log = r.log()?;
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(log[0].starts_with("here check --base origin/staging") && log[0].ends_with("--gate core/hygiene"));
    assert_eq!(log[1], "runners slot=held names=none run --tag linux --shared");
    assert!(log[2].starts_with(&format!("remote head={head} names=none body=Fixes #{issue} evidence")));
    let pass = r.event("checks-pass")?.data;
    assert_eq!((&pass["runner"], &pass["machine"]), (&"runners".into(), &"boat".into()));
    assert_eq!(pass["gates"]["here"], serde_json::json!(["core/hygiene"]));
    assert_eq!(pass["gates"]["remote"], serde_json::json!(["core/pin", "swift/test"]));
    assert_eq!(r.event("checks-started")?.data["runner"], "runners");
    Ok(())
}

#[test]
fn a_bad_body_is_corrected_here_before_a_remote_runner_starts() -> Result<()> {
    let r = Rig::new("runner-body", "pass", |_| {})?;
    let (issue, head) = r.pr("evidence")?;
    let wt = r.dir.join(format!("wt-{issue}"));
    let config = wt.join(".gatekeeper/config.toml");
    let pinned = std::fs::read_to_string(&config)?;
    std::fs::write(&config, format!("packs = [\"core\"]\n{pinned}"))?;
    sh_git(&wt, &["update-index", "--assume-unchanged", ".gatekeeper/config.toml"])?;
    r.tick()?;
    assert_eq!((r.count("runners")?, r.state(&head)?), (0, None));
    let lane = format!("drv-demo-{issue}-fix");
    assert_eq!(r.entry(issue)?.lane.as_deref(), Some(lane.as_str()));
    std::fs::create_dir_all(wt.join(".drover"))?;
    std::fs::write(wt.join(".drover/pr-body.md"), "## For humans\nAdds it.")?;
    finish(&r.lanes, &lane, "done")?;
    r.tick()?;
    assert_eq!((r.count("runners")?, r.state(&head)?), (1, Some(CheckState::Pass)));
    Ok(())
}

#[test]
fn a_remote_red_uses_a_fix_round_and_a_private_name_never_leaves() -> Result<()> {
    let r = Rig::new("runner-red", "red", |_| {})?;
    let (_, head) = r.pr("evidence")?;
    r.tick()?;
    assert_eq!(r.state(&head)?, Some(CheckState::Fail));
    let red = r.event("checks-fail")?.data;
    assert_eq!((&red["runner"], &red["machine"]), (&"runners".into(), &"boat".into()));
    assert_eq!(
        red["gates"],
        serde_json::json!({"remote": ["swift/test"], "here": ["core/hygiene"]})
    );
    assert_eq!(red["failed_gates"], serde_json::json!(["core/pin"]));
    assert_eq!(
        r.count("here check --base origin/staging --pr-body target/gatekeeper/pr-body.md --gate core/hygiene")?,
        1
    );

    let r = Rig::new("runner-hygiene", "pass", |_| {})?;
    std::fs::write(r.ctl.join("hygiene-red"), "")?;
    let (_, head) = r.pr("evidence")?;
    r.tick()?;
    assert_eq!(r.state(&head)?, Some(CheckState::Fail));
    assert_eq!(r.count("runners")?, 0);
    assert_eq!(
        r.event("checks-fail")?.data["failed_gates"],
        serde_json::json!(["core/hygiene"])
    );

    let r = Rig::new("runner-name", "pass", |_| {})?;
    let (issue, head) = r.pr("for Quillmoor")?;
    r.tick()?;
    assert!(r
        .entry(issue)?
        .waiting
        .unwrap_or_default()
        .contains("holds a private name"));
    r.tick()?;
    assert_eq!((r.count("runners")?, r.state(&head)?), (0, Some(CheckState::Pass)));
    Ok(())
}

#[test]
fn only_the_pr_and_its_base_are_sent_and_every_commit_is_scanned_first() -> Result<()> {
    let r = Rig::new("runner-refs", "pass", |_| {})?;
    let repo = r.dir.join("repo");
    sh_git(&repo, &["checkout", "-qb", "other"])?;
    std::fs::write(repo.join("notes"), "for Quillmoor")?;
    sh_git(&repo, &["add", "."])?;
    sh_git(&repo, &["commit", "-qm", "other work"])?;
    sh_git(&repo, &["update-ref", "refs/remotes/origin/other", "other"])?;
    sh_git(&repo, &["checkout", "-q", "staging"])?;
    let (_, head) = r.pr_after("evidence", &[("notes", "a tranquillmoor view")])?;
    r.tick()?;
    assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    assert_eq!(r.event("checks-pass")?.data["runner"], "runners");
    let sent = r.sent()?;
    assert!(
        sent.contains("tranquillmoor view") && !sent.contains("for quillmoor"),
        "{sent}"
    );
    let refs = sh_git(&r.ctl.join("store.git"), &["for-each-ref", "--format=%(refname)"])?;
    assert_eq!(refs.lines().count(), 2, "{refs}");

    for (tag, file, text) in [("blob", "notes", "for\nQuillmoor."), ("file", "Quillmoor.md", "x")] {
        let r = Rig::new(&format!("runner-past-{tag}"), "pass", |_| {})?;
        let (issue, head) = r.pr_after("evidence", &[(file, text)])?;
        r.tick()?;
        let waiting = r.waiting(issue)?;
        assert!(
            waiting.contains("a commit on this PR branch holds a private name"),
            "{waiting}"
        );
        assert_eq!((r.count("runners")?, r.sent()?), (0, String::new()));
        r.tick()?;
        assert_eq!((r.count("runners")?, r.state(&head)?), (0, Some(CheckState::Pass)));
    }
    Ok(())
}

#[test]
fn a_runner_without_a_verdict_falls_back_and_uses_no_fix_round() -> Result<()> {
    for (mode, why) in [
        ("unavailable", "over usd_month"),
        ("lost", "no result from boat"),
        ("local", "used this host"),
        ("partial", "partial report: 2 gate(s) missing"),
        ("torn", "cut short"),
        ("missing", "no Gatekeeper report came back"),
        ("version", "not from Gatekeeper 1.15.0"),
        ("liar", "disagree"),
        ("tool", "lacks its tool"),
        ("wrong", "no receipt came back"),
    ] {
        let r = Rig::new(&format!("runner-{mode}"), mode, |_| {})?;
        let (issue, head) = r.pr("evidence")?;
        r.tick()?;
        let entry = r.entry(issue)?;
        assert!(
            entry.waiting.as_deref().is_some_and(|w| w.contains(why)),
            "{mode}: {:?}",
            entry.waiting
        );
        assert_eq!(
            (r.state(&head)?, entry.round, entry.failed_heads.len()),
            (None, 0, 0),
            "{mode}"
        );
        assert_eq!(r.event("checks-fallback")?.data["runner"], "runners");
        r.tick()?;
        assert_eq!(r.state(&head)?, Some(CheckState::Pass), "{mode}");
        assert_eq!(
            (r.count("runners")?, r.event("checks-pass")?.data["runner"].as_str()),
            (1, Some("local"))
        );
        assert_eq!(r.entry(issue)?.workflow.runner_skips.len(), 0);
    }
    Ok(())
}

#[test]
fn an_old_report_in_the_worktree_is_never_read_as_this_run() -> Result<()> {
    let r = Rig::new("runner-stale", "pass", |_| {})?;
    let (issue, head) = r.pr("evidence")?;
    let out = r.dir.join(format!("wt-{issue}/target/gatekeeper"));
    std::fs::create_dir_all(&out)?;
    r.mode("missing")?;
    std::fs::write(out.join("report.json"), r#"{"version":"1.15.0","jobs":[]}"#)?;
    r.tick()?;
    assert_eq!(r.state(&head)?, None);
    assert!(r.waiting(issue)?.contains("no Gatekeeper report came back"));

    let r = Rig::new("runner-fades", "fades", |cfg| {
        cfg.repo.values_mut().for_each(|r| r.ci_flaky_retries = 1);
    })?;
    let (issue, head) = r.pr("evidence")?;
    r.tick()?;
    assert_eq!((r.state(&head)?, r.count("remote")?), (None, 2));
    assert!(r.waiting(issue)?.contains("no Gatekeeper report came back"));
    Ok(())
}

fn remote_timeout(secs: u64) -> Result<bool> {
    let r = Rig::new(&format!("runner-timeout-{secs}"), "pass", |cfg| {
        if let Some(runner) = cfg.check_runner.get_mut(&RunnerName::Runners) {
            runner.timeout_secs = Some(secs);
        }
    })?;
    fifo(&r.ctl.join("machine-wt-1"))?;
    let (issue, head) = r.pr("evidence")?;
    r.tick()?;
    let waiting = r.waiting(issue)?;
    assert!(waiting.contains(&format!("timed out after {secs}s")), "{waiting}");
    let started = r.count("runners")?;
    r.tick()?;
    assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    assert_eq!((r.count("runners")?, r.count("remote")?), (started, 0));
    Ok(started == 1)
}

#[test]
fn a_timeout_stops_the_remote_run_before_the_next_runner_starts() -> Result<()> {
    for secs in [2, 10, 50, 250] {
        if remote_timeout(secs)? {
            return Ok(());
        }
    }
    anyhow::bail!("the remote run never started within its limit")
}

#[test]
fn a_local_check_that_overruns_its_limit_moves_on_too() -> Result<()> {
    let r = Rig::new("runner-local-limit", "pass", |cfg| {
        cfg.check_runner.entry(RunnerName::Local).or_default().timeout_secs = Some(1);
        if let Some(repo) = cfg.repo.get_mut("demo") {
            repo.check_runners = vec![RunnerName::Local, RunnerName::Runners];
        }
    })?;
    fifo(&r.ctl.join("here"))?;
    let (issue, head) = r.pr("evidence")?;
    r.tick()?;
    let waiting = r.entry(issue)?.waiting.unwrap_or_default();
    assert_eq!(waiting, "check runner `local` could not finish: timed out after 1s");
    r.tick()?;
    assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    assert_eq!(r.event("checks-pass")?.data["runner"], "runners");
    Ok(())
}

#[test]
fn a_local_limit_covers_each_run_and_the_ratchet() -> Result<()> {
    let local_first = |secs| {
        move |cfg: &mut Config| {
            cfg.check_runner.entry(RunnerName::Local).or_default().timeout_secs = Some(secs);
            for repo in cfg.repo.values_mut() {
                repo.check_runners = vec![RunnerName::Local, RunnerName::Runners];
                repo.ci_flaky_retries = 2;
            }
        }
    };
    let r = Rig::new("runner-retries", "pass", local_first(600))?;
    std::fs::write(r.ctl.join("here-red"), "")?;
    let (_, head) = r.pr("evidence")?;
    r.tick()?;
    assert_eq!(r.state(&head)?, Some(CheckState::Fail));
    let limits = r.limits.lock().map_or_else(|_| Vec::new(), |l| l.clone());
    assert_eq!(limits.len(), 3);
    assert!(limits.iter().all(|l| l.as_secs() >= 590), "{limits:?}");

    let r = Rig::measuring("runner-hangs", "pass", Measure::Hangs, local_first(2))?;
    let (issue, head) = r.pr("evidence")?;
    r.tick()?;
    assert_eq!(
        r.waiting(issue)?,
        "check runner `local` could not finish: timed out after 2s"
    );
    assert_eq!((r.state(&head)?, r.entry(issue)?.failed_heads.len()), (None, 0));
    Ok(())
}

#[test]
fn a_manual_drive_holds_a_slot_for_its_remote_check() -> Result<()> {
    let r = Rig::new("runner-inline", "pass", |_| {})?;
    for body in ["one", "two"] {
        let (issue, head) = r.pr(body)?;
        r.svc.drive_now(Some("demo"), "test")?;
        assert_eq!(r.state(&head)?, Some(CheckState::Pass));
        let claim = std::fs::read_to_string(r.dir.join("state.ci-runners-0.lock"))?;
        assert!(claim.contains(&format!("\"issue\":{issue},")), "{claim}");
    }
    assert_eq!(r.count("runners slot=held")?, 2);
    Ok(())
}

#[test]
fn a_manual_drive_checks_the_body_it_just_published_on_every_runner() -> Result<()> {
    for (mode, runs) in [("unavailable", 2), ("mac", 3)] {
        let r = Rig::new(&format!("runner-body-{mode}"), mode, |_| {})?;
        let (issue, head) = r.pr("OLDBODY")?;
        let body = r.leave_body(issue)?;
        r.svc.drive_now(Some("demo"), "test")?;
        assert_eq!(r.state(&head)?, Some(CheckState::Pass), "{mode}");
        assert_eq!(r.bodies()?, vec![body; runs], "{mode}");
        assert_eq!(r.count("runners")?, 1, "{mode}");
    }
    Ok(())
}

#[test]
fn a_body_edited_during_a_manual_remote_run_is_the_one_the_fallback_checks() -> Result<()> {
    let r = Rig::new("runner-body-edit", "unavailable", |_| {})?;
    let gate = r.ctl.join("machine-wt-1");
    fifo(&gate)?;
    let (issue, head) = r.pr("OLDBODY")?;
    let edited = format!("Fixes #{issue} EDITED");
    let number = r.host.list_open_prs()?.first().context("open PR")?.number;
    std::thread::scope(|scope| {
        let drive = scope.spawn(|| r.svc.drive_now(Some("demo"), "test"));
        let mut machine = std::fs::OpenOptions::new().write(true).open(&gate)?;
        r.host.edit_pr(number, None, Some(&edited))?;
        machine.write_all(b"go\n")?;
        drop(machine);
        drive.join().map_err(|_| anyhow::anyhow!("the drive panicked"))?
    })?;
    assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    assert_eq!(r.bodies()?, [format!("Fixes #{issue} OLDBODY"), edited]);
    Ok(())
}

#[test]
fn a_body_left_after_the_remote_pass_starts_the_check_over_on_its_first_runner() -> Result<()> {
    let r = Rig::new("runner-body-late", "mac", |cfg| {
        cfg.repo
            .values_mut()
            .for_each(|r| r.check_runners = vec![RunnerName::Runners]);
    })?;
    let (issue, head) = r.pr("OLDBODY")?;
    r.tick()?;
    assert!(r.entry(issue)?.workflow.remote_pass.is_some());
    let body = r.leave_body(issue)?;
    r.tick()?;
    assert_eq!((r.count("runners")?, r.state(&head)?), (2, None));
    r.tick()?;
    assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    assert_eq!(r.bodies()?[2..], vec![body; 3]);
    assert!(r
        .log()?
        .iter()
        .filter(|l| l.starts_with("here"))
        .all(|l| l.contains("--gate")));
    Ok(())
}

#[test]
fn a_new_check_command_never_finishes_an_older_remote_pass() -> Result<()> {
    for (mode, measure) in [("mac", Measure::Nothing), ("pass", Measure::Fake)] {
        let mut r = Rig::measuring(&format!("runner-new-cmd-{mode}"), mode, measure, |_| {})?;
        let (issue, head) = r.pr("evidence")?;
        r.tick()?;
        assert!(r.entry(issue)?.workflow.remote_pass.is_some(), "{mode}");
        let own = r.ctl.join("own");
        script(&own, &format!("#!/bin/sh\necho \"own $#\" >>{}/log\n", r.ctl.display()))?;
        if let Some(repo) = r.cfg.repo.get_mut("demo") {
            repo.check_cmd = Some(own.display().to_string());
        }
        let next = r.restarted()?;
        next.drive_daemon(None, "tick")?;
        next.wait_check_worker();
        assert!(r.state(&head)?.is_some(), "{mode}");
        assert_eq!(r.log()?.last().map(String::as_str), Some("own 0"), "{mode}");
        assert!(r.entry(issue)?.workflow.remote_pass.is_none(), "{mode}");
    }
    Ok(())
}

#[test]
fn a_fallback_keeps_the_recheck_a_finished_fix_is_owed() -> Result<()> {
    for mode in ["unavailable", "mac"] {
        let r = Rig::new(&format!("runner-owed-{mode}"), "red", |cfg| {
            for repo in cfg.repo.values_mut() {
                repo.provider = ProviderKind::Anvil;
            }
        })?;
        let (issue, head) = r.pr("evidence")?;
        r.tick()?;
        assert_eq!(r.state(&head)?, Some(CheckState::Fail));
        r.svc.with_store_ro(|s| {
            let mut fixed = s.queue_get("demo", issue)?.context("queued")?;
            (fixed.stage, fixed.round, fixed.waiting) = (IssueStage::Fix, 1, None);
            s.queue_upsert(&fixed)
        })??;
        r.mode(mode)?;
        r.tick()?;
        r.tick()?;
        assert_eq!(
            (r.state(&head)?, r.entry(issue)?.round),
            (Some(CheckState::Pass), 1),
            "{mode}"
        );
        assert_eq!(r.count("runners")?, 2, "{mode}");
    }
    Ok(())
}

#[test]
fn a_local_check_runs_beside_several_remote_ones_without_sharing_a_slot() -> Result<()> {
    let r = Rig::new("runner-beside", "pass", |cfg| {
        if let Some(runner) = cfg.check_runner.get_mut(&RunnerName::Runners) {
            runner.max_running = Some(2);
        }
        if let Some(repo) = cfg.repo.get_mut("demo") {
            repo.max_in_flight = 4;
        }
    })?;
    for gate in ["machine-wt-1", "machine-wt-2", "here"] {
        fifo(&r.ctl.join(gate))?;
    }
    let issues = [r.building()?, r.building()?, r.building()?, r.building()?];
    r.svc.drive_now(Some("demo"), "test")?;
    let heads: Vec<_> = issues
        .iter()
        .map(|n| r.open_pr(*n, "evidence", &[]).map(|(_, head)| head))
        .collect::<Result<_>>()?;
    r.start()?;
    let waiting: Vec<_> = issues
        .iter()
        .map(|n| r.entry(*n).map(|e| e.waiting.unwrap_or_default()))
        .collect::<Result<_>>()?;
    assert_eq!(waiting[..3], ["checks running"; 3]);
    assert_eq!(waiting[3], "waiting for a free check runner (runners, local)");
    assert!(r.svc.clean(None, true, 14, "test").is_err());
    for gate in ["here", "machine-wt-1", "machine-wt-2"] {
        r.let_go(gate)?;
    }
    r.svc.wait_check_worker();
    for head in &heads[..3] {
        assert_eq!(r.state(head)?, Some(CheckState::Pass));
    }
    assert_eq!((r.count("runners")?, r.state(&heads[3])?), (2, None));
    Ok(())
}

#[test]
fn moving_a_repo_applies_to_the_next_check_and_keeps_the_running_one() -> Result<()> {
    let r = Rig::new("runner-move", "pass", |_| {})?;
    let path = r.dir.join("drover.toml");
    r.cfg.save(&path)?;
    let svc = Arc::new(r.another()?.with_config_path(path.clone()));
    fifo(&r.ctl.join("machine-wt-1"))?;
    let (_, head) = r.pr("one")?;
    svc.drive_daemon(None, "tick")?;
    let mut moved = r.cfg.clone();
    if let Some(repo) = moved.repo.get_mut("demo") {
        repo.check_runners = vec![RunnerName::Local];
    }
    moved.save(&path)?;
    svc.drive_daemon(None, "tick")?;
    assert_eq!(svc.read_cfg()?.repo("demo")?.check_runners, [RunnerName::Local]);
    r.let_go("machine-wt-1")?;
    svc.wait_check_worker();
    assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    assert_eq!(r.event("checks-pass")?.data["runner"], "runners");
    assert_eq!(r.event("check-runners")?.repo, "demo");

    let (_, head) = r.pr("two")?;
    svc.drive_daemon(None, "tick")?;
    svc.wait_check_worker();
    assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    assert_eq!(
        (r.count("runners")?, r.event("checks-pass")?.data["runner"].as_str()),
        (1, Some("local"))
    );

    let typo = "[repo.demo]\ncheck_runners = [\"github\"]\n";
    std::fs::write(&path, typo)?;
    assert!(svc.set_repo_paused("demo", true, "test").is_err());
    assert_eq!(std::fs::read_to_string(&path)?, typo);
    assert!(!svc.read_cfg()?.repo("demo")?.paused);
    svc.drive_daemon(None, "tick")?;
    svc.drive_daemon(None, "tick")?;
    let told = svc.recent_events(Some("demo"), 200)?;
    let told: Vec<_> = told.iter().filter(|e| e.kind == "check-runners-invalid").collect();
    assert_eq!(told.len(), 1);
    assert!(told[0].data["error"]
        .as_str()
        .is_some_and(|e| e.contains("cannot run PR checks yet")));
    assert_eq!(svc.read_cfg()?.repo("demo")?.check_runners, [RunnerName::Local]);

    moved.repo.clear();
    moved.save(&path)?;
    svc.drive_daemon(None, "tick")?;
    assert_eq!(svc.read_cfg()?.repo("demo")?.check_runners.len(), 0);
    Ok(())
}

#[test]
fn a_restart_leaves_a_remote_check_in_flight_alone_until_it_ends() -> Result<()> {
    let r = Rig::new("runner-restart", "pass", |_| {})?;
    let (issue, head) = r.pr("evidence")?;
    let orphan = r.busy_machine(issue, &head)?;
    let next = r.restarted()?;
    next.drive_daemon(None, "tick")?;
    next.wait_check_worker();
    assert_eq!((r.log()?.len(), r.state(&head)?), (0, None));
    orphan.unlock()?;
    next.drive_daemon(None, "tick")?;
    next.wait_check_worker();
    assert_eq!((r.count("runners")?, r.state(&head)?), (1, Some(CheckState::Pass)));
    Ok(())
}

#[test]
fn a_shutdown_ends_the_remote_check_and_the_next_drover_starts_it_over() -> Result<()> {
    let r = Rig::new("runner-stop", "pass", |_| {})?;
    fifo(&r.ctl.join("machine-wt-1"))?;
    let (issue, head) = r.pr("evidence")?;
    r.start()?;
    r.svc.drain_check_worker();
    let entry = r.entry(issue)?;
    assert_eq!(
        entry.waiting.as_deref(),
        Some("checks stopped with drover, starting over")
    );
    assert_eq!(entry.workflow.runner_skips.len(), 0);
    assert_eq!(r.state(&head)?, None);
    std::fs::remove_file(r.ctl.join("machine-wt-1"))?;
    let next = r.restarted()?;
    next.drive_daemon(None, "tick")?;
    next.wait_check_worker();
    assert_eq!(r.event("checks-pass")?.data["runner"], "runners");
    Ok(())
}

#[test]
fn gates_the_machine_cannot_run_finish_on_the_local_worker() -> Result<()> {
    let r = Rig::new("runner-mac", "mac", |cfg| {
        if let Some(repo) = cfg.repo.get_mut("demo") {
            repo.check_runners = vec![RunnerName::Runners];
        }
    })?;
    let (issue, head) = r.pr("evidence")?;
    r.tick()?;
    assert_eq!(r.state(&head)?, None);
    assert_eq!(
        r.entry(issue)?.workflow.remote_pass.map(|p| p.left),
        Some(vec!["swift/test".to_string()])
    );
    let _other = r.busy_machine(99, "other")?;
    r.tick()?;
    assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    let log = r.log()?;
    assert!(
        log.last()
            .is_some_and(|l| l.starts_with("here") && l.ends_with("--gate swift/test")),
        "{log:?}"
    );
    let pass = r.event("checks-pass")?.data;
    assert_eq!(pass["gates"]["here"], serde_json::json!(["core/hygiene", "swift/test"]));
    assert!(pass["tail"]
        .as_str()
        .is_some_and(|t| t.contains("gates passed on boat (runners): core/pin")));
    assert!(r.entry(issue)?.workflow.remote_pass.is_none());
    Ok(())
}

#[test]
fn ratchet_measuring_waits_for_the_local_worker() -> Result<()> {
    let r = Rig::measuring("runner-ratchet", "pass", Measure::Fake, |_| {})?;
    let (issue, head) = r.pr("evidence")?;
    r.tick()?;
    assert_eq!(r.entry(issue)?.workflow.remote_pass.map(|p| p.left), Some(Vec::new()));
    r.tick()?;
    assert!(r.state(&head)?.is_some());
    assert_eq!((r.count("runners")?, r.count("here")?), (1, 1));
    Ok(())
}

#[test]
fn a_remote_runner_needs_the_owners_switch_the_repo_and_a_provable_gate() -> Result<()> {
    type Edit = fn(&mut Config);
    let cases: [(&str, Edit, &str); 4] = [
        ("off", |c| c.check_runner.clear(), "turned off"),
        (
            "other-repo",
            |c| {
                if let Some(runner) = c.check_runner.get_mut(&RunnerName::Runners) {
                    runner.repos = vec!["other".into()];
                }
            },
            "not allowed for this repo",
        ),
        (
            "own-cmd",
            |c| {
                if let Some(repo) = c.repo.get_mut("demo") {
                    repo.check_cmd = Some("true".into());
                }
            },
            "needs the plain",
        ),
        (
            "default",
            |c| c.repo.values_mut().for_each(|r| r.check_runners.clear()),
            "",
        ),
    ];
    for (tag, edit, why) in cases {
        let r = Rig::new(&format!("runner-{tag}"), "pass", |cfg| {
            edit(cfg);
            if let Some(repo) = cfg.repo.get_mut("demo") {
                repo.check_runners.retain(|n| *n != RunnerName::Local);
            }
        })?;
        let (issue, head) = r.pr("evidence")?;
        r.tick()?;
        assert_eq!(r.count("runners")?, 0, "{tag}");
        if why.is_empty() {
            assert_eq!(r.state(&head)?, Some(CheckState::Pass));
        } else {
            assert_eq!(r.state(&head)?, None);
            assert!(r.entry(issue)?.waiting.is_some_and(|w| w.contains(why)), "{tag}");
        }
    }
    Ok(())
}

#[test]
fn a_heavy_repo_checks_remotely_while_this_hosts_build_slots_are_full() -> Result<()> {
    let r = Rig::new("runner-heavy", "pass", |cfg| {
        cfg.max_heavy_in_flight = Some(1);
        cfg.max_heavy_checks = Some(0);
        if let Some(repo) = cfg.repo.get_mut("demo") {
            repo.heavy = true;
        }
    })?;
    let (_, head) = r.pr("evidence")?;
    let other = r.host.create_issue("Builds", "Body", &[])?.number;
    r.svc.queue_add("demo", other, "test")?;
    r.svc.with_store_ro(|s| {
        if let Some(mut e) = s.queue_get("demo", other)? {
            e.position = -1;
            s.queue_upsert(&e)?;
        }
        Ok::<(), anyhow::Error>(())
    })??;
    r.tick()?;
    r.tick()?;
    assert_eq!(r.state(&head)?, Some(CheckState::Pass));
    assert_eq!(r.event("checks-pass")?.data["runner"], "runners");
    Ok(())
}

#[test]
fn settings_that_cannot_work_are_refused() {
    let load = |text: &str| -> String {
        let cfg: Result<Config, _> = toml::from_str(text);
        match cfg {
            Ok(cfg) => cfg.validate().err().map_or_else(String::new, |e| e.to_string()),
            Err(e) => e.to_string(),
        }
    };
    let repo = "[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n";
    for (text, why) in [
        (format!("{repo}check_runners = [\"runners\", \"local\"]\n"), ""),
        (
            format!("{repo}check_runners = [\"azure\"]\n"),
            "`azure` cannot run PR checks yet",
        ),
        (
            format!("{repo}check_runners = [\"local\", \"local\"]\n"),
            "names a runner twice",
        ),
        (format!("{repo}check_runners = [\"boat\"]\n"), "unknown variant"),
        (
            "[check_runner.github]\nenabled = true\n".into(),
            "`github` cannot run PR checks yet",
        ),
        ("[check_runner.runners]\nmax_running = 17\n".into(), "1 to 16"),
        ("[check_runner.local]\ntimeout_secs = 0\n".into(), "greater than 0"),
        ("[check_runner.runners]\nenable = true\n".into(), "unknown field"),
    ] {
        let said = load(&text);
        assert!(
            if why.is_empty() {
                said.is_empty()
            } else {
                said.contains(why)
            },
            "{text}: {said}"
        );
    }
}
