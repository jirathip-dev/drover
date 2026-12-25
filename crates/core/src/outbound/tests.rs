use super::provider::{Remote, ResultState, Transport};
use super::worker::{verified, Evidence};
use super::*;
use crate::config::outbound::{Linux, Provider, Route};
use crate::config::{Config, MirrorConfig, ProviderKind, RepoConfig};
use crate::db::outbound::{Check, Delivery, MirrorTip, MIRROR_RECEIPT_TTL_SECS};
use crate::db::Store;
use crate::service::DroverService;
use anyhow::Context;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::VecDeque;

mod same_tree;

const SHA: &str = "123456789abcdef0123456789abcdef012345678";
const OTHER: &str = "0000000000000000000000000000000000000001";
const FORGE: &str = "git@github.com:example/demo.git";

fn route() -> Route {
    Route {
        enabled: true,
        provider: Provider::Github,
        project: "example/demo".into(),
        publish_checks: true,
        linux: None,
    }
}

fn github() -> Linux {
    Linux {
        workflow: "pilot.yml".into(),
        daily_limit: 1,
    }
}

fn repo(r: Route) -> Result<RepoConfig> {
    Ok(RepoConfig {
        provider: ProviderKind::Anvil,
        slug: "demo".into(),
        batch_mirrors: true,
        integration: "staging".into(),
        outbound_ci: Some(r),
        mirror: vec![serde_json::from_value::<MirrorConfig>(
            json!({"remote_url":FORGE,"branch":"*"}),
        )?],
        ..Default::default()
    })
}

fn config(cfg: RepoConfig) -> Config {
    Config {
        state_db: VALIDATED_DB.into(),
        repo: [("demo".into(), cfg)].into(),
        ..Default::default()
    }
}

const VALIDATED_DB: &str = "/srv/drover/state.db";

fn open(cfg: Config) -> Result<DroverService> {
    DroverService::open(Config {
        state_db: ":memory:".into(),
        ..cfg
    })
}

fn service(r: Route) -> Result<DroverService> {
    let cfg = config(repo(r)?);
    cfg.validate()?;
    open(cfg)
}

fn mirror(s: &DroverService, sha: &str, scan: bool) -> Result<()> {
    s.append_event(
        "demo",
        None,
        "mirror-pushed",
        "daemon",
        &json!({"sha":sha,"remote_url":FORGE,"branch":"staging","leak_check":scan}),
    )
}

fn gate(s: &DroverService, sha: &str, ok: bool) -> Result<()> {
    s.append_event(
        "demo",
        Some(1),
        if ok { "checks-pass" } else { "checks-fail" },
        "daemon",
        &json!({"head_sha":sha,"pr":11,"tail":"sensitive data"}),
    )
}

fn own(passed: bool) -> Check {
    Check {
        seq: 1,
        passed,
        head: SHA.into(),
    }
}

fn checks(sha: &str, state: &str) -> Value {
    json!([{"repo":"demo","name":"drover/checks","state":state,"sha":sha,"summary":"private text"}])
}

struct Source<'a>(&'a str, &'a str);
impl Evidence for Source<'_> {
    fn head(&self, _: &RepoConfig) -> Option<String> {
        Some(self.0.into())
    }
    fn checks(&self, _: &RepoConfig, sha: &str) -> Result<Value> {
        Ok(checks(sha, self.1))
    }
}

fn tip(sha: &str) -> Value {
    json!({"ref":"refs/heads/staging","object":{"type":"commit","sha":sha}})
}

#[derive(Default)]
struct Script {
    replies: RefCell<VecDeque<Value>>,
    posts: RefCell<Vec<(Provider, String, Value)>>,
}

impl Script {
    fn new(values: impl IntoIterator<Item = Value>) -> Self {
        Self {
            replies: RefCell::new(values.into_iter().collect()),
            ..Default::default()
        }
    }
}

impl Transport for Script {
    fn send(&self, provider: Provider, path: &str, body: Option<Value>) -> Result<Value> {
        if let Some(b) = body {
            self.posts.borrow_mut().push((provider, path.into(), b));
        }
        self.replies.borrow_mut().pop_front().context("no more network replies")
    }
}

#[test]
fn disabled_and_paused_never_contact_either_forge() -> Result<()> {
    for (enabled, paused) in [(false, false), (true, true)] {
        let mut cfg = repo(Route { enabled, ..route() })?;
        cfg.paused = paused;
        let s = open(config(cfg))?;
        gate(&s, SHA, true)?;
        mirror(&s, SHA, true)?;
        s.outbound_pass(&Source(SHA, "pass"), &Script::default())?;
    }
    let r: Route = serde_json::from_value(json!({"provider":"github","project":"example/demo"}))?;
    assert!(!r.enabled && r.linux.is_none() && !r.publish_checks);
    assert!(
        serde_json::from_value::<Route>(json!({"provider":"github","project":"example/demo","command":"echo"}))
            .is_err()
    );
    Ok(())
}

