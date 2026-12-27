use std::collections::BTreeSet;
use std::ops::Range;

const CODE_INDENT: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    Plain,
    Quoted,
    Code,
}

#[derive(Clone, Copy)]
struct Fence {
    mark: char,
    length: usize,
    indent: usize,
    bare: bool,
}

impl Fence {
    fn may_close(self, open: Self) -> bool {
        self.bare && self.mark == open.mark && self.length >= open.length
    }

    fn surely_closes(self, open: Self) -> bool {
        self.may_close(open) && (self.indent == open.indent || (open.indent..CODE_INDENT).contains(&self.indent))
    }
}

struct OpenFence {
    fence: Fence,
    from: usize,
    end_is_unclear: bool,
}

impl OpenFence {
    fn goes_on_at(&mut self, line: &str) -> bool {
        let end = fence(line).filter(|end| end.may_close(self.fence));
        if !self.end_is_unclear && end.is_some_and(|end| end.surely_closes(self.fence)) {
            return false;
        }
        let leaves_list = !line.trim().is_empty() && indent(line) < self.fence.indent;
        self.end_is_unclear |= leaves_list || (end.is_some() && self.fence.indent > 0);
        true
    }
}

fn width(space: &str) -> usize {
    space.chars().map(|c| if c == '\t' { CODE_INDENT } else { 1 }).sum()
}

fn after_list_mark(line: &str) -> &str {
    let text = line.trim_start();
    let digits = text.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = if digits.len() < text.len() {
        digits.strip_prefix(['.', ')'])
    } else {
        text.strip_prefix(['-', '*', '+'])
    };
    rest.filter(|rest| rest.starts_with([' ', '\t']))
        .map_or(text, str::trim_start)
}

fn may_go_on_text(line: &str, before: &str) -> bool {
    let text = line.trim_start();
    let rest = text.trim_start_matches(|c: char| c.is_ascii_digit());
    let number = text.strip_suffix(rest).unwrap_or_default();
    !before.trim().is_empty() && !number.is_empty() && number.trim_start_matches('0') != "1"
}

fn fence(line: &str) -> Option<Fence> {
    let text = after_list_mark(line);
    let mark = text.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let info = text.trim_start_matches(mark);
    let length = text.len().saturating_sub(info.len());
    let before = line.strip_suffix(text)?;
    (length >= 3 && !(mark == '`' && info.contains('`'))).then(|| Fence {
        mark,
        length,
        indent: width(before),
        bare: info.trim().is_empty() && before.trim().is_empty(),
    })
}

fn indent(line: &str) -> usize {
    width(line.strip_suffix(line.trim_start()).unwrap_or_default())
}

fn is_indented(line: &str) -> bool {
    indent(line) >= CODE_INDENT
}

fn starts_quote(line: &str) -> bool {
    let mut text = line.trim_start();
    loop {
        let inner = after_list_mark(text);
        if text.starts_with('>') || inner.len() == text.len() {
            return text.starts_with('>');
        }
        text = inner;
    }
}

fn is_quoted(line: &str) -> bool {
    is_indented(line) || starts_quote(line) || line.contains('`')
}

fn is_heading(line: &str) -> bool {
    let text = line.trim_start();
    let title = text.trim_start_matches('#');
    let level = text.len().saturating_sub(title.len());
    !is_indented(line) && (1..=6).contains(&level) && (title.is_empty() || title.starts_with([' ', '\t']))
}

fn is_break((line, place): &(&str, Place)) -> bool {
    line.trim().is_empty() || (*place == Place::Code && !is_indented(line))
}

fn quote_lines_after_a_quote(lines: &mut [(&str, Place)]) {
    let mut goes_on = false;
    for (line, place) in lines {
        let ends = line.trim().is_empty() || is_heading(line);
        goes_on = !ends && (goes_on || (*place != Place::Code && starts_quote(line)));
        if goes_on && *place == Place::Plain {
            *place = Place::Quoted;
        }
    }
}

struct CodeMark {
    line: usize,
    length: usize,
    is_first: bool,
    is_escaped: bool,
}

fn code_marks(block: &[(&str, Place)]) -> Vec<CodeMark> {
    let mut marks: Vec<CodeMark> = Vec::new();
    for (line, (text, _)) in block.iter().enumerate() {
        let (mut is_first, mut is_escaped, mut in_mark) = (true, false, false);
        for c in text.chars() {
            if c != '`' {
                is_escaped = c == '\\' && !is_escaped;
            } else if let Some(mark) = marks.last_mut().filter(|_| in_mark) {
                mark.length = mark.length.saturating_add(1);
            } else {
                marks.push(CodeMark {
                    line,
                    length: 1,
                    is_first,
                    is_escaped,
                });
                (is_first, is_escaped) = (false, false);
            }
            in_mark = c == '`';
        }
    }
    marks
}

