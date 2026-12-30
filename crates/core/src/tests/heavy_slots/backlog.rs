use super::{park_initial_issues, retire_merged_lane, seed_heavy_pr, seed_queued_issue, Fleet, PrSeed};
use crate::config::RepoConfig;
use crate::heavy::HEAVY_WAIT;
use crate::model::IssueStage;
use anyhow::Result;

fn pilot(slots: usize, cap: usize, limit: u32) -> Result<Fleet> {
    let fleet = Fleet::build_custom(slots, Some(1), cap, Some("cargo test"), |r| {
        r.finish_prs_first = true;
        r.fast_path_max_bypasses = limit;
    })?;
    park_initial_issues(&fleet, &["app", "big", "web"])?;
    Ok(fleet)
}

#[test]
fn bounded_repairs_carry_across_real_build_grants_only() -> Result<()> {
    let fleet = pilot(1, 12, 2)?;
    let first = seed_queued_issue(&fleet, "app", 5)?;
    let second = seed_queued_issue(&fleet, "app", 6)?;
    let mut fixes = Vec::new();
    for pos in [10, 20, 30] {
        fixes.push(seed_heavy_pr(&fleet, "app", PrSeed::failing(pos, 3, &["shared.rs"]))?);
    }
    for (skip, repair) in (1..=2).zip(fixes.iter().take(2)) {
        fleet.drive()?;
        assert_eq!(fleet.entry("app", *repair)?.stage, IssueStage::Fix);
        fleet.drive()?;
        assert_eq!(fleet.entry("app", first)?.workflow.heavy_bypasses, skip);
        assert_eq!(fleet.entry("app", second)?.workflow.heavy_bypasses, 0);
        retire_merged_lane(&fleet, "app", *repair, &format!("drv-app-{repair}-fix"))?;
    }
    fleet.drive()?;
    assert_eq!(fleet.lane_names("app")?, [format!("drv-app-{first}-impl")]);
    assert_eq!(fleet.entry("app", first)?.workflow.heavy_bypasses, 0);
    assert_eq!(fleet.entry("app", second)?.waiting.as_deref(), Some(HEAVY_WAIT));
    Ok(())
}

#[test]
fn eligible_work_shares_available_capacity_without_reserving_a_slot() -> Result<()> {
    let fleet = pilot(4, 12, 2)?;
    let new = seed_queued_issue(&fleet, "app", 5)?;
    let later = seed_queued_issue(&fleet, "app", 6)?;
    for pos in [10, 20, 30, 40] {
        seed_heavy_pr(&fleet, "app", PrSeed::failing(pos, 2, &["common.rs"]))?;
    }
    fleet.drive()?;
    assert_eq!(fleet.events("spawn-fix")?, 3);
    assert_eq!(fleet.entry("app", new)?.stage, IssueStage::Impl);
    assert_eq!(fleet.entry("app", later)?.workflow.heavy_bypasses, 1);
    assert_eq!(fleet.svc.status()?.heavy.active, 4);
    Ok(())
}

#[test]
fn repo_cap_blockers_and_fleet_fairness_still_apply() -> Result<()> {
    let fleet = pilot(2, 2, 2)?;
    let fresh = seed_queued_issue(&fleet, "app", 5)?;
    let repair = seed_heavy_pr(&fleet, "app", PrSeed::failing(30, 2, &["src/app.rs"]))?;
    let held = seed_heavy_pr(
        &fleet,
        "app",
        PrSeed::failing(10, 1, &["docs.md"]).blocked(vec![repair]),
    )?;
    let other = seed_queued_issue(&fleet, "big", 20)?;
    fleet.drive()?;
    assert_eq!(fleet.entry("big", other)?.stage, IssueStage::Impl);
    assert_eq!(fleet.entry("app", repair)?.stage, IssueStage::Fix);
    assert_eq!(fleet.entry("app", held)?.waiting, Some(format!("blocked by #{repair}")));
    assert_eq!(
        fleet.entry("app", fresh)?.waiting.as_deref(),
        Some("in-flight cap reached")
    );
    assert_eq!(fleet.entry("app", fresh)?.workflow.heavy_bypasses, 0);
    Ok(())
}

