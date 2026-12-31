use anyhow::{Context, Result};
use clap::Subcommand;
use drover_core::backup::install;
use drover_core::backup::stream::{self, End};
use drover_core::config::Config;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::signal::unix::{signal, SignalKind};

pub(crate) const ENDED_BY_TERM: i32 = 143;

#[derive(Subcommand)]
pub(crate) enum BackupCmd {
    #[command(about = "Write ~/.config/drover/backup/litestream.yml")]
    Install,
    #[command(about = "Stream drover.db + `extra_dbs` to R2 with SSE-C encryption")]
    Stream,
}

pub(crate) fn run(cfg: &Config, cmd: &BackupCmd) -> Result<()> {
    match cmd {
        BackupCmd::Install => println!("{}", install(cfg)?.display()),
        BackupCmd::Stream => {
            let stop = stop_on_signal(|| ()).context("listening for stop signals")?;
            if stream::run(cfg, &|| stop.load(Ordering::SeqCst))? == End::Stopped {
                std::process::exit(ENDED_BY_TERM);
            }
        }
    }
    Ok(())
}

pub(crate) fn stop_on_signal(then: impl FnOnce() + Send + 'static) -> std::io::Result<Arc<AtomicBool>> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let (mut term, mut int, mut hup) = {
        let _inside = rt.enter();
        (
            signal(SignalKind::terminate())?,
            signal(SignalKind::interrupt())?,
            signal(SignalKind::hangup())?,
        )
    };
    let stop = Arc::new(AtomicBool::new(false));
    let told = Arc::clone(&stop);
    std::thread::spawn(move || {
        rt.block_on(async {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
                _ = hup.recv() => {}
            }
        });
        told.store(true, Ordering::SeqCst);
        then();
    });
    Ok(stop)
}
