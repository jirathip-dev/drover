use super::*;
use crate::config::MirrorConfig;
use crate::scratch::ScratchDir;
use anyhow::anyhow;
use drover_store::test_support::answer_once;
use std::os::unix::fs::PermissionsExt;

fn mirror(url: &str, branch: &str, leak_check: bool) -> Result<MirrorConfig> {
    let given = json!({"remote_url": url, "branch": branch, "leak_check": leak_check});
    Ok(serde_json::from_value(given)?)
}

#[test]
fn mirror_targets_matches_anvil_integration_and_wildcard_only() -> Result<()> {
    let mirrors = vec![
        mirror("git@gh:org/repo-stg", "staging", true)?,
        mirror("git@gh:org/repo-all", "*", false)?,
        mirror("git@gh:org/repo-main", "main", true)?,
    ];
    let anvil = RepoConfig {
        provider: ProviderKind::Anvil,
        integration: "staging".into(),
        mirror: mirrors.clone(),
        ..RepoConfig::default()
    };
    assert_eq!(
        mirror_targets(&anvil)?,
        vec![
            ("git@gh:org/repo-stg", "staging", true),
            ("git@gh:org/repo-all", "staging", false),
        ]
    );
    let batched = RepoConfig {
        batch_mirrors: true,
        ..anvil
    };
    assert_eq!(mirror_targets(&batched)?, Vec::new());
    let github = RepoConfig {
        provider: ProviderKind::Github,
        integration: "staging".into(),
        mirror: mirrors,
        ..RepoConfig::default()
    };
    assert_eq!(mirror_targets(&github)?, Vec::new());
    Ok(())
}

#[test]
fn nothing_goes_to_a_mirror_after_a_merge_while_a_names_file_cannot_be_used() -> Result<()> {
    let dir = ScratchDir::new("landing-names-file")?;
    let file = dir.join("names.txt");
    let (api, anvil) = answer_once(|| Some(json!({ "sha": "" }).to_string()))?;
    let mut cfg = RepoConfig {
        provider: ProviderKind::Anvil,
        slug: "demo".into(),
        api_url: Some(api),
        integration: "early".into(),
        mirror: vec![mirror("git@gh:org/repo-all", "*", true)?],
        private_names_files: vec![file.clone()],
        ..RepoConfig::default()
    };
    let mut report = DriveReport::default();
    push_mirrors("demo", &cfg, &mut report);
    let told = report.actions.join("\n");
    assert!(
        told.contains("not sent to its mirrors") && told.contains("names.txt"),
        "{told}"
    );

    std::fs::write(&file, "Hooli\n")?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    cfg.integration = "staging".into();
    let mut report = DriveReport::default();
    push_mirrors("demo", &cfg, &mut report);
    assert!(report.actions.is_empty(), "{:?}", report.actions);
    let first = anvil.join().map_err(|_| anyhow!("the stand-in for Anvil failed"))??;
    assert!(first.contains("staging") && !first.contains("early"), "{first}");
    Ok(())
}
