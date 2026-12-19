//! Web Push (RFC 8030) with VAPID (RFC 8292) and `aes128gcm` payload encryption (RFC 8291), ported from v1.
//!
//! Subscriptions and the VAPID key live in `drover.db`; delivery shells out to `curl` like the host adapters.

use crate::model::AskRecord;
use aes_gcm::aead::{Aead, Generate, KeyInit};
use aes_gcm::Aes128Gcm;
use anyhow::{anyhow, bail, Context, Result};
use hkdf::Hkdf;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::io::Write;
use std::net::{IpAddr, ToSocketAddrs};
use std::process::{Command, Stdio};

/// One browser/PWA push subscription (`PushSubscription.toJSON()` shape, keys base64url).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushSubscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub created_at: i64,
}

/// What the service worker shows: `title`, `body`, and the page `url` a tap opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushMessage {
    pub title: String,
    pub body: String,
    pub url: String,
    /// Same-tag notifications replace each other on the device.
    pub tag: String,
}

impl PushMessage {
    /// An owner ask just opened.
    #[must_use]
    pub(crate) fn for_ask(ask: &AskRecord) -> Self {
        let title = match ask.issue {
            Some(n) => format!("{}#{n} needs you", ask.repo),
            None => format!("{} needs you", ask.repo),
        };
        Self {
            title,
            body: ask.question.clone(),
            url: "/#queue".into(),
            tag: format!("ask-{}", ask.id),
        }
    }

    /// `repo` entered rate-limit or repeated-failure recovery mode.
    #[must_use]
    pub(crate) fn for_escalation(repo: &str, kind: Escalation, detail: &str) -> Self {
        let (what, url) = match kind {
            Escalation::RateLimit => ("rate-limited", "/#lanes"),
            Escalation::Recovery => ("in recovery mode", "/#queue"),
        };
        Self {
            title: format!("{repo} is {what}"),
            body: detail.to_string(),
            url: url.into(),
            tag: format!("{}-{repo}", kind.as_str()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Escalation {
    RateLimit,
    Recovery,
}

impl Escalation {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateLimit => "rate-limit",
            Self::Recovery => "recovery",
        }
    }
}

const B64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Unpadded base64url.
#[must_use]
pub fn b64url_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk.first().copied().unwrap_or(0),
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let chars = chunk.len() + 1;
        for i in 0..chars {
            let shift = 18 - 6 * i;
            let idx = usize::try_from((n >> shift) & 0x3f).unwrap_or(0);
            if let Some(&c) = B64URL.get(idx) {
                out.push(char::from(c));
            }
        }
    }
    out
}

/// Decodes base64url or standard base64, padded or not.
pub fn b64url_decode(s: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for c in s.trim().trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => bail!("invalid base64 character {:?}", char::from(c)),
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((acc >> bits) & 0xff).unwrap_or(0));
        }
    }
    if bits >= 6 {
        bail!("truncated base64");
    }
    Ok(out)
}

/// A fresh random P-256 key.
pub fn generate_key() -> Result<SecretKey> {
    SecretKey::try_generate().map_err(|e| anyhow!("system RNG: {e}"))
}

/// The uncompressed public point (65 bytes).
#[must_use]
pub fn public_bytes(k: &SecretKey) -> Vec<u8> {
    k.public_key().to_sec1_point(false).as_bytes().to_vec()
}

pub(crate) fn key_from_b64(s: &str) -> Result<SecretKey> {
    SecretKey::from_slice(&b64url_decode(s)?).map_err(|_| anyhow!("invalid VAPID private key"))
}

#[must_use]
pub(crate) fn key_to_b64(k: &SecretKey) -> String {
    b64url_encode(&k.to_bytes())
}

/// Checks a subscription the browser handed us before it is stored.
pub(crate) fn validate(sub: &PushSubscription) -> Result<()> {
    let _ = Target::parse(&sub.endpoint)?;
    let p256dh = b64url_decode(&sub.p256dh).map_err(|e| anyhow!("p256dh: {e}"))?;
    // RFC 8291 §3.4 mixes the 65-byte uncompressed point into the key info; a compressed key would not decrypt.
    if p256dh.len() != 65 || PublicKey::from_sec1_bytes(&p256dh).is_err() {
        bail!("p256dh is not an uncompressed P-256 public key");
    }
    if b64url_decode(&sub.auth).map_err(|e| anyhow!("auth: {e}"))?.len() != 16 {
        bail!("auth must be 16 bytes");
    }
    Ok(())
}

