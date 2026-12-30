use super::rig::{Rig, GATE};
use super::Phase;
use crate::db::Store;
use crate::host::RepoHost;
use crate::model::{AloneCode, BatchMark, BatchState, IssueStage, LaneError, LaneStep, QueueEntry};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};

const PROPS: &str = "proptest! {\n    #[test]\n    fn holds(x in 0..9) { assert!(x < 9); }\n}\n";
const FEW_PAIRS: &str = "if test -e a.rs && test -e b.rs; then echo 0; else echo 1; fi";

fn seed(rig: &Rig, files: &[(&str, &str)]) -> Result<()> {
    for (file, text) in files {
        rig.commit("origin/staging", "staging", file, text)?;
    }
    Ok(())
}

fn guard(measure: &str) -> String {
    format!(
        "[[metric]]\nname = \"pairs\"\nunit = \"pairs\"\nbetter = \"higher\"\nmeasure = \"{measure}\"\nruns = 1\n\
         noise_pct = 0\nguard = \"pr\"\npaths = [\"**/*.rs\"]\nbudget_secs = 60\n"
    )
}

fn guarded_rig(measure: &str) -> Result<Rig> {
    let rig = Rig::new(Some(4), GATE)?;
    let recipe = crate::ratchet::recipe::repo_recipe_path("bug-tests");
    seed(&rig, &[(&recipe, &guard(measure))])?;
    Ok(rig)
}

fn left_out(rig: &Rig, issue: u64) -> Result<Vec<Value>> {
    let mut own = rig.events()?;
    own.retain(|e| e.kind == "batch-left-out" && e.issue == Some(issue));
    Ok(own.into_iter().map(|e| e.data).collect())
}

fn shown(rig: &Rig, issue: u64) -> Result<QueueEntry> {
    let status = rig.svc()?.status()?;
    let row = status.queue_items.iter().find(|e| e.issue == issue);
    row.cloned().ok_or_else(|| anyhow!("#{issue} is not in the status"))
}

fn shown_code(rig: &Rig, issue: u64) -> Result<Option<AloneCode>> {
    Ok(shown(rig, issue)?.checks_alone.map(|a| a.code))
}

fn members(rig: &Rig) -> Result<Vec<u64>> {
    let batches = rig.svc()?.with_store(|s| s.batches("demo"))?;
    let active = batches.iter().filter(|b| b.active());
    Ok(active.flat_map(|b| b.members.iter().map(|m| m.issue)).collect())
}

#[test]
fn a_reviewed_pr_with_a_recorded_leak_joins_no_batch() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let clean = [rig.reviewed("one.txt", "\n")?, rig.reviewed("two.txt", "\n")?];
    let leaking = rig.reviewed("three.txt", "\n")?;
    rig.svc()?.with_store(|s| {
        let mut e = s.queue_get("demo", leaking)?.ok_or_else(|| anyhow!("no entry"))?;
        e.workflow.notes.insert("leak_scan".into(), "1 private name".into());
        s.queue_upsert(&e)
    })?;
    rig.drive()?;
    assert_eq!(members(&rig)?, clean, "{:?}", rig.kinds()?);
    Ok(())
}

fn code_prs_share_a_batch(anchor: &str, ext: &str) -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    seed(&rig, &[(anchor, "{}\n")])?;
    let issues = [
        rig.reviewed(&format!("one.{ext}"), "\n")?,
        rig.reviewed(&format!("two.{ext}"), "\n")?,
    ];
    rig.drive()?;
    assert_eq!(members(&rig)?, issues, "{:?}", rig.kinds()?);
    rig.drive()?;
    rig.assert_landed(&issues)?;
    assert_eq!((rig.runs(), rig.count("batch-planned")?), (1, 1));
    assert_eq!(rig.count("batch-left-out")?, 0);
    assert!(rig.count("ratchet-row")? >= 2, "{:?}", rig.kinds()?);
    Ok(())
}

