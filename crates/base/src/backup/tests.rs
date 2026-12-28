use super::{config_path, databases, log_name, settings, status_path};
use crate::config::{BackupConfig, Config};
use crate::scratch::ScratchDir;
use anyhow::Result;
use std::path::Path;

fn cfg() -> Result<Config> {
    let backup: BackupConfig = serde_json::from_value(serde_json::json!({
        "bucket": "b", "endpoint": "https://r2.example.com",
        "access_key_file": "/k/a", "secret_key_file": "/k/s", "ssec_key_file": "/k/c",
        "extra_dbs": ["/data/anvil.db"],
    }))?;
    assert_eq!((backup.sync_interval.as_str(), backup.max_lag_secs), ("1m", 600));
    Ok(Config {
        state_db: "/data/state.db".into(),
        backup: Some(backup),
        ..Config::default()
    })
}

#[test]
fn the_settings_keep_the_bucket_folders_and_ask_for_debug_lines() -> Result<()> {
    let yml = settings(&cfg()?)?;
    for want in [
        "logging:\n  level: debug\n",
        "- path: \"/data/state.db\"\n",
        "      path: \"drover-stream\"\n",
        "- path: \"/data/anvil.db\"\n",
        "      path: \"anvil-stream\"\n",
        "sse-customer-key: ${DROVER_BACKUP_SSE_C_KEY}\n",
    ] {
        assert!(yml.contains(want), "no `{want}` in {yml}");
    }
    assert!(!yml.contains("/k/"), "the settings name no key file: {yml}");
    assert!(settings(&Config::default()).is_err(), "no [backup] section");
    Ok(())
}

#[test]
fn every_configured_value_reaches_litestream_as_it_is() -> Result<()> {
    let mut cfg = cfg()?;
    if let Some(b) = cfg.backup.as_mut() {
        b.extra_dbs = ["/a/drover-stream #2.db", "/a/x\"y\\: ${HOME}é.db"]
            .map(Into::into)
            .into();
        b.bucket = "b #1\n      path: other".into();
        b.sync_interval = "1m # often".into();
    }
    let yml = settings(&cfg)?;
    for want in [
        r#"  - path: "/a/drover-stream #2.db""#,
        r#"      path: "drover-stream #2-stream""#,
        r#"  - path: "/a/x\"y\\: \U00000024{HOME}\U000000E9.db""#,
        r#"      path: "x\"y\\: \U00000024{HOME}\U000000E9-stream""#,
        r#"      bucket: "b #1\U0000000A      path: other""#,
        r#"      sync-interval: "1m # often""#,
    ] {
        assert!(yml.lines().any(|line| line == want), "no `{want}` in {yml}");
    }
    Ok(())
}

#[test]
fn the_status_sits_beside_the_state_db_and_uses_logged_names() -> Result<()> {
    let cfg = cfg()?;
    assert_eq!(status_path(&cfg), Path::new("/data/backup-status.json"));
    let dbs = databases(&cfg, super::section(&cfg)?)?;
    let names: Vec<String> = dbs.iter().map(|db| log_name(db)).collect();
    assert_eq!(names, ["state.db", "anvil.db"]);
    Ok(())
}

#[test]
fn databases_that_share_a_logged_name_or_a_bucket_folder_are_refused() -> Result<()> {
    let mut cfg = cfg()?;
    for (extra, same) in [
        (vec!["/other/state.db"], "file name"),
        (vec!["/a/test.db", "/b/test.db"], "file name"),
        (vec!["/a/test.db", "/b/test.sqlite"], "folder in the bucket"),
        (vec!["/a/drover.db"], "folder in the bucket"),
    ] {
        if let Some(b) = cfg.backup.as_mut() {
            b.extra_dbs = extra.iter().map(Into::into).collect();
        }
        let said = settings(&cfg).err().map(|e| e.to_string());
        assert!(said.is_some_and(|s| s.contains(same)), "{extra:?}");
        assert!(super::health::uploads(&cfg).is_err() && super::health::failing(&cfg, 0).is_err());
    }
    Ok(())
}

