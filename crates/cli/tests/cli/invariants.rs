use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=f@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(root)
        .output()?;
    anyhow::ensure!(output.status.success(), "git {args:?} failed");
    Ok(String::from_utf8(output.stdout)?.trim().into())
}

fn run(root: &Path, extra: &[&str]) -> Result<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_drover"))
        .args(["ratchet", "invariants", "--root"])
        .arg(root)
        .args(extra)
        .output()?;
    anyhow::ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

#[test]
fn audit_is_opt_in_and_follows_the_clean_checkout() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("drover-audit-{}", std::process::id()));
    fs::create_dir_all(dir.join(".gatekeeper/gates"))?;
    fs::create_dir_all(dir.join("target/gatekeeper"))?;
    fs::write(dir.join(".gitignore"), "/target\n")?;
    fs::write(
        dir.join(".gatekeeper/gates/law-one.toml"),
        "about='one'\n[law]\nholds=['one.rs']\n",
    )?;
    fs::write(
        dir.join("one.rs"),
        "#[kani::proof]\nfn one() {}\n#[kani::proof]\nfn two() {}\n",
    )?;
    git(&dir, &["init", "-q"])?;
    git(&dir, &["add", "."])?;
    git(&dir, &["commit", "-qm", "base"])?;
    let head = git(&dir, &["rev-parse", "HEAD"])?;
    assert_eq!(run(&dir, &[])?, "1");
    assert_eq!(run(&dir, &["--kind", "kani"])?, "2");
    let original: Value = serde_json::from_str(&run(&dir, &["--json"])?)?;
    assert!(original.get("evidence").is_none());
    let audit = || -> Result<Value> {
        let v: Value = serde_json::from_str(&run(&dir, &["--json", "--evidence"])?)?;
        anyhow::ensure!(v.get("law_digest") == original.get("law_digest"));
        v.get("evidence").cloned().ok_or_else(|| anyhow!("missing audit"))
    };
    assert_eq!(audit()?.get("status"), Some(&json!("missing")));
    let path = dir.join("target/gatekeeper/report.json");
    fs::write(&path, r#"{"version":"1.14.0","jobs":[]}"#)?;
    assert_eq!(audit()?.get("status"), Some(&json!("legacy")));
    fs::write(&path, "{")?;
    assert_eq!(audit()?.get("status"), Some(&json!("malformed")));
    let report = json!({"proofs":{"schema":1,"head":head},"jobs":[{"shard":"1/1","gates":[{
        "id":"local/law-one","outcome":{"passed":{"slow":false}},
        "proof":{"law":true,"kani":true,"nightly":false,"status":"verified","harnesses":["proofs::one"]}
    }]}]});
    fs::write(&path, report.to_string())?;
    let current = audit()?;
    assert_eq!(current.get("status"), Some(&json!("current")));
    assert_eq!(current.get("laws_observed"), Some(&json!(1)));
    assert_eq!(current.get("kani_verified"), Some(&json!(1)));
    assert_eq!(current.get("unverified_harnesses"), Some(&json!(["one.rs:two"])));
    assert!(run(&dir, &["--evidence", "target/gatekeeper/report.json"])?.contains("1/2 Kani"));
    fs::write(dir.join("untracked"), "dirty")?;
    assert_eq!(audit()?.get("status"), Some(&json!("dirty")));
    git(&dir, &["add", "."])?;
    assert_eq!(audit()?.get("kani_verified"), Some(&json!(0)));
    git(&dir, &["commit", "-qm", "advance"])?;
    assert_eq!(audit()?.get("status"), Some(&json!("stale")));
    assert_eq!(audit()?.get("laws_observed"), Some(&json!(0)));
    fs::remove_dir_all(dir)?;
    Ok(())
}
