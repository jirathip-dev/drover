use super::{follow, Status};
use crate::lockfile::wait_within;
use crate::scratch::ScratchDir;
use anyhow::{anyhow, Result};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

const FIRST: &str = "level=DEBUG msg=\"db not ready, skipping\" system=store db=a.db ltx_level=1\n";
const UPLOADED: &str = "level=DEBUG msg=\"ltx file uploaded\" system=store db=a.db replica=s3 ltx_level=0 size=208\n";
const HOUR: Duration = Duration::from_secs(3600);

fn uploaded(path: &Path) -> Result<Option<i64>> {
    let status = Status::load(path)?.unwrap_or_default();
    Ok(status.databases.get("a.db").and_then(|d| d.uploaded_at))
}

#[test]
fn an_upload_just_after_a_save_is_saved_when_the_log_ends() -> Result<()> {
    let dir = ScratchDir::new("backup-follow-end")?;
    let path = dir.join("backup-status.json");
    follow(format!("{FIRST}{UPLOADED}").as_bytes(), &path, &[], HOUR);
    assert!(uploaded(&path)?.is_some());
    Ok(())
}

#[test]
fn an_upload_just_after_a_save_is_saved_in_time_while_the_log_is_quiet() -> Result<()> {
    let dir = ScratchDir::new("backup-follow-quiet")?;
    let path = dir.join("backup-status.json");
    let (out, mut log) = std::io::pipe()?;
    std::thread::scope(|scope| {
        scope.spawn(|| follow(out, &path, &[], Duration::from_millis(200)));
        log.write_all(format!("{FIRST}{UPLOADED}").as_bytes())?;
        let saved = wait_within(Duration::from_secs(5), || uploaded(&path));
        drop(log);
        saved?
            .map(drop)
            .ok_or_else(|| anyhow!("not saved while the log is open"))
    })
}
