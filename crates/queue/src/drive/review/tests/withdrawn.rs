use super::{after_review, folder, review};
use crate::drive::review::parse_review_verdict;
use anyhow::Result;

fn read(said: &[&str]) -> Option<&'static str> {
    review(said).and_then(|text| parse_review_verdict(&text))
}

#[test]
fn an_indented_pass_stays_code() {
    for code in ["    VERDICT: PASS", "\tVERDICT: PASS", "\n\n    VERDICT: PASS\n"] {
        assert_eq!(read(&[code]), None, "{code:?}");
        assert_eq!(read(&["[P1] Data loss", code]), None, "{code:?}");
        assert_eq!(read(&["VERDICT: FAIL", code]), Some("FAIL"), "{code:?}");
        assert_eq!(read(&[code, "Cleaned up."]), None, "{code:?}");
    }
    assert_eq!(
        review(&["\n\n  Fine.\nVERDICT: PASS\n\n"]).as_deref(),
        Some("\n\n  Fine.\nVERDICT: PASS"),
        "the indentation stays"
    );
}

#[test]
fn a_struck_out_verdict_does_not_count() {
    for struck in [
        "~~VERDICT: PASS~~",
        "~VERDICT: PASS~",
        "**~~VERDICT: PASS~~**",
        "~~**VERDICT: PASS**~~",
        "VERDICT: ~~PASS~~",
        "~~Looks fine.\nVERDICT: PASS~~",
        "~~Looks fine.\nVERDICT: PASS\nMerge it.~~",
        "<del>VERDICT: PASS</del>",
        "<del>\nVERDICT: PASS\n</del>",
        "<!--\nVERDICT: PASS\n-->",
    ] {
        assert_eq!(parse_review_verdict(struck), None, "{struck}");
        for fail in ["VERDICT: FAIL", "[P1] Lost rows\n**VERDICT: FAIL**"] {
            let one = format!("{fail}\n\n{struck}");
            assert_ne!(parse_review_verdict(&one), Some("PASS"), "{struck}");
            assert_ne!(read(&[fail, struck]), Some("PASS"), "{struck}");
        }
        assert_eq!(read(&["VERDICT: PASS", struck]), None, "the pass is in doubt: {struck}");
        assert_eq!(read(&[struck, "VERDICT: PASS"]), Some("PASS"), "{struck}");
    }
    for (line, verdict) in [
        ("VERDICT: FAIL\n~~VERDICT: PASS~~", Some("FAIL")),
        ("VERDICT: ~~PASS~~ FAIL", Some("FAIL")),
        ("VERDICT: ~~FAIL~~ **PASS**", Some("PASS")),
        ("~~VERDICT: FAIL~~\nVERDICT: PASS", Some("PASS")),
        ("VERDICT: PASS\n~~VERDICT: FAIL~~", None),
        ("It takes ~5 s, not ~~10 s.\nVERDICT: FAIL", Some("FAIL")),
        ("See ~/a and ~/b.\nVERDICT: PASS", Some("PASS")),
        ("~~Lost rows\n\nVERDICT: PASS\n\nSlow~~", Some("PASS")),
    ] {
        assert_eq!(parse_review_verdict(line), verdict, "{line}");
    }
}

#[test]
fn a_correction_takes_an_earlier_pass_back() {
    for (later, verdict) in [
        ("Correction: FAIL", Some("FAIL")),
        ("**Correction:** ❌ FAIL (data loss)", Some("FAIL")),
        ("Corrected: fail.", Some("FAIL")),
        ("> Update: FAIL", Some("FAIL")),
        ("Corrected verdict: FAIL", Some("FAIL")),
        ("Correction: this must FAIL", None),
        ("Correction: FAIL or PASS, I am not sure", None),
        ("Correction: all rows are lost.", None),
        ("Actually, this loses rows.", None),
        ("I retract that.", None),
        ("I withdraw my approval.", None),
        ("My verdict has changed.", None),
        ("Requesting changes.", None),
        ("Changes requested: rows are lost.", None),
        ("Do not merge this.", None),
        ("This still fails.", None),
        ("[P1] Rows are lost.", None),
        ("2. **Blocker:** rows are lost.", None),
        ("Removed my scratch files.", Some("PASS")),
        ("The fix is correct and no tests failed.", Some("PASS")),
        ("[P3] A name could be shorter.", Some("PASS")),
    ] {
        assert_eq!(read(&["VERDICT: PASS", later]), verdict, "{later}");
        assert_eq!(read(&["VERDICT: PASS", "Reading.", later]), verdict, "{later}");
        assert_eq!(read(&[&format!("VERDICT: PASS\n{later}")]), verdict, "{later}");
        assert_eq!(read(&["VERDICT: FAIL", later]), Some("FAIL"), "{later}");
        assert_eq!(
            read(&["VERDICT: PASS", later, "VERDICT: PASS"]),
            Some("PASS"),
            "{later}"
        );
    }
    assert_eq!(parse_review_verdict("Update: the 3 tests that FAIL are known"), None);
}

