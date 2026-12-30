use super::cloud::MASK;
use super::token::read_own_file;
use super::{expand_tilde, Config, ProviderKind, RepoConfig};
use anyhow::{anyhow, bail, ensure, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

pub const PRIVATE_NAMES_ENV: &str = "DROVER_PRIVATE_NAMES";
const KEY: &str = "private_names_files";
const MIN_LEN: usize = 3;
const WITHHELD: &str = "[text withheld: a file with private names cannot be used]";

static READ_BEFORE: Mutex<BTreeMap<PathBuf, BTreeSet<String>>> = Mutex::new(BTreeMap::new());

pub(super) fn validate(cfg: &Config) -> Result<()> {
    for (name, repo) in &cfg.repo {
        for file in &repo.private_names_files {
            ensure!(
                expand_tilde(file).is_absolute(),
                "repo.{name}.{KEY}: `{}` is not an absolute path",
                file.display()
            );
        }
    }
    Ok(())
}

fn read_names(file: &Path) -> Result<Vec<String>> {
    let raw = read_own_file(KEY, file)?;
    let mut names = Vec::new();
    for (at, line) in raw.trim_start_matches('\u{feff}').lines().enumerate() {
        let name = line.trim();
        if name.is_empty() || name.starts_with(['?', '#']) {
            continue;
        }
        let line = || format!("{KEY} {} line {}", file.display(), at + 1);
        ensure!(
            name.chars().count() >= MIN_LEN,
            "{}: a name needs at least {MIN_LEN} characters",
            line()
        );
        ensure!(
            !name.contains(char::is_control),
            "{}: a name holds a control character",
            line()
        );
        names.push(name.to_string());
    }
    ensure!(!names.is_empty(), "{KEY} {} holds no names", file.display());
    let mut before = READ_BEFORE.lock().unwrap_or_else(PoisonError::into_inner);
    before
        .entry(file.to_path_buf())
        .or_default()
        .extend(names.iter().cloned());
    Ok(names)
}

fn scrub_or_withhold(text: &str, names: Result<Vec<String>>) -> String {
    match names {
        Ok(names) => scrub_names(text, &names),
        Err(why) => format!("[text withheld: {why:#}]"),
    }
}

impl RepoConfig {
    /// The names in `private_names` and in every file of `private_names_files`, read now. Fails when a file cannot be used, so that this never means "no names".
    pub fn all_private_names(&self) -> Result<Vec<String>> {
        let mut names = self.private_names.clone();
        for file in &self.private_names_files {
            names.extend(read_names(file)?);
        }
        Ok(names)
    }

    /// Like `all_private_names`, also with those that Drover read from a file before.
    pub fn names_to_scrub(&self) -> Result<Vec<String>> {
        let mut names = self.all_private_names()?;
        let before = READ_BEFORE.lock().unwrap_or_else(PoisonError::into_inner);
        let taken_out = self.private_names_files.iter().filter_map(|file| before.get(file));
        names.extend(taken_out.flatten().cloned());
        Ok(names)
    }

    #[must_use]
    pub fn private_names_env(&self) -> String {
        env_text(&self.private_names)
    }

    pub fn lane_env(&self) -> Result<BTreeMap<String, String>> {
        let mut env = self.env.clone();
        let names = env_text(&self.all_private_names()?);
        if !names.is_empty() {
            env.insert(PRIVATE_NAMES_ENV.to_string(), names);
        }
        Ok(env)
    }

    /// `text` without private names, for an event or a log, also without those that Drover read from a file before and that are no longer in it: a running lane or check still has them. When a names file cannot be used, the reason takes the place of the text.
    #[must_use]
    pub fn scrub(&self, text: &str) -> String {
        self.scrub_with(text, &[])
    }

    /// Like `scrub`, also without `more`.
    #[must_use]
    pub fn scrub_with(&self, text: &str, more: &[String]) -> String {
        scrub_or_withhold(text, self.names_to_scrub().map(|names| [&names, more].concat()))
    }

    /// `text` without private names, for something that leaves this host. Fails when a names file cannot be used.
    pub fn scrub_outgoing(&self, text: &str) -> Result<String> {
        Ok(scrub_names(text, &self.names_to_scrub()?))
    }

    /// Whether everyone can read what Drover writes on the tracker of this repo. GitHub counts as public, every other host as private.
    #[must_use]
    pub fn has_public_tracker(&self) -> bool {
        self.provider == ProviderKind::Github
    }

    pub(crate) fn mask_for_tracker(&self, text: &str) -> Result<String> {
        Ok(scrub_names(text, &self.scanned_names()?))
    }

    /// Refuse what a person or an agent typed, as `(what it is, text)`, when the tracker is public and it holds a private name. The error names the place and not the name.
    pub fn refuse_typed_names<'a>(&self, typed: impl IntoIterator<Item = (&'a str, &'a str)>) -> Result<()> {
        if !self.has_public_tracker() {
            return Ok(());
        }
        let names = self.scanned_names()?;
        for (what, text) in typed {
            let hit = text
                .lines()
                .zip(1_usize..)
                .find(|(line, _)| scrub_names(line, &names) != *line);
            if let Some((_, at)) = hit {
                bail!(
                    "nothing was sent: line {at} of the {what} holds a private name of this repo, and its tracker is \
                     public. Write it without that name"
                );
            }
        }
        Ok(())
    }

    fn scanned_names(&self) -> Result<Vec<String>> {
        let names = self
            .all_private_names()
            .map_err(|why| anyhow!("nothing was sent to the public tracker: {why:#}"))?;
        Ok(names.into_iter().filter(|n| is_scanned(n)).collect())
    }

    pub fn holds_private_name(&self, text: &str) -> Result<bool> {
        let text = fold(text);
        let edge = |c: Option<char>| !c.is_some_and(char::is_alphanumeric);
        Ok(self
            .all_private_names()?
            .iter()
            .map(|n| fold(n.trim()))
            .filter(|n| !n.is_empty())
            .any(|name| {
                text.match_indices(&name).any(|(at, hit)| {
                    let (before, rest) = text.split_at(at);
                    let after = rest.strip_prefix(hit).unwrap_or_default();
                    edge(before.chars().next_back()) && edge(after.chars().next())
                })
            }))
    }
}

