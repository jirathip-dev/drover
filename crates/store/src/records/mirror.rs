use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const STARTED: &str = "mirror-push-started";
pub const PUSHED: &str = "mirror-pushed";
pub const FAILED: &str = "mirror-failed";
pub(crate) const DRIFT: &str = "mirror-drift";

/// How long after its start a push without an answer may still be running on the host.
pub const MAY_RUN_SECS: i64 = 600;

/// Why a push failed. Texts from Git, SSH or Anvil can hold logins, so only this is kept of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PushReason {
    LeakRefused,
    LoginRefused,
    NamesUnknown,
    NoAnswer,
    NotReachable,
    SourceUnreadable,
    Other,
}

const LOGIN_REFUSED: [&str; 7] = [
    "authentication failed",
    "could not read username",
    "could not read password",
    "permission denied",
    "access denied",
    "returned error: 401",
    "returned error: 403",
];
const NOT_REACHABLE: [&str; 9] = [
    "could not resolve host",
    "dns error",
    "connection refused",
    "connection reset",
    "connection timed out",
    "operation timed out",
    "no route to host",
    "network is unreachable",
    "failed to connect",
];

impl PushReason {
    /// The reason in an answer that says the push failed.
    #[must_use]
    pub fn of_answer(text: &str) -> Self {
        let text = text.to_lowercase();
        let says = |parts: &[&str]| parts.iter().any(|part| text.contains(part));
        if text.contains("mirror push refused") && text.contains("leak detected") {
            Self::LeakRefused
        } else if says(&LOGIN_REFUSED) {
            Self::LoginRefused
        } else if says(&NOT_REACHABLE) {
            Self::NotReachable
        } else {
            Self::Other
        }
    }

    fn of_old_event(text: &str) -> Self {
        match Self::of_answer(text) {
            Self::LeakRefused => Self::LeakRefused,
            _ if text.contains("timed out") => Self::NoAnswer,
            _ if text.contains("is not a readable bare repository") => Self::SourceUnreadable,
            reason => reason,
        }
    }

    pub(crate) fn of_event(data: &Value) -> Self {
        let known = data.get("reason").and_then(|r| Self::deserialize(r).ok());
        let text = data.get("error").and_then(Value::as_str).unwrap_or_default();
        known.unwrap_or_else(|| Self::of_old_event(text))
    }
}

impl std::fmt::Display for PushReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::LeakRefused => "the leak scan refused the push",
            Self::LoginRefused => "the mirror refused the login",
            Self::NamesUnknown => "a file with private names cannot be used",
            Self::NoAnswer => "the push got no clear answer",
            Self::NotReachable => "Anvil or the mirror could not be reached",
            Self::SourceUnreadable => "the branch to push could not be read",
            Self::Other => "the push failed for another reason",
        })
    }
}

/// One push of `branch` at commit `sha` to a mirror.
#[derive(Debug, Clone, Copy)]
pub struct MirrorPush<'a> {
    pub repo: &'a str,
    pub remote: &'a str,
    pub branch: &'a str,
    pub sha: &'a str,
    pub leak_check: bool,
}

/// A push whose start is recorded. Its answers name that start, so they never end another push.
#[derive(Debug, Clone, Copy)]
pub struct StartedPush<'a> {
    pub(crate) push: MirrorPush<'a>,
    pub(crate) seq: i64,
}

/// A push that has no answer yet, or never got one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPush {
    pub seq: i64,
    pub sha: String,
    pub at: i64,
    /// Whether the caller stopped waiting for the answer.
    pub given_up: bool,
}

impl OpenPush {
    pub(crate) fn may_run(&self, now: i64) -> bool {
        now.saturating_sub(self.at) < MAY_RUN_SECS
    }

    /// Someone still waits for the answer, so what the mirror holds says nothing about this push.
    #[must_use]
    pub fn is_active(&self, now: i64) -> bool {
        !self.given_up && self.may_run(now)
    }
}

impl MirrorPush<'_> {
    fn event(&self, more: Value) -> Value {
        let mut data = Map::from_iter([
            ("remote_url".to_string(), json!(mirror_address(self.remote))),
            ("branch".to_string(), json!(self.branch)),
            ("sha".to_string(), json!(self.sha)),
        ]);
        if let Value::Object(more) = more {
            data.extend(more);
        }
        Value::Object(data)
    }

    pub(crate) fn unsent(&self) -> Value {
        self.event(Value::Null)
    }

    /// Nothing was sent, because the commit to push could not be read. This is no answer to any push.
    #[must_use]
    pub fn source_failed(&self) -> Value {
        self.event(json!({ "reason": PushReason::SourceUnreadable }))
    }

    /// Nothing was sent, because a file with private names cannot be used. `why` names the file.
    #[must_use]
    pub fn names_unknown(&self, why: &str) -> Value {
        self.event(json!({ "reason": PushReason::NamesUnknown, "detail": why }))
    }
}