#[test]
fn accepts_only_explicit_protected_mirror_destinations() -> Result<()> {
    let cfg = repo(route())?;
    config(cfg.clone()).validate()?;
    for (url, branch, scan) in [
        ("ssh://git@github.com.bad/example/demo", "*", true),
        ("https://github.com/example/demo?x", "*", true),
        (FORGE, "main", true),
        (FORGE, "*", false),
    ] {
        let mut c = cfg.clone();
        let m = c.mirror.first_mut().context("mirror")?;
        m.remote_url = url.into();
        m.leak_check = scan;
        m.branch = branch.into();
        assert!(config(c).validate().is_err());
    }
    let mut c = config(cfg.clone());
    c.mirror_push_secs = 0;
    assert!(c.validate().is_err());
    let mut c = cfg.clone();
    c.batch_mirrors = false;
    assert!(config(c).validate().is_err());
    let mut c = cfg.clone();
    c.mirror.extend(cfg.mirror);
    assert!(config(c).validate().is_err());
    Ok(())
}

#[test]
fn linux_budget_and_job_are_not_arbitrary_commands() -> Result<()> {
    for (job, budget) in [
        ("pilot.yml", 0),
        ("pilot.yml", 25),
        ("../x.yml", 1),
        ("-bad.yml", 1),
        ("test.sh", 1),
        ("x;echo.yml", 4),
    ] {
        let r = Route {
            linux: Some(Linux {
                workflow: job.into(),
                daily_limit: budget,
            }),
            ..route()
        };
        assert!(config(repo(r)?).validate().is_err());
    }
    let mut cfg = repo(Route {
        linux: Some(github()),
        ..route()
    })?;
    cfg.integration = "main".into();
    assert!(config(cfg).validate().is_err());
    assert!(!commit("short") && !commit(&"0".repeat(40)));
    Ok(())
}

#[test]
fn no_status_for_squash_missing_mirror_old_tip_or_unscanned_push() -> Result<()> {
    let s = service(route())?;
    let script = Script::new([tip(OTHER)]);
    let src = Source(SHA, "pass");
    gate(&s, OTHER, true)?;
    s.outbound_pass(&src, &script)?;
    mirror(&s, SHA, true)?;
    s.outbound_pass(&src, &script)?;
    gate(&s, SHA, true)?;
    mirror(&s, SHA, false)?;
    s.outbound_pass(&src, &script)?;
    mirror(&s, OTHER, true)?;
    s.outbound_pass(&src, &script)?;
    assert_eq!(script.replies.borrow().len(), 1);
    mirror(&s, SHA, true)?;
    assert!(s.outbound_pass(&src, &script).is_err());
    assert!(script.replies.borrow().is_empty());
    assert!(script.posts.borrow().is_empty());
    Ok(())
}

#[test]
fn requires_anvil_evidence_for_same_repository_and_head() -> Result<()> {
    let s = service(route())?;
    mirror(&s, SHA, true)?;
    gate(&s, SHA, true)?;
    let script = Script::new([tip(SHA)]);
    assert!(s.outbound_pass(&Source(SHA, "fail"), &script).is_err());
    assert!(script.posts.borrow().is_empty());
    assert!(!verified(&checks(SHA, "pending"), "demo", SHA, true));
    assert!(!verified(&checks(OTHER, "pass"), "demo", SHA, true));
    assert!(!verified(&checks(SHA, "pass"), "another", SHA, true));
    let mut duplicate = checks(SHA, "pass");
    let row = duplicate.pointer("/0").context("row")?.clone();
    duplicate.as_array_mut().context("array")?.push(row);
    assert!(!verified(&duplicate, "demo", SHA, true));
    Ok(())
}

#[test]
fn publishes_minimal_result_once_and_allows_later_failure() -> Result<()> {
    let s = service(route())?;
    mirror(&s, SHA, true)?;
    for _ in 0..125 {
        s.append_event("demo", None, "other", "daemon", &Value::Null)?;
    }
    gate(&s, SHA, true)?;
    let script = Script::new([
        tip(SHA),
        json!({"id":2,"state":"success","context":"drover/checks"}),
        tip(SHA),
        json!({"id":3,"state":"failure","context":"drover/checks"}),
    ]);
    s.outbound_pass(&Source(SHA, "pass"), &script)?;
    gate(&s, SHA, true)?;
    s.outbound_pass(&Source(SHA, "pass"), &script)?;
    gate(&s, SHA, false)?;
    s.outbound_pass(&Source(SHA, "fail"), &script)?;
    let posts = script.posts.borrow();
    let [(_, path, first), (_, _, second)] = posts.as_slice() else {
        anyhow::bail!("expected exactly two changes")
    };
    assert_eq!(path, &format!("repos/example/demo/statuses/{SHA}"));
    assert_eq!(
        first,
        &json!({"context":"drover/checks","state":"success","description":"Verified checks passed"})
    );
    assert_eq!(second.get("state"), Some(&json!("failure")));
    Ok(())
}
fn linux_delivery(sha: &str) -> Delivery {
    Delivery {
        repo: "demo".into(),
        destination: "project:pilot.yml".into(),
        sha: sha.into(),
        check: None,
    }
}

#[test]
fn reserved_runs_survive_restart_and_duplicate_workers_cannot_enter() -> Result<()> {
    let path = std::env::temp_dir().join(format!("drover-outbound-{}-{}.db", std::process::id(), Store::now_ts()));
    let d = linux_delivery(SHA);
    {
        let db = Store::open(&path)?;
        let peer = Store::open(&path)?;
        assert!(db.reserve_delivery(&d, 800, 2)?);
        assert!(!peer.reserve_delivery(&d, 801, 2)?);
        assert!(!peer.reserve_delivery(&linux_delivery(OTHER), 802, 2)?);
    }
    {
        let reopened = Store::open(&path)?;
        assert_eq!(reopened.active_linux("demo")?, Some((d.clone(), None)));
        assert!(!reopened.reserve_delivery(&d, 86400, 2)?);
        reopened.acknowledge_delivery(&d, 12, None)?;
        assert!(reopened.finish_linux(&d, 13, true, "other").is_err());
        reopened.finish_linux(&d, 12, false, "url")?;
        assert!(!reopened.reserve_delivery(&d, 86401, 2)?);
    }
    std::fs::remove_file(path)?;
    Ok(())
}

