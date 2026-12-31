use super::filing::{named_repo, Fleet};
use super::list_item;
use crate::config::{scrub_names, RepoConfig};
use crate::tracker_text::is_public;
use anyhow::Result;
use std::cmp::Reverse;

const MASKED: &str = "***";

enum Name {
    Anywhere(String),
    WholeWord(String),
}

impl Name {
    fn text(&self) -> &str {
        match self {
            Self::Anywhere(name) | Self::WholeWord(name) => name.trim(),
        }
    }
}

pub(super) struct Mask(Vec<Name>);

impl Mask {
    pub(super) fn new((repo, cfg): (&str, &RepoConfig), fleet: Fleet<'_>, said: &str) -> Result<Self> {
        let mut names: Vec<Name> = cfg.names_to_scrub()?.into_iter().map(Name::Anywhere).collect();
        if is_public(cfg) {
            let own = format!("{repo} {}", cfg.slug);
            let others = fleet.repos.into_iter().flatten();
            let private = others.filter(|(other, there)| other.as_str() != repo && !is_public(there));
            for (other, there) in private {
                let hidden = names_of(other, there, said)?.into_iter();
                names.extend(hidden.filter(|name| !has_word(&own, name.text())));
            }
        }
        names.retain(|name| !name.text().is_empty());
        names.sort_by_key(|name| Reverse(name.text().len()));
        Ok(Self(names))
    }

    pub(super) fn apply(&self, text: &str) -> String {
        self.0.iter().fold(text.to_string(), |text, name| match name {
            Name::Anywhere(name) => scrub_names(&text, std::slice::from_ref(name)),
            Name::WholeWord(name) => without_word(&text, name),
        })
    }
}

fn names_of(repo: &str, cfg: &RepoConfig, said: &str) -> Result<Vec<Name>> {
    let private = cfg.names_to_scrub()?.into_iter().map(Name::Anywhere);
    let mut names: Vec<Name> = private.chain([Name::WholeWord(cfg.slug.clone())]).collect();
    let is_it = |name: &str| name.eq_ignore_ascii_case(repo) || name.eq_ignore_ascii_case(&cfg.slug);
    let proposed = said.lines().filter_map(list_item).filter_map(named_repo);
    if proposed.into_iter().any(|(name, _)| is_it(name)) {
        let short = cfg.slug.rsplit('/').next().unwrap_or_default();
        names.extend([repo, short].map(|name| Name::WholeWord(name.to_string())));
    }
    Ok(names)
}

fn has_word(text: &str, word: &str) -> bool {
    without_word(text, word) != text
}

fn without_word(text: &str, word: &str) -> String {
    let (lower, word) = (text.to_ascii_lowercase(), word.to_ascii_lowercase());
    let mut safe = String::with_capacity(text.len());
    let mut from = 0_usize;
    for (at, hit) in lower.match_indices(&word) {
        let end = at.saturating_add(hit.len());
        let before = text.get(..at).and_then(|t| t.chars().next_back());
        let after = text.get(end..).and_then(|t| t.chars().next());
        if [before, after].into_iter().flatten().any(char::is_alphanumeric) {
            continue;
        }
        safe.push_str(text.get(from..at).unwrap_or_default());
        safe.push_str(MASKED);
        from = end;
    }
    safe.push_str(text.get(from..).unwrap_or_default());
    safe
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderKind::{self, Anvil, Github};
    use anyhow::Context as _;

    fn masked(home: ProviderKind, said: &str) -> Result<String> {
        let repos = [
            ("web", home, "acme/web", vec!["Globex"]),
            ("app", Anvil, "initech/app-core", vec!["Initech", "App Labs"]),
            ("acme", Anvil, "acme/hq", vec![]),
            ("lib", Github, "acme/lib", vec!["Hooli"]),
        ];
        let repos = repos.map(|(repo, provider, slug, names)| {
            let cfg = RepoConfig {
                provider,
                slug: slug.into(),
                private_names: names.into_iter().map(Into::into).collect(),
                ..RepoConfig::default()
            };
            (repo.to_string(), cfg)
        });
        let repos = repos.into();
        let fleet = Fleet {
            repos: Some(&repos),
            ..Fleet::default()
        };
        let web = repos.get("web").context("no web repo")?;
        Ok(Mask::new(("web", web), fleet, said)?.apply(said))
    }

    #[test]
    fn bug_197_a_public_repo_hides_a_private_repo_and_its_plain_name_only_with_a_proposal() -> Result<()> {
        let said = "The app of App Labs is happy, see INITECH/app-core and app_core.\n- App: Fix it :: In app-core.";
        let shown = "The *** of *** is happy, see *** and ***_core.\n- ***: Fix it :: In ***.";
        assert_eq!(masked(Github, said)?, shown);
        assert_eq!(masked(Anvil, said)?, said);
        let said =
            "The app is by Initech (initech/app-core) for Globex.\n- lib: Fix :: Hooli asks.\n- acme: Go :: Now.";
        let shown = "The app is by *** (***) for ***.\n- lib: Fix :: Hooli asks.\n- acme: Go :: Now.";
        assert_eq!(masked(Github, said)?, shown);
        Ok(())
    }
}
