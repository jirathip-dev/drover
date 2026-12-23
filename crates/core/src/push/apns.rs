use super::{b64url_decode, b64url_encode};
use crate::config::ApnsConfig;
use anyhow::{anyhow, bail, ensure, Context, Result};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::SecretKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const ACTIVITY_ATTRIBUTES: &str = "DroverActivityAttributes";
const START_GAP_SECS: i64 = 60;
const URGENT_GAP_SECS: i64 = 15;
const ROUTINE_GAP_SECS: i64 = 60;
const END_CLAIM_SECS: i64 = 60;
const ACTIVITY_LIFETIME_SECS: i64 = 8 * 3600;
const COVER_SECS: i64 = ACTIVITY_LIFETIME_SECS - 300;
const P256_OID: &[u8] = &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const SEC1_SCALAR: &[u8] = &[0x02, 0x01, 0x01, 0x04, 0x20];
const PKCS8_BEGIN: &str = concat!("-----BEGIN ", "PRIV", "ATE KEY-----");
const SEC1_BEGIN: &str = concat!("-----BEGIN EC ", "PRIV", "ATE KEY-----");

/// Which Apple push service a token belongs to: `sandbox` (Xcode debug builds) or `production` (`TestFlight`, App Store).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApnsEnv {
    Sandbox,
    Production,
}

impl ApnsEnv {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::Production => "production",
        }
    }
}

/// What a token receives: alerts, Live Activity push-to-start, or updates to one running Live Activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenKind {
    Alert,
    Start,
    Update,
}

impl TokenKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Alert => "alert",
            Self::Start => "start",
            Self::Update => "update",
        }
    }
}

/// One registered APNs token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApnsToken {
    pub token: String,
    pub env: ApnsEnv,
    pub kind: TokenKind,
    /// The app's own id for the device. Required for alerts; links a start token to its device's running activity.
    pub device_id: Option<String>,
    /// The Live Activity an update token belongs to.
    pub activity_id: Option<String>,
    /// Started by hand (Pin Watch): kept updated, never ended by drover.
    pub pinned: bool,
}

impl ApnsToken {
    pub(crate) fn normalized(mut self) -> Result<Self> {
        ensure!(
            (32..=512).contains(&self.token.len())
                && self.token.len().is_multiple_of(2)
                && self.token.bytes().all(|b| b.is_ascii_hexdigit()),
            "token must be an APNs token in hex"
        );
        self.token.make_ascii_lowercase();
        for (name, id) in [("device_id", &self.device_id), ("activity_id", &self.activity_id)] {
            if let Some(id) = id {
                ensure!(
                    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic()),
                    "{name} must be 1 to 128 printable ASCII characters without spaces"
                );
            }
        }
        match self.kind {
            TokenKind::Alert => ensure!(self.device_id.is_some(), "device_id is required"),
            TokenKind::Start => {}
            TokenKind::Update => ensure!(
                self.activity_id.is_some(),
                "activity_id is required for an update token"
            ),
        }
        if self.kind != TokenKind::Update {
            self.activity_id = None;
            self.pinned = false;
        }
        Ok(self)
    }
}

/// Which tokens to forget: every field that is set must match. A token, device or activity has to be named.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenFilter {
    pub kinds: Vec<TokenKind>,
    pub token: Option<String>,
    pub env: Option<ApnsEnv>,
    pub device_id: Option<String>,
    pub activity_id: Option<String>,
}

