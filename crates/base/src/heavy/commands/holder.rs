use super::{Entry, Permit, Pool};
use crate::process::running::{leader, TURN_ENV};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::PathBuf;

impl Permit {
    /// Makes a check that starts with `env` write itself down as what runs in this turn. The turn then lasts as long as its first process, also when the process that waited for the turn is gone.
    pub fn mark_turn(&self, env: &mut BTreeMap<String, String>) {
        env.insert(TURN_ENV.into(), self.holder.to_string_lossy().into_owned());
    }
}

impl Pool {
    pub(super) fn holder(&self, nonce: &str) -> PathBuf {
        self.root.join(format!("holder-{nonce}"))
    }

    pub(super) fn record(&self, nonce: &str) -> Result<Option<String>> {
        match std::fs::read_to_string(self.holder(nonce)) {
            Ok(record) => Ok(Some(record)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).context("reading what runs in a turn"),
        }
    }

    pub(super) fn leader(&self, nonce: &str) -> Result<Option<i32>> {
        self.record(nonce)?.map_or(Ok(None), |record| leader(&record))
    }

    pub(super) fn forget(&self, entry: &Entry) {
        std::fs::remove_file(self.holder(&entry.nonce)).unwrap_or_default();
    }
}
