use serde::{Deserialize, Serialize};

/// The `waiting` text of an issue that `max_in_flight` holds.
pub const CAP_WAIT: &str = "in-flight cap reached";

/// The places of one repo under `max_in_flight`, and the limit that `auto_recovery` makes of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlight {
    pub in_flight: usize,
    pub effective_cap: usize,
    pub configured_cap: usize,
    pub recovery_active: bool,
    /// The issues that failed again and again, for which `auto_recovery` holds new starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_issues: Vec<u64>,
}

impl InFlight {
    /// The limit with `failing` issues for which `auto_recovery` is on, or `None` while it is off.
    #[must_use]
    pub fn new(in_flight: usize, configured_cap: usize, effective_cap: usize, failing: Option<Vec<u64>>) -> Self {
        Self {
            in_flight,
            effective_cap,
            configured_cap,
            recovery_active: failing.is_some(),
            recovery_issues: failing.unwrap_or_default(),
        }
    }

    #[must_use]
    pub fn is_full(&self) -> bool {
        self.in_flight >= self.effective_cap
    }

    /// Whether only `auto_recovery` holds new starts, because `max_in_flight` itself has a free place.
    #[must_use]
    pub fn only_recovery_holds(&self) -> bool {
        self.recovery_active && self.is_full() && self.in_flight < self.configured_cap
    }

    /// Why a full repo starts no new issue. It names every limit that holds.
    #[must_use]
    pub fn wait_reason(&self) -> String {
        if self.only_recovery_holds() {
            self.recovery_reason()
        } else if self.recovery_active {
            format!("{CAP_WAIT}; {}", self.recovery_reason())
        } else {
            CAP_WAIT.into()
        }
    }

    #[must_use]
    pub fn recovery_reason(&self) -> String {
        let issues = self.recovery_list(", ");
        format!("auto_recovery holds new starts until fewer than two of {issues} keep failing")
    }

    /// The brake as the status line shows it, empty while it is off.
    #[must_use]
    pub fn recovery_tag(&self) -> String {
        if self.recovery_active {
            format!(" auto_recovery={}", self.recovery_list(","))
        } else {
            String::new()
        }
    }

    fn recovery_list(&self, between: &str) -> String {
        let issues: Vec<String> = self.recovery_issues.iter().map(|n| format!("#{n}")).collect();
        issues.join(between)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn issue_541_the_reason_and_the_status_line_name_every_limit_that_holds() {
        let brake = "auto_recovery holds new starts until fewer than two of #5, #7 keep failing";
        let (cap, both) = ("in-flight cap reached", format!("in-flight cap reached; {brake}"));
        for (now, limit, failing, full, alone, reason) in [
            (3, 4, false, false, false, cap),
            (4, 4, false, true, false, cap),
            (2, 3, true, false, false, &both),
            (3, 3, true, true, true, brake),
            (4, 4, true, true, false, &both),
        ] {
            let limit = super::InFlight::new(now, 4, limit, failing.then(|| vec![5, 7]));
            assert_eq!(
                (limit.is_full(), limit.only_recovery_holds()),
                (full, alone),
                "{limit:?}"
            );
            assert_eq!(limit.wait_reason(), reason);
            assert_eq!(limit.recovery_tag(), if failing { " auto_recovery=#5,#7" } else { "" });
        }
    }
}
