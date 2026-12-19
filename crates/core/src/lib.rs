pub mod config;
pub mod db;
pub mod drive;
pub mod flow;
pub mod host;
pub mod model;
pub mod ops;
pub mod repo_ctx;
pub mod service;
pub mod webhook;
pub use service::DroverService;
pub mod shed;
pub mod worktree;

#[cfg(test)]
mod tests {
    use crate::config::{Config, ProviderKind, RepoConfig};
    use crate::db::Store;
    use crate::drive::WorktreeManager;
    use crate::flow::{decide, effective_in_flight_cap, is_dependency_of_occupied, FlowAction, IssueFacts};
    use crate::host::fake::FakeHost;
    use crate::host::RepoHost;
    use crate::model::{CheckState, HostPr, IssueStage, QueueEntry};
    use crate::service::DroverService;
    use crate::shed::{FakeLaneRunner, LaneRunner};
    use anyhow::Result;
    use std::collections::{BTreeMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    struct DummyWorktree {
        checks_ok: bool,
    }

    impl WorktreeManager for DummyWorktree {
        fn prepare(&self, _repo_name: &str, _cfg: &RepoConfig, issue: u64, _branch: &str) -> Result<PathBuf> {
            Ok(PathBuf::from(format!("/tmp/drv-test-issue-{issue}")))
        }

        fn run_checks(&self, _cwd: &Path, _check_cmd: &str) -> Result<(bool, String)> {
            Ok((self.checks_ok, if self.checks_ok { "ok".into() } else { "fail".into() }))
        }
    }

    fn sample_entry(issue: u64, stage: IssueStage) -> QueueEntry {
        QueueEntry {
            repo: "demo".into(),
            issue,
            position: i64::try_from(issue).unwrap_or(0),
            stage,
            round: 0,
            blocked_by: vec![],
            lane: None,
            pr_number: None,
            pr_url: None,
            issue_url: None,
            title: Some(format!("Issue {issue}")),
            head_sha: None,
            failed_heads: vec![],
            last_verdict: None,
            waiting: None,
            updated_at: 0,
        }
    }

    #[test]
    fn recovery_cap_triggers_on_two_repeated_failures_and_allows_dep_override() {
        let mut a = sample_entry(1, IssueStage::Fix);
        a.pr_number = Some(10);
        a.failed_heads = vec!["a".repeat(40), "b".repeat(40)];
        a.blocked_by = vec![3];

        let mut b = sample_entry(2, IssueStage::Fix);
        b.pr_number = Some(11);
        b.failed_heads = vec!["c".repeat(40), "d".repeat(40)];

        let c = sample_entry(3, IssueStage::Queued);
        let entries = vec![a, b, c];

        let (cap, active) = effective_in_flight_cap(4, true, false, &entries);
        assert!(active);
        assert_eq!(cap, 2);
        assert!(is_dependency_of_occupied(3, &entries));
        assert!(!is_dependency_of_occupied(99, &entries));

        // Opt-out via auto_recovery=false keeps full configured cap.
        let (cap_off, active_off) = effective_in_flight_cap(4, false, false, &entries);
        assert!(!active_off);
        assert_eq!(cap_off, 4);
    }

    #[test]
    fn laws_refuse_main_target_even_when_reviewed_and_green() {
        let sha = "1".repeat(40);
        let mut entry = sample_entry(5, IssueStage::Review);
        entry.head_sha = Some(sha.clone());
        entry.last_verdict = Some("PASS".into());

        let pr = HostPr {
            number: 50,
            issue: Some(5),
            title: "Fix #5".into(),
            body: String::new(),
            state: "open".into(),
            head_branch: "drover/issue-5".into(),
            head_sha: sha,
            base_branch: "main".into(),
            mergeable: true,
            draft: false,
            url: "https://example/50".into(),
        };

        let action = decide(
            &IssueFacts {
                entry,
                pr: Some(pr),
                checks: CheckState::Pass,
                lane_live: false,
                open_ask: false,
                integration: "main".into(),
                max_rounds: 3,
            },
            true,
            &HashSet::new(),
        );
        assert!(matches!(action, FlowAction::Wait { .. }));
    }

    #[test]
    fn full_issue_lifecycle_impl_checks_review_merge() -> Result<()> {
        let fake_host = FakeHost::new();
        let fake_lanes = Arc::new(FakeLaneRunner::new());
        let issue = fake_host.create_issue("Add widget", "Please add a widget", &[])?;

        let mut repos = BTreeMap::new();
        repos.insert(
            "demo".to_string(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "jirathip/demo".into(),
                api_url: None,
                web_url: None,
                clone_url: None,
                token_file: None,
                integration: "staging".into(),
                check_cmd: Some("cargo test".into()),
                max_in_flight: 2,
                max_rounds: 3,
                auto_recovery: true,
                paused: false,
                heavy: false,
                serial: Vec::new(),
                roles: vec!["impl".into(), "rev".into()],
                host_tools_skip: Vec::new(),
                mirror: Vec::new(),
                local_nightly: false,
                nightly_cmd: None,
                ci_flaky_retries: 1,
                job: BTreeMap::new(),
                agent: "claude".into(),
                model: None,
                review_agent: None,
                review_model: None,
            },
        );
        let cfg = Config {
            repo: repos,
            ..Config::default()
        };
        let host_clone = fake_host.clone();
        let svc = DroverService::with_components(
            cfg,
            Store::open_memory()?,
            fake_lanes.clone(),
            Arc::new(DummyWorktree { checks_ok: true }),
            Arc::new(move |_| Ok(Box::new(host_clone.clone()))),
        );

        // 1. Enqueue issue -> drive spawns impl lane.
        svc.queue_add("demo", issue.number, "test")?;
        let r1 = svc.drive_now(Some("demo"), "test")?;
        assert_eq!(r1.len(), 1);
        assert_eq!(fake_lanes.list_lanes(Some("demo"))?.len(), 1);

        // 2. Impl agent opens PR targeting staging & finishes lane.
        let pr = fake_host.create_pr("Add widget", "Fixes #1", "drover/issue-1", "staging")?;
        fake_lanes.finish_lane("drv-demo-1-impl", 0, "done")?;

        // 3. Drive runs checks -> posts green status.
        let r2 = svc.drive_now(Some("demo"), "test")?;
        assert!(r2
            .first()
            .is_some_and(|r| r.actions.iter().any(|a| a.contains("checks passed"))));

        // 4. Drive spawns review lane.
        let r3 = svc.drive_now(Some("demo"), "test")?;
        assert!(r3
            .first()
            .is_some_and(|r| r.actions.iter().any(|a| a.contains("spawned review"))));

        // 5. Review finishes with VERDICT: PASS -> drive harvests verdict & merges with MayMerge proof!
        fake_lanes.finish_lane("drv-demo-1-review", 0, "Looks great!\nVERDICT: PASS")?;
        let r4 = svc.drive_now(Some("demo"), "test")?;
        assert!(r4
            .first()
            .is_some_and(|r| r.actions.iter().any(|a| a.contains("merged PR"))));

        let merged = fake_host.with_state(|s| s.merged_prs.clone())?;
        assert_eq!(merged.len(), 1);
        assert_eq!(merged.first().map(|m| m.0), Some(pr.number));
        assert_eq!(merged.first().map(|m| m.1.as_str()), Some(pr.head_sha.as_str()));
        Ok(())
    }

    #[test]
    fn fleet_wide_asks_and_agent_keys_work() -> Result<()> {
        let store = Store::open_memory()?;
        // Fleet-wide ask (issue: None) like #3406!
        let ask = store.create_ask(
            "demo",
            None,
            "deploy",
            "Promote staging to main?",
            &["Yes".into(), "Hold".into()],
            "drover",
        )?;
        assert_eq!(ask.issue, None);
        assert_eq!(store.list_asks(None, true)?.len(), 1);

        let answered = store.answer_ask(&ask.id, "Yes", "t3-code")?;
        assert_eq!(answered.status, "answered");
        assert_eq!(answered.answered_by.as_deref(), Some("t3-code"));
        assert_eq!(store.list_asks(None, true)?.len(), 0);

        let tok = store.create_agent_key("t3-code")?;
        assert_eq!(store.verify_agent_key(&tok)?.as_deref(), Some("t3-code"));
        assert!(store.revoke_agent_key("t3-code")?);
        assert_eq!(store.verify_agent_key(&tok)?, None);
        Ok(())
    }

    #[test]
    fn pr_matcher_prefers_pr_issue_ignores_closed_merged_and_foreign_mentions() {
        let mk = |number: u64, issue: Option<u64>, state: &str, branch: &str, title: &str, body: &str| HostPr {
            number,
            issue,
            title: title.into(),
            body: body.into(),
            state: state.into(),
            head_branch: branch.into(),
            head_sha: "b".repeat(40),
            base_branch: "staging".into(),
            mergeable: true,
            draft: false,
            url: format!("https://anvil.local/prs/{number}"),
        };

        let prs = vec![
            // Historical merged PR mentioning #4920 in body (must NOT match #4920)
            mk(
                4922,
                Some(4919),
                "merged",
                "issue-4919",
                "Other (#4919)",
                "Related #4920",
            ),
            // Closed PR mentioning #4901 in body (must NOT match #4901)
            mk(
                5000,
                Some(3791),
                "closed",
                "issue-3791",
                "Closed PR",
                "Touches #4901 and #4887",
            ),
            // Open PR belonging to #5007 that mentions #5009 in title (must NOT match #5009)
            mk(5010, Some(5007), "open", "issue-5007", "Work for #5007 (see #5009)", ""),
            // Open PR with title #49010 (must NOT substring-match #4901)
            mk(6000, None, "open", "misc-branch", "Fix #49010", ""),
            // Legitimate open PR owned by #4901 via `issue` field
            mk(5099, Some(4901), "open", "custom-branch", "Unrelated title", ""),
        ];

        assert_eq!(crate::drive::match_pr_for_issue(4920, &prs), None);
        assert_eq!(crate::drive::match_pr_for_issue(4887, &prs), None);
        assert_eq!(crate::drive::match_pr_for_issue(5009, &prs), None);
        assert_eq!(
            crate::drive::match_pr_for_issue(4901, &prs).map(|p| p.number),
            Some(5099)
        );
    }

    #[test]
    fn paused_repo_skips_mark_merged_and_run_checks() -> Result<()> {
        let store = Store::open_memory()?;
        store.queue_add("demo-apps", 5009, Some("Open issue"), None, "test")?;

        let fake_host = FakeHost::new();
        let pr = fake_host.create_pr("Fix #5009", "Closes #5009", "issue-5009", "staging")?;
        fake_host.with_state(|s| {
            if let Some(p) = s.prs.get_mut(&pr.number) {
                p.state = "merged".into();
                p.issue = Some(5009);
            }
        })?;

        let cfg = RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "demo-apps".into(),
            api_url: None,
            web_url: None,
            clone_url: None,
            token_file: None,
            integration: "staging".into(),
            check_cmd: Some("cargo test".into()),
            max_in_flight: 4,
            max_rounds: 3,
            auto_recovery: true,
            paused: true,
            heavy: false,
            serial: Vec::new(),
            roles: vec!["impl".into(), "rev".into()],
            host_tools_skip: Vec::new(),
            mirror: Vec::new(),
            local_nightly: false,
            nightly_cmd: None,
            ci_flaky_retries: 1,
            job: BTreeMap::new(),
            agent: "claude".into(),
            model: None,
            review_agent: None,
            review_model: None,
        };

        let rep = crate::drive::drive_repo(
            "demo-apps",
            &cfg,
            &store,
            &fake_host,
            &FakeLaneRunner::new(),
            &DummyWorktree { checks_ok: true },
            "daemon",
        )?;
        assert_eq!(rep.actions.len(), 0);
        let rows = store.queue_list(Some("demo-apps"), true)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows.first().map(|r| r.stage), Some(IssueStage::Queued));
        assert_eq!(rows.first().and_then(|r| r.pr_number), None);
        Ok(())
    }

    #[test]
    fn gatekeeper_wrapper_resolves_to_run_check() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drover-gk-test-{}", std::process::id()));
        let gk = dir.join(".gatekeeper");
        std::fs::create_dir_all(&gk)?;
        std::fs::write(gk.join("run"), "#!/bin/sh\n")?;
        let conv = crate::repo_ctx::RepoConventions::load(&dir);
        assert_eq!(
            conv.resolve_check_cmd(None, &dir).as_deref(),
            Some("./.gatekeeper/run check")
        );
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn housekeep_prunes_completed_worktrees() -> Result<()> {
        let tmp = std::env::temp_dir().join(format!("drover-hk-test-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&tmp));
        let active_wt = tmp.join("demo/issue-10");
        let done_wt = tmp.join("demo/issue-99");
        std::fs::create_dir_all(&active_wt)?;
        std::fs::create_dir_all(&done_wt)?;
        std::fs::write(done_wt.join("junk.txt"), "old")?;

        let store = Store::open_memory()?;
        store.queue_add("demo", 10, Some("Active"), None, "test")?;

        let cfg = Config {
            work_dir: tmp.clone(),
            ..Config::default()
        };
        let rep = crate::ops::housekeep(&cfg, &store, "test")?;
        assert_eq!(rep.removed_worktrees, vec!["demo/issue-99".to_string()]);
        assert!(active_wt.exists());
        assert!(!done_wt.exists());
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }
}
