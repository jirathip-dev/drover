use super::liveness::{acct, backdate};
use super::update::{git, init_git_fixture, push_change};
use super::{acted, entry, finish, service_on, set_pr_head};
use crate::config::cloud::CloudConfig;
use crate::config::{Config, ProviderKind, RepoConfig};
use crate::db::Store;
use crate::drive::GitWorktreeManager;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::liveness::RETRY_LANE_OPTION;
use crate::model::{EventRecord, IssueStage, RETRY_IMPL_OPTION};
use crate::service::DroverService;
use crate::shed::{FakeLaneRunner, LaneRunner, SpawnSpec};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

mod close;
mod late;
mod room;
mod slots;
mod told;

const LANE: &str = "drv-demo-1-impl";

struct Rig {
    tmp: crate::scratch::ScratchDir,
    svc: DroverService,
    host: FakeHost,
    lanes: Arc<FakeLaneRunner>,
}

impl Rig {
    fn new(tag: &str, provider: ProviderKind, enabled: bool, change: impl Fn(&mut RepoConfig)) -> Result<Self> {
        let lanes = Arc::new(FakeLaneRunner::new());
        Self::on(tag, provider, enabled, change, lanes.clone(), lanes)
    }

    fn on(
        tag: &str,
        provider: ProviderKind,
        enabled: bool,
        change: impl Fn(&mut RepoConfig),
        lanes: Arc<FakeLaneRunner>,
        runner: Arc<dyn LaneRunner>,
    ) -> Result<Self> {
        let (tmp, seed, work, cfg) = init_git_fixture(&format!("cloud-{tag}"))?;
        push_change(&seed, "staging", "", "file", "base")?;
        let mut repo = RepoConfig {
            provider,
            slug: "example/demo".into(),
            check_cmd: Some("true".into()),
            private_names: vec!["SecretClient".into()],
            ..cfg
        };
        change(&mut repo);
        let cfg = Config {
            repo: BTreeMap::from([("demo".to_string(), repo)]),
            cloud: CloudConfig {
                enabled,
                repos: vec!["demo".into()],
                ..CloudConfig::default()
            },
            ..Config::default()
        };
        let host = FakeHost::new();
        let worktrees = Arc::new(GitWorktreeManager { work_dir: work });
        let svc = service_on(cfg, Store::open_memory()?, runner, worktrees, &host);
        Ok(Self { tmp, svc, host, lanes })
    }

    fn queue(&self, body: &str) -> Result<()> {
        let issue = self.host.create_issue("Add notes", body, &[])?.number;
        self.svc.queue_add("demo", issue, "test")?;
        Ok(())
    }

    fn tick(&self) -> Result<Vec<crate::drive::DriveReport>> {
        self.svc.drive_now(Some("demo"), "test")
    }

    fn in_cloud(&self) -> Result<Vec<(SpawnSpec, String)>> {
        self.lanes.with_state(|s| s.cloud_spawned.clone())
    }

    fn last(&self) -> Result<SpawnSpec> {
        let last = self.lanes.with_state(|s| s.spawned.last().cloned())?;
        last.context("no lane was spawned")
    }

    fn answer(&self, option: &str) -> Result<()> {
        let asks = self.svc.list_asks(Some("demo"), true)?;
        self.svc
            .answer_ask(&asks.first().context("no ask")?.id, option, "owner")?;
        Ok(())
    }

    fn events(&self, kind: &str) -> Result<Vec<EventRecord>> {
        let all = self.svc.list_events(Some("demo"), None, &[], 200)?;
        Ok(all.into_iter().filter(|e| e.kind == kind).collect())
    }
}

fn commit(cwd: &Path, text: &str) -> Result<()> {
    std::fs::write(cwd.join("notes.md"), text)?;
    git(cwd, &["add", "-A"])?;
    git(cwd, &["commit", "-q", "-m", "notes"])?;
    Ok(())
}

