const LOOKING: [&str; 12] = [
    "checking",
    "comparing",
    "confirming",
    "examining",
    "inspecting",
    "looking",
    "reading",
    "reviewing",
    "searching",
    "tracing",
    "verifying",
    "waiting",
];
const TRYING: [&str; 2] = ["running", "testing"];
const TO_LOOK: [&str; 13] = [
    "check", "compare", "confirm", "examine", "inspect", "look", "read", "review", "run", "search", "test", "trace",
    "verify",
];
const WILL: [&str; 5] = ["i'll", "i will", "i'm going to", "i am going to", "let me"];
const AM: [&str; 2] = ["i'm", "i am"];
const SOON: [&str; 2] = ["now", "next"];
const LINKS: [&str; 6] = ["and", "then", "now", "next", "first", "also"];
const REVIEW_WORDS: [&str; 34] = [
    "a",
    "acceptance",
    "again",
    "all",
    "and",
    "at",
    "branch",
    "change",
    "changes",
    "checkout",
    "code",
    "criteria",
    "diff",
    "files",
    "first",
    "for",
    "full",
    "head",
    "in",
    "issue",
    "its",
    "new",
    "next",
    "now",
    "of",
    "on",
    "pr",
    "suite",
    "targeted",
    "test",
    "tests",
    "the",
    "through",
    "whole",
];

fn after_word<'a>(text: &'a str, words: &[&str]) -> Option<&'a str> {
    words.iter().find_map(|word| {
        let rest = text.strip_prefix(word)?;
        (!rest.starts_with(char::is_alphanumeric)).then(|| rest.trim_start())
    })
}

fn after_links(mut text: &str) -> &str {
    while let Some(rest) = after_word(text, &LINKS) {
        text = rest;
    }
    text
}

fn is_review_work(text: &str) -> bool {
    text.split_whitespace().all(|word| REVIEW_WORDS.contains(&word))
}

fn announces(part: &str) -> bool {
    let what = after_links(part);
    if let Some(rest) = after_word(what, &WILL) {
        return after_word(after_links(rest), &TO_LOOK).is_some();
    }
    let looks = |text| after_word(text, &LOOKING);
    let tries = |text| after_word(text, &TRYING);
    if let Some(rest) = after_word(what, &AM).map(after_links) {
        return looks(rest).or_else(|| tries(rest)).is_some();
    }
    let is_next =
        after_word(part, &SOON).is_some() || part.split_whitespace().last().is_some_and(|w| SOON.contains(&w));
    looks(what).is_some_and(|rest| is_next || is_review_work(rest)) || tries(what).is_some_and(is_review_work)
}

fn sentence_is_progress(sentence: &str) -> bool {
    let sentence = sentence.replace(" and ", ",").replace(" but ", ",");
    let mut parts = sentence.split(',').map(str::trim).filter(|part| !part.is_empty());
    let first = parts.next().unwrap_or_default();
    let plans = after_word(after_links(first), &WILL).is_some();
    announces(first)
        && parts.all(|part| {
            announces(part) || is_review_work(part) || (plans && after_word(after_links(part), &TO_LOOK).is_some())
        })
}

pub(super) fn is_progress(message: &str) -> bool {
    let message = message.to_lowercase().replace('’', "'");
    let message = message.replace(". ", "\n").replace(": ", "\n");
    message
        .split(['!', '?', ';', '—', '–', '…', '\n'])
        .map(|sentence| sentence.trim_matches([' ', '\t', '\r', '.', ':']))
        .filter(|sentence| !sentence.is_empty())
        .all(sentence_is_progress)
}
