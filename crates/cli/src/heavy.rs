use crate::backup::{stop_on_signal, ENDED_BY_TERM};
use crate::print_json;
use anyhow::{anyhow, Result};
use drover_core::heavy::commands::Call;
use drover_core::heavy::{report::StatusReport, HeavySlots};
use drover_core::lane_command;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

pub(crate) fn send(call: &Call<'_>) -> Result<i32> {
    let sending = Arc::new(Mutex::new(()));
    let sent = Arc::clone(&sending);
    let _sending = sending.lock().map_err(|_| anyhow!("the lock of a sent command"))?;
    let stop = stop_on_signal(move || {
        drop(sent.lock());
        std::process::exit(ENDED_BY_TERM);
    })?;
    let stopped = || stop.load(Ordering::SeqCst);
    let code = lane_command::send(call, &stopped);
    if stopped() {
        return Ok(ENDED_BY_TERM);
    }
    code
}

pub(crate) fn warn_bypass(bypass: &[String]) {
    for reason in bypass {
        eprintln!("warning: heavy_commands is on but lane limits stay in effect: {reason}");
    }
}

pub(crate) fn print_status(heavy: HeavySlots, bind: &str) -> Result<()> {
    let report = StatusReport::compare(heavy, bind);
    warn_bypass(&report.heavy.bypass);
    for difference in &report.mismatch {
        eprintln!("warning: {difference} (a service keeps the config it started with; restart it to apply the file)");
    }
    print_json(&report)
}
