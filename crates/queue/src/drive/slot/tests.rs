use super::Slot;
use crate::scratch::ScratchDir;
use anyhow::Result;
use std::fs::File;
use std::path::Path;

mod restart;

fn held(dir: &Path, name: &str, text: &str) -> Result<File> {
    let path = dir.join(name);
    std::fs::write(&path, text)?;
    let file = crate::lockfile::open(&path)?;
    file.try_lock()?;
    Ok(file)
}

#[test]
fn a_slot_that_is_not_described_yet_hides_no_other_check_and_still_stops_decisions() -> Result<()> {
    let dir = ScratchDir::new("slot-unfinished")?;
    let slot = Slot::new(Some(&dir.join("state.db")));
    let check = r#"{"repo":"demo","issue":7,"pr":70,"branch":"b","head":"h","heavy":false,"overflow":false}"#;
    let _host = held(&dir, "state.ci.lock", check)?;
    let issues = || slot.readable().iter().map(|r| r.issue).collect::<Vec<_>>();
    assert_eq!((issues(), slot.current()?.len()), (vec![7], 1));
    for unfinished in ["", r#"{"repo":"demo","iss"#] {
        let _remote = held(&dir, "state.ci-runners-0.lock", unfinished)?;
        assert_eq!(issues(), [7], "{unfinished}");
        assert!(slot.current().is_err(), "{unfinished}");
    }
    Ok(())
}
