pub mod amend;
pub mod clean;
pub mod config;
pub mod db;
mod disk;
pub mod doctor;
pub mod drive;
pub mod flow;
mod git;
pub mod har;
pub mod heavy;
pub mod host;
pub(crate) mod hotspots;
pub mod lessons;
pub mod liveness;
mod lockfile;
pub mod mirror_watch;
pub mod model;
pub(crate) mod needs;
pub mod ops;
pub mod outbound;
mod process;
pub mod push;
pub mod ratchet;
pub(crate) mod release;
pub mod repo_ctx;
pub(crate) mod rethink;
mod schedule;
mod scratch;
pub mod self_update;
pub mod service;
pub(crate) mod setup_runner;
pub mod setup_scan;
pub mod signal;
pub mod timer;
pub mod triage;
pub(crate) mod ui_sync;
pub mod waiting;
pub mod webhook;
pub use service::DroverService;
pub mod shed;
pub mod spike;
pub mod worktree;

/// The commit this binary was built from (`DROVER_BUILD_SHA` at build time, set by the release workflow), or
/// `unknown` for a local build, which `drover self-update` always replaces.
pub const BUILD_SHA: &str = match option_env!("DROVER_BUILD_SHA") {
    Some(s) => s,
    None => "unknown",
};

/// `drover --version`'s text after the name: `<version> (<sha>)`, which `self-update` reads back from a download.
#[must_use]
pub fn version_line() -> String {
    format!("{} ({BUILD_SHA})", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    mod drive_concurrency;
    mod events_page;
    mod external_prs;
    mod flow_transitions;
    mod har;
    mod heavy_slots;
    mod housekeep;
    mod impl_retry_and_stats;
    mod job_lanes;
    mod jobs_api;
    mod lane_telemetry;
    mod liveness;
    mod mirror_capacity;
    mod ops;
    mod owner_merge;
    mod parity;
    mod pr_body_sync;
    mod process;
    mod ratchet;
    mod review_findings;
    mod setup;
    mod signal;
    mod spike;
    mod stage_approval;
    mod stage_rounds;
    mod status_accounts;
    mod status_projection;
    mod update;

    use crate::config::{Config, ProviderKind, RepoConfig};
    use crate::db::Store;
    use crate::drive::WorktreeManager;
    use crate::flow::{
        decide, effective_in_flight_cap, is_dependency_of_occupied, next_pre_impl_stage, FlowAction, IssueFacts,
        PreImplStage,
    };
    use crate::host::fake::FakeHost;
    use crate::host::RepoHost;
    use crate::model::{CheckState, HostPr, IssueStage, QueueEntry, StageVerdict, WorkflowState};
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

        fn run_checks(&self, _cwd: &Path, _check_cmd: &str, _env: &BTreeMap<String, String>) -> Result<(bool, String)> {
            Ok((self.checks_ok, if self.checks_ok { "ok".into() } else { "fail".into() }))
        }

        fn prepare_job(&self, _repo_name: &str, _cfg: &RepoConfig, job: &str) -> Result<PathBuf> {
            Ok(PathBuf::from(format!("/tmp/drv-test-job-{job}")))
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
            pr_draft: false,
            issue_url: None,
            title: Some(format!("Issue {issue}")),
            head_sha: None,
            failed_heads: vec![],
            last_verdict: None,
            waiting: None,
            updated_at: 0,
            workflow: WorkflowState::default(),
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
            same_repo: true,
            mergeable: true,
            draft: false,
            author: None,
            updated_at: 0,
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
                pre_impl: None,
                verify: false,
                behind: false,
                overlap: None,
                now: 0,
            },
            true,
            &HashSet::new(),
        );
        assert!(matches!(action, FlowAction::Wait { .. }));
    }

    /// A service with one Forgejo repo `demo` (green `cargo test` checks) on a fake host and fake lanes.
    fn demo_service(repo: RepoConfig) -> Result<(DroverService, FakeHost, Arc<FakeLaneRunner>)> {
        demo_service_with(repo, Arc::new(DummyWorktree { checks_ok: true }))
    }

    /// [`demo_service`] with a caller-supplied worktree manager.
    fn demo_service_with(
        repo: RepoConfig,
        worktrees: Arc<dyn WorktreeManager>,
    ) -> Result<(DroverService, FakeHost, Arc<FakeLaneRunner>)> {
        let fake_host = FakeHost::new();
        let fake_lanes = Arc::new(FakeLaneRunner::new());
        let mut repos = BTreeMap::new();
        repos.insert(
            "demo".to_string(),
            RepoConfig {
                provider: ProviderKind::Forgejo,
                slug: "example/demo".into(),
                check_cmd: Some("cargo test".into()),
                ..repo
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
            worktrees,
            Arc::new(move |_| Ok(Box::new(host_clone.clone()))),
        );
        Ok((svc, fake_host, fake_lanes))
    }

    #[test]
    fn full_issue_lifecycle_impl_checks_review_merge() -> Result<()> {
        let (svc, fake_host, fake_lanes) = demo_service(RepoConfig {
            max_in_flight: 2,
            ..RepoConfig::default()
        })?;
        let issue = fake_host.create_issue("Add widget", "Please add a widget", &[])?;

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
        assert_eq!(issue_state(&fake_host, issue.number)?.as_deref(), Some("closed"));
        Ok(())
    }

    pub(crate) fn drive_demo(
        cfg: &RepoConfig,
        store: &Store,
        host: &dyn RepoHost,
        lanes: &dyn LaneRunner,
        worktrees: &dyn WorktreeManager,
    ) -> Result<crate::drive::DriveReport> {
        crate::drive::drive_repo("demo", cfg, store, host, lanes, worktrees, "daemon")
    }

    fn issue_state(host: &FakeHost, number: u64) -> Result<Option<String>> {
        host.with_state(|s| s.issues.get(&number).map(|i| i.state.clone()))
    }

    /// A tracked PR merged on the host outside drover, with `fail_close` making the host refuse to close.
    fn drive_merged_elsewhere(fail_close: bool) -> Result<(Store, FakeHost, u64)> {
        let store = Store::open_memory()?;
        let fake_host = FakeHost::new();
        let issue = fake_host.create_issue("Merged elsewhere", "", &[])?;
        store.queue_add("demo", issue.number, Some("Merged elsewhere"), None, "test")?;
        let pr = fake_host.create_pr("Fix", "Fixes", "drover/issue-1", "staging")?;
        fake_host.with_state(|s| {
            if let Some(p) = s.prs.get_mut(&pr.number) {
                p.state = "merged".into();
                p.issue = Some(issue.number);
            }
            if fail_close {
                s.fail_close_issue.insert(issue.number);
            }
        })?;
        let mut entry = store
            .queue_get("demo", issue.number)?
            .ok_or_else(|| anyhow::anyhow!("queue row missing"))?;
        entry.pr_number = Some(pr.number);
        entry.stage = IssueStage::Review;
        store.queue_upsert(&entry)?;
        let cfg = RepoConfig {
            slug: "demo".into(),
            check_cmd: Some("cargo test".into()),
            ..RepoConfig::default()
        };
        drive_demo(
            &cfg,
            &store,
            &fake_host,
            &FakeLaneRunner::new(),
            &DummyWorktree { checks_ok: true },
        )?;
        assert_eq!(
            store.queue_get("demo", issue.number)?.map(|e| e.stage),
            Some(IssueStage::Merged)
        );
        Ok((store, fake_host, issue.number))
    }

    #[test]
    fn mark_merged_closes_linked_issue_on_host() -> Result<()> {
        let (store, fake_host, issue) = drive_merged_elsewhere(false)?;
        assert_eq!(issue_state(&fake_host, issue)?.as_deref(), Some("closed"));
        assert!(!store
            .recent_events(Some("demo"), 100)?
            .iter()
            .any(|e| e.kind == "close-issue-failed"));
        Ok(())
    }

    #[test]
    fn mark_merged_logs_a_failed_issue_close() -> Result<()> {
        let (store, fake_host, issue) = drive_merged_elsewhere(true)?;
        assert_eq!(issue_state(&fake_host, issue)?.as_deref(), Some("open"));
        assert!(store
            .recent_events(Some("demo"), 100)?
            .iter()
            .any(|e| e.kind == "close-issue-failed" && e.issue == Some(issue)));
        Ok(())
    }

    fn waiting_ask(store: &Store, issue: u64) -> Result<crate::model::AskRecord> {
        store.queue_add("demo", issue, Some("t"), None, "test")?;
        let mut entry = store
            .queue_get("demo", issue)?
            .ok_or_else(|| anyhow::anyhow!("queue row missing"))?;
        entry.stage = IssueStage::WaitingAsk;
        store.queue_upsert(&entry)?;
        store.create_ask(
            "demo",
            Some(issue),
            "recovery",
            "Stuck: retry or park?",
            &["Retry".into(), "Park issue".into()],
            "drover",
        )
    }

    #[test]
    fn park_answer_parks_issue_and_other_answers_requeue() -> Result<()> {
        let store = Store::open_memory()?;
        let parked = waiting_ask(&store, 7)?;
        store.answer_ask(&parked.id, "park ISSUE", "owner")?;
        let entry = store.queue_get("demo", 7)?;
        assert_eq!(entry.as_ref().map(|e| e.stage), Some(IssueStage::Parked));
        assert!(entry.and_then(|e| e.waiting).is_some_and(|w| w.contains(&parked.id)));

        // The "Park issue" option picked by number parks too.
        let by_number = waiting_ask(&store, 6)?;
        store.answer_ask(&by_number.id, "2", "owner")?;
        assert_eq!(store.queue_get("demo", 6)?.map(|e| e.stage), Some(IssueStage::Parked));

        let retried = waiting_ask(&store, 8)?;
        store.answer_ask(&retried.id, "Retry", "owner")?;
        assert_eq!(store.queue_get("demo", 8)?.map(|e| e.stage), Some(IssueStage::Queued));

        // Free text that only starts with "park" is not a park answer.
        let free_text = waiting_ask(&store, 5)?;
        store.answer_ask(&free_text.id, "Parking lot is fine, use B", "owner")?;
        assert_eq!(store.queue_get("demo", 5)?.map(|e| e.stage), Some(IssueStage::Queued));
        Ok(())
    }

    /// The options of a real failed-review escalation (round 3 of 3), as `decide` builds them.
    fn failed_review_escalation_options() -> Result<Vec<String>> {
        let sha = "7".repeat(40);
        let mut entry = sample_entry(7, IssueStage::Review);
        entry.round = 3;
        entry.pr_number = Some(70);
        entry.head_sha = Some(sha.clone());
        entry.last_verdict = Some("FAIL".into());
        let action = decide(
            &IssueFacts {
                entry,
                pr: Some(green_pr(&sha)),
                checks: CheckState::Pass,
                lane_live: false,
                open_ask: false,
                integration: "staging".into(),
                max_rounds: 3,
                pre_impl: None,
                verify: false,
                behind: false,
                overlap: None,
                now: 0,
            },
            true,
            &HashSet::new(),
        );
        match action {
            FlowAction::EscalateAsk { options, .. } => Ok(options),
            other => Err(anyhow::anyhow!("expected an escalation, got {other:?}")),
        }
    }

    #[test]
    fn escalation_park_option_parks_the_issue() -> Result<()> {
        let options = failed_review_escalation_options()?;
        let park = options
            .iter()
            .position(|o| o.to_ascii_lowercase().starts_with("park"))
            .ok_or_else(|| anyhow::anyhow!("escalation offers no park option: {options:?}"))?;
        let store = Store::open_memory()?;
        for (issue, answer) in [
            (3, options.get(park).cloned().unwrap_or_default()),
            (2, (park + 1).to_string()),
        ] {
            store.queue_upsert(&sample_entry(issue, IssueStage::WaitingAsk))?;
            let ask = store.create_ask("demo", Some(issue), "escalate", "Failed review", &options, "drover")?;
            store.answer_ask(&ask.id, &answer, "owner")?;
            assert_eq!(
                store.queue_get("demo", issue)?.map(|e| e.stage),
                Some(IssueStage::Parked),
                "answer {answer:?} should park"
            );
        }
        Ok(())
    }

    /// Answering a drive escalation with "Give one more fix round" must grant that round: the next `decide`
    /// spawns a fix instead of re-opening the same ask. A hand-made ask leaves `round` alone.
    #[test]
    fn one_more_round_answer_grants_a_fix_round() -> Result<()> {
        let sha = "7".repeat(40);
        let options = failed_review_escalation_options()?;
        let store = Store::open_memory()?;
        let mut entry = sample_entry(7, IssueStage::WaitingAsk);
        entry.round = 3;
        entry.pr_number = Some(70);
        entry.head_sha = Some(sha.clone());
        entry.last_verdict = Some("FAIL".into());
        store.queue_upsert(&entry)?;
        let ask = store.open_or_reuse_ask("demo", Some(7), "escalate", "Failed review", &options, "drover")?;
        store.answer_ask(&ask.id, "1", "owner")?;
        let requeued = store
            .queue_get("demo", 7)?
            .ok_or_else(|| anyhow::anyhow!("queue row missing"))?;
        assert_eq!(requeued.stage, IssueStage::Queued);
        assert_eq!(requeued.round, 2);
        let action = decide(
            &IssueFacts {
                entry: requeued,
                pr: Some(green_pr(&sha)),
                checks: CheckState::Pass,
                lane_live: false,
                open_ask: false,
                integration: "staging".into(),
                max_rounds: 3,
                pre_impl: None,
                verify: false,
                behind: false,
                overlap: None,
                now: 0,
            },
            true,
            &HashSet::new(),
        );
        assert!(
            matches!(action, FlowAction::SpawnFix { next_round: 3, .. }),
            "expected fix round 3, got {action:?}"
        );

        // A hand-made ask (not drive's) requeues without touching `round`.
        let mut manual = sample_entry(8, IssueStage::WaitingAsk);
        manual.round = 3;
        store.queue_upsert(&manual)?;
        let hand_made = store.create_ask("demo", Some(8), "escalate", "Owner question", &options, "owner")?;
        store.answer_ask(&hand_made.id, "1", "owner")?;
        assert_eq!(store.queue_get("demo", 8)?.map(|e| e.round), Some(3));
        Ok(())
    }

    /// Only an explicit round-granting option credits a round on a drive ask. Free text, a near-miss park typo,
    /// "Retry impl lane" and a park answer all leave `round` where it was.
    #[test]
    fn only_round_grant_options_credit_a_round() -> Result<()> {
        let store = Store::open_memory()?;
        let cases: [(u64, &[&str], &str, u32); 7] = [
            (
                20,
                &["Give one more fix round", "Park issue for owner inspection"],
                " give ONE more fix round ",
                2,
            ),
            (21, &["Rebase in another fix round", "Park issue"], "1", 2),
            (
                22,
                &["Give one more fix round", "Park issue for owner inspection"],
                "let me look first",
                3,
            ),
            (
                23,
                &["Give one more fix round", "Park issue for owner inspection"],
                "Parkk",
                3,
            ),
            (24, &["Retry impl lane", "Park issue"], "1", 3),
            (25, &["Retry impl lane", "Park issue"], "2", 3),
            (
                26,
                &["Give one more fix round", "Park issue for owner inspection"],
                "2",
                3,
            ),
        ];
        for (issue, options, answer, want_round) in cases {
            let mut entry = sample_entry(issue, IssueStage::WaitingAsk);
            entry.round = 3;
            store.queue_upsert(&entry)?;
            let options: Vec<String> = options.iter().map(|o| (*o).to_string()).collect();
            let ask = store.open_or_reuse_ask("demo", Some(issue), "escalate", "Spent", &options, "drover")?;
            store.answer_ask(&ask.id, answer, "owner")?;
            assert_eq!(
                store.queue_get("demo", issue)?.map(|e| e.round),
                Some(want_round),
                "answer {answer:?} to {options:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn park_answer_leaves_an_issue_outside_waiting_ask_alone() -> Result<()> {
        let store = Store::open_memory()?;
        let ask = waiting_ask(&store, 4)?;
        let mut entry = store
            .queue_get("demo", 4)?
            .ok_or_else(|| anyhow::anyhow!("queue row missing"))?;
        // The issue moved on (a live impl lane) before the owner answered.
        entry.stage = IssueStage::Impl;
        store.queue_upsert(&entry)?;
        store.answer_ask(&ask.id, "Park issue", "owner")?;
        assert_eq!(store.queue_get("demo", 4)?.map(|e| e.stage), Some(IssueStage::Impl));
        Ok(())
    }

    #[test]
    fn drive_asks_reuse_an_open_ask_for_same_repo_issue_kind() -> Result<()> {
        let store = Store::open_memory()?;
        let first = store.open_or_reuse_ask("demo", Some(9), "recovery", "Stuck: retry or park?", &[], "drover")?;
        let again = store.open_or_reuse_ask("demo", Some(9), "recovery", "Stuck again?", &[], "drover")?;
        assert_eq!(again.id, first.id);
        assert_eq!(again.question, first.question);
        assert_eq!(store.list_asks(Some("demo"), true)?.len(), 1);

        // A different kind, or the same kind once the first is answered, opens a fresh ask.
        let other = store.open_or_reuse_ask("demo", Some(9), "design", "Pick a design", &[], "drover")?;
        assert_ne!(other.id, first.id);
        store.answer_ask(&first.id, "Retry", "owner")?;
        let fresh = store.open_or_reuse_ask("demo", Some(9), "recovery", "Stuck a third time?", &[], "drover")?;
        assert_ne!(fresh.id, first.id);

        // Fleet-wide asks (no issue) are never merged together.
        let a = store.open_or_reuse_ask("demo", None, "deploy", "Promote?", &[], "drover")?;
        let b = store.open_or_reuse_ask("demo", None, "deploy", "Promote again?", &[], "drover")?;
        assert_ne!(a.id, b.id);
        Ok(())
    }

    #[test]
    fn drive_never_takes_over_an_ask_opened_by_hand() -> Result<()> {
        let store = Store::open_memory()?;
        // A person opens an ask by hand (CLI, `/api/v1/asks` or MCP) with the same `(repo, issue, kind)` drive uses.
        let manual = store.create_ask("demo", Some(5), "escalate", "Should we split this issue?", &[], "cli")?;
        let drive = store.open_or_reuse_ask("demo", Some(5), "escalate", "Failed review — proceed?", &[], "drover")?;
        assert_ne!(drive.id, manual.id, "drive must not reuse a hand-made ask");
        assert_eq!(drive.question, "Failed review — proceed?");
        // Drive still dedups against its own card.
        let again = store.open_or_reuse_ask("demo", Some(5), "escalate", "Failed review again?", &[], "drover")?;
        assert_eq!(again.id, drive.id);
        assert_eq!(store.list_asks(Some("demo"), true)?.len(), 2);
        Ok(())
    }

    #[test]
    fn drive_owned_column_is_added_to_an_old_asks_table() -> Result<()> {
        let path = std::env::temp_dir().join(format!("drover-asks-migrate-{}.db", std::process::id()));
        drop(std::fs::remove_file(&path));
        {
            let conn = rusqlite::Connection::open(&path)?;
            conn.execute_batch(
                "CREATE TABLE asks (id TEXT PRIMARY KEY, repo TEXT NOT NULL, issue INTEGER, kind TEXT NOT NULL,
                 question TEXT NOT NULL, options TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'open', answer TEXT,
                 answered_by TEXT, created_at INTEGER NOT NULL, answered_at INTEGER);
                 INSERT INTO asks (id, repo, issue, kind, question, options, created_at)
                 VALUES ('q1', 'demo', 2, 'escalate', 'Old card', '[]', 0);",
            )?;
        }
        let store = Store::open(&path)?;
        // Rows from before the column existed are treated as hand-made and never reused.
        let drive = store.open_or_reuse_ask("demo", Some(2), "escalate", "New card", &[], "drover")?;
        assert_ne!(drive.id, "q1");
        drop(store);
        drop(std::fs::remove_file(&path));
        Ok(())
    }

    #[test]
    fn explicit_asks_are_never_merged_into_an_open_ask() -> Result<()> {
        let store = Store::open_memory()?;
        let first = waiting_ask(&store, 3)?;
        // CLI, `/api/v1/asks` and MCP call `create_ask`: a second question of the same kind keeps its own card.
        let second = store.create_ask("demo", Some(3), "recovery", "A different question", &[], "owner")?;
        assert_ne!(second.id, first.id);
        assert_eq!(second.question, "A different question");
        assert_eq!(store.list_asks(Some("demo"), true)?.len(), 2);
        store.answer_ask(&first.id, "Retry", "owner")?;
        let open = store.list_asks(Some("demo"), true)?;
        assert_eq!(
            open.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec![second.id.as_str()]
        );
        Ok(())
    }

    #[test]
    fn drive_now_waits_for_the_drive_lock() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drover-drive-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        // Opened the way the CLI and daemon open it: the lock lives next to the state db.
        let svc = Arc::new(DroverService::open(Config {
            state_db: dir.join("drover.db"),
            ..Config::default()
        })?);
        let lock_path = dir.join("drive.lock");

        // Another holder (a separate open file description, as a second process would have) owns the lock.
        let holder = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)?;
        holder.lock()?;
        let (tx, rx) = std::sync::mpsc::channel();
        let svc2 = Arc::clone(&svc);
        let worker = std::thread::spawn(move || {
            let res = svc2.drive_now(None, "cli").map(|r| r.len());
            tx.send(()).ok();
            res
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(30)).is_err(),
            "drive ran while the lock was held"
        );
        holder.unlock()?;
        drop(holder);
        rx.recv_timeout(std::time::Duration::from_secs(10))?;
        let ran = worker.join().map_err(|_| anyhow::anyhow!("drive thread panicked"))??;
        assert_eq!(ran, 0, "no repos configured");
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn drive_now_gives_up_on_a_held_drive_lock_after_its_bounded_wait() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drover-drive-lock-bounded-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let svc = DroverService::open(Config {
            state_db: dir.join("drover.db"),
            drive_lock_wait_ms: 30,
            ..Config::default()
        })?;
        let holder = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("drive.lock"))?;
        holder.lock()?;

        // Returns (rather than blocking until the holder lets go) with an error naming the held lock.
        let Err(err) = svc.drive_now(None, "daemon") else {
            return Err(anyhow::anyhow!("drive ran while another drive held the lock"));
        };
        assert!(
            err.to_string().contains("still held by another drive after 30 ms"),
            "{err:#}"
        );

        // Free again: the next drive takes the lock at once.
        holder.unlock()?;
        assert_eq!(svc.drive_now(None, "daemon")?.len(), 0);
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn a_corrupt_queue_json_column_is_an_error_not_a_reset() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drover-corrupt-row-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let db = dir.join("drover.db");
        let store = Store::open(&db)?;
        let mut entry = sample_entry(9, IssueStage::Design);
        entry.workflow.done.push("design".into());
        store.queue_upsert(&entry)?;

        for (column, bad) in [
            ("workflow", "{not json"),
            ("blocked_by", "[1,"),
            ("failed_heads", "oops"),
        ] {
            let raw = rusqlite::Connection::open(&db)?;
            raw.execute(&format!("UPDATE queue_items SET {column} = ?1 WHERE issue = 9"), [bad])?;
            let err = store
                .queue_get("demo", 9)
                .err()
                .ok_or_else(|| anyhow::anyhow!("corrupt {column} parsed as a default"))?;
            assert!(format!("{err:#}").contains("Conversion error"), "{column}: {err:#}");
            assert!(store.queue_list(Some("demo"), true).is_err(), "{column}");
            // Restore the row so the next column is tested on its own.
            store.queue_upsert(&entry)?;
        }
        // The stored workflow survived: nothing was reset to an empty default.
        let back = store.queue_get("demo", 9)?.ok_or_else(|| anyhow::anyhow!("row gone"))?;
        assert_eq!(back.workflow.done, vec!["design".to_string()]);
        drop(std::fs::remove_dir_all(&dir));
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
            same_repo: true,
            mergeable: true,
            draft: false,
            author: None,
            updated_at: 0,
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
            slug: "demo-apps".into(),
            check_cmd: Some("cargo test".into()),
            paused: true,
            ..RepoConfig::default()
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
        let done_wt = housekeep::managed_worktree(&tmp, "demo", "issue-99")?;
        std::fs::create_dir_all(&active_wt)?;

        let store = Store::open_memory()?;
        store.queue_add("demo", 10, Some("Active"), None, "test")?;

        let cfg = Config {
            work_dir: tmp.clone(),
            derived_data_max_age_hours: 0,
            ..Config::default()
        };
        let rep = crate::ops::housekeep(&cfg, &store, &[], "test")?;
        assert_eq!(rep.removed_worktrees, vec!["demo/issue-99".to_string()]);
        assert!(active_wt.exists());
        assert!(!done_wt.exists());
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn pre_impl_stage_needs_role_and_matching_label() {
        let roles = strings(&["impl", "rev", "design", "architect"]);
        let none = BTreeMap::new();
        let labels = strings(&["Design", "architect"]);

        // Role disabled or label missing -> no stage.
        assert_eq!(
            next_pre_impl_stage(&strings(&["impl", "rev"]), &none, &labels, &[]),
            None
        );
        assert_eq!(next_pre_impl_stage(&roles, &none, &strings(&["bug"]), &[]), None);

        // design runs before architect; done stages are skipped.
        assert_eq!(
            next_pre_impl_stage(&roles, &none, &labels, &[]),
            Some(PreImplStage::Design)
        );
        assert_eq!(
            next_pre_impl_stage(&roles, &none, &labels, &strings(&["design"])),
            Some(PreImplStage::Architect)
        );
        assert_eq!(
            next_pre_impl_stage(&roles, &none, &labels, &strings(&["design", "architect"])),
            None
        );

        // Configured labels replace the default, and `*` selects every issue.
        let mut custom = BTreeMap::new();
        custom.insert("design".to_string(), strings(&["needs-design"]));
        custom.insert("architect".to_string(), strings(&["*"]));
        assert_eq!(
            next_pre_impl_stage(&roles, &custom, &labels, &[]),
            Some(PreImplStage::Architect)
        );
        assert_eq!(
            next_pre_impl_stage(&roles, &custom, &strings(&["needs-design"]), &[]),
            Some(PreImplStage::Design)
        );
    }

    #[test]
    fn pre_impl_stages_run_in_roles_order() {
        let none = BTreeMap::new();
        let labels = strings(&["design", "architect"]);
        let roles = strings(&["Architect", "design", "impl", "rev"]);
        assert_eq!(
            next_pre_impl_stage(&roles, &none, &labels, &[]),
            Some(PreImplStage::Architect)
        );
        assert_eq!(
            next_pre_impl_stage(&roles, &none, &labels, &strings(&["architect"])),
            Some(PreImplStage::Design)
        );
        assert_eq!(
            next_pre_impl_stage(&roles, &none, &labels, &strings(&["design", "architect"])),
            None
        );
        // A stage the issue isn't labelled for is skipped, whatever its position.
        assert_eq!(
            next_pre_impl_stage(&roles, &none, &strings(&["design"]), &[]),
            Some(PreImplStage::Design)
        );
        assert_eq!(PreImplStage::from_role(" DESIGN "), Some(PreImplStage::Design));
        assert_eq!(PreImplStage::from_role("impl"), None);
    }

    fn green_pr(sha: &str) -> HostPr {
        HostPr {
            number: 70,
            issue: Some(7),
            title: "Fix #7".into(),
            body: String::new(),
            state: "open".into(),
            head_branch: "drover/issue-7".into(),
            head_sha: sha.into(),
            base_branch: "staging".into(),
            same_repo: true,
            mergeable: true,
            draft: false,
            author: None,
            updated_at: 0,
            url: "https://example/70".into(),
        }
    }

    fn decide_reviewed(verify_role: bool, verify: Option<StageVerdict>) -> FlowAction {
        let sha = "7".repeat(40);
        let mut entry = sample_entry(7, IssueStage::Review);
        entry.pr_number = Some(70);
        entry.head_sha = Some(sha.clone());
        entry.last_verdict = Some("PASS".into());
        entry.workflow.verify = verify;
        decide(
            &IssueFacts {
                entry,
                pr: Some(green_pr(&sha)),
                checks: CheckState::Pass,
                lane_live: false,
                open_ask: false,
                integration: "staging".into(),
                max_rounds: 3,
                pre_impl: None,
                verify: verify_role,
                behind: false,
                overlap: None,
                now: 0,
            },
            true,
            &HashSet::new(),
        )
    }

    #[test]
    fn verify_role_requires_second_laws_stage_before_merge() -> Result<()> {
        let sha = "7".repeat(40);
        // Without the verify role, a passing review alone merges.
        assert!(matches!(decide_reviewed(false, None), FlowAction::Merge { .. }));
        // With it, drover-laws refuses stage 1 as stale -> verify lane.
        assert!(matches!(decide_reviewed(true, None), FlowAction::SpawnVerify { .. }));
        // A verify verdict at an older head does not count.
        let old = StageVerdict {
            sha: "8".repeat(40),
            pass: true,
        };
        assert!(matches!(
            decide_reviewed(true, Some(old)),
            FlowAction::SpawnVerify { .. }
        ));
        // Verify FAIL at head -> fix round.
        let fail = StageVerdict {
            sha: sha.clone(),
            pass: false,
        };
        assert!(matches!(
            decide_reviewed(true, Some(fail)),
            FlowAction::SpawnFix { ref reason, .. } if reason == "verify failed"
        ));
        // Verify PASS at head -> merge grant pinned to that head.
        let pass = StageVerdict {
            sha: sha.clone(),
            pass: true,
        };
        let FlowAction::Merge { grant, .. } = decide_reviewed(true, Some(pass)) else {
            return Err(anyhow::anyhow!("expected merge after review + verify PASS"));
        };
        assert_eq!(grant.head().to_string(), sha);
        Ok(())
    }

    /// End fake lane `name` successfully with `output`.
    fn finish(lanes: &FakeLaneRunner, name: &str, output: &str) -> Result<()> {
        lanes.finish_lane(name, 0, output)
    }

    fn acted(reports: &[crate::drive::DriveReport], needle: &str) -> bool {
        reports
            .first()
            .is_some_and(|r| r.actions.iter().any(|a| a.contains(needle)))
    }

    /// Design lane runs first; its notes are posted on the issue and handed to the impl lane.
    /// The open stage approval ask `stage` opened for `issue`.
    pub(crate) fn stage_ask(svc: &DroverService, issue: u64, stage: &str) -> Result<crate::model::AskRecord> {
        svc.list_asks(Some("demo"), true)?
            .into_iter()
            .find(|a| a.issue == Some(issue) && a.kind == stage)
            .ok_or_else(|| anyhow::anyhow!("no open {stage} ask for #{issue}"))
    }

    /// Answer `issue`'s open `stage` approval ask with `answer`, then run one drive tick.
    pub(crate) fn answer_stage(
        svc: &DroverService,
        issue: u64,
        stage: &str,
        answer: &str,
    ) -> Result<Vec<crate::drive::DriveReport>> {
        svc.answer_ask(&stage_ask(svc, issue, stage)?.id, answer, "owner")?;
        svc.drive_now(Some("demo"), "test")
    }

    fn run_design_then_impl(svc: &DroverService, host: &FakeHost, lanes: &FakeLaneRunner, issue: u64) -> Result<()> {
        svc.queue_add("demo", issue, "test")?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned design lane"));

        lanes.finish_lane("drv-demo-1-design", 0, "Plan: add gadget module.")?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "harvested design stage"));
        assert!(acted(&reports, "design stage awaits owner approval"), "{reports:?}");
        assert!(!acted(&reports, "spawned impl lane"));
        let reports = answer_stage(svc, issue, "design", "Approve and continue")?;
        assert!(acted(&reports, "spawned impl lane"), "{reports:?}");
        let impl_prompt = lanes.with_state(|s| {
            s.spawned
                .iter()
                .find(|l| l.role == "impl")
                .map_or_default(|l| l.prompt.clone())
        })?;
        assert!(impl_prompt.contains("design stage notes"));
        assert!(impl_prompt.contains("Plan: add gadget module."));
        let comments = host.with_state(|s| s.comments.clone())?;
        assert!(comments
            .iter()
            .any(|(n, c)| *n == issue && c.contains("Plan: add gadget module.")));
        Ok(())
    }

    #[test]
    fn staged_lifecycle_design_impl_review_verify_merge() -> Result<()> {
        let (svc, fake_host, fake_lanes) = demo_service(RepoConfig {
            roles: strings(&["impl", "rev", "design", "architect", "verify"]),
            ..RepoConfig::default()
        })?;
        // Labelled `design` only: architect is enabled but not selected.
        let issue = fake_host.create_issue("Add gadget", "AC: gadget works", &strings(&["design"]))?;
        run_design_then_impl(&svc, &fake_host, &fake_lanes, issue.number)?;

        // PR + checks + review PASS -> verify lane instead of merge.
        let pr = fake_host.create_pr("Add gadget", "Fixes #1", "drover/issue-1", "staging")?;
        fake_lanes.finish_lane("drv-demo-1-impl", 0, "done")?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
        fake_lanes.finish_lane("drv-demo-1-review", 0, "VERDICT: PASS")?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "spawned verify lane"));
        assert!(fake_host.with_state(|s| s.merged_prs.is_empty())?);

        // Verify PASS -> two-stage drover-laws grant -> merge at the reviewed head.
        fake_lanes.finish_lane("drv-demo-1-verify", 0, "All AC met.\nVERDICT: PASS")?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "harvested verify verdict PASS"));
        assert!(acted(&reports, "merged PR"));
        let merged = fake_host.with_state(|s| s.merged_prs.clone())?;
        assert_eq!(merged.first().map(|m| m.0), Some(pr.number));
        assert_eq!(merged.first().map(|m| m.1.as_str()), Some(pr.head_sha.as_str()));
        Ok(())
    }

    fn design_repo() -> RepoConfig {
        RepoConfig {
            roles: strings(&["impl", "rev", "design"]),
            ..RepoConfig::default()
        }
    }

    #[test]
    fn a_design_lane_with_unreadable_or_empty_output_is_respawned_not_marked_done() -> Result<()> {
        let (svc, host, lanes) = demo_service(design_repo())?;
        let issue = host.create_issue("Add gadget", "AC: gadget works", &strings(&["design"]))?;
        svc.queue_add("demo", issue.number, "test")?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned design lane"));

        // The lane ended but shed can't read its output.
        lanes.finish_lane("drv-demo-1-design", 0, "Plan: add gadget module.")?;
        lanes.with_state(|s| s.fail_read = true)?;
        // The same tick respawns the stage instead of starting impl without its notes.
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "design stage left undone (lane output unreadable"));
        assert!(acted(&reports, "spawned design lane"), "{reports:?}");
        assert!(!acted(&reports, "spawned impl lane"));
        let entry = |n: u64| -> Result<Option<crate::model::QueueEntry>> {
            Ok(svc.queue_list(Some("demo"), true)?.into_iter().find(|e| e.issue == n))
        };
        let e = entry(1)?.ok_or_else(|| anyhow::anyhow!("#1 not queued"))?;
        assert!(e.workflow.done.is_empty(), "{:?}", e.workflow.done);
        lanes.with_state(|s| s.fail_read = false)?;

        // This time the lane ends with no output at all.
        lanes.finish_lane("drv-demo-1-design", 0, "  \n")?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "design stage left undone (no notes emitted)"));
        assert!(acted(&reports, "spawned design lane"), "{reports:?}");
        assert!(!acted(&reports, "spawned impl lane"));
        assert!(entry(1)?.is_some_and(|e| e.workflow.done.is_empty()));

        // A lane with notes finally completes the stage and, once approved, hands them to impl.
        lanes.finish_lane("drv-demo-1-design", 0, "Plan: add gadget module.")?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "harvested design stage"));
        assert!(acted(
            &answer_stage(&svc, 1, "design", "Approve and continue")?,
            "spawned impl lane"
        ));
        Ok(())
    }

    #[test]
    fn a_failed_issue_lookup_waits_instead_of_skipping_the_design_stage() -> Result<()> {
        let (svc, host, lanes) = demo_service(design_repo())?;
        let issue = host.create_issue("Add gadget", "AC: gadget works", &strings(&["design"]))?;
        svc.queue_add("demo", issue.number, "test")?;
        host.with_state(|s| s.fail_get_issue.insert(issue.number))?;
        for _ in 0..2 {
            let reports = svc.drive_now(Some("demo"), "test")?;
            assert!(acted(&reports, "issue lookup failed, waiting for the next tick"));
            assert!(!acted(&reports, "spawned"), "{reports:?}");
        }
        assert!(lanes.with_state(|s| s.spawned.is_empty())?);

        host.with_state(|s| s.fail_get_issue.clear())?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned design lane"));
        Ok(())
    }

    #[test]
    fn rethink_files_nothing_without_the_architect_role() -> Result<()> {
        // Default roles (`impl`, `rev`): the architect stage never runs, so a rethink issue would close its
        // children on a design nobody wrote.
        let (svc, host, lanes) = demo_service(RepoConfig::default())?;
        seed_rethink(&host, &lanes)?;
        let report = svc.run_rethink("demo", "test")?;
        assert!(report.filed.is_empty() && report.blocked.is_empty(), "{report:?}");
        assert!(report.skipped.is_some());
        let job = svc
            .run_due_jobs(false, Some("demo"), "test")?
            .into_iter()
            .find(|r| r.job == "rethink")
            .ok_or_else(|| anyhow::anyhow!("no rethink run"))?;
        assert_eq!(job.status, "pass", "a skip is not an error to retry: {}", job.detail);
        assert!(job.detail.contains("architect"), "{}", job.detail);
        assert_eq!(issue_by_title(&host, "rethink: ")?.len(), 0);
        let queue = svc.queue_list(Some("demo"), true)?;
        assert!(queue.iter().all(|e| e.blocked_by.is_empty()), "no child is blocked");
        Ok(())
    }

    #[test]
    fn rethink_keeps_children_a_long_architect_note_lists_as_not_fixed_near_its_top() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        seed_rethink(&host, &lanes)?;
        let r = svc
            .run_rethink("demo", "test")?
            .filed
            .first()
            .map(|f| f.0)
            .ok_or_else(|| anyhow::anyhow!("nothing filed"))?;
        // The section sits far above the last 12,000 characters the notes keep.
        let filler = "Step: keep retries bounded by the round counter.\n".repeat(300);
        let notes = format!("## Not fixed\n- #2 a different cause\n\n## Plan\n{filler}");
        assert!(notes.len() > 12_000, "the notes are cut to 12,000 characters");
        rethink_through_architect(&svc, &lanes, r, &notes)?;

        let _ = pass_rethink_review(&svc, &host, &lanes, r, &format!("Fixes #{r}"))?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "merged PR"));
        assert!(acted(&reports, "demo#1: closed as superseded"));
        assert!(acted(&reports, "demo#2: unblocked"), "{reports:?}");
        assert_eq!(host.get_issue(2)?.state, "open");
        Ok(())
    }

    #[test]
    fn rethink_is_a_builtin_job_overridable_key_by_key() -> Result<()> {
        let raw = "[repo.a]\nprovider = \"anvil\"\nslug = \"a\"\n\n\
                   [repo.b]\nprovider = \"anvil\"\nslug = \"b\"\n[repo.b.job.rethink]\ninterval_secs = 3600\n\
                   [repo.b.job.hotspots]\nenabled = false\n\
                   [repo.b.job.shrink]\nenabled = false\n\
                   [repo.b.job.speed-build]\nenabled = false\n\
                   [repo.b.job.bug-tests]\nenabled = false\n\n\
                   [repo.c]\nprovider = \"anvil\"\nslug = \"c\"\n[repo.c.job.rethink]\nenabled = false\n";
        let cfg: Config = toml::from_str(raw)?;
        let jobs = crate::ops::list_jobs(&cfg, None)?;
        let lookup = |repo: &str, name: &str| {
            jobs.iter()
                .find(|j| j.repo == repo && j.job == name)
                .map(|j| (j.interval_secs, j.enabled, j.builtin, j.ratchet, j.kind.as_str()))
        };
        assert_eq!(lookup("a", "rethink"), Some((86_400, true, true, false, "rethink")));
        assert_eq!(lookup("b", "rethink"), Some((3600, true, true, false, "rethink")));
        assert_eq!(lookup("c", "rethink"), Some((86_400, false, true, false, "rethink")));
        assert_eq!(
            lookup("a", "hotspots"),
            Some((7 * 86_400, true, true, false, "hotspots"))
        );
        assert_eq!(
            lookup("b", "hotspots"),
            Some((7 * 86_400, false, true, false, "hotspots"))
        );
        assert_eq!(lookup("a", "setup"), Some((86_400, true, true, false, "setup")));
        assert_eq!(lookup("b", "setup"), Some((86_400, true, true, false, "setup")));
        for (repo, name, enabled) in [
            ("a", "shrink", true),
            ("b", "shrink", false),
            ("a", "speed-app", true),
            ("a", "speed-build", true),
            ("b", "speed-build", false),
            ("a", "bug-tests", true),
            ("b", "bug-tests", false),
            ("a", "invariants", true),
        ] {
            assert_eq!(lookup(repo, name), Some((7 * 86_400, enabled, true, true, "ratchet")));
        }
        assert_eq!(
            jobs.iter().filter(|j| j.repo == "b").count(),
            4 + crate::ratchet::job::BUILTIN_JOBS.len()
        );

        let mut off = BTreeMap::new();
        let _ = off.insert(
            "rethink".to_string(),
            crate::config::ScheduledJobConfig {
                enabled: false,
                ..crate::rethink::job_config(&RepoConfig::default())
            },
        );
        let (svc, _host, _lanes) = demo_service(RepoConfig {
            job: off,
            ..RepoConfig::default()
        })?;
        assert!(svc
            .run_due_jobs(false, Some("demo"), "test")?
            .iter()
            .all(|r| r.job != "rethink"));
        Ok(())
    }

    #[test]
    fn retired_prune_job_fails_config_validation_naming_shrink() -> Result<()> {
        let by_name: Config = toml::from_str(
            "[repo.a]\nprovider = \"anvil\"\nslug = \"a\"\n\
             [repo.a.job.prune]\ninterval_secs = 604800\n",
        )?;
        let err = by_name.validate().err().map_or_default(|e| format!("{e:#}"));
        assert!(err.contains("prune") && err.contains("shrink"), "{err}");

        let by_kind: Config = toml::from_str(
            "[repo.a]\nprovider = \"anvil\"\nslug = \"a\"\n\
             [repo.a.job.cleanup]\nkind = \"prune\"\n",
        )?;
        let err = by_kind.validate().err().map_or_default(|e| format!("{e:#}"));
        assert!(err.contains("prune") && err.contains("shrink"), "{err}");
        Ok(())
    }

    /// A repo with the `architect` role, which the `rethink` job needs.
    fn rethink_repo() -> RepoConfig {
        RepoConfig {
            roles: strings(&["impl", "rev", "architect"]),
            ..RepoConfig::default()
        }
    }

    /// Drive rethink issue `r` through its architect stage (lane output `notes`) until its impl lane is spawned.
    fn rethink_through_architect(svc: &DroverService, lanes: &FakeLaneRunner, r: u64, notes: &str) -> Result<()> {
        assert!(acted(
            &svc.drive_now(Some("demo"), "test")?,
            &format!("spawned architect lane drv-demo-{r}-architect")
        ));
        lanes.finish_lane(&format!("drv-demo-{r}-architect"), 0, notes)?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "harvested architect stage"));
        let reports = answer_stage(svc, r, "architect", "Approve and continue")?;
        if !acted(&reports, &format!("spawned impl lane drv-demo-{r}-impl")) {
            assert!(acted(
                &svc.drive_now(Some("demo"), "test")?,
                &format!("spawned impl lane drv-demo-{r}-impl")
            ));
        }
        Ok(())
    }

    /// Bugs #1-#3 and #5 plus one digest line in `core::drive`; #3 has a live lane, #4 an open PR, #5 is closed.
    fn seed_rethink(host: &FakeHost, lanes: &FakeLaneRunner) -> Result<()> {
        let bug = strings(&["bug"]);
        for n in 1..=5 {
            let i = host.create_issue(&format!("bug {n}"), "panics in `crates/core/src/drive.rs:10`", &bug)?;
            assert_eq!(i.number, n);
        }
        let old = host.create_issue("old bug", "crates/core/src/drive.rs", &bug)?;
        host.with_state(|s| {
            if let Some(i) = s.issues.get_mut(&old.number) {
                i.created_at -= 20 * 86_400;
            }
            if let Some(i) = s.issues.get_mut(&5) {
                i.state = "closed".into();
            }
        })?;
        let _ = host.create_issue(
            "follow-ups: demo",
            "- [ ] drive retries forever at crates/core/src/drive.rs:300\n- [ ] db unrelated crates/core/src/db.rs:1\n",
            &[],
        )?;
        let _ = lanes.spawn_lane(&crate::shed::SpawnSpec {
            name: "drv-demo-3-impl".into(),
            repo: "demo".into(),
            issue: 3,
            role: "impl".into(),
            cwd: PathBuf::from("/tmp"),
            agent: "claude".into(),
            model: None,
            effort: None,
            account: None,
            prompt: String::new(),
            env: BTreeMap::new(),
            mcp_servers: Vec::new(),
        })?;
        let _ = host.create_pr("bug 4", "Fixes #4", "drover/issue-4", "staging")?;
        Ok(())
    }

    /// Open rethink issue `r`'s PR with `body`, finish its impl lane, and pass checks and review: the next drive merges.
    fn pass_rethink_review(
        svc: &DroverService,
        host: &FakeHost,
        lanes: &FakeLaneRunner,
        r: u64,
        body: &str,
    ) -> Result<crate::model::HostPr> {
        let pr = host.create_pr("rethink", body, &format!("drover/issue-{r}"), "staging")?;
        lanes.finish_lane(&format!("drv-demo-{r}-impl"), 0, "done")?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
        lanes.finish_lane(&format!("drv-demo-{r}-review"), 0, "VERDICT: PASS")?;
        Ok(pr)
    }

    fn issue_by_title(host: &FakeHost, prefix: &str) -> Result<Vec<crate::model::HostIssue>> {
        host.with_state(|s| {
            s.issues
                .values()
                .filter(|i| i.title.starts_with(prefix))
                .cloned()
                .collect()
        })
    }

    #[test]
    fn rethink_files_one_architect_issue_and_blocks_idle_children() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        seed_rethink(&host, &lanes)?;

        let reports = svc.run_due_jobs(false, Some("demo"), "test")?;
        assert!(reports.iter().any(|r| r.job == "rethink" && r.status == "pass"));
        let filed = issue_by_title(&host, "rethink: ")?;
        assert_eq!(filed.len(), 1);
        let rethink = filed.first().ok_or_else(|| anyhow::anyhow!("no rethink issue"))?;
        assert_eq!(rethink.title, "rethink: demo core::drive");
        assert_eq!(rethink.labels, strings(&["architect"]));
        for item in ["- #1 bug 1", "- #2 bug 2", "- #3 bug 3", "- #4 bug 4", "- #5 bug 5"] {
            assert!(rethink.body.contains(item), "missing {item}");
        }
        assert!(rethink
            .body
            .contains("- drive retries forever at crates/core/src/drive.rs:300 ([follow-ups]("));
        assert!(!rethink.body.contains("old bug") && !rethink.body.contains("db unrelated"));

        let queue = svc.queue_list(Some("demo"), true)?;
        let blocked_by = |n: u64| queue.iter().find(|e| e.issue == n).map(|e| e.blocked_by.clone());
        assert!(blocked_by(rethink.number).is_some(), "rethink issue is queued");
        assert_eq!(blocked_by(1), Some(vec![rethink.number]));
        assert_eq!(blocked_by(2), Some(vec![rethink.number]));
        assert_eq!(blocked_by(3), None, "live lane: left alone");
        assert_eq!(blocked_by(4), None, "open PR: left alone");
        assert_eq!(blocked_by(5), None, "closed: listed only");

        // Never a second while one is open, and its items never count again.
        let again = svc.run_rethink("demo", "test")?;
        assert_eq!(again.filed.len(), 0);
        assert_eq!(issue_by_title(&host, "rethink: ")?.len(), 1);
        Ok(())
    }

    #[test]
    fn rethink_files_nothing_when_the_lane_listing_fails() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        seed_rethink(&host, &lanes)?;
        lanes.with_state(|s| s.fail_list = true)?;
        assert!(svc.run_rethink("demo", "test").is_err());
        assert_eq!(issue_by_title(&host, "rethink: ")?.len(), 0);
        let queue = svc.queue_list(Some("demo"), true)?;
        assert!(queue.iter().all(|e| e.blocked_by.is_empty()), "no child is blocked");

        lanes.with_state(|s| s.fail_list = false)?;
        let filed = svc.run_rethink("demo", "test")?;
        assert_eq!(filed.filed.len(), 1, "the next run files it");
        Ok(())
    }

    #[test]
    fn rethink_merge_closes_blocked_children_ticks_lines_and_unblocks_not_fixed() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        seed_rethink(&host, &lanes)?;
        let filed = svc.run_rethink("demo", "test")?;
        let r = filed
            .filed
            .first()
            .map(|f| f.0)
            .ok_or_else(|| anyhow::anyhow!("nothing filed"))?;

        // Only the rethink issue runs: its children wait on it.
        rethink_through_architect(&svc, &lanes, r, "The invariant: retries are unbounded.")?;
        let pr = pass_rethink_review(
            &svc,
            &host,
            &lanes,
            r,
            &format!("Fixes #{r}\n\n## Not fixed\n- #2 a different cause"),
        )?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "merged PR"));
        assert!(acted(&reports, "demo#1: closed as superseded"));
        assert!(acted(&reports, "demo#2: unblocked"));

        let state = |n: u64| host.get_issue(n).map(|i| i.state);
        assert_eq!(state(1)?, "closed");
        assert_eq!(state(2)?, "open");
        assert_eq!(state(3)?, "open", "a child with a live lane is never closed");
        assert_eq!(state(4)?, "open", "a child with an open PR is never closed");
        let comments = host.with_state(|s| s.comments.clone())?;
        let on_one: Vec<&String> = comments.iter().filter(|(n, _)| *n == 1).map(|(_, c)| c).collect();
        assert_eq!(on_one.len(), 1);
        assert!(on_one.iter().all(|c| c.contains(&format!("PR #{}", pr.number))));

        let queue = svc.queue_list(Some("demo"), true)?;
        let entry = |n: u64| {
            queue
                .iter()
                .find(|e| e.issue == n)
                .map(|e| (e.stage, e.blocked_by.clone()))
        };
        assert_eq!(entry(1), Some((IssueStage::Closed, vec![])));
        assert_eq!(entry(2).map(|e| e.1), Some(vec![]));
        assert_ne!(entry(2).map(|e| e.0), Some(IssueStage::Closed));

        let digest = issue_by_title(&host, "follow-ups: ")?;
        let body = digest.first().map_or_default(|d| d.body.clone());
        assert!(body.contains(&format!(
            "- [x] drive retries forever at crates/core/src/drive.rs:300 (fixed in #{})",
            pr.number
        )));
        assert!(body.contains("- [ ] db unrelated crates/core/src/db.rs:1"));
        Ok(())
    }

    #[test]
    fn rethink_child_stays_blocked_and_open_when_the_host_lookup_fails_then_retries() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        seed_rethink(&host, &lanes)?;
        let filed = svc.run_rethink("demo", "test")?;
        let r = filed
            .filed
            .first()
            .map(|f| f.0)
            .ok_or_else(|| anyhow::anyhow!("nothing filed"))?;
        rethink_through_architect(&svc, &lanes, r, "The invariant: retries are unbounded.")?;
        let _ = pass_rethink_review(&svc, &host, &lanes, r, &format!("Fixes #{r}"))?;

        // The host can't fetch #1 when the rethink PR merges.
        host.with_state(|s| s.fail_get_issue.insert(1))?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "merged PR"));
        assert!(acted(&reports, "demo#2: closed as superseded"), "other children go on");
        assert!(acted(
            &reports,
            "rethink follow-through failed, retrying next tick: demo#1"
        ));

        let entry = |n: u64| -> Result<Option<crate::model::QueueEntry>> {
            Ok(svc.queue_list(Some("demo"), true)?.into_iter().find(|e| e.issue == n))
        };
        let one = entry(1)?.ok_or_else(|| anyhow::anyhow!("#1 not queued"))?;
        assert_ne!(
            one.stage,
            IssueStage::Closed,
            "never closed in the queue while open on the host"
        );
        assert_eq!(one.blocked_by, vec![r], "keeps its blocker for the retry");
        assert_eq!(
            entry(r)?.and_then(|e| e.waiting).as_deref(),
            Some("rethink follow-through pending")
        );

        // Still failing: #1 stays blocked on the merged rethink instead of running as a normal bug.
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(!acted(&reports, "spawned impl lane drv-demo-1-impl"));
        assert!(acted(&reports, "retrying next tick: demo#1"));

        // The host recovers: the retry closes #1 and clears the pending mark.
        host.with_state(|s| s.fail_get_issue.clear())?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "demo#1: closed as superseded"));
        assert_eq!(host.get_issue(1)?.state, "closed");
        assert_eq!(
            entry(1)?.map(|e| (e.stage, e.blocked_by)),
            Some((IssueStage::Closed, vec![]))
        );
        assert_eq!(entry(r)?.and_then(|e| e.waiting), None);
        let comments = host.with_state(|s| s.comments.iter().filter(|(n, _)| *n == 1).count())?;
        assert_eq!(comments, 1);
        Ok(())
    }

    #[test]
    fn rethink_resumes_a_filing_cut_off_after_the_issue_was_created() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        seed_rethink(&host, &lanes)?;
        // A run created the issue and marked it drover's own, then failed before queueing it or blocking anything.
        let cut = host.create_issue(
            "rethink: demo core::drive",
            "## Items\n- #1 bug 1\n- #2 bug 2\n- #3 bug 3\n- #4 bug 4\n- #5 bug 5\n",
            &strings(&["architect"]),
        )?;
        svc.append_event(
            "demo",
            Some(cut.number),
            "rethink-created",
            "test",
            &serde_json::json!({}),
        )?;

        let report = svc.run_rethink("demo", "test")?;
        assert_eq!(report.filed.len(), 0, "never a second issue for the same items");
        assert_eq!(report.resumed, vec![cut.number]);
        assert_eq!(report.blocked, vec![(1, cut.number), (2, cut.number)]);
        let queue = svc.queue_list(Some("demo"), true)?;
        let blocked_by = |n: u64| queue.iter().find(|e| e.issue == n).map(|e| e.blocked_by.clone());
        assert!(blocked_by(cut.number).is_some(), "the cut-off issue is queued");
        assert_eq!(blocked_by(1), Some(vec![cut.number]));
        assert_eq!(blocked_by(2), Some(vec![cut.number]));
        assert_eq!(blocked_by(3), None, "live lane: left alone");

        // Settled once: the next run neither resumes it again nor stacks blockers.
        let again = svc.run_rethink("demo", "test")?;
        assert!(again.resumed.is_empty() && again.blocked.is_empty() && again.filed.is_empty());
        Ok(())
    }

    #[test]
    fn rethink_resumes_a_filing_whose_created_mark_was_lost() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        seed_rethink(&host, &lanes)?;
        // A run wrote its filing intent and created the issue, then failed to write `rethink-created`.
        svc.append_event(
            "demo",
            None,
            "rethink-filing",
            "test",
            &serde_json::json!({"subsystem": "core::drive", "title": "rethink: demo core::drive"}),
        )?;
        let cut = host.create_issue(
            "rethink: demo core::drive",
            "## Items\n- #1 bug 1\n- #2 bug 2\n- #3 bug 3\n- #4 bug 4\n- #5 bug 5\n",
            &strings(&["architect"]),
        )?;

        let report = svc.run_rethink("demo", "test")?;
        assert_eq!(report.filed.len(), 0, "never a second issue for the same items");
        assert_eq!(report.resumed, vec![cut.number]);
        assert_eq!(report.blocked, vec![(1, cut.number), (2, cut.number)]);

        let again = svc.run_rethink("demo", "test")?;
        assert!(again.resumed.is_empty() && again.blocked.is_empty() && again.filed.is_empty());
        Ok(())
    }

    #[test]
    fn a_settled_filing_intent_never_claims_a_later_human_issue_of_its_title() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        seed_rethink(&host, &lanes)?;
        let filed = svc.run_rethink("demo", "test")?;
        let (r, _) = filed
            .filed
            .first()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("not filed"))?;
        host.with_state(|s| {
            if let Some(i) = s.issues.get_mut(&r) {
                i.state = "closed".into();
            }
        })?;
        let human = host.create_issue(
            "rethink: demo core::drive",
            "## Items\n- #1 bug 1\n",
            &strings(&["architect"]),
        )?;

        let report = svc.run_rethink("demo", "test")?;
        assert!(report.resumed.is_empty(), "{report:?}");
        let queue = svc.queue_list(Some("demo"), true)?;
        assert!(queue.iter().all(|e| e.issue != human.number), "not queued");
        Ok(())
    }

    #[test]
    fn rethink_never_resumes_an_issue_drover_did_not_file() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        seed_rethink(&host, &lanes)?;
        // Written by a person (or filed before a state reset): no `rethink-created` mark.
        let human = host.create_issue(
            "rethink: demo core::drive",
            "## Items\n- #1 bug 1\n- #2 bug 2\n",
            &strings(&["architect"]),
        )?;

        let report = svc.run_rethink("demo", "test")?;
        assert!(report.resumed.is_empty() && report.blocked.is_empty(), "{report:?}");
        let queue = svc.queue_list(Some("demo"), true)?;
        assert!(queue.iter().all(|e| e.issue != human.number), "not queued");
        assert!(queue.iter().all(|e| e.blocked_by.is_empty()), "no child blocked");
        Ok(())
    }

    #[test]
    fn rethink_files_the_other_subsystems_when_one_filing_fails_and_retries_it() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        seed_rethink(&host, &lanes)?;
        let bug = strings(&["bug"]);
        for n in 0..3 {
            let _ = host.create_issue(&format!("db bug {n}"), "crates/core/src/db.rs:9", &bug)?;
        }
        host.with_state(|s| s.fail_create_issue.insert("rethink: demo core::db".into()))?;

        let reports = svc.run_due_jobs(false, Some("demo"), "test")?;
        let job = reports
            .iter()
            .find(|r| r.job == "rethink")
            .ok_or_else(|| anyhow::anyhow!("no rethink run"))?;
        assert_eq!(job.status, "error");
        assert!(
            job.detail.contains("filed #") && job.detail.contains("core::drive"),
            "{}",
            job.detail
        );
        assert!(job.detail.contains("failed: core::db"), "{}", job.detail);
        assert_eq!(
            issue_by_title(&host, "rethink: ")?.len(),
            1,
            "core::drive was still filed"
        );

        // The errored run does not count as done: the next tick retries and files the failed subsystem.
        host.with_state(|s| s.fail_create_issue.clear())?;
        let reports = svc.run_due_jobs(false, Some("demo"), "test")?;
        let job = reports
            .iter()
            .find(|r| r.job == "rethink")
            .ok_or_else(|| anyhow::anyhow!("not retried"))?;
        assert_eq!(job.status, "pass", "{}", job.detail);
        assert_eq!(issue_by_title(&host, "rethink: ")?.len(), 2);
        // A completed run is the last one for a day.
        assert!(svc
            .run_due_jobs(false, Some("demo"), "test")?
            .iter()
            .all(|r| r.job != "rethink"));
        Ok(())
    }

    #[test]
    fn a_job_run_far_back_in_the_event_log_still_counts() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        seed_rethink(&host, &lanes)?;
        assert!(svc
            .run_due_jobs(false, Some("demo"), "test")?
            .iter()
            .any(|r| r.job == "rethink"));
        // Far more events than any recent-events window since the run.
        for n in 0..600 {
            svc.append_event("demo", Some(n), "noise", "test", &serde_json::json!({}))?;
        }
        assert!(svc
            .run_due_jobs(false, Some("demo"), "test")?
            .iter()
            .all(|r| r.job != "rethink"));
        Ok(())
    }

    /// Seed, file the rethink issue and open its PR (body `pr_body`, `{r}` = rethink number). Returns `(r, pr)`.
    fn rethink_with_pr(
        host: &FakeHost,
        lanes: &FakeLaneRunner,
        svc: &DroverService,
        pr_body: &str,
    ) -> Result<(u64, u64)> {
        seed_rethink(host, lanes)?;
        let r = svc
            .run_rethink("demo", "test")?
            .filed
            .first()
            .map(|f| f.0)
            .ok_or_else(|| anyhow::anyhow!("nothing filed"))?;
        let pr = host.create_pr(
            "rethink",
            &pr_body.replace("{r}", &r.to_string()),
            &format!("drover/issue-{r}"),
            "staging",
        )?;
        Ok((r, pr.number))
    }

    fn follow_through(
        svc: &DroverService,
        host: &FakeHost,
        r: u64,
        pr: u64,
    ) -> Result<crate::rethink::MergeFollowThrough> {
        svc.with_store_ro(|s| crate::rethink::on_merged("demo", s, host, r, pr, &[], "test"))?
    }

    #[test]
    fn rethink_merge_closes_nothing_when_the_pr_lookup_fails() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        let (r, pr) = rethink_with_pr(
            &host,
            &lanes,
            &svc,
            "Fixes #{r}\n\n## Not fixed\n- #2 a different cause",
        )?;

        // Without the PR body the `## Not fixed` list is unknown: closing would wrongly close #2.
        host.with_state(|s| s.fail_get_pr.insert(pr))?;
        assert!(follow_through(&svc, &host, r, pr).is_err());
        assert_eq!(host.get_issue(1)?.state, "open");
        assert_eq!(host.get_issue(2)?.state, "open");
        let queue = svc.queue_list(Some("demo"), true)?;
        assert!(queue
            .iter()
            .filter(|e| e.issue == 1 || e.issue == 2)
            .all(|e| e.blocked_by == vec![r]));

        host.with_state(|s| s.fail_get_pr.clear())?;
        let done = follow_through(&svc, &host, r, pr)?;
        assert!(done.failures.is_empty(), "{:?}", done.failures);
        assert_eq!(host.get_issue(1)?.state, "closed");
        assert_eq!(host.get_issue(2)?.state, "open", "not fixed: unblocked, never closed");
        Ok(())
    }

    #[test]
    fn rethink_retried_close_posts_one_comment_and_ticks_every_digest() -> Result<()> {
        let (svc, host, lanes) = demo_service(rethink_repo())?;
        let (r, pr) = rethink_with_pr(&host, &lanes, &svc, "Fixes #{r}")?;
        let line = "drive retries forever at crates/core/src/drive.rs:300";
        let second = host.create_issue("follow-ups: demo", &format!("- [ ] {line}\n"), &[])?;

        host.with_state(|s| s.fail_close_issue.insert(1))?;
        let first = follow_through(&svc, &host, r, pr)?;
        assert!(
            first.failures.iter().any(|f| f.starts_with("demo#1:")),
            "{:?}",
            first.failures
        );
        let ticked = first
            .actions
            .iter()
            .filter(|a| a.contains("ticked 1 follow-up line(s)"))
            .count();
        assert_eq!(ticked, 2, "both open digests ticked: {:?}", first.actions);
        assert!(host
            .get_issue(second.number)?
            .body
            .contains(&format!("- [x] {line} (fixed in #{pr})")));

        host.with_state(|s| s.fail_close_issue.clear())?;
        let retry = follow_through(&svc, &host, r, pr)?;
        assert!(retry.failures.is_empty(), "{:?}", retry.failures);
        assert_eq!(host.get_issue(1)?.state, "closed");
        let comments = host.with_state(|s| s.comments.iter().filter(|(n, _)| *n == 1).count())?;
        assert_eq!(comments, 1, "the retry never repeats the comment");
        assert!(
            !retry.actions.iter().any(|a| a.contains("not found")),
            "lines this PR ticked are not missing: {:?}",
            retry.actions
        );

        // A listed line gone from every digest is reported, not silently skipped.
        host.with_state(|s| {
            for i in s.issues.values_mut().filter(|i| i.title == "follow-ups: demo") {
                i.body = String::new();
            }
        })?;
        let gone = follow_through(&svc, &host, r, pr)?;
        assert!(gone
            .actions
            .iter()
            .any(|a| a.contains("1 listed follow-up line(s) not found")));
        Ok(())
    }

    #[test]
    fn followup_line_that_leaves_the_digest_and_returns_counts_as_new() -> Result<()> {
        let store = Store::open_memory()?;
        let lines = strings(&["a", "b"]);
        assert_eq!(store.followup_first_seen("demo", &lines, 100)?, vec![100, 100]);
        // `a` is ticked (gone from the unticked list); `b` stays.
        assert_eq!(store.followup_first_seen("demo", &strings(&["b"]), 200)?, vec![100]);
        assert_eq!(store.followup_first_seen("demo", &lines, 300)?, vec![300, 100]);
        Ok(())
    }

    #[test]
    fn workflow_column_is_added_to_existing_queue_db() -> Result<()> {
        let path = std::env::temp_dir().join(format!("drover-migrate-test-{}.db", std::process::id()));
        drop(std::fs::remove_file(&path));
        {
            let conn = rusqlite::Connection::open(&path)?;
            conn.execute_batch(
                "CREATE TABLE queue_items (
                    repo TEXT NOT NULL, issue INTEGER NOT NULL, position INTEGER NOT NULL,
                    stage TEXT NOT NULL DEFAULT 'queued', round INTEGER NOT NULL DEFAULT 0,
                    blocked_by TEXT NOT NULL DEFAULT '[]', lane TEXT, pr_number INTEGER, pr_url TEXT,
                    issue_url TEXT, title TEXT, head_sha TEXT, failed_heads TEXT NOT NULL DEFAULT '[]',
                    last_verdict TEXT, waiting TEXT, updated_at INTEGER NOT NULL,
                    PRIMARY KEY (repo, issue)
                );
                INSERT INTO queue_items (repo, issue, position, updated_at) VALUES ('demo', 3, 1, 0);",
            )?;
        }
        let store = Store::open(&path)?;
        let mut entry = store
            .queue_get("demo", 3)?
            .ok_or_else(|| anyhow::anyhow!("old row missing"))?;
        assert_eq!(entry.workflow, WorkflowState::default());
        entry.workflow.done.push("design".into());
        store.queue_upsert(&entry)?;
        assert_eq!(
            store.queue_get("demo", 3)?.map(|e| e.workflow.done),
            Some(strings(&["design"]))
        );
        drop(store);
        drop(std::fs::remove_file(&path));
        Ok(())
    }

    /// `demo` with alerts on (`[push] subject`), one device subscribed, and pushes recorded inline.
    fn push_service(
        lanes: Arc<FakeLaneRunner>,
        subject: Option<&str>,
    ) -> Result<(DroverService, Arc<crate::push::tests::FakeTransport>)> {
        push_service_on(Store::open_memory()?, lanes, subject)
    }

    fn push_service_on(
        store: Store,
        lanes: Arc<dyn LaneRunner>,
        subject: Option<&str>,
    ) -> Result<(DroverService, Arc<crate::push::tests::FakeTransport>)> {
        let (svc, fake, _) = push_fixture(store, lanes, subject, RepoConfig::default())?;
        Ok((svc, fake))
    }

    /// [`push_service_on`] with `repo` settings for `demo`, also returning its host.
    fn push_fixture(
        store: Store,
        lanes: Arc<dyn LaneRunner>,
        subject: Option<&str>,
        repo: RepoConfig,
    ) -> Result<(DroverService, Arc<crate::push::tests::FakeTransport>, FakeHost)> {
        let (svc, host, _) = demo_service(repo)?;
        let returned = host.clone();
        let mut cfg = svc.config_snapshot()?;
        cfg.push.subject = subject.map(ToString::to_string);
        let fake = Arc::new(crate::push::tests::FakeTransport::default());
        let svc = DroverService::with_components(
            cfg,
            store,
            lanes,
            Arc::new(DummyWorktree { checks_ok: true }),
            Arc::new(move |_| Ok(Box::new(host.clone()))),
        )
        .with_inline_push(fake.clone());
        svc.push_subscribe(&device("https://push.example/a")?, "test")?;
        Ok((svc, fake, returned))
    }

    fn device(endpoint: &str) -> Result<crate::push::PushSubscription> {
        let ua = crate::push::key_from_b64(crate::push::tests::UA_PRIVATE)?;
        Ok(crate::push::tests::ua_subscription(&ua, endpoint))
    }

    /// The decrypted titles of every push sent so far.
    fn pushed_titles(fake: &crate::push::tests::FakeTransport) -> Result<Vec<String>> {
        let ua = crate::push::key_from_b64(crate::push::tests::UA_PRIVATE)?;
        let auth = crate::push::b64url_decode(crate::push::tests::AUTH)?;
        let calls = fake.calls.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
        calls
            .iter()
            .map(|(_, _, body)| {
                let plain = crate::push::tests::decrypt(body, &ua, &auth)?;
                let msg: crate::push::PushMessage = serde_json::from_slice(&plain)?;
                Ok(msg.title)
            })
            .collect()
    }

    #[test]
    fn push_subscriptions_are_validated_replaced_and_removed() -> Result<()> {
        let (svc, fake) = push_service(Arc::new(FakeLaneRunner::new()), None)?;
        assert!(svc.push_subscribe(&device("http://push.example/a")?, "test").is_err());
        svc.push_subscribe(&device("https://push.example/a")?, "test")?;
        assert_eq!(svc.push_subscriptions()?.len(), 1, "same endpoint replaces");
        let key = svc.push_vapid_public_key()?;
        assert_eq!(svc.push_vapid_public_key()?, key, "VAPID key is made once, then reused");
        assert_eq!(crate::push::b64url_decode(&key)?.len(), 65);

        // No `[push] subject`: the device is kept but nothing is sent.
        assert!(!svc.push_enabled()?);
        let _ = svc.create_ask("demo", Some(3), "owner", "Ship it?", &[], "test")?;
        assert_eq!(pushed_titles(&fake)?, Vec::<String>::new());

        assert!(svc.push_unsubscribe("https://push.example/a", "test")?);
        assert!(!svc.push_unsubscribe("https://push.example/a", "test")?);
        assert_eq!(svc.push_subscriptions()?, vec![]);
        Ok(())
    }

    #[test]
    fn push_fires_on_ask_open_and_prunes_gone_devices() -> Result<()> {
        let (svc, fake) = push_service(Arc::new(FakeLaneRunner::new()), Some("mailto:owner@example.com"))?;
        svc.push_subscribe(&device("https://push.example/gone")?, "test")?;
        fake.status
            .lock()
            .map_err(|_| anyhow::anyhow!("poisoned"))?
            .insert("https://push.example/gone".into(), 410);
        assert!(svc.push_enabled()?);

        let _ = svc.create_ask("demo", Some(3), "owner", "Ship it?", &[], "test")?;
        assert_eq!(pushed_titles(&fake)?, vec!["demo#3 needs you", "demo#3 needs you"]);
        let left: Vec<String> = svc.push_subscriptions()?.into_iter().map(|s| s.endpoint).collect();
        assert_eq!(left, vec!["https://push.example/a"], "410 endpoint pruned");
        let logged = svc.recent_events(Some("demo"), 5)?;
        assert!(logged.iter().any(|e| e.kind == "push-sent"));
        Ok(())
    }

    /// Gives `demo` one rate-limited impl lane.
    fn add_rate_limited_lane(lanes: &FakeLaneRunner) -> Result<()> {
        lanes.with_state(|s| {
            s.lanes.insert(
                "drv-demo-9-impl".into(),
                crate::model::LaneInfo {
                    name: "drv-demo-9-impl".into(),
                    repo: Some("demo".into()),
                    issue: Some(9),
                    role: Some("impl".into()),
                    state: "rate-limited".into(),
                    cwd: "/tmp".into(),
                    exit: None,
                    acp: None,
                    account: None,
                    ..crate::model::LaneInfo::default()
                },
            );
        })
    }

    #[test]
    fn push_fires_once_when_a_lane_becomes_rate_limited() -> Result<()> {
        let lanes = Arc::new(FakeLaneRunner::new());
        let (svc, fake) = push_service(lanes.clone(), Some("mailto:owner@example.com"))?;
        svc.drive_now(Some("demo"), "test")?;
        assert_eq!(pushed_titles(&fake)?, Vec::<String>::new());
        add_rate_limited_lane(&lanes)?;
        svc.drive_now(Some("demo"), "test")?;
        svc.drive_now(Some("demo"), "test")?;
        assert_eq!(pushed_titles(&fake)?, vec!["demo is rate-limited"]);
        Ok(())
    }

    #[test]
    fn push_subscribe_refuses_endpoints_on_the_daemons_own_network() -> Result<()> {
        let (svc, _fake) = push_service(Arc::new(FakeLaneRunner::new()), Some("mailto:owner@example.com"))?;
        for endpoint in [
            "https://127.0.0.1/x",
            "https://localhost:8080/x",
            "https://169.254.169.254/latest/meta-data/",
            "https://[::1]/x",
            "https://10.0.0.5/x",
            "https://2130706433/x",
            "https://user@push.example/x",
        ] {
            assert!(
                svc.push_subscribe(&device(endpoint)?, "test").is_err(),
                "{endpoint} accepted"
            );
        }
        assert_eq!(
            svc.push_subscriptions()?.len(),
            1,
            "only the public test device is stored"
        );
        Ok(())
    }

    #[test]
    fn escalation_push_is_not_repeated_after_a_restart() -> Result<()> {
        let path = std::env::temp_dir().join(format!("drover-push-esc-test-{}.db", std::process::id()));
        drop(std::fs::remove_file(&path));
        let report = crate::drive::DriveReport {
            repo: "demo".into(),
            recovery_active: true,
            effective_cap: 1,
            ..Default::default()
        };
        let (svc, fake) = push_service_on(
            Store::open(&path)?,
            Arc::new(FakeLaneRunner::new()),
            Some("mailto:owner@example.com"),
        )?;
        svc.push_escalation_alerts("demo", &report, Some(&[]));
        assert_eq!(pushed_titles(&fake)?, vec!["demo is in recovery mode"]);
        drop(svc);

        // Same database, fresh daemon, repo still in recovery: no second alert.
        let (svc, fake) = push_service_on(
            Store::open(&path)?,
            Arc::new(FakeLaneRunner::new()),
            Some("mailto:owner@example.com"),
        )?;
        svc.push_escalation_alerts("demo", &report, Some(&[]));
        assert_eq!(pushed_titles(&fake)?, Vec::<String>::new());
        drop(svc);
        drop(std::fs::remove_file(&path));
        Ok(())
    }

    #[test]
    fn push_fires_once_for_an_ask_the_drive_opens_and_not_again_for_api_asks() -> Result<()> {
        let lanes = Arc::new(FakeLaneRunner::new());
        let (svc, fake, host) = push_fixture(
            Store::open_memory()?,
            lanes.clone(),
            Some("mailto:owner@example.com"),
            RepoConfig {
                max_rounds: 1,
                ..RepoConfig::default()
            },
        )?;
        let issue = host.create_issue("Add widget", "Please add a widget", &[])?;

        // An impl lane that ends without a PR at the round cap makes the drive open an owner ask.
        svc.queue_add("demo", issue.number, "test")?;
        svc.drive_now(Some("demo"), "test")?;
        lanes.finish_lane("drv-demo-1-impl", 0, "done")?;
        svc.drive_now(Some("demo"), "test")?;
        assert_eq!(pushed_titles(&fake)?, vec!["demo#1 needs you"]);

        // An ask opened through the API is pushed by `create_ask` alone; later drives don't push it again.
        let _ = svc.create_ask("demo", Some(2), "owner", "Ship it?", &[], "test")?;
        svc.drive_now(Some("demo"), "test")?;
        assert_eq!(pushed_titles(&fake)?, vec!["demo#1 needs you", "demo#2 needs you"]);
        Ok(())
    }

    #[test]
    fn push_fires_on_recovery_entry_once() -> Result<()> {
        let (svc, fake) = push_service(Arc::new(FakeLaneRunner::new()), Some("mailto:owner@example.com"))?;
        let report = crate::drive::DriveReport {
            repo: "demo".into(),
            recovery_active: true,
            effective_cap: 1,
            ..Default::default()
        };
        svc.push_escalation_alerts("demo", &report, Some(&[]));
        svc.push_escalation_alerts("demo", &report, Some(&[]));
        assert_eq!(pushed_titles(&fake)?, vec!["demo is in recovery mode"]);
        Ok(())
    }

    /// Lanes whose listing can be made to fail, as when the shed socket hiccups.
    struct FlakyLanes {
        inner: FakeLaneRunner,
        fail: std::sync::atomic::AtomicBool,
    }

    impl LaneRunner for FlakyLanes {
        fn list_lanes(&self, repo: Option<&str>) -> Result<Vec<crate::model::LaneInfo>> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("shed unavailable");
            }
            self.inner.list_lanes(repo)
        }
        fn spawn_lane(&self, spec: &crate::shed::SpawnSpec) -> Result<crate::model::LaneInfo> {
            self.inner.spawn_lane(spec)
        }
        fn read_lane(&self, name: &str, lines: usize) -> Result<String> {
            self.inner.read_lane(name, lines)
        }
        fn close_lane(&self, name: &str) -> Result<()> {
            self.inner.close_lane(name)
        }
        fn stop_lane(&self, name: &str) -> Result<()> {
            self.inner.stop_lane(name)
        }
        fn kill_lane(&self, name: &str) -> Result<()> {
            self.inner.kill_lane(name)
        }
        fn send_lane(&self, name: &str, text: &str) -> Result<()> {
            self.inner.send_lane(name, text)
        }
    }

    #[test]
    fn a_failed_lane_listing_does_not_re_alert_an_ongoing_rate_limit() -> Result<()> {
        let lanes = Arc::new(FlakyLanes {
            inner: FakeLaneRunner::new(),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let (svc, fake) = push_service_on(Store::open_memory()?, lanes.clone(), Some("mailto:owner@example.com"))?;
        add_rate_limited_lane(&lanes.inner)?;
        svc.drive_now(Some("demo"), "test")?;
        lanes.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        svc.drive_now(Some("demo"), "test")?;
        lanes.fail.store(false, std::sync::atomic::Ordering::SeqCst);
        svc.drive_now(Some("demo"), "test")?;
        assert_eq!(pushed_titles(&fake)?, vec!["demo is rate-limited"]);
        Ok(())
    }

    /// Scripted `gh`: red `ci` push run on staging, red nightly on main, no releases yet; records every call.
    struct FakeGh {
        calls: std::sync::Mutex<Vec<Vec<String>>>,
        ci_run_id: std::sync::atomic::AtomicU64,
        /// The mirror doesn't have any commit yet (`gh api repos/../commits/<sha>` fails).
        commit_missing: std::sync::atomic::AtomicBool,
        /// `gh api repos/../commits/<sha>` fails for a reason other than a missing commit.
        commit_probe_fails: std::sync::atomic::AtomicBool,
        /// `gh api repos/../commits/<sha>` answers HTTP 404.
        commit_404: std::sync::atomic::AtomicBool,
        /// `gh api repos/o/r` answers HTTP 404 (wrong repo name or a token without access).
        repo_missing: std::sync::atomic::AtomicBool,
        /// `gh release edit --draft=false` fails.
        edit_fails: std::sync::atomic::AtomicBool,
        /// Assets uploaded per tag, as GitHub stores them: (name with spaces turned to dots, label).
        assets: std::sync::Mutex<BTreeMap<String, Vec<(String, String)>>>,
        /// Creating a release fails before making anything.
        create_fails: std::sync::atomic::AtomicBool,
        /// While a create fails, a maintainer drafts their own release for the same tag.
        maintainer_drafts_during_failed_create: std::sync::atomic::AtomicBool,
        /// `gh release upload` fails (the draft keeps `notes.txt` only).
        upload_fails: std::sync::atomic::AtomicBool,
        /// Staging also has a red `lint` push run.
        extra_red: std::sync::atomic::AtomicBool,
        /// Releases on GitHub: tag -> release id (each a draft holding `notes.txt`).
        releases: std::sync::Mutex<BTreeMap<String, String>>,
        /// Calls made through `gh_upload` (the long asset-transfer timeout).
        upload_calls: std::sync::Mutex<Vec<String>>,
        /// The mirror has no `nightly.yml` workflow.
        no_nightly_workflow: std::sync::atomic::AtomicBool,
    }

    impl FakeGh {
        fn new() -> Self {
            Self {
                calls: std::sync::Mutex::new(Vec::new()),
                ci_run_id: std::sync::atomic::AtomicU64::new(50),
                commit_missing: std::sync::atomic::AtomicBool::new(false),
                commit_probe_fails: std::sync::atomic::AtomicBool::new(false),
                commit_404: std::sync::atomic::AtomicBool::new(false),
                repo_missing: std::sync::atomic::AtomicBool::new(false),
                edit_fails: std::sync::atomic::AtomicBool::new(false),
                assets: std::sync::Mutex::new(BTreeMap::new()),
                create_fails: std::sync::atomic::AtomicBool::new(false),
                maintainer_drafts_during_failed_create: std::sync::atomic::AtomicBool::new(false),
                upload_fails: std::sync::atomic::AtomicBool::new(false),
                extra_red: std::sync::atomic::AtomicBool::new(false),
                releases: std::sync::Mutex::new(BTreeMap::new()),
                upload_calls: std::sync::Mutex::new(Vec::new()),
                no_nightly_workflow: std::sync::atomic::AtomicBool::new(false),
            }
        }

        /// `gh run list` for the branch and watch kind in `args`.
        fn run_list(&self, args: &[String]) -> String {
            let has = |a: &str| args.iter().any(|x| x == a);
            let id = self.ci_run_id.load(std::sync::atomic::Ordering::SeqCst);
            if has("--workflow") && has("main") {
                r#"[{"databaseId":70,"workflowName":"nightly","status":"completed","conclusion":"failure","headSha":"abc","url":"https://gh/run/70"}]"#.to_string()
            } else if has("--workflow") {
                "[]".to_string()
            } else if has("staging") {
                let lint = if self.extra_red.load(std::sync::atomic::Ordering::SeqCst) {
                    r#",{"databaseId":60,"workflowName":"lint","status":"completed","conclusion":"failure","headSha":"def","url":"https://gh/run/60"}"#
                } else {
                    ""
                };
                format!(
                    r#"[{{"databaseId":{id},"workflowName":"ci","status":"completed","conclusion":"failure","headSha":"def","url":"https://gh/run/{id}"}},
                       {{"databaseId":99,"workflowName":"ci","status":"in_progress","conclusion":"","headSha":"x","url":""}}{lint}]"#
                )
            } else {
                r#"[{"databaseId":40,"workflowName":"ci","status":"completed","conclusion":"success","headSha":"abc","url":""}]"#.to_string()
            }
        }

        /// `gh workflow list`.
        /// A maintainer's hand-made draft release for `tag`.
        fn add_release(&self, tag: &str, id: &str) -> Result<()> {
            self.releases
                .lock()
                .map_err(|_| anyhow::anyhow!("poisoned"))?
                .insert(tag.into(), id.into());
            Ok(())
        }

        fn release_list(&self) -> Result<String> {
            let r = self.releases.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
            let tags: Vec<serde_json::Value> = r.keys().map(|t| serde_json::json!({ "tagName": t })).collect();
            Ok(serde_json::Value::Array(tags).to_string())
        }

        fn release_view(&self, tag: &str) -> Result<String> {
            let r = self.releases.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
            let id = r.get(tag).ok_or_else(|| anyhow::anyhow!("release not found"))?;
            let stored = self.assets.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
            let mut assets = vec![serde_json::json!({ "name": "notes.txt" })];
            for (name, label) in stored.get(tag).into_iter().flatten() {
                assets.push(serde_json::json!({ "name": name, "label": label }));
            }
            Ok(serde_json::json!({
                "id": id,
                "assets": assets,
                "isDraft": true,
                "url": format!("https://github.com/o/r/releases/tag/{tag}"),
            })
            .to_string())
        }

        /// `gh release upload <tag> <path[#label]>... -R o/r`: GitHub stores each file with spaces turned to dots.
        fn release_upload(&self, args: &[String]) -> Result<String> {
            let tag = args.get(2).cloned().unwrap_or_default();
            let mut stored = self.assets.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
            for arg in args.iter().skip(3).take_while(|a| *a != "-R") {
                let (path, label) = arg.split_once('#').unwrap_or((arg.as_str(), ""));
                let file = Path::new(path)
                    .file_name()
                    .map(|n| n.to_string_lossy().replace(' ', "."));
                stored
                    .entry(tag.clone())
                    .or_default()
                    .push((file.unwrap_or_default(), label.to_string()));
            }
            Ok(String::new())
        }

        /// `gh api -X POST repos/o/r/releases -f tag_name=<tag> ...`: makes an empty draft and returns its id.
        fn release_create(&self, args: &[String]) -> Result<String> {
            use std::sync::atomic::Ordering::SeqCst;
            let tag = args
                .iter()
                .find_map(|a| a.strip_prefix("tag_name="))
                .ok_or_else(|| anyhow::anyhow!("no tag_name"))?;
            if self.create_fails.load(SeqCst) {
                if self.maintainer_drafts_during_failed_create.load(SeqCst) {
                    self.add_release(tag, &format!("RE_maintainer_{tag}"))?;
                }
                return Err(anyhow::anyhow!("HTTP 502"));
            }
            let id = format!("RE_drover_{tag}");
            self.add_release(tag, &id)?;
            Ok(format!(
                r#"{{"node_id":"{id}","id":1,"draft":true,"html_url":"https://github.com/o/r/releases/tag/untagged-1"}}"#
            ))
        }

        fn workflow_list(&self) -> String {
            if self.no_nightly_workflow.load(std::sync::atomic::Ordering::SeqCst) {
                r#"[{"name":"ci","path":".github/workflows/ci.yml"}]"#.into()
            } else {
                r#"[{"name":"ci","path":".github/workflows/ci.yml"},{"name":"nightly","path":".github/workflows/nightly.yml"}]"#.into()
            }
        }
    }

    impl crate::mirror_watch::GhRunner for FakeGh {
        fn gh(&self, args: &[String]) -> Result<String> {
            if let Ok(mut c) = self.calls.lock() {
                c.push(args.to_vec());
            }
            let joined = args.join(" ");
            if joined.starts_with("run list") {
                return Ok(self.run_list(args));
            }
            if joined.starts_with("workflow list") {
                return Ok(self.workflow_list());
            }
            let tag = args.get(2).cloned().unwrap_or_default();
            if joined.starts_with("release list") {
                return self.release_list();
            }
            if joined.starts_with("release view") {
                return self.release_view(&tag);
            }
            if joined.starts_with("release upload") && self.upload_fails.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(anyhow::anyhow!("uploading app.tar.gz: connection reset"));
            }
            if joined.starts_with("release upload") {
                return self.release_upload(args);
            }
            if joined.starts_with("release edit") && self.edit_fails.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(anyhow::anyhow!("HTTP 502"));
            }
            if joined.starts_with("release edit") {
                return Ok(String::new());
            }
            if joined == "api repos/o/r --jq .full_name" {
                if self.repo_missing.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(anyhow::anyhow!("HTTP 404: Not Found"));
                }
                return Ok("o/r\n".into());
            }
            if joined.starts_with("api repos/o/r/commits/") {
                if self.commit_probe_fails.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(anyhow::anyhow!("HTTP 401: Bad credentials"));
                }
                if self.commit_404.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(anyhow::anyhow!("HTTP 404: Not Found"));
                }
                if self.commit_missing.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(anyhow::anyhow!("HTTP 422: No commit found"));
                }
                return Ok("sha\n".into());
            }
            if joined.starts_with("api -X POST repos/o/r/releases") {
                return self.release_create(args);
            }
            Err(anyhow::anyhow!("unexpected gh call: {joined}"))
        }

        fn gh_upload(&self, args: &[String]) -> Result<String> {
            if let Ok(mut c) = self.upload_calls.lock() {
                c.push(args.join(" "));
            }
            self.gh(args)
        }
    }

    /// Shared test gitconfig disabling fsync and background `gc`/`maintenance`/`receive.autogc`.
    ///
    /// `git push` strips `GIT_CONFIG_PARAMETERS` and `GIT_CONFIG_COUNT` before spawning `git-receive-pack`,
    /// but preserves `GIT_CONFIG_GLOBAL`, so pointing `GIT_CONFIG_GLOBAL` here stops detached
    /// `git maintenance run --auto` children from racing on `objects/maintenance.lock` during template copies.
    pub(crate) fn test_git_config() -> &'static Path {
        static CFG: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        CFG.get_or_init(|| {
            let path = std::env::temp_dir().join(format!("drover-test-gitconfig-{}", std::process::id()));
            let body = concat!(
                "[core]\n\tfsync = none\n",
                "[gc]\n\tauto = 0\n\tautoDetach = false\n",
                "[maintenance]\n\tauto = false\n\tautoDetach = false\n",
                "[receive]\n\tautogc = false\n",
            );
            if std::fs::write(&path, body).is_ok() {
                path
            } else {
                PathBuf::from("/dev/null")
            }
        })
        .as_path()
    }

    #[test]
    fn test_git_config_disables_detached_maintenance_and_autogc() -> Result<()> {
        let out = std::process::Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", test_git_config())
            .args(["config", "--list"])
            .output()?;
        anyhow::ensure!(out.status.success(), "git config --list failed");
        let text = String::from_utf8_lossy(&out.stdout);
        for expected in [
            "core.fsync=none",
            "gc.auto=0",
            "maintenance.auto=false",
            "receive.autogc=false",
        ] {
            assert!(text.contains(expected), "missing {expected} in:\n{text}");
        }
        Ok(())
    }

    pub(crate) fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
        use anyhow::Context;
        std::fs::create_dir_all(dst).with_context(|| format!("create_dir_all {}", dst.display()))?;
        for entry in std::fs::read_dir(src).with_context(|| format!("read_dir {}", src.display()))? {
            let entry = entry?;
            let ty = entry.file_type()?;
            let dst_path = dst.join(entry.file_name());
            if ty.is_dir() {
                copy_dir_all(&entry.path(), &dst_path)?;
            } else {
                std::fs::copy(entry.path(), &dst_path)
                    .with_context(|| format!("copy {} -> {}", entry.path().display(), dst_path.display()))?;
            }
        }
        Ok(())
    }

    fn git(dir: &Path, args: &[&str]) -> Result<String> {
        let out = std::process::Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", test_git_config())
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "tag.gpgsign=false",
            ])
            .args(args)
            .output()?;
        anyhow::ensure!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// A bare repo with `v1.0` on `main` and `side-only` on an unmirrored branch; returns (tmp, bare, v1.0 sha).
    fn tagged_bare_repo() -> Result<(PathBuf, PathBuf, String)> {
        static TEMPLATE: std::sync::OnceLock<std::result::Result<(PathBuf, String), String>> =
            std::sync::OnceLock::new();
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let (tpl_root, sha) = TEMPLATE
            .get_or_init(|| {
                let build = || -> Result<(PathBuf, String)> {
                    let tpl = std::env::temp_dir().join(format!("drover-mw-tpl-{}", std::process::id()));
                    drop(std::fs::remove_dir_all(&tpl));
                    let work = tpl.join("work");
                    std::fs::create_dir_all(&work)?;
                    git(&work, &["init", "-q", "-b", "main"])?;
                    git(&work, &["commit", "-q", "--allow-empty", "-m", "one"])?;
                    git(&work, &["tag", "-a", "v1.0", "-m", "First release"])?;
                    let sha = git(&work, &["rev-parse", "HEAD"])?;
                    git(&work, &["checkout", "-q", "-b", "side"])?;
                    git(&work, &["commit", "-q", "--allow-empty", "-m", "unmirrored"])?;
                    git(&work, &["tag", "side-only"])?;
                    let bare = tpl.join("demo.git");
                    git(
                        &tpl,
                        &[
                            "clone",
                            "-q",
                            "--bare",
                            &work.to_string_lossy(),
                            &bare.to_string_lossy(),
                        ],
                    )?;
                    Ok((tpl, sha))
                };
                build().map_err(|e| format!("{e:#}"))
            })
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tmp = std::env::temp_dir().join(format!("drover-mw-test-{}-{n}", std::process::id()));
        drop(std::fs::remove_dir_all(&tmp));
        copy_dir_all(tpl_root, &tmp)?;
        let bare = tmp.join("demo.git");
        Ok((tmp, bare, sha.clone()))
    }

    /// Commit on `main` in the work tree, tag it (annotated, `notes` as message) and push both to `bare`; returns the sha.
    fn push_new_tag(tmp: &Path, bare: &Path, tag: &str, notes: &str) -> Result<String> {
        let work = tmp.join("work");
        git(&work, &["checkout", "-q", "main"])?;
        git(&work, &["commit", "-q", "--allow-empty", "-m", tag])?;
        git(&work, &["tag", "-a", tag, "-m", notes])?;
        git(&work, &["push", "-q", &bare.to_string_lossy(), "main", tag])?;
        git(&work, &["rev-parse", "HEAD"])
    }

    /// A GitHub mirror of `bare` pushing both staging and main, with default watches and release publishing.
    fn demo_mirror() -> crate::config::MirrorConfig {
        crate::config::MirrorConfig {
            remote_url: "https://github.com/o/r.git".into(),
            branch: "*".into(),
            leak_check: true,
            watch: None,
            nightly_workflow: None,
            publish_releases: true,
            releases_dir: None,
            prerelease_prefixes: Vec::new(),
        }
    }

    fn demo_mirror_service(bare: &Path) -> Result<(DroverService, FakeHost, Arc<FakeLaneRunner>)> {
        demo_service(RepoConfig {
            clone_url: Some(bare.to_string_lossy().into_owned()),
            mirror: vec![demo_mirror()],
            ..RepoConfig::default()
        })
    }

    /// The demo repo mirrored from `bare`, publishing releases with assets from `releases`, watching no CI runs.
    fn release_dir_service(bare: &Path, releases: &Path) -> Result<DroverService> {
        let (svc, _, _) = demo_service(RepoConfig {
            clone_url: Some(bare.to_string_lossy().into_owned()),
            mirror: vec![crate::config::MirrorConfig {
                watch: Some(Vec::new()),
                releases_dir: Some(releases.to_path_buf()),
                ..demo_mirror()
            }],
            ..RepoConfig::default()
        })?;
        Ok(svc)
    }

    fn gh_calls(gh: &FakeGh) -> Result<Vec<String>> {
        Ok(gh
            .calls
            .lock()
            .map_err(|_| anyhow::anyhow!("poisoned"))?
            .iter()
            .map(|c| c.join(" "))
            .collect())
    }

    fn release_creates(gh: &FakeGh) -> Result<Vec<String>> {
        Ok(gh_calls(gh)?
            .into_iter()
            .filter(|c| c.starts_with("api -X POST repos/o/r/releases"))
            .collect())
    }

    #[test]
    fn mirror_watch_files_nightly_bugs_once_and_publishes_releases() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, fake_host, _) = demo_mirror_service(&bare)?;
        let gh = FakeGh::new();

        let first = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert_eq!(first.iter().filter(|r| r.status == "filed").count(), 2, "{first:?}");
        let issues = fake_host.list_issues(true)?;
        assert_eq!(issues.len(), 2);
        assert!(issues.iter().all(|i| i.labels == strings(&["nightly", "bug"])));
        assert!(issues.iter().any(|i| i.title == "nightly: demo `ci` failed on staging"));
        assert!(issues
            .iter()
            .any(|i| i.title == "nightly: demo `nightly` failed on main"));
        assert!(first.iter().any(|r| r.target == "ci@main" && r.status == "green"));
        // Turning publishing on doesn't backfill: tags that already exist become the baseline.
        assert!(
            first
                .iter()
                .any(|r| r.kind == "release" && r.status == "skipped" && r.detail.contains("2 existing tag")),
            "{first:?}"
        );
        assert_eq!(release_creates(&gh)?.len(), 0);

        // A tag made after the baseline, on a mirrored branch, is published at its commit with its notes.
        let sha = push_new_tag(&tmp, &bare, "v1.1", "Second release")?;
        let second = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(second.iter().all(|r| r.status != "filed"), "{second:?}");
        let released: Vec<&str> = second
            .iter()
            .filter(|r| r.kind == "release" && r.status == "published")
            .map(|r| r.target.as_str())
            .collect();
        assert_eq!(released, vec!["v1.1"], "{second:?}");
        let creates = release_creates(&gh)?;
        assert_eq!(creates.len(), 1);
        let create = creates.first().cloned().unwrap_or_default();
        assert!(
            create.contains(&format!("target_commitish={sha}"))
                && create.contains("body=Second release")
                && create.contains("draft=true"),
            "{create}"
        );

        // Same runs again: nothing new filed or published.
        let third = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(
            third.iter().all(|r| r.status != "filed" && r.kind != "release"),
            "{third:?}"
        );
        assert_eq!(release_creates(&gh)?.len(), 1);

        // A new red run while the issue is still open points at it instead of filing a duplicate.
        gh.ci_run_id.store(51, std::sync::atomic::Ordering::SeqCst);
        let fourth = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(
            fourth.iter().any(|r| r.status == "open" && r.target == "ci@staging"),
            "{fourth:?}"
        );
        assert_eq!(fake_host.list_issues(true)?.len(), 2);
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_waits_for_mirror_and_logs_release_failures_once() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        use std::sync::atomic::Ordering::SeqCst;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, _, _) = demo_mirror_service(&bare)?;
        let gh = FakeGh::new();
        watch_mirrors(&svc, &gh, Some("demo"), "test")?; // baseline
        push_new_tag(&tmp, &bare, "v2.0", "Two")?;
        let failed_events = || -> Result<usize> {
            Ok(svc
                .recent_events(Some("demo"), 500)?
                .iter()
                .filter(|e| e.kind == "release-publish-failed")
                .count())
        };

        // The mirror doesn't have the commit yet: wait, without trying to create or logging a failure.
        gh.commit_missing.store(true, SeqCst);
        let pending = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(
            pending.iter().any(|r| r.target == "v2.0" && r.status == "pending"),
            "{pending:?}"
        );
        assert_eq!(release_creates(&gh)?.len(), 0);
        assert_eq!(failed_events()?, 0);

        // Create fails: retried every pass, but the failure is logged once.
        gh.commit_missing.store(false, SeqCst);
        gh.create_fails.store(true, SeqCst);
        for _ in 0..3 {
            let r = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
            assert!(r.iter().any(|r| r.target == "v2.0" && r.status == "error"), "{r:?}");
        }
        assert_eq!(release_creates(&gh)?.len(), 3);
        assert_eq!(failed_events()?, 1);

        // Once GitHub recovers, the tag is published and not tried again.
        gh.create_fails.store(false, SeqCst);
        let ok = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(
            ok.iter().any(|r| r.target == "v2.0" && r.status == "published"),
            "{ok:?}"
        );
        watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert_eq!(release_creates(&gh)?.len(), 4);
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_state_outlives_the_recent_event_window() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, fake_host, _) = demo_mirror_service(&bare)?;
        let gh = FakeGh::new();
        watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        push_new_tag(&tmp, &bare, "v3.0", "Three")?;
        watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert_eq!(release_creates(&gh)?.len(), 1);

        // Bury the watch's events under more than a recent-events window of unrelated ones,
        // and close the filed issues so the open-title check can't catch a duplicate either.
        for i in 0..600 {
            svc.append_event("demo", None, "filler", "test", &serde_json::json!({ "i": i }))?;
        }
        for issue in fake_host.list_issues(true)? {
            fake_host.close_issue(issue.number)?;
        }
        let later = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(later.iter().all(|r| r.status != "filed"), "{later:?}");
        assert_eq!(later.iter().filter(|r| r.status == "seen").count(), 2, "{later:?}");
        assert!(
            later.iter().all(|r| r.kind != "release"),
            "baseline and v3.0 still known: {later:?}"
        );
        assert_eq!(release_creates(&gh)?.len(), 1);
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_one_failed_filing_does_not_hide_other_workflows() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, fake_host, _) = demo_mirror_service(&bare)?;
        let gh = FakeGh::new();
        gh.extra_red.store(true, std::sync::atomic::Ordering::SeqCst);
        fake_host.with_state(|s| s.fail_issue_title = Some("`ci`".into()))?;

        let r = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(
            r.iter().any(|r| r.target == "ci@staging" && r.status == "error"),
            "the error names the workflow: {r:?}"
        );
        assert!(
            r.iter().any(|r| r.target == "lint@staging" && r.status == "filed"),
            "{r:?}"
        );
        let titles: Vec<String> = fake_host.list_issues(true)?.into_iter().map(|i| i.title).collect();
        assert!(
            titles.contains(&"nightly: demo `lint` failed on staging".to_string()),
            "{titles:?}"
        );

        // The failed one isn't marked handled, so the next pass files it.
        fake_host.with_state(|s| s.fail_issue_title = None)?;
        let again = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(
            again.iter().any(|r| r.target == "ci@staging" && r.status == "filed"),
            "{again:?}"
        );
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    /// Only asset uploads went through the long upload timeout; the create and other quick calls didn't.
    fn assert_long_timeout_for_asset_transfers(gh: &FakeGh) -> Result<()> {
        let long = gh.upload_calls.lock().map_err(|_| anyhow::anyhow!("poisoned"))?.clone();
        assert_eq!(long.len(), 2, "{long:?}");
        assert!(long.iter().all(|c| c.starts_with("release upload v4.0")), "{long:?}");
        Ok(())
    }

    /// A skipped release keeps a real `url` field (none) and says why in `reason`.
    fn assert_skipped_record(svc: &DroverService, tag: &str) -> Result<()> {
        let skipped = svc
            .recent_events(Some("demo"), 500)?
            .into_iter()
            .find(|e| e.kind == "release-published" && e.data.get("tag").and_then(|v| v.as_str()) == Some(tag))
            .ok_or_else(|| anyhow::anyhow!("no {tag} record"))?;
        assert_eq!(skipped.data.get("url"), Some(&serde_json::Value::Null));
        assert!(skipped
            .data
            .get("reason")
            .and_then(|v| v.as_str())
            .is_some_and(|r| r.contains("not made by drover")));
        Ok(())
    }

    #[test]
    fn mirror_watch_completes_only_its_own_half_published_release() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        use std::sync::atomic::Ordering::SeqCst;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let releases = tmp.join("releases");
        for tag in ["v4.0", "v5.0"] {
            std::fs::create_dir_all(releases.join(tag))?;
            std::fs::write(releases.join(tag).join("notes.txt"), "n")?;
            std::fs::write(releases.join(tag).join("app.tar.gz"), "bin")?;
        }
        let svc = release_dir_service(&bare, &releases)?;
        let gh = FakeGh::new();
        watch_mirrors(&svc, &gh, Some("demo"), "test")?; // baseline
        push_new_tag(&tmp, &bare, "v4.0", "Four")?;

        // Drover creates its draft, then the asset upload fails, leaving the draft behind.
        gh.upload_fails.store(true, SeqCst);
        let first = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(
            first.iter().any(|r| r.target == "v4.0" && r.status == "error"),
            "{first:?}"
        );
        assert_eq!(release_creates(&gh)?.len(), 1);

        // Meanwhile a maintainer drafts a release by hand for a new tag drover never tried.
        push_new_tag(&tmp, &bare, "v5.0", "Five")?;
        gh.upload_fails.store(false, SeqCst);
        gh.add_release("v5.0", "RE_maintainer")?;
        let r = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(r.iter().any(|r| r.target == "v4.0" && r.status == "published"), "{r:?}");
        assert!(r.iter().any(|r| r.target == "v5.0" && r.status == "skipped"), "{r:?}");
        let calls = gh_calls(&gh)?;
        let uploads: Vec<&String> = calls.iter().filter(|c| c.starts_with("release upload")).collect();
        assert_eq!(uploads.len(), 2, "the failed upload, then the finishing one: {calls:?}");
        let upload = uploads.last().map_or("", |s| s.as_str());
        assert!(
            upload.starts_with("release upload v4.0") && upload.contains("app.tar.gz") && !upload.contains("notes.txt"),
            "only drover's release, only the missing asset: {upload}"
        );
        assert!(
            calls.iter().any(|c| c == "release edit v4.0 -R o/r --draft=false"),
            "{calls:?}"
        );
        assert!(
            calls
                .iter()
                .all(|c| !c.contains("v5.0") || c.starts_with("api ") || c.starts_with("release view")),
            "the hand-made v5.0 draft is left alone: {calls:?}"
        );
        assert_eq!(release_creates(&gh)?.len(), 1);
        assert_long_timeout_for_asset_transfers(&gh)?;
        assert_skipped_record(&svc, "v5.0")?;
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_never_completes_a_release_it_did_not_leave_behind() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        use std::sync::atomic::Ordering::SeqCst;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, _, _) = demo_mirror_service(&bare)?;
        let gh = FakeGh::new();
        watch_mirrors(&svc, &gh, Some("demo"), "test")?; // baseline
        push_new_tag(&tmp, &bare, "v7.0", "Seven")?;
        push_new_tag(&tmp, &bare, "v8.0", "Eight")?;

        // Both creates fail before making anything.
        gh.create_fails.store(true, SeqCst);
        watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert_eq!(release_creates(&gh)?.len(), 2);
        gh.create_fails.store(false, SeqCst);

        // A maintainer then drafts v7.0 by hand, and replaces drover's v8.0 draft with their own.
        gh.add_release("v7.0", "RE_maintainer_7")?;
        gh.add_release("v8.0", "RE_maintainer_8")?;
        let r = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        for tag in ["v7.0", "v8.0"] {
            assert!(
                r.iter()
                    .any(|r| r.target == tag && r.status == "skipped" && r.detail.contains("not made by drover")),
                "{tag}: {r:?}"
            );
        }
        let calls = gh_calls(&gh)?;
        assert!(
            calls
                .iter()
                .all(|c| !c.starts_with("release upload") && !c.starts_with("release edit")),
            "someone else's release is never touched: {calls:?}"
        );
        assert_eq!(release_creates(&gh)?.len(), 2);
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    /// A maintainer's draft that appears while drover's create fails is never recorded as drover's.
    #[test]
    fn mirror_watch_never_claims_a_release_made_during_its_failed_create() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        use std::sync::atomic::Ordering::SeqCst;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, _, _) = demo_mirror_service(&bare)?;
        let gh = FakeGh::new();
        watch_mirrors(&svc, &gh, Some("demo"), "test")?; // baseline
        push_new_tag(&tmp, &bare, "v6.0", "Six")?;

        gh.create_fails.store(true, SeqCst);
        gh.maintainer_drafts_during_failed_create.store(true, SeqCst);
        let failed = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(
            failed.iter().any(|r| r.target == "v6.0" && r.status == "error"),
            "{failed:?}"
        );
        let claimed = svc
            .recent_events(Some("demo"), 500)?
            .into_iter()
            .filter(|e| e.kind == "release-create-attempt")
            .count();
        assert_eq!(claimed, 0, "a failed create claims no release");

        gh.create_fails.store(false, SeqCst);
        let r = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(
            r.iter()
                .any(|r| r.target == "v6.0" && r.status == "skipped" && r.detail.contains("not made by drover")),
            "{r:?}"
        );
        let calls = gh_calls(&gh)?;
        assert!(
            calls
                .iter()
                .all(|c| !c.starts_with("release upload") && !c.starts_with("release edit")),
            "the maintainer's draft is never touched: {calls:?}"
        );
        assert_eq!(release_creates(&gh)?.len(), 1);
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_publishes_a_tag_named_like_a_branch_without_its_signature() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, _, _) = demo_mirror_service(&bare)?;
        let gh = FakeGh::new();
        watch_mirrors(&svc, &gh, Some("demo"), "test")?; // baseline
                                                         // `v9` is both a tag and a branch, so `%(refname:short)` would print `tags/v9`.
        let signed = "Nine\n\nBody text\n-----BEGIN PGP SIGNATURE-----\nabc\n-----END PGP SIGNATURE-----";
        let sha = push_new_tag(&tmp, &bare, "v9", signed)?;
        git(
            &tmp.join("work"),
            &["push", "-q", &bare.to_string_lossy(), "main:refs/heads/v9"],
        )?;
        let r = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(r.iter().any(|r| r.target == "v9" && r.status == "published"), "{r:?}");
        let creates = release_creates(&gh)?;
        let create = creates.first().map_or("", String::as_str);
        assert!(create.contains(" -f tag_name=v9 "), "{create}");
        assert!(create.contains(&format!("target_commitish={sha}")), "{create}");
        assert!(create.contains("body=Nine\n\nBody text -F"), "{create}");
        assert!(!create.contains("PGP SIGNATURE"), "{create}");
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_reports_a_failed_commit_probe_as_an_error() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, _, _) = demo_mirror_service(&bare)?;
        let gh = FakeGh::new();
        watch_mirrors(&svc, &gh, Some("demo"), "test")?; // baseline
        push_new_tag(&tmp, &bare, "v10", "Ten")?;
        gh.commit_probe_fails.store(true, std::sync::atomic::Ordering::SeqCst);
        let r = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(
            r.iter()
                .any(|r| r.target == "v10" && r.status == "error" && r.detail.contains("Bad credentials")),
            "{r:?}"
        );
        assert_eq!(release_creates(&gh)?.len(), 0);
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_waits_on_a_404_only_while_the_repo_is_reachable() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        use std::sync::atomic::Ordering::SeqCst;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, _, _) = demo_mirror_service(&bare)?;
        let gh = FakeGh::new();
        watch_mirrors(&svc, &gh, Some("demo"), "test")?; // baseline
        push_new_tag(&tmp, &bare, "v11", "Eleven")?;
        gh.commit_404.store(true, SeqCst);

        // The repo is there, so a 404 for the commit means the mirror push hasn't landed yet.
        let r = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(r.iter().any(|r| r.target == "v11" && r.status == "pending"), "{r:?}");

        // A wrong repo name or a lost token also 404s: that is an error, not a release waiting forever.
        gh.repo_missing.store(true, SeqCst);
        let r = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(
            r.iter()
                .any(|r| r.target == "v11" && r.status == "error" && r.detail.contains("not found on GitHub")),
            "{r:?}"
        );
        assert_eq!(release_creates(&gh)?.len(), 0);
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_finishes_a_release_whose_asset_github_renamed() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        use std::sync::atomic::Ordering::SeqCst;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let releases = tmp.join("releases");
        std::fs::create_dir_all(releases.join("v12"))?;
        std::fs::write(releases.join("v12").join("my app.tar.gz"), "bin")?;
        let svc = release_dir_service(&bare, &releases)?;
        let gh = FakeGh::new();
        watch_mirrors(&svc, &gh, Some("demo"), "test")?; // baseline
        push_new_tag(&tmp, &bare, "v12", "Twelve")?;

        // The upload lands (stored as `my.app.tar.gz`) but publishing fails, leaving drover's draft.
        gh.edit_fails.store(true, SeqCst);
        let first = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(
            first.iter().any(|r| r.target == "v12" && r.status == "error"),
            "{first:?}"
        );

        // The next pass sees the renamed asset as present: it only publishes, never re-uploads.
        gh.edit_fails.store(false, SeqCst);
        let r = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(r.iter().any(|r| r.target == "v12" && r.status == "published"), "{r:?}");
        let calls = gh_calls(&gh)?;
        let uploads = calls.iter().filter(|c| c.starts_with("release upload")).count();
        assert_eq!(uploads, 1, "{calls:?}");
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_skips_a_default_nightly_watch_without_its_workflow() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, fake_host, _) = demo_mirror_service(&bare)?;
        let gh = FakeGh::new();
        gh.no_nightly_workflow.store(true, std::sync::atomic::Ordering::SeqCst);

        let r = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert!(r.iter().all(|r| r.status != "error"), "{r:?}");
        assert!(r.iter().any(|r| r.kind == "nightly" && r.status == "skipped"), "{r:?}");
        assert!(
            gh_calls(&gh)?.iter().all(|c| !c.contains("--workflow")),
            "no nightly run list without the workflow"
        );
        // The push watch still files the red `ci` run.
        let titles: Vec<String> = fake_host.list_issues(true)?.into_iter().map(|i| i.title).collect();
        assert_eq!(titles, vec!["nightly: demo `ci` failed on staging".to_string()]);
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_reads_only_the_branches_the_mirror_pushes() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, fake_host, _) = demo_service(RepoConfig {
            clone_url: Some(bare.to_string_lossy().into_owned()),
            mirror: vec![crate::config::MirrorConfig {
                branch: "main".into(),
                ..demo_mirror()
            }],
            ..RepoConfig::default()
        })?;
        let gh = FakeGh::new();
        let r = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        let run_lists: Vec<String> = gh_calls(&gh)?
            .into_iter()
            .filter(|c| c.starts_with("run list"))
            .collect();
        assert!(
            !run_lists.is_empty() && run_lists.iter().all(|c| c.contains("--branch main")),
            "{run_lists:?}"
        );
        assert!(r.iter().all(|r| !r.target.ends_with("@staging")), "{r:?}");
        let titles: Vec<String> = fake_host.list_issues(true)?.into_iter().map(|i| i.title).collect();
        assert_eq!(titles, vec!["nightly: demo `nightly` failed on main".to_string()]);
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_auto_queues_nightly_bugs_at_front_of_queue() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, fake_host, _) = demo_mirror_service(&bare)?;
        // Seed two regular backlog items first (positions 10 and 20).
        let backlog_a = fake_host.create_issue("backlog A", "", &[])?;
        let backlog_b = fake_host.create_issue("backlog B", "", &[])?;
        let qa = svc.queue_add("demo", backlog_a.number, "test")?;
        let qb = svc.queue_add("demo", backlog_b.number, "test")?;
        assert!(qa.position < qb.position);

        let gh = FakeGh::new();
        let reports = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert_eq!(reports.iter().filter(|r| r.status == "filed").count(), 2, "{reports:?}");

        let queue = svc.queue_list(Some("demo"), false)?;
        assert_eq!(queue.len(), 4, "{queue:?}");
        // Both newly filed nightly bugs sit ahead of the regular backlog items.
        let front_titles: Vec<&str> = queue.iter().take(2).filter_map(|e| e.title.as_deref()).collect();
        assert!(
            front_titles.contains(&"nightly: demo `ci` failed on staging")
                && front_titles.contains(&"nightly: demo `nightly` failed on main"),
            "nightly bugs must be queued ahead of backlog: {queue:?}"
        );
        let tail_issues: Vec<u64> = queue.iter().skip(2).map(|e| e.issue).collect();
        assert_eq!(tail_issues, vec![backlog_a.number, backlog_b.number]);
        assert!(
            queue.get(1).is_some_and(|n| n.position < qa.position),
            "nightly position must be strictly ahead of backlog: {queue:?}"
        );

        // A `queued` event is emitted for each newly auto-queued nightly bug.
        let queued_events: Vec<u64> = svc
            .recent_events(Some("demo"), 100)?
            .into_iter()
            .filter(|e| e.kind == "queued")
            .filter_map(|e| e.issue)
            .collect();
        let nightly_issues: Vec<u64> = queue.iter().take(2).map(|e| e.issue).collect();
        for n in &nightly_issues {
            assert!(
                queued_events.contains(n),
                "missing queued event for nightly #{n}: {queued_events:?}"
            );
        }

        // A second pass while open does not duplicate queue items or emit extra `queued` events.
        gh.ci_run_id.store(99, std::sync::atomic::Ordering::SeqCst);
        watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        let queued_events_after: usize = svc
            .recent_events(Some("demo"), 100)?
            .into_iter()
            .filter(|e| e.kind == "queued")
            .count();
        assert_eq!(queued_events_after, queued_events.len());
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_does_not_auto_queue_when_repo_is_paused() -> Result<()> {
        use crate::mirror_watch::watch_mirrors;
        let (tmp, bare, _) = tagged_bare_repo()?;
        let (svc, fake_host, _) = demo_service(RepoConfig {
            clone_url: Some(bare.to_string_lossy().into_owned()),
            paused: true,
            mirror: vec![demo_mirror()],
            ..RepoConfig::default()
        })?;
        let gh = FakeGh::new();
        let reports = watch_mirrors(&svc, &gh, Some("demo"), "test")?;
        assert_eq!(reports.iter().filter(|r| r.status == "filed").count(), 2, "{reports:?}");
        assert_eq!(fake_host.list_issues(true)?.len(), 2);
        assert!(
            svc.queue_list(Some("demo"), false)?.is_empty(),
            "paused repo must not auto-queue nightly issues"
        );
        let queued_events = svc
            .recent_events(Some("demo"), 100)?
            .into_iter()
            .filter(|e| e.kind == "queued")
            .count();
        assert_eq!(queued_events, 0);
        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn mirror_watch_pass_lock_excludes_a_second_pass() -> Result<()> {
        let path = std::env::temp_dir().join(format!("drover-mw-lock-{}.lock", std::process::id()));
        let held = crate::mirror_watch::pass_lock(&path)?;
        let other = std::fs::File::options().write(true).open(&path)?;
        assert!(other.try_lock().is_err(), "a second pass must wait");
        drop(held);
        assert!(other.try_lock().is_ok(), "free once the first pass ends");
        drop(other);
        drop(std::fs::remove_file(&path));
        Ok(())
    }

    #[test]
    fn config_rejects_unknown_mirror_watch() -> Result<()> {
        let path = std::env::temp_dir().join(format!("drover-mw-cfg-{}.toml", std::process::id()));
        std::fs::write(
            &path,
            "[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n\n[[repo.demo.mirror]]\nremote_url = \"https://github.com/o/r\"\nwatch = [\"push\", \"nightly\"]\nnightly_workflow = \"cloud.yml\"\npublish_releases = true\n",
        )?;
        let cfg = Config::load(&path)?;
        let m = cfg
            .repo("demo")?
            .mirror
            .first()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no mirror"))?;
        assert_eq!(m.nightly_workflow(), "cloud.yml");
        assert!(m.publish_releases);
        std::fs::write(
            &path,
            "[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n\n[[repo.demo.mirror]]\nremote_url = \"https://github.com/o/r\"\nwatch = [\"release\"]\n",
        )?;
        let err = Config::load(&path).err().map_or_else(String::new, |e| e.to_string());
        assert!(err.contains("unknown watch `release`"), "{err}");
        std::fs::write(
            &path,
            "[repo.demo]\nprovider = \"anvil\"\nslug = \"demo\"\n\n[[repo.demo.mirror]]\nremote_url = \"https://github.com/o/r\"\nnightly_workflow = \" \"\n",
        )?;
        assert!(Config::load(&path).is_err(), "empty nightly_workflow must be rejected");
        drop(std::fs::remove_file(&path));
        Ok(())
    }
}
