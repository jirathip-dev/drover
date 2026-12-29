use anyhow::{anyhow, bail, ensure, Result};
use reqwest::Url;
use std::hash::{BuildHasher, RandomState};
use std::net::IpAddr;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

pub(crate) const ASK_AGAIN: Duration = Duration::from_mins(1);
const DROVER_BRANCHES: &str = "drover/";

static FINGERPRINTS: LazyLock<RandomState> = LazyLock::new(RandomState::new);

fn fingerprint(credential: Option<&str>) -> u64 {
    FINGERPRINTS.hash_one(credential)
}

pub(crate) fn keyed(name: &str, credential: Option<&str>) -> String {
    format!("{:016x}:{name}", fingerprint(credential))
}

struct Known {
    credential: u64,
    asked: Instant,
    login: Option<String>,
}

#[derive(Default)]
pub(crate) struct OwnLogin(Mutex<Option<Known>>);

impl OwnLogin {
    pub(crate) fn opened(
        &self,
        branch: &str,
        author: Option<&str>,
        credential: Option<&str>,
        read: impl FnOnce() -> Result<String>,
    ) -> bool {
        let Some(author) = author.filter(|_| branch.starts_with(DROVER_BRANCHES)) else {
            return false;
        };
        self.known(fingerprint(credential), read)
            .is_some_and(|own| own.eq_ignore_ascii_case(author))
    }

    fn known(&self, credential: u64, read: impl FnOnce() -> Result<String>) -> Option<String> {
        let slot = || self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = slot().as_ref().filter(|known| known.credential == credential) {
            if known.login.is_some() || known.asked.elapsed() < ASK_AGAIN {
                return known.login.clone();
            }
        }
        let login = filled(read().ok());
        *slot() = Some(Known {
            credential,
            asked: Instant::now(),
            login: login.clone(),
        });
        login
    }
}

