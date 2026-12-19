use crate::config::WebhookConfig;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::process::{Command, Stdio};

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

/// Dispatch an event to all matching configured webhooks (general, zero Cooee hardcoding).
pub(crate) fn dispatch(webhooks: &[WebhookConfig], event: &str, repo: &str, data: &Value) {
    if webhooks.is_empty() {
        return;
    }
    let payload = json!({
        "event": event,
        "repo": repo,
        "data": data,
    })
    .to_string();

    for hook in webhooks {
        if !hook.events.is_empty() && !hook.events.iter().any(|e| e == "*" || e == event) {
            continue;
        }
        let url = hook.url.clone();
        let ev = event.to_string();
        let body = payload.clone();
        let sig = if hook.secret.is_empty() {
            String::new()
        } else {
            format!("sha256={}", hmac_sha256_hex(hook.secret.as_bytes(), body.as_bytes()))
        };
        std::thread::spawn(move || {
            let mut cmd = Command::new("curl");
            cmd.args([
                "-sS",
                "--max-time",
                "8",
                "-X",
                "POST",
                "-H",
                "Content-Type: application/json",
                "-H",
                &format!("X-Drover-Event: {ev}"),
            ]);
            if !sig.is_empty() {
                cmd.args(["-H", &format!("X-Drover-Signature-256: {sig}")]);
            }
            cmd.args(["--data-binary", "@-", &url]);
            cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
            if let Ok(mut child) = cmd.spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    drop(stdin.write_all(body.as_bytes()));
                }
                drop(child.wait());
            }
        });
    }
}