#[test]
fn a_database_in_the_place_of_a_file_of_the_stream_is_refused() -> Result<()> {
    let dir = ScratchDir::new("backup-own-files")?;
    std::fs::create_dir(dir.join("sub"))?;
    let linked = dir.join("linked.db");
    std::os::unix::fs::symlink(dir.join("backup-status.json"), &linked)?;
    std::fs::write(dir.join("backup-status.json"), "SQLite format 3")?;
    let mut cfg = cfg()?;
    cfg.state_db = dir.join("state.db");
    for db in [
        dir.join("backup-status.json"),
        dir.join("sub/../Backup-Status.json"),
        dir.join("missing/../Backup-Status.json"),
        linked,
        config_path(),
        config_path().with_extension("lock"),
        dir.join("two\nlines.db"),
    ] {
        if let Some(b) = cfg.backup.as_mut() {
            b.extra_dbs = vec![db.clone()];
        }
        let said = settings(&cfg).err().map(|e| e.to_string());
        assert!(said.is_some_and(|s| s.contains("cannot stream")), "{db:?}");
    }
    if let Some(b) = cfg.backup.as_mut() {
        b.extra_dbs = vec![dir.join("sub/backup-status.json")];
    }
    settings(&cfg)?;
    cfg.state_db = dir.join("backup-status.json");
    assert!(settings(&cfg).is_err(), "the state DB itself");
    Ok(())
}

fn refusal(cfg: &Config) -> String {
    settings(cfg).err().map_or_else(String::new, |e| e.to_string())
}

#[test]
fn a_key_in_the_place_of_a_file_of_the_stream_is_refused() -> Result<()> {
    let dir = ScratchDir::new("backup-own-keys")?;
    let status = dir.join("backup-status.json");
    let (linked, hard, dangling) = (dir.join("linked"), dir.join("hard"), dir.join("dangling"));
    std::fs::write(&status, "the only key")?;
    std::os::unix::fs::symlink(&status, &linked)?;
    std::fs::hard_link(&status, &hard)?;
    std::os::unix::fs::symlink(config_path(), &dangling)?;
    let mut base = cfg()?;
    base.state_db = dir.join("state.db");
    settings(&base)?;
    for key in [
        status,
        linked,
        hard,
        dangling,
        config_path(),
        config_path().with_extension("lock"),
        "~/.config/drover/backup/litestream.yml".into(),
    ] {
        for setting in ["access_key_file", "secret_key_file", "ssec_key_file"] {
            let mut cfg = base.clone();
            if let Some(b) = cfg.backup.as_mut() {
                match setting {
                    "access_key_file" => b.access_key_file.clone_from(&key),
                    "secret_key_file" => b.secret_key_file.clone_from(&key),
                    _ => b.ssec_key_file.clone_from(&key),
                }
            }
            let said = refusal(&cfg);
            assert!(said.contains(&format!("cannot use `{setting}`")), "{key:?}: {said}");
        }
    }
    Ok(())
}

#[test]
fn one_database_under_two_names_is_refused() -> Result<()> {
    let dir = ScratchDir::new("backup-aliases")?;
    std::fs::create_dir(dir.join("sub"))?;
    let mut cfg = cfg()?;
    cfg.state_db = dir.join("state.db");
    let (linked, hard, other) = (dir.join("linked.db"), dir.join("hard.db"), dir.join("other.db"));
    std::os::unix::fs::symlink("state.db", &linked)?;
    let mut said = |extra: &[&Path]| {
        if let Some(b) = cfg.backup.as_mut() {
            b.extra_dbs = extra.iter().map(Into::into).collect();
        }
        refusal(&cfg)
    };
    assert!(said(&[&linked]).contains("the same database"), "before it exists");
    std::fs::write(dir.join("state.db"), "")?;
    std::fs::write(&other, "")?;
    std::fs::hard_link(&other, &hard)?;
    assert!(said(&[&linked]).contains("the same database"));
    assert!(said(&[&other, &hard]).contains("the same database"));
    assert!(said(&[&dir.join("sub/../state.db")]).contains("the same database"));
    assert_eq!(said(&[&other]), "");
    Ok(())
}

