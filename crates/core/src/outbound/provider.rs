use super::{Linux, Provider, Route};
use crate::db::outbound::Check;
use crate::process::run_capture;
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResultState {
    Waiting,
    Done(bool),
}

pub(super) trait Transport {
    fn send(&self, provider: Provider, path: &str, body: Option<Value>) -> Result<Value>;
}

pub(super) struct Cli;
mod azure;
mod github;

pub(super) trait Adapter {
    fn valid_project(&self, project: &str) -> bool;
    fn matches(&self, project: &str, url: &str) -> bool;
    fn workflow(&self, name: &str) -> bool;
    fn command(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Command>;
    fn verify(&self, remote: &Remote<'_>, sha: &str) -> Result<bool>;
    fn preflight(&self, _remote: &Remote<'_>, _linux: &Linux) -> Result<()> {
        Ok(())
    }
    fn publish(&self, remote: &Remote<'_>, sha: &str, passed: bool, description: &str) -> Result<u64>;
    fn dispatch(&self, remote: &Remote<'_>, linux: &Linux, sha: &str) -> Result<u64>;
    fn observe(&self, remote: &Remote<'_>, linux: &Linux, sha: &str, id: u64) -> Result<ResultState>;
    fn log_url(&self, remote: &Remote<'_>, id: u64) -> Result<String>;
}

impl Provider {
    pub(super) fn adapter(self) -> &'static dyn Adapter {
        match self {
            Self::Github => &github::Github,
            Self::Azure => &azure::Azure,
        }
    }
}

impl Transport for Cli {
    fn send(&self, provider: Provider, path: &str, body: Option<Value>) -> Result<Value> {
        let method = if body.is_some() { "POST" } else { "GET" };
        let mut cmd = provider.adapter().command(method, path, body.as_ref())?;
        let output = run_capture(&mut cmd, Duration::from_secs(10))?;
        ensure!(output.status.success(), "external CI request failed");
        serde_json::from_slice(&output.stdout).context("invalid external CI acknowledgement")
    }
}

pub(super) struct Remote<'a> {
    pub(super) route: &'a Route,
    pub(super) transport: &'a dyn Transport,
    pub(super) branch: &'a str,
}

fn positive(v: &Value, key: &str) -> Result<u64> {
    v.get(key)
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .context("missing delivery ID")
}

impl Remote<'_> {
    fn request(&self, path: &str, body: Option<Value>) -> Result<Value> {
        self.transport.send(self.route.provider, path, body)
    }

    pub(super) fn at(&self, sha: &str) -> Result<bool> {
        self.route.provider.adapter().verify(self, sha)
    }
    pub(super) fn preflight(&self, linux: &Linux) -> Result<()> {
        self.route.provider.adapter().preflight(self, linux)
    }
    pub(super) fn publish(&self, sha: &str, check: &Check) -> Result<u64> {
        let description = if check.head == sha {
            let result = if check.passed { "passed" } else { "failed" };
            format!("Verified checks {result}")
        } else {
            let short = check.head.get(..7).context("invalid checked commit")?;
            if check.passed {
                format!("Same files passed checks before the merge, at commit {short}")
            } else {
                format!("Same files failed a later check, at commit {short}")
            }
        };
        self.route
            .provider
            .adapter()
            .publish(self, sha, check.passed, &description)
    }
    fn status_with_context(&self, path: &str, body: &Value) -> Result<u64> {
        let context = body.get("context").context("missing status context")?;
        let state = body
            .get("state")
            .and_then(Value::as_str)
            .context("missing status state")?;
        let response = self.request(path, Some(body.clone()))?;
        ensure!(
            response.get("context") == Some(context) && response.get("state").and_then(Value::as_str) == Some(state),
            "mismatched commit status acknowledgement"
        );
        positive(&response, "id")
    }
    pub(super) fn dispatch(&self, linux: &Linux, sha: &str) -> Result<u64> {
        self.route.provider.adapter().dispatch(self, linux, sha)
    }
    pub(super) fn observe(&self, linux: &Linux, sha: &str, id: u64) -> Result<ResultState> {
        self.route.provider.adapter().observe(self, linux, sha, id)
    }
    pub(super) fn log_url(&self, id: u64) -> Result<String> {
        self.route.provider.adapter().log_url(self, id)
    }
}
