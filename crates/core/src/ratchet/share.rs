//! Each job's whole goal and an idea's share of it (ADR §5 "aim for the moon", amendment 2026-12-16).
//!
//! The whole goal of a speed job is 100x, reached by one idea alone or with the companion ideas it names (their
//! speedups multiply). 10x is only the threshold for queuing an idea ahead of the rest.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// The ratchet jobs drover knows. Each job's slice (S4–S8) adds its job file and prompt.
pub(crate) const RATCHET_JOBS: [&str; 5] = ["speed-app", "speed-build", "shrink", "bug-tests", "invariants"];

/// What a job's goal is measured in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Goal {
    /// 100x faster (speed-app, speed-build).
    Times,
    /// Half the code (shrink).
    Percent,
    /// Every fixed bug covered, every invariant proven (bug-tests, invariants).
    All,
}

/// The whole speed goal: 100x.
pub(crate) const WHOLE_TIMES: f64 = 100.0;
/// A speed idea at or past this is queued ahead of the rest (it is not the whole goal on its own).
pub(crate) const AHEAD_TIMES: f64 = 10.0;
/// The whole shrink goal: half the code.
pub(crate) const WHOLE_PERCENT: f64 = 50.0;

impl Goal {
    /// The goal of ratchet job `job`, or `None` for a job that is not one.
    pub(crate) fn of(job: &str) -> Option<Self> {
        match job {
            "speed-app" | "speed-build" => Some(Self::Times),
            "shrink" => Some(Self::Percent),
            "bug-tests" | "invariants" => Some(Self::All),
            _ => None,
        }
    }

    /// The whole goal in words, as prompts and refusals say it.
    pub(crate) fn whole(self) -> &'static str {
        match self {
            Self::Times => "100x",
            Self::Percent => "half the code (50%)",
            Self::All => "all",
        }
    }
}

/// `--share`: an idea's estimated share of its job's goal.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Share {
    /// Speed: `40x`.
    Times(f64),
    /// Shrink: `50%` of src lines.
    Percent(f64),
    /// Bug-tests, invariants: every bug / every invariant.
    All,
}

impl Share {
    /// Parse `40x`, `1.5x`, `50%` or `all`.
    pub(crate) fn parse(s: &str) -> Result<Self> {
        let t = s.trim().to_ascii_lowercase();
        let num = |n: &str| -> Result<f64> {
            match n.trim().parse::<f64>() {
                Ok(v) if v.is_finite() && v > 0.0 => Ok(v),
                _ => bail!("share `{s}`: `{n}` is not a positive number"),
            }
        };
        if t == "all" {
            Ok(Self::All)
        } else if let Some(n) = t.strip_suffix('x') {
            Ok(Self::Times(num(n)?))
        } else if let Some(n) = t.strip_suffix('%') {
            let p = num(n)?;
            if p > 100.0 {
                bail!("share `{s}`: more than 100% of the code");
            }
            Ok(Self::Percent(p))
        } else {
            bail!("share `{s}` must be `<n>x` (speed), `<n>%` (shrink) or `all` (bug-tests, invariants)")
        }
    }

    /// Whether this share is in `goal`'s unit.
    pub(crate) fn fits(self, goal: Goal) -> bool {
        matches!(
            (self, goal),
            (Self::Times(_), Goal::Times) | (Self::Percent(_), Goal::Percent) | (Self::All, Goal::All)
        )
    }

    /// The fraction of the whole goal (1.0 reaches it): `ln x / ln 100`, `p / 50`, or 1.
    pub(crate) fn fraction(self) -> f64 {
        match self {
            Self::Times(x) => (x.ln() / WHOLE_TIMES.ln()).max(0.0),
            Self::Percent(p) => p / WHOLE_PERCENT,
            Self::All => 1.0,
        }
    }

    /// Whether an idea of this share is queued ahead of every other idea: 10x or more, half the code, or all.
    pub(crate) fn ahead(self) -> bool {
        match self {
            Self::Times(x) => x >= AHEAD_TIMES,
            Self::Percent(p) => p >= WHOLE_PERCENT,
            Self::All => true,
        }
    }
}

impl fmt::Display for Share {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Times(x) => write!(f, "{x}x"),
            Self::Percent(p) => write!(f, "{p}%"),
            Self::All => f.write_str("all"),
        }
    }
}

