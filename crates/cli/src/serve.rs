use anyhow::{Context, Result};
use drover_core::DroverService;
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) fn run(
    svc: Arc<DroverService>,
    addr: &str,
    hooks_bind: Option<&str>,
    drive_secs: u64,
    ui_dir: Option<PathBuf>,
) -> Result<()> {
    match drover_core::timer::raise_open_files() {
        Ok(Some(limit)) => eprintln!("open-file limit raised to {limit}"),
        Ok(None) => {}
        Err(err) => eprintln!("warning: {err:#}"),
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting tokio runtime for `drover serve`")?;
    rt.block_on(drover_server::serve_with_hooks(
        svc, addr, hooks_bind, drive_secs, ui_dir,
    ))
}
