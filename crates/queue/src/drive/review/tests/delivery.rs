use super::{after_review, folder, review};
use crate::drive::review::{event_text, parse_review_verdict, EVENT_MAX_CHARS};
use anyhow::Result;

#[test]
fn a_fail_in_any_markup_takes_an_earlier_pass_back() {
    for later in [
        "__Verdict__: FAIL",
        "__Verdict:__ __FAIL__",
        "_Final verdict_: **FAIL**",
        "***Verdict***: `FAIL`",
        "~~PASS~~ __VERDICT: FAIL__",
        "## __Verdict__\n\n__FAIL__",
    ] {
        let one = format!("VERDICT: PASS\n{later}");
        assert_eq!(parse_review_verdict(&one), Some("FAIL"), "{later}");
        let read = review(&["VERDICT: PASS", later]).and_then(|text| parse_review_verdict(&text));
        assert_eq!(read, Some("FAIL"), "{later}");
    }
    assert_eq!(parse_review_verdict("__VERDICT: PASS__"), Some("PASS"));
}

#[test]
fn a_pass_in_code_or_a_quote_is_no_verdict() {
    for quoted in [
        "```text\nVERDICT: PASS\n```",
        "~~~\nVERDICT: PASS\n~~~",
        "````md\n```\nVERDICT: PASS\n```\n````",
        "```\n~~~\nVERDICT: PASS\n```",
        "- ```text\n  VERDICT: PASS\n  ```",
        "1. ```\n   VERDICT: PASS\n   ```",
        "```\n        ```\nVERDICT: PASS\n```",
        "```\nVERDICT: PASS",
        "    VERDICT: PASS",
        "\tVERDICT: PASS",
        "> VERDICT: PASS",
        "`VERDICT: PASS`",
    ] {
        let said = format!("Rows are lost, so this fails.\n{quoted}");
        assert_eq!(parse_review_verdict(&said), None, "{quoted}");
        let failed = format!("Rows are lost.\nVERDICT: FAIL\n\n{quoted}");
        assert_eq!(parse_review_verdict(&failed), Some("FAIL"), "{quoted}");
    }
    let example = "```\nVERDICT: FAIL\n```";
    assert_eq!(parse_review_verdict(example), None);
    assert_eq!(
        parse_review_verdict(&format!("{example}\nFine.\nVERDICT: PASS")),
        Some("PASS")
    );
    assert_eq!(
        parse_review_verdict(&format!("VERDICT: PASS\n{example}")),
        None,
        "an unclear end does not pass"
    );
    assert_eq!(
        parse_review_verdict("the end of the code\n```\n[P1] Lost rows\nVERDICT: FAIL"),
        Some("FAIL"),
        "a fence that never ends does not hide a fail"
    );
    let open = "[P1] Lost rows\n```\nlet a = 1;";
    assert_eq!(
        review(&[open, "Slow too.\nVERDICT: FAIL"]),
        Some(format!("{open}\n```\n\nSlow too.\nVERDICT: FAIL"))
    );
}

#[test]
fn a_quoted_pass_does_not_let_the_review_through() -> Result<()> {
    let cwd = folder("quoted")?;
    let failed = "Rows are lost.\nVERDICT: FAIL\n\nThe test has:\n```\nVERDICT: PASS\n```";
    let got = after_review(&cwd, &[failed])?;
    assert!(got.prompt.contains(failed), "{}", got.prompt);
    std::fs::remove_dir_all(&cwd)?;
    Ok(())
}

