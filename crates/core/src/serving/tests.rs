use super::{ask_to_pause, find, note_address, open, segment, Found, PauseCall};
use crate::lockfile::LockGuard;
use crate::scratch::ScratchDir;
use anyhow::Result;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::time::Duration;

#[test]
fn a_server_is_found_only_while_it_holds_the_lease_and_gave_its_address() -> Result<()> {
    let dir = ScratchDir::new("lease")?;
    let config = dir.join("drover.toml");
    let wait = Duration::from_millis(30);
    let idle = find(&config, wait)?;
    assert!(matches!(idle, Found::Idle(_)) && matches!(find(&config, wait)?, Found::Idle(_)));
    let file = open(&config)?;
    assert!(
        file.try_lock().is_err(),
        "a server waits for a change that is being saved"
    );
    drop(idle);
    file.lock()?;
    let lease = LockGuard::new(file);
    let said = find(&config, wait).err().map(|e| e.to_string());
    assert!(said.is_some_and(|s| s.contains("a drover server is starting")));
    for (bound, reachable) in [
        ("0.0.0.0:7780", "127.0.0.1:7780"),
        ("[::]:81", "[::1]:81"),
        ("10.0.0.7:82", "10.0.0.7:82"),
    ] {
        note_address(&lease, bound.parse()?)?;
        let Found::Server(addr) = find(&config, wait)? else {
            anyhow::bail!("no server for {bound}");
        };
        assert_eq!(addr, reachable.parse::<SocketAddr>()?);
    }
    drop(lease);
    assert!(matches!(find(&config, wait)?, Found::Idle(_)));
    Ok(())
}

fn answered(reply: Option<&'static str>) -> Result<String> {
    let dir = ScratchDir::new("answers")?;
    let config = dir.join("drover.toml");
    let server = TcpListener::bind("127.0.0.1:0")?;
    let addr = server.local_addr()?;
    let answer = std::thread::spawn(move || -> Result<()> {
        let (mut stream, _) = server.accept()?;
        if let Some(reply) = reply {
            let mut seen = [0; 4096];
            let asked = stream.read(&mut seen)?;
            assert!(String::from_utf8_lossy(&seen[..asked]).ends_with('}'));
            stream.write_all(reply.as_bytes())?;
        } else {
            drop(stream.read_to_end(&mut Vec::new()));
        }
        Ok(())
    });
    let call = PauseCall {
        config: &config,
        repo: "a",
        paused: true,
        actor: "test",
    };
    let said = ask_to_pause(addr, &call, Duration::from_millis(200));
    answer.join().map_err(|_| anyhow::anyhow!("the server panicked"))??;
    Ok(said.err().map_or_default(|e| e.to_string()))
}

#[test]
fn only_a_matching_answer_counts_as_confirmed() -> Result<()> {
    for (reply, why) in [
        (None, "did not confirm that `a` is paused"),
        (Some(""), "closed the connection"),
        (Some("HTTP/1.0 500 Oops\r\n\r\n"), "500 Oops"),
        (Some("HTTP/1.0 400 Bad\r\n\r\n{\"error\":\"unknown repo\"}"), "unknown repo"),
        (Some("HTTP/1.0 200 OK\r\n\r\n{}"), "not a repo status"),
        (
            Some(
                "HTTP/1.0 200 OK\r\n\r\n{\"name\":\"a\",\"provider\":\"\",\"slug\":\"\",\"integration\":\"\",\"paused\":false,\
                 \"auto_recovery\":true,\"recovery_active\":false,\"in_flight\":0,\"effective_cap\":0,\"configured_cap\":0,\
                 \"queued\":0,\"open_asks\":0,\"web_url\":\"\"}",
            ),
            "paused = false",
        ),
    ] {
        let said = answered(reply)?;
        assert!(said.contains(why), "{said}");
    }
    assert_eq!(segment("a b/ü.x"), "a%20b%2F%C3%BC.x");
    Ok(())
}
