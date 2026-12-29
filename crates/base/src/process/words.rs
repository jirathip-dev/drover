use std::process::Output;

/// How much of the end of each output stream `last_words` keeps. A line that `chars` would cut in two is left out.
#[derive(Clone, Copy, Debug)]
pub struct Ends {
    pub lines: usize,
    pub chars: usize,
}

impl Ends {
    fn of(self, text: &str) -> String {
        let mut room = self.chars;
        let mut kept: Vec<&str> = Vec::new();
        for line in text.trim_end().lines().rev().take(self.lines) {
            let chars = line.chars().count();
            if chars > room {
                break;
            }
            room = room.saturating_sub(chars.saturating_add(1));
            kept.push(line);
        }
        let last = text.trim_end().lines().next_back().unwrap_or_default();
        if kept.is_empty() && !last.is_empty() {
            return format!("(a line of {} characters, left out)", last.chars().count());
        }
        kept.reverse();
        kept.join("\n")
    }
}

/// What a failed command said last: the end of its stderr, then the end of its stdout. `mask` sees each stream whole, before anything is cut off.
pub fn last_words(out: &Output, ends: Ends, mask: impl Fn(&str) -> String) -> String {
    let said = [&out.stderr, &out.stdout].map(|stream| ends.of(&mask(&String::from_utf8_lossy(stream))));
    let said: Vec<String> = said.into_iter().filter(|text| !text.is_empty()).collect();
    said.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::ExitStatus;

    fn said(stderr: &str, stdout: &str, ends: Ends) -> String {
        let out = Output {
            status: ExitStatus::default(),
            stdout: stdout.into(),
            stderr: stderr.into(),
        };
        last_words(&out, ends, |text| text.replace("hidden", "***"))
    }

    #[test]
    fn both_streams_are_cut_to_their_ends_after_masking() {
        let ends = Ends { lines: 2, chars: 8 };
        assert_eq!(said("a\nb\nc\n", "1\n2\n3\n\n", ends), "b\nc\n2\n3");
        assert_eq!(said("", "only\n", ends), "only");
        assert_eq!(said("see hidden", "", ends), "see ***");
        assert_eq!(said("", "", ends), "");
    }

    #[test]
    fn bug_150_what_the_cut_splits_is_left_out() {
        let cut = |text: &str| said(text, "", Ends { lines: 9, chars: 8 });
        assert_eq!(cut("password=secret\nfailed"), "failed");
        assert_eq!(cut("password\n12345678"), "12345678");
        assert_eq!(cut("12\n34567"), "12\n34567");
        assert_eq!(cut("Bearer hidden-token"), "(a line of 16 characters, left out)");
    }
}
