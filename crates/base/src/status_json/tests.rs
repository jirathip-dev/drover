use super::{StatusJson, StatusSnapshot};
use anyhow::Result;
use serde_json::json;
use std::sync::Arc;

fn snapshot(now: i64, active: usize) -> Result<StatusSnapshot> {
    Ok(serde_json::from_value(json!({
        "now": now, "repos": [], "active_lanes": [], "open_asks": [], "recent_events": [], "queue_items": [],
        "heavy": {"active": active, "max": 4, "holders": []},
    }))?)
}

fn read(bytes: &[u8]) -> Result<StatusSnapshot> {
    Ok(serde_json::from_slice(bytes)?)
}

#[test]
fn a_status_that_differs_leaves_the_kept_time_and_bytes_in_step() -> Result<()> {
    let mut kept = StatusJson::new(snapshot(100, 0)?)?;
    let mut changed = snapshot(2000, 1)?;
    assert!(kept.reuse(&mut changed).is_none());
    assert_eq!((changed.now, kept.snap.now), (2000, 100));
    assert_eq!(read(&kept.bytes)?, kept.snap);
    let next = kept.reuse(&mut snapshot(2000, 0)?);
    assert_eq!(next.map(|b| read(&b)).transpose()?, Some(snapshot(2000, 0)?));
    assert_eq!(read(&kept.bytes)?, kept.snap);
    Ok(())
}

#[test]
fn a_new_time_replaces_only_the_time_and_the_same_time_shares_the_bytes() -> Result<()> {
    let mut kept = StatusJson::new(snapshot(999, 1)?)?;
    for now in [999, 1_700_000_000, 5] {
        let bytes = kept.reuse(&mut snapshot(now, 1)?);
        assert_eq!(bytes.map(|b| read(&b)).transpose()?, Some(snapshot(now, 1)?));
    }
    let again = kept.reuse(&mut snapshot(5, 1)?);
    assert!(again.is_some_and(|b| Arc::ptr_eq(&b, &kept.bytes)));
    Ok(())
}

#[test]
fn bytes_that_cannot_take_a_new_time_stay_as_they_were() -> Result<()> {
    let mut kept = StatusJson::new(snapshot(100, 0)?)?;
    kept.tail_offset = None;
    assert!(kept.reuse(&mut snapshot(200, 0)?).is_none());
    assert_eq!(read(&kept.bytes)?, snapshot(100, 0)?);
    assert_eq!(kept.snap.now, 100);
    Ok(())
}
