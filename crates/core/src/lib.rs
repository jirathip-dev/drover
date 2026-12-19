pub mod config;
pub mod db;
pub mod drive;
pub mod flow;
pub mod host;
pub mod model;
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
    use crate::flow::{
        decide, effective_in_flight_cap, is_dependency_of_occupied, FlowAction, IssueFacts,
    };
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
        fn prepare(
            &self,
            _repo_name: &str,
            _cfg: &RepoConfig,
            issue: u64,
            _branch: &str,
        ) -> Result<PathBuf> {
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
                mirror: Vec::new(),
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
        assert!(r2[0].actions.iter().any(|a| a.contains("checks passed")));

        // 4. Drive spawns review lane.
        let r3 = svc.drive_now(Some("demo"), "test")?;
        assert!(r3[0].actions.iter().any(|a| a.contains("spawned review")));

        // 5. Review finishes with VERDICT: PASS -> drive harvests verdict & merges with MayMerge proof!
        fake_lanes.finish_lane("drv-demo-1-review", 0, "Looks great!\nVERDICT: PASS")?;
        let r4 = svc.drive_now(Some("demo"), "test")?;
        assert!(r4[0].actions.iter().any(|a| a.contains("merged PR")));

        let merged = fake_host.with_state(|s| s.merged_prs.clone())?;
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].0, pr.number);
        assert_eq!(merged[0].1, pr.head_sha);
        Ok(())
    }

    #[test]
    fn fleet_wide_asks_and_agent_keys_work() -> Result<()> {
        let store = Store::open_memory()?;
        // Fleet-wide ask (issue: None) like #3406!
        let ask = store.create_ask(
            "synergy",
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
        assert!(store.list_asks(None, true)?.is_empty());

        let tok = store.create_agent_key("t3-code")?;
        assert_eq!(store.verify_agent_key(&tok)?.as_deref(), Some("t3-code"));
        assert!(store.revoke_agent_key("t3-code")?);
        assert_eq!(store.verify_agent_key(&tok)?, None);
        Ok(())
    }
}
