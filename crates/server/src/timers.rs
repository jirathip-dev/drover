use crate::api::AppState;
use drover_core::DroverService;
use std::sync::Arc;
use std::time::Duration;

pub(crate) fn spawn_all(st: &AppState, cfg: &drover_core::config::Config) {
    if cfg
        .repo
        .values()
        .any(|repo| repo.outbound_ci.as_ref().is_some_and(|route| route.enabled))
    {
        spawn_periodic(st, Duration::from_mins(1), Some("outbound CI"), |s| {
            if s.deliver_outbound_ci().is_err() {
                eprintln!("outbound CI did not finish, inspect delivery events");
            }
        });
    }
    if cfg.self_update.auto {
        match std::env::current_exe().and_then(|exe| exe.canonicalize()) {
            Ok(exe) => spawn_self_update(st, Duration::from_secs(cfg.self_update.check_secs), exe),
            Err(e) => eprintln!("drover cannot update itself, its own path is unknown: {e}"),
        }
    }
    if cfg.mirror_push_secs > 0 {
        spawn_periodic(
            st,
            Duration::from_secs(cfg.mirror_push_secs),
            Some("mirror sync"),
            |s| {
                if let Err(e) = s.sync_mirrors(None, "daemon") {
                    eprintln!("mirror sync pass failed: {e:#}");
                }
            },
        );
    }
    if cfg.mirror_watch_secs > 0 {
        spawn_periodic(
            st,
            Duration::from_secs(cfg.mirror_watch_secs),
            Some("mirror watch"),
            |s| match s.watch_mirrors(None, "daemon") {
                Ok(reports) => {
                    for r in reports.iter().filter(|r| r.status == "error") {
                        eprintln!(
                            "mirror watch {} {} {} {}: {}",
                            r.repo, r.mirror, r.kind, r.target, r.detail
                        );
                    }
                }
                Err(e) => eprintln!("mirror watch pass failed: {e:#}"),
            },
        );
    }
    spawn_disk_timers(st);
    spawn_periodic(st, Duration::from_mins(15), None, |s| {
        drop(s.run_due_non_ratchet_jobs(false, None, "daemon"));
    });
    spawn_periodic(st, Duration::from_mins(15), None, |s| {
        drop(s.run_due_ratchet_jobs_if_idle(false, None, "daemon"));
    });
}

fn spawn_disk_timers(st: &AppState) {
    spawn_periodic(st, Duration::from_mins(5), Some("housekeeping"), |s| {
        if let Err(e) = s.housekeep_if_due() {
            eprintln!("housekeeping pass failed: {e:#}");
        }
    });
    spawn_periodic(st, Duration::from_mins(1), Some("merged build output"), |s| {
        if let Err(e) = s.reclaim_merged_output("daemon") {
            eprintln!("merged build output pass failed: {e:#}");
        }
    });
}

fn spawn_self_update(st: &AppState, every: Duration, exe: std::path::PathBuf) {
    let (svc, tx, exe) = (Arc::clone(&st.service), st.events_tx.clone(), Arc::new(exe));
    let shutdown = st.shutdown.clone();
    tokio::spawn(async move {
        let mut pause = every;
        loop {
            let wait = tokio::time::sleep(pause);
            if shutdown.unless_begun(wait).await.is_none() {
                return;
            }
            let (s, exe) = (Arc::clone(&svc), Arc::clone(&exe));
            match tokio::task::spawn_blocking(move || s.self_update_pass(&exe)).await {
                Ok(pass) => {
                    pause = pass.next;
                    if pass.changed {
                        drop(tx.send(()));
                    }
                }
                Err(e) => {
                    eprintln!("self-update pass panicked: {e}");
                    pause = every;
                }
            }
        }
    });
}

fn spawn_periodic(st: &AppState, period: Duration, panic_label: Option<&'static str>, work: fn(&Arc<DroverService>)) {
    let (svc, tx) = (Arc::clone(&st.service), st.events_tx.clone());
    let shutdown = st.shutdown.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        loop {
            if shutdown.unless_begun(interval.tick()).await.is_none() {
                return;
            }
            let s = Arc::clone(&svc);
            if let Err(e) = tokio::task::spawn_blocking(move || work(&s)).await {
                if let Some(label) = panic_label {
                    eprintln!("{label} pass panicked: {e}");
                }
            }
            drop(tx.send(()));
        }
    });
}