#[test]
fn bug_340_reviewed_rust_prs_with_unchanged_counts_share_a_batch() -> Result<()> {
    code_prs_share_a_batch("Cargo.toml", "rs")
}

#[test]
fn bug_340_reviewed_typescript_prs_with_unchanged_counts_share_a_batch() -> Result<()> {
    code_prs_share_a_batch("package.json", "ts")
}

#[test]
fn a_pr_that_lowers_a_guarded_count_goes_alone_with_a_reason() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    seed(&rig, &[("Cargo.toml", "\n"), ("props.rs", PROPS)])?;
    let lower = rig.reviewed("props.rs", "\n")?;
    let good = [rig.reviewed("one.rs", "\n")?, rig.reviewed("two.rs", "\n")?];
    rig.daemon_times(1)?;
    let events = left_out(&rig, lower)?;
    let [event] = events.as_slice() else {
        anyhow::bail!("{events:?}")
    };
    let entry = rig.entry(lower)?;
    assert_eq!(
        (&event["code"], &event["pr"], &event["head_sha"]),
        (&json!("ratchet"), &json!(entry.pr_number), &json!(entry.head_sha))
    );
    let reason = event["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("only the owner can approve its lower counts: property-tests-rust 1 → 0"),
        "{reason}"
    );
    assert_eq!(rig.runs(), 0, "a check ran before the refused PR was left out");
    let alone = shown(&rig, lower)?.checks_alone;
    assert_eq!(
        alone.map(|a| (a.code, a.reason)),
        Some((AloneCode::Ratchet, reason.to_string()))
    );
    rig.daemon_times(3)?;
    rig.assert_landed(&good)?;
    assert_eq!(left_out(&rig, lower)?.len(), 1);
    assert_ne!(rig.entry(lower)?.stage, IssueStage::Merged);
    rig.assert_only_checked_heads_pass()
}

#[test]
fn a_manual_drive_forms_the_batch_again_without_the_refused_pr() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    seed(&rig, &[("Cargo.toml", "\n"), ("props.rs", PROPS)])?;
    let lower = rig.reviewed("props.rs", "\n")?;
    let good = [rig.reviewed("one.rs", "\n")?, rig.reviewed("two.rs", "\n")?];
    rig.drive()?;
    assert_eq!(members(&rig)?, good);
    rig.drive()?;
    rig.assert_landed(&good)?;
    assert_eq!((rig.count("batch-planned")?, rig.merged_prs()?.len()), (2, 1));
    assert_ne!(rig.entry(lower)?.stage, IssueStage::Merged);
    Ok(())
}

#[test]
fn a_combined_commit_that_lowers_a_guarded_count_does_not_land() -> Result<()> {
    let rig = guarded_rig(FEW_PAIRS)?;
    let first = rig.reviewed("a.rs", "\n")?;
    let second = rig.reviewed("b.rs", "\n")?;
    rig.drive_times(3)?;
    rig.assert_landed(&[first])?;
    rig.assert_only_checked_heads_pass()?;
    assert_ne!(rig.entry(second)?.stage, IssueStage::Merged);
    assert!(!rig.files()?.contains("b.rs"));
    let events = rig.events()?;
    let red = events.iter().find(|e| e.kind == "batch-checks-fail");
    let tail = red.map_or_default(|e| e.data["tail"].to_string());
    assert!(tail.contains("RATCHET_WORSE: pairs 1 → 0"), "{tail}");
    let blamed: Vec<_> = events.iter().filter(|e| e.kind == "batch-culprit").collect();
    assert_eq!(blamed.iter().map(|e| e.issue).collect::<Vec<_>>(), [Some(second)]);
    assert_eq!(rig.count("batch-left-out")?, 0);
    Ok(())
}

