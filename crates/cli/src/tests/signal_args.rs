use crate::{Cli, CliSignalSeverity, Cmd};
use clap::Parser;

#[test]
fn signal_cli_parses_beacon_and_queue_flags() {
    let default = Cli::try_parse_from([
        "drover",
        "signal",
        "demo",
        "--source",
        "beacon",
        "--key",
        "sig-1",
        "--text",
        "High error rate",
    ])
    .ok()
    .map(|c| c.cmd);
    assert!(matches!(
        &default,
        Some(Cmd::Signal {
            repo,
            source,
            key,
            text,
            issue: false,
            queue: false,
            severity: CliSignalSeverity::Warn,
        }) if repo == "demo" && source == "beacon" && key == "sig-1" && text == "High error rate"
    ));

    let crash = Cli::try_parse_from([
        "drover",
        "signal",
        "demo",
        "--source",
        "beacon",
        "--key",
        "crash-1",
        "--text",
        "Worker panic",
        "--issue",
        "--queue",
        "--severity",
        "crash",
    ])
    .ok()
    .map(|c| c.cmd);
    assert!(matches!(
        &crash,
        Some(Cmd::Signal {
            issue: true,
            queue: true,
            severity: CliSignalSeverity::Crash,
            ..
        })
    ));
}
