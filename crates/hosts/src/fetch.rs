use reqwest::header::LOCATION;
use reqwest::Url;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
pub enum FetchError {
    Refused(String),
    Failed(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Refused(why) | Self::Failed(why)) = self;
        f.write_str(why)
    }
}

impl std::error::Error for FetchError {}

#[derive(Debug, Clone, Copy)]
pub struct FetchLimits {
    pub bytes: usize,
    pub time: Duration,
    pub redirects: usize,
}

fn refused(why: impl Into<String>) -> FetchError {
    FetchError::Refused(why.into())
}

fn failed(what: &str, err: reqwest::Error) -> FetchError {
    FetchError::Failed(format!("{what}: {:#}", anyhow::Error::new(err.without_url())))
}

/// Download an untrusted link, connecting only to public addresses. Every hop is resolved once, checked, and pinned to the checked addresses. Blocks, so never call it from async code.
pub fn fetch_public(url: &str, limits: FetchLimits) -> Result<Vec<u8>, FetchError> {
    fetch(url, limits, |addr| is_public(addr.ip()))
}

fn fetch(url: &str, limits: FetchLimits, allowed: impl Fn(SocketAddr) -> bool) -> Result<Vec<u8>, FetchError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| FetchError::Failed(format!("starting the download: {e}")))?;
    let outcome = rt.block_on(async { tokio::time::timeout(limits.time, follow(url, limits, &allowed)).await });
    rt.shutdown_background();
    outcome.unwrap_or_else(|_| {
        let secs = limits.time.as_secs();
        Err(FetchError::Failed(format!("the download took longer than {secs}s")))
    })
}

async fn follow(url: &str, limits: FetchLimits, allowed: &impl Fn(SocketAddr) -> bool) -> Result<Vec<u8>, FetchError> {
    let mut url = Url::parse(url).map_err(|e| refused(format!("not a link: {e}")))?;
    for _ in 0..=limits.redirects {
        let resp = open(&url, allowed).await?;
        let status = resp.status();
        if !status.is_redirection() {
            if !status.is_success() {
                return Err(FetchError::Failed(format!("the link answered HTTP {status}")));
            }
            return read_body(resp, limits.bytes).await;
        }
        let next = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| FetchError::Failed(format!("the link answered HTTP {status} without a target")))?;
        url = url
            .join(next)
            .map_err(|e| refused(format!("the redirect is not a link: {e}")))?;
    }
    Err(refused(format!(
        "the link redirects more than {} times",
        limits.redirects
    )))
}

async fn open(url: &Url, allowed: &impl Fn(SocketAddr) -> bool) -> Result<reqwest::Response, FetchError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(refused("only http and https links are allowed"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(refused("the link holds a login"));
    }
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return Err(refused("the link has no host"));
    };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((bare, port))
        .await
        .map_err(|e| FetchError::Failed(format!("finding {host}: {e}")))?
        .collect();
    if addrs.is_empty() || !addrs.iter().all(|addr| allowed(*addr)) {
        return Err(refused(format!("{host} is not a public address")));
    }
    let client = reqwest::Client::builder()
        .user_agent("drover/0.1")
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, &addrs)
        .build()
        .map_err(|e| failed("starting the download", e))?;
    let resp = client
        .get(url.clone())
        .send()
        .await
        .map_err(|e| failed("downloading", e))?;
    if resp.remote_addr().is_some_and(|addr| !allowed(addr)) {
        return Err(refused(format!("{host} is not a public address")));
    }
    Ok(resp)
}

