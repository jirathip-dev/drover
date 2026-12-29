use super::acted;
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::drive::body_gate::{MAX_PUSHES, MAX_REQUESTS};
use crate::drive::WorktreeManager;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::{AskRecord, CheckState, QueueEntry, RETRY_BODY_OPTION};
use crate::needs::{path, Need};
use crate::service::DroverService;
use crate::shed::FakeLaneRunner;
use anyhow::{anyhow, Result};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const IMPL: &str = "drv-demo-1-impl";
const FIX: &str = "drv-demo-1-fix";
const FAKE_GATE: &str = r#"#!/bin/sh
while [ $# -gt 0 ]; do [ "$1" = --pr-body ] && body=$2; shift; done
[ -f host-down ] && { echo "No space left on device" >&2; exit 2; }
code=0 outcome='{"passed":{}}'
if ! grep -q '^## For humans' "$body" || ! grep -q "$(printf %.7s "$GATEKEEPER_HEAD")" "$body"; then
  echo "PR_BODY: section or head sha missing"
  code=1 outcome='{"failed":{"exit":1}}'
fi
printf '{"jobs":[{"gates":[{"id":"core/pr-body","outcome":%s}]}]}' "$outcome" >target/gatekeeper/report.json
exit $code
"#;

struct Tree {
    dir: crate::scratch::ScratchDir,
    host: FakeHost,
    early: Mutex<Vec<String>>,
    full: Mutex<Vec<String>>,
}

impl WorktreeManager for Tree {
    crate::folders!(self, _ => self.dir.to_path_buf());

    fn run_checks(&self, cwd: &Path, cmd: &str, env: &BTreeMap<String, String>) -> Result<(bool, String)> {
        let poisoned = |_| anyhow!("poisoned");
        if cmd.contains("--gate") {
            self.early.lock().map_err(|_| anyhow!("poisoned"))?.push(cmd.into());
            return crate::worktree::run_check_command(cwd, cmd, env);
        }
        let body = self.host.get_pr(2)?.body;
        self.full.lock().map_err(poisoned)?.push(body);
        Ok((true, "full check".into()))
    }

    fn issue_worktree(&self, _repo: &str, _cfg: &RepoConfig, _issue: u64) -> Option<PathBuf> {
        Some(self.dir.to_path_buf())
    }
}

struct Rig {
    svc: DroverService,
    host: FakeHost,
    tree: Arc<Tree>,
    lanes: Arc<FakeLaneRunner>,
}

impl Rig {
    fn new(name: &str, provider: ProviderKind, config: Option<&str>) -> Result<Self> {
        let dir = crate::scratch::ScratchDir::new(name)?;
        for sub in ["target/gatekeeper", ".drover", ".gatekeeper"] {
            std::fs::create_dir_all(dir.join(sub))?;
        }
        if let Some(config) = config {
            std::fs::write(dir.join(path(Need::GatekeeperConfig)), config)?;
            let run = dir.join(path(Need::GatekeeperRun));
            std::fs::write(&run, FAKE_GATE)?;
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755))?;
        }
        let host = FakeHost::new();
        let tree = Arc::new(Tree {
            dir,
            host: host.clone(),
            early: Mutex::default(),
            full: Mutex::default(),
        });
        let lanes = Arc::new(FakeLaneRunner::new());
        let repo = RepoConfig {
            provider,
            slug: "example/demo".into(),
            check_cmd: Some("just check".into()),
            ci_flaky_retries: 0,
            ..RepoConfig::default()
        };
        let cfg = Config {
            repo: BTreeMap::from([("demo".to_string(), repo)]),
            ..Config::default()
        };
        let svc = crate::tests::service_on(cfg, Store::open_memory()?, lanes.clone(), tree.clone(), &host);
        crate::tests::queued(&svc, &host, "Widget", "body")?;
        let rig = Self { svc, host, tree, lanes };
        assert!(acted(&rig.drive()?, "spawned impl lane"));
        Ok(rig)
    }

    fn gated(name: &str) -> Result<Self> {
        let rig = Self::new(name, ProviderKind::Anvil, Some("packs = [\"core\"]\n"))?;
        rig.host.create_pr("Widget", "Fixes #1", "drover/issue-1", "staging")?;
        Ok(rig)
    }

    fn drive(&self) -> Result<Vec<crate::drive::DriveReport>> {
        self.svc.drive_now(Some("demo"), "test")
    }

    fn turn_ends(&self, lane: &str, at: i64) -> Result<()> {
        self.lanes.with_state(|s| {
            if let Some(l) = s.lanes.get_mut(lane) {
                l.state = "done".into();
                l.since = Some(at);
            }
        })
    }

    fn good(&self) -> Result<String> {
        let head = self.host.get_pr(2)?.head_sha;
        Ok(format!("Fixes #1\n\n## For humans\nAdds the widget.\n\nHead: {head}"))
    }

    fn write_body(&self, body: &str) -> Result<()> {
        Ok(std::fs::write(self.tree.dir.join(path(Need::PrBody)), body)?)
    }

    fn prompt(&self) -> Result<String> {
        self.lanes
            .with_state(|s| s.spawned.last().map(|l| l.prompt.clone()))?
            .ok_or_else(|| anyhow!("no lane"))
    }

    fn sent(&self) -> Result<usize> {
        self.lanes.with_state(|s| s.sent.len())
    }

    fn full(&self) -> Result<Vec<String>> {
        Ok(self.tree.full.lock().map_err(|_| anyhow!("poisoned"))?.clone())
    }

    fn early(&self) -> Result<Vec<String>> {
        Ok(self.tree.early.lock().map_err(|_| anyhow!("poisoned"))?.clone())
    }

    fn events(&self, kind: &str) -> Result<usize> {
        let all = self.svc.recent_events(Some("demo"), 200)?;
        Ok(all.iter().filter(|e| e.kind == kind).count())
    }

    fn entry(&self) -> Result<QueueEntry> {
        let all = self.svc.queue_list(Some("demo"), false)?;
        all.into_iter().next().ok_or_else(|| anyhow!("no entry"))
    }

    fn edit(&self, change: impl Fn(&mut QueueEntry)) -> Result<()> {
        self.svc.with_store(|s| {
            let mut entry = s.queue_get("demo", 1)?.ok_or_else(|| anyhow!("no entry"))?;
            change(&mut entry);
            s.queue_upsert(&entry)
        })?;
        Ok(())
    }

    fn only_ask(&self) -> Result<AskRecord> {
        let asks = self.svc.list_asks(Some("demo"), true)?;
        assert_eq!(asks.len(), 1);
        asks.into_iter().next().ok_or_else(|| anyhow!("no ask"))
    }
}

