pub const BUNDLE_FILED_EVENT: &str = "triage-bundle";

pub const BUNDLE_IN_EVENT: &str = "bundled";

pub const BUNDLE_RETURNED_EVENT: &str = "bundle-returned";

pub const BUNDLE_CLOSED_EVENT: &str = "bundle-closed";

pub const ESCALATE_ASK_KIND: &str = "escalate";

/// The start of a lane that works on an issue.
pub const LANE_STARTS: [&str; 4] = ["spawn-impl", "spawn-fix", "cloud-fix-started", "spawn-architect"];

pub const CI_EDIT_ASK_KIND: &str = "ci-edit";

pub const INTAKE_ASK_KIND: &str = "mirror-intake";

pub const MIRROR_ASK_KIND: &str = "mirror-failing";

pub const INTAKE_WITHHELD: &str =
    "A GitHub issue is waiting for the owner. Its text comes from outside and is withheld from agents.";
