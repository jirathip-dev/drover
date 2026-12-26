use crate::config::outbound::{Provider, Route};
use crate::config::Config;
use crate::db::Store;
use crate::service::DroverService;
use anyhow::{ensure, Result};
use drover_mirrors::test_support::{
    checks, config, gate, mirror, outbound_pass, repo, route, tip, Evidence, Script, Source, Transport, SHA,
};
use serde_json::{json, Value};

mod same_tree;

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
    mirror(svc.as_ref(), SHA, true)?;
    gate(svc.as_ref(), SHA, true)?;
    let (entered, wait) = mpsc::channel();
    let (release, hold) = mpsc::channel();
    let worker = Arc::clone(&svc);
    let thread =
        std::thread::spawn(move || outbound_pass(worker.as_ref(), &Source(SHA, "pass"), &Blocked(entered, hold)));
    wait.recv_timeout(Duration::from_secs(5))?;
    svc.append_event("demo", None, "other", "daemon", &json!({}))?;
    assert_eq!(svc.drive_now(Some("demo"), "test")?.len(), 1);
    release.send(())?;
    thread.join().map_err(|_| anyhow::anyhow!("worker failed"))??;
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
        let s = DroverService::open(Config {
            state_db: ":memory:".into(),
            ..config(cfg)
        })?;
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
