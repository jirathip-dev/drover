use super::{diff_law_lists, handle_check_law_change, LawGate, LAW_APPROVE_OPTION};
use crate::db::{Store, StoreAccess};
use crate::ratchet::check::{run, Outcome, Pr};
use crate::ratchet::store::{record_law_decision, LAW_CHANGE};
use crate::test_support::FakeLab;
use anyhow::{Context, Result};
use serde_json::json;

fn part(head_sha: &str) -> Pr<'_> {
    Pr {
        repo: "demo",
        issue: 7,
        head_sha,
        body: "",
    }
}

fn checked(store: &Store, head_sha: &str) -> Result<Outcome> {
    let gate = LawGate {
        name: "law-new".into(),
        path: "law-new.toml".into(),
        about: "L4: a new law".into(),
        holds: vec![],
    };
    let mut lab = FakeLab {
        recipes: [].into(),
        values: [].into(),
        changed: vec![],
        measured: vec![],
        broken: vec![],
        law_change: diff_law_lists(&[], &[gate]),
    };
    run(store, &part(head_sha), Some(&mut lab), "t")
}

fn handled(store: &Store, head_sha: &str, outcome: &Outcome) -> Result<(bool, usize)> {
    let mut opened = Vec::new();
    let access = StoreAccess::Direct(store);
    let waits = handle_check_law_change(access, &part(head_sha), outcome, "t", &mut opened, &mut Vec::new())?;
    Ok((waits, opened.len()))
}

#[test]
fn bug_150_a_new_head_waits_for_the_law_ask_that_is_already_open() -> Result<()> {
    let store = Store::open_memory()?;
    assert_eq!(handled(&store, "h1", &checked(&store, "h1")?)?, (true, 1));
    let ask = store
        .list_asks(Some("demo"), true)?
        .into_iter()
        .next()
        .context("no ask")?;

    assert_eq!(handled(&store, "h2", &checked(&store, "h2")?)?, (true, 0));
    let changes = store.events_of_kinds("demo", &[LAW_CHANGE])?;
    let asks: Vec<_> = changes.iter().map(|e| e.data.get("ask_id").cloned()).collect();
    assert_eq!(asks, [Some(json!(ask.id)), Some(json!(ask.id))]);

    let late = checked(&store, "h3")?;
    let digest = &late.law_change.as_ref().context("no change")?.head_digest;
    record_law_decision(&store, "demo", 7, digest, &ask.id, true, LAW_APPROVE_OPTION, "owner")?;
    store.answer_ask(&ask.id, LAW_APPROVE_OPTION, "owner")?;
    assert_eq!(handled(&store, "h3", &late)?, (false, 0));
    assert_eq!(store.list_asks(Some("demo"), false)?.len(), 1);
    Ok(())
}
