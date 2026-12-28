use super::{fields, Database, Origin, Status};
use crate::scratch::ScratchDir;
use anyhow::Result;
use std::path::PathBuf;

const LOCKED: &str = r#"time=2026-12-26T19:42:25.512+07:00 level=ERROR msg="sync error" system=store db=anvil.db error="checkpoint: bump litestream seq: database is locked (5) (SQLITE_BUSY)" consecutive_errors=1 backoff=2s"#;
const REFUSED: &str =
    r#"level=ERROR msg="monitor error" system=store db=anvil.db replica=s3 error="put \"x\": refused""#;
const UPLOADED: &str =
    r#"level=DEBUG msg="ltx file uploaded" system=store db=anvil.db replica=s3 ltx_level=0 size=208"#;
const UP_TO_DATE: &str =
    r#"level=DEBUG msg="replica sync" system=store db=anvil.db replica=s3 txid.replica=0a txid.db=0a"#;
const BEHIND: &str = r#"level=DEBUG msg="replica sync" system=store db=anvil.db replica=s3 txid.replica=09 txid.db=0a"#;
const READ_OK: &str = r#"level=DEBUG msg="db sync" system=store db=anvil.db status=ok"#;

fn after(lines: &[(&str, i64)]) -> Database {
    let mut status = Status::default();
    for (line, at) in lines {
        status.note(line, *at);
    }
    status.databases.get("anvil.db").cloned().unwrap_or_default()
}

#[test]
fn quoted_values_are_read_whole() {
    let line = fields(REFUSED);
    let field = |key: &str| line.get(key).map(String::as_str);
    assert_eq!(field("level"), Some("ERROR"));
    assert_eq!(field("replica"), Some("s3"));
    assert_eq!(field("error"), Some("put \"x\": refused"));
    assert!(fields("a plain line").is_empty());
    assert_eq!(fields("msg=\"cut off").get("msg").map(String::as_str), Some("cut off"));
}

#[test]
fn only_an_upload_or_nothing_left_to_upload_counts_as_uploaded() {
    assert_eq!(after(&[(UPLOADED, 10)]).uploaded_at, Some(10));
    assert_eq!(after(&[(UPLOADED, 10), (UP_TO_DATE, 20)]).uploaded_at, Some(20));
    assert_eq!(after(&[(UPLOADED, 10), (BEHIND, 20)]).uploaded_at, Some(10));
    let unread = after(&[(UPLOADED, 10), (LOCKED, 20), (UP_TO_DATE, 30)]);
    assert_eq!(
        unread.uploaded_at,
        Some(10),
        "the replica misses writes that were never read"
    );
    let compacted = r#"level=INFO msg="compaction complete" system=store db=anvil.db ltx_level=1"#;
    assert_eq!(after(&[(compacted, 10)]).uploaded_at, None);
}

#[test]
fn errors_count_when_they_repeat_for_the_set_time() {
    let twice = after(&[(LOCKED, 0), (LOCKED, 700)]);
    assert_eq!(twice.failing(9_000, 600), None);
    let seen = after(&[(LOCKED, 100), (LOCKED, 101), (LOCKED, 102)]);
    assert_eq!(seen.failing(699, 600), None, "a short outage is no problem yet");
    let streak = seen.failing(700, 600);
    assert_eq!(streak.map(|s| (s.since, s.count)), Some((100, 3)));
    assert!(streak.is_some_and(|s| s.error.contains("database is locked")));
}

