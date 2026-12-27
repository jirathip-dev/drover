use super::{failing, problem, sort, uploads, Streams};
use crate::backup::copies::Replicator;
use crate::backup::status::{Database, Streak};
use crate::config::Config;
use crate::scratch::ScratchDir;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;

const OURS: &str = "/data/alice/litestream.yml";
const OTHER: &str = "/data/alice/other.yml";

fn sorted(configs: &[&str]) -> Streams {
    let copies: Vec<Replicator> = configs
        .iter()
        .zip(70..)
        .filter_map(|(c, pid)| Replicator::parse(&format!("{pid} litestream litestream replicate -config {c}")))
        .collect();
    sort(&copies, Path::new(OURS))
}

#[test]
fn copies_are_counted_by_their_settings() {
    assert_eq!(sorted(&[]), Streams::None);
    assert_eq!(sorted(&[OTHER]), Streams::Foreign(vec![70]));
    assert_eq!(sorted(&[OTHER, OURS]), Streams::One(71));
    assert_eq!(sorted(&[OURS, OTHER, OURS]), Streams::Many(vec![70, 72]));
    let unknown = "litestream.yml";
    assert_eq!(sorted(&[unknown, unknown]), Streams::Foreign(vec![70, 71]));
    assert_eq!(sorted(&[unknown, OURS, OTHER]), Streams::Many(vec![70, 71]));
}

#[test]
fn a_database_has_a_problem_when_its_upload_is_too_old_or_keeps_failing() {
    let uploaded = |at| Database {
        first_started_at: 1_000,
        uploaded_at: at,
        ..Database::default()
    };
    let started = |at| Database {
        first_started_at: at,
        ..Database::default()
    };
    let bad = |d: &Database, written| problem(d, written, 2_000, 600).is_some();
    assert!(!bad(&uploaded(Some(1_000)), Some(1_600)));
    assert!(bad(&uploaded(Some(1_000)), Some(1_601)));
    assert!(!bad(&uploaded(Some(1_000)), None), "no database, nothing to back up");
    assert!(bad(&uploaded(None), Some(10)), "written and never uploaded");
    assert!(!bad(&started(1_400), Some(10)), "just started");
    let locked = Database {
        uploaded_at: Some(2_000),
        reading: Some(Streak {
            since: 1_000,
            count: 3,
            error: "database is locked".into(),
        }),
        ..Database::default()
    };
    let why = problem(&locked, Some(2_000), 2_000, 600);
    assert!(why.is_some_and(|w| w.contains("database is locked")));
}

#[test]
fn the_saved_status_decides_about_each_database() -> Result<()> {
    let dir = ScratchDir::new("backup-health")?;
    let cfg = Config {
        state_db: dir.join("state.db"),
        backup: Some(serde_json::from_value(json!({
            "bucket": "b", "endpoint": "e", "access_key_file": "a", "secret_key_file": "s", "ssec_key_file": "k",
        }))?),
        ..Config::default()
    };
    std::fs::write(&cfg.state_db, "")?;
    let fine = || -> Result<Vec<bool>> { Ok(uploads(&cfg)?.iter().map(|(_, why)| why.is_none()).collect()) };
    let real = dir.canonicalize()?.join("state.db");
    let save_for = |bucket: &str, uploaded_at: i64, reading: Value| {
        let origin = json!({ "database": real, "endpoint": "e", "bucket": bucket, "folder": "drover-stream" });
        let database = json!({
            "origin": origin, "first_started_at": 1, "uploaded_at": uploaded_at, "reading": reading, "uploading": null,
        });
        let status = json!({ "databases": { "state.db": database } });
        std::fs::write(dir.join("backup-status.json"), status.to_string())
    };
    let save = |uploaded_at, reading| save_for("b", uploaded_at, reading);
    assert_eq!((fine()?, failing(&cfg, 0)?), (vec![false], vec![]), "nothing recorded");
    save(1, Value::Null)?;
    assert_eq!(fine()?, [false], "written long after the upload");
    save(i64::from(u32::MAX), Value::Null)?;
    assert_eq!((fine()?, failing(&cfg, 0)?), (vec![true], vec![]));
    save(1, json!({ "since": 100, "count": 3, "error": "locked" }))?;
    assert_eq!(failing(&cfg, 699)?, []);
    assert_eq!(failing(&cfg, 700)?, [("state.db".to_string(), 100)]);
    let locked = json!({ "since": 100, "count": 3, "error": "locked" });
    save_for("other", i64::from(u32::MAX), locked)?;
    let found = (fine()?, failing(&cfg, 700)?);
    assert_eq!(found, (vec![false], vec![]), "uploads and errors of another bucket");
    std::fs::write(dir.join("backup-status.json"), "{")?;
    assert!(uploads(&cfg).is_err() && failing(&cfg, 0).is_err());
    Ok(())
}
