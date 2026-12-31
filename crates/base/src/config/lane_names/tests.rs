use super::*;
use crate::config::Config;
use crate::scratch::ScratchDir;
use std::path::Path;

fn load(repos: &[&str]) -> Result<Config> {
    let dir = ScratchDir::new("lane-names")?;
    let path = dir.join("drover.toml");
    write(&path, repos)?;
    Config::load(&path)
}

fn write(path: &Path, repos: &[&str]) -> Result<()> {
    let one = |name: &&str| format!("[repo.\"{name}\"]\nprovider = \"anvil\"\nslug = \"demo\"\n");
    Ok(std::fs::write(path, repos.iter().map(one).collect::<String>())?)
}

#[test]
fn two_repos_whose_lanes_would_have_the_same_names_are_refused() -> Result<()> {
    for pair in [
        ["a.b", "a-b"],
        ["a_b", "a-b"],
        ["a b", "a.b"],
        ["caf\u{e9}", "caf-"],
        ["a/b", "a.b"],
    ] {
        let error = load(&pair).err().map_or_default(|e| format!("{e:#}"));
        assert!(pair.iter().all(|name| error.contains(&format!("`{name}`"))), "{error}");
        assert!(error.contains("give one of them another name"), "{error}");
    }
    for fine in [["a.b", "ab"], ["a-b", "A-b"], ["a", "a-1"], ["a.b", "a-c"]] {
        load(&fine)?;
    }
    Ok(())
}

#[test]
fn a_change_that_would_not_load_is_refused_and_leaves_the_file_as_it_was() -> Result<()> {
    let dir = ScratchDir::new("lane-names")?;
    let path = dir.join("drover.toml");
    let add = |name: &str| {
        Config::edit(&path, |cfg| {
            let repo = crate::config::RepoConfig {
                slug: "demo".into(),
                ..Default::default()
            };
            cfg.repo.insert(name.into(), repo);
        })
    };
    add("a.b")?;
    let before = std::fs::read_to_string(&path)?;
    assert!(add("a-b").is_err_and(|e| e.to_string().contains("`a.b`")));
    assert_eq!(std::fs::read_to_string(&path)?, before);
    add("a-c")
}
