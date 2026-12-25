use crate::config::Config;
use crate::db::Store;
use crate::release;
use anyhow::Result;
use serde_json::{json, Value};

pub(crate) const STARTED: &str = "self-update-started";
pub(crate) const FAILED: &str = "self-update-failed";
const DONE: &str = "self-update-done";
const ROLLED_BACK: &str = "self-update-rolled-back";
pub(crate) const KINDS: [&str; 4] = [STARTED, DONE, ROLLED_BACK, FAILED];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Build {
    pub(crate) tag: String,
    pub(crate) sha: String,
    pub(crate) from: Option<String>,
}

impl Build {
    pub(crate) fn new(channel: &str, sha: &str, live: Option<&str>) -> Self {
        Self {
            tag: release::tag(channel, sha),
            sha: sha.into(),
            from: live.map(|live| release::tag(channel, live)),
        }
    }

    pub(crate) fn event(&self, more: &Value) -> Value {
        let mut data = json!({"build": self.tag, "sha": self.sha, "from": self.from});
        if let (Some(data), Some(more)) = (data.as_object_mut(), more.as_object()) {
            data.extend(more.clone());
        }
        data
    }
}

#[derive(Debug)]
pub(crate) struct RolledBack(pub(crate) String);

impl std::fmt::Display for RolledBack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the new serve is not healthy: rolled back to the old binary{}",
            self.0
        )
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Tried {
    build: Build,
    kind: &'static str,
    error: Option<String>,
}

impl Tried {
    pub(crate) fn new(build: Build, done: &Result<()>) -> Self {
        let kind = match done {
            Ok(()) => DONE,
            Err(e) if e.downcast_ref::<RolledBack>().is_some() => ROLLED_BACK,
            Err(_) => FAILED,
        };
        Self {
            build,
            kind,
            error: done.as_ref().err().map(|e| format!("{e:#}")),
        }
    }

    pub(crate) fn record(&self, store: &Store, cfg: &Config, actor: &str) -> Result<()> {
        let more = self.error.as_ref().map_or(json!({}), |error| json!({"error": error}));
        let repo = &cfg.self_update.drover.repo;
        store.append_event(repo, None, self.kind, actor, &self.build.event(&more))?;
        Ok(())
    }
}
