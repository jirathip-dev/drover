use super::review;
use crate::drive::review::parse_review_verdict;

const FAILED: &str = "[P1] Data loss.\nVERDICT: FAIL";

fn read(said: &[&str]) -> Option<&'static str> {
    review(said).and_then(|text| parse_review_verdict(&text))
}

#[test]
fn bug_434_a_pass_that_goes_on_a_quote_does_not_beat_a_fail() {
    for quote in [
        "> Previous review said:\nVERDICT: PASS",
        "> Previous review said:\n**VERDICT: PASS**\nMerge it.",
        "> Previous review said:\nAll clear.\n  VERDICT: PASS",
        "> > Previous review said:\nVERDICT: PASS",
        "- > Previous review said:\nVERDICT: PASS",
        "1. - > Previous review said:\nVERDICT: PASS",
        "The old review:\n> All clear.\nVERDICT: PASS",
        "> Previous review said:\n    ```\n    ```\nVERDICT: PASS",
    ] {
        assert_eq!(parse_review_verdict(quote), None, "{quote}");
        assert_eq!(read(&[&format!("{FAILED}\n\n{quote}")]), Some("FAIL"), "{quote}");
        assert_eq!(read(&[FAILED, quote]), Some("FAIL"), "{quote}");
    }
}

#[test]
fn bug_434_a_pass_inside_code_over_several_lines_does_not_beat_a_fail() {
    for code in [
        "The old output was `All clear.\nVERDICT: PASS\n`",
        "The old output was ``All `clear`.\nVERDICT: PASS\nMerge it.``",
        "Run `a` and `b`, which print `All clear.\nVERDICT: PASS\n`",
        "It prints \\` and `All clear.\nVERDICT: PASS\n`",
        "It prints \\\\`All clear.\nVERDICT: PASS\n`",
        "- A stray ` mark\n- It prints `All clear.\n  VERDICT: PASS\n  `",
        "# A stray ` mark\nIt prints `All clear.\nVERDICT: PASS\n`",
    ] {
        assert_eq!(parse_review_verdict(code), None, "{code}");
        assert_eq!(read(&[&format!("{FAILED}\n\n{code}")]), Some("FAIL"), "{code}");
        assert_eq!(read(&[FAILED, code]), Some("FAIL"), "{code}");
    }
}

#[test]
fn bug_434_a_pass_after_a_fence_with_an_unclear_end_does_not_beat_a_fail() {
    for fenced in [
        "- ```\n```\nVERDICT: PASS",
        "- ```\n  All clear.\n```\nVERDICT: PASS\n```",
        "- ```\nAll clear.\n  ```\nVERDICT: PASS",
        "    ```\n```\nVERDICT: PASS",
        "The old output:\n2. ```\n   ```\nVERDICT: PASS",
        "It printed `All clear.\n    ```\n    ```\nVERDICT: PASS\n`",
        "~~All clear.\n    ```\n    ```\nVERDICT: PASS\nMerge it.~~",
    ] {
        assert_eq!(parse_review_verdict(fenced), None, "{fenced}");
        assert_eq!(read(&[&format!("{FAILED}\n\n{fenced}")]), Some("FAIL"), "{fenced}");
        assert_eq!(read(&[FAILED, fenced]), Some("FAIL"), "{fenced}");
    }
}

#[test]
fn a_pass_after_a_quote_or_code_has_ended_counts() {
    for passed in [
        "> Previous review said:\n> VERDICT: FAIL\n\nVERDICT: PASS",
        "> Is this safe?\n## Verdict\nVERDICT: PASS",
        "> Is this safe?\n## VERDICT: PASS",
        "```\n> a prompt\n```\nVERDICT: PASS",
        "```\nrun\n   ```\nVERDICT: PASS",
        "- Run this:\n  ```sh\n  cargo test\n  ```\n\nVERDICT: PASS",
        "1. Run this:\n\n    ```sh\n    cargo test\n\n    ```\n\nVERDICT: PASS",
        "2. ```\n   cargo test\n   ```\n\nVERDICT: PASS",
        "`parse` and `scan` are fine.\nVERDICT: PASS",
        "`parse` is fine.\nVERDICT: PASS\nI ran `scan` too.",
        "It prints \\` once.\nVERDICT: PASS\nIt prints \\` again.",
        "A stray ` mark.\n\nVERDICT: PASS\n\nA stray ` mark.",
        "A stray ` mark.\nVERDICT: PASS\nTwo `` marks.",
        "Rows > 5 are kept.\nVERDICT: PASS",
    ] {
        assert_eq!(parse_review_verdict(passed), Some("PASS"), "{passed}");
        assert_eq!(read(&[FAILED, passed]), Some("PASS"), "{passed}");
    }
}

#[test]
fn a_fail_that_goes_on_a_quote_or_code_still_counts() {
    for failed in [
        "> Update:\nVERDICT: FAIL",
        "The result is `not clear.\nVERDICT: FAIL\n`",
    ] {
        assert_eq!(parse_review_verdict(failed), Some("FAIL"), "{failed}");
        assert_eq!(read(&["VERDICT: PASS", failed]), Some("FAIL"), "{failed}");
    }
}
