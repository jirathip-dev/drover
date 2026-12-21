use super::prefix;
use crate::ratchet::{
    compare_metric, judge_summary, reaches_goal, share_ahead, share_fits, Better, GoalKind, MetricVerdict, ShareKind,
    AHEAD_TIMES, WHOLE_PERCENT,
};

#[cfg(not(feature = "deep"))]
const SHARES: usize = 3;
#[cfg(feature = "deep")]
const SHARES: usize = 6;

fn flip(v: MetricVerdict) -> MetricVerdict {
    match v {
        MetricVerdict::Better => MetricVerdict::Worse,
        MetricVerdict::Flat => MetricVerdict::Flat,
        MetricVerdict::Worse => MetricVerdict::Better,
    }
}

#[kani::proof]
fn ratchet_judge_never_accepts_worse_or_unlinked_flat_job() {
    let input: crate::ratchet::JudgeInput = kani::any();

    let out = judge_summary(input);

    if input.has_worse {
        assert!(out.refuse_worse);
        assert!(!out.accepted());
    } else {
        assert!(!out.refuse_worse);
    }

    if input.is_job_pr && !input.any_better && !input.valid_idea_link {
        assert!(out.refuse_flat);
        assert!(!out.accepted());
    } else {
        assert!(!out.refuse_flat);
    }

    assert!(out.accepted() == (!input.has_worse && (!input.is_job_pr || input.any_better || input.valid_idea_link)));
}

#[kani::proof]
fn ratchet_compare_fails_closed_and_is_symmetric_and_reflexive() {
    // Representative grid plus IEEE-754 non-finite sentinels so CBMC proves fail-closed,
    // reflexivity, monotonicity, and Better::Lower/Higher duality quickly without f64 blowup.
    let samples: [f64; 10] = [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        -100.0,
        -1.0,
        0.0,
        1.0,
        100.0,
        105.0,
        106.0,
    ];
    let bands: [f64; 6] = [f64::NAN, f64::INFINITY, -5.0, 0.0, 5.0, 25.0];

    let bi: usize = kani::any_where(|i| *i < samples.len());
    let hi: usize = kani::any_where(|i| *i < samples.len());
    let pi: usize = kani::any_where(|i| *i < bands.len());
    let better: Better = kani::any();

    let base = samples.get(bi).copied().unwrap_or(0.0);
    let head = samples.get(hi).copied().unwrap_or(0.0);
    let band = bands.get(pi).copied().unwrap_or(0.0);

    let v = compare_metric(base, head, band, better);

    if !base.is_finite() || !head.is_finite() || !band.is_finite() {
        assert!(v == MetricVerdict::Worse);
        return;
    }

    // Reflexivity: unchanged head is always Flat for finite inputs.
    assert!(compare_metric(base, base, band, better) == MetricVerdict::Flat);

    // Exact duality between Lower and Higher.
    let lower = compare_metric(base, head, band, Better::Lower);
    let higher = compare_metric(base, head, band, Better::Higher);
    assert!(higher == flip(lower));

    // Monotonicity: a larger head is never Better than a smaller head for Lower-is-better.
    let h2i: usize = kani::any_where(|i| *i < samples.len());
    let head2 = samples.get(h2i).copied().unwrap_or(0.0);
    if head2.is_finite() && head <= head2 {
        let lower2 = compare_metric(base, head2, band, Better::Lower);
        assert!(lower <= lower2);
    }
}

fn any_share() -> ShareKind {
    let vals: [f64; 6] = [1.0, 2.0, 10.0, 40.0, 50.0, 100.0];
    let vi: usize = kani::any_where(|i| *i < vals.len());
    let v = vals.get(vi).copied().unwrap_or(1.0);
    match kani::any::<u8>() {
        0 => ShareKind::Times(v),
        1 => ShareKind::Percent(v),
        _ => ShareKind::All,
    }
}

#[kani::proof]
#[cfg_attr(not(feature = "deep"), kani::unwind(5))]
#[cfg_attr(feature = "deep", kani::unwind(8))]
fn ratchet_goal_reachability_is_unit_safe_and_ahead_consistent() {
    let raw: [ShareKind; SHARES] = [(); SHARES].map(|()| any_share());
    let shares = prefix(&raw);
    let goal: GoalKind = kani::any();

    // Unit isolation: if no share fits `goal`, `reaches_goal` must be false.
    let mut any_fits = false;
    let mut any_all = false;
    let mut i = 0;
    while i < shares.len() {
        if let Some(s) = shares.get(i).copied() {
            if share_fits(s, goal) {
                any_fits = true;
            }
            if matches!(s, ShareKind::All) {
                any_all = true;
            }
            // Precedence law: `share_ahead` matches exact thresholds.
            match s {
                ShareKind::Times(x) => assert!(share_ahead(s) == (x >= AHEAD_TIMES)),
                ShareKind::Percent(p) => assert!(share_ahead(s) == (p >= WHOLE_PERCENT)),
                ShareKind::All => assert!(share_ahead(s)),
            }
        }
        i += 1;
    }

    let reached = reaches_goal(goal, shares);
    if !any_fits {
        assert!(!reached);
    }
    if goal == GoalKind::All {
        assert!(reached == any_all);
    }
}