#[test]
fn a_failed_measurement_sends_prs_alone_as_an_error() -> Result<()> {
    let rig = guarded_rig("exit 3")?;
    let issues = [rig.reviewed("one.rs", "\n")?, rig.reviewed("two.rs", "\n")?];
    rig.daemon_times(2)?;
    for issue in issues {
        let events = left_out(&rig, issue)?;
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(events.iter().all(|e| e["code"] == "error"), "{events:?}");
    }
    assert_eq!((rig.count("batch-planned")?, rig.merged_prs()?.len()), (1, 0));
    Ok(())
}

#[test]
fn bug_210_a_batch_keeps_the_note_that_only_the_base_can_not_be_measured() -> Result<()> {
    let rig = guarded_rig("if test -e a.rs || test -e b.rs; then echo 1; else exit 3; fi")?;
    let issues = [rig.reviewed("a.rs", "\n")?, rig.reviewed("b.rs", "\n")?];
    rig.daemon_times(2)?;
    rig.assert_landed(&issues)?;
    let events = rig.events()?;
    let passed = events.iter().find(|e| e.kind == "batch-checks-pass");
    let notes = passed.map_or_default(|e| e.data["notes"].to_string());
    assert!(
        notes.contains("ratchet note, not a failure: bug-tests pairs"),
        "{notes}"
    );
    Ok(())
}

#[test]
fn a_failed_combined_measurement_blames_nobody() -> Result<()> {
    let rig = guarded_rig("if test -e a.rs && test -e b.rs; then exit 3; else echo 1; fi")?;
    let issues = [rig.reviewed("a.rs", "\n")?, rig.reviewed("b.rs", "\n")?];
    rig.daemon_times(1)?;
    for issue in issues {
        assert_eq!(shown_code(&rig, issue)?, Some(AloneCode::Error));
    }
    assert_eq!((rig.count("batch-culprit")?, rig.merged_prs()?.len()), (0, 0));
    assert!(rig.no_batch_left()?);
    Ok(())
}

#[test]
fn a_host_error_does_not_count_the_members_as_measured() -> Result<()> {
    let mut rig = guarded_rig("mkfifo never; read -r _ <never; echo 1")?;
    let local = rig.cfg.check_runner.entry(crate::config::runners::RunnerName::Local);
    local.or_default().timeout_secs = Some(1);
    rig.restart()?;
    let _issues = [rig.reviewed("one.rs", "\n")?, rig.reviewed("two.rs", "\n")?];
    rig.daemon_times(1)?;
    assert_eq!((rig.count("batch-error")?, rig.count("batch-left-out")?), (1, 0));
    rig.edit_batches(|b| assert!(!b.measured))
}

#[test]
fn a_pr_left_out_for_a_conflict_is_considered_again_once_the_branch_moves() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    rig.repo_mut()?.serialize_overlaps = false;
    rig.restart()?;
    seed(&rig, &[("same.txt", "base\n")])?;
    let clash = rig.reviewed("same.txt", "mine\n")?;
    seed(&rig, &[("same.txt", "theirs\n")])?;
    let good = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.daemon_times(1)?;
    assert_eq!(members(&rig)?, good);
    assert_eq!(shown_code(&rig, clash)?, Some(AloneCode::Conflict));
    seed(&rig, &[("same.txt", "base\n")])?;
    rig.daemon_times(1)?;
    assert_eq!(members(&rig)?, [clash, good[0], good[1]]);
    assert_eq!(shown_code(&rig, clash)?, None);
    rig.daemon_times(1)?;
    rig.assert_landed(&[clash, good[0], good[1]])?;
    assert_eq!(left_out(&rig, clash)?.len(), 1);
    Ok(())
}

#[test]
fn a_mark_from_before_reasons_were_kept_is_decided_again() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    let head = rig.entry(issues[0])?.head_sha;
    let old: BatchMark = serde_json::from_value(json!({"head": head}))?;
    rig.edit(issues[0], |e| e.workflow.batch_mark = Some(old))?;
    rig.drive()?;
    assert_eq!(members(&rig)?, issues);
    Ok(())
}

