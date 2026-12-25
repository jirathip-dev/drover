use super::{serve_stdio_io_with_timeout, STDIO_RATCHET_DRAIN_TIMEOUT};
use anyhow::{Context, Result};
use drover_core::config::{Config, RepoConfig};
use drover_core::db::Store;
use drover_core::drive::WorktreeManager;
use drover_core::host::fake::FakeHost;
use drover_core::host::RepoHost;
use drover_core::shed::{FakeLaneRunner, LaneRunner};
use drover_core::DroverService;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Cursor;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

const FILE: &str = "# by hand\nmax_heavy_in_flight = 3\n\n[repo.a]\nprovider = \"forgejo\"\nslug = \"o/a\"\n\n\
                    [repo.b]\nprovider = \"forgejo\"\nslug = \"o/b\"\npaused = false # b\n";

struct Trees;
impl WorktreeManager for Trees {
    fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<PathBuf> {
        Ok(std::env::temp_dir())
    }
    fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        Ok((true, String::new()))
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        Ok(std::env::temp_dir())
    }
}

struct Rig {
    dir: PathBuf,
    host: FakeHost,
    lanes: Arc<FakeLaneRunner>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

impl Rig {
    fn new() -> Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "drv-pause-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir(&dir)?;
        let rig = Self {
            dir,
            host: FakeHost::new(),
            lanes: Arc::new(FakeLaneRunner::new()),
        };
        std::fs::write(rig.config(), FILE)?;
        Ok(rig)
    }

    fn config(&self) -> PathBuf {
        self.dir.join("drover.toml")
    }

    fn text(&self) -> Result<String> {
        Ok(std::fs::read_to_string(self.config())?)
    }

    fn process(&self) -> Result<Arc<DroverService>> {
        let (host, lanes): (_, Arc<dyn LaneRunner>) = (self.host.clone(), self.lanes.clone());
        let svc = DroverService::with_components(
            Config::load(&self.config())?,
            Store::open(&self.dir.join("state.db"))?,
            lanes,
            Arc::new(Trees),
            Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) }),
        );
        Ok(Arc::new(svc.with_config_path(self.config())))
    }

    async fn server(&self) -> Result<Arc<DroverService>> {
        let svc = self.process()?;
        let running = crate::serve_with_hooks(Arc::clone(&svc), "127.0.0.1:0", None, 0, None);
        tokio::spawn(async move { drop(running.await) });
        for _ in 0..500 {
            if self.address().is_ok() {
                return Ok(svc);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::bail!("the server did not start")
    }

    fn lease(&self) -> PathBuf {
        self.dir.join(".drover.toml.serve")
    }

    fn address(&self) -> Result<String> {
        let text = std::fs::read_to_string(self.lease())?;
        Ok(text.strip_suffix('\n').context("no address yet")?.into())
    }

    fn spawned(&self) -> Result<usize> {
        self.lanes.with_state(|s| s.spawned.len())
    }
}

fn event(repo: &str, kind: &str, actor: &str) -> (String, String, String) {
    (repo.into(), kind.into(), actor.into())
}

fn events(svc: &DroverService) -> Result<Vec<(String, String, String)>> {
    let events = svc.recent_events(None, 200)?.into_iter();
    let mut events: Vec<_> = events
        .filter(|e| e.kind.starts_with("repo-"))
        .map(|e| (e.repo, e.kind, e.actor))
        .collect();
    events.sort();
    Ok(events)
}

fn paused(svc: &DroverService) -> Result<Vec<bool>> {
    Ok(svc.status()?.repos.iter().map(|r| r.paused).collect())
}

async fn stdio(svc: &Arc<DroverService>, tool: &str, args: Value) -> Result<(bool, String)> {
    let svc = Arc::clone(svc);
    let line = json!({ "id": 1, "method": "tools/call", "params": { "name": tool, "arguments": args } }).to_string();
    tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        serve_stdio_io_with_timeout(&svc, Cursor::new(line), &mut out, STDIO_RATCHET_DRAIN_TIMEOUT)?;
        let reply: Value = serde_json::from_slice(&out)?;
        let text = reply.pointer("/result/content/0/text").and_then(Value::as_str);
        let failed = reply.pointer("/result/isError").and_then(Value::as_bool);
        Ok((!failed.context("no result")?, text.unwrap_or_default().to_string()))
    })
    .await?
}