#[test]
fn utc_budget_counts_attempts_across_workflow_changes() -> Result<()> {
    let db = Store::open_memory()?;
    let d = linux_delivery(SHA);
    assert!(db.reserve_delivery(&d, 86399, 1)?);
    db.acknowledge_delivery(&d, 2, None)?;
    db.finish_linux(&d, 2, true, "url")?;
    let mut next = linux_delivery(OTHER);
    next.destination = "other".into();
    assert!(!db.reserve_delivery(&next, 86399, 1)?);
    assert!(db.reserve_delivery(&next, 86400, 1)?);
    assert!(!db.reserve_delivery(&linux_delivery(OTHER), 86401, 4)?);
    Ok(())
}

#[test]
fn missing_acknowledgement_never_replays_any_post() -> Result<()> {
    for separate_linux in [false, true] {
        let s = service(Route {
            publish_checks: !separate_linux,
            linux: separate_linux.then(github),
            ..route()
        })?;
        mirror(&s, SHA, true)?;
        gate(&s, SHA, true)?;
        let tr = Script::new([tip(SHA), json!({}), tip(SHA), json!({"id":4,"workflow_run_id":7})]);
        assert!(s.outbound_pass(&Source(SHA, "pass"), &tr).is_err());
        s.outbound_pass(&Source(SHA, "pass"), &tr)?;
        assert!(s.with_read_store(|db| db.outbound_deferred("demo", Store::now_ts()))?);
        assert!(!s.with_read_store(|db| db.outbound_deferred("demo", Store::now_ts() + 301))?);
        assert_eq!(tr.posts.borrow().len(), 1);
        assert_eq!(tr.replies.borrow().len(), 2);
    }
    Ok(())
}

fn run(sha: &str) -> Value {
    json!({"id":8,"run_attempt":1,"event":"workflow_dispatch","head_sha":sha,"head_branch":"staging",
        "repository":{"full_name":"example/demo"},"head_repository":{"full_name":"example/demo"},
        "path":".github/workflows/pilot.yml","status":"completed","conclusion":"success"})
}

fn jobs(step: &str) -> Value {
    json!({"total_count":1,"jobs":[{"run_id":8,"head_sha":SHA,"name":"linux-compat","conclusion":"success",
          "labels":["ubuntu-latest"],"steps":[{"name":"gate","conclusion":step}]}]})
}

fn github_result(tr: &Script) -> Result<ResultState> {
    Remote {
        route: &route(),
        transport: tr,
        branch: "staging",
    }
    .observe(&github(), SHA, 8)
}

#[test]
fn github_does_not_treat_wrong_runs_skips_or_retries_as_a_green_gate() -> Result<()> {
    for (key, value) in [
        ("head_sha", json!(OTHER)),
        ("run_attempt", json!(2)),
        ("id", json!(9)),
        ("event", json!("push")),
        ("path", json!(".github/workflows/other.yml")),
        ("head_branch", json!("main")),
        ("head_repository", json!({"full_name":"other/demo"})),
    ] {
        let mut r = run(SHA);
        r.as_object_mut().context("run")?.insert(key.into(), value);
        assert!(github_result(&Script::new([r, jobs("success")])).is_err());
    }
    assert!(github_result(&Script::new([run(SHA), jobs("skipped")])).is_err());
    let mut cancelled = run(SHA);
    *cancelled.get_mut("conclusion").context("conclusion")? = json!("cancelled");
    assert_eq!(github_result(&Script::new([cancelled]))?, ResultState::Done(false));
    Ok(())
}

#[test]
fn still_observes_started_run_after_the_mirror_moves_and_never_awards_merge_credit() -> Result<()> {
    let s = service(Route {
        publish_checks: false,
        linux: Some(github()),
        ..route()
    })?;
    mirror(&s, SHA, true)?;
    let tr = Script::new([tip(SHA), json!({"workflow_run_id":8}), run(SHA), jobs("success")]);
    s.outbound_pass(&Source(SHA, "pass"), &tr)?;
    let active = s.with_read_store(|db| db.active_linux("demo"))?.context("pending")?;
    assert_eq!(active.1, Some(8));
    mirror(&s, OTHER, true)?;
    s.outbound_pass(&Source(OTHER, "pass"), &tr)?;
    s.outbound_pass(&Source(OTHER, "pass"), &tr)?;
    assert!(s.with_read_store(|db| db.active_linux("demo"))?.is_none());
    assert!(s.with_read_store(|db| db.checked_event("demo", SHA))?.is_none());
    let events = s.with_read_store(|db| db.events_of_kinds("demo", &["outbound-ci"]))?;
    let last = events.last().context("event")?;
    assert_eq!(last.data.get("sha"), Some(&json!(SHA)));
    assert_eq!(
        last.data.get("log_url"),
        Some(&json!("https://github.com/example/demo/actions/runs/8"))
    );
    assert_eq!(last.data.get("passed"), Some(&json!(true)));
    assert_eq!(
        *tr.posts.borrow(),
        vec![(
            Provider::Github,
            "repos/example/demo/actions/workflows/pilot.yml/dispatches".into(),
            json!({"ref":"staging","inputs":{"expected_sha":SHA}})
        )]
    );
    Ok(())
}

