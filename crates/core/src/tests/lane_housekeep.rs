use crate::shed::{ShedRunner, OWNER_LABEL_KEY};
use anyhow::{anyhow, Result};
use drover_lanes::test_support::{drover_labels, leave_lane_tmp, seed_paused_lane};
use serde_json::json;
use shed_client::fake::Server;
use shed_client::proto::flow::Life;
use shed_client::proto::Method;
use std::sync::Arc;

fn plush_service(server: &Server) -> Result<crate::DroverService> {
    use crate::config::{Config, RepoConfig};

    let work_dir = server.socket().with_extension("work");
    let mut cfg = Config {
        work_dir: work_dir.clone(),
        derived_data_max_age_hours: 0,
        min_free_disk_gb: Some(0),
        ..Config::default()
    };
    cfg.repo.insert("plush".into(), RepoConfig::default());
    let store = crate::db::Store::open_memory()?;
    store.queue_add("plush", 51, Some("waiting"), None, "test")?;
    Ok(crate::DroverService::with_components(
        cfg,
        store,
        Arc::new(ShedRunner::beside(server)),
        Arc::new(crate::drive::GitWorktreeManager { work_dir }),
        Arc::new(|_| Ok(Box::new(crate::host::fake::FakeHost::new()))),
    ))
}

#[test]
fn housekeep_reports_and_records_pruned_lane_tmpdirs() -> Result<()> {
    let server = Server::start()?;
    let svc = plush_service(&server)?;
    seed_paused_lane(&server, "drv-plush-51-impl", Life::Running, drover_labels())?;
    let base = server.socket().parent().unwrap_or(server.socket());
    for lane in ["drv-plush-51-impl", "drv-plush-60-impl"] {
        leave_lane_tmp(&server, lane)?;
    }
    assert_eq!(svc.housekeep("test")?.removed_lane_tmp.len(), 0);
    for dir in std::fs::read_dir(base)? {
        if let Ok(owner) = std::fs::File::open(dir?.path().join("owner.json")) {
            owner.set_modified(std::time::UNIX_EPOCH)?;
        }
    }
    assert_eq!(svc.housekeep("test")?.removed_lane_tmp.len(), 1);
    let events = svc.list_events(Some("drover"), None, &["housekeep".into()], 1)?;
    let data = &events.first().ok_or_else(|| anyhow!("no housekeep event"))?.data;
    assert_eq!(
        (&data["removed_lane_tmp"], &data["outcome"]),
        (&json!(1), &json!("reclaimed"))
    );
    Ok(())
}

#[test]
fn pause_drive_and_housekeep_reap_only_idle_owned_lanes_without_starting_work() -> Result<()> {
    let server = Server::start()?;
    let svc = plush_service(&server)?;
    let seed = |name, state| seed_paused_lane(&server, name, state, drover_labels());
    seed("drv-plush-50-fix", Life::Asleep)?;
    seed("drv-plush-51-impl", Life::Running)?;
    seed("manual", Life::Done)?;
    for (key, value) in [(OWNER_LABEL_KEY, "elsewhere"), ("repo", "other")] {
        let mut labels = drover_labels();
        labels.insert(key.into(), value.into());
        seed_paused_lane(&server, &format!("drv-{value}"), Life::Done, labels)?;
    }
    let exists = |name: &str| server.with(|w| w.terminal(name).is_ok());
    svc.set_repo_paused("plush", true, "test")?;
    assert!(!exists("drv-plush-50-fix"));
    seed("drv-plush-52-fix", Life::Done)?;
    seed("drv-plush-53-fix", Life::Gone)?;
    assert!(svc.drive_now(Some("plush"), "test")?.is_empty());
    assert!(!exists("drv-plush-52-fix") && !exists("drv-plush-53-fix"));
    seed("drv-plush-54-fix", Life::Exited)?;
    svc.housekeep("test")?;
    assert!(!exists("drv-plush-54-fix"));
    for kept in ["manual", "drv-elsewhere", "drv-other", "drv-plush-51-impl"] {
        assert!(exists(kept), "removed {kept}");
    }
    assert!(!server
        .seen()
        .iter()
        .any(|(m, _)| matches!(m, Method::Run | Method::Send)));
    Ok(())
}
