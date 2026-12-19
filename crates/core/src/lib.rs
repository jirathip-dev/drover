pub mod config;
pub mod db;
pub mod drive;
pub mod flow;
pub mod host;
pub mod model;
pub mod ops;
pub mod push;
pub mod repo_ctx;
pub mod service;
pub mod webhook;
pub use service::DroverService;
pub mod shed;
pub mod worktree;

#[cfg(test)]
mod tests {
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
                pre_impl: None,
                verify: false,
                behind: false,
                overlap: None,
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
                slug: "jirathip/demo".into(),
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
            s.fail_close_issue = fail_close;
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
        crate::drive::drive_repo(
            "demo",
            &cfg,
            &store,
            &fake_host,
            &FakeLaneRunner::new(),
            &DummyWorktree { checks_ok: true },
            "daemon",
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
            rx.recv_timeout(std::time::Duration::from_millis(300)).is_err(),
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
            mergeable: true,
            draft: false,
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
    fn run_design_then_impl(svc: &DroverService, host: &FakeHost, lanes: &FakeLaneRunner, issue: u64) -> Result<()> {
        svc.queue_add("demo", issue, "test")?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned design lane"));

        lanes.finish_lane("drv-demo-1-design", 0, "Plan: add gadget module.")?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "harvested design stage"));
        assert!(acted(&reports, "spawned impl lane"));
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
}
