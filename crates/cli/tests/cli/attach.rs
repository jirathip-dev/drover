use std::process::Command;

#[test]
fn a_repo_whose_lanes_would_share_their_names_with_another_is_not_attached() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("drover-attach-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let config = dir.join("drover.toml");
    let attach = |name: &str| {
        let mut drover = Command::new(env!("CARGO_BIN_EXE_drover"));
        let args = ["attach", name, "--provider", "anvil", "--slug", "demo"];
        drover.arg("--config").arg(&config).args(args).output()
    };
    assert!(attach("a.b")?.status.success());
    let before = std::fs::read_to_string(&config)?;
    let refused = attach("a-b")?;
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && said.contains("`a.b`") && said.contains("`a-b`"),
        "{said}"
    );
    assert_eq!(std::fs::read_to_string(&config)?, before);
    Ok(std::fs::remove_dir_all(dir)?)
}