fn drover_pushes_and_opens_the_pr(provider: ProviderKind) -> Result<()> {
    let rig = Rig::new(provider.as_str(), provider, true, |r| r.account = Some("work".into()))?;
    rig.queue("AC: notes")?;
    assert!(acted(&rig.tick()?, "spawned impl lane"));
    let started = rig.in_cloud()?;
    let [(spec, upstream)] = started.as_slice() else {
        anyhow::bail!("expected one cloud lane: {started:?}");
    };
    assert_eq!(upstream, "refs/remotes/origin/staging");
    assert!(spec.env.is_empty(), "private names stay here: {:?}", spec.env);
    assert_eq!(spec.account.as_deref(), Some("work"));
    assert!(spec.prompt.contains("throwaway cloud machine") && !spec.prompt.contains("push -u"));
    assert!(spec.prompt.contains("write `Refs #"));
    let spawned = rig.events("spawn-impl")?;
    assert!(spawned.iter().all(|e| e.data.get("cloud").is_some()), "{spawned:?}");

    commit(&spec.cwd, "text\n")?;
    let said = "Done.\nDROVER PR BODY START\nFixes #1\n\nAdds notes.\nDROVER PR BODY END";
    finish(&rig.lanes, LANE, said)?;
    rig.lanes.with_state(|s| s.fail_close = true)?;
    assert!(acted(&rig.tick()?, "could not be closed yet"));
    assert_eq!(entry(&rig.svc, 1)?.lane.as_deref(), Some(LANE));
    rig.lanes.with_state(|s| s.fail_close = false)?;
    rig.tick()?;
    let prs = rig.host.list_open_prs()?;
    let [pr] = prs.as_slice() else {
        anyhow::bail!("expected one PR: {prs:?}");
    };
    assert_eq!(pr.body, "Fixes #1\n\nAdds notes.");
    assert_eq!(
        git(&rig.tmp.join("origin.git"), &["rev-parse", "drover/issue-1"])?,
        git(&spec.cwd, &["rev-parse", "HEAD"])?
    );
    Ok(())
}

#[test]
fn a_finished_cloud_lane_gets_its_pr_from_drover_on_anvil() -> Result<()> {
    drover_pushes_and_opens_the_pr(ProviderKind::Anvil)
}

#[test]
fn a_finished_cloud_lane_gets_its_pr_from_drover_on_github() -> Result<()> {
    drover_pushes_and_opens_the_pr(ProviderKind::Github)
}

#[test]
fn a_finished_cloud_lane_gets_its_pr_from_drover_on_azure() -> Result<()> {
    drover_pushes_and_opens_the_pr(ProviderKind::Azure)
}

#[test]
fn a_lane_that_may_not_leave_or_did_not_start_runs_here_as_before() -> Result<()> {
    let plain = Rig::new("off", ProviderKind::Anvil, false, |_| {})?;
    plain.queue("AC: notes")?;
    plain.tick()?;
    let local = plain.last()?;
    assert!(plain.in_cloud()?.is_empty() && plain.events("cloud-fallback")?.is_empty());

    let failed = Rig::new("fail", ProviderKind::Anvil, true, |_| {})?;
    failed.queue("AC: notes")?;
    failed
        .lanes
        .with_state(|s| s.cloud_error = Some("no VM for SecretClient".into()))?;
    failed.tick()?;
    let here = failed.last()?;
    let given = |mut env: BTreeMap<String, String>| {
        let own = env.remove("DROVER_SCRATCH");
        (own.is_some_and(|dir| dir.ends_with("demo/scratch-issue-1")), env)
    };
    assert_eq!(here.prompt, local.prompt);
    assert_eq!(given(here.env), (true, given(local.env).1));
    let told = failed.events("cloud-fallback")?;
    let reason = told.first().and_then(|e| e.data.get("reason")).map(ToString::to_string);
    let reason = reason.context("no reason")?;
    assert!(reason.contains("no VM") && !reason.contains("SecretClient"), "{reason}");

    let named = Rig::new("named", ProviderKind::Anvil, true, |_| {})?;
    named.queue("for SecretClient")?;
    named.tick()?;
    assert!(named.in_cloud()?.is_empty() && named.last()?.prompt.contains("SecretClient"));
    assert_eq!(named.events("cloud-fallback")?.len(), 1);
    Ok(())
}

