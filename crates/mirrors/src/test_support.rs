use crate::config::outbound::{Provider, Route};
use crate::config::{Config, MirrorConfig, ProviderKind, RepoConfig};
use crate::service_api::ServiceApi;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::VecDeque;

pub use crate::features::outbound::{outbound_pass, Evidence, Transport};

pub const SHA: &str = "123456789abcdef0123456789abcdef012345678";
pub(crate) const VALIDATED_DB: &str = "/srv/drover/state.db";
pub(crate) const FORGE: &str = "git@github.com:example/demo.git";

pub fn route() -> Route {
    Route {
        enabled: true,
        provider: Provider::Github,
        project: "example/demo".into(),
        publish_checks: true,
        linux: None,
    }
}

pub fn repo(r: Route) -> Result<RepoConfig> {
    Ok(RepoConfig {
        provider: ProviderKind::Anvil,
        slug: "demo".into(),
        batch_mirrors: true,
        integration: "staging".into(),
        outbound_ci: Some(r),
        mirror: vec![serde_json::from_value::<MirrorConfig>(
            json!({"remote_url":FORGE,"branch":"*"}),
        )?],
        ..Default::default()
    })
}

pub fn config(cfg: RepoConfig) -> Config {
    Config {
        state_db: VALIDATED_DB.into(),
        repo: [("demo".into(), cfg)].into(),
        ..Default::default()
    }
}

pub fn mirror(s: &impl ServiceApi, sha: &str, scan: bool) -> Result<()> {
    s.append_event(
        "demo",
        None,
        "mirror-pushed",
        "daemon",
        &json!({"sha":sha,"remote_url":FORGE,"branch":"staging","leak_check":scan}),
    )
}

pub fn gate(s: &impl ServiceApi, sha: &str, ok: bool) -> Result<()> {
    s.append_event(
        "demo",
        Some(1),
        if ok { "checks-pass" } else { "checks-fail" },
        "daemon",
        &json!({"head_sha":sha,"pr":11,"tail":"sensitive data"}),
    )
}

pub fn checks(sha: &str, state: &str) -> Value {
    json!([{"repo":"demo","name":"drover/checks","state":state,"sha":sha,"summary":"private text"}])
}

pub struct Source<'a>(pub &'a str, pub &'a str);
impl Evidence for Source<'_> {
    fn head(&self, _: &RepoConfig) -> Option<String> {
        Some(self.0.into())
    }
    fn checks(&self, _: &RepoConfig, sha: &str) -> Result<Value> {
        Ok(checks(sha, self.1))
    }
}

pub fn tip(sha: &str) -> Value {
    json!({"ref":"refs/heads/staging","object":{"type":"commit","sha":sha}})
}

#[derive(Default)]
pub struct Script {
    pub replies: RefCell<VecDeque<Value>>,
    pub posts: RefCell<Vec<(Provider, String, Value)>>,
}

impl Script {
    pub fn new(values: impl IntoIterator<Item = Value>) -> Self {
        Self {
            replies: RefCell::new(values.into_iter().collect()),
            ..Default::default()
        }
    }
}

impl Transport for Script {
    fn send(&self, provider: Provider, path: &str, body: Option<Value>) -> Result<Value> {
        if let Some(b) = body {
            self.posts.borrow_mut().push((provider, path.into(), b));
        }
        self.replies.borrow_mut().pop_front().context("no more network replies")
    }
}
