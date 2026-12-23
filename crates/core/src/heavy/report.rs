use super::HeavySlots;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// The limit a running service enforces, read from its status endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningLimit {
    pub command_mode: bool,
    pub active: usize,
    pub max: usize,
    pub bypass: Vec<String>,
}

/// Heavy slots as the config file sets them, beside what the running service does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReport {
    #[serde(flatten)]
    pub heavy: HeavySlots,
    /// `None` when no service answered; `service_error` says why.
    pub service: Option<RunningLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_error: Option<String>,
    /// Settings on which the config file and the running service disagree.
    pub mismatch: Vec<String>,
}

fn running(bind: &str) -> Result<HeavySlots> {
    let status = crate::self_update::local_get(bind, "/api/v1/status")?;
    let heavy = status.get("heavy").context("the status has no heavy limit")?;
    Ok(serde_json::from_value(heavy.clone())?)
}

fn mismatch(file: &HeavySlots, service: &HeavySlots) -> Vec<String> {
    let requested = |s: &HeavySlots| s.command_mode || !s.bypass.is_empty();
    [
        (
            "heavy_commands",
            requested(file).to_string(),
            requested(service).to_string(),
        ),
        (
            "command_mode",
            file.command_mode.to_string(),
            service.command_mode.to_string(),
        ),
        ("max", file.max.to_string(), service.max.to_string()),
    ]
    .into_iter()
    .filter(|(_, file, service)| file != service)
    .map(|(name, file, service)| format!("{name}: config file {file}, running service {service}"))
    .collect()
}

impl StatusReport {
    /// Compare `heavy`, computed from the config file, with the service that listens on `bind`.
    #[must_use]
    pub fn compare(heavy: HeavySlots, bind: &str) -> Self {
        match running(bind) {
            Ok(service) => Self {
                mismatch: mismatch(&heavy, &service),
                service: Some(RunningLimit {
                    command_mode: service.command_mode,
                    active: service.active,
                    max: service.max,
                    bypass: service.bypass,
                }),
                service_error: None,
                heavy,
            },
            Err(e) => Self {
                heavy,
                service: None,
                service_error: Some(format!("no status from a service on {bind}: {e:#}")),
                mismatch: Vec::new(),
            },
        }
    }
}