/// Where a push endpoint points: an `https://` URL whose host is a public name or a public IP literal.
///
/// Endpoints come from API callers, so anything that could reach the daemon's own network (loopback, private,
/// link-local, cloud metadata, …) is refused here and again, after DNS, in [`Target::resolve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    /// Host as curl sees it in the URL (IPv6 without brackets).
    pub host: String,
    pub port: u16,
}

impl Target {
    pub(crate) fn parse(endpoint: &str) -> Result<Self> {
        let bad = || anyhow!("endpoint must be an https:// URL on a public host");
        let rest = endpoint.strip_prefix("https://").ok_or_else(bad)?;
        if endpoint.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(bad());
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if authority.contains('@') || authority.contains('%') {
            bail!("endpoint must not carry credentials or escapes in its host");
        }
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (h, tail) = v6.split_once(']').ok_or_else(bad)?;
            (h, tail)
        } else {
            authority.split_once(':').map_or((authority, ""), |(h, p)| (h, p))
        };
        let port = match port.strip_prefix(':').unwrap_or(port) {
            "" => 443,
            p => p.parse::<u16>().map_err(|_| bad())?,
        };
        // curl is handed the endpoint as stored, so the host pinned with `--resolve` must be the same name
        // curl sees. A trailing dot (`host.`) is a different name to curl, which would skip the pin and do
        // its own lookup, so it is refused rather than stripped.
        if host.ends_with('.') {
            bail!("endpoint host must not end in a dot");
        }
        let host = host.to_ascii_lowercase();
        if host.is_empty() || port == 0 {
            return Err(bad());
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            if !is_public(ip) {
                bail!("endpoint host {ip} is not a public address");
            }
        } else {
            let labels: Vec<&str> = host.split('.').collect();
            let tld = labels.last().copied().unwrap_or_default();
            // A real push service is a dotted DNS name whose TLD starts with a letter. That also rules out the
            // numeric shorthands curl and libc accept for IPs (`127.1`, `0x7f.1`, `2130706433`).
            let label_ok = |l: &&str| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
            if labels.len() < 2
                || !labels.iter().all(label_ok)
                || !tld.starts_with(|c: char| c.is_ascii_alphabetic())
                || matches!(tld, "localhost" | "local" | "internal" | "lan" | "home" | "arpa")
            {
                bail!("endpoint host `{host}` is not a public DNS name");
            }
        }
        Ok(Self { host, port })
    }

    /// Resolves the host and returns one address to pin curl to, refusing it if any address is not public
    /// (so a name that points at the daemon's own network, or flips there later, is never posted to).
    pub(crate) fn resolve(&self) -> Result<IpAddr> {
        let addrs: Vec<IpAddr> = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .with_context(|| format!("resolving push host {}", self.host))?
            .map(|a| a.ip())
            .collect();
        if let Some(ip) = addrs.iter().find(|ip| !is_public(**ip)) {
            bail!("push host {} resolves to non-public address {ip}", self.host);
        }
        addrs
            .first()
            .copied()
            .ok_or_else(|| anyhow!("push host {} has no addresses", self.host))
    }
}

/// Globally routable unicast only (a stable stand-in for the unstable `IpAddr::is_global`).
pub(crate) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19)))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let first = v6.segments().first().copied().unwrap_or(0);
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || first == 0x2001 && v6.segments().get(1).copied() == Some(0x0db8)
                || first == 0x0064
                || first == 0)
        }
    }
}

fn hkdf(salt: &[u8], ikm: &[u8], info: &[u8], out: &mut [u8]) -> Result<()> {
    Hkdf::<Sha256>::new(Some(salt), ikm)
        .expand(info, out)
        .map_err(|_| anyhow!("hkdf expand"))
}

/// Largest plaintext one push can carry: RFC 8291 §4 caps the whole `aes128gcm` body at 4096 bytes, less the
/// 86-byte header (salt, record size, key id), the 16-byte tag and the 1-byte padding delimiter.
pub(crate) const MAX_PLAINTEXT: usize = 4096 - 86 - 16 - 1;