impl StartedPush<'_> {
    fn answer(&self, mut more: Value) -> Value {
        if let Some(fields) = more.as_object_mut() {
            fields.insert("started".into(), json!(self.seq));
        }
        self.push.event(more)
    }

    /// The host confirmed the push of its commit, after the leak scan when one was asked for.
    #[must_use]
    pub fn pushed(&self) -> Value {
        self.answer(json!({ "leak_check": self.push.leak_check }))
    }

    /// The commit is on the mirror, but no answer said that it was scanned.
    #[must_use]
    pub fn seen(&self) -> Value {
        self.answer(json!({ "leak_check": false, "seen_on_remote": true }))
    }

    #[must_use]
    pub fn failed(&self, reason: PushReason) -> Value {
        self.answer(json!({ "reason": reason }))
    }

    /// No answer named the commit. `read` tells whether the mirror was read afterwards and lacked it.
    #[must_use]
    pub fn unanswered(&self, read: bool) -> Value {
        let landed = if read { "no" } else { "unknown" };
        self.answer(json!({ "reason": PushReason::NoAnswer, "landed": landed }))
    }
}

fn without_login(rest: &str) -> String {
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    format!("{host}{path}")
}

/// The address of a remote without login and query. HTTPS and SSH addresses of one place stay different.
#[must_use]
pub fn mirror_address(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => format!("{scheme}://{}", without_login(rest)),
        None => without_login(url),
    }
}

/// Host and path of a remote, without login, query or `.git`.
#[must_use]
pub fn public_remote(url: &str) -> String {
    let address = without_login(url.split_once("://").map_or(url, |(_, rest)| rest));
    let (host, path) = address.split_at(address.find('/').unwrap_or(address.len()));
    let place = format!("{}{path}", host.replacen(':', "/", 1));
    place.strip_suffix(".git").unwrap_or(&place).to_string()
}

pub(crate) fn public_data(kind: &str, mut data: Value) -> Value {
    if ![STARTED, PUSHED, FAILED, DRIFT].contains(&kind) {
        return data;
    }
    let reason = (kind == FAILED).then(|| PushReason::of_event(&data));
    if let Some(fields) = data.as_object_mut() {
        fields.remove("error");
        if let Some(reason) = reason {
            fields.insert("reason".into(), json!(reason));
        }
        if let Some(address) = fields.get("remote_url").and_then(Value::as_str).map(mirror_address) {
            fields.insert("remote_url".into(), json!(address));
        }
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_shows_no_login_and_no_query() {
        assert_eq!(public_remote("git@git.example.com:o/r.git"), "git.example.com/o/r");
        for (url, address) in [
            (
                "https://bot:hunter2@git.example.com/o/r.git?token=hunter3",
                "https://git.example.com/o/r.git",
            ),
            (
                "https://bot:pa'ss@git.example.com/o/r.git",
                "https://git.example.com/o/r.git",
            ),
            ("https://git.example.com?token=hunter3/x", "https://git.example.com"),
            ("ssh://git@git.example.com:22/o/r", "ssh://git.example.com:22/o/r"),
            ("git@git.example.com:o/r.git", "git.example.com:o/r.git"),
            ("/srv/a@b/r.git", "/srv/a@b/r.git"),
        ] {
            assert_eq!(mirror_address(url), address);
            assert_eq!(mirror_address(address), address, "an address does not change again");
        }
    }

    #[test]
    fn an_answer_and_an_old_event_each_give_one_reason() {
        use PushReason::{LeakRefused, LoginRefused, NoAnswer, NotReachable, Other, SourceUnreadable};
        for (text, answered, old) in [
            (
                "mirror push refused — potential secret leak detected: key in a: Permission denied.md",
                LeakRefused,
                LeakRefused,
            ),
            (
                "fatal: Authentication failed for 'https://x'",
                LoginRefused,
                LoginRefused,
            ),
            ("git@x: Permission denied (publickey).", LoginRefused, LoginRefused),
            (
                "ssh: connect to host x port 22: Operation timed out",
                NotReachable,
                NoAnswer,
            ),
            ("ssh: Could not resolve hostname x", NotReachable, NotReachable),
            ("source /x is not a readable bare repository", Other, SourceUnreadable),
            ("rejected (non-fast-forward)", Other, Other),
            ("", Other, Other),
        ] {
            assert_eq!(PushReason::of_answer(text), answered, "{text}");
            assert_eq!(PushReason::of_event(&json!({ "error": text })), old, "{text}");
        }
        let new = json!({ "reason": "not-reachable", "error": "timed out" });
        assert_eq!(PushReason::of_event(&new), NotReachable, "a recorded reason counts");
    }
}
