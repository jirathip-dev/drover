use super::*;
use crate::kick::drive_loop;
use drover_core::host::{fake::FakeHost, RepoHost};
use drover_core::shed::{FakeLaneRunner, LaneRunner};
use drover_core::{config::RepoConfig, db::Store, drive::WorktreeManager, ScratchDir};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{OnceLock, Weak};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::{net::TcpStream, time::timeout};

const SOON: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Trees(OnceLock<Weak<DroverService>>);
impl WorktreeManager for Trees {
    drover_core::folders!(self, _ => {
        self.0.get().and_then(Weak::upgrade).inspect(|svc| svc.begin_shutdown());
        PathBuf::from("/tmp/noop")
    });
    drover_core::checks_pass!();
}

struct Bed(ScratchDir, FakeHost, Arc<FakeLaneRunner>);

impl Bed {
    fn new(tag: &str) -> Result<Self> {
        let bed = Self(ScratchDir::new(tag)?, FakeHost::new(), Arc::default());
        let svc = bed.server(false)?;
        for repo in ["demo", "other"] {
            svc.queue_add(repo, bed.1.create_issue("One", "body", &[])?.number, "test")?;
        }
        Ok(bed)
    }

    fn server(&self, stops_at_a_worktree: bool) -> Result<Arc<DroverService>> {
        let Self(dir, host, lanes) = self;
        let job = json!({"look": {"enabled": true, "prompt": "Look around"}});
        let repo = |slug: &str| json!({"provider": "forgejo", "slug": slug, "check_cmd": "cargo test", "job": job});
        let cfg = serde_json::from_value(json!({
            "work_dir": dir.join("work"), "min_free_disk_gb": 0, "push": {"apns": {"enabled": true}},
            "repo": {"demo": repo("example/demo"), "other": repo("example/other")},
        }))?;
        let (trees, host, store) = (
            Arc::new(Trees::default()),
            host.clone(),
            Store::open(&dir.join("state.db"))?,
        );
        let open = Arc::new(move |_: &RepoConfig| -> Result<Box<dyn RepoHost>> { Ok(Box::new(host.clone())) });
        let svc = DroverService::with_components(cfg, store, lanes.clone(), trees.clone(), open);
        let svc = Arc::new(svc);
        if stops_at_a_worktree {
            drop(trees.0.set(Arc::downgrade(&svc)));
        }
        Ok(svc)
    }

    fn lanes_and(&self, event: &str) -> Result<(usize, usize)> {
        let store = Store::open(&self.0.join("state.db"))?;
        assert_eq!(store.apns_warnings()?, vec![], "no push is due");
        let events = store.list_events(None, None, &[event.into()], 50)?.len();
        Ok((self.2.list_lanes(None)?.len(), events))
    }
}

#[tokio::test]
async fn an_open_stream_ends_at_once_and_a_stuck_connection_is_left_after_the_wait() -> Result<()> {
    let stream = "GET /api/v1/stream HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
    let stuck = "POST /api/v1/drive HTTP/1.1\r\nHost: 127.0.0.1\r\nExpect: 100-continue\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n";
    for (request, begun) in [(stream, "data: init"), (stuck, "HTTP/1.1 100")] {
        let wait = Duration::from_secs(if request == stream { 600 } else { 1 });
        let state = crate::app_state(Bed::new("stop-open")?.server(false)?, None);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut client = TcpStream::connect(listener.local_addr()?).await?;
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let mut server = tokio::spawn(async move {
            let signal = async { drop(stopped.await) };
            serve_until(signal, listener, crate::router_with_state(state.clone()), &state, wait).await
        });
        client.write_all(request.as_bytes()).await?;
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains(begun) {
            assert_ne!(timeout(SOON, client.read_buf(&mut seen)).await??, 0, "it ended early");
        }
        assert!(stop.send(()).is_ok(), "the server waits for the signal");
        if request == stream {
            timeout(SOON, client.read_to_end(&mut seen)).await??;
        } else {
            let early = timeout(Duration::from_millis(100), &mut server);
            assert!(early.await.is_err(), "it was not held for the open connection");
        }
        timeout(SOON, server).await???;
    }
    Ok(())
}

#[tokio::test]
async fn a_kick_and_a_tick_after_the_shutdown_begins_start_no_drive() -> Result<()> {
    let (bed, brief) = (Bed::new("stop-kick")?, Duration::from_millis(1));
    let run = |st: &AppState, every| {
        let (svc, kicks, tx) = (st.service.clone(), st.kicks.clone(), st.events_tx.clone());
        tokio::spawn(drive_loop(svc, kicks, tx, every, brief, st.shutdown.clone()))
    };
    let state = crate::app_state(bed.server(false)?, None);
    let waiting = run(&state, None);
    tokio::task::yield_now().await;
    state.shutdown.begin();
    state.kicks.kick(Some("demo"));
    timeout(SOON, waiting).await??;
    assert!(state.kicks.take().is_some(), "nobody took the kick");
    timeout(SOON, run(&state, Some(brief))).await??;
    assert_eq!(bed.lanes_and("drive-error")?, (0, 0));
    Ok(())
}

#[test]
fn a_pass_stops_before_the_next_lane_check_and_repo_without_an_error() -> Result<()> {
    let bed = Bed::new("stop-pass")?;
    let svc = bed.server(true)?;
    svc.drive_daemon(None, "daemon")?;
    let looks = bed.1.with_state(|host| host.list_open_prs_calls)?;
    assert_eq!(looks, 1, "the second repo was not looked at");
    assert!(svc.drive_kicked(&["demo".into()].into(), "kick")?.is_empty());
    assert!(svc.drive_now(None, "http")?.is_empty());
    assert!(svc.run_due_non_ratchet_jobs(false, None, "daemon")?.is_empty());
    assert_eq!(bed.lanes_and("drive-error")?, (0, 0));
    bed.server(false)?.drive_daemon(None, "daemon")?;
    assert_eq!(bed.lanes_and("drive-error")?, (2, 0), "the next server starts both");

    bed.1.create_pr("One", "Fixes #1", "drover/issue-1", "staging")?;
    bed.2.finish_lane("drv-demo-1-impl", 0, "done")?;
    bed.server(true)?.drive_daemon(None, "daemon")?;
    assert_eq!(bed.lanes_and("checks-started")?.1, 0);
    assert_eq!(bed.lanes_and("drive-error")?.1, 0);
    let next = bed.server(false)?;
    next.drive_daemon(None, "daemon")?;
    assert!(!next.run_due_non_ratchet_jobs(false, None, "daemon")?.is_empty());
    next.drain_check_worker();
    assert_eq!(bed.lanes_and("checks-started")?.1, 1);
    Ok(())
}
