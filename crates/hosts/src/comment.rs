const MARK_BYTES: usize = 80;

pub(crate) fn parts(body: &str, max_bytes: Option<usize>) -> Vec<String> {
    let Some(max) = max_bytes.filter(|max| body.len() > *max) else {
        return vec![body.to_string()];
    };
    let chunks = chunks(body, max.saturating_sub(MARK_BYTES));
    let count = chunks.len();
    chunks
        .into_iter()
        .zip(1_usize..)
        .map(|(chunk, n)| format!("{chunk}\n\n_drover: part {n} of {count} of one long note._"))
        .collect()
}

fn chunks(body: &str, room: usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut rest = body;
    while rest.len() > room {
        let head = rest.get(..rest.floor_char_boundary(room)).unwrap_or(rest);
        let end = head.rfind('\n').filter(|end| *end > 0).unwrap_or(head.len());
        let Some((chunk, after)) = rest.split_at_checked(end).filter(|(chunk, _)| !chunk.is_empty()) else {
            break;
        };
        chunks.push(chunk);
        rest = after.strip_prefix('\n').unwrap_or(after);
    }
    chunks.push(rest);
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_comment_that_fits_is_posted_as_it_is() {
        assert_eq!(parts("short", None), ["short"]);
        assert_eq!(parts("short", Some(5)), ["short"]);
    }

    #[test]
    fn bug_365_a_long_comment_is_split_at_lines_and_loses_nothing() {
        let lines: Vec<String> = (0..100).map(|n| format!("finding {n} é")).collect();
        let body = format!("{}\n{}", lines.join("\n"), "é".repeat(300));
        let got = parts(&body, Some(200));
        assert!(got.len() > 2 && got.iter().all(|p| p.len() <= 200), "{got:?}");
        let last = format!("part {0} of {0}", got.len());
        assert!(got.last().is_some_and(|p| p.contains(&last)), "{got:?}");
        let texts: Vec<&str> = got
            .iter()
            .filter_map(|p| p.rsplit_once("\n\n_drover: part "))
            .map(|(text, _)| text)
            .collect();
        for line in &lines {
            assert!(texts.iter().any(|t| t.lines().any(|l| l == line)), "lost {line}");
        }
        assert_eq!(texts.concat().matches('é').count(), 400);
    }
}
