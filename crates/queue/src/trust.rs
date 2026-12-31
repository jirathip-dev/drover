use crate::config::RepoConfig;
use crate::model::{HostPr, ProviderKind, QueueEntry};
use crate::records::pr_match::default_impl_branch;

#[must_use]
pub(crate) fn is_author_trusted(cfg: &RepoConfig, author: Option<&str>, extra_trusted: &[String]) -> bool {
    let is_anvil = cfg.provider == ProviderKind::Anvil;
    if is_anvil && cfg.remote.trusted_authors.is_empty() && extra_trusted.is_empty() {
        return true;
    }
    let Some(raw) = author.map(str::trim).filter(|s| !s.is_empty()) else {
        return is_anvil;
    };
    let is_anvil_name = raw.eq_ignore_ascii_case("drover") || raw.eq_ignore_ascii_case("owner");
    if is_anvil && is_anvil_name {
        return true;
    }
    if !cfg.agent.is_empty() && raw.eq_ignore_ascii_case(&cfg.agent) {
        return true;
    }
    if let Some((slug_owner, _)) = cfg.slug.split_once('/') {
        if !slug_owner.is_empty() && raw.eq_ignore_ascii_case(slug_owner) {
            return true;
        }
    }
    cfg.remote
        .trusted_authors
        .iter()
        .chain(extra_trusted.iter())
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|allowed| raw.eq_ignore_ascii_case(allowed))
}

#[must_use]
pub(crate) fn is_pr_trusted(cfg: &RepoConfig, entry: &QueueEntry, pr: &HostPr, extra_trusted: &[String]) -> bool {
    let is_from_drover = pr.own_login || cfg.provider == ProviderKind::Anvil;
    entry.pr_number == Some(pr.number)
        || (is_from_drover && pr.head_branch == default_impl_branch(entry))
        || is_author_trusted(cfg, pr.author.as_deref(), extra_trusted)
}

pub(crate) fn strangers_pr<'a>(
    cfg: &RepoConfig,
    entry: &QueueEntry,
    branch: &str,
    prs: &'a [HostPr],
    extra_trusted: &[String],
) -> Option<&'a HostPr> {
    let on_branch = |pr: &&HostPr| pr.state.eq_ignore_ascii_case("open") && pr.same_repo && pr.head_branch == branch;
    if prs
        .iter()
        .filter(on_branch)
        .any(|pr| entry.pr_number == Some(pr.number))
    {
        return None;
    }
    prs.iter()
        .filter(on_branch)
        .find(|pr| !entry.workflow.declined_prs.contains(&pr.number) && !is_pr_trusted(cfg, entry, pr, extra_trusted))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn github_cfg() -> RepoConfig {
        RepoConfig {
            provider: ProviderKind::Github,
            slug: "alice/shed".into(),
            remote: crate::config::RemoteHostConfig {
                trusted_authors: vec!["bob".into()],
                ..crate::config::RemoteHostConfig::default()
            },
            ..RepoConfig::default()
        }
    }

    #[test]
    fn remote_repo_quarantines_untrusted_authors() {
        let cfg = github_cfg();
        assert!(is_author_trusted(&cfg, Some("alice"), &[]));
        assert!(is_author_trusted(&cfg, Some("bob"), &[]));
        assert!(is_author_trusted(&cfg, Some("carol"), &["carol".into()]));
        assert!(!is_author_trusted(&cfg, Some("stranger"), &[]));
        assert!(!is_author_trusted(&cfg, None, &[]));
        for provider in [
            ProviderKind::Github,
            ProviderKind::Azure,
            ProviderKind::Forgejo,
            ProviderKind::Anvil,
        ] {
            let cfg = RepoConfig {
                provider,
                ..cfg.clone()
            };
            for name in ["drover", "Owner"] {
                let trusted = is_author_trusted(&cfg, Some(name), &[]);
                assert_eq!(trusted, provider == ProviderKind::Anvil, "{name} on {provider:?}");
            }
        }
    }

    #[test]
    fn only_anvil_trusts_unlisted_or_missing_authors() {
        for provider in [
            ProviderKind::Github,
            ProviderKind::Azure,
            ProviderKind::Forgejo,
            ProviderKind::Anvil,
        ] {
            let is_anvil = provider == ProviderKind::Anvil;
            let open = RepoConfig {
                provider,
                slug: "alice/shed".into(),
                ..RepoConfig::default()
            };
            let listed = RepoConfig {
                provider,
                ..github_cfg()
            };
            for (cfg, author) in [
                (&open, Some("stranger")),
                (&open, None),
                (&open, Some(" ")),
                (&listed, None),
                (&listed, Some(" ")),
            ] {
                let trusted = is_author_trusted(cfg, author, &[]);
                assert_eq!(trusted, is_anvil, "{author:?} on {provider:?}");
            }
            assert!(!is_author_trusted(&listed, Some("stranger"), &[]), "{provider:?}");
            assert!(is_author_trusted(&open, Some("alice"), &[]), "{provider:?}");
        }
    }
}
