use anyhow::Result;
use std::fs;
use std::process::Command;

#[test]
fn a_managed_lane_may_not_bundle_while_auto_bundle_is_off() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("drover-bundle-cli-{}", std::process::id()));
    fs::create_dir_all(&dir)?;
    let db = dir.join("state.db");
    fs::write(
        dir.join("config.toml"),
        format!(
            "state_db=\"{}\"\nbind=\"127.0.0.1:1\"\n[repo.app]\nprovider=\"anvil\"\nslug=\"app\"\n",
            db.display()
        ),
    )?;
    fs::write(dir.join("spec.md"), "Do both.")?;
    let run = |lane: &str| {
        Command::new(env!("CARGO_BIN_EXE_drover"))
            .env("HOME", &dir)
            .env("DROVER_MANAGED_LANE", lane)
            .current_dir(&dir)
            .args(["--config", "config.toml", "triage", "bundle", "app", "1", "2"])
            .args(["--title", "Both", "--spec", "spec.md", "--keep-open"])
            .output()
    };
    for (lane, why) in [
        ("drv-app-job-triage", "`app` has `auto_bundle` off"),
        ("drv-app-1-impl", "may not bundle issues"),
    ] {
        let out = run(lane)?;
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains(why), "{lane}: {err}");
    }
    fs::remove_dir_all(&dir)?;
    Ok(())
}