fn azure_route() -> Route {
    Route {
        project: "org/project/demo".into(),
        provider: Provider::Azure,
        linux: Some(Linux {
            workflow: "7".into(),
            daily_limit: 2,
        }),
        ..route()
    }
}

#[test]
fn github_outage_cools_only_its_route_while_azure_finishes_once() -> Result<()> {
    use std::cell::Cell;
    #[derive(Default)]
    struct Outage {
        github: Cell<u32>,
        azure: Cell<u32>,
    }
    impl Transport for Outage {
        fn send(&self, provider: Provider, _: &str, body: Option<Value>) -> Result<Value> {
            match provider {
                Provider::Github => {
                    self.github.set(self.github.get() + 1);
                    anyhow::bail!("offline")
                }
                Provider::Azure if body.is_none() => {
                    Ok(json!({"value":[{"name":"refs/heads/staging","objectId":SHA}]}))
                }
                Provider::Azure => {
                    self.azure.set(self.azure.get() + 1);
                    Ok(json!({"id":7,"state":"succeeded","context":{"name":"checks","genre":"drover"}}))
                }
            }
        }
    }
    let mut cfg = config(repo(route())?);
    let mut az = repo(Route {
        linux: None,
        ..azure_route()
    })?;
    let url = "git@ssh.dev.azure.com:v3/org/project/demo";
    az.mirror.first_mut().context("mirror")?.remote_url = url.into();
    cfg.repo.insert("second".into(), az);
    cfg.validate()?;
    let svc = open(cfg)?;
    mirror(&svc, SHA, true)?;
    gate(&svc, SHA, true)?;
    svc.append_event(
        "second",
        None,
        "mirror-pushed",
        "daemon",
        &json!({"sha":SHA,"remote_url":url,"branch":"staging","leak_check":true}),
    )?;
    svc.append_event(
        "second",
        Some(1),
        "checks-pass",
        "daemon",
        &json!({"pr":11,"head_sha":SHA}),
    )?;
    let outage = Outage::default();
    let local = Source(SHA, "pass");
    assert!(svc.outbound_pass(&local, &outage).is_err());
    svc.outbound_pass(&local, &outage)?;
    assert_eq!((outage.github.get(), outage.azure.get()), (1, 1));
    Ok(())
}

fn azure_run() -> Value {
    json!({"id":13,"pipeline":{"id":7},"templateParameters":{"expected_sha":SHA},"state":"completed","result":"succeeded",
        "resources":{"repositories":{"self":{"refName":"refs/heads/staging","version":SHA}}}})
}

fn build() -> Value {
    json!({"id":13,"sourceVersion":SHA,"sourceBranch":"refs/heads/staging","repository":{"name":"demo","type":"TfsGit"},"definition":{"id":7}})
}

fn timeline(parent: &str) -> Value {
    json!({"records":[{"type":"Job","name":"linux-compat","id":"job1","result":"succeeded","attempt":1},
        {"type":"Task","parentId":parent,"name":"gate","result":"succeeded","attempt":1}]})
}

#[test]
fn each_adapter_validates_its_project_and_acknowledgement() -> Result<()> {
    let github = route();
    let azure = azure_route();
    let gh = json!({"id":17,"state":"success","context":"drover/checks"});
    let az = json!({"id":18,"state":"succeeded","context":{"genre":"drover","name":"checks"}});
    for (route, wrong_route, receipt, foreign) in [(&github, &azure, &gh, &az), (&azure, &github, &az, &gh)] {
        assert!(route.provider.valid_project(&route.project));
        assert!(!route.provider.valid_project(&wrong_route.project));
        for rejected in [
            foreign.clone(),
            json!({"id":9}),
            json!({"id":7,"context":receipt.get("context"),"state":"pending"}),
            json!({"id":3,"context":"other","state":receipt.get("state")}),
            json!({"id":0,"context":receipt.get("context"),"state":receipt.get("state")}),
        ] {
            let tr = Script::new([rejected]);
            let remote = Remote {
                route,
                transport: &tr,
                branch: "staging",
            };
            assert!(remote.publish(SHA, &own(true)).is_err());
            let posts = tr.posts.borrow();
            assert_eq!(posts.len(), 1);
            let (provider, path, _) = posts.first().context("status request")?;
            assert_eq!(*provider, route.provider);
            assert!(path.contains(SHA));
        }
    }
    Ok(())
}

#[test]
fn a_route_disabled_during_ref_lookup_cannot_send_a_status() -> Result<()> {
    struct Disable<'a>(&'a DroverService);
    impl Transport for Disable<'_> {
        fn send(&self, _: Provider, _: &str, body: Option<Value>) -> Result<Value> {
            assert!(body.is_none());
            let mut cfg = (*self.0.read_cfg()?).clone();
            cfg.repo.get_mut("demo").context("repo")?.outbound_ci = None;
            self.0.replace_config(cfg)?;
            Ok(tip(SHA))
        }
    }
    let svc = service(route())?;
    gate(&svc, SHA, true)?;
    mirror(&svc, SHA, true)?;
    svc.outbound_pass(&Source(SHA, "pass"), &Disable(&svc))?;
    assert!(!svc
        .recent_events(Some("demo"), 10)?
        .iter()
        .any(|e| e.kind == "outbound-ci"));
    Ok(())
}

