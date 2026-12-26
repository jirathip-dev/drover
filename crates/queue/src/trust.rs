use crate::config::RepoConfig;
use crate::model::{HostPr, ProviderKind};

#[must_use]
pub(crate) fn is_author_trusted(cfg: &RepoConfig, author: Option<&str>, extra_trusted: &[String]) -> bool {
    let local_forge = matches!(cfg.provider, ProviderKind::Anvil | ProviderKind::Forgejo);
    if local_forge && cfg.remote.trusted_authors.is_empty() && extra_trusted.is_empty() {
        return true;
    }
    let Some(raw) = author.map(str::trim).filter(|s| !s.is_empty()) else {
        return local_forge;
    };
    let is_anvil_name = raw.eq_ignore_ascii_case("drover") || raw.eq_ignore_ascii_case("owner");
    if cfg.provider == ProviderKind::Anvil && is_anvil_name {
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
pub(crate) fn is_pr_author_trusted(
    cfg: &RepoConfig,
    pr: &HostPr,
    explicitly_adopted: bool,
    extra_trusted: &[String],
) -> bool {
    explicitly_adopted || is_author_trusted(cfg, pr.author.as_deref(), extra_trusted)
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
    fn anvil_trusts_by_default_unless_allowlist_configured() {
        let cfg = RepoConfig {
            provider: ProviderKind::Anvil,
            slug: "demo".into(),
            ..RepoConfig::default()
        };
        assert!(is_author_trusted(&cfg, Some("anyone"), &[]));
        assert!(is_author_trusted(&cfg, None, &[]));
    }
}
