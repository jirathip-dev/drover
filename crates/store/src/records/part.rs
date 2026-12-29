use super::pr_match::CLOSING_KEYWORDS;
use crate::model::HostPr;

const DENIALS: [&str; 9] = [
    "not",
    "no",
    "never",
    "cannot",
    "instead",
    "place",
    "than",
    "partly",
    "partially",
];

const HTML: [(&str, &str); 7] = [
    ("<!--", "-->"),
    ("<pre", "</pre>"),
    ("<code", "</code>"),
    ("<blockquote", "</blockquote>"),
    ("<q>", "</q>"),
    ("<del>", "</del>"),
    ("<s>", "</s>"),
];

const QUOTES: [(char, &[char]); 7] = [
    ('"', &['"']),
    ('\'', &['\'']),
    ('“', &['”']),
    ('„', &['“', '”']),
    ('‘', &['’']),
    ('«', &['»']),
    ('»', &['«']),
];

/// What a PR body says about issues, read for the repo whose web page is `home`.
#[derive(Debug, Clone, Copy)]
pub struct PrText<'a> {
    pub body: &'a str,
    pub home: &'a str,
}

impl<'a> PrText<'a> {
    #[must_use]
    pub fn of(pr: &'a HostPr) -> Self {
        Self {
            body: &pr.body,
            home: pr.url.rsplitn(3, '/').nth(2).unwrap_or(""),
        }
    }

    /// True when the body says it does only part of `issue`: `Refs #N` or `Part of #N`, and no closing word for it.
    #[must_use]
    pub fn does_part_of(self, issue: u64) -> bool {
        names(self.body, self.home, issue, Mark::Part) && !self.closes(issue)
    }

