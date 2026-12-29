use super::AnvilHost;
use crate::http::may_have_arrived;
use crate::test_http::serve;
use anyhow::{anyhow, Context, Result};
use serde_json::json;
use std::sync::mpsc;
use std::time::Duration;

fn anvil(api_base: &str, limit: Duration) -> AnvilHost {
    AnvilHost {
        api_base: api_base.into(),
        web_base: api_base.into(),
        repo: "demo".into(),
        timeout: limit,
    }
}

#[test]
fn a_patient_host_waits_past_the_limit_of_other_calls() -> Result<()> {
    let (received, arrived) = mpsc::channel();
    let (answer, held) = mpsc::channel::<()>();
    let (base, _) = serve(move |_| {
        received.send(()).ok();
        held.recv().ok();
        (200, json!({ "sha": "abc" }).to_string())
    })?;
    let short = Duration::from_millis(50);
    let patient = anvil(&base, short).patient(Duration::from_secs(60));
    let push = std::thread::spawn(move || patient.trigger_mirror("git@example.com:o/r.git", "main", true));
    arrived.recv_timeout(Duration::from_secs(9))?;
    let late = anvil(&base, short).request("GET", "/health", None).err();
    assert!(may_have_arrived(&late.context("the short limit did not end the call")?));
    drop(answer);
    let sha = push.join().map_err(|_| anyhow!("the push panicked"))??;
    assert_eq!(sha, "abc");
    Ok(())
}

#[test]
fn a_refused_connection_or_an_error_answer_leaves_no_doubt() -> Result<()> {
    let (base, _) = serve(|_| (500, "broken".into()))?;
    for base in [base.as_str(), "http://127.0.0.1:1"] {
        let host = anvil(base, Duration::from_secs(9));
        let err = host.trigger_mirror("git@example.com:o/r.git", "main", true).err();
        assert!(!may_have_arrived(&err.context("no error")?), "{base}");
    }
    Ok(())
}