#[test]
fn azure_status_and_pinned_dispatch_follow_the_same_policy() -> Result<()> {
    let r = azure_route();
    let mut cfg = repo(r.clone())?;
    let m = cfg.mirror.first_mut().context("mirror")?;
    m.remote_url = "git@ssh.dev.azure.com:v3/org/project/demo".into();
    config(cfg.clone()).validate()?;
    let src = json!({"value":[{"name":"refs/heads/staging","objectId":SHA}]});
    let tr = Script::new([
        src,
        json!({"id":2,"context":{"name":"checks","genre":"drover"},"state":"failed"}),
        json!({"id":13}),
        azure_run(),
        build(),
        timeline("job1"),
    ]);
    let remote = Remote {
        route: &r,
        transport: &tr,
        branch: "staging",
    };
    let linux = r.linux.as_ref().context("pipeline")?;
    assert!(remote.at(SHA)?);
    assert_eq!(remote.publish(SHA, &own(false))?, 2);
    assert_eq!(remote.dispatch(linux, SHA)?, 13);
    assert_eq!(remote.observe(linux, SHA, 13)?, ResultState::Done(true));
    assert_eq!(
        remote.log_url(13)?,
        "https://dev.azure.com/org/project/_build/results?buildId=13"
    );
    let posts = tr.posts.borrow();
    let [(Provider::Azure, status, a), (Provider::Azure, dispatch, b)] = posts.as_slice() else {
        anyhow::bail!("expected two Azure calls")
    };
    assert_eq!(
        status,
        &format!("org/project/_apis/git/repositories/demo/commits/{SHA}/statuses?api-version=7.1")
    );
    assert_eq!(a.get("state"), Some(&json!("failed")));
    assert_eq!(dispatch, "org/project/_apis/pipelines/7/runs?api-version=7.1");
    assert_eq!(b.pointer("/resources/repositories/self/version"), Some(&json!(SHA)));
    assert_eq!(b.pointer("/templateParameters/expected_sha"), Some(&json!(SHA)));
    Ok(())
}

#[test]
fn azure_fails_closed_on_wrong_commit_project_or_unrelated_step() -> Result<()> {
    let r = azure_route();
    let linux = r.linux.as_ref().context("pipeline")?;
    let mut wrong = build();
    *wrong.get_mut("sourceVersion").context("version")? = json!(OTHER);
    let mut wrong_repo = build();
    *wrong_repo.pointer_mut("/repository/name").context("repo")? = json!("other");
    for (b, t) in [
        (wrong, timeline("job1")),
        (wrong_repo, timeline("job1")),
        (build(), timeline("unrelated")),
    ] {
        let tr = Script::new([azure_run(), b, t]);
        let remote = Remote {
            route: &r,
            transport: &tr,
            branch: "staging",
        };
        assert!(remote.observe(linux, SHA, 13).is_err());
    }
    Ok(())
}
#[test]
fn scheduler_and_queue_writes_finish_while_status_post_is_blocked() -> Result<()> {
    use crate::drive::GitWorktreeManager;
    use crate::host::fake::FakeHost;
    use crate::shed::FakeLaneRunner;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;
    struct Blocked(mpsc::Sender<()>, mpsc::Receiver<()>);
    impl Transport for Blocked {
        fn send(&self, _: Provider, _: &str, body: Option<Value>) -> Result<Value> {
            if body.is_none() {
                return Ok(tip(SHA));
            }
            self.0.send(())?;
            self.1.recv_timeout(Duration::from_secs(10))?;
            Ok(json!({"id":7,"state":"success","context":"drover/checks"}))
        }
    }

    let svc = Arc::new(DroverService::with_components(
        config(repo(route())?),
        Store::open_memory()?,
        Arc::new(FakeLaneRunner::new()),
        Arc::new(GitWorktreeManager {
            work_dir: "unused".into(),
        }),
        Arc::new(|_| Ok(Box::new(FakeHost::new()))),
    ));
    mirror(&svc, SHA, true)?;
    gate(&svc, SHA, true)?;
    let (entered, wait) = mpsc::channel();
    let (release, hold) = mpsc::channel();
    let worker = Arc::clone(&svc);
    let thread = std::thread::spawn(move || worker.outbound_pass(&Source(SHA, "pass"), &Blocked(entered, hold)));
    wait.recv_timeout(Duration::from_secs(5))?;
    svc.append_event("demo", None, "other", "daemon", &json!({}))?;
    assert_eq!(svc.drive_now(Some("demo"), "test")?.len(), 1);
    release.send(())?;
    thread.join().map_err(|_| anyhow::anyhow!("worker failed"))??;
    Ok(())
}

#[test]
fn change_of_local_head_during_remote_lookup_cancels_publication() -> Result<()> {
    use std::cell::Cell;
    struct Moved(Cell<bool>);
    impl Evidence for Moved {
        fn head(&self, _: &RepoConfig) -> Option<String> {
            Some(if self.0.replace(true) { OTHER } else { SHA }.into())
        }
        fn checks(&self, _: &RepoConfig, sha: &str) -> Result<Value> {
            Ok(checks(sha, "pass"))
        }
    }
    let svc = service(route())?;
    gate(&svc, SHA, true)?;
    mirror(&svc, SHA, true)?;
    let tr = Script::new([tip(SHA)]);
    svc.outbound_pass(&Moved(Cell::new(false)), &tr)?;
    assert!(tr.posts.borrow().is_empty());
    Ok(())
}

