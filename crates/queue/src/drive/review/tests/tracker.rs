use super::{done, folder, Bench, FIRST, LANE};
use crate::config::ProviderKind;
use crate::model::LaneInfo;
use anyhow::{Context, Result};

const TOKEN: &str = concat!("ghp_", "1234567890abcdef1234");

struct Seen {
    comments: String,
    fix_prompt: String,
    asks: Vec<String>,
    kept: Vec<String>,
    events: String,
}

fn after(name: &str, provider: ProviderKind, lane: LaneInfo, review: &str) -> Result<Seen> {
    let cwd = folder(name)?;
    let mut bench = Bench::new(&cwd)?;
    bench.cfg.provider = provider;
    bench.cfg.remote.required_checks = vec!["drover/checks".into()];
    bench.cfg.private_names = vec!["Globex".into()];
    bench.store.add_trusted_author("demo", "owner", "t")?;
    bench.host.with_state(|s| {
        for pr in s.prs.values_mut() {
            pr.author = Some("owner".into());
            s.checks.insert(pr.head_sha.clone(), crate::model::CheckState::Pass);
        }
    })?;
    bench.review_ends(lane, &[review], "the end")?;
    let actions = [bench.drive()?, bench.drive()?].concat();
    let fix = bench
        .lanes
        .with_state(|s| s.spawned.iter().find(|l| l.role == "fix").map(|l| l.prompt.clone()))?;
    let asks = bench.store.list_asks(Some("demo"), true)?;
    let events = bench.store.recent_events(Some("demo"), 100)?;
    std::fs::remove_dir_all(&cwd)?;
    Ok(Seen {
        comments: bench.comments()?.join("\n"),
        fix_prompt: fix.unwrap_or_default(),
        asks: asks.into_iter().map(|a| a.question).collect(),
        kept: bench.store.held_texts()?.into_iter().map(|h| h.text).collect(),
        events: format!("{actions:?} {}", serde_json::to_string(&events)?),
    })
}

#[test]
fn bug_197_a_security_finding_is_held_off_a_public_tracker_and_still_reaches_the_fix_lane() -> Result<()> {
    let review = format!("{FIRST}\n2. [P1] Any caller can bypass the login with `?admin=1`.\n\nVERDICT: FAIL");
    let seen = after("held", ProviderKind::Github, done(), &review)?;
    assert!(
        seen.comments.contains("review verdict: FAIL") && seen.comments.contains("`drover held 1`"),
        "{}",
        seen.comments
    );
    assert!(
        !seen.comments.contains("bypass") && !seen.comments.contains(FIRST),
        "{}",
        seen.comments
    );
    assert!(seen.fix_prompt.contains(&review), "{}", seen.fix_prompt);
    assert_eq!(seen.kept, [review.as_str()]);
    let ask = seen.asks.first().context("the owner was not told")?;
    assert!(
        ask.contains("review findings") && ask.contains("`drover held 1`") && !ask.contains("bypass"),
        "{ask}"
    );

    let seen = after("open", ProviderKind::Anvil, done(), &review)?;
    assert!(seen.comments.contains(&review), "{}", seen.comments);
    assert!(seen.kept.is_empty() && seen.asks.is_empty(), "{:?}", seen.asks);
    Ok(())
}

#[test]
fn bug_197_a_secret_in_a_review_is_on_no_tracker_and_in_no_event_or_ask() -> Result<()> {
    let header = "X-Globex-Api-Key: exampleopaquevalue123";
    for (name, provider, said, secret) in [
        ("pub", ProviderKind::Github, TOKEN, TOKEN),
        ("priv", ProviderKind::Anvil, TOKEN, TOKEN),
        ("pub-name", ProviderKind::Github, header, "exampleopaquevalue123"),
        ("priv-name", ProviderKind::Anvil, header, "exampleopaquevalue123"),
    ] {
        let review = format!("{FIRST}\nThe log shows {said} in plain text.\n\nVERDICT: FAIL");
        let seen = after(name, provider, done(), &review)?;
        for (place, text) in [
            ("comments", &seen.comments),
            ("asks", &seen.asks.join("\n")),
            ("events", &seen.events),
        ] {
            assert!(
                !text.contains(secret) && !text.contains("Globex"),
                "{name}: in the {place}"
            );
        }
        assert_eq!(seen.kept, [review.as_str()], "the owner can read it as it was");
        assert!(seen.fix_prompt.contains(&review.replace("Globex", "***")), "{name}");
        let is_private = provider == ProviderKind::Anvil;
        assert_eq!(seen.comments.contains(FIRST), is_private, "{}", seen.comments);
        assert_eq!(seen.asks.is_empty(), is_private, "{:?}", seen.asks);
        assert!(seen.comments.contains("`drover held 1`"), "{}", seen.comments);
    }
    Ok(())
}

#[test]
fn bug_197_a_review_that_ended_with_an_error_is_checked_too() -> Result<()> {
    let lane = LaneInfo {
        name: LANE.into(),
        ..done()
    };
    let said = format!("{FIRST}\nThe server answered with {TOKEN}.");
    let cwd = folder("cut-off")?;
    let mut bench = Bench::new(&cwd)?;
    bench.cfg.provider = ProviderKind::Github;
    bench.cfg.private_names = vec!["Globex".into()];
    bench.review_ends(lane, &[&said], "the end")?;
    bench.lanes.with_state(|s| {
        let unfinished = crate::shed::Unfinished {
            why: format!("the login {TOKEN} was refused, with X-Globex-Api-Key: exampleopaquevalue123"),
            messages: 0,
            is_last: true,
        };
        s.unfinished.insert(LANE.into(), unfinished);
    })?;
    bench.drive()?;
    let comments = bench.comments()?.join("\n");
    assert!(comments.contains("review ended with an error"), "{comments}");
    let events = serde_json::to_string(&bench.store.recent_events(Some("demo"), 100)?)?;
    assert!(
        !comments.contains(TOKEN) && !events.contains(TOKEN),
        "{comments}\n{events}"
    );
    assert!(!comments.contains("exampleopaquevalue123") && !events.contains("exampleopaquevalue123"));
    assert_eq!(bench.store.held_texts()?.len(), 1);
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}
