use crate::config::{AutoAnswer, RepoConfig};
use crate::db::Store;
use crate::host::fake::FakeHost;
use crate::host::RepoHost;
use crate::model::notes::record_findings;
use crate::model::{CheckState, IssueStage, ONE_MORE_ROUND_OPTION};
use crate::shed::FakeLaneRunner;
use crate::test_support::{drive_demo, green_pr, sample_entry};
use crate::worktree::manager::WorktreeManager;
use anyhow::Result;
use serde_json::json;

const BYTE: &str = "the parser drops a byte";
const PANIC: &str = "the lexer panics";

struct Trees;

impl WorktreeManager for Trees {
    drover_checks::folders!(self, _ => std::env::temp_dir());
    drover_checks::checks_pass!();
}

struct Rig {
    store: Store,
    host: FakeHost,
    cfg: RepoConfig,
}

impl Rig {
    fn new(limit: Option<u32>) -> Result<Self> {
        let rule = |limit| AutoAnswer {
            kind: "escalate".into(),
            answer: ONE_MORE_ROUND_OPTION.into(),
            limit,
        };
        let host = FakeHost::new();
        host.with_state(|s| s.next_number = 7)?;
        host.create_issue("Parser", "", &[])?;
        let mut cfg = RepoConfig {
            check_cmd: Some("gate".into()),
            max_rounds: 2,
            ..RepoConfig::default()
        };
        cfg.rounds.auto_answers.extend(limit.map(rule));
        let store = Store::open_memory()?;
        Ok(Self { store, host, cfg })
    }

    fn last_round_fails(&self, (old, before): (char, &str), (new, now): (char, &str)) -> Result<Vec<String>> {
        let [old, new] = [old, new].map(|c| c.to_string().repeat(40));
        let mut entry = sample_entry(7, IssueStage::Review);
        record_findings(&mut entry, Some(&old), before);
        entry.start_round(2, &old, "review failed");
        entry.pr_number = Some(70);
        entry.head_sha = Some(new.clone());
        entry.workflow.pr_head_branch = Some("drover/issue-7".into());
        entry.last_verdict = Some("FAIL".into());
        record_findings(&mut entry, Some(&new), now);
        self.store.queue_upsert(&entry)?;
        self.host.with_state(|s| {
            s.checks.insert(new.clone(), CheckState::Pass);
            s.prs.insert(70, green_pr(&new));
        })?;
        Ok(drive_demo(&self.cfg, &self.store, &self.host, &FakeLaneRunner::new(), &Trees)?.actions)
    }

    fn asked(&self) -> Result<usize> {
        Ok(self.store.list_asks(None, true)?.len())
    }
}

#[test]
fn a_rule_gives_one_more_round_after_progress_and_then_the_owner_is_asked() -> Result<()> {
    let rig = Rig::new(Some(1))?;
    let did = rig.last_round_fails(('a', BYTE), ('b', PANIC))?.concat();
    assert!(
        did.contains("answered by rule") && did.contains("spawned fix round 2"),
        "{did}"
    );
    let events = rig.store.list_events(None, None, &["ask-auto-answered".into()], 9)?;
    let evidence = json!({
        "rounds": 2,
        "before": {"head_sha": "a".repeat(40), "failure": "review failed"},
        "now": {"head_sha": "b".repeat(40), "failure": "review failed"},
    });
    assert_eq!(
        events.iter().map(|e| &e.data["evidence"]).collect::<Vec<_>>(),
        [&evidence]
    );
    assert_eq!(rig.asked()?, 0);

    rig.last_round_fails(('b', PANIC), ('c', BYTE))?;
    assert_eq!(rig.asked()?, 1, "the limit is used up");
    Ok(())
}

#[test]
fn without_a_rule_or_progress_the_owner_is_asked() -> Result<()> {
    for (limit, now, updated) in [(None, PANIC, false), (Some(9), BYTE, false), (Some(9), PANIC, true)] {
        let rig = Rig::new(limit)?;
        if updated {
            let update = json!({"from": "a".repeat(40), "to": "b".repeat(40)});
            rig.store
                .append_event("demo", Some(7), "pure-update", "test", &update)?;
        }
        let did = rig.last_round_fails(('a', BYTE), ('b', now))?.concat();
        assert!(did.contains("escalated ask") && !did.contains("by rule"), "{did}");
        assert_eq!(rig.asked()?, 1, "{limit:?} {now} {updated}");
    }
    Ok(())
}