fn receipt(s: &DroverService, require_scan: bool, now: i64) -> Result<Option<String>> {
    let tip = MirrorTip {
        repo: "demo",
        remote: FORGE,
        branch: "staging",
        require_scan,
    };
    s.with_read_store(|db| db.last_mirror_tip(&tip, now))
}

#[test]
fn ordinary_mirror_receipt_is_cheap_when_current_and_recovers_when_old_or_drifted() -> Result<()> {
    let mut cfg = repo(route())?;
    cfg.outbound_ci = None;
    cfg.batch_mirrors = false;
    let s = open(config(cfg))?;
    let now = Store::now_ts();
    mirror(&s, SHA, false)?;
    assert_eq!(receipt(&s, false, now)?.as_deref(), Some(SHA));
    assert_eq!(receipt(&s, true, now)?, None);
    assert_eq!(receipt(&s, false, now + MIRROR_RECEIPT_TTL_SECS + 1)?, None);
    s.append_event(
        "demo",
        None,
        "mirror-drift",
        "daemon",
        &json!({"remote_url":FORGE,"branch":"staging","sha":SHA}),
    )?;
    assert_eq!(receipt(&s, false, now)?, None);
    mirror(&s, SHA, false)?;
    assert_eq!(receipt(&s, false, now)?.as_deref(), Some(SHA));
    Ok(())
}

#[test]
fn confirmed_forge_mismatch_invalidates_the_receipt_without_posting() -> Result<()> {
    let s = service(route())?;
    gate(&s, SHA, true)?;
    mirror(&s, SHA, true)?;
    let script = Script::new([tip(OTHER)]);
    assert!(s.outbound_pass(&Source(SHA, "pass"), &script).is_err());
    assert!(script.posts.borrow().is_empty());
    assert_eq!(receipt(&s, true, Store::now_ts())?, None);
    assert_eq!(
        s.with_read_store(|db| db.events_of_kinds("demo", &["mirror-drift"]))?
            .len(),
        1
    );
    Ok(())
}

#[test]
fn batched_mirrors_need_a_local_bare_clone() -> Result<()> {
    for (url, ok) in [
        ("git@example.invalid:demo.git", false),
        ("https://example.invalid/demo.git", false),
        ("relative/demo.git", false),
        ("/srv/forge/demo.git", true),
    ] {
        let mut cfg = repo(route())?;
        cfg.clone_url = Some(url.into());
        assert_eq!(config(cfg.clone()).validate().is_ok(), ok, "{url}");
        cfg.batch_mirrors = false;
        cfg.outbound_ci = None;
        config(cfg).validate()?;
    }
    Ok(())
}

#[test]
fn batched_mirror_reports_an_unreadable_source_while_ordinary_mirrors_stay_quiet() -> Result<()> {
    let tmp = crate::scratch::ScratchDir::new("batch-src")?;
    let (bare, tree, missing) = (tmp.join("bare.git"), tmp.join("tree"), tmp.join("missing"));
    for (dir, bare_flag) in [(&bare, "--bare"), (&tree, "--quiet")] {
        let ok = std::process::Command::new("git")
            .args(["init", "-q", bare_flag])
            .arg(dir)
            .status()?;
        ensure!(ok.success(), "git init fixture failed");
    }
    for (path, batched, fails) in [
        (&missing, true, true),
        (&tree, true, true),
        (&bare, true, false),
        (&missing, false, false),
        (&tree, false, false),
    ] {
        let mut cfg = repo(Route {
            enabled: false,
            ..route()
        })?;
        cfg.batch_mirrors = batched;
        cfg.clone_url = Some(path.display().to_string());
        let s = open(config(cfg))?;
        let results = s.sync_mirrors(Some("demo"), "test")?;
        let failed = s.with_read_store(|db| db.events_of_kinds("demo", &["mirror-failed"]))?;
        if fails {
            assert!(!results.is_empty(), "{path:?}");
            assert!(results
                .iter()
                .all(|r| !r.ok && r.detail.contains("not a readable bare repository")));
            assert_eq!(failed.len(), results.len());
        } else {
            assert!(results.is_empty() && failed.is_empty(), "{path:?} batched={batched}");
        }
    }
    Ok(())
}

#[test]
fn linux_dispatch_budgets_require_a_persistent_state_db() -> Result<()> {
    let linux = repo(Route {
        linux: Some(github()),
        ..route()
    })?;
    for (db, ok) in [(":memory:", false), ("state.db", false), (VALIDATED_DB, true)] {
        let cfg = Config {
            state_db: db.into(),
            ..config(linux.clone())
        };
        assert_eq!(cfg.validate().is_ok(), ok, "{db}");
    }
    let mut paused = linux;
    paused.outbound_ci = Some(Route {
        enabled: false,
        linux: Some(github()),
        ..route()
    });
    for r in [repo(route())?, paused] {
        Config {
            state_db: ":memory:".into(),
            ..config(r)
        }
        .validate()?;
    }
    Ok(())
}