async fn pause(svc: &Arc<DroverService>, repo: &str, paused: bool) -> Result<(bool, String)> {
    stdio(svc, "drover_repo_pause", json!({ "repo": repo, "paused": paused })).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stdio_pause_and_resume_reach_the_running_server_before_they_succeed() -> Result<()> {
    let rig = Rig::new()?;
    let agent = rig.process()?;
    let server = rig.server().await?;
    let issue = rig.host.create_issue("Add widget", "AC", &[])?;
    server.queue_add("a", issue.number, "test")?;

    let (ok, said) = pause(&agent, "a", true).await?;
    assert!(ok, "{said}");
    assert_eq!(serde_json::from_str::<Value>(&said)?.get("paused"), Some(&json!(true)));
    assert_eq!(
        (paused(&server)?, paused(&agent)?),
        (vec![true, false], vec![true, false])
    );
    server.drive_now(None, "test")?;
    assert_eq!(rig.spawned()?, 0);

    assert!(pause(&agent, "a", false).await?.0);
    assert_eq!(paused(&server)?, [false, false]);
    server.drive_now(None, "test")?;
    assert_eq!(rig.spawned()?, 1);
    assert_eq!(
        events(&server)?,
        [
            event("a", "repo-paused", "mcp:stdio"),
            event("a", "repo-resumed", "mcp:stdio")
        ]
    );
    let (ok, said) = pause(&agent, "nope", true).await?;
    assert!(!ok && said.contains("unknown repo `nope`"), "{said}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_stdio_process_keeps_newer_pauses_and_hand_edits() -> Result<()> {
    let rig = Rig::new()?;
    let old = rig.process()?;
    let server = rig.server().await?;
    let app = Arc::clone(&server);
    tokio::task::spawn_blocking(move || app.set_repo_paused("a", true, "desktop")).await??;
    std::fs::write(
        rig.config(),
        rig.text()?
            .replace("max_heavy_in_flight = 3", "max_heavy_in_flight = 5"),
    )?;

    assert!(pause(&old, "b", true).await?.0);
    assert_eq!((paused(&server)?, paused(&old)?), (vec![true, true], vec![true, true]));
    let want = FILE
        .replace("_flight = 3", "_flight = 5")
        .replace("[repo.a]\n", "[repo.a]\npaused = true\n")
        .replace("false # b", "true # b");
    assert_eq!(rig.text()?, want);
    let app = Arc::clone(&server);
    tokio::task::spawn_blocking(move || app.set_repo_paused("b", false, "desktop")).await??;
    assert_eq!(rig.text()?, want.replace("true # b", "false # b"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silent_server_or_one_of_another_config_gives_an_error_and_changes_nothing() -> Result<()> {
    let (rig, other) = (Rig::new()?, Rig::new()?);
    let live = other.server().await?;
    let agent = rig.process()?;
    let lease = std::fs::File::create(rig.lease())?;
    lease.lock()?;

    let deaf = TcpListener::bind("127.0.0.1:0")?;
    let at = deaf.local_addr()?;
    std::thread::spawn(move || drop(deaf.accept()));
    std::fs::write(rig.lease(), format!("{at}\n"))?;
    let (ok, said) = pause(&agent, "a", true).await?;
    assert!(!ok && said.contains("did not confirm that `a` is paused"), "{said}");

    std::fs::write(rig.lease(), format!("{}\n", other.address()?))?;
    let (ok, said) = pause(&agent, "a", true).await?;
    assert!(!ok && said.contains("this server does not serve"), "{said}");

    assert_eq!((rig.text()?, other.text()?), (FILE.into(), FILE.into()));
    assert_eq!(
        (paused(&agent)?, paused(&live)?),
        (vec![false, false], vec![false, false])
    );
    assert_eq!((events(&agent)?, events(&live)?), (vec![], vec![]));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stdio_drive_follows_a_pause_made_since_the_process_started() -> Result<()> {
    let rig = Rig::new()?;
    let old = rig.process()?;
    let issue = rig.host.create_issue("Add widget", "AC", &[])?;
    old.queue_add("a", issue.number, "test")?;
    assert!(pause(&rig.process()?, "a", true).await?.0);
    assert_eq!(events(&old)?, [event("a", "repo-paused", "mcp:stdio")]);

    for tool in ["drover_drive", "drover_jobs_run"] {
        assert!(stdio(&old, tool, json!({})).await?.0);
    }
    assert_eq!((paused(&old)?, rig.spawned()?), (vec![true, false], 0));

    std::fs::write(rig.config(), "[repo.a\n")?;
    let (ok, said) = stdio(&old, "drover_drive", json!({})).await?;
    assert!(!ok && said.contains("the config file cannot be read"), "{said}");
    assert!(stdio(&old, "drover_status", json!({})).await?.0);

    std::fs::write(rig.config(), FILE)?;
    assert!(stdio(&old, "drover_drive", json!({})).await?.0);
    assert_eq!(rig.spawned()?, 1);
    Ok(())
}