    /// True when the body names `issue` right after a closing word, as in `Fixes #N`, outside code and quotes.
    #[must_use]
    pub fn closes(self, issue: u64) -> bool {
        names(&own_words(self.body), self.home, issue, Mark::Done)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Part,
    Done,
}

impl Mark {
    fn said(self, before: &[String]) -> bool {
        match (self, before) {
            (Self::Part, [.., last]) if last == "refs" => true,
            (Self::Part, [.., first, last]) => first == "part" && last == "of",
            (Self::Done, [rest @ .., last]) => {
                let denied = |w: &String| DENIALS.contains(&w.as_str()) || w.ends_with("n't");
                CLOSING_KEYWORDS.contains(&last.as_str()) && !rest.iter().rev().take(2).any(denied)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
enum List {
    Off,
    After(bool),
    Joined(bool),
}

fn names(text: &str, home: &str, issue: u64, mark: Mark) -> bool {
    let (mut before, mut lead): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    let mut list = List::Off;
    for line in text.lines() {
        let start = line.trim_start();
        let (heading, item_text) = (is_heading(start), item_text(start));
        let item = item_text.is_some();
        if heading || item || start.is_empty() {
            (before, list) = (Vec::new(), List::Off);
        }
        if item && mark == Mark::Part {
            before.clone_from(&lead);
        }
        for word in item_text
            .unwrap_or(line)
            .replace(',', " , ")
            .replace(":#", ": #")
            .split_whitespace()
        {
            let found = issues_in(word, home);
            let plain = word.trim_matches(|c: char| !c.is_alphanumeric());
            if !found.is_empty() {
                let said = match list {
                    List::Joined(said) => said,
                    List::After(said) if mark == Mark::Part => said,
                    _ => mark.said(&before),
                };
                let mut own = found.iter().filter(|(n, _)| *n == issue).peekable();
                if said && own.peek().is_some() && own.all(|(_, local)| *local) {
                    return true;
                }
                before.clear();
                list = List::After(said);
            } else if matches!(word, "," | "&") || plain.eq_ignore_ascii_case("and") {
                if let List::After(said) = list {
                    list = List::Joined(said);
                }
            } else if !plain.is_empty() {
                before.push(plain.to_lowercase().replace('’', "'"));
                list = List::Off;
            } else if mark == Mark::Done {
                list = List::Off;
            }
            if ends_sentence(word) {
                (before, list) = (Vec::new(), List::Off);
            }
        }
        if !item && !start.is_empty() {
            let leads = line.trim_end_matches(['*', '_', ' ']).ends_with(':');
            lead = if leads { before.clone() } else { Vec::new() };
        }
        if heading {
            (before, list) = (Vec::new(), List::Off);
        }
    }
    false
}

fn is_heading(start: &str) -> bool {
    start.starts_with('#') && start.trim_start_matches('#').starts_with(' ')
}

fn item_text(start: &str) -> Option<&str> {
    let number = start.trim_start_matches(|c: char| c.is_ascii_digit());
    let marks: &[char] = if number.len() == start.len() {
        &['-', '*', '+']
    } else {
        &['.', ')']
    };
    number.strip_prefix(marks)?.strip_prefix([' ', '\t'])
}

fn issues_in(word: &str, home: &str) -> Vec<(u64, bool)> {
    let marks = word.match_indices('#').chain(word.match_indices("/issues/"));
    marks
        .filter_map(|(at, mark)| {
            let (before, rest) = (word.get(..at)?, word.get(at.saturating_add(mark.len())..)?);
            let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
            let whole = !after.starts_with(|c: char| c.is_alphanumeric() || c == '_') && !before.ends_with('&');
            let number = rest.strip_suffix(after)?.parse().ok().filter(|_| whole)?;
            Some((number, is_local(before, home)))
        })
        .collect()
}

fn is_local(before: &str, home: &str) -> bool {
    let named = |c: char| c.is_alphanumeric() || "._-/:~%".contains(c);
    let outside = before.trim_end_matches(named);
    let name = before.strip_prefix(outside).unwrap_or(before);
    let (home_host, home_path) = host_and_path(home);
    if name.contains("://") {
        let (host, path) = host_and_path(name);
        let same_host = host.eq_ignore_ascii_case(home_host) || is_loopback(host) || is_loopback(home_host);
        return same_host && !path.is_empty() && path.eq_ignore_ascii_case(home_path);
    }
    let name = name.rsplit(':').next().unwrap_or(name).trim_matches(['/', '.']);
    let short = home_path.rsplit('/').next().unwrap_or(home_path);
    name.is_empty()
        || outside.ends_with('#')
        || name.eq_ignore_ascii_case(home_path)
        || name.eq_ignore_ascii_case(short)
}

fn host_and_path(url: &str) -> (&str, &str) {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = path.trim_matches('/');
    (host, path.strip_prefix("api/v1/repos/").unwrap_or(path))
}

fn is_loopback(host: &str) -> bool {
    let name = host.split_once(':').map_or(host, |(name, _)| name);
    matches!(name, "127.0.0.1" | "localhost")
}

fn ends_sentence(word: &str) -> bool {
    word.trim_end_matches(['*', '_', '`', '"', '\'', ')', ']'])
        .ends_with(['.', ';', '!', '?'])
}

fn own_words(body: &str) -> String {
    let mut out = String::new();
    let mut fence: Option<(char, usize)> = None;
    let (mut quoted, mut in_item) = (false, false);
    for line in body.lines() {
        let whole = line.trim_start();
        let item = item_text(whole);
        let start = item.map_or(whole, str::trim_start);
        if let Some((mark, size)) = fence {
            let ends = fence_at(whole).is_some_and(|(m, n, rest)| m == mark && n >= size && rest.trim().is_empty());
            fence = fence.filter(|_| !ends);
        } else if let Some((mark, size, _)) = fence_at(start) {
            fence = Some((mark, size));
            quoted = false;
        } else {
            in_item = item.is_some() || in_item && !whole.is_empty();
            let new_block = item.is_some() || whole.is_empty() || is_heading(whole);
            quoted = start.starts_with('>') || quoted && !new_block;
            if !quoted && (in_item || indent(line) < 4) {
                out.push_str(line);
            }
        }
        out.push('\n');
    }
    without_spans(&out)
}

fn indent(line: &str) -> usize {
    let blank = line.chars().take_while(|c| c.is_whitespace());
    blank.map(|c| if c == '\t' { 4 } else { 1 }).sum()
}

fn run_of(text: &str, mark: char) -> usize {
    text.len().saturating_sub(text.trim_start_matches(mark).len())
}

fn fence_at(start: &str) -> Option<(char, usize, &str)> {
    let mark = start.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let size = run_of(start, mark);
    let rest = start.get(size..)?;
    (size >= 3 && !(mark == '`' && rest.contains('`'))).then_some((mark, size, rest))
}

fn without_spans(text: &str) -> String {
    let (mut out, mut rest, mut last) = (String::new(), text, ' ');
    while let Some(first) = rest.chars().next() {
        let span = span_len(rest, first, last);
        let plain = if first == '`' {
            run_of(rest, first)
        } else {
            first.len_utf8()
        };
        let (head, tail) = rest.split_at(span.unwrap_or(plain));
        out.push_str(if span.is_some() { " code " } else { head });
        last = if span.is_some() { ' ' } else { first };
        rest = tail;
    }
    out
}

fn span_len(rest: &str, first: char, last: char) -> Option<usize> {
    let block = || rest.split("\n\n").next().unwrap_or(rest);
    match first {
        '<' => {
            let opens = |tag: &str| rest.get(..tag.len()).is_some_and(|t| t.eq_ignore_ascii_case(tag));
            let (_, close) = HTML.iter().find(|(open, _)| opens(open))?;
            let at = rest.to_ascii_lowercase().find(close)?;
            Some(at.saturating_add(close.len()))
        }
        '`' => {
            let (block, size) = (block(), run_of(rest, first));
            let mut at = size;
            loop {
                at = at.saturating_add(block.get(at..)?.find('`')?);
                let run = run_of(block.get(at..)?, '`');
                at = at.saturating_add(run);
                if run == size {
                    return Some(at);
                }
            }
        }
        '~' => {
            let struck = block().strip_prefix("~~")?.find("~~")?;
            Some(struck.saturating_add(4))
        }
        _ => {
            let (_, closers) = QUOTES
                .iter()
                .find(|(open, _)| *open == first && !last.is_alphanumeric())?;
            let mut chars = block().char_indices().skip(1).peekable();
            while let Some((at, c)) = chars.next() {
                let in_word = chars.peek().is_some_and(|(_, next)| next.is_alphanumeric());
                if closers.contains(&c) && !in_word {
                    return Some(at.saturating_add(c.len_utf8()));
                }
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PrText;
    use crate::model::HostPr;

    const HOME: &str = "http://127.0.0.1:7781/demo";

    fn does_part_of(body: &str, home: &str) -> bool {
        PrText { body, home }.does_part_of(4)
    }

    #[test]
    fn refs_or_part_of_without_a_closing_word_is_part_of_the_issue() {
        for body in [
            "Refs #4",
            "refs: #4",
            "**Refs #4**",
            "Refs [#4](http://127.0.0.1:7781/demo/issues/4)",
            "Refs http://localhost:7781/demo/issues/4",
            "Part of demo#4.",
            "Part\nof #4",
            "Refs #12, #13 and #4",
            "Refs #12 #4",
            "Refs #12/#4",
            "Refs:\n- #12\n- #4",
            "**Refs:**\n\n1. #4",
            "Part of #4. This does **not** finish it",
            "Refs #4\nFixes the bug of #4",
            "Refs #4: leaves it open for the rest, merging does not close it",
            "Refs #4. Merging does not close #4.",
            "Refs #4. It does not close #3 and #4.",
            "Refs #4. It doesn't yet fix #4, and it doesn’t close #4.",
            "Refs #4. Partly fixes #4.",
            "Refs #4 instead of Fixes #4, as the review asked",
            "Refs #4 in place of Fixes #4",
            "Refs #4 rather than fixes #4",
            "Fixes #3\nRefs #4",
            "Fixes #3. Refs #4 and #5",
            "Fixes #40\nRefs #4",
        ] {
            assert!(does_part_of(body, HOME), "{body}");
        }
    }

    #[test]
    fn a_closing_word_reaches_only_its_own_number_and_an_explicit_list() {
        for rest in [
            "Fixes #3\n- #4 still needs a second pass",
            "Fixes #3\n1. #4 still needs a second pass",
            "Fixes:\n- #3\n- #4 still needs a second pass",
            "Fixes #3,\n- #4 still needs a second pass",
            "Fixes #3\n#4 still needs a second pass",
            "Fixes #3 (#4 comes later)",
            "Fixes #3 - #4 comes later",
            "Fixes #3 #4",
            "Fixes #3 | #4",
        ] {
            assert!(does_part_of(&format!("Refs #4\n{rest}"), HOME), "{rest}");
        }
        for rest in [
            "Fixes #3, #4",
            "Fixes #3 and #4",
            "Fixes #3, #5, and\n#4",
            "Fixes #3 & #4",
        ] {
            assert!(!does_part_of(&format!("Refs #4\n{rest}"), HOME), "{rest}");
        }
    }

    #[test]
    fn a_closing_word_in_code_or_a_quote_does_not_count() {
        for quoted in [
            "The previous body said “Fixes #4”.",
            "The previous body said \"Fixes #4\".",
            "The previous body said 'Fixes #4'.",
            "The previous body said ‘it doesn’t matter, Fixes #4’.",
            "The previous body said „Fixes #4“ and «Fixes #4».",
            "The previous body said “the widget\nFixes #4”.",
            "~~Fixes #4~~",
            "<!-- Fixes #4\n\n-->",
            "<PRE>\nFixes #4\n</PRE>",
            "<blockquote>\n\nFixes #4\n\n</blockquote>",
            "The review asked for this in place of `Fixes #4`.",
            "It was ``Fixes #4`` and ``a ` Fixes #4``.",
            "Before:\n\n    Fixes #4",
            "Before:\n\n\tFixes #4",
            "```markdown\nFixes #4\n```\n\n> Fixes #4",
            "````\n```\nFixes #4\n```\n````",
            "- ```\n  Fixes #4\n  ```",
            "> The review said\nFixes #4",
            "- > Fixes #4",
        ] {
            assert!(does_part_of(&format!("Refs #4\n\n{quoted}"), HOME), "{quoted}");
        }
        for own in [
            "It is `done` and closes #4",
            "The \"old\" way is gone, closes #4",
            "It isn't the hosts' fault. Closes #4, that's all",
            "A 5\" screen, closes #4, a 6\" one",
            "An open ` tick closes #4",
            "- first\n    closes #4",
            "> The review said\n\nCloses #4",
            "> The review said\n- Closes #4",
            "```\n~~~\n```\nFixes #4",
        ] {
            assert!(!does_part_of(&format!("Refs #4\n\n{own}"), HOME), "{own}");
        }
    }

    #[test]
    fn a_number_of_another_repo_is_not_this_issue() {
        let github = "https://github.com/org/app";
        for (home, other) in [
            (github, "org/other#4"),
            (github, "other#4"),
            (github, "someone/app#4"),
            (github, "https://github.com/org/other/issues/4"),
            (github, "[#4](https://github.com/org/other/issues/4)"),
            (github, "[org/other#4](https://github.com/org/other/issues/4)"),
            (github, "http://127.0.0.1:7781/app/issues/4"),
            (HOME, "https://github.com/org/demo/issues/4"),
            ("https://mac.example/demo", "https://git.example/demo/issues/4"),
            ("", "org/other#4"),
        ] {
            let closing = format!("Refs #4\nFixes {other}");
            assert!(does_part_of(&closing, home), "{closing} at {home}");
            assert!(!does_part_of(&format!("Refs {other}"), home), "{other} at {home}");
        }
        for (home, own) in [
            (github, "org/app#4"),
            (github, "Org/App#4"),
            (github, "app#4"),
            (github, "https://github.com/org/app/issues/4"),
            (github, "[org/app#4](https://github.com/org/app/issues/4)"),
            (github, "org/other#3, #4"),
            ("https://mac.example/demo", "http://127.0.0.1:7781/demo/issues/4"),
            (
                "http://127.0.0.1:7781/api/v1/repos/demo",
                "http://127.0.0.1:7781/demo/issues/4",
            ),
        ] {
            assert!(does_part_of(&format!("Refs {own}"), home), "{own} at {home}");
            assert!(!does_part_of(&format!("Refs #4\nFixes {own}"), home), "{own} at {home}");
        }
    }

    #[test]
    fn the_repo_is_taken_from_the_link_of_the_pr() {
        for url in [
            "https://github.com/org/app/pull/7",
            "https://git.example/org/app/pulls/7",
            "https://dev.azure.com/org/app/pullrequest/7",
        ] {
            let pr = HostPr {
                url: url.into(),
                body: "Part of org/app#4\nFixes org/other#4 and #5".into(),
                ..HostPr::default()
            };
            let text = PrText::of(&pr);
            assert!(text.does_part_of(4) && !text.closes(4) && text.closes(5), "{url}");
        }
        assert_eq!(PrText::of(&HostPr::default()).home, "");
    }

    #[test]
    fn a_closing_word_or_no_mark_for_the_issue_is_the_whole_issue() {
        for body in [
            "",
            "Adds the widget",
            "Fixes #4",
            "See #4",
            "Refs #3",
            "Refs #40",
            "Refs #4a",
            "Refs the widget of #4",
            "Refs #3. #4 is done",
            "One part\n\nof #4",
            "Fixes #4\n\nRefs #4",
            "Refs #4 for the background.\n\nCloses: #4",
            "Refs #4\n\n**Resolves** [#4](http://127.0.0.1:7781/demo/issues/4)",
            "Refs #4\n\n## Not\nFixes #4",
            "Refs #4. This is not all.\nFixes #4",
            "```\nRefs #4\n```\nFixes #4",
        ] {
            assert!(!does_part_of(body, HOME), "{body}");
        }
    }
}