#[test]
fn github_repository_identity_ignores_case() -> Result<()> {
    let mut r = run(SHA);
    for key in ["repository", "head_repository"] {
        r.as_object_mut()
            .context("run")?
            .insert(key.into(), json!({"full_name":"Example/Demo"}));
    }
    assert_eq!(
        github_result(&Script::new([r, jobs("success")]))?,
        ResultState::Done(true)
    );
    let mut cfg = repo(Route {
        project: "EXAMPLE/demo".into(),
        ..route()
    })?;
    config(cfg.clone()).validate()?;
    cfg.mirror.first_mut().context("mirror")?.remote_url = "git@github.com:Example/Demo.git".into();
    config(cfg).validate()?;
    Ok(())
}

fn azure_pilot() -> Result<DroverService> {
    let mut cfg = repo(Route {
        publish_checks: false,
        ..azure_route()
    })?;
    let url = "git@ssh.dev.azure.com:v3/org/project/demo";
    cfg.mirror.first_mut().context("mirror")?.remote_url = url.into();
    let cfg = config(cfg);
    cfg.validate()?;
    let s = open(cfg)?;
    s.append_event(
        "demo",
        None,
        "mirror-pushed",
        "daemon",
        &json!({"sha":SHA,"remote_url":url,"branch":"staging","leak_check":true}),
    )?;
    Ok(s)
}

#[test]
fn azure_pipeline_bound_to_another_repository_is_never_dispatched() -> Result<()> {
    let refs = json!({"value":[{"name":"refs/heads/staging","objectId":SHA}]});
    let source = json!({"id":"repo-guid","name":"demo"});
    let bound = |id: &str, name: &str| json!({"id":7,"repository":{"id":id,"name":name,"type":"TfsGit"}});
    for definition in [
        bound("other-guid", "demo"),
        bound("repo-guid", "other"),
        json!({"id":8,"repository":{"id":"repo-guid","name":"demo","type":"TfsGit"}}),
        json!({"id":7,"repository":{"id":"repo-guid","name":"demo","type":"GitHub"}}),
    ] {
        let s = azure_pilot()?;
        let script = Script::new([refs.clone(), source.clone(), definition]);
        assert!(s.outbound_pass(&Source(SHA, "pass"), &script).is_err());
        assert!(script.posts.borrow().is_empty());
        assert!(s.with_read_store(|db| db.active_linux("demo"))?.is_none());
    }
    let s = azure_pilot()?;
    let script = Script::new([refs, source, bound("repo-guid", "demo"), json!({"id":13})]);
    s.outbound_pass(&Source(SHA, "pass"), &script)?;
    let posts = script.posts.borrow();
    let [(Provider::Azure, path, _)] = posts.as_slice() else {
        anyhow::bail!("expected one dispatch")
    };
    assert_eq!(path, "org/project/_apis/pipelines/7/runs?api-version=7.1");
    Ok(())
}

#[test]
fn batched_receipt_must_name_the_commit_selected_before_push() -> Result<()> {
    confirm_tip(SHA, SHA)?;
    for other in ["", OTHER, "refs/heads/staging"] {
        assert!(confirm_tip(SHA, other).is_err());
    }
    Ok(())
}

#[test]
fn snapshot_receipt_needs_the_local_command_and_matching_anvil_result() -> Result<()> {
    let s = service(route())?;
    let proof = json!({"head_sha":SHA,"base_sha":OTHER,"passed":true});
    mirror(&s, SHA, true)?;
    s.append_event("demo", Some(1), "outbound-snapshot", "cli", &proof)?;
    s.append_event("demo", None, "outbound-snapshot", "remote", &proof)?;
    s.append_event(
        "demo",
        None,
        "outbound-snapshot",
        "cli",
        &json!({"head_sha":SHA,"passed":true}),
    )?;
    let script = Script::new([tip(SHA)]);
    s.outbound_pass(&Source(SHA, "pass"), &script)?;
    assert_eq!(script.replies.borrow().len(), 1);
    s.append_event("demo", None, "outbound-snapshot", "cli", &proof)?;
    assert!(s.outbound_pass(&Source(SHA, "fail"), &script).is_err());
    assert_eq!(script.posts.borrow().len(), 0);
    Ok(())
}

#[cfg(unix)]
mod snapshot {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    struct Sandbox(PathBuf);
    impl Drop for Sandbox {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    fn git(dir: &Path, args: &[&str]) -> Result<String> {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(dir)
            .output()?;
        ensure!(out.status.success(), "git fixture setup failed for {args:?}");
        Ok(String::from_utf8(out.stdout)?.trim().into())
    }

    struct Fixture {
        tmp: Sandbox,
        root: PathBuf,
        cfg: Config,
        main: String,
        head: String,
    }

