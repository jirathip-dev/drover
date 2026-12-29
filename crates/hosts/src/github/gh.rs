use super::GITHUB_API_HOST;
use crate::login::{filled, ASK_AGAIN};
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

pub(super) const GH_TOKEN_VARS: [&str; 4] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
];

type GhLogins = BTreeMap<String, (Instant, Option<String>)>;

static GH_LOGINS: Mutex<GhLogins> = Mutex::new(BTreeMap::new());

pub(super) fn gh_token_command(host: &str) -> Command {
    let mut cmd = Command::new("gh");
    cmd.args(["auth", "token"]).arg(format!("--hostname={host}"));
    for key in GH_TOKEN_VARS {
        cmd.env_remove(key);
    }
    cmd
}

pub(super) fn gh_login(host: &str) -> Option<String> {
    let mut logins = GH_LOGINS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((asked, token)) = logins.get(host) {
        if token.is_some() || asked.elapsed() < ASK_AGAIN {
            return token.clone();
        }
    }
    let out = gh_token_command(host).output().ok().filter(|out| out.status.success());
    let token = filled(out.map(|out| String::from_utf8_lossy(&out.stdout).into_owned()));
    logins.insert(host.to_string(), (Instant::now(), token.clone()));
    token
}

pub(super) fn gh_host(api_host: &str) -> Option<&str> {
    if api_host == GITHUB_API_HOST {
        return Some("github.com");
    }
    if api_host == "github.com" || api_host.ends_with(".github.com") {
        return None;
    }
    let tenant = api_host.strip_prefix("api.").filter(|h| h.ends_with(".ghe.com"));
    Some(tenant.unwrap_or(api_host))
}
