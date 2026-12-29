use crate::config::{ProviderKind, RepoConfig};
use crate::db::StoreAccess;
use crate::model::AskRecord;
use anyhow::Result;
use drover_har::redact::{prose_secret_leak, redact_lines};
use drover_leakscan::scan_labeled_texts;
use serde_json::json;

const EVENT_HELD: &str = "text-held";
const PUBLIC_FINDING_ASK_KIND: &str = "security-finding";
const SECURITY_WORDS: [&str; 16] = [
    "credentials",
    "csrf",
    "cve",
    "cwe",
    "idor",
    "password",
    "passwords",
    "rce",
    "secret",
    "secrets",
    "security",
    "sqli",
    "ssrf",
    "toctou",
    "xss",
    "xxe",
];
const SECURITY_STARTS: [&str; 16] = [
    "attack",
    "bypass",
    "exfiltrat",
    "exploit",
    "forger",
    "hijack",
    "impersonat",
    "inject",
    "malicious",
    "privilege",
    "spoof",
    "travers",
    "unauthenticat",
    "unauthori",
    "untrusted",
    "vulnerab",
];

/// Why a text stays off a tracker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    Secret,
    Security,
    Names,
}

impl Held {
    pub fn why(self) -> &'static str {
        match self {
            Self::Secret => "it holds something that looks like a secret",
            Self::Security => "it is about security and the tracker is public",
            Self::Names => "the file with the private names cannot be used",
        }
    }
}

/// A text that may go on the tracker of the repo it was cleaned for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleaned {
    pub text: String,
    pub redacted: bool,
}

#[must_use]
pub fn is_public(cfg: &RepoConfig) -> bool {
    cfg.provider == ProviderKind::Github
}

fn has_secret(text: &str) -> bool {
    prose_secret_leak(text).is_some() || !scan_labeled_texts([("", text)], &[]).is_clean()
}

/// The text without what looks like a secret, or `None` when a secret would stay in it.
#[must_use]
pub fn without_secrets(text: &str) -> Option<Cleaned> {
    if !has_secret(text) {
        return Some(Cleaned {
            text: text.to_string(),
            redacted: false,
        });
    }
    let text = redact_lines(text);
    (!has_secret(&text)).then_some(Cleaned { text, redacted: true })
}

fn is_about_security(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| SECURITY_WORDS.contains(&word) || SECURITY_STARTS.iter().any(|start| word.starts_with(start)))
}

/// Mask the repo's private names and check for secrets. A public tracker gets no part of a text with a secret, any other one gets the rest of it.
pub fn clean(cfg: &RepoConfig, text: &str) -> std::result::Result<Cleaned, Held> {
    let safe = without_secrets(text).ok_or(Held::Secret)?;
    if safe.redacted && is_public(cfg) {
        return Err(Held::Secret);
    }
    Ok(Cleaned {
        text: cfg.scrub_outgoing(&safe.text).map_err(|_| Held::Names)?,
        ..safe
    })
}

/// Like `clean`, for what a lane found: a public tracker does not get it when it is about security.
pub fn clean_finding(cfg: &RepoConfig, text: &str) -> std::result::Result<Cleaned, Held> {
    let safe = clean(cfg, text)?;
    if is_public(cfg) && is_about_security(text) {
        return Err(Held::Security);
    }
    Ok(safe)
}

/// Where a text for the tracker comes from.
#[derive(Clone, Copy)]
pub struct Origin<'a> {
    pub repo: &'a str,
    pub issue: Option<u64>,
    /// What the owner knows the text as, such as `review findings`.
    pub what: &'a str,
    pub actor: &'a str,
}

/// What goes on the tracker, and the id of the whole text when that is not all of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Posted {
    pub text: String,
    pub kept: Option<i64>,
    pub held: Option<Held>,
}

impl Origin<'_> {
    /// Turn a cleaned text into what is posted, keeping the whole `text` in the store when a part of it is left out.
    pub fn post(
        &self,
        store: StoreAccess<'_>,
        text: &str,
        cleaned: std::result::Result<Cleaned, Held>,
    ) -> Result<Posted> {
        let (shown, held) = match cleaned {
            Ok(Cleaned { text, redacted: false }) => {
                return Ok(Posted {
                    text,
                    kept: None,
                    held: None,
                })
            }
            Ok(safe) => (Some(safe.text), None),
            Err(why) => (None, Some(why)),
        };
        let id = store.with(|s| {
            let (id, is_new) = s.hold_text(self.repo, self.issue, self.what, text)?;
            if is_new {
                let data = json!({"what": self.what, "held_text": id, "why": held.unwrap_or(Held::Secret).why()});
                s.append_event(self.repo, self.issue, EVENT_HELD, self.actor, &data)?;
            }
            Ok(id)
        })?;
        let text = match shown {
            Some(text) => format!(
                "{text}\n\n_Drover left out what looks like a secret. The owner can read the whole text with `drover held \
                 {id}`._"
            ),
            None => format!("_Drover keeps this text on its own machine. The owner can read it with `drover held {id}`._"),
        };
        Ok(Posted {
            text,
            kept: Some(id),
            held,
        })
    }

    /// Tell the owner that a text is held, once for as long as an ask about it is open.
    pub fn ask(&self, store: StoreAccess<'_>, posted: &Posted, opened: &mut Vec<AskRecord>) -> Result<Option<String>> {
        let (Some(why), Some(id)) = (posted.held, posted.kept) else {
            return Ok(None);
        };
        let issue = self.issue.map_or_default(|n| format!("#{n}"));
        let lead = format!(
            "Drover keeps the {} of `{}{issue}` off the tracker",
            self.what, self.repo
        );
        let question = format!(
            "{lead}, because {}. Read it on Drover's machine with `drover held {id}`; `drover held` lists them all.",
            why.why()
        );
        store.with(|s| {
            let asks = s.list_asks(Some(self.repo), true)?;
            let known = asks
                .into_iter()
                .find(|a| a.kind == PUBLIC_FINDING_ASK_KIND && a.question.starts_with(&lead));
            if let Some(ask) = known {
                return Ok(Some(ask.id));
            }
            let options = ["Acknowledge".to_string()];
            let ask = s.create_ask(
                self.repo,
                None,
                PUBLIC_FINDING_ASK_KIND,
                &question,
                &options,
                self.actor,
            )?;
            opened.push(ask.clone());
            Ok(Some(ask.id))
        })
    }
}

#[cfg(test)]
mod tests;