#[test]
fn a_cloud_lane_without_a_result_is_retried_here() -> Result<()> {
    let rig = Rig::new("retry", ProviderKind::Anvil, true, |_| {})?;
    rig.queue("AC: notes")?;
    rig.tick()?;
    assert!(entry(&rig.svc, 1)?.workflow.cloud_lane);
    assert!(!format!("{:?}", rig.in_cloud()?).contains("DROVER_SCRATCH"));
    finish(&rig.lanes, LANE, "npx: command not found")?;
    rig.tick()?;
    rig.svc.with_store(|s| {
        let mut e = s.queue_get("demo", 1)?.context("no entry")?;
        e.workflow.impl_retry_after = None;
        s.queue_upsert(&e)
    })?;
    rig.tick()?;
    let now = entry(&rig.svc, 1)?;
    assert_eq!((now.stage, now.workflow.cloud_lane), (IssueStage::Impl, false));
    assert_eq!(
        (rig.in_cloud()?.len(), rig.last()?.prompt.contains("cloud")),
        (1, false)
    );
    Ok(())
}

#[test]
fn a_pr_body_joined_to_an_earlier_message_reaches_the_pr_and_a_missing_one_is_reported() -> Result<()> {
    let body = "DROVER PR BODY START\nFixes #1\n\nAdds notes.\nDROVER PR BODY END";
    let joined = format!("All tests pass.{body}");
    let whole = vec!["All tests pass.".to_string(), body.to_string(), "Bye.".to_string()];
    let want = "Fixes #1\n\nAdds notes.";
    for (tag, text, messages, want) in [
        ("joined", joined.as_str(), Vec::new(), want),
        ("messages", "cut off", whole, want),
        ("no-body", "Done.", vec!["Done.".to_string()], "Fixes #1"),
    ] {
        let rig = Rig::new(tag, ProviderKind::Anvil, true, |_| {})?;
        rig.queue("AC: notes")?;
        rig.tick()?;
        commit(&rig.last()?.cwd, "text\n")?;
        rig.lanes.with_state(|s| s.messages.insert(LANE.into(), messages))?;
        finish(&rig.lanes, LANE, text)?;
        let missing = acted(&rig.tick()?, "gave no PR body");
        assert_eq!(missing, tag == "no-body", "{tag}");
        let prs = rig.host.list_open_prs()?;
        assert_eq!(prs.first().map(|p| p.body.as_str()), Some(want), "{tag}");
    }
    Ok(())
}

fn link_the_vm_commits(tag: &str, linked: &str, target: &str) -> Result<()> {
    let rig = Rig::new(tag, ProviderKind::Anvil, true, |_| {})?;
    rig.host.with_state(|s| s.origin = Some(rig.tmp.join("origin.git")))?;
    rig.queue("AC: notes")?;
    rig.tick()?;
    let cwd = rig.last()?.cwd;
    let outside = rig.tmp.join("host");
    std::fs::create_dir_all(&outside)?;
    let secret = outside.join("pr-body.md");
    std::fs::write(&secret, "## For humans\nhost only")?;
    let link = cwd.join(linked);
    std::fs::create_dir_all(link.parent().context("no folder")?)?;
    std::os::unix::fs::symlink(outside.join(target), &link)?;
    git(&cwd, &["add", "-f", "-A"])?;
    commit(&cwd, "text\n")?;
    let said = "DROVER PR BODY START\nFixes #1 text\nDROVER PR BODY END";
    finish(&rig.lanes, LANE, said)?;
    let refused = acted(&rig.tick()?, "link out of the worktree");
    assert_eq!(refused, linked.starts_with(".drover"), "{linked}");
    for _ in 0..3 {
        rig.tick()?;
    }
    let checked = rig.events("checks-pass")?.len();
    assert_eq!(checked, 1, "{linked}: {:?}", rig.svc.recent_events(Some("demo"), 50)?);
    let prs = rig.host.list_open_prs()?;
    let body = prs.first().map(|p| p.body.as_str());
    let want = if refused { "Fixes #1" } else { "Fixes #1 text" };
    assert_eq!(body, Some(want), "{linked}");
    assert_eq!(std::fs::read_to_string(&secret)?, "## For humans\nhost only");
    assert_eq!(std::fs::read_dir(&outside)?.count(), 1, "{linked} made a host file");
    Ok(())
}

