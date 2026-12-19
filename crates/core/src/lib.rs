pub mod config;
pub mod db;
pub mod drive;
pub mod flow;
pub mod host;
pub mod model;
pub mod ops;
pub mod repo_ctx;
pub(crate) mod rethink;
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

        // A lane with notes finally completes the stage and hands them to impl.
        lanes.finish_lane("drv-demo-1-design", 0, "Plan: add gadget module.")?;
        let reports = svc.drive_now(Some("demo"), "test")?;
        assert!(acted(&reports, "harvested design stage"));
        assert!(acted(&reports, "spawned impl lane"));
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

        let _ = host.create_pr(
            "rethink",
            &format!("Fixes #{r}"),
            &format!("drover/issue-{r}"),
            "staging",
        )?;
        lanes.finish_lane(&format!("drv-demo-{r}-impl"), 0, "done")?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
        lanes.finish_lane(&format!("drv-demo-{r}-review"), 0, "VERDICT: PASS")?;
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
                   [repo.b]\nprovider = \"anvil\"\nslug = \"b\"\n[repo.b.job.rethink]\ninterval_secs = 3600\n\n\
                   [repo.c]\nprovider = \"anvil\"\nslug = \"c\"\n[repo.c.job.rethink]\nenabled = false\n";
        let cfg: Config = toml::from_str(raw)?;
        let jobs = crate::ops::list_jobs(&cfg, None)?;
        let rethink = |repo: &str| {
            jobs.iter()
                .find(|j| j.repo == repo && j.job == "rethink")
                .map(|j| (j.interval_secs, j.enabled, j.builtin, j.kind.clone()))
        };
        assert_eq!(rethink("a"), Some((86_400, true, true, "rethink".to_string())));
        assert_eq!(rethink("b"), Some((3600, true, true, "rethink".to_string())));
        assert_eq!(rethink("c"), Some((86_400, false, true, "rethink".to_string())));
        // An override is the built-in job, never also a configured agent job.
        assert_eq!(jobs.iter().filter(|j| j.repo == "b").count(), 2);

        // Switched off, the job runner skips it.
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
            account: None,
            prompt: String::new(),
            env: BTreeMap::new(),
        })?;
        let _ = host.create_pr("bug 4", "Fixes #4", "drover/issue-4", "staging")?;
        Ok(())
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
        let pr = host.create_pr(
            "rethink",
            &format!("Fixes #{r}\n\n## Not fixed\n- #2 a different cause"),
            &format!("drover/issue-{r}"),
            "staging",
        )?;
        lanes.finish_lane(&format!("drv-demo-{r}-impl"), 0, "done")?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
        lanes.finish_lane(&format!("drv-demo-{r}-review"), 0, "VERDICT: PASS")?;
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
        let _ = host.create_pr(
            "rethink",
            &format!("Fixes #{r}"),
            &format!("drover/issue-{r}"),
            "staging",
        )?;
        lanes.finish_lane(&format!("drv-demo-{r}-impl"), 0, "done")?;
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "checks passed"));
        assert!(acted(&svc.drive_now(Some("demo"), "test")?, "spawned review"));
        lanes.finish_lane(&format!("drv-demo-{r}-review"), 0, "VERDICT: PASS")?;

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
}
