use super::{beside, set_paused, with_paused};
use crate::config::Config;
use crate::scratch::ScratchDir;
use anyhow::Result;
use std::fs;

#[test]
fn only_the_paused_value_of_one_repo_changes() -> Result<()> {
    for (raw, want) in [
        (
            "[repo.a]\nprovider = \"anvil\"\nslug = \"a\"\npaused = true # why\n[repo.b]\nprovider = \"anvil\"\nslug = \"b\"\npaused = true\n",
            "[repo.a]\nprovider = \"anvil\"\nslug = \"a\"\npaused = false # why\n[repo.b]\nprovider = \"anvil\"\nslug = \"b\"\npaused = true\n",
        ),
        ("[repo.a]\nprovider = \"anvil\"\nslug = \"a\"\n", "[repo.a]\nprovider = \"anvil\"\nslug = \"a\"\n"),
    ] {
        assert_eq!(with_paused(raw, "a", false)?, want);
    }
    for (raw, want) in [
        (
            "# top\n[repo.a] # note\nprovider = \"anvil\"\nslug = \"a\"\n[repo.a.env]\npaused = \"no\"\n",
            "# top\n[repo.a] # note\npaused = true\nprovider = \"anvil\"\nslug = \"a\"\n[repo.a.env]\npaused = \"no\"\n",
        ),
        (
            "repo.a.provider = \"anvil\"\nrepo.a.slug = \"a\"\nrepo.b.provider = \"anvil\"\nrepo.b.slug = \"b\"",
            "repo.a.paused = true\nrepo.a.provider = \"anvil\"\nrepo.a.slug = \"a\"\nrepo.b.provider = \"anvil\"\nrepo.b.slug = \"b\"",
        ),
        (
            "[repo]\na = { provider = \"anvil\", slug = \"a\" }\n",
            "[repo]\na = { paused = true, provider = \"anvil\", slug = \"a\" }\n",
        ),
        (
            "[repo]\r\na.provider = \"anvil\"\r\na.slug = \"a\"\r\n",
            "[repo]\r\na.paused = true\na.provider = \"anvil\"\r\na.slug = \"a\"\r\n",
        ),
    ] {
        assert_eq!(with_paused(raw, "a", true)?, want);
        assert_eq!(with_paused(want, "a", true)?, want);
    }
    let quoted = "[repo.\"a b\"]\nprovider = \"anvil\"\nslug = \"[repo.a]\"\nprompt = '''\n[repo.a]\n'''\n[repo.a]\nprovider = \"anvil\"\nslug = \"a\"";
    assert_eq!(
        with_paused(quoted, "a", true)?,
        quoted.replace("\n[repo.a]\nprov", "\n[repo.a]\npaused = true\nprov")
    );
    assert!(with_paused(quoted, "a b", true)?.starts_with("[repo.\"a b\"]\npaused = true\nprovider"));
    Ok(())
}

#[test]
fn a_file_that_does_not_load_or_lacks_the_repo_is_left_alone() -> Result<()> {
    let dir = ScratchDir::new("paused-refused")?;
    let path = dir.join("drover.toml");
    for (raw, why) in [
        ("[repo.b]\nprovider = \"anvil\"\nslug = \"b\"\n", "no repo `a`"),
        (
            "[repo.a]\nprovider = \"anvil\"\nslug = \"a\"\nbatch_max = 0\n",
            "batch_max",
        ),
        ("[repo.a]\nprovider = \"anvil\"\nslug = \"a\n", "line 3"),
    ] {
        fs::write(&path, raw)?;
        let said = set_paused(&path, "a", true).err().map(|e| format!("{e:#}"));
        assert!(said.as_ref().is_some_and(|s| s.contains(why)), "{said:?}");
        assert_eq!(fs::read_to_string(&path)?, raw);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_save_replaces_the_file_whole_and_keeps_its_link_and_mode() -> Result<()> {
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    let dir = ScratchDir::new("paused-link")?;
    let (real, link) = (dir.join("real.toml"), dir.join("drover.toml"));
    fs::write(&real, "[repo.a]\nprovider = \"anvil\"\nslug = \"a\"\n")?;
    fs::set_permissions(&real, fs::Permissions::from_mode(0o600))?;
    symlink(&real, &link)?;
    fs::write(beside(&link, "tmp")?, "[repo.a")?;
    let before = fs::metadata(&real)?.ino();

    drop(set_paused(&link, "a", true)?);
    let after = fs::metadata(&real)?;
    assert!(fs::symlink_metadata(&link)?.is_symlink());
    assert_ne!(after.ino(), before);
    assert_eq!(after.permissions().mode() & 0o777, 0o600);
    assert!(!beside(&link, "tmp")?.exists());
    assert!(Config::load(&link)?.repo("a")?.paused);
    Ok(())
}