#[test]
fn the_status_names_the_batch_of_each_member_and_its_state() -> Result<()> {
    let rig = Rig::new(Some(4), "mkfifo ../go; read -r _ <../go")?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    let before = serde_json::to_value(shown(&rig, issues[0])?)?;
    assert!(
        before.get("batch").is_none() && before.get("checks_alone").is_none(),
        "{before}"
    );
    rig.svc()?.drive_daemon(None, "daemon")?;
    let running = shown(&rig, issues[0]);
    std::fs::write(rig.cfg.work_dir.join("demo/go"), "go\n")?;
    rig.svc()?.wait_check_worker();
    let place = running?.batch.ok_or_else(|| anyhow!("no batch shown"))?;
    assert_eq!(place.state, BatchState::Checking);
    let peers: Vec<_> = issues
        .iter()
        .map(|n| Ok(json!({"issue": n, "pr": rig.entry(*n)?.pr_number})))
        .collect::<Result<_>>()?;
    let row = serde_json::to_value(shown(&rig, issues[1])?)?;
    assert_eq!(row["batch"]["id"], json!(place.id));
    assert_eq!(row["batch"]["state"], "landing");
    assert_eq!(row["batch"]["members"], json!(peers));
    assert!(row["batch"]["since"].as_i64() >= Some(place.since), "{row}");
    assert!(row.get("checks_alone").is_none(), "{row}");
    rig.edit_batches(|b| b.good = 0)?;
    let batch = rig.svc()?.with_store(|s| s.batches("demo"))?.pop();
    let batch = batch.ok_or_else(|| anyhow!("no batch"))?;
    rig.svc()?
        .with_store(|s| crate::drive::batch::show(s, &batch, crate::check_runner::WORKER_WAIT))?;
    let waiting = shown(&rig, issues[0])?.batch.map(|p| p.state);
    assert_eq!(waiting, Some(BatchState::Waiting));
    Ok(())
}

#[test]
fn the_status_shows_the_batch_check_of_a_manual_drive() -> Result<()> {
    let rig = Rig::new(Some(4), "mkfifo ../go; read -r _ <../go")?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    let svc = std::sync::Arc::clone(rig.svc()?);
    let drive = std::thread::spawn(move || svc.drive_now(Some("demo"), "test"));
    let go = rig.cfg.work_dir.join("demo/go");
    let started = || Ok::<_, std::io::Error>((go.try_exists()? || drive.is_finished()).then_some(()));
    crate::lockfile::wait_within(std::time::Duration::MAX, started)?;
    let seen = rig.svc()?.status();
    std::fs::write(&go, "go\n")?;
    drive.join().map_err(|_| anyhow!("the drive panicked"))??;
    let seen = seen?;
    assert!(seen.check_slots.iter().any(|s| s.active == 1), "the check never showed");
    let checked = seen.queue_items.iter().filter(|e| e.check.is_some()).map(|e| e.issue);
    assert_eq!(checked.collect::<Vec<_>>(), issues);
    assert!(rig.svc()?.status()?.check_slots.iter().all(|s| s.active == 0));
    Ok(())
}

#[test]
fn a_pr_that_lets_a_batch_go_first_does_not_wait_for_a_slot() -> Result<()> {
    let mut rig = Rig::new(Some(2), "mkfifo ../go; read -r _ <../go")?;
    let local = crate::config::runners::RunnerConfig {
        max_running: Some(2),
        ..Default::default()
    };
    rig.cfg
        .check_runner
        .insert(crate::config::runners::RunnerName::Local, local);
    rig.restart()?;
    let outside = rig.reviewed("first.txt", "f")?;
    rig.reviewed("a.txt", "a")?;
    rig.reviewed("b.txt", "b")?;
    rig.reviewed_again(outside)?;
    rig.svc()?.drive_daemon(None, "daemon")?;
    let entry = rig.entry(outside);
    let status = rig.svc()?.status();
    std::fs::write(rig.cfg.work_dir.join("demo/go"), "go\n")?;
    rig.svc()?.wait_check_worker();
    let entry = entry?;
    assert_eq!(entry.waiting.as_deref(), Some(crate::check_runner::WORKER_WAIT));
    assert_eq!(entry.workflow.slot_wait, None);
    let slots: Vec<_> = status?
        .check_slots
        .iter()
        .map(|s| (s.active, s.max, s.waiting))
        .collect();
    assert_eq!(slots, [(1, 2, 0)]);
    Ok(())
}

