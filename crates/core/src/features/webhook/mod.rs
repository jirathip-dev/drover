use crate::config::WebhookConfig;
use crate::db::Store;
use crate::drive::Merged;
use crate::model::AskRecord;
use crate::needs_you::NeedItem;
use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const MAX_TIME_SECS: &str = "8";
const DRAIN: Duration = Duration::from_secs(10);

/// Standard RFC 2104 HMAC-SHA256 hex digest using sha2.
#[must_use]
pub fn hmac_sha256_hex(secret: &[u8], msg: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut key = [0u8; BLOCK];
    if secret.len() > BLOCK {
        let hashed = Sha256::digest(secret);
        for (dst, src) in key.iter_mut().zip(hashed.iter()) {
            *dst = *src;
        }
    } else {
        for (dst, src) in key.iter_mut().zip(secret.iter()) {
            *dst = *src;
        }
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for ((ip, op), k) in ipad.iter_mut().zip(opad.iter_mut()).zip(key.iter()) {
        *ip ^= *k;
        *op ^= *k;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let digest = outer.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        if write!(&mut out, "{b:02x}").is_err() {
            break;
        }
    }
    out
}

pub(crate) struct Event<'a> {
    name: &'static str,
    repo: &'a str,
    issue: Option<u64>,
    labels: Vec<(&'static str, &'a str)>,
    data: Value,
}

impl<'a> Event<'a> {
    pub(crate) fn ask(name: &'static str, ask: &'a AskRecord) -> Self {
        Self {
            name,
            repo: &ask.repo,
            issue: ask.issue,
            labels: vec![("ask_id", &ask.id), ("ask_kind", &ask.kind)],
            data: json!(ask),
        }
    }

    pub(crate) fn merged(repo: &'a str, merged: &Merged) -> Self {
        Self {
            name: "pr.merged",
            repo,
            issue: Some(merged.issue),
            labels: Vec::new(),
            data: json!({ "summary": merged.summary }),
        }
    }

    pub(crate) fn need(name: &'static str, item: &'a NeedItem) -> Self {
        Self {
            name,
            repo: &item.repo,
            issue: item.issue,
            labels: vec![("id", &item.id), ("kind", item.kind.as_str())],
            data: json!(item),
        }
    }

    pub(crate) fn body(&self, full_data: bool) -> String {
        let mut fields = Map::new();
        fields.insert("event".into(), json!(self.name));
        fields.insert("repo".into(), json!(self.repo));
        if let Some(issue) = self.issue {
            fields.insert("issue".into(), json!(issue));
        }
        for (key, value) in &self.labels {
            fields.insert((*key).into(), json!(value));
        }
        if full_data {
            fields.insert("data".into(), self.data.clone());
        }
        Value::Object(fields).to_string()
    }
}

#[derive(Default)]
pub(crate) struct Sender {
    in_flight: Mutex<usize>,
    done: Condvar,
}

struct InFlight(Arc<Sender>);

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut count = self.0.count();
        *count = count.saturating_sub(1);
        self.0.done.notify_all();
    }
}

impl Sender {
    fn count(&self) -> MutexGuard<'_, usize> {
        self.in_flight.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn dispatch(self: &Arc<Self>, hooks: &[WebhookConfig], event: &Event<'_>, store: &Arc<Mutex<Store>>) {
        for hook in hooks {
            if !hook.wants(event.name) {
                continue;
            }
            let (hook, body) = (hook.clone(), event.body(hook.full_data));
            let (name, repo, issue) = (event.name, event.repo.to_string(), event.issue);
            let store = Arc::clone(store);
            *self.count() += 1;
            let sending = InFlight(Arc::clone(self));
            let spawned = std::thread::Builder::new()
                .name("drover-webhook".into())
                .spawn(move || {
                    let _sending = sending;
                    if let Err(err) = send(&hook, name, &body) {
                        let detail = json!({ "event": name, "error": format!("{err:#}") });
                        if let Ok(store) = store.lock() {
                            drop(store.append_event(&repo, issue, "webhook-skipped", "drover", &detail));
                        }
                    }
                });
            drop(spawned);
        }
    }

    pub(crate) fn drain(&self) {
        drop(self.done.wait_timeout_while(self.count(), DRAIN, |count| *count > 0));
    }
}

fn send(hook: &WebhookConfig, event: &str, body: &str) -> Result<()> {
    let input = curl_input(&hook.load_url()?, hook.load_secret()?.as_deref(), body);
    let (_, written) = crate::process::feed_stdin(&mut curl(event), input.as_bytes()).context("running curl")?;
    written.context("writing to curl")
}

pub(crate) fn curl(event: &str) -> Command {
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "--globoff", "--max-time", MAX_TIME_SECS, "-X", "POST"])
        .args(["-H", "Content-Type: application/json"])
        .args(["-H", &format!("X-Drover-Event: {event}")])
        .args(["--config", "-"]);
    cmd
}

pub(crate) fn curl_input(url: &str, secret: Option<&str>, body: &str) -> String {
    let mut lines = format!("url = {}\ndata-binary = {}\n", quoted(url), quoted(body));
    if let Some(secret) = secret {
        let signature = hmac_sha256_hex(secret.as_bytes(), body.as_bytes());
        lines.push_str(&format!("header = \"X-Drover-Signature-256: sha256={signature}\"\n"));
    }
    lines
}

fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
