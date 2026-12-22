//! Workspace-wide test-speed guards.
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use toml::Table;

/// Whether a `.gatekeeper/config.toml` lists `rust/doctest` in its `[off]` table.
fn doctest_gate_off(config: &str) -> Result<bool> {
    let config: Table = config.parse()?;
    Ok(config
        .get("off")
        .and_then(toml::Value::as_table)
        .is_some_and(|off| off.contains_key("rust/doctest")))
}

/// Lib targets of the workspace in `root`, as Cargo resolves them: `(lib targets checked, crates with doctests on)`.
/// Membership comes from `cargo metadata`, so implicit members (in-workspace path dependencies), globs, `exclude`
/// and custom `[lib].path`s all count exactly as Cargo counts them.
fn lib_doctest_report(root: &Path) -> Result<(u32, Vec<String>)> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let output = Command::new(cargo)
        .args(["metadata", "--offline", "--no-deps", "--format-version", "1"])
        .current_dir(root)
        .output()?;
    ensure!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    doctest_report(&serde_json::from_slice(&output.stdout)?)
}

/// Reads `(lib targets checked, crates with doctests on)` from `cargo metadata` JSON, members only.
fn doctest_report(metadata: &Value) -> Result<(u32, Vec<String>)> {
    let members: Vec<&str> = metadata["workspace_members"]
        .as_array()
        .context("no workspace_members")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let packages = metadata["packages"].as_array().context("no packages")?;
    let mut checked = 0_u32;
    let mut offenders = Vec::new();
    for package in packages
        .iter()
        .filter(|p| p["id"].as_str().is_some_and(|id| members.contains(&id)))
    {
        let targets = package["targets"].as_array().into_iter().flatten();
        for target in targets.filter(|t| is_lib_target(t)) {
            checked += 1;
            if target["doctest"].as_bool() != Some(false) {
                offenders.push(package["name"].as_str().unwrap_or("?").to_owned());
            }
        }
    }
    Ok((checked, offenders))
}

/// Whether a `cargo metadata` target is a library (the only kind `cargo test` doctests).
fn is_lib_target(target: &Value) -> bool {
    target["kind"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|kind| kind.ends_with("lib") || kind == "proc-macro")
}

/// `.gatekeeper/config.toml` turns `rust/doctest` off, so no lib crate may pay for an empty `rustdoc --test` pass
/// on every `cargo test --workspace` (#178).
#[test]
fn every_lib_crate_skips_doctests_while_the_doctest_gate_is_off() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if !doctest_gate_off(&fs::read_to_string(root.join(".gatekeeper/config.toml"))?)? {
        return Ok(());
    }
    let (checked, offenders) = lib_doctest_report(&root)?;
    ensure!(offenders.is_empty(), "add `[lib] doctest = false` to: {offenders:?}");
    ensure!(
        checked >= 3,
        "expected the laws, core and server lib crates, found {checked}"
    );
    Ok(())
}

/// A fresh directory under the system temp dir, created exclusively (`create_dir` fails on any existing entry,
/// symlinks included, and then the next name is tried), so stale contents or a planted link can't leak in.
fn exclusive_temp_dir(tag: &str) -> Result<PathBuf> {
    let base = std::env::temp_dir();
    for attempt in 0..1000_u32 {
        let dir = base.join(format!("drover-{tag}-{}-{attempt}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err).with_context(|| format!("create {}", dir.display())),
        }
    }
    anyhow::bail!("no free temp dir name for {tag}")
}

/// Writes a minimal lib crate at `root/name`, optionally with doctests off and a path dependency.
fn write_lib_crate(root: &Path, name: &str, doctest_off: bool, dep: Option<&str>) -> Result<()> {
    let dir = root.join(name);
    fs::create_dir_all(dir.join("src"))?;
    fs::write(dir.join("src/lib.rs"), "")?;
    let mut manifest = format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    if doctest_off {
        manifest.push_str("[lib]\ndoctest = false\n");
    }
    if let Some(dep) = dep {
        manifest.push_str(&format!("[dependencies]\n{dep} = {{ path = \"../{dep}\" }}\n"));
    }
    fs::write(dir.join("Cargo.toml"), manifest)?;
    Ok(())
}

/// Regression: a path dependency inside the workspace is an implicit member, so its doctests must be caught even
/// though `workspace.members` never names it.
#[test]
fn lib_doctest_report_catches_implicit_members() -> Result<()> {
    let root = exclusive_temp_dir("ws-implicit")?;
    let result = (|| -> Result<(u32, Vec<String>)> {
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
        )?;
        write_lib_crate(&root, "a", true, Some("helper"))?;
        write_lib_crate(&root, "b", true, None)?;
        write_lib_crate(&root, "helper", false, None)?;
        lib_doctest_report(&root)
    })();
    fs::remove_dir_all(&root)?;
    assert_eq!(result?, (3, vec!["helper".to_owned()]));
    Ok(())
}

#[test]
fn doctest_report_counts_only_member_lib_targets() -> Result<()> {
    let metadata: Value = serde_json::from_str(
        r#"{"workspace_members": ["m"], "packages": [
            {"id": "m", "name": "m", "targets": [
                {"kind": ["lib"], "doctest": false},
                {"kind": ["bin"], "doctest": false},
                {"kind": ["proc-macro"], "doctest": true}]},
            {"id": "x", "name": "x", "targets": [{"kind": ["lib"], "doctest": true}]}]}"#,
    )?;
    assert_eq!(doctest_report(&metadata)?, (2, vec!["m".to_owned()]));
    Ok(())
}

#[test]
fn doctest_gate_off_reads_the_off_table_not_the_text() -> Result<()> {
    assert!(doctest_gate_off("[off]\n\"rust/doctest\" = \"x\"\n")?);
    assert!(doctest_gate_off("[off]\n'rust/doctest' = \"x\"\n")?);
    assert!(doctest_gate_off("off = { \"rust/doctest\" = \"x\" }\n")?);
    assert!(!doctest_gate_off("[off]\n# \"rust/doctest\" = \"x\"\n")?);
    assert!(!doctest_gate_off("[pack]\n\"rust/doctest\" = \"x\"\n")?);
    assert!(!doctest_gate_off("packs = [\"rust\"]\n")?);
    Ok(())
}
