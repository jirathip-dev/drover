use super::{Config, RepoConfig};
use anyhow::{ensure, Result};
use std::ffi::OsString;

const REMOTE: [&str; 3] = ["gatekeeper", "nextest", "clippy"];

pub(super) fn validate(cfg: &Config) -> Result<()> {
    ensure!(
        !cfg.heavy_commands || cfg.state_db.is_absolute(),
        "heavy_commands requires an absolute state_db"
    );
    if let Some(shell) = cfg.heavy_shells.iter().find(|s| !s.is_absolute()) {
        anyhow::bail!("heavy_shells needs absolute paths, not `{}`", shell.display());
    }
    for (name, repo) in &cfg.repo {
        for entry in &repo.remote.heavy_remote {
            let words: Vec<&str> = entry.split_whitespace().collect();
            let fits = match words.as_slice() {
                ["cargo", _, ..] => true,
                [tool, ..] => REMOTE.contains(tool),
                [] => false,
            };
            ensure!(
                fits,
                "repo.{name}.heavy_remote: `{entry}` cannot run on another machine; use {} or cargo with a subcommand, such as `cargo test`",
                REMOTE.join(", ")
            );
        }
    }
    Ok(())
}

impl RepoConfig {
    pub(crate) fn may_leave(&self, tool: &str, args: &[OsString]) -> bool {
        let args = args.iter().map(|a| a.to_str().unwrap_or_default());
        let words: Vec<&str> = std::iter::once(tool).chain(args).collect();
        let plugin = words.get(1..).filter(|_| tool.starts_with("cargo")).unwrap_or_default();
        self.remote.heavy_remote.iter().any(|entry| {
            let entry: Vec<&str> = entry.split_whitespace().collect();
            words.starts_with(&entry) || plugin.starts_with(&entry)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_long_commands_may_leave_and_mac_or_unknown_tools_are_refused() -> Result<()> {
        let listing = |entries: &[&str]| -> Result<Config> {
            Ok(toml::from_str(&format!(
                "[repo.app]\nprovider = \"anvil\"\nslug = \"app\"\nheavy_remote = {entries:?}\n"
            ))?)
        };
        let cfg = listing(&["nextest", "gatekeeper check", "cargo test"])?;
        validate(&cfg)?;
        let app = cfg.repo("app")?;
        for (line, leaves) in [
            ("cargo nextest run", true),
            ("cargo-nextest nextest run", true),
            ("cargo test -p core", true),
            ("gatekeeper check --all", true),
            ("gatekeeper list", false),
            ("cargo", false),
            ("cargo fmt", false),
            ("cargo +nightly test", false),
            ("pnpm nextest", false),
        ] {
            let mut words = line.split(' ');
            let tool = words.next().unwrap_or_default();
            let args: Vec<OsString> = words.map(OsString::from).collect();
            assert_eq!(app.may_leave(tool, &args), leaves, "{line}");
            assert!(!RepoConfig::default().may_leave(tool, &args), "off by default");
        }
        for bad in [
            "cargo",
            "xcodebuild",
            "swift build",
            "xcrun",
            "git push",
            "drover",
            "pnpm test",
            "",
        ] {
            assert!(validate(&listing(&[bad])?).is_err(), "{bad}");
        }
        Ok(())
    }
}