fn is_loopback(host: &str) -> bool {
    let address = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost"
        || address
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

fn api_address(url: &str) -> Result<Url> {
    Url::parse(url).map_err(|e| anyhow!("api_url is not a valid address: {e}"))
}

pub(crate) fn token_host(api_base: &str) -> Result<String> {
    let url = api_address(api_base)?;
    let host = url.host_str().ok_or_else(|| anyhow!("api_url names no host"))?;
    match url.scheme() {
        "https" => {}
        "http" if is_loopback(host) => {}
        "http" => bail!("refusing to send a token to {host} over http://; use https:// in api_url"),
        other => bail!("api_url must start with https://, not {other}://"),
    }
    Ok(host.to_string())
}

pub(crate) fn ensure_same_origin(api_base: &str, link: &str) -> Result<()> {
    let (api, link) = (api_address(api_base)?, Url::parse(link)?);
    ensure!(
        api.origin() == link.origin(),
        "refusing to send the token for {} to another address, {}",
        api.origin().ascii_serialization(),
        link.origin().ascii_serialization()
    );
    Ok(())
}

pub(crate) fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

pub(crate) fn filled(token: Option<String>) -> Option<String> {
    token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_host;
    use crate::model::{HostConfig, ProviderKind};
    use crate::test_http::{serve, Seen};
    use serde_json::{json, Value};

    fn prs(provider: ProviderKind, login: &'static str) -> Result<(Vec<(u64, bool)>, Seen)> {
        let user = |name: &str| json!({ "login": name, "id": name, "uniqueName": format!("{name}@example.com") });
        let pr = move |number: u64, branch: &str, author: &str| {
            json!({
                "number": number, "title": "t", "state": "open", "user": user(author),
                "head": { "ref": branch, "sha": "aaaa" }, "base": { "ref": "staging", "sha": "bbbb" },
                "pullRequestId": number, "status": "active", "createdBy": user(author),
                "sourceRefName": format!("refs/heads/{branch}"), "targetRefName": "refs/heads/staging"
            })
        };
        let (base, seen) = serve(move |request| {
            if request.contains("/user ") || request.contains("/org/_apis/connectionData") {
                let me = json!({ "login": login, "authenticatedUser": { "id": login } });
                return (if login.is_empty() { 403 } else { 200 }, me.to_string());
            }
            let list = Value::from(vec![
                pr(1, "drover/issue-1", "Example-Bot"),
                pr(2, "drover/issue-2", "example-stranger"),
                pr(3, "feature/x", "example-bot"),
            ]);
            let wraps = provider == ProviderKind::Azure;
            (200, if wraps { json!({ "value": list }) } else { list }.to_string())
        })?;
        let host = build_host(&HostConfig {
            provider,
            slug: if provider == ProviderKind::Azure {
                "org/proj/app"
            } else {
                "org/app"
            }
            .into(),
            api_url: Some(base),
            web_base: "https://example.com/org/app".into(),
            token: Some("test-tok".into()),
            poll_ttl_secs: 60,
            timeout_secs: 5,
        })?;
        host.list_prs(false)?;
        host.invalidate_cache();
        let found = host.list_prs(false)?;
        Ok((found.iter().map(|p| (p.number, p.own_login)).collect(), seen))
    }

    #[test]
    fn a_pr_is_drovers_own_only_when_its_author_is_the_login_of_the_token() -> Result<()> {
        for provider in [ProviderKind::Github, ProviderKind::Azure, ProviderKind::Forgejo] {
            for (login, own) in [("example-bot", true), ("someone", false), ("", false)] {
                let (found, seen) = prs(provider, login)?;
                assert_eq!(found, [(1, own), (2, false), (3, false)], "{provider:?} as `{login}`");
                let asked = seen.count("/user ") + seen.count("/connectionData");
                assert_eq!(asked, 1, "{provider:?} as `{login}`: asked once");
            }
        }
        Ok(())
    }

    fn own_as(provider: ProviderKind, base: &str, token: &str) -> Result<Vec<bool>> {
        let host = build_host(&HostConfig {
            provider,
            slug: if provider == ProviderKind::Azure {
                "org/proj/shared"
            } else {
                "org/shared"
            }
            .into(),
            api_url: Some(base.into()),
            web_base: "https://example.com/org/shared".into(),
            token: Some(token.into()),
            poll_ttl_secs: 60,
            timeout_secs: 5,
        })?;
        let mut found = host.list_open_prs()?;
        found.extend(host.list_prs(false)?);
        Ok(found.iter().map(|p| p.own_login).collect())
    }

    #[test]
    fn another_token_never_gets_the_identity_the_first_one_left_in_the_cache() -> Result<()> {
        for provider in [ProviderKind::Github, ProviderKind::Azure, ProviderKind::Forgejo] {
            let first = match provider {
                ProviderKind::Azure => format!("Basic {}", crate::http::b64_encode(b":tok-first")),
                _ => "tok-first".into(),
            };
            let (base, seen) = serve(move |request| {
                let login = if request.contains(&first) {
                    "example-bot"
                } else {
                    "someone"
                };
                let user = json!({ "login": "example-bot", "id": "example-bot", "uniqueName": "bot@example.com" });
                let rest = json!([{
                    "number": 1, "title": "t", "state": "open", "user": user,
                    "head": { "ref": "drover/issue-1", "sha": "aaaa" }, "base": { "ref": "staging", "sha": "bbbb" },
                    "pullRequestId": 1, "status": "active", "createdBy": user,
                    "sourceRefName": "refs/heads/drover/issue-1", "targetRefName": "refs/heads/staging"
                }]);
                let answer = if request.contains("/user ") || request.contains("/connectionData") {
                    json!({ "login": login, "authenticatedUser": { "id": login } })
                } else if request.contains("/graphql") {
                    let node = json!({
                        "number": 1, "title": "t", "state": "OPEN", "author": user, "headRefName": "drover/issue-1",
                        "headRefOid": "aaaa", "baseRefName": "staging"
                    });
                    let page = json!({ "pageInfo": { "hasNextPage": false, "endCursor": null }, "nodes": [node] });
                    json!({ "data": { "repository": { "pullRequests": page } } })
                } else if provider == ProviderKind::Azure {
                    json!({ "value": rest })
                } else {
                    rest
                };
                (200, answer.to_string())
            })?;
            for (token, own) in [("tok-first", true), ("tok-second", false), ("tok-first", true)] {
                let found = own_as(provider, &base, token)?;
                assert_eq!(found, [own, own], "{provider:?} with {token}");
            }
            let asked = seen.count("/user ") + seen.count("/connectionData");
            assert_eq!(asked, 2, "{provider:?}: each login is asked for once and then cached");
        }
        Ok(())
    }

    #[test]
    fn one_host_asks_again_when_its_credential_changes() {
        let own = OwnLogin::default();
        let opened = |credential: &str, login: &str| {
            own.opened("drover/issue-1", Some("example-bot"), Some(credential), || {
                Ok(login.into())
            })
        };
        assert!(opened("one", "example-bot"));
        assert!(opened("one", "not asked"));
        assert!(!opened("two", "someone"));
        assert!(!opened("two", "example-bot"), "kept for this credential");
    }

    #[test]
    fn a_token_goes_only_over_https_or_to_this_machine() -> Result<()> {
        for (url, want) in [
            ("https://api.github.com", "api.github.com"),
            ("https://API.GitHub.com:443/", "api.github.com"),
            ("https://api.github.com@evil.example", "evil.example"),
            (
                "https://api.github.com.evil.example/api/v3",
                "api.github.com.evil.example",
            ),
            ("http://127.0.0.1:8080", "127.0.0.1"),
            ("http://localhost:8080", "localhost"),
            ("http://[::1]:8080", "[::1]"),
        ] {
            assert_eq!(token_host(url)?, want, "{url}");
        }
        for url in [
            "http://ghe.example.com/api/v3",
            "http://api.github.com",
            "http://localhost.evil.example",
            "http://127.0.0.1@evil.example",
            "http://10.0.0.5",
            "ftp://ghe.example.com",
            "ghe.example.com",
            "",
        ] {
            assert!(token_host(url).is_err(), "{url}");
        }
        Ok(())
    }

    #[test]
    fn a_link_to_another_origin_is_refused() {
        let api = "https://ghe.example.com/api/v3";
        assert!(ensure_same_origin(api, "https://ghe.example.com/api/v3/repositories/1/issues?page=2").is_ok());
        for link in [
            "https://other.example/api/v3/issues",
            "http://ghe.example.com/api/v3/issues",
            "https://ghe.example.com:8443/issues",
        ] {
            assert!(ensure_same_origin(api, link).is_err(), "{link}");
        }
    }
}
