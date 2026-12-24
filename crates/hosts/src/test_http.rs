use crate::model::PendingMerge;
use anyhow::{anyhow, Result};
use drover_laws::merge::{grant, Evidence, Facts, MayMerge};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Clone, Default)]
pub(crate) struct Seen(Arc<Mutex<Vec<String>>>);

impl Seen {
    pub(crate) fn count(&self, part: &str) -> usize {
        let seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        seen.iter().filter(|r| r.contains(part)).count()
    }
}

fn read_request(stream: &TcpStream) -> Result<String> {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut length = 0;
    let mut login = String::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
            break;
        }
        if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse()?;
        }
        if header.to_ascii_lowercase().starts_with("authorization:") {
            login = header.trim().to_string();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let line = first.trim_end().trim_end_matches(" HTTP/1.1");
    Ok(format!("{line} {} {login}", String::from_utf8_lossy(&body)))
}

pub(crate) const NO_ANSWER: u16 = 0;

pub(crate) fn merge_of(pr: u64, head: &str) -> Result<(PendingMerge, MayMerge)> {
    let target = PendingMerge {
        pr,
        head: head.into(),
        branch: "drover/issue-12".into(),
        base: "staging".into(),
    };
    let evidence = Evidence::Revert {
        ours: true,
        fast_green: true,
    };
    let facts = Facts {
        base: b"staging",
        integration: b"staging",
        head: head.parse().map_err(|()| anyhow!("bad head {head}"))?,
        evidence,
    };
    let grant = grant(&facts).map_err(|why| anyhow!("no grant: {why:?}"))?;
    Ok((target, grant))
}

pub(crate) fn serve(answer: impl Fn(&str) -> (u16, String) + Send + 'static) -> Result<(String, Seen)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let base = format!("http://{}", listener.local_addr()?);
    let seen = Seen::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Ok(request) = read_request(&stream) else { continue };
            let (status, body) = answer(&request);
            log.0.lock().unwrap_or_else(PoisonError::into_inner).push(request);
            if status == NO_ANSWER {
                continue;
            }
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close",
                body.len()
            );
            drop(stream.write_all(format!("{head}\r\n\r\n{body}").as_bytes()));
        }
    });
    Ok((base, seen))
}