#[test]
fn a_corrected_review_and_its_findings_reach_the_fix_lane_and_the_issue() -> Result<()> {
    let found = "[P1] Data loss";
    let passed = "[P1] Data loss\nVERDICT: PASS";
    let failed = "[P1] Data loss\nVERDICT: FAIL";
    let late = "[P2] Slow export";
    let numbered = "Finding 1: Slow export\nVERDICT: FAIL";
    let whole_list = "1. [P2] Slow export\nVERDICT: FAIL";
    for (name, said) in [
        ("corrected", vec![passed, "Correction: FAIL"]),
        ("failed-after-all", vec![passed, "VERDICT: FAIL"]),
        ("named", vec![found, numbered]),
        ("numbered", vec![found, whole_list]),
        ("unmarked-between", vec![found, "Import a file twice.", whole_list]),
        ("late", vec![found, "VERDICT: FAIL", late]),
        ("labelled", vec![passed, "Final verdict: FAIL"]),
        ("in-prose", vec![passed, "On reflection that blocks.\nVERDICT: FAIL"]),
        ("remark-between", vec![passed, "The tests hang.", "Correction: FAIL"]),
        ("flipped", vec![failed, "VERDICT: PASS", "Overall verdict: FAIL"]),
    ] {
        let cwd = folder(name)?;
        let whole = said.join("\n\n");
        let got = after_review(&cwd, &said)?;
        assert!(got.prompt.contains(&whole), "{name}: {}", got.prompt);
        assert!(got.comments.iter().any(|c| c.contains(&whole)), "{:?}", got.comments);
        assert_eq!(got.tail, whole, "{name}");
        std::fs::remove_dir_all(&cwd)?;
    }
    Ok(())
}

#[test]
fn every_fail_without_its_own_findings_keeps_the_ones_before_it() {
    let bare = [
        "FAIL",
        "VERDICT: FAIL",
        "**Final verdict:** FAIL",
        "Overall verdict: FAIL (blocking)",
        "My final verdict: FAIL because rows are lost",
        "❌ VERDICT: FAIL",
        "After a second look, my verdict: FAIL",
        "Corrected verdict: FAIL",
        "Correction: FAIL",
        "Revised: FAIL.",
        "> Update: FAIL",
        "## Verdict\n\nFAIL",
        "- Final verdict: FAIL",
    ];
    for fail in bare {
        for said in [
            vec!["[P1] Lost rows.\nVERDICT: PASS", fail],
            vec!["[P1] Lost rows.", "[P2] Slow.\nVERDICT: PASS", fail],
            vec!["[P1] Lost rows.", "VERDICT: PASS", fail],
            vec!["All rows are lost.", "The export is slow.", fail],
        ] {
            assert_eq!(review(&said), Some(said.join("\n\n")), "{fail}");
        }
    }
    let own = "[P1] Lost rows.\nFinal verdict: FAIL";
    assert_eq!(
        review(&["[P2] Slow.\nVERDICT: PASS", own]).as_deref(),
        Some(own),
        "a fail with its own findings replaces the review before it"
    );
}

#[test]
fn text_left_out_before_a_whole_list_is_counted() {
    let whole = "1. [P2] Slow export\nVERDICT: FAIL";
    assert_eq!(
        review(&["All rows are lost.", "Reading.", whole]),
        Some(format!(
            "[drover: cut here, earlier messages without a marked finding: 1]\n\n{whole}"
        ))
    );
    assert_eq!(review(&["Reading.", whole]).as_deref(), Some(whole));
}
