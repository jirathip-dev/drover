use super::*;
use crate::scratch::ScratchDir;
use std::os::unix::fs::PermissionsExt as _;

#[test]
fn a_proposal_leaves_without_the_names_of_both_repos_files_and_only_with_these_files() -> Result<()> {
    for is_missing in [false, true] {
        let dir = ScratchDir::new("spike-names")?;
        let mut bench = Bench::new(ProviderKind::Anvil, ProviderKind::Github)?;
        for (repo, cfg) in &mut bench.repos {
            let file = dir.join(format!("{repo}.txt"));
            if repo == HOME || !is_missing {
                std::fs::write(&file, cfg.private_names.join("\n"))?;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
            }
            cfg.private_names.clear();
            cfg.private_names_files.push(file);
        }
        let ask = bench.ends_with(
            "Yes, for Globex.",
            "- widgets: Buffer for Globex rows :: Keep 3 rows for INITECH.",
        )?;
        bench.promote()?;
        let there: Vec<String> = filed(&bench.widgets)?.iter().map(text).collect();
        if is_missing {
            assert!(
                ask.contains("private names cannot be used") && there.is_empty(),
                "{ask}"
            );
        } else {
            let only = there.first().context("nothing was filed in widgets")?;
            assert!(only.starts_with("Buffer for *** rows\nKeep 3 rows for ***."), "{only}");
        }
        let shown = format!("{ask}{}", bench.comments()?);
        assert!(!shown.contains("Globex"), "{shown}");
    }
    Ok(())
}

#[test]
fn findings_wait_with_their_lane_while_the_names_file_of_another_repo_is_missing() -> Result<()> {
    let dir = ScratchDir::new("spike-wait")?;
    let mut bench = Bench::new(ProviderKind::Github, ProviderKind::Anvil)?;
    let file = dir.join("names.txt");
    let widgets = bench.repos.get_mut("widgets").context("no widgets repo")?;
    widgets.private_names_files.push(file.clone());
    bench.lane_ends_with("## Spike findings\n### Answer\nYes, for Hooli.\n### Recommendation\nBuild it.")?;
    for _ in 0..2 {
        let refused = bench.drive().err().context("the drive went on")?;
        assert!(format!("{refused:#}").contains("names.txt"), "{refused:#}");
        assert!(bench.lanes.with_state(|s| s.lanes.contains_key(LANE))?);
    }
    std::fs::write(&file, "Hooli")?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    bench.drive()?;
    let found = bench.comments()?;
    assert!(found.contains("Yes, for ***."), "{found}");
    Ok(())
}
