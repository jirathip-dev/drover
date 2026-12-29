use anyhow::Result;
use drover_core::db::Store;
use std::process::{Command, Output};

#[test]
fn bug_197_the_owner_can_read_a_held_text_and_a_lane_cannot() -> Result<()> {
    let dir = std::env::temp_dir()
        .canonicalize()?
        .join(format!("drover-held-cli-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir(&dir)?;
    let db = dir.join("state.db");
    std::fs::write(dir.join("config.toml"), format!("state_db=\"{}\"\n", db.display()))?;
    Store::open(&db)?.hold_text("app", Some(4), "review findings", "1. Any caller gets in.")?;
    let run = |lane: bool, args: &[&str]| -> Result<Output> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_drover"));
        cmd.env_remove("DROVER_MANAGED_LANE")
            .current_dir(&dir)
            .args(["--config", "config.toml"])
            .args(args);
        if lane {
            cmd.env("DROVER_MANAGED_LANE", "lane");
        }
        Ok(cmd.output()?)
    };
    let said = |args: &[&str]| -> Result<String> { Ok(String::from_utf8(run(false, args)?.stdout)?) };
    assert_eq!(said(&["held"])?, "1 app#4 review findings\n");
    assert_eq!(said(&["held", "1"])?, "1. Any caller gets in.\n");
    assert!(said(&["--json", "held", "1"])?.contains("\"text\": \"1. Any caller gets in.\""));

    let missing = run(false, &["held", "7"])?;
    assert!(!missing.status.success());
    assert!(String::from_utf8(missing.stderr)?.contains("no held text 7"));
    for args in [&["held"][..], &["held", "1"], &["--json", "held"]] {
        let lane = run(true, args)?;
        assert!(!lane.status.success() && lane.stdout.is_empty(), "{args:?}");
        assert!(String::from_utf8(lane.stderr)?.contains("for the owner"), "{args:?}");
    }
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}