/// The JSON `msg` sends, with `body` cut on a char boundary (ending in `…`) so it fits in [`MAX_PLAINTEXT`].
pub(crate) fn payload(msg: &PushMessage) -> Result<Vec<u8>> {
    let mut out = serde_json::to_vec(msg)?;
    let mut body: Vec<char> = msg.body.chars().collect();
    let mut cut = false;
    while out.len() > MAX_PLAINTEXT {
        if body.is_empty() {
            bail!(
                "push payload is {} bytes even with an empty body, over {MAX_PLAINTEXT}",
                out.len()
            );
        }
        // A char never serializes to fewer bytes than its UTF-8 length, so dropping chars worth `excess` raw
        // bytes (plus room for the ellipsis) removes at least that much JSON.
        let mut excess = out.len() - MAX_PLAINTEXT + if cut { 0 } else { '…'.len_utf8() };
        cut = true;
        while excess > 0 {
            match body.pop() {
                Some(c) => excess = excess.saturating_sub(c.len_utf8()),
                None => break,
            }
        }
        let text: String = body.iter().collect::<String>() + "…";
        out = serde_json::to_vec(&PushMessage {
            body: text,
            ..msg.clone()
        })?;
    }
    Ok(out)
}

/// RFC 8291 `aes128gcm` body for one subscription: a single record with `salt` and `eph`'s public key in its header.
pub(crate) fn encrypt(p256dh: &[u8], auth: &[u8], plain: &[u8], eph: &SecretKey, salt: &[u8; 16]) -> Result<Vec<u8>> {
    if plain.len() > MAX_PLAINTEXT {
        bail!(
            "push plaintext is {} bytes, over the {MAX_PLAINTEXT}-byte limit",
            plain.len()
        );
    }
    let ua = PublicKey::from_sec1_bytes(p256dh).map_err(|_| anyhow!("invalid p256dh"))?;
    let shared = p256::ecdh::diffie_hellman(eph.to_nonzero_scalar(), ua.as_affine());
    let as_pub = public_bytes(eph);
    let info = [b"WebPush: info\0".as_slice(), p256dh, &as_pub].concat();
    let (mut ikm, mut cek, mut nonce) = ([0u8; 32], [0u8; 16], [0u8; 12]);
    hkdf(auth, shared.raw_secret_bytes().as_slice(), &info, &mut ikm)?;
    hkdf(salt, &ikm, b"Content-Encoding: aes128gcm\0", &mut cek)?;
    hkdf(salt, &ikm, b"Content-Encoding: nonce\0", &mut nonce)?;
    let ct = Aes128Gcm::new(&cek.into())
        .encrypt(&nonce.into(), [plain, &[2]].concat().as_slice())
        .map_err(|_| anyhow!("aes-gcm encrypt"))?;
    let id_len = u8::try_from(as_pub.len()).map_err(|_| anyhow!("key id too long"))?;
    Ok([salt.as_slice(), &4096u32.to_be_bytes(), &[id_len], &as_pub, &ct].concat())
}

