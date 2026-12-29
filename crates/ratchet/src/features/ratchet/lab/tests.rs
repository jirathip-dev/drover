use super::{drover_exe, GitLab, ShellRunner};
use crate::config::RepoConfig;
use crate::ratchet::bugs::{count_mutant_survivors, rust_mutants_baseline, scan_bugs};
use crate::ratchet::check::Lab;
use crate::ratchet::invariants::{gates_dir, scan_invariants};
use crate::ratchet::measure::Runner;
use crate::ratchet::recipe::{Lang, Resolved};
use anyhow::{anyhow, Context, Result};
use drover_base::scratch::ScratchDir;
use std::path::Path;
use std::process::Command;

fn sh(dir: &Path, script: &str) -> Result<()> {
    let status = Command::new("sh").args(["-c", script]).current_dir(dir).status()?;
    anyhow::ensure!(status.success(), "{script}");
    Ok(())
}

fn init_s7s8_repo(head: &Path) -> Result<()> {
    let (gates, survivors) = (head.join(gates_dir()), head.join(rust_mutants_baseline()));
    std::fs::create_dir_all(gates.join("nested"))?;
    std::fs::create_dir_all(survivors.parent().context("no baseline folder")?)?;
    std::fs::create_dir_all(head.join("src"))?;
    std::fs::write(head.join("Cargo.toml"), "[package]\nname = \"x\"\n")?;
    std::fs::write(
        gates.join("law-a.toml"),
        "about = \"L1: base law\"\n[law]\nholds = [\"src/lib.rs\"]\n",
    )?;
    std::fs::write(
        gates.join("nested/law-sub.toml"),
        "about = \"L1b: nested base law\"\n[law]\nholds = [\"src/lib.rs\"]\n",
    )?;
    std::fs::write(&survivors, "src/lib.rs:1: mut_a\nsrc/lib.rs:2: mut_b\n")?;
    std::fs::write(
        head.join("src/lib.rs"),
        "#[test]\nfn bug_1_base() {}\n#[kani::proof]\nfn p1() {}\n",
    )?;
    sh(
        head,
        "git init -q -b staging && git -c user.email=t@t -c user.name=t add -A && \
         git -c user.email=t@t -c user.name=t commit -qm base && git update-ref refs/remotes/origin/staging HEAD && \
         git checkout -qb drover/issue-7",
    )?;
    std::fs::write(
        gates.join("law-b.toml"),
        "about = \"L2: new law\"\n[law]\nholds = [\"src/lib.rs\"]\n",
    )?;
    std::fs::write(&survivors, "src/lib.rs:1: mut_a\n")?;
    std::fs::write(
        head.join("src/lib.rs"),
        "#[test]\nfn bug_1_base() {}\n#[test]\nfn bug_2_head() {}\n#[kani::proof]\nfn p1() {}\n#[kani::proof]\nfn p2() {}\n",
    )?;
    sh(
        head,
        "git add -A && git -c user.email=t@t -c user.name=t commit -qm head",
    )
}

#[test]
fn git_lab_resolves_builtin_bug_tests_and_invariants_and_diffs_law_gates() -> Result<()> {
    let root = ScratchDir::new("ratchet-s7s8")?;
    let head = root.join("issue-7");
    init_s7s8_repo(&head)?;

    let mut lab = GitLab::new(&head, "staging", 1, 10);
    let Resolved::Recipe { metrics: bug_m, .. } = lab.resolve("bug-tests")? else {
        return Err(anyhow!("bug-tests built-in did not resolve"));
    };
    let Resolved::Recipe { metrics: inv_m, .. } = lab.resolve("invariants")? else {
        return Err(anyhow!("invariants built-in did not resolve"));
    };
    assert_eq!(bug_m.len(), 2);
    assert_eq!(inv_m.len(), 3);
    let change = lab
        .law_list_change()?
        .ok_or_else(|| anyhow!("expected law list change"))?;
    assert_eq!(change.added, ["L2: new law"]);
    assert!(change.removed.is_empty(), "{:?}", change.removed);
    assert!(change.diff.contains("+ L2: new law"), "{}", change.diff);
    let cfg = RepoConfig {
        private_names: vec!["new law".into()],
        ..RepoConfig::default()
    };
    let masked = lab.for_repo(&cfg).law_list_change()?.context("no law list change")?;
    assert_eq!(masked.head_digest, change.head_digest);
    assert_eq!(masked.diff, cfg.scrub("+ L2: new law"));
    assert!(!masked.diff.contains("new law"));
    assert_eq!(scan_bugs(&head, Some(Lang::Rust), None)?.count, 2);
    assert_eq!(count_mutant_survivors(&head)?.survivors, 1);
    let inv = scan_invariants(&head, Some(Lang::Rust))?;
    assert_eq!((inv.laws_count, inv.kani_count), (3, 2));
    let default_inv =
        ShellRunner::default().run(&head, &format!("{} ratchet invariants --root .", drover_exe()), 10)?;
    assert_eq!(default_inv.trim(), "3");
    Ok(())
}