#[test]
fn backlog_mode_requires_an_opt_in_and_a_positive_bypass_limit() -> Result<()> {
    assert!(!RepoConfig::default().finish_prs_first);
    let fleet = pilot(1, 8, 0)?;
    let new = seed_queued_issue(&fleet, "app", 10)?;
    seed_heavy_pr(&fleet, "app", PrSeed::failing(20, 3, &["src/shared.rs"]))?;
    fleet.drive()?;
    assert_eq!(fleet.entry("app", new)?.stage, IssueStage::Impl);
    assert_eq!(fleet.events("spawn-fix")?, 0);
    Ok(())
}

#[test]
fn accumulated_credit_does_not_override_recovery_or_overlap() -> Result<()> {
    let fleet = pilot(4, 12, 2)?;
    let new = seed_queued_issue(&fleet, "app", 5)?;
    let mut entry = fleet.entry("app", new)?;
    entry.workflow.heavy_bypasses = 2;
    fleet.svc.with_store_ro(|s| s.queue_upsert(&entry))??;
    let first = seed_heavy_pr(&fleet, "app", PrSeed::failing(20, 3, &["a.rs"]))?;
    let second = seed_heavy_pr(&fleet, "app", PrSeed::failing(30, 3, &["b.rs"]))?;
    let ahead = seed_heavy_pr(&fleet, "app", PrSeed::ready(35, 0, &["c.rs"]))?;
    let overlap = seed_heavy_pr(&fleet, "app", PrSeed::ready(40, 0, &["c.rs"]))?;
    for n in [first, second] {
        let mut repair = fleet.entry("app", n)?;
        repair.failed_heads = vec!["1".repeat(40), "2".repeat(40)];
        fleet.svc.with_store_ro(|s| s.queue_upsert(&repair))??;
    }
    let reports = fleet.svc.drive_now(Some("app"), "test")?;
    assert!(reports.iter().any(|r| r.recovery_active));
    assert_eq!(fleet.events("spawn-impl")?, 0);
    assert_eq!(fleet.events("spawn-fix")?, 2);
    assert_eq!(fleet.events("spawn-review")?, 0);
    fleet.svc.drive_now(Some("app"), "test")?;
    assert_eq!(fleet.events("spawn-review")?, 1);
    assert!(fleet
        .entry("app", overlap)?
        .waiting
        .is_some_and(|w| w.starts_with(&format!("held behind #{ahead} "))));
    Ok(())
}

#[test]
fn issue_148_no_heavy_lane_starts_while_shed_cannot_list_the_lanes() -> Result<()> {
    let fleet = Fleet::new(2)?;
    fleet.lanes.with_state(|s| s.fail_list = true)?;
    fleet.drive()?;
    let started: Vec<String> = fleet.lanes.with_state(|s| s.lanes.keys().cloned().collect())?;
    assert_eq!(started, ["drv-web-1-impl"]);
    Ok(())
}

#[test]
fn issue_507_the_plan_for_build_slots_also_lets_a_pr_pass_one_in_a_fix_lane() -> Result<()> {
    let fleet = Fleet::build_custom(2, Some(0), 12, Some("cargo test"), |r| {
        r.finish_prs_first = true;
        r.fast_path_max_bypasses = 2;
    })?;
    park_initial_issues(&fleet, &["app", "big", "web"])?;
    let in_repair = seed_heavy_pr(&fleet, "app", PrSeed::failing(20, 3, &["a.rs"]))?;
    let behind = seed_heavy_pr(&fleet, "app", PrSeed::ready(40, 0, &["a.rs"]))?;
    let blocked = seed_heavy_pr(&fleet, "app", PrSeed::ready(50, 0, &["a.rs"]).blocked(vec![in_repair]))?;
    fleet.drive()?;
    assert_eq!(fleet.entry("app", in_repair)?.stage, IssueStage::Fix);
    let to_check = seed_heavy_pr(&fleet, "app", PrSeed::ready(30, 0, &["b.rs"]))?;
    let done = fleet.drive()?;
    let place = |of: &str| done.iter().position(|a| a.starts_with(of));
    let review = place(&format!("app#{behind}: spawned review"));
    let check = place(&format!("app#{to_check}: PR #"));
    assert!(review.is_some() && review < check, "{done:?}");
    let waiting = fleet.entry("app", blocked)?.waiting;
    assert_eq!(waiting, Some(format!("blocked by #{in_repair}")));
    Ok(())
}
