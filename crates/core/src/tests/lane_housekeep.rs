use crate::shed::{ShedRunner, OWNER_LABEL_KEY};
use anyhow::{anyhow, Result};
use drover_lanes::test_support::{drover_labels, leave_lane_tmp, seed_paused_lane};
use serde_json::json;
use shed_client::fake::Server;
use shed_client::proto::flow::Life;
use shed_client::proto::Method;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn plush_service(server: &Server) -> Result<crate::DroverService> {
    plush_service_with(server, 0)
}

fn plush_service_with(server: &Server, min_free_gb: u64) -> Result<crate::DroverService> {
    use crate::config::{Config, RepoConfig};

    let work_dir = server.socket().with_extension("work");
    let mut cfg = Config {
        work_dir: work_dir.clone(),
        derived_data_max_age_hours: 0,
        min_free_disk_gb: Some(min_free_gb),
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

fn set_times(server: &Server, file: &str, to: SystemTime) -> Result<()> {
    for dir in std::fs::read_dir(server.socket().parent().unwrap_or(server.socket()))? {
        if let Ok(file) = std::fs::File::open(dir?.path().join(file)) {
            file.set_modified(to)?;
        }
    }
    Ok(())
}

fn last_event(svc: &crate::DroverService, repo: &str, kind: &str) -> Result<serde_json::Value> {
    let events = svc.list_events(Some(repo), None, &[kind.into()], 1)?;
    Ok(events.first().ok_or_else(|| anyhow!("no {kind} event"))?.data.clone())
}

#[test]
fn housekeep_reports_and_records_pruned_lane_tmpdirs() -> Result<()> {
    let now = UNIX_EPOCH + Duration::from_secs(u64::try_from(crate::db::Store::now_ts())?);
    for (min_free_gb, hours) in [(0, 24), (1 << 30, 1)] {
        let server = Server::start()?;
        let svc = plush_service_with(&server, min_free_gb)?;
        seed_paused_lane(&server, "drv-plush-51-impl", Life::Running, drover_labels())?;
        for lane in ["drv-plush-51-impl", "drv-plush-60-impl"] {
            leave_lane_tmp(&server, lane)?;
        }
        set_times(&server, "owner.json", UNIX_EPOCH)?;
        assert_eq!(svc.housekeep("test")?.removed_lane_tmp.len(), 0);
        set_times(&server, "ended", now - Duration::from_hours(hours))?;
        assert_eq!(svc.housekeep("test")?.removed_lane_tmp.len(), 1);
        let data = last_event(&svc, "drover", "housekeep")?;
        assert_eq!(data["removed_lane_tmp"], json!(1));
        let early = data["removed_early_on_low_disk"].as_array().map(Vec::len);
        assert_eq!(early, Some(usize::from(hours == 1)));
        assert_eq!(data["removed_early_on_low_disk"][0]["bytes"].is_u64(), hours == 1);
    }
    Ok(())
}

#[test]
fn issue_488_a_stop_and_a_kill_say_until_when_the_lanes_folder_stays() -> Result<()> {
    let server = Server::start()?;
    let svc = plush_service(&server)?;
    let lane = "drv-plush-51-impl";
    seed_paused_lane(&server, lane, Life::Running, drover_labels())?;
    leave_lane_tmp(&server, lane)?;
    svc.stop_lane(lane, "test")?;
    svc.kill_lane(lane, "test")?;
    let tomorrow = crate::db::Store::now_ts() + 24 * 60 * 60;
    for kind in ["lane-stopped", "lane-killed"] {
        let until = last_event(&svc, "plush", kind)?["temp_folder_until"].as_i64();
        assert!(until.is_some_and(|until| (tomorrow - 60..=tomorrow).contains(&until)));
    }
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
