use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupConfig {
    pub bucket: String,
    pub endpoint: String,
    pub access_key_file: PathBuf,
    pub secret_key_file: PathBuf,
    pub ssec_key_file: PathBuf,
    #[serde(default = "default_sync_interval")]
    pub sync_interval: String,
    #[serde(default)]
    pub extra_dbs: Vec<PathBuf>,
    /// Seconds a database may be ahead of its newest upload, or keep failing to sync, before it counts as a problem (default 600).
    #[serde(default = "default_max_lag_secs")]
    pub max_lag_secs: u32,
}

fn default_sync_interval() -> String {
    "1m".into()
}

fn default_max_lag_secs() -> u32 {
    600
}
