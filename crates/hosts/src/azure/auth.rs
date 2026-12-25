use crate::http::b64_encode;
use crate::login::{filled, token_host};
use anyhow::{ensure, Result};
use serde_json::Value;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

const AZURE_DEVOPS_RESOURCE: &str = "499b84ac-1321-427f-aa17-267ca6975798";
const AZURE_API_HOST: &str = "dev.azure.com";
const EARLY_SECS: i64 = 240;
const ASK_AGAIN_SECS: i64 = 60;
const UNKNOWN_LIFE_SECS: i64 = 600;

static SHARED_LOGIN: OnceLock<Arc<CliLogin>> = OnceLock::new();

pub(super) fn now() -> i64 {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    i64::try_from(secs).unwrap_or(0)
}

#[derive(Clone)]
pub(super) struct CliToken {
    value: String,
    expires: i64,
}

type Lookup = dyn Fn() -> Option<CliToken> + Send + Sync;

#[derive(Default)]
struct Held {
    token: Option<CliToken>,
    asked: Option<i64>,
}

pub(super) struct CliLogin {
    lookup: Box<Lookup>,
    held: Mutex<Held>,
}

impl CliLogin {
    pub(super) fn new(lookup: impl Fn() -> Option<CliToken> + Send + Sync + 'static) -> Self {
        Self {
            lookup: Box::new(lookup),
            held: Mutex::default(),
        }
    }

    fn renew(&self, held: &mut Held, now: i64) {
        if held.asked.is_some_and(|at| now < at.saturating_add(ASK_AGAIN_SECS)) {
            return;
        }
        held.asked = Some(now);
        if let Some(token) = (self.lookup)() {
            held.token = Some(token);
        }
    }

    fn token(&self, now: i64) -> Option<String> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let left = held.token.as_ref().map_or(0, |t| t.expires.saturating_sub(now));
        if left <= EARLY_SECS {
            self.renew(&mut held, now);
        }
        let live = held.token.as_ref().filter(|t| t.expires > now);
        live.map(|t| t.value.clone())
    }

    fn replace(&self, refused: &str, now: i64) -> bool {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let is_refused = |held: &Held| held.token.as_ref().is_none_or(|t| t.value == refused);
        if is_refused(&held) {
            self.renew(&mut held, now);
        }
        !is_refused(&held)
    }
}

fn parse_cli_token(raw: &[u8], now: i64) -> Option<CliToken> {
    let reply: Value = serde_json::from_slice(raw).ok()?;
    let value = reply.get("accessToken")?.as_str()?.trim().to_string();
    let expires = reply.get("expires_on").and_then(Value::as_i64);
    (!value.is_empty()).then(|| CliToken {
        value,
        expires: expires.unwrap_or_else(|| now.saturating_add(UNKNOWN_LIFE_SECS)),
    })
}

fn ask_az() -> Option<CliToken> {
    let resource = ["--resource", AZURE_DEVOPS_RESOURCE, "--output", "json"];
    let out = Command::new("az")
        .args(["account", "get-access-token"])
        .args(resource)
        .output()
        .ok()?;
    parse_cli_token(&out.stdout, now()).filter(|_| out.status.success())
}

pub(super) enum AzureAuth {
    Pat(String),
    Cli(Arc<CliLogin>),
}

impl AzureAuth {
    pub(super) fn resolve(
        api_base: &str,
        explicit: Option<&str>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let host = token_host(api_base)?;
        if let Some(pat) = filled(explicit.map(str::to_string)) {
            return Ok(Self::Pat(pat));
        }
        ensure!(
            host == AZURE_API_HOST,
            "no login for the Azure DevOps server {host}: set the repo's `token_file`"
        );
        let mut keys = ["AZURE_DEVOPS_EXT_PAT", "AZDO_PAT"].into_iter();
        Ok(match keys.find_map(|key| filled(env(key))) {
            Some(pat) => Self::Pat(pat),
            None => Self::Cli(Arc::clone(SHARED_LOGIN.get_or_init(|| Arc::new(CliLogin::new(ask_az))))),
        })
    }

    pub(super) fn header(&self, now: i64) -> Option<String> {
        match self {
            Self::Pat(pat) => Some(format!("Basic {}", b64_encode(format!(":{pat}").as_bytes()))),
            Self::Cli(login) => login.token(now).map(|token| format!("Bearer {token}")),
        }
    }

    pub(super) fn replace(&self, refused: Option<&str>, now: i64) -> bool {
        match self {
            Self::Pat(_) => false,
            Self::Cli(login) => {
                let refused = refused.and_then(|header| header.strip_prefix("Bearer "));
                login.replace(refused.unwrap_or_default(), now)
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    pub(in crate::azure) fn numbered_login(expires: impl Fn(i64) -> Option<i64> + Send + Sync + 'static) -> CliLogin {
        let asked = AtomicI64::new(0);
        CliLogin::new(move || {
            let n = asked.fetch_add(1, Ordering::Relaxed) + 1;
            let value = format!("token-{n}");
            expires(n).map(|expires| CliToken { value, expires })
        })
    }

    #[test]
    fn a_cli_token_is_replaced_before_it_expires_and_a_later_login_is_noticed() {
        let login = numbered_login(|n| (n != 1 && n != 3).then_some(n * 10_000));
        assert_eq!(login.token(0), None, "not logged in yet");
        assert_eq!(login.token(59), None, "az is not asked for every request");
        assert_eq!(login.token(60).as_deref(), Some("token-2"));
        assert_eq!(login.token(19_000).as_deref(), Some("token-2"));
        assert_eq!(
            login.token(19_800).as_deref(),
            Some("token-2"),
            "a failed renewal keeps a live token"
        );
        assert_eq!(login.token(19_900).as_deref(), Some("token-4"));
    }

    #[test]
    fn a_refused_token_is_replaced_once_and_an_unchanged_one_is_not_sent_again() {
        let login = numbered_login(|n| Some(n * 100_000));
        assert_eq!(login.token(0).as_deref(), Some("token-1"));
        assert!(!login.replace("token-1", 30), "az has only just answered");
        assert!(login.replace("token-1", 60));
        assert!(login.replace("token-1", 61), "another request already replaced it");
        assert_eq!(login.token(61).as_deref(), Some("token-2"));
        let same = CliLogin::new(|| parse_cli_token(br#"{"accessToken":"same"}"#, 0));
        assert_eq!(same.token(0).as_deref(), Some("same"));
        assert!(!same.replace("same", 100));
        assert_eq!(same.token(UNKNOWN_LIFE_SECS), None);
    }

    #[test]
    fn the_expiry_is_read_from_the_az_answer() {
        let read = |raw: &str| parse_cli_token(raw.as_bytes(), 5).map(|t| (t.value, t.expires));
        let full = r#"{"accessToken":"t","expiresOn":"2026-12-24 13:00:00.000000","expires_on":1798117200}"#;
        assert_eq!(read(full), Some(("t".into(), 1_798_117_200)));
        assert_eq!(
            read(r#"{"accessToken":"t"}"#),
            Some(("t".into(), 5 + UNKNOWN_LIFE_SECS))
        );
        assert_eq!(read(r#"{"accessToken":""}"#), None);
        assert_eq!(read("Please run 'az login'"), None);
    }
}
