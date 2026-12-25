use anyhow::{anyhow, bail, ensure, Result};
use reqwest::Url;
use std::net::IpAddr;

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