#[test]
fn a_link_the_vm_committed_never_becomes_the_pr_body() -> Result<()> {
    link_the_vm_commits("link", ".drover/pr-body.md", "pr-body.md")?;
    link_the_vm_commits("link-dir", ".drover", "")?;
    link_the_vm_commits("link-gate", "target/gatekeeper", "")
}

#[test]
fn a_leak_fixed_by_a_local_retry_is_not_put_to_the_next_fix_lane() -> Result<()> {
    let rig = Rig::new("leak", ProviderKind::Anvil, true, |_| {})?;
    rig.queue("AC: notes")?;
    rig.tick()?;
    let cwd = rig.last()?.cwd;
    commit(&cwd, "for SecretClient\n")?;
    finish(&rig.lanes, LANE, "Done.")?;
    assert!(acted(&rig.tick()?, "blocked push"));
    rig.answer(RETRY_IMPL_OPTION)?;
    rig.tick()?;
    assert_eq!(rig.in_cloud()?.len(), 1, "the owner's retry runs here");
    let retry = rig.last()?.prompt;
    assert!(retry.contains("Leak scan findings") && retry.contains("git push --force-with-lease"));
    assert!(!retry.contains("Drover replaces the pushed branch"));

    let publish = |text: &str| -> Result<String> {
        git(&cwd, &["reset", "-q", "--soft", "origin/staging"])?;
        commit(&cwd, text)?;
        git(&cwd, &["push", "-q", "-f", "origin", "HEAD:refs/heads/drover/issue-1"])?;
        git(&cwd, &["rev-parse", "HEAD"])
    };
    let leaky = publish("SecretClient again\n")?;
    let pr = rig
        .host
        .create_pr("Add notes", "Fixes #1", "drover/issue-1", "staging")?;
    set_pr_head(&rig.host, pr.number, &leaky)?;
    finish(&rig.lanes, LANE, "done")?;
    rig.tick()?;
    assert!(!entry(&rig.svc, 1)?.workflow.notes.is_empty(), "it still leaks");
    for _ in 0..4 {
        rig.tick()?;
    }
    let fix = rig.last()?;
    assert!(fix.role == "fix" && fix.prompt.contains("Leak scan findings"));
    finish(&rig.lanes, &fix.name, "could not")?;
    for _ in 0..4 {
        rig.tick()?;
    }
    for kind in ["checks-pass", "spawn-review", "merged"] {
        assert_eq!(rig.events(kind)?.len(), 0, "{kind} with a leaking branch");
    }

    set_pr_head(&rig.host, pr.number, &publish("for a client\n")?)?;
    finish(&rig.lanes, &rig.last()?.name, "done")?;
    assert!(acted(&rig.tick()?, "is clean now"));
    assert!(entry(&rig.svc, 1)?.workflow.notes.is_empty());

    push_change(&rig.tmp.join("seed"), "staging", "", "notes.md", "theirs")?;
    rig.host.with_state(|s| {
        if let Some(pr) = s.prs.get_mut(&pr.number) {
            pr.mergeable = false;
        }
    })?;
    for _ in 0..4 {
        rig.tick()?;
    }
    let fix = rig.last()?;
    assert_eq!(fix.role, "fix");
    assert!(!fix.prompt.contains("Leak scan findings"), "{}", fix.prompt);
    Ok(())
}

fn pinned(tag: &str) -> Result<Rig> {
    let rig = Rig::new(tag, ProviderKind::Anvil, true, |r| {
        r.account = Some("work".into());
        r.max_rounds = 1;
    })?;
    rig.queue("AC: notes")?;
    Ok(rig)
}