#[test]
fn every_part_of_a_split_review_reaches_the_fix_lane_and_the_issue() -> Result<()> {
    let slow = "[P2] Export is slow.\nVERDICT: FAIL";
    let steps = "To reproduce, import the same file twice.";
    for (name, said) in [
        ("critical", vec!["Critical: all rows are lost on import.", slow]),
        ("prose", vec!["All rows are lost on import.", slow]),
        ("steps", vec!["[P1] Rows are lost.", steps, slow]),
        ("label", vec!["**High** — rows are lost.", steps, slow]),
        ("list", vec!["1. Lost rows", steps, "2. Slow\nVERDICT: FAIL"]),
        ("alone", vec!["All rows are lost.", steps, "VERDICT: FAIL"]),
    ] {
        let cwd = folder(name)?;
        let whole = said.join("\n\n");
        let sent: Vec<&str> = std::iter::once("Checking the tests now.").chain(said).collect();
        let got = after_review(&cwd, &sent)?;
        assert!(got.prompt.contains(&whole), "{name}: {}", got.prompt);
        assert!(got.comments.iter().any(|c| c.contains(&whole)), "{:?}", got.comments);
        assert_eq!(got.tail, whole, "{name}: no progress text");
        std::fs::remove_dir_all(&cwd)?;
    }
    Ok(())
}

#[test]
fn a_message_that_may_matter_is_not_left_out_silently() {
    let last = "[P2] Export is slow.\nVERDICT: FAIL";
    assert_eq!(
        review(&["Rows are lost.", "Reading.", "Import a file twice.", last]),
        Some(format!(
            "[drover: cut here, earlier messages without a marked finding: 1]\n\nImport a file twice.\n\n{last}"
        ))
    );
}

#[test]
fn progress_text_stays_out_of_the_review() -> Result<()> {
    let cwd = folder("progress")?;
    let last = "Every row is lost on import.\nVERDICT: FAIL";
    let got = after_review(&cwd, &["Checking the tests now.", last])?;
    assert!(!got.prompt.contains("Checking the tests"), "{}", got.prompt);
    assert!(got.comments.iter().all(|c| !c.contains("Checking the tests")));
    assert_eq!(got.tail, last);
    std::fs::remove_dir_all(&cwd)?;

    for progress in [
        "Reading.",
        "Running the tests.",
        "Now checking the export path.",
        "Inspecting `review.rs` next.",
        "I’m checking whether the import keeps every row.",
        "I'll verify the checkout against the requested SHA, read the full diff and issue criteria, then run the tests.",
        "Let me look at the parser. Then I'll run the tests.",
    ] {
        assert_eq!(review(&[progress, last]).as_deref(), Some(last), "{progress}");
    }
    for finding in [
        "Running the import twice loses all rows.",
        "Now running the import twice loses all rows.",
        "Reading the config crashes.",
        "Checking the tests now. All rows are lost.",
        "I'm checking the import, which loses all rows.",
        "I'm running the import and it loses all rows.",
        "I'll block this: all rows are lost.",
        "Let me be clear, all rows are lost.",
        "Test data is lost.",
        "I'm sure that all rows are lost.",
    ] {
        assert_eq!(
            review(&[finding, last]),
            Some(format!("{finding}\n\n{last}")),
            "{finding}"
        );
    }
    Ok(())
}

#[test]
fn the_event_starts_with_a_bulleted_finding_after_a_long_introduction() {
    let intro = "I read the diff. ".repeat(100);
    for finding in [
        "- Critical: data loss",
        "- Data loss on import",
        "* **High** — data loss",
        "+ Data loss",
        "• Data loss",
        "Blocker: data loss",
        "- **Critical bug:** data loss",
        "Finding 1: data loss",
    ] {
        let text = event_text(&format!("{intro}\n\n{finding}\nVERDICT: FAIL"));
        assert!(text.starts_with("I read the diff."), "{text}");
        assert!(text.contains("more characters]\n\n"), "{text}");
        assert!(text.ends_with(&format!("{finding}\nVERDICT: FAIL")), "{text}");
    }
    let plan = "- Read a file\n".repeat(90);
    let code = format!("{}\n```diff\n- old line\n```", "x".repeat(EVENT_MAX_CHARS));
    for before in [plan, code] {
        let text = event_text(&format!("{before}\n\n- Critical: data loss\nVERDICT: FAIL"));
        assert!(text.contains("- Critical: data loss"), "{text}");
    }
}
