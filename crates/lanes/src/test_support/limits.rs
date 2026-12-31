use super::{account_limit, AccountInfo, LaneInfo};
use crate::shed::{FakeLaneRunner, LaneRunner, SpawnSpec, Transcript};
use anyhow::{anyhow, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

/// A fake Shed that refuses some accounts although it lists them with room, or cannot list any.
#[derive(Default)]
pub struct ShedWithLimits {
    pub inner: FakeLaneRunner,
    pub list_fails: AtomicBool,
    refused: Mutex<Vec<String>>,
}

impl ShedWithLimits {
    pub fn refuse(&self, accounts: &[&str]) {
        *self.refused.lock().unwrap_or_else(PoisonError::into_inner) =
            accounts.iter().map(|a| (*a).to_string()).collect();
    }
}

impl LaneRunner for ShedWithLimits {
    crate::lane_calls!(self.inner: list_lanes read_lane close_lane send_lane);
    fn spawn_lane(&self, spec: &SpawnSpec) -> Result<LaneInfo> {
        let refused = self.refused.lock().unwrap_or_else(PoisonError::into_inner).clone();
        match spec.account.as_ref().filter(|a| refused.contains(a)) {
            Some(name) => Err(account_limit(&format!("claude/{name} is limited")).context("spawning shed lane")),
            None => self.inner.spawn_lane(spec),
        }
    }

    fn lane_transcript(&self, name: &str) -> Result<Transcript> {
        self.inner.lane_transcript(name)
    }

    fn lane_messages(&self, name: &str) -> Result<Vec<String>> {
        self.inner.lane_messages(name)
    }

    fn accounts(&self, provider: &str) -> Result<Vec<AccountInfo>> {
        if self.list_fails.load(Ordering::Relaxed) {
            return Err(anyhow!("fake account listing failed"));
        }
        self.inner.accounts(provider)
    }
}