fn quote_lines_inside_code(lines: &mut [(&str, Place)]) {
    for block in lines.chunk_by_mut(|(one, _), (next, _)| !one.trim().is_empty() && !next.trim().is_empty()) {
        let marks = code_marks(block);
        let mut may_open = BTreeSet::new();
        for (n, open) in marks.iter().enumerate() {
            if !open.is_first && !may_open.contains(&n) {
                continue;
            }
            let length = open.length.saturating_sub(usize::from(open.is_escaped));
            let mut later = marks.iter().enumerate().skip(n.saturating_add(1));
            let close = later.find(|(_, mark)| mark.length == length);
            may_open.insert(close.map_or(n, |(at, _)| at).saturating_add(1));
            let end = close.map_or(open.line, |(_, mark)| mark.line);
            let inside = block.iter_mut().take(end).skip(open.line);
            for (_, place) in inside.filter(|(_, place)| *place == Place::Plain) {
                *place = Place::Quoted;
            }
        }
    }
}

fn scan(text: &str) -> (Vec<(&str, Place)>, Option<Fence>) {
    let mut lines: Vec<(&str, Place)> = Vec::new();
    let mut open: Option<OpenFence> = None;
    for line in text.lines() {
        let place = if let Some(start) = &mut open {
            if !start.goes_on_at(line) {
                open = None;
            }
            Place::Code
        } else if let Some(fence) = fence(line) {
            open = Some(OpenFence {
                fence,
                from: lines.len(),
                end_is_unclear: lines.last().is_some_and(|(before, _)| may_go_on_text(line, before)),
            });
            Place::Code
        } else if is_quoted(line) {
            Place::Quoted
        } else {
            Place::Plain
        };
        lines.push((line, place));
    }
    quote_lines_after_a_quote(&mut lines);
    quote_lines_inside_code(&mut lines);
    if let Some(open) = &open {
        for (_, place) in lines.iter_mut().skip(open.from) {
            *place = Place::Quoted;
        }
    }
    (lines, open.map(|open| open.fence))
}

pub(super) fn placed_lines(text: &str) -> Vec<(&str, Place)> {
    scan(text).0
}

pub(super) struct SaidLine<'a> {
    pub(super) whole: &'a str,
    pub(super) kept: String,
    pub(super) place: Place,
}

pub(super) fn said_lines(text: &str) -> Vec<SaidLine<'_>> {
    let lines = placed_lines(text);
    let mut said = Vec::new();
    for block in lines.chunk_by(|one, next| !is_break(one) && !is_break(next)) {
        let whole: Vec<&str> = block.iter().map(|(line, _)| *line).collect();
        let kept = without_struck(&whole.join("\n"));
        said.extend(
            block
                .iter()
                .zip(kept.split('\n'))
                .map(|((whole, place), kept)| SaidLine {
                    whole,
                    kept: kept.to_string(),
                    place: *place,
                }),
        );
    }
    said
}

fn strike_marks(text: &str) -> Vec<Range<usize>> {
    let mut marks: Vec<Range<usize>> = Vec::new();
    for (at, mark) in text.match_indices('~') {
        let end = at.saturating_add(mark.len());
        match marks.last_mut().filter(|last| last.end == at) {
            Some(last) => last.end = end,
            None => marks.push(at..end),
        }
    }
    marks.retain(|mark| mark.len() <= 2);
    marks
}

fn without_struck(text: &str) -> String {
    let marks = strike_marks(text);
    let part = |range: Range<usize>| text.get(range).unwrap_or_default();
    let opens = |mark: &Range<usize>| part(mark.end..text.len()).starts_with(|c: char| !c.is_whitespace());
    let closes = |mark: &Range<usize>| part(0..mark.start).ends_with(|c: char| !c.is_whitespace());
    let (mut kept, mut from) = (String::new(), 0_usize);
    for (n, open) in marks.iter().enumerate() {
        if open.start < from || !opens(open) {
            continue;
        }
        let mut next = marks.iter().skip(n.saturating_add(1));
        if let Some(close) = next.find(|mark| mark.len() == open.len() && closes(mark)) {
            kept.push_str(part(from..open.start));
            kept.extend(part(open.start..close.end).chars().filter(|c| *c == '\n'));
            from = close.end;
        }
    }
    kept.push_str(part(from..text.len()));
    kept
}

pub(super) fn without_blank_ends(text: &str) -> &str {
    let blank = text.split_inclusive('\n').take_while(|line| line.trim().is_empty());
    let start = blank.map(str::len).sum::<usize>();
    text.get(start..).unwrap_or_default().trim_end()
}

pub(super) fn with_closed_fence(text: &str) -> String {
    scan(text).1.map_or_else(
        || text.to_string(),
        |open| {
            let (indent, end) = (" ".repeat(open.indent), open.mark.to_string().repeat(open.length));
            format!("{text}\n{indent}{end}")
        },
    )
}

pub(super) fn without_emphasis(line: &str) -> String {
    line.replace(['*', '_', '`'], "")
}
