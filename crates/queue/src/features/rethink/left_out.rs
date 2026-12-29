use std::collections::HashSet;

const NOT_FIXED_TITLE: &str = "not fixed";

#[must_use]
pub(crate) fn not_fixed(texts: &[&str]) -> HashSet<u64> {
    let mut out = HashSet::new();
    for text in texts {
        let mut inside = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(title) = section_title(trimmed) {
                inside = is_not_fixed_title(title);
                continue;
            }
            if inside {
                out.extend(issue_refs(trimmed));
            }
        }
    }
    out
}

fn section_title(line: &str) -> Option<&str> {
    let (marker, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    if !marker.is_empty() && marker.chars().all(|c| c == '#') {
        return Some(rest.trim());
    }
    let inner = line.strip_prefix("**")?.strip_suffix("**")?;
    (!inner.is_empty() && !inner.contains("**")).then_some(inner.trim())
}

fn is_not_fixed_title(title: &str) -> bool {
    let core = title
        .trim_matches(|c: char| c == '*' || c == '_' || c.is_whitespace())
        .trim_end_matches(':')
        .trim_end();
    core.eq_ignore_ascii_case(NOT_FIXED_TITLE)
}

fn issue_refs(text: &str) -> Vec<u64> {
    text.split('#')
        .skip(1)
        .filter_map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::not_fixed;

    #[test]
    fn not_fixed_section_lists_issue_refs() {
        let adr = "# ADR\n## Decision\nfix #1\n## Not fixed\n- #7 separate cause\n- #8\n## Notes\n#9";
        let mut got: Vec<u64> = not_fixed(&[adr, ""]).into_iter().collect();
        got.sort_unstable();
        assert_eq!(got, vec![7, 8]);
    }

    #[test]
    fn not_fixed_matches_any_heading_level_colon_case_and_bold() {
        let forms = [
            "### Not fixed\n- #7",
            "## Not fixed:\n- #7",
            "## NOT FIXED\n- #7",
            "#### not fixed :\n- #7",
            "**Not fixed**\n- #7",
            "**Not fixed:**\n- #7",
            "## **Not fixed**\n- #7",
        ];
        for form in forms {
            let text = format!("## Decision\nfixes #1\n{form}\n## Notes\n#9");
            let got: Vec<u64> = not_fixed(&[&text]).into_iter().collect();
            assert_eq!(got, vec![7], "{form:?}");
        }
        let text = "## Not fixed\n- #7\n**Fixed**\n- #8\n## Not fixed yet\n- #9\n## Fixed\n#10 not fixed";
        let got: Vec<u64> = not_fixed(&[text]).into_iter().collect();
        assert_eq!(got, vec![7]);
    }
}
