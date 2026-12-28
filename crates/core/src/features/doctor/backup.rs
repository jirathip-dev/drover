use super::{Check, Status};
use crate::backup::health::{streams, uploads, Streams};
use crate::backup::{check_databases, config_path};
use crate::config::Config;
use std::process::Command;

const START: &str = "drover backup stream";
const RESTART: &str =
    "restart `drover backup stream`: it ends a copy that was left behind, or names the one to end by hand";
const RENAME: &str =
    "correct `state_db`, `extra_dbs` or the key files in drover.toml, then restart `drover backup stream`";
const LOOK: &str = "read backup.log, then restart `drover backup stream`";

fn fail(name: &str, detail: impl Into<String>, fix: &str) -> Check {
    Check::new(name, Status::Fail, detail, Some(fix.into()))
}

pub(super) fn checks(cfg: &Config) -> Vec<Check> {
    if cfg.backup.is_none() {
        return vec![Check::ok("backup", "off (no [backup] in drover.toml)")];
    }
    let invalid = check_databases(cfg).err();
    let mut out: Vec<Check> = invalid
        .iter()
        .map(|e| fail("backup databases", format!("{e:#}"), RENAME))
        .collect();
    let Ok(version) = Command::new("litestream").arg("version").output() else {
        out.push(fail("backup", "litestream is not installed", "brew install litestream"));
        return out;
    };
    let version = String::from_utf8_lossy(&version.stdout).trim().to_string();
    out.push(Check::ok("litestream", version));
    let config = config_path();
    if !config.exists() {
        let missing = format!("{} missing", config.display());
        out.push(fail("backup config", missing, "drover backup install"));
    }
    let running = streams();
    let ours = matches!(running, Ok(Streams::One(_) | Streams::Many(_)));
    out.push(match running {
        Ok(running) => stream(&running),
        Err(e) => fail("backup stream", format!("{e:#}"), "check that `ps` runs"),
    });
    if ours && invalid.is_none() {
        out.extend(upload_rows(cfg));
    }
    out
}

fn stream(running: &Streams) -> Check {
    match running {
        Streams::One(pid) => Check::ok("backup stream", format!("one litestream (pid {pid})")),
        Streams::None => fail("backup stream", "no `litestream replicate` running", START),
        Streams::Foreign(pids) => Check::new(
            "backup stream",
            Status::Warn,
            format!("only a litestream with other or unknown settings runs (pid {pids:?}), so its uploads are not checked"),
            Some(START.into()),
        ),
        Streams::Many(pids) => fail(
            "backup stream",
            format!("more than one litestream uses the same settings or may use them (pid {pids:?}), which breaks the backup"),
            RESTART,
        ),
    }
}

fn upload_rows(cfg: &Config) -> Vec<Check> {
    match uploads(cfg) {
        Ok(dbs) => dbs
            .into_iter()
            .map(|(db, why)| match why {
                Some(why) => fail(&format!("backup {db}"), why, LOOK),
                None => Check::ok(format!("backup {db}"), "streaming"),
            })
            .collect(),
        Err(e) => vec![fail("backup uploads", format!("{e:#}"), LOOK)],
    }
}

#[cfg(test)]
#[test]
fn only_one_litestream_passes_and_a_foreign_one_warns() {
    let status = |running| stream(&running).status;
    assert_eq!(status(Streams::One(7)), Status::Ok);
    assert_eq!(status(Streams::None), Status::Fail);
    assert_eq!(status(Streams::Many(vec![7, 8])), Status::Fail);
    assert_eq!(status(Streams::Foreign(vec![7])), Status::Warn);
}

#[cfg(test)]
#[test]
fn databases_that_cannot_be_streamed_fail_whatever_runs() -> anyhow::Result<()> {
    let row = |extra: &str| -> anyhow::Result<Option<(Status, String)>> {
        let cfg = Config {
            state_db: "/data/state.db".into(),
            backup: Some(serde_json::from_value(serde_json::json!({
                "bucket": "b", "endpoint": "e", "extra_dbs": [extra],
                "access_key_file": "a", "secret_key_file": "s", "ssec_key_file": "k",
            }))?),
            ..Config::default()
        };
        let found = checks(&cfg).into_iter().find(|c| c.name == "backup databases");
        Ok(found.map(|c| (c.status, c.detail)))
    };
    let clash = row("/other/state.db")?;
    assert!(clash.is_some_and(|(status, why)| status == Status::Fail && why.contains("/other/state.db")));
    assert_eq!(row("/data/anvil.db")?, None);
    Ok(())
}