impl TokenFilter {
    pub(crate) fn normalized(mut self) -> Result<Self> {
        ensure!(
            self.token.is_some() || self.device_id.is_some() || self.activity_id.is_some(),
            "name a token, device_id or activity_id to remove"
        );
        if let Some(token) = &mut self.token {
            token.make_ascii_lowercase();
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenRow {
    pub token: ApnsToken,
    pub registered_at: i64,
    pub sent: Option<String>,
    pub sent_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Warning {
    Disk,
    RateLimit,
    DriveError,
    Recovery,
}

impl Warning {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Disk => "disk",
            Self::RateLimit => "rate-limit",
            Self::DriveError => "drive-error",
            Self::Recovery => "recovery",
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Disk => "Disk space is running low.",
            Self::RateLimit => "Lanes are waiting on a rate limit or quota.",
            Self::DriveError => "A repo could not be driven.",
            Self::Recovery => "A repo entered recovery mode.",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Alert {
    Ask(String),
    Warning(Warning),
}

impl Alert {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Ask(_) => "ask",
            Self::Warning(w) => w.as_str(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Counters {
    pub open_asks: u64,
    pub active_lanes: u64,
    pub checking: u64,
    pub disk_free_gb: u64,
    pub alerts: u64,
}

impl Counters {
    pub(crate) fn needs_owner(&self) -> bool {
        self.open_asks > 0 || self.alerts > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    Start,
    Update { urgent: bool },
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Idle,
    Reset,
    Hold(i64),
    Send(Event),
}

pub(crate) const ENDED: &str = "end";

pub(crate) fn covers(update: &TokenRow, start: &TokenRow, now: i64) -> bool {
    update.token.kind == TokenKind::Update
        && update.token.env == start.token.env
        && update.token.device_id.is_some()
        && update.token.device_id == start.token.device_id
        && now.saturating_sub(update.registered_at) < COVER_SECS
}

pub(crate) fn plan(row: &TokenRow, state: &Counters, covered: bool, now: i64) -> Step {
    let age = now.saturating_sub(row.sent_at);
    let within = |secs: i64| (0..secs).contains(&age);
    let paced = |gap: i64, event: Event| {
        if within(gap) {
            Step::Hold(gap - age)
        } else {
            Step::Send(event)
        }
    };
    match row.token.kind {
        TokenKind::Alert => Step::Idle,
        TokenKind::Start if !state.needs_owner() => {
            if row.sent.is_some() {
                Step::Reset
            } else {
                Step::Idle
            }
        }
        TokenKind::Start if covered || (row.sent.is_some() && within(ACTIVITY_LIFETIME_SECS)) => Step::Idle,
        TokenKind::Start => paced(START_GAP_SECS, Event::Start),
        TokenKind::Update if !state.needs_owner() && !row.token.pinned => match row.sent.as_deref() {
            Some(ENDED) if within(END_CLAIM_SECS) => Step::Idle,
            None => paced(URGENT_GAP_SECS, Event::End),
            Some(_) => Step::Send(Event::End),
        },
        TokenKind::Update => {
            let shown = row
                .sent
                .as_deref()
                .and_then(|s| serde_json::from_str::<Counters>(s).ok());
            if shown.as_ref() == Some(state) {
                return Step::Idle;
            }
            let urgent = shown.is_none_or(|s| (s.open_asks, s.alerts) != (state.open_asks, state.alerts));
            let gap = if urgent { URGENT_GAP_SECS } else { ROUTINE_GAP_SECS };
            paced(gap, Event::Update { urgent })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Push {
    channel: &'static str,
    priority: u8,
    expiration: Option<i64>,
    collapse_id: Option<String>,
    payload: Value,
}

impl Push {
    pub(crate) fn alert(alert: &Alert, ttl_secs: u64, now: i64) -> Self {
        let kind = alert.kind();
        let (text, url, collapse, ask) = match alert {
            Alert::Ask(id) => (
                "A question needs your answer.",
                format!("drover://asks/{id}"),
                format!("ask-{id}"),
                Some(id),
            ),
            Alert::Warning(w) => (w.text(), "drover://status".to_string(), format!("status-{kind}"), None),
        };
        let mut payload = json!({
            "aps": { "alert": { "title": "Drover", "body": text }, "sound": "default" },
            "kind": kind,
            "url": url,
        });
        if let (Some(id), Some(map)) = (ask, payload.as_object_mut()) {
            map.insert("ask_id".into(), json!(id));
        }
        Self {
            channel: "alert",
            priority: 10,
            expiration: Some(now.saturating_add(i64::try_from(ttl_secs).unwrap_or(i64::MAX))),
            collapse_id: Some(collapse),
            payload,
        }
    }

    pub(crate) fn activity(event: Event, state: &Counters, now: i64) -> Self {
        let mut aps = json!({ "timestamp": now, "content-state": state });
        let (name, priority, extra) = match event {
            Event::Start => (
                "start",
                10,
                json!({
                    "attributes-type": ACTIVITY_ATTRIBUTES,
                    "attributes": {},
                    "alert": { "title": "Drover", "body": "The fleet needs you." },
                }),
            ),
            Event::Update { urgent } => ("update", if urgent { 10 } else { 5 }, json!({})),
            Event::End => ("end", 10, json!({ "dismissal-date": now })),
        };
        if let (Some(aps), Value::Object(extra)) = (aps.as_object_mut(), extra) {
            aps.insert("event".into(), json!(name));
            aps.extend(extra);
        }
        Self {
            channel: "liveactivity",
            priority,
            expiration: None,
            collapse_id: None,
            payload: json!({ "aps": aps }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Sent,
    Gone,
    Refused(String),
}

pub(crate) fn check_relay_url(url: &str) -> Result<()> {
    let bad = || anyhow!("push.apns.relay_url must be http:// on a loopback host, such as http://127.0.0.1:7790/push");
    let rest = url.strip_prefix("http://").ok_or_else(bad)?;
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(bad());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let (host, tail) = match authority.strip_prefix('[') {
        Some(v6) => v6.split_once(']').ok_or_else(bad)?,
        None => authority.find(':').map_or((authority, ""), |at| authority.split_at(at)),
    };
    let port_ok = tail.is_empty()
        || tail
            .strip_prefix(':')
            .is_some_and(|p| p.parse::<u16>().is_ok_and(|p| p > 0));
    let loopback = host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if port_ok && loopback {
        Ok(())
    } else {
        Err(bad())
    }
}

fn pem_key(pem: &str) -> Result<SecretKey> {
    let bad = || anyhow!("app_identity_key_file is not a PEM P-256 private key");
    let body: String = pem
        .lines()
        .map(str::trim)
        .skip_while(|l| !matches!(*l, PKCS8_BEGIN | SEC1_BEGIN))
        .skip(1)
        .take_while(|l| !l.starts_with("-----END"))
        .collect();
    let der = b64url_decode(&body).map_err(|_| bad())?;
    if !der.windows(P256_OID.len()).any(|w| w == P256_OID) {
        return Err(bad());
    }
    let at = der
        .windows(SEC1_SCALAR.len())
        .position(|w| w == SEC1_SCALAR)
        .ok_or_else(bad)?
        + SEC1_SCALAR.len();
    let scalar = der.get(at..at + 32).ok_or_else(bad)?;
    SecretKey::from_slice(scalar).map_err(|_| bad())
}

fn load_key(path: &Path) -> Result<SecretKey> {
    let mode = std::fs::metadata(path)
        .context("reading app_identity_key_file")?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        bail!("app_identity_key_file must be readable only by its owner (chmod 600)");
    }
    pem_key(&std::fs::read_to_string(path).context("reading app_identity_key_file")?)
}

fn apple_reason(body: &str) -> Option<String> {
    let reason = serde_json::from_str::<Value>(body)
        .ok()?
        .get("reason")?
        .as_str()?
        .to_string();
    let plain = (1..=40).contains(&reason.len()) && reason.bytes().all(|b| b.is_ascii_alphabetic());
    plain.then_some(reason)
}

fn outcome(status: u16, body: &str) -> Outcome {
    let reason = apple_reason(body);
    match (status, reason.as_deref()) {
        (200..=299, _) => Outcome::Sent,
        (410, _) | (400, Some("BadDeviceToken" | "Unregistered")) => Outcome::Gone,
        (_, Some(why)) => Outcome::Refused(format!("HTTP {status} {why}")),
        (_, None) => Outcome::Refused(format!("HTTP {status}")),
    }
}

pub(crate) struct Relay {
    url: String,
    bundle_id: String,
    key: SecretKey,
}

impl Relay {
    pub(crate) fn open(cfg: &ApnsConfig) -> Result<Option<Self>> {
        let (true, Some(url), Some(bundle_id), Some(key)) =
            (cfg.enabled, &cfg.relay_url, &cfg.bundle_id, &cfg.app_identity_key_file)
        else {
            return Ok(None);
        };
        check_relay_url(url)?;
        Ok(Some(Self {
            url: url.clone(),
            bundle_id: bundle_id.clone(),
            key: load_key(key)?,
        }))
    }

    pub(crate) fn send(&self, to: &ApnsToken, push: &Push, now: i64) -> Result<Outcome> {
        let topic = match push.channel {
            "alert" => self.bundle_id.clone(),
            kind => format!("{}.push-type.{kind}", self.bundle_id),
        };
        let mut request = json!({
            "token": to.token,
            "env": to.env,
            "topic": topic,
            "push_type": push.channel,
            "priority": push.priority,
            "payload": push.payload,
        });
        if let Some(map) = request.as_object_mut() {
            if let Some(at) = push.expiration {
                map.insert("expiration".into(), json!(at));
            }
            if let Some(id) = &push.collapse_id {
                map.insert("collapse_id".into(), json!(id));
            }
        }
        let body = request.to_string();
        let signature: Signature = SigningKey::from(&self.key).sign(format!("{now}.{body}").as_bytes());
        let headers = [
            "Content-Type: application/json".to_string(),
            "Expect:".to_string(),
            format!("X-Relay-App: {}", self.bundle_id),
            format!("X-Relay-Timestamp: {now}"),
            format!("X-Relay-Signature: {}", b64url_encode(&signature.to_bytes())),
        ];
        let mut cmd = Command::new("curl");
        cmd.args(["-q", "--proto", "=http", "--noproxy", "*", "--globoff", "-sS"])
            .args(["--connect-timeout", "2", "--max-time", "5", "--max-filesize", "65536"])
            .args(["-X", "POST", "-w", "\n%{http_code}", "--data-binary", "@-"]);
        for header in &headers {
            cmd.args(["-H", header]);
        }
        let (out, written) =
            crate::process::run_with_stdin(cmd.arg(&self.url), body.as_bytes()).context("spawning curl for APNs")?;
        if !out.status.success() {
            bail!("relay unreachable (curl exit {})", out.status.code().unwrap_or(-1));
        }
        written.context("writing the APNs request to curl")?;
        let answer = String::from_utf8_lossy(&out.stdout);
        let (said, status) = answer.rsplit_once('\n').unwrap_or(("", &answer));
        Ok(outcome(status.trim().parse().unwrap_or(0), said))
    }
}

#[cfg(test)]
pub(crate) mod tests;