async fn read_body(mut resp: reqwest::Response, max: usize) -> Result<Vec<u8>, FetchError> {
    let too_big = || refused(format!("the download is larger than {max} bytes"));
    let declared = resp.content_length().map(usize::try_from);
    if declared.is_some_and(|len| len.map_or(true, |len| len > max)) {
        return Err(too_big());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| failed("downloading", e))? {
        if body.len().saturating_add(chunk.len()) > max {
            return Err(too_big());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or_else(|| is_public_v6(ip), is_public_v4),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let shared_or_tailnet = a == 100 && (64..128).contains(&b);
    let special = matches!(
        (a, b, c),
        (0 | 224.., ..) | (192, 0, 0) | (192, 88, 99) | (198, 18 | 19, _)
    );
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || shared_or_tailnet
        || special)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let [a, b, ..] = ip.segments();
    let global_unicast = a & 0xe000 == 0x2000;
    let protocol_or_docs = a == 0x2001 && (b < 0x0200 || b == 0x0db8);
    let embeds_v4 = a == 0x2002;
    let docs = a == 0x3fff && b < 0x1000;
    global_unicast && !protocol_or_docs && !embeds_v4 && !docs
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{anyhow, Result};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    const LIMITS: FetchLimits = FetchLimits {
        bytes: 1000,
        time: Duration::from_secs(20),
        redirects: 2,
    };

    fn site(answer: impl Fn(&str) -> Option<String> + Send + 'static) -> Result<(SocketAddr, String)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        std::thread::spawn(move || {
            let mut unanswered = Vec::new();
            for mut stream in listener.incoming().flatten() {
                let mut lines = BufReader::new(&stream).lines().map_while(Result::ok);
                let path = lines.next().unwrap_or_default();
                lines.take_while(|line| !line.is_empty()).for_each(drop);
                match answer(path.split(' ').nth(1).unwrap_or_default()) {
                    Some(reply) => drop(stream.write_all(reply.as_bytes())),
                    None => unanswered.push(stream),
                }
            }
        });
        Ok((addr, format!("http://{addr}")))
    }

    fn ok(body: &str) -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len())
    }

    fn moved(to: &str) -> String {
        format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n")
    }

    fn fetch_from(server: SocketAddr, url: &str, limits: FetchLimits) -> Result<Vec<u8>, FetchError> {
        fetch(url, limits, |addr| addr == server || is_public(addr.ip()))
    }

    fn refusal(outcome: Result<Vec<u8>, FetchError>) -> Result<String> {
        match outcome {
            Err(FetchError::Refused(why)) => Ok(why),
            other => Err(anyhow!("not refused: {other:?}")),
        }
    }

    #[test]
    fn only_public_addresses_pass() -> Result<()> {
        for inside in [
            "127.0.0.1",
            "0.0.0.0",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "192.0.0.8",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:100.100.100.100",
            "64:ff9b::7f00:1",
            "fe80::1",
            "fc00::1",
            "fd7a:115c:a1e0::1",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:1::1",
            "3fff::1",
            "ff02::1",
        ] {
            assert!(!is_public(inside.parse()?), "{inside}");
        }
        for outside in [
            "1.1.1.1",
            "100.63.255.255",
            "100.128.0.1",
            "172.32.0.1",
            "2606:4700::1111",
        ] {
            assert!(is_public(outside.parse()?), "{outside}");
        }
        Ok(())
    }

    #[test]
    fn links_to_this_machine_or_its_networks_are_refused_before_connecting() -> Result<()> {
        for url in [
            "http://127.0.0.1:7781/a.zip",
            "http://localhost/a.zip",
            "http://2130706433/a.zip",
            "http://0x7f.1/a.zip",
            "http://[::1]/a.zip",
            "http://[::ffff:10.0.0.1]/a.zip",
            "https://192.168.1.1/a.zip",
            "https://100.100.100.100/a.zip",
            "http://[fd7a:115c:a1e0::1]/a.zip",
        ] {
            let why = refusal(fetch_public(url, LIMITS))?;
            assert!(why.contains("not a public address"), "{url}: {why}");
        }
        for url in ["file:///etc/passwd", "ftp://1.1.1.1/a", "https://u:p@1.1.1.1/a", "pet"] {
            refusal(fetch_public(url, LIMITS))?;
        }
        Ok(())
    }

    #[test]
    fn a_redirect_is_followed_only_to_an_allowed_address() -> Result<()> {
        let (server, base) = site(|path| {
            Some(match path {
                "/start" => moved("/pet.zip"),
                "/pet.zip" => ok("pet"),
                "/loop" => moved("/loop"),
                "/file" => moved("file:///etc/passwd"),
                "/loopback" => moved("http://127.0.0.1:1/x"),
                "/private" => moved("http://10.0.0.1/x"),
                "/tailnet" => moved("http://100.100.100.100/x"),
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into(),
            })
        })?;
        assert_eq!(fetch_from(server, &format!("{base}/start"), LIMITS)?, b"pet");
        for path in ["loopback", "private", "tailnet"] {
            let why = refusal(fetch_from(server, &format!("{base}/{path}"), LIMITS))?;
            assert!(why.contains("not a public address"), "{path}: {why}");
        }
        refusal(fetch_from(server, &format!("{base}/file"), LIMITS))?;
        let why = refusal(fetch_from(server, &format!("{base}/loop"), LIMITS))?;
        assert!(why.contains("redirects more than 2 times"), "{why}");
        let missing = fetch_from(server, &format!("{base}/gone"), LIMITS);
        assert!(matches!(missing, Err(FetchError::Failed(_))), "{missing:?}");
        Ok(())
    }

    #[test]
    fn a_download_is_cut_off_at_its_size_and_time_limits() -> Result<()> {
        let (server, base) = site(|path| match path {
            "/declared" => Some(ok(&"x".repeat(1001))),
            "/undeclared" => Some(format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                "x".repeat(1001)
            )),
            "/exact" => Some(ok(&"x".repeat(1000))),
            _ => None,
        })?;
        assert_eq!(fetch_from(server, &format!("{base}/exact"), LIMITS)?.len(), 1000);
        for path in ["declared", "undeclared"] {
            let why = refusal(fetch_from(server, &format!("{base}/{path}"), LIMITS))?;
            assert!(why.contains("larger than 1000 bytes"), "{path}: {why}");
        }
        let hurried = FetchLimits {
            time: Duration::from_millis(50),
            ..LIMITS
        };
        let slow = fetch_from(server, &format!("{base}/never"), hurried);
        assert!(matches!(slow, Err(FetchError::Failed(_))), "{slow:?}");
        Ok(())
    }
}
