use crate::patterns::matches_private_name;
use crate::{LeakFinding, ScanReport};
use std::collections::BTreeSet;

pub(crate) const PRIVATE_IDENTITY: &str = "private-identity";
pub(crate) const ADVICE: &str = "`private-identity` counts authors whose name or email holds a private name. For new \
commits the owner sets another `user.name` and `user.email` in Git, and `git commit --amend --reset-author` or a rebase \
puts it on them. Older commits and tags need a rewrite of the history. Nobody can change who wrote an issue or a \
comment, so a name that may be public has to leave `private_names`";

/// Look for private names in who wrote something. One finding counts the hits at `location`, and never shows an identity.
#[must_use]
pub fn scan_identities<'a>(
    location: &str,
    people: impl IntoIterator<Item = &'a str>,
    private_names: &[String],
) -> ScanReport {
    let is_private = |who: &&str| {
        let lower = who.to_ascii_lowercase();
        private_names.iter().any(|name| matches_private_name(&lower, name))
    };
    let hits: Vec<&str> = people.into_iter().filter(is_private).collect();
    let different = hits.iter().collect::<BTreeSet<_>>().len();
    let findings = (different > 0).then(|| LeakFinding {
        kind: PRIVATE_IDENTITY.into(),
        location: format!("{location} ({} found, {different} different)", hits.len()),
        line: None,
    });
    ScanReport {
        findings: findings.into_iter().collect(),
    }
}
