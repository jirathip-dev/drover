use super::{Check, Status};
use crate::config::{Config, RepoConfig};

pub(super) fn checks(cfg: &Config) -> Vec<Check> {
    cfg.repo
        .iter()
        .flat_map(|(name, r)| [required_checks(name, r), token_file(name, r), names_files(name, r)])
        .flatten()
        .collect()
}

fn required_checks(name: &str, repo: &RepoConfig) -> Option<Check> {
    let is_open = repo.uses_host_ci() && repo.remote.required_checks.is_empty();
    is_open.then(|| {
        Check::new(
            format!("required_checks {name}"),
            Status::Warn,
            "not set: Drover merges no PR here, because other green checks do not prove that the tests ran",
            Some(format!(
                "list the CI checks that must pass as `required_checks` under [repo.{name}]"
            )),
        )
    })
}

fn token_file(name: &str, repo: &RepoConfig) -> Option<Check> {
    let row = format!("token_file {name}");
    match repo.load_token() {
        Ok(token) => token.map(|_| Check::ok(row, "only you can read it")),
        Err(why) => Some(Check::new(row, Status::Fail, format!("{why:#}"), None)),
    }
}

fn names_files(name: &str, repo: &RepoConfig) -> Option<Check> {
    if repo.private_names_files.is_empty() {
        return None;
    }
    let row = format!("private_names_files {name}");
    Some(match repo.all_private_names() {
        Ok(names) => Check::ok(row, format!("{} names, only you can read them", names.len())),
        Err(why) => Check::new(
            row,
            Status::Fail,
            format!("{why:#}"),
            Some("Drover does nothing in this repo until the file is right".into()),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::{checks, Config, RepoConfig};
    use crate::config::ProviderKind;
    use crate::doctor::Status;

    #[test]
    fn bug_358_a_host_ci_repo_without_required_checks_is_reported() {
        for (provider, required, reported) in [
            (ProviderKind::Github, "", true),
            (ProviderKind::Azure, "", true),
            (ProviderKind::Github, "test", false),
            (ProviderKind::Anvil, "", false),
            (ProviderKind::Forgejo, "", false),
        ] {
            let mut cfg = Config::default();
            let mut repo = RepoConfig {
                provider,
                ..RepoConfig::default()
            };
            repo.remote.required_checks = required.split_whitespace().map(String::from).collect();
            cfg.repo.insert("demo".into(), repo);
            let rows = checks(&cfg);
            let told = rows.iter().any(|c| {
                let fix = c.fix.as_deref().unwrap_or_default();
                c.name == "required_checks demo" && c.status == Status::Warn && fix.contains("[repo.demo]")
            });
            assert_eq!(told, reported, "{provider:?} {required}");
        }
    }

    #[test]
    fn bug_200_an_open_token_file_is_a_failure() -> anyhow::Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = crate::scratch::ScratchDir::new("doctor-token")?;
        let file = dir.join("token");
        fs::write(&file, "test-token")?;
        let mut repo = RepoConfig::default();
        assert!(super::token_file("demo", &repo).is_none());
        repo.token_file = Some(file.clone());
        for (mode, status) in [(0o644, Status::Fail), (0o600, Status::Ok)] {
            fs::set_permissions(&file, fs::Permissions::from_mode(mode))?;
            let row = super::token_file("demo", &repo).map(|c| (c.name, c.status));
            assert_eq!(row, Some(("token_file demo".into(), status)));
        }
        Ok(())
    }

    #[test]
    fn a_names_file_that_cannot_be_used_is_a_failure() -> anyhow::Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = crate::scratch::ScratchDir::new("doctor-names")?;
        let file = dir.join("names.txt");
        fs::write(&file, "Acme\nInitech\n")?;
        let mut repo = RepoConfig::default();
        assert!(super::names_files("demo", &repo).is_none());
        repo.private_names_files = vec![file.clone()];
        for (mode, status, said) in [(0o644, Status::Fail, "chmod 600"), (0o600, Status::Ok, "2 names")] {
            fs::set_permissions(&file, fs::Permissions::from_mode(mode))?;
            let row = super::names_files("demo", &repo).ok_or_else(|| anyhow::anyhow!("no row"))?;
            assert_eq!((row.name.as_str(), row.status), ("private_names_files demo", status));
            assert!(
                row.detail.contains(said) && !row.detail.contains("Acme"),
                "{}",
                row.detail
            );
        }
        Ok(())
    }
}