fn limit(rig: &Rig, account: &str) -> Result<()> {
    rig.lanes.with_state(|s| {
        s.accounts.insert(
            "claude".into(),
            vec![acct("work", "at_limit"), acct("bob", "signed_in")],
        );
        if let Some(lane) = s.lanes.get_mut(LANE) {
            (lane.state, lane.account) = ("rate-limited".into(), Some(account.into()));
        }
    })
}

#[test]
fn a_cloud_lane_starts_on_the_account_drover_rotated_to() -> Result<()> {
    let rig = pinned("rotated")?;
    rig.svc.with_store(|s| s.set_active_account("claude", "alice"))?;
    rig.tick()?;
    let started = rig.in_cloud()?;
    assert_eq!(started.first().and_then(|(s, _)| s.account.as_deref()), Some("alice"));

    let free = Rig::new("unpinned", ProviderKind::Anvil, true, |_| {})?;
    free.queue("AC: notes")?;
    free.svc.with_store(|s| s.set_active_account("claude", "alice"))?;
    free.tick()?;
    let started = free.in_cloud()?;
    assert_eq!(
        started.first().map(|(s, _)| s.account.clone()),
        Some(None),
        "Shed picks"
    );
    limit(&free, "work")?;
    assert!(!acted(&free.tick()?, "rotated"), "Shed changes the account itself");
    Ok(())
}

#[test]
fn a_rate_limited_cloud_lane_with_a_pinned_account_goes_on_here_once_it_closed() -> Result<()> {
    let rig = pinned("limited")?;
    rig.tick()?;
    limit(&rig, "work")?;
    rig.lanes.with_state(|s| s.fail_close = true)?;
    let held = rig.tick()?;
    assert!(
        acted(&held, "could not be closed yet") && !acted(&held, "rotated"),
        "{held:?}"
    );
    assert_eq!(entry(&rig.svc, 1)?.lane.as_deref(), Some(LANE));
    assert_eq!(rig.events("account-rotated")?.len(), 0);

    rig.lanes.with_state(|s| s.fail_close = false)?;
    assert!(acted(&rig.tick()?, "rotated claude to account bob"));
    assert_eq!(rig.last()?.account.as_deref(), Some("bob"));
    assert_eq!(
        (rig.in_cloud()?.len(), entry(&rig.svc, 1)?.workflow.cloud_lane),
        (1, false)
    );
    Ok(())
}

#[test]
fn a_stalled_cloud_lane_stays_tracked_until_it_closed() -> Result<()> {
    for (rounds, tag, done) in [(1, "stall", "closed for respawn"), (0, "escalate", "escalated ask")] {
        let rig = Rig::new(tag, ProviderKind::Anvil, true, |r| r.max_rounds = rounds)?;
        rig.queue("AC: notes")?;
        rig.tick()?;
        rig.tick()?;
        backdate(&rig.svc, 1300)?;
        assert!(acted(&rig.tick()?, "nudged"), "{tag}");
        backdate(&rig.svc, 1300)?;
        rig.lanes.with_state(|s| s.fail_close = true)?;
        for _ in 0..2 {
            let held = rig.tick()?;
            assert!(
                acted(&held, "could not be closed yet") && !acted(&held, done),
                "{tag}: {held:?}"
            );
            assert_eq!(entry(&rig.svc, 1)?.lane.as_deref(), Some(LANE), "{tag}");
        }
        assert_eq!(rig.lanes.with_state(|s| s.spawned.len())?, 1, "{tag}");
        assert_eq!(rig.svc.list_asks(Some("demo"), true)?.len(), 0, "{tag}");

        rig.lanes.with_state(|s| s.fail_close = false)?;
        assert!(acted(&rig.tick()?, done), "{tag}");
        if rounds == 0 {
            assert_eq!(entry(&rig.svc, 1)?.lane, None);
            rig.answer(RETRY_LANE_OPTION)?;
            rig.tick()?;
        }
        let spawned = rig.lanes.with_state(|s| s.spawned.len())?;
        assert_eq!(
            (spawned, rig.in_cloud()?.len()),
            (2, 1),
            "{tag}: the next one runs here"
        );
    }
    Ok(())
}
