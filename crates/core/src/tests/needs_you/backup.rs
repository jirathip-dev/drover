use super::super::demo_service;
use crate::config::RepoConfig;
use crate::db::Store;
use crate::needs_you::{NeedKind, NeedSource};
use anyhow::Result;
use serde_json::json;

#[test]
fn repeated_backup_errors_reach_the_owner_until_they_stop() -> Result<()> {
    let dir = crate::scratch::ScratchDir::new("needs-backup")?;
    let (svc, _, _) = demo_service(RepoConfig::default())?;
    let mut cfg = svc.config_snapshot()?;
    cfg.state_db = dir.join("state.db");
    cfg.backup = Some(serde_json::from_value(json!({
        "bucket": "b", "endpoint": "e", "access_key_file": "a", "secret_key_file": "s", "ssec_key_file": "k",
    }))?);
    svc.replace_config(cfg)?;
    let now = Store::now_ts();
    assert!(svc.needs_you_at(now)?.ok, "no stream has run yet");

    let real = dir.canonicalize()?.join("state.db");
    let save = |reading: serde_json::Value| {
        let origin = json!({ "database": real, "endpoint": "e", "bucket": "b", "folder": "drover-stream" });
        let database = json!({
            "origin": origin, "first_started_at": 1, "uploaded_at": now, "reading": reading, "uploading": null,
        });
        let status = json!({ "databases": { "state.db": database } });
        std::fs::write(dir.join("backup-status.json"), status.to_string())
    };
    save(json!({ "since": now - 700, "count": 12, "error": "database is locked" }))?;
    let items = svc.needs_you_at(now)?.items;
    let found: Vec<_> = items.iter().map(|i| (i.id.as_str(), i.kind, i.since)).collect();
    assert_eq!(found, [("backup:state.db", NeedKind::Backup, now - 700)]);

    save(json!(null))?;
    assert!(svc.needs_you_at(now)?.ok);
    std::fs::write(dir.join("backup-status.json"), "{")?;
    let sources: Vec<_> = svc.needs_you_at(now)?.unreadable.iter().map(|u| u.source).collect();
    assert_eq!(sources, [NeedSource::Backup]);
    Ok(())
}