#[test]
fn a_lane_that_does_not_push_gets_the_body_rules_without_a_push_or_a_pr() -> Result<()> {
    for provider in [ProviderKind::Github, ProviderKind::Azure] {
        let prompt = Rig::new("prompt-commits", provider, Some("packs = [\"core\"]\n"))?.prompt()?;
        for part in [
            "Do NOT run `git push`",
            "--gate core/pr-body",
            "after your last commit",
            "[REPLACE:",
        ] {
            assert!(prompt.contains(part), "missing {part} in {prompt}");
        }
        for part in ["push -u", "after the push", "open the PR on", "once the PR is created"] {
            assert!(!prompt.contains(part), "{part} in {prompt}");
        }
    }
    Ok(())
}

#[test]
fn a_host_ci_repo_has_no_early_gate_because_drover_starts_no_check_there() -> Result<()> {
    let rig = Rig::new("host-ci", ProviderKind::Github, Some("packs = [\"core\"]\n"))?;
    rig.host.create_pr("Widget", "Fixes #1", "drover/issue-1", "staging")?;
    rig.turn_ends(IMPL, 1)?;
    rig.drive()?;
    assert_eq!((rig.sent()?, rig.early()?.len(), rig.full()?.len()), (0, 0, 0));
    Ok(())
}

fn fill(prompt: &str, head: &str) -> Result<String> {
    let template = prompt
        .split_once("```markdown\n")
        .and_then(|(_, rest)| rest.split_once("\n```"))
        .ok_or_else(|| anyhow!("no template in {prompt}"))?
        .0;
    Ok(template
        .lines()
        .map(|line| match line.split_once("[REPLACE:") {
            Some(("Head: ", _)) => format!("Head: {head}\n"),
            Some(_) => "Adds the widget.\n".into(),
            None => format!("{line}\n"),
        })
        .collect())
}

#[test]
fn the_impl_prompt_states_the_body_rules_only_where_the_gate_exists() -> Result<()> {
    for provider in [ProviderKind::Anvil, ProviderKind::Forgejo] {
        let gated = Rig::new("prompt-gated", provider, Some("packs = [\"core\"]\n"))?.prompt()?;
        for part in [
            "## For humans",
            "[REPLACE:",
            "Fixes #1",
            "--gate core/pr-body",
            "rev-parse HEAD",
        ] {
            assert!(gated.contains(part), "missing {part} in {gated}");
        }
        assert!(!gated.contains("\"body\":\"Fixes #1\""), "{gated}");
        let off = "packs = [\"core\"]\n[off]\n\"core/pr-body\" = \"no\"\n";
        let plain = Rig::new("prompt-plain", provider, None)?.prompt()?;
        for config in [off, "packs = [\"rust\"]\n"] {
            assert_eq!(Rig::new("prompt-off", provider, Some(config))?.prompt()?, plain);
        }
        assert!(!plain.contains("For humans") && plain.contains("Fixes #1"), "{plain}");
        assert!(plain.contains("write `Refs #1`"), "{plain}");
    }
    Ok(())
}

