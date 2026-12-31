use crate::config::RepoConfig;
use crate::db::Store;
use crate::host::{fake::FakeHost, RepoHost};
use crate::ratchet::store::fixed_bug_issues;
use crate::shed::FakeLaneRunner;
use crate::test_support::drive_demo;
use crate::worktree::manager::WorktreeManager;
use anyhow::{bail, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

struct Unused;

impl WorktreeManager for Unused {
    fn prepare(&self, _: &str, _: &RepoConfig, _: u64, _: &str) -> Result<PathBuf> {
        bail!("no lane starts here")
    }
    fn run_checks(&self, _: &Path, _: &str, _: &BTreeMap<String, String>) -> Result<(bool, String)> {
        bail!("no check runs here")
    }
    fn prepare_job(&self, _: &str, _: &RepoConfig, _: &str) -> Result<PathBuf> {
        bail!("no job runs here")
    }
}

#[test]
fn bug_273_a_pass_with_an_empty_queue_imports_the_bugs_the_host_had_closed() -> Result<()> {
    let (store, host, lanes) = (Store::open_memory()?, FakeHost::new(), FakeLaneRunner::new());
    let bug = host.create_issue("an old bug", "", &["bug".into()])?.number;
    host.close_issue(bug)?;
    let mut cfg = RepoConfig {
        paused: true,
        ..RepoConfig::default()
    };
    drive_demo(&cfg, &store, &host, &lanes, &Unused)?;
    assert_eq!(fixed_bug_issues(&store, "demo")?, BTreeSet::new());

    cfg.paused = false;
    drive_demo(&cfg, &store, &host, &lanes, &Unused)?;
    assert_eq!(fixed_bug_issues(&store, "demo")?, BTreeSet::from([bug]));

    host.with_state(|s| s.fail_list_issues = true)?;
    drive_demo(&cfg, &store, &host, &lanes, &Unused)?;
    assert_eq!(fixed_bug_issues(&store, "demo")?, BTreeSet::from([bug]));
    Ok(())
}
