use crate::config::{Config, OutsideMask, WebhookConfig};
use crate::db::Store;
use crate::drive::Merged;
use crate::model::AskRecord;
use crate::needs_you::NeedItem;
use anyhow::Result;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const MAX_TIME_SECS: &str = "8";
const DRAIN: Duration = Duration::from_secs(10);
const PAUSES: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(120),
];
const PLAIN_FIELDS: [&str; 4] = ["id", "kind", "repo", "status"];
const MASK_NOTE: &str = "Drover left out private names. The whole text is in Drover itself.";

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

fn masked(value: &Value, mask: &OutsideMask) -> Value {
    match value {
        Value::String(text) => mask.apply(text).into(),
        Value::Array(items) => items.iter().map(|item| masked(item, mask)).collect(),
        Value::Object(fields) => {
            let field = |(key, value): (&String, &Value)| {
                let is_plain = PLAIN_FIELDS.contains(&key.as_str());
                (key.clone(), if is_plain { value.clone() } else { masked(value, mask) })
            };
            Value::Object(fields.iter().map(field).collect())
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
    }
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

    pub(crate) fn body(&self, full_data: Option<&OutsideMask>) -> String {
        let mut fields = Map::new();
        fields.insert("event".into(), json!(self.name));
        fields.insert("repo".into(), json!(self.repo));
        if let Some(issue) = self.issue {
            fields.insert("issue".into(), json!(issue));
        }
        for (key, value) in &self.labels {
            fields.insert((*key).into(), json!(value));
        }
        if let Some(mask) = full_data {
            let data = masked(&self.data, mask);
            if data != self.data {
                fields.insert("note".into(), MASK_NOTE.into());
            }
            fields.insert("data".into(), data);
        }
        Value::Object(fields).to_string()
    }
}

#[derive(Default)]
struct Sending {
    in_flight: usize,
    drains: usize,
}

#[derive(Default)]
pub(crate) struct Sender {
    sending: Mutex<Sending>,
    changed: Condvar,
}

struct InFlight(Arc<Sender>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.change(|s| s.in_flight = s.in_flight.saturating_sub(1));
    }
}

impl Sender {
    fn sending(&self) -> MutexGuard<'_, Sending> {
        self.sending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, change: impl FnOnce(&mut Sending)) {
        change(&mut self.sending());
        self.changed.notify_all();
    }

    pub(crate) fn dispatch(self: &Arc<Self>, cfg: &Config, event: &Event<'_>, store: &Arc<Mutex<Store>>) {
        for (number, hook) in (1_usize..).zip(&cfg.webhook) {
            if !hook.wants(event.name) {
                continue;
            }
            let mask = hook.full_data.then(|| cfg.outside_mask());
            let (hook, body) = (hook.clone(), event.body(mask.as_ref()));
            let (name, repo, issue) = (event.name, event.repo.to_string(), event.issue);
            let store = Arc::clone(store);
            self.change(|s| s.in_flight += 1);
            let sending = InFlight(Arc::clone(self));
            let spawned = std::thread::Builder::new()
                .name("drover-webhook".into())
                .spawn(move || {
                    sending.0.deliver(&hook, name, &body, |kind, mut said| {
                        if let Some(fields) = said.as_object_mut() {
                            fields.insert("event".into(), name.into());
                            fields.insert("webhook".into(), number.into());
                        }
                        if let Ok(store) = store.lock() {
                            drop(store.append_event(&repo, issue, kind, "drover", &said));
                        }
                    });
                });
            drop(spawned);
        }
    }

    fn deliver(&self, hook: &WebhookConfig, event: &str, body: &str, record: impl Fn(&str, Value)) {
        let tries = PAUSES.len() + 1;
        for (n, pause) in (1_usize..).zip(PAUSES.map(Some).into_iter().chain([None])) {
            let input = match load(hook, body) {
                Ok(input) => input,
                Err(err) => return record("webhook-skipped", json!({ "error": format!("{err:#}") })),
            };
            match send(event, &input) {
                Ok(()) if n == 1 => return,
                Ok(()) => return record("webhook-delivered", json!({ "try": n })),
                Err(why) => record("webhook-failed", json!({ "try": n, "of": tries, "error": why })),
            }
            if let Some(pause) = pause {
                drop(
                    self.changed
                        .wait_timeout_while(self.sending(), pause, |s| s.drains == 0),
                );
            }
        }
    }

    pub(crate) fn drain(&self) {
        self.change(|s| s.drains += 1);
        drop(
            self.changed
                .wait_timeout_while(self.sending(), DRAIN, |s| s.in_flight > 0),
        );
        self.change(|s| s.drains = s.drains.saturating_sub(1));
    }
}

fn load(hook: &WebhookConfig, body: &str) -> Result<String> {
    Ok(curl_input(&hook.load_url()?, hook.load_secret()?.as_deref(), body))
}

fn send(event: &str, input: &str) -> Result<(), String> {
    let (out, _) = crate::process::run_with_stdin(&mut curl(event), input.as_bytes())
        .map_err(|err| format!("curl did not run: {err:#}"))?;
    let status = String::from_utf8_lossy(&out.stdout);
    match (out.status.code(), status.trim()) {
        (Some(0), code) if code.starts_with('2') => Ok(()),
        (Some(0), code) => Err(format!("the receiver answered HTTP {code}")),
        (Some(6), _) => Err("the host name was not found".into()),
        (Some(7), _) => Err("no connection to the receiver".into()),
        (Some(28), _) => Err(format!("no answer within {MAX_TIME_SECS} seconds")),
        (code, _) => Err(format!("curl ended with code {}", code.unwrap_or(-1))),
    }
}

pub(crate) fn curl(event: &str) -> Command {
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "--globoff", "--max-time", MAX_TIME_SECS, "-X", "POST"])
        .args(["-o", "/dev/null", "-w", "%{http_code}"])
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