#[test]
fn a_filled_template_passes_and_a_bare_or_unfilled_one_does_not() -> Result<()> {
    let rig = Rig::gated("template")?;
    let head = rig.host.get_pr(2)?.head_sha;
    let filled = fill(&rig.prompt()?, &head)?;
    let unfilled = format!("Fixes #1\n\n## For humans\n\n[REPLACE: 2-4 plain sentences]\n\nHead: {head}");
    let hidden = format!("Fixes #1\n\n## For humans\n<!-- write\nthis -->\n\nHead: {head}");
    for (at, body) in ["Fixes #1", &unfilled, &hidden].into_iter().enumerate() {
        rig.write_body(body)?;
        rig.turn_ends(IMPL, i64::try_from(at)?)?;
        rig.drive()?;
        assert_eq!((rig.sent()?, rig.full()?.len()), (at + 1, 0), "{body}");
    }
    rig.write_body(&filled)?;
    rig.turn_ends(IMPL, 9)?;
    rig.drive()?;
    assert_eq!(rig.full()?, vec![filled.trim().to_string()]);
    assert_eq!(rig.host.pr_checks(&rig.host.get_pr(2)?)?, CheckState::Pass);
    Ok(())
}

#[test]
fn a_stale_body_goes_back_to_the_open_lane_before_any_full_check() -> Result<()> {
    let rig = Rig::gated("same-lane")?;
    rig.turn_ends(IMPL, 1)?;
    for _ in 0..3 {
        rig.drive()?;
        assert_eq!((rig.sent()?, rig.full()?.len()), (1, 0), "one request per turn");
    }
    let (lane, text) = rig
        .lanes
        .with_state(|s| s.sent.first().cloned())?
        .ok_or_else(|| anyhow!("nothing sent"))?;
    assert_eq!((lane.as_str(), rig.entry()?.lane.as_deref()), (IMPL, Some(IMPL)));
    assert!(text.contains("PR_BODY: section or head sha missing"), "{text}");
    assert_eq!(rig.early()?.len(), 1, "an unchanged body is not judged again");
    let good = rig.good()?;
    rig.write_body(&good)?;
    rig.turn_ends(IMPL, 2)?;
    rig.drive()?;
    assert_eq!(rig.full()?, vec![good]);
    assert_eq!((rig.events("pr-body-gate-fail")?, rig.events("checks-fail")?), (1, 0));
    assert!(rig.entry()?.workflow.body_gate.is_none());
    Ok(())
}

#[test]
fn requests_stop_at_the_limit_and_the_owner_can_start_them_again() -> Result<()> {
    let rig = Rig::gated("limit")?;
    for turn in 0..=i64::from(MAX_REQUESTS) {
        rig.turn_ends(IMPL, turn)?;
        rig.drive()?;
    }
    for _ in 0..3 {
        rig.drive()?;
    }
    assert_eq!(rig.sent()?, usize::try_from(MAX_REQUESTS)?);
    assert_eq!((rig.full()?.len(), rig.events("spawn-fix")?), (0, 0));
    let ask = rig.only_ask()?;
    assert!(ask.question.contains("core/pr-body"), "{}", ask.question);
    let round = rig.entry()?.round;
    rig.svc.answer_ask(&ask.id, RETRY_BODY_OPTION, "owner")?;
    rig.drive()?;
    assert_eq!((rig.events("spawn-fix")?, rig.entry()?.round), (1, round));
    Ok(())
}

#[test]
fn a_request_with_a_private_name_does_not_go_to_a_lane_of_a_cloud_repo_and_is_not_told_as_sent() -> Result<()> {
    for enabled in [true, false] {
        let rig = Rig::gated("private-request")?;
        let mut cfg = (*rig.svc.read_cfg()?).clone();
        cfg.cloud.enabled = enabled;
        cfg.cloud.repos = vec!["demo".into()];
        cfg.repo
            .values_mut()
            .for_each(|r| r.private_names = vec!["your turn ended".into()]);
        rig.svc.replace_config(cfg)?;
        rig.turn_ends(IMPL, 1)?;
        let driven = rig.drive()?;
        assert_eq!(acted(&driven, "could not ask lane"), enabled, "{driven:?}");
        let arrived = usize::from(!enabled);
        assert_eq!((rig.sent()?, rig.events("pr-body-asked")?), (arrived, arrived));
    }
    Ok(())
}

