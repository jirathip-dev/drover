use anyhow::{anyhow, Context, Result};
use std::io::{Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

pub(crate) fn local_get(bind: &str, path: &str) -> Result<serde_json::Value> {
    json_body(&local_call(
        bind,
        &format!("GET {path} HTTP/1.0"),
        "",
        Duration::from_secs(5),
    )?)
}

pub(crate) fn local_call(bind: &str, head: &str, body: &str, wait: Duration) -> Result<String> {
    let addr = bind
        .replacen("0.0.0.0:", "127.0.0.1:", 1)
        .replacen("[::]:", "[::1]:", 1);
    let sock = addr
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| anyhow!("{addr} resolves to nothing"))?;
    let mut s = TcpStream::connect_timeout(&sock, Duration::from_secs(2))?;
    s.set_read_timeout(Some(wait))?;
    s.set_write_timeout(Some(wait))?;
    s.write_all(format!("{head}\r\nHost: {addr}\r\nConnection: close\r\n\r\n{body}").as_bytes())?;
    let mut raw = String::new();
    s.read_to_string(&mut raw)?;
    Ok(raw)
}

pub(crate) fn json_body(raw: &str) -> Result<serde_json::Value> {
    let body = raw.split_once("\r\n\r\n").map_or(raw, |(_, b)| b);
    serde_json::from_str(body.trim()).context("the answer is not JSON")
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