#[test]
fn errors_that_litestream_counts_but_does_not_log_are_counted() {
    for (msg, recovered) in [
        ("sync error", "sync recovered"),
        ("monitor error", "replica sync recovered"),
    ] {
        let line = |n: u32| format!(r#"level=ERROR msg="{msg}" db=anvil.db error="refused" consecutive_errors={n}"#);
        let recovered = format!(r#"level=INFO msg="{recovered}" db=anvil.db previous_errors=6"#);
        let (first, second, sixth) = (line(1), line(2), line(6));
        let streak = |lines: &[(&str, i64)], now| after(lines).failing(now, 600).map(|s| (s.since, s.count));

        let throttled = [(first.as_str(), 100), (&sixth, 131)];
        assert_eq!(streak(&throttled, 699), None);
        assert_eq!(streak(&throttled, 700), Some((100, 6)), "{msg}");
        let restarted = [throttled.as_slice(), &[(&first, 200)]].concat();
        assert_eq!(
            streak(&restarted, 700),
            Some((100, 7)),
            "a new Litestream counts from one"
        );

        let over = [throttled.as_slice(), &[(&recovered, 140)]].concat();
        assert_eq!(streak(&over, 9_000), None);
        let again = [over.as_slice(), &[(&second, 200)]].concat();
        assert_eq!(streak(&again, 9_000), None, "the count before the recovery is gone");
        let again = [over.as_slice(), &[(&sixth, 200)]].concat();
        assert_eq!(streak(&again, 800), Some((200, 6)));
    }
}

#[test]
fn each_kind_of_error_ends_with_its_own_success() {
    let both = [(LOCKED, 1), (REFUSED, 2)];
    let with = |line| after(&[both.as_slice(), &[(line, 3)]].concat());
    let left = |d: Database| (d.reading.is_some(), d.uploading.is_some());
    assert_eq!(left(with(READ_OK)), (false, true));
    assert_eq!(left(with(UPLOADED)), (true, false));
    assert_eq!(
        left(with(r#"level=INFO msg="sync recovered" db=anvil.db"#)),
        (false, true)
    );
    let recovered = r#"level=INFO msg="replica sync recovered" db=anvil.db previous_errors=3"#;
    assert_eq!(left(with(recovered)), (true, false));
}

#[test]
fn a_saved_status_reads_back_and_a_broken_one_is_an_error() -> Result<()> {
    let dir = ScratchDir::new("backup-status")?;
    let path = dir.join("backup-status.json");
    assert_eq!(Status::load(&path)?, None);
    let mut status = Status::default();
    status.note(LOCKED, 5);
    status.save(&path)?;
    assert_eq!(Status::load(&path)?, Some(status));
    std::fs::write(&path, "{")?;
    assert!(Status::load(&path).is_err());
    Ok(())
}

#[test]
fn a_save_writes_through_no_file_that_was_there_before() -> Result<()> {
    let dir = ScratchDir::new("backup-status-links")?;
    let (path, precious) = (dir.join("backup-status.json"), dir.join("precious"));
    let own = |n: u32| dir.join(format!(".backup-status.json.{}-{n}.tmp", std::process::id()));
    std::fs::write(&precious, "keep me")?;
    std::fs::write(own(1), "not mine")?;
    for link in [path.clone(), dir.join("backup-status.json.tmp"), own(0)] {
        std::os::unix::fs::symlink(&precious, link)?;
    }
    let mut status = Status::default();
    status.note(LOCKED, 5);
    status.save(&path)?;
    assert_eq!(std::fs::read_to_string(&precious)?, "keep me");
    assert_eq!(std::fs::read_to_string(own(1))?, "not mine");
    assert_eq!(Status::load(&path)?, Some(status.clone()));
    assert!(!path.is_symlink() && own(0).is_symlink() && !own(2).exists());

    std::fs::remove_file(&path)?;
    std::fs::create_dir(&path)?;
    assert!(status.save(&path).is_err());
    assert!(!own(2).exists(), "a failed save leaves nothing behind");
    Ok(())
}

#[test]
fn a_database_name_that_litestream_escapes_keeps_its_history() {
    let logged = include_str!("litestream-0.5.20.log");
    let name = "my\u{a0}data.db";
    let mut status = Status::default();
    for line in logged.lines() {
        status.note(line, 10);
    }
    assert_eq!(status.databases.keys().collect::<Vec<_>>(), [name]);
    let seen = status.databases.get(name).cloned().unwrap_or_default();
    assert_eq!(seen.uploaded_at, Some(10));
    assert!(seen.uploading.is_some_and(|s| s.error.contains("permission denied")));
}

#[test]
fn every_escape_of_a_quoted_value_is_decoded() {
    for (logged, want) in [
        (r#"a\\u00a0\"b\""#, "a\\u00a0\"b\""),
        (r"\u00a0\u00e9\U0001f600", "\u{a0}\u{e9}\u{1f600}"),
        (r"\a\b\f\n\r\t\v", "\u{7}\u{8}\u{c}\n\r\t\u{b}"),
        (r"\x7f\xc3\xa9\xff", "\u{7f}\u{e9}\u{fffd}"),
        (r"\ud800", "\u{fffd}"),
        (r"\u00", "u00"),
        (r"\uzzzz", "uzzzz"),
        (r"\u00é", "u00é"),
    ] {
        let line = fields(&format!(r#"db="{logged}" status=ok"#));
        assert_eq!(line.get("db").map(String::as_str), Some(want), "{logged}");
        assert_eq!(line.get("status").map(String::as_str), Some("ok"), "{logged}");
    }
}

#[test]
fn a_history_belongs_to_one_database_and_one_place_in_the_bucket() {
    let origin = |database: &str, endpoint: &str, bucket: &str, folder: &str| Origin {
        database: database.into(),
        endpoint: endpoint.into(),
        bucket: bucket.into(),
        folder: folder.into(),
    };
    let named = |o: &Origin| [(PathBuf::from("/link/anvil.db"), o.clone())];
    let first = origin("/old/anvil.db", "e", "b", "f");
    let mut status = Status::default();
    status.begin(&named(&first), 10);
    status.note(UPLOADED, 20);
    status.note(LOCKED, 30);
    let before = status.clone();
    status.begin(&named(&first), 5_000);
    assert_eq!(status, before, "a restart keeps the history and the first start");

    for changed in [
        origin("/new/anvil.db", "e", "b", "f"),
        origin("/old/anvil.db", "other", "b", "f"),
        origin("/old/anvil.db", "e", "other", "f"),
        origin("/old/anvil.db", "e", "b", "other"),
    ] {
        let [(db, _)] = named(&changed);
        assert!(before.history(&db, &first).is_some() && before.history(&db, &changed).is_none());
        let mut status = before.clone();
        status.begin(&named(&changed), 5_000);
        let fresh = Database {
            origin: changed.clone(),
            first_started_at: 5_000,
            ..Database::default()
        };
        assert_eq!(status.history(&db, &changed), Some(&fresh), "{changed:?}");
    }
    status.begin(&[], 5_000);
    assert_eq!(status, Status::default(), "a removed database is forgotten");
}