fn is_scanned(name: &str) -> bool {
    name.trim().len() >= MIN_LEN
}

/// Takes the private names of every repo out of a text for an outside service.
pub struct OutsideMask(Option<Vec<String>>);

impl OutsideMask {
    /// `text` without private names, or a fixed text when a names file cannot be used.
    #[must_use]
    pub fn apply(&self, text: &str) -> String {
        self.0
            .as_ref()
            .map_or_else(|| WITHHELD.into(), |names| scrub_names(text, names))
    }
}

impl Config {
    #[must_use]
    pub fn outside_mask(&self) -> OutsideMask {
        let names: Result<Vec<_>> = self.repo.values().map(RepoConfig::names_to_scrub).collect();
        OutsideMask(
            names
                .ok()
                .map(|n| n.concat().into_iter().filter(|n| is_scanned(n)).collect()),
        )
    }

    pub fn scrub_all(&self, text: &str) -> String {
        let names: Result<Vec<_>> = self.repo.values().map(RepoConfig::names_to_scrub).collect();
        scrub_or_withhold(text, names.map(|n| n.concat()))
    }
}

fn env_text(names: &[String]) -> String {
    let names = names.iter().map(|n| n.trim()).filter(|n| !n.is_empty());
    names.collect::<Vec<_>>().join("\n")
}

/// `text` without `names`, in any case. All of them are looked up in the original text, so that names that overlap leave nothing of each other.
#[must_use]
pub fn scrub_names(text: &str, names: &[String]) -> String {
    let lower = text.to_ascii_lowercase();
    let plain = text.is_ascii() && names.iter().all(|n| n.is_ascii());
    let folded = (!plain).then(|| Folded::of(text));
    let mut hits: Vec<Range<usize>> = Vec::new();
    for name in names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
        match &folded {
            Some(folded) => hits.extend(folded.all_of(name)),
            None => hits.extend(all_of(&lower, &name.to_ascii_lowercase())),
        }
    }
    hits.sort_by_key(|hit| hit.start);
    let mut out = String::with_capacity(text.len());
    let mut end = 0;
    for hit in hits {
        if hit.start >= end {
            out.push_str(text.get(end..hit.start).unwrap_or_default());
            out.push_str(MASK);
        }
        end = end.max(hit.end);
    }
    out.push_str(text.get(end..).unwrap_or_default());
    out
}

fn all_of<'a>(hay: &'a str, needle: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
    let first = needle.chars().next().map_or(1, char::len_utf8);
    let mut from = 0;
    std::iter::from_fn(move || {
        let at = from + hay.get(from..)?.find(needle)?;
        from = at + first;
        Some(at..at + needle.len())
    })
}

struct Folded {
    text: String,
    chars: Vec<(usize, Range<usize>)>,
}

impl Folded {
    fn of(original: &str) -> Self {
        let mut text = String::with_capacity(original.len());
        let mut chars = Vec::new();
        for (at, c) in original.char_indices() {
            text.extend(fold_char(c));
            chars.push((text.len(), at..at + c.len_utf8()));
        }
        Self { text, chars }
    }

    fn all_of(&self, name: &str) -> Vec<Range<usize>> {
        let place = |at: usize| self.chars.get(self.chars.partition_point(|(end, _)| *end <= at));
        all_of(&self.text, &fold(name))
            .filter_map(|hit| Some(place(hit.start)?.1.start..place(hit.end - 1)?.1.end))
            .collect()
    }
}

fn fold_char(c: char) -> impl Iterator<Item = char> {
    c.to_lowercase()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
}

fn fold(text: &str) -> String {
    text.chars().flat_map(fold_char).collect()
}

#[cfg(test)]
mod tests;
