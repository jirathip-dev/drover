use super::cloud::MASK;
use super::token::read_own_file;
use super::{expand_tilde, Config, RepoConfig};
use anyhow::{ensure, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

pub const PRIVATE_NAMES_ENV: &str = "DROVER_PRIVATE_NAMES";
const KEY: &str = "private_names_files";
const MIN_LEN: usize = 3;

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

fn longest_first(mut names: Vec<String>) -> Vec<String> {
    names.sort_by_key(|n| std::cmp::Reverse(n.trim().len()));
    names
}

fn scrub_or_withhold(text: &str, names: Result<Vec<String>>) -> String {
    match names {
        Ok(names) => scrub_names(text, &longest_first(names)),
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
        scrub_or_withhold(text, self.names_to_scrub())
    }

    /// `text` without private names, for something that leaves this host. Fails when a names file cannot be used.
    pub fn scrub_outgoing(&self, text: &str) -> Result<String> {
        Ok(scrub_names(text, &longest_first(self.names_to_scrub()?)))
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

impl Config {
    pub fn scrub_all(&self, text: &str) -> String {
        let names: Result<Vec<_>> = self.repo.values().map(RepoConfig::names_to_scrub).collect();
        scrub_or_withhold(text, names.map(|n| n.concat()))
    }
}

fn env_text(names: &[String]) -> String {
    let names = names.iter().map(|n| n.trim()).filter(|n| !n.is_empty());
    names.collect::<Vec<_>>().join("\n")
}

#[must_use]
pub fn scrub_names(text: &str, names: &[String]) -> String {
    let mut out = text.to_string();
    let folded = names.iter().any(|n| !n.is_ascii()).then(|| fold(text));
    for name in names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
        if name.is_ascii() {
            out = replace_ascii_ci(&out, name, MASK);
        } else if folded.as_ref().is_some_and(|text| text.contains(&fold(name))) {
            out = replace_folded(&out, name, MASK);
        }
    }
    out
}

fn fold_char(c: char) -> impl Iterator<Item = char> {
    c.to_lowercase()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
}

fn fold(text: &str) -> String {
    text.chars().flat_map(fold_char).collect()
}

fn replace_folded(hay: &str, needle: &str, with: &str) -> String {
    let (folded, needle) = (fold(hay), fold(needle));
    let mut hits = folded.match_indices(&needle).peekable();
    let mut out = String::with_capacity(hay.len());
    let (mut at, mut masked_to) = (0, 0);
    for c in hay.chars() {
        let end = at + fold_char(c).map(char::len_utf8).sum::<usize>();
        while let Some((start, hit)) = hits.next_if(|(start, _)| *start < end) {
            out.push_str(with);
            masked_to = start + hit.len();
        }
        if at >= masked_to {
            out.push(c);
        }
        at = end;
    }
    out
}

fn replace_ascii_ci(hay: &str, needle: &str, with: &str) -> String {
    let (lower_hay, lower_needle) = (hay.to_ascii_lowercase(), needle.to_ascii_lowercase());
    let mut out = String::with_capacity(hay.len());
    let mut last = 0;
    for (idx, m) in lower_hay.match_indices(&lower_needle) {
        if let Some(kept) = hay.get(last..idx) {
            out.push_str(kept);
        }
        out.push_str(with);
        last = idx + m.len();
    }
    if let Some(rest) = hay.get(last..) {
        out.push_str(rest);
    }
    out
}

#[cfg(test)]
mod tests;
