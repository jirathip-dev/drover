use anyhow::{bail, Result};
use drover_laws::queue::{place as laws_place, Rank, Slot};
use drover_laws::ratchet::{
    reaches_goal as laws_reaches_goal, share_ahead as laws_share_ahead, share_fits as laws_share_fits, GoalKind,
    ShareKind, WHOLE_PERCENT, WHOLE_TIMES,
};
use serde::{Deserialize, Serialize};
use std::fmt;

pub(crate) const RATCHET_JOBS: [&str; 5] = ["speed-app", "speed-build", "shrink", "bug-tests", "invariants"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Goal {
    Times,
    Percent,
    All,
}

impl Goal {
    fn kind(self) -> GoalKind {
        match self {
            Self::Times => GoalKind::Times,
            Self::Percent => GoalKind::Percent,
            Self::All => GoalKind::All,
        }
    }

    pub(crate) fn of(job: &str) -> Option<Self> {
        match job {
            "speed-app" | "speed-build" => Some(Self::Times),
            "shrink" => Some(Self::Percent),
            "bug-tests" | "invariants" => Some(Self::All),
            _ => None,
        }
    }

    pub(crate) fn whole(self) -> &'static str {
        match self {
            Self::Times => "100x",
            Self::Percent => "half the code (50%)",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Share {
    Times(f64),
    Percent(f64),
    All,
}

impl Share {
    fn kind(self) -> ShareKind {
        match self {
            Self::Times(x) => ShareKind::Times(x),
            Self::Percent(p) => ShareKind::Percent(p),
            Self::All => ShareKind::All,
        }
    }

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

    pub(crate) fn fits(self, goal: Goal) -> bool {
        laws_share_fits(self.kind(), goal.kind())
    }

    pub(crate) fn fraction(self) -> f64 {
        match self {
            Self::Times(x) => (x.ln() / WHOLE_TIMES.ln()).max(0.0),
            Self::Percent(p) => p / WHOLE_PERCENT,
            Self::All => 1.0,
        }
    }

    pub(crate) fn ahead(self) -> bool {
        laws_share_ahead(self.kind())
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

pub(crate) fn reaches_goal(goal: Goal, shares: &[Share]) -> bool {
    let kinds: Vec<ShareKind> = shares.iter().copied().map(Share::kind).collect();
    laws_reaches_goal(goal.kind(), &kinds)
}

pub(crate) fn place(order: &[u64], share_of: impl Fn(u64) -> Option<Share>) -> Vec<u64> {
    let mut slots: Vec<Slot> = order
        .iter()
        .map(|n| Slot {
            id: *n,
            rank: share_of(*n).map(|s| Rank {
                ahead: s.ahead(),
                fraction: s.fraction(),
            }),
        })
        .collect();
    laws_place(&mut slots);
    slots.into_iter().map(|s| s.id).collect()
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
        assert!(Share::parse("10x")?.ahead() && !reaches_goal(Goal::Times, &[Share::parse("10x")?]));
        assert!(reaches_goal(
            Goal::Percent,
            &[Share::parse("30%")?, Share::parse("20%")?]
        ));
        assert!(!reaches_goal(Goal::Percent, &[Share::parse("49%")?]));
        assert!(reaches_goal(Goal::All, &[Share::All]));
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
        assert_eq!(place(&[1, 4, 2], share), vec![1, 2, 4]);
    }
}