#[test]
fn the_status_explains_a_law_change_only_while_the_repo_batches() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    let gates = crate::needs::path(crate::needs::Need::GatekeeperGates);
    let gate = "about = \"x\"\n[law]\nholds = [\"src/proof.rs\"]\n";
    let law = rig.reviewed(&format!("{gates}/law-x.toml"), gate)?;
    let good = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.daemon_times(1)?;
    assert_eq!(members(&rig)?, good);
    let codes: Vec<_> = left_out(&rig, law)?.iter().map(|e| e["code"].clone()).collect();
    assert_eq!(codes, ["law"]);
    assert_eq!(shown_code(&rig, law)?, Some(AloneCode::Law));
    assert_eq!(shown_code(&rig, good[0])?, None);
    rig.repo_mut()?.batch_max = None;
    rig.restart()?;
    assert_eq!(shown_code(&rig, law)?, None);
    Ok(())
}

#[test]
fn a_pr_left_out_is_recorded_also_when_no_batch_forms() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let job = rig.reviewed("a.txt", "a")?;
    rig.svc()?
        .with_store(|s| crate::ratchet::store::record_job_issue(s, "demo", "shrink", job, None, "test"))?;
    rig.reviewed("b.txt", "b")?;
    rig.daemon_times(1)?;
    assert_eq!(rig.count("batch-planned")?, 0);
    let events = left_out(&rig, job)?;
    assert!(
        matches!(events.as_slice(), [e] if e["code"] == "ratchet" && e["reason"].to_string().contains("`shrink`")),
        "{events:?}"
    );
    Ok(())
}

#[test]
fn a_failed_own_check_is_the_reason_shown() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let issue = rig.reviewed("a.txt", "a")?;
    let entry = rig.entry(issue)?;
    rig.edit(issue, |e| {
        e.workflow.failed_input = Some(crate::model::FailedInput {
            pr: entry.pr_number.unwrap_or_default(),
            head: entry.head_sha.clone().unwrap_or_default(),
            branch: String::new(),
            base: String::new(),
            body_digest: String::new(),
            command_digest: None,
            retried_unchanged: false,
            recheck_due: false,
            refused: vec![],
        });
    })?;
    assert_eq!(shown_code(&rig, issue)?, Some(AloneCode::FailedCheck));
    rig.edit(issue, |e| e.last_verdict = None)?;
    assert_eq!(shown_code(&rig, issue)?, None);
    Ok(())
}

fn reviewed_bundle(rig: &Rig) -> Result<(u64, [u64; 2])> {
    let bundle = rig.reviewed("bundle.txt", "both")?;
    let host = &rig.host.fake;
    let issues = [host.create_issue("One", "", &[])?, host.create_issue("Two", "", &[])?];
    rig.svc()?.with_store(|s| {
        s.bundle_form(&crate::db::NewBundle {
            repo: "demo",
            filed: &host.get_issue(bundle)?,
            issues: &issues,
            keep_open: true,
            undo: "",
            actor: "test",
        })
    })?;
    Ok((bundle, issues.map(|i| i.number)))
}