/// The ES256 VAPID JWT for `endpoint`'s origin, valid 12 h from `now`.
#[must_use]
pub(crate) fn jwt(k: &SecretKey, endpoint: &str, subject: &str, now: i64) -> String {
    let aud = endpoint.splitn(4, '/').take(3).collect::<Vec<_>>().join("/");
    let claims = serde_json::json!({"aud": aud, "exp": now + 12 * 3600, "sub": subject}).to_string();
    let msg = format!(
        "{}.{}",
        b64url_encode(br#"{"typ":"JWT","alg":"ES256"}"#),
        b64url_encode(claims.as_bytes())
    );
    let sig: Signature = SigningKey::from(k).sign(msg.as_bytes());
    format!("{msg}.{}", b64url_encode(&sig.to_bytes()))
}

/// Sends one encrypted push and returns the push service's HTTP status.
pub trait PushTransport: Send + Sync {
    fn post(&self, endpoint: &str, headers: &[(String, String)], body: &[u8]) -> Result<u16>;
}

/// Delivers via `curl` (body on stdin), like the host adapters and webhooks.
pub struct CurlTransport;

impl PushTransport for CurlTransport {
    fn post(&self, endpoint: &str, headers: &[(String, String)], body: &[u8]) -> Result<u16> {
        let target = Target::parse(endpoint)?;
        // An IP literal was already checked by `parse` and needs no DNS (and curl can't parse a `--resolve`
        // entry for a bare IPv6 host); a name is resolved, checked, and pinned.
        let pin = if target.host.parse::<IpAddr>().is_ok() {
            None
        } else {
            Some(target.resolve()?)
        };
        let mut child = Command::new("curl")
            .args(curl_args(&target, pin, endpoint, headers))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawning curl for web push")?;
        // Reap curl even when it exits before reading the whole body.
        let written = child.stdin.take().map(|mut stdin| stdin.write_all(body));
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!("curl: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        written.transpose().context("writing web push body to curl")?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0))
    }
}

/// curl's arguments for one push: HTTPS only, no proxy, URL globbing off (so `[1-9]` or `{a,b}` in a stored
/// endpoint is sent literally, once), and the host pinned to `pin` when it is a resolved DNS name.
pub(crate) fn curl_args(
    target: &Target,
    pin: Option<IpAddr>,
    endpoint: &str,
    headers: &[(String, String)],
) -> Vec<String> {
    let mut args: Vec<String> = ["--proto", "=https", "--noproxy", "*", "--globoff"]
        .map(String::from)
        .to_vec();
    if let Some(ip) = pin {
        let addr = match ip {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        };
        args.extend([
            "--resolve".to_string(),
            format!("{}:{}:{addr}", target.host, target.port),
        ]);
    }
    args.extend(
        [
            "-sS",
            "--max-time",
            "10",
            "-X",
            "POST",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "--data-binary",
            "@-",
        ]
        .map(String::from),
    );
    for (k, v) in headers {
        args.extend(["-H".to_string(), format!("{k}: {v}")]);
    }
    args.push(endpoint.to_string());
    args
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DeliveryReport {
    pub sent: usize,
    /// Endpoints the push service says are gone (404/410): the caller prunes them.
    pub gone: Vec<String>,
    pub errors: Vec<String>,
}

/// Encrypts and sends `msg` to every subscription once (no retry).
pub(crate) fn deliver(
    subs: &[PushSubscription],
    vapid: &SecretKey,
    subject: &str,
    ttl_secs: u64,
    msg: &PushMessage,
    now: i64,
    transport: &dyn PushTransport,
) -> DeliveryReport {
    let mut report = DeliveryReport::default();
    let payload = match payload(msg) {
        Ok(p) => p,
        Err(e) => {
            report.errors.push(format!("payload: {e}"));
            return report;
        }
    };
    let vapid_pub = b64url_encode(&public_bytes(vapid));
    for s in subs {
        let one = || -> Result<u16> {
            let _ = Target::parse(&s.endpoint)?;
            let salt = <[u8; 16]>::try_generate().map_err(|e| anyhow!("system RNG: {e}"))?;
            let body = encrypt(
                &b64url_decode(&s.p256dh)?,
                &b64url_decode(&s.auth)?,
                &payload,
                &generate_key()?,
                &salt,
            )?;
            let headers = vec![
                (
                    "Authorization".to_string(),
                    format!("vapid t={}, k={vapid_pub}", jwt(vapid, &s.endpoint, subject, now)),
                ),
                ("Content-Encoding".to_string(), "aes128gcm".to_string()),
                ("Content-Type".to_string(), "application/octet-stream".to_string()),
                ("TTL".to_string(), ttl_secs.to_string()),
                ("Urgency".to_string(), "high".to_string()),
                ("Topic".to_string(), topic(&msg.tag)),
            ];
            transport.post(&s.endpoint, &headers, &body)
        };
        let label = s.label.clone().unwrap_or_else(|| origin(&s.endpoint));
        match one() {
            Ok(200..=299) => report.sent += 1,
            Ok(404 | 410) => report.gone.push(s.endpoint.clone()),
            Ok(code) => report.errors.push(format!("{label}: HTTP {code}")),
            Err(e) => report.errors.push(format!("{label}: {e:#}")),
        }
    }
    report
}

/// RFC 8030 `Topic`: at most 32 base64url characters, so a newer push replaces a pending one with the same tag.
fn topic(tag: &str) -> String {
    tag.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect()
}

fn origin(endpoint: &str) -> String {
    endpoint.splitn(4, '/').take(3).collect::<Vec<_>>().join("/")
}

#[cfg(test)]
pub(crate) mod tests;