#[test]
fn a_gone_or_silent_lane_is_replaced_by_one_that_only_corrects_the_body() -> Result<()> {
    for silent in [false, true] {
        let rig = Rig::gated("body-lane")?;
        if silent {
            rig.turn_ends(IMPL, 1)?;
            rig.drive()?;
            rig.edit(|e| {
                if let Some(ask) = e.workflow.body_gate.as_mut().and_then(|g| g.asked.as_mut()) {
                    ask.sent_at = 0;
                }
            })?;
        } else {
            rig.lanes.finish_lane(IMPL, 1, "crashed")?;
        }
        rig.drive()?;
        assert_eq!(rig.entry()?.lane.as_deref(), Some(FIX), "silent={silent}");
        let prompt = rig.prompt()?;
        assert!(
            prompt.contains("Correct only the body") && prompt.contains("PR_BODY:"),
            "{prompt}"
        );
        assert_eq!((rig.full()?.len(), rig.entry()?.round), (0, 0));
        let good = rig.good()?;
        rig.write_body(&good)?;
        rig.turn_ends(FIX, 5)?;
        rig.drive()?;
        assert_eq!(rig.full()?, vec![good], "the same head is checked with the new body");
        assert_eq!(rig.events("checks-fail")?, 0);
    }
    Ok(())
}

#[test]
fn a_busy_host_delays_the_check_until_the_new_body_is_published() -> Result<()> {
    let rig = Rig::gated("busy")?;
    let good = rig.good()?;
    rig.write_body(&good)?;
    rig.host.with_state(|s| s.busy_update_pr = 1)?;
    rig.turn_ends(IMPL, 1)?;
    for _ in 0..2 {
        rig.drive()?;
        assert_eq!((rig.full()?.len(), rig.events("pr-body-sync-failed")?), (0, 1));
    }
    assert!(
        rig.tree.dir.join(path(Need::PrBody)).exists(),
        "the body is kept for the next try"
    );
    rig.edit(|e| e.workflow.body_gate_for(2).push_at = 0)?;
    rig.drive()?;
    assert_eq!(rig.full()?, vec![good]);
    Ok(())
}

#[test]
fn a_lasting_update_error_stops_at_the_limit_and_asks_once() -> Result<()> {
    let rig = Rig::gated("lasting")?;
    rig.write_body(&rig.good()?)?;
    rig.host.with_state(|s| s.busy_update_pr = u32::MAX)?;
    rig.turn_ends(IMPL, 1)?;
    for _ in 0..MAX_PUSHES + 3 {
        rig.drive()?;
        rig.edit(|e| {
            if let Some(gate) = e.workflow.body_gate.as_mut() {
                gate.push_at = 0;
            }
        })?;
    }
    assert_eq!(rig.events("pr-body-sync-failed")?, usize::try_from(MAX_PUSHES)?);
    assert_eq!(rig.full()?.len(), 0);
    let ask = rig.only_ask()?;
    assert!(ask.question.contains("HTTP 503"), "{}", ask.question);
    rig.host.with_state(|s| s.busy_update_pr = 0)?;
    rig.svc.answer_ask(&ask.id, RETRY_BODY_OPTION, "owner")?;
    rig.drive()?;
    assert_eq!(rig.full()?, vec![rig.good()?]);
    Ok(())
}

#[test]
fn a_host_error_in_the_early_gate_is_no_failed_check() -> Result<()> {
    let rig = Rig::gated("host-error")?;
    std::fs::write(rig.tree.dir.join("host-down"), "")?;
    rig.turn_ends(IMPL, 1)?;
    rig.drive()?;
    assert_eq!((rig.sent()?, rig.full()?.len()), (0, 1), "the full check decides");
    assert_eq!((rig.events("pr-body-gate-fail")?, rig.events("checks-fail")?), (0, 0));
    assert!(rig.events("pr-body-gate-error")? > 0);
    assert_eq!(rig.entry()?.failed_heads, Vec::<String>::new());
    Ok(())
}

#[test]
fn a_repo_without_the_gate_checks_the_old_way() -> Result<()> {
    let rig = Rig::new("ungated", ProviderKind::Anvil, None)?;
    rig.host.create_pr("Widget", "Fixes #1", "drover/issue-1", "staging")?;
    rig.write_body("Fixes #1\n\nnew words")?;
    rig.host.with_state(|s| s.busy_update_pr = 1)?;
    rig.turn_ends(IMPL, 1)?;
    rig.drive()?;
    assert_eq!((rig.sent()?, rig.early()?.len()), (0, 0));
    assert_eq!(rig.full()?, vec!["Fixes #1".to_string()]);
    Ok(())
}
