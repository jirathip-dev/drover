use super::{Config, ProviderKind, RepoConfig, ScheduledJobConfig};
use anyhow::Result;

fn cmd_job(cmd: &str) -> ScheduledJobConfig {
    ScheduledJobConfig {
        kind: "command".into(),
        cmd: Some(cmd.into()),
        ..ScheduledJobConfig::default()
    }
}

#[test]
fn config_validate_rejects_cross_repo_job_lane_collisions() -> Result<()> {
    let make_repo = |name: &str, jobs: &[(&str, ScheduledJobConfig)]| {
        let mut r = RepoConfig {
            provider: ProviderKind::Forgejo,
            slug: format!("example/{name}"),
            ..RepoConfig::default()
        };
        for (jname, spec) in jobs {
            r.job.insert((*jname).to_string(), spec.clone());
        }
        r
    };

    let mut cfg = Config::default();
    cfg.repo
        .insert("a".into(), make_repo("a", &[("b-job-c", cmd_job("true"))]));
    cfg.repo
        .insert("a-job-b".into(), make_repo("a-job-b", &[("c", cmd_job("true"))]));
    let err = cfg
        .validate()
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected cross-repo custom job lane collision to fail validation"))?;
    let msg = format!("{err:#}");
    assert!(
        msg.contains("drv-a-job-b-job-c") && msg.contains("b-job-c") && msg.contains("a-job-b"),
        "{msg}"
    );

    let mut builtin_cfg = Config::default();
    builtin_cfg
        .repo
        .insert("a".into(), make_repo("a", &[("b-job-nightly", cmd_job("true"))]));
    builtin_cfg.repo.insert("a-job-b".into(), make_repo("a-job-b", &[]));
    let err = builtin_cfg
        .validate()
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected custom/built-in cross-repo lane collision to fail validation"))?;
    let msg = format!("{err:#}");
    assert!(
        msg.contains("drv-a-job-b-job-nightly") && msg.contains("nightly"),
        "{msg}"
    );

    let mut ok_cfg = Config::default();
    ok_cfg
        .repo
        .insert("alpha".into(), make_repo("alpha", &[("lint", cmd_job("true"))]));
    ok_cfg
        .repo
        .insert("beta".into(), make_repo("beta", &[("lint", cmd_job("true"))]));
    ok_cfg.validate()?;
    Ok(())
}

#[test]
fn config_rejects_unknown_mirror_watch() -> Result<()> {
    let dir = crate::scratch::ScratchDir::new("mw-cfg")?;
    let path = dir.join("mw-cfg.toml");
    std::fs::write(
        &path,
        "[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n\n[[repo.demo.mirror]]\nremote_url = \"https://github.com/o/r\"\nwatch = [\"push\", \"nightly\"]\nnightly_workflow = \"cloud.yml\"\npublish_releases = true\n",
    )?;
    let cfg = Config::load(&path)?;
    let m = cfg
        .repo("demo")?
        .mirror
        .first()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no mirror"))?;
    assert_eq!(m.nightly_workflow(), "cloud.yml");
    assert!(m.publish_releases);
    std::fs::write(
        &path,
        "[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n\n[[repo.demo.mirror]]\nremote_url = \"https://github.com/o/r\"\nwatch = [\"release\"]\n",
    )?;
    let err = Config::load(&path).err().map_or_else(String::new, |e| e.to_string());
    assert!(err.contains("unknown watch `release`"), "{err}");
    std::fs::write(
        &path,
        "[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n\n[[repo.demo.mirror]]\nremote_url = \"https://github.com/o/r\"\nnightly_workflow = \" \"\n",
    )?;
    assert!(Config::load(&path).is_err(), "empty nightly_workflow must be rejected");
    Ok(())
}

#[test]
fn the_ratchet_limits_keep_their_keys_in_the_table_of_the_repo() -> Result<()> {
    let limits = |lines: &str| -> Result<(u64, u64)> {
        let cfg: Config = toml::from_str(&format!("[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n{lines}"))?;
        let ratchet = &cfg.repo("demo")?.ratchet;
        Ok((ratchet.ratchet_measure_max_minutes, ratchet.ratchet_check_max_minutes))
    };
    assert_eq!(limits("")?, (30, 60));
    assert_eq!(limits("ratchet_check_max_minutes = 5")?, (30, 5));
    Ok(())
}