/// Whether `shares` together reach `goal`'s whole goal: speedups multiply to 100x, shrink percentages add to 50%,
/// and any `all` reaches all. A share in another unit counts for nothing.
pub(crate) fn reaches_goal(goal: Goal, shares: &[Share]) -> bool {
    match goal {
        Goal::Times => {
            let product: f64 = shares
                .iter()
                .map(|s| if let Share::Times(x) = s { *x } else { 1.0 })
                .product();
            product >= WHOLE_TIMES
        }
        Goal::Percent => {
            let sum: f64 = shares
                .iter()
                .map(|s| if let Share::Percent(p) = s { *p } else { 0.0 })
                .sum();
            sum >= WHOLE_PERCENT
        }
        Goal::All => shares.iter().any(|s| matches!(s, Share::All)),
    }
}

/// The queue order after placing ideas: the queue's idea entries (`share_of` returns their share) are re-sorted
/// among the places ideas hold, ahead ideas first, then the rest, each biggest share first (ties keep their
/// order). Other entries keep their places.
pub(crate) fn place(order: &[u64], share_of: impl Fn(u64) -> Option<Share>) -> Vec<u64> {
    let mut ideas: Vec<(usize, u64, Share)> = order
        .iter()
        .enumerate()
        .filter_map(|(i, n)| share_of(*n).map(|s| (i, *n, s)))
        .collect();
    let slots: Vec<usize> = ideas.iter().map(|(i, _, _)| *i).collect();
    ideas.sort_by(|(ia, _, a), (ib, _, b)| {
        b.ahead()
            .cmp(&a.ahead())
            .then(b.fraction().total_cmp(&a.fraction()))
            .then(ia.cmp(ib))
    });
    let mut out = order.to_vec();
    for (slot, (_, n, _)) in slots.iter().zip(ideas) {
        if let Some(cell) = out.get_mut(*slot) {
            *cell = n;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_40x_speed_idea_is_not_the_whole_goal_alone_but_is_with_companions_to_100x() -> Result<()> {
        let forty = Share::parse("40x")?;
        assert!(!reaches_goal(Goal::Times, &[forty]));
        assert!(reaches_goal(Goal::Times, &[forty, Share::parse("3x")?]));
        assert!(!reaches_goal(Goal::Times, &[forty, Share::parse("2x")?]));
        assert!(reaches_goal(Goal::Times, &[Share::parse("100x")?]));
        // 10x queues ahead but is not the whole goal (RATCHET_AIM checks 100x, not 10x).
        assert!(Share::parse("10x")?.ahead() && !reaches_goal(Goal::Times, &[Share::parse("10x")?]));
        assert!(reaches_goal(
            Goal::Percent,
            &[Share::parse("30%")?, Share::parse("20%")?]
        ));
        assert!(!reaches_goal(Goal::Percent, &[Share::parse("49%")?]));
        assert!(reaches_goal(Goal::All, &[Share::All]));
        // A share in another unit counts for nothing.
        assert!(!reaches_goal(Goal::Times, &[Share::parse("90%")?]));
        Ok(())
    }

    #[test]
    fn shares_parse_and_fit_their_goal() -> Result<()> {
        assert_eq!(Share::parse(" 40X ")?, Share::Times(40.0));
        assert_eq!(Share::parse("50%")?, Share::Percent(50.0));
        assert_eq!(Share::parse("ALL")?, Share::All);
        for bad in ["", "x", "0x", "-3x", "120%", "fast"] {
            assert!(Share::parse(bad).is_err(), "{bad}");
        }
        assert!(Share::Times(3.0).fits(Goal::Times) && !Share::Times(3.0).fits(Goal::Percent));
        assert_eq!(Goal::of("speed-build"), Some(Goal::Times));
        assert_eq!(Goal::of("prune"), None);
        Ok(())
    }

    #[test]
    fn whole_goal_and_10x_ideas_queue_ahead_of_other_ideas_biggest_first() {
        // Queue: #1 (not an idea), #2 3x idea, #3 (not an idea), #4 1.5x idea, then new ideas #5 (40x) and #6 (all
        // of another job's goal) and #7 (200x).
        let share = |n: u64| match n {
            2 => Some(Share::Times(3.0)),
            4 => Some(Share::Times(1.5)),
            5 => Some(Share::Times(40.0)),
            6 => Some(Share::All),
            7 => Some(Share::Times(200.0)),
            _ => None,
        };
        let placed = place(&[1, 2, 3, 4, 5, 6, 7], share);
        assert_eq!(placed, vec![1, 7, 3, 6, 5, 2, 4]);
        // Small ideas alone keep share order and leave other entries alone.
        assert_eq!(place(&[1, 4, 2], share), vec![1, 2, 4]);
    }
}