#[test]
fn links_without_an_end_are_refused_and_do_not_crash() -> Result<()> {
    use std::os::unix::fs::symlink;
    let dir = ScratchDir::new("backup-endless-links")?;
    let base = {
        let mut cfg = cfg()?;
        cfg.state_db = dir.join("state.db");
        cfg
    };
    symlink("loop/sub", dir.join("loop"))?;
    symlink("self", dir.join("self"))?;
    symlink("pong/x", dir.join("ping"))?;
    symlink(dir.join("ping/y"), dir.join("pong"))?;
    symlink("new.db", dir.join("step0"))?;
    for n in 1..60 {
        symlink(format!("step{}", n - 1), dir.join(format!("step{n}")))?;
    }
    let with = |db: &str| {
        let mut cfg = base.clone();
        if let Some(b) = cfg.backup.as_mut() {
            b.extra_dbs = vec![dir.join(db)];
        }
        cfg
    };
    for db in ["loop", "loop/a.db", "self", "ping", "pong/../pong/a.db", "step59"] {
        let cfg = with(db);
        assert!(refusal(&cfg).contains("symbolic links"), "{db}: {}", refusal(&cfg));
        assert!(super::health::uploads(&cfg).is_err() && super::health::failing(&cfg, 0).is_err());
    }
    let mut cfg = base.clone();
    if let Some(b) = cfg.backup.as_mut() {
        b.ssec_key_file = dir.join("loop");
    }
    assert!(refusal(&cfg).contains("symbolic links"));
    assert_eq!(refusal(&with("step5")), "", "a short chain to a new file is fine");
    let real = std::fs::canonicalize(&*dir)?;
    assert_eq!(super::real(&dir.join("step5"))?, real.join("new.db"));
    assert_eq!(super::real(&dir.join("no/such/../a.db"))?, real.join("no/a.db"));
    Ok(())
}

#[test]
fn a_path_that_litestream_reads_as_another_file_is_refused() -> Result<()> {
    let dir = ScratchDir::new("backup-climbs")?;
    std::fs::create_dir_all(dir.join("elsewhere/sub"))?;
    std::os::unix::fs::symlink(dir.join("elsewhere/sub"), dir.join("link"))?;
    let mut base = cfg()?;
    base.state_db = dir.join("state.db");
    let with = |db: &str| {
        let mut cfg = base.clone();
        if let Some(b) = cfg.backup.as_mut() {
            b.extra_dbs = vec![dir.join(db)];
        }
        cfg
    };
    for db in ["link/../backup-status.json", "link/../state.db", "link/../new.db"] {
        let cfg = with(db);
        assert!(
            refusal(&cfg).contains("Litestream would use"),
            "{db}: {}",
            refusal(&cfg)
        );
        assert!(super::health::uploads(&cfg).is_err());
    }
    let mut state = base.clone();
    state.state_db = dir.join("link/../state.db");
    assert!(refusal(&state).contains("Litestream would use"), "{}", refusal(&state));

    let plain = settings(&with("elsewhere/sub/../a.db"))?;
    let line = format!("  - path: \"{}\"", dir.join("elsewhere/a.db").display());
    assert!(plain.lines().any(|l| l == line), "no `{line}` in {plain}");
    let mut relative = base.clone();
    if let Some(b) = relative.backup.as_mut() {
        b.extra_dbs = vec!["no-such/../a.db".into()];
    }
    let line = format!("  - path: \"{}\"", std::env::current_dir()?.join("a.db").display());
    let plain = settings(&relative)?;
    assert!(plain.lines().any(|l| l == line), "no `{line}` in {plain}");
    Ok(())
}