#[test]
fn an_issue_taken_out_of_a_batched_bundle_never_lands_with_the_batch() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let (bundle, [one, two]) = reviewed_bundle(&rig)?;
    let other = rig.reviewed("other.txt", "other")?;
    rig.drive()?;
    assert_eq!(members(&rig)?, [bundle, other], "{:?}", rig.kinds()?);
    let leave = |n: u64| rig.svc()?.triage_unbundle("demo", bundle, &[n], None, None, "test");

    rig.edit_batches(|b| b.phase = Phase::Landing)?;
    let refused = leave(two).err().map_or_default(|e| e.to_string());
    assert!(refused.contains("being merged"), "{refused}");
    rig.edit_batches(|b| b.phase = Phase::Checking)?;
    leave(two)?;

    let actions = rig.drive_times(4)?;
    assert!(!rig.files()?.contains("bundle.txt"), "{actions:?}");
    assert_eq!(rig.entry(bundle)?.stage, IssueStage::Fix, "{actions:?}");
    assert_eq!(rig.entry(other)?.stage, IssueStage::Merged, "{actions:?}");
    let left = rig.svc()?.with_store(|s| s.bundle_members("demo", bundle))?;
    assert_eq!(left.iter().map(|m| m.issue).collect::<Vec<_>>(), [one]);
    Ok(())
}

#[test]
fn a_batch_waits_and_is_not_undone_while_the_names_file_cannot_be_used() -> Result<()> {
    let mut rig = Rig::new(Some(4), GATE)?;
    let file = rig.dir.join("names.txt");
    std::fs::write(&file, "Hooli\n")?;
    let mode = |mode| std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(mode));
    mode(0o600)?;
    let breaks = format!("[ -f fixed ] || chmod 644 '{}'", file.display());
    let repo = rig.repo_mut()?;
    repo.private_names_files = vec![file.clone()];
    repo.check_cmd = Some(breaks);
    rig.restart()?;
    let issues = [rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?];
    rig.drive_times(3)?;
    assert_eq!(rig.count("batch-dissolved")?, 0);
    assert!(rig.merged_prs()?.is_empty() && !rig.no_batch_left()?);
    mode(0o600)?;
    rig.drive_times(3)?;
    rig.assert_landed(&issues)
}

#[test]
fn a_member_that_does_part_of_its_issue_lands_and_leaves_it_open() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let (whole, part) = (rig.reviewed("a.txt", "a")?, rig.reviewed("b.txt", "b")?);
    let pr = rig.member_pr(part)?.number;
    rig.host.fake.edit_pr(pr, None, Some(&format!("Refs #{part}")))?;
    rig.drive_times(3)?;
    rig.assert_landed(&[whole])?;
    assert_eq!(rig.entry(part)?.stage, IssueStage::Merged);
    assert_eq!(rig.host.fake.get_issue(part)?.state, "open");
    let (told, body) = rig.host.fake.with_state(|s| {
        let told = |n: u64| {
            s.comments
                .iter()
                .filter(|(i, c)| *i == n && c.contains("still to do"))
                .count()
        };
        let batch = s.prs.values().find(|p| p.title.starts_with("batch: "));
        ((told(whole), told(part)), batch.map(|p| p.body.clone()))
    })?;
    assert_eq!(told, (0, 1));
    let closing = body.map(|b| crate::records::pr_match::closing_issues(&b));
    assert_eq!(closing, Some(vec![whole]), "the host may close what the batch PR names");
    assert!(rig.no_batch_left()?);
    Ok(())
}

#[test]
fn issue_360_a_paused_pr_joins_no_batch() -> Result<()> {
    let rig = Rig::new(Some(4), GATE)?;
    let clean = [rig.reviewed("one.txt", "\n")?, rig.reviewed("two.txt", "\n")?];
    let paused = rig.reviewed("three.txt", "\n")?;
    rig.svc()?.with_store(|s| {
        let mut e = s.queue_get("demo", paused)?.ok_or_else(|| anyhow!("no entry"))?;
        let failed = LaneError {
            error: "no space left".into(),
            tries: 1,
            pause_secs: 300,
            retry_at: Store::now_ts() + 300,
        };
        e.workflow.lane_errors.insert(LaneStep::Worktree, failed);
        s.queue_upsert(&e)
    })?;
    rig.drive()?;
    assert_eq!(members(&rig)?, clean, "{:?}", rig.kinds()?);
    Ok(())
}
