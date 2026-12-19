//! `Store::list_events` pages back by `before_seq` and filters by kind (#31).

use crate::db::Store;
use anyhow::Result;
use serde_json::json;

fn seqs(events: &[crate::model::EventRecord]) -> Vec<i64> {
    events.iter().map(|e| e.seq).collect()
}

#[test]
fn before_seq_pages_back_through_every_event_newest_first() -> Result<()> {
    let store = Store::open_memory()?;
    let mut all = Vec::new();
    for i in 0..7 {
        all.push(store.append_event("demo", Some(i), "tick", "test", &json!({}))?.seq);
    }
    store.append_event("other", None, "tick", "test", &json!({}))?;
    all.reverse();

    let first = store.list_events(Some("demo"), None, &[], 3)?;
    assert_eq!(seqs(&first), all.get(..3).unwrap_or_default());
    let mut cursor = first.last().map(|e| e.seq);
    let mut paged = seqs(&first);
    while let Some(before) = cursor {
        let page = store.list_events(Some("demo"), Some(before), &[], 3)?;
        assert!(page.iter().all(|e| e.seq < before && e.repo == "demo"));
        paged.extend(seqs(&page));
        cursor = page.last().map(|e| e.seq);
    }
    // Every demo event exactly once, in descending seq order, and nothing from the other repo.
    assert_eq!(paged, all);

    // Without a repo the cursor still applies across the whole fleet.
    let fleet = store.list_events(None, all.first().copied(), &[], 500)?;
    assert_eq!(seqs(&fleet), all.get(1..).unwrap_or_default());
    Ok(())
}

#[test]
fn kind_filter_keeps_any_of_several_kinds_and_combines_with_the_cursor() -> Result<()> {
    let store = Store::open_memory()?;
    let mut kept = Vec::new();
    for kind in [
        "merged",
        "review-verdict",
        "lane-ended",
        "verify-verdict",
        "review-verdict",
        "merged",
    ] {
        let ev = store.append_event("demo", Some(1), kind, "test", &json!({}))?;
        if kind == "review-verdict" || kind == "verify-verdict" {
            kept.push(ev.seq);
        }
    }
    kept.reverse();
    let kinds = vec!["review-verdict".to_string(), "verify-verdict".to_string()];

    let verdicts = store.list_events(Some("demo"), None, &kinds, 100)?;
    assert_eq!(seqs(&verdicts), kept);

    let older = store.list_events(Some("demo"), kept.first().copied(), &kinds, 100)?;
    assert_eq!(seqs(&older), kept.get(1..).unwrap_or_default());

    let merged = store.list_events(None, None, &["merged".to_string()], 1)?;
    assert_eq!(merged.len(), 1);
    assert!(merged.iter().all(|e| e.kind == "merged"));

    let none = store.list_events(Some("demo"), None, &["nope".to_string()], 100)?;
    assert_eq!(seqs(&none), Vec::<i64>::new());
    Ok(())
}