    impl Fixture {
        fn new(name: &str) -> Result<Self> {
            let path = std::env::temp_dir().join(format!("drover-snapshot-{name}-{}", std::process::id()));
            fs::create_dir(&path)?;
            let tmp = Sandbox(path);
            let root = tmp.0.join("clone");
            let lanes = tmp.0.join("lanes");
            fs::create_dir_all(root.join(".gatekeeper"))?;
            fs::create_dir(&lanes)?;
            let wrapper = root.join(crate::needs::path(crate::needs::Need::GatekeeperRun));
            fs::write(
                &wrapper,
                r#"#!/bin/sh
set -eu
test "$GATEKEEPER_HEAD" = "$(git rev-parse HEAD)"
test "$1 $2 $3 $4 $5 $6" = "check --all --no-cache --base $(git rev-parse main) --pr-body"
test "$DROVER_PRIVATE_NAMES" = fixture-name
test -f "$7"
mkdir -p target/gatekeeper
case "$(cat "$7")" in
    change) echo changed >> code ;;
    skip) exit 0 ;;
    fail) exit 1 ;;
    move) git branch -f staging main ;;
esac
echo '{"affected":{"all":"forced"},"jobs":[{"gates":[{"id":"core/pin","outcome":{"passed":{}}},{"id":"core/hygiene","outcome":{"passed":{}}},{"id":"core/pr-body","outcome":{"passed":{}}}]}]}' >target/gatekeeper/report.json
"#,
            )?;
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))?;
            fs::write(root.join(".gitignore"), "target/\n")?;
            git(&root, &["init", "-b", "main"])?;
            git(&root, &["add", "."])?;
            git(&root, &["commit", "-m", "main"])?;
            let main = git(&root, &["rev-parse", "HEAD"])?;
            git(&root, &["checkout", "-b", "staging"])?;
            fs::write(root.join("code"), "integrated")?;
            git(&root, &["add", "code"])?;
            git(&root, &["commit", "-m", "staging"])?;
            let head = git(&root, &["rev-parse", "HEAD"])?;
            git(&root, &["checkout", "--detach"])?;
            let mut r = repo(route())?;
            r.private_names = vec!["fixture-name".into()];
            r.check_cmd = Some(format!(
                "DROVER_PRIVATE_NAMES=fixture-name {}",
                crate::needs::gatekeeper_check_cmd()
            ));
            r.clone_url = Some(root.join(".git").display().to_string());
            let mut cfg = config(r);
            cfg.state_db = tmp.0.join("drover.db");
            cfg.work_dir = lanes;
            Ok(Self {
                tmp,
                root,
                cfg,
                main,
                head,
            })
        }

        fn check(&self, svc: &DroverService, tag: &str) -> Result<()> {
            let path = self.tmp.0.join("body");
            fs::write(&path, tag)?;
            svc.check_snapshot_at("demo", &self.head, &self.main, &path, &self.root)
        }
    }

    #[test]
    fn exact_snapshot_records_only_status_and_does_not_contact_the_provider() -> Result<()> {
        let f = Fixture::new("exact")?;
        let s = DroverService::open(f.cfg.clone())?;
        f.check(&s, "private evidence")?;
        let record = s.with_read_store(|db| db.checked_event("demo", &f.head))?;
        assert!(record.is_some_and(|c| c.passed));
        assert!(s.with_read_store(|db| db.checked_event("demo", &f.main))?.is_none());
        let summary = s.with_read_store(|db| db.events_of_kinds("demo", &["outbound-snapshot"]))?;
        assert_eq!(summary.len(), 1);
        assert!(!format!("{summary:?}").contains("private evidence"));
        let script = Script::new([
            tip(&f.head),
            json!({"id":7,"state":"success","context":"drover/checks"}),
        ]);
        mirror(&s, &f.head, true)?;
        s.outbound_pass(&Source(&f.head, "pass"), &script)?;
        s.outbound_pass(&Source(&f.head, "pass"), &script)?;
        assert_eq!(script.posts.borrow().len(), 1);
        assert!(f.check(&s, "fail").is_err());
        assert!(s
            .with_read_store(|db| db.checked_event("demo", &f.head))?
            .is_some_and(|c| !c.passed));
        Ok(())
    }

    #[test]
    fn refuses_stale_missing_or_changed_gate_inputs() -> Result<()> {
        let f = Fixture::new("changed")?;
        let s = DroverService::open(f.cfg.clone())?;
        assert!(f.check(&s, "skip").is_err());
        assert!(f.check(&s, "change").is_err());
        assert!(f.check(&s, "valid").is_err());
        assert!(s.with_read_store(|db| db.checked_event("demo", &f.head))?.is_none());
        Ok(())
    }

    #[test]
    fn hidden_index_edits_and_sparse_entries_are_not_certified() -> Result<()> {
        for flag in ["--assume-unchanged", "--skip-worktree"] {
            let f = Fixture::new(&format!("hidden{flag}"))?;
            let s = DroverService::open(f.cfg.clone())?;
            git(&f.root, &["update-index", flag, "code"])?;
            fs::write(f.root.join("code"), "tampered")?;
            assert_eq!(git(&f.root, &["status", "--porcelain"])?, "");
            assert!(f.check(&s, "valid").is_err());
            assert!(!f.root.join("target/gatekeeper/report.json").exists());
            assert!(s.with_read_store(|db| db.checked_event("demo", &f.head))?.is_none());
        }
        Ok(())
    }

    #[test]
    fn rejects_head_drift_even_after_a_green_command_and_blocks_custom_gates() -> Result<()> {
        let mut f = Fixture::new("drift")?;
        let s = DroverService::open(f.cfg.clone())?;
        let cfg = f.cfg.repo.get_mut("demo").context("missing fixture")?;
        cfg.check_cmd = Some("echo ok".into());
        let custom = DroverService::open(f.cfg.clone())?;
        assert!(f.check(&custom, "valid").is_err());
        assert!(!f.root.join("target/gatekeeper/report.json").exists());
        assert!(f.check(&s, "move").is_err());
        assert!(f.root.join("target/gatekeeper/report.json").is_file());
        assert!(s.with_read_store(|db| db.checked_event("demo", &f.head))?.is_none());
        Ok(())
    }
}
