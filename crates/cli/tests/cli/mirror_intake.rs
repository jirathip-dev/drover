use anyhow::Result;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_drover");

#[test]
fn a_managed_lane_cannot_read_or_answer_an_intake_ask() -> Result<()> {
    let root = drover_core::scratch::ScratchDir::new("cli-intake")?;
    let dir = root.canonicalize()?;
    let config = format!(
        "state_db=\"{}\"\n[repo.app]\nprovider=\"anvil\"\nslug=\"app\"\n",
        dir.join("state.db").display()
    );
    std::fs::write(dir.join("config.toml"), config)?;
    let run = |lane: bool, args: &[&str]| -> Result<Output> {
        let mut cmd = Command::new(BIN);
        cmd.env_remove("DROVER_MANAGED_LANE")
            .current_dir(&dir)
            .args(["--config", "config.toml"])
            .args(args);
        if lane {
            cmd.env("DROVER_MANAGED_LANE", "lane");
        }
        Ok(cmd.output()?)
    };
    let new = [
        "asks",
        "new",
        "app",
        "--kind",
        "mirror-intake",
        "--question",
        "outside words",
    ];
    let made = run(false, &[&new[..], &["--option", "Copy", "--option", "Skip"]].concat())?;
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));

    let views: [&[&str]; 3] = [&["asks", "ls"], &["--json", "asks", "ls"], &["--json", "status"]];
    for args in views {
        let owner = String::from_utf8(run(false, args)?.stdout)?;
        let lane = String::from_utf8(run(true, args)?.stdout)?;
        assert!(owner.contains("outside words"), "{args:?}: {owner}");
        assert!(lane.contains("withheld from agents"), "{args:?}: {lane}");
        assert!(!lane.contains("outside words"), "{args:?}: {lane}");
    }
    let events = String::from_utf8(run(false, &["events"])?.stdout)?;
    assert!(events.contains("ask-opened") && !events.contains("outside words"));

    let refused = run(true, &["asks", "answer", "q1", "Copy"])?;
    assert!(!refused.status.success());
    assert!(String::from_utf8(refused.stderr)?.contains("only the owner"));
    assert!(run(false, &["asks", "answer", "q1", "Copy"])?.status.success());

    let counts = [
        "asks",
        "new",
        "app",
        "--kind",
        "lower-counts",
        "--question",
        "may they go?",
    ];
    assert!(run(false, &counts)?.status.success());
    let refused = run(true, &["asks", "answer", "q2", "approve"])?;
    assert!(!refused.status.success() && String::from_utf8(refused.stderr)?.contains("only the owner"));
    assert!(run(false, &["asks", "answer", "q2", "approve"])?.status.success());
    Ok(())
}
