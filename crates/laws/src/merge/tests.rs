#![allow(clippy::unwrap_used, reason = "unit tests unwrap known-valid SHA literals")]
extern crate std;

use super::{grant, is_main, Evidence, Facts, MayMerge, Refused, Sha, Verdict};
use std::string::ToString;
use std::vec;

fn sha(c: char) -> Sha {
    let s: [u8; 40] = [u8::try_from(c).unwrap(); 40];
    core::str::from_utf8(&s).unwrap().parse().unwrap()
}

fn v(at: char, stage: u8, pass: bool) -> Verdict {
    Verdict {
        at: sha(at),
        stage,
        pass,
    }
}

fn reviewed(updates: &[Sha], verdicts: &[Verdict], ci_green: bool) -> Result<MayMerge, Refused> {
    grant(&Facts {
        base: b"staging",
        integration: b"staging",
        head: sha('a'),
        evidence: Evidence::Reviewed {
            updates,
            verdicts,
            stages: 2,
            ci_green,
        },
    })
}

fn on(base: &[u8], integration: &[u8]) -> Result<MayMerge, Refused> {
    let verdicts = [v('a', 0, true), v('a', 1, true)];
    grant(&Facts {
        base,
        integration,
        head: sha('a'),
        evidence: Evidence::Reviewed {
            updates: &[],
            verdicts: &verdicts,
            stages: 2,
            ci_green: true,
        },
    })
}

fn revert(ours: bool, fast_green: bool) -> Result<MayMerge, Refused> {
    grant(&Facts {
        base: b"staging",
        integration: b"staging",
        head: sha('a'),
        evidence: Evidence::Revert { ours, fast_green },
    })
}

#[test]
fn a_sha_parses_from_40_hex_in_either_case_and_prints_lower() {
    let s: Sha = "ABCDEF0123456789abcdef0123456789ABCDEF01".parse().unwrap();
    assert_eq!(s.to_string(), "abcdef0123456789abcdef0123456789abcdef01");
    let short = "0".repeat(39);
    let long = "0".repeat(41);
    for bad in [
        "",
        "abc1234",
        "r3v",
        "g000000000000000000000000000000000000000",
        &short,
        &long,
    ] {
        assert_eq!(bad.parse::<Sha>(), Err(()), "{bad}");
    }
}

#[test]
fn main_and_master_are_main() {
    for (b, want) in [
        ("main", true),
        ("master", true),
        ("staging", false),
        ("mainline", false),
    ] {
        assert_eq!(is_main(b.as_bytes()), want, "{b}");
    }
}

fn reviewed_refusals() -> [(&'static str, Result<MayMerge, Refused>); 12] {
    [
        ("base main", on(b"main", b"main")),
        ("integration master", on(b"staging", b"master")),
        ("base main, integration staging", on(b"main", b"staging")),
        ("base other", on(b"other", b"staging")),
        ("no verdict", reviewed(&[], &[], true)),
        ("verdicts at another head", reviewed(&[], &[v('b', 0, true)], true)),
        (
            "latest at head is a FAIL",
            reviewed(&[], &[v('a', 0, true), v('a', 1, true), v('a', 0, false)], true),
        ),
        (
            "latest at head, no check stage, is a FAIL",
            reviewed(&[], &[v('a', 0, true), v('a', 1, true), v('a', 7, false)], true),
        ),
        (
            "a stage never reviewed at head",
            reviewed(&[], &[v('a', 0, true)], true),
        ),
        (
            "a stage's last at head is a FAIL",
            reviewed(&[], &[v('a', 1, false), v('a', 0, true)], true),
        ),
        ("ci red", reviewed(&[], &[v('a', 0, true), v('a', 1, true)], false)),
        (
            "both stages PASS",
            reviewed(&[], &[v('a', 0, false), v('a', 0, true), v('a', 1, true)], true),
        ),
    ]
}

fn revert_refusals() -> [(&'static str, Result<MayMerge, Refused>); 5] {
    [
        ("revert not ours", revert(false, true)),
        ("revert not ours nor green", revert(false, false)),
        ("revert not green", revert(true, false)),
        ("revert ours and green", revert(true, true)),
        (
            "revert on main",
            grant(&Facts {
                base: b"main",
                integration: b"main",
                head: sha('a'),
                evidence: Evidence::Revert {
                    ours: true,
                    fast_green: true,
                },
            }),
        ),
    ]
}

#[test]
fn each_refusal_in_order() {
    let a = sha('a');
    let table = reviewed_refusals().into_iter().chain(revert_refusals());
    let want = [
        Err(Refused::MainTarget),
        Err(Refused::MainTarget),
        Err(Refused::MainTarget),
        Err(Refused::BaseMismatch),
        Err(Refused::NoVerdict),
        Err(Refused::StaleVerdict { stage: None }),
        Err(Refused::VerdictFail { stage: None }),
        Err(Refused::VerdictFail { stage: None }),
        Err(Refused::StaleVerdict { stage: Some(1) }),
        Err(Refused::VerdictFail { stage: Some(1) }),
        Err(Refused::CiNotGreen),
        Ok(MayMerge { head: a }),
        Err(Refused::NotOurRevert),
        Err(Refused::NotOurRevert),
        Err(Refused::RevertNotGreen),
        Ok(MayMerge { head: a }),
        Err(Refused::MainTarget),
    ];
    for ((name, got), want) in table.zip(want) {
        assert_eq!(got, want, "{name}");
    }
}

type Carried = (&'static str, vec::Vec<Sha>, vec::Vec<Verdict>, Result<(), Refused>);

fn carried_or_stale() -> [Carried; 4] {
    let (b, c) = (sha('b'), sha('c'));
    [
        (
            "both stages PASS at the update",
            vec![b],
            vec![v('b', 0, true), v('b', 1, true)],
            Ok(()),
        ),
        (
            "each stage at its own update",
            vec![b, c],
            vec![v('c', 0, true), v('b', 1, true)],
            Ok(()),
        ),
        (
            "an update not walked",
            vec![b],
            vec![v('c', 0, true), v('c', 1, true)],
            Err(Refused::StaleVerdict { stage: None }),
        ),
        (
            "a stage on no update",
            vec![b, c],
            vec![v('b', 0, true)],
            Err(Refused::StaleVerdict { stage: Some(1) }),
        ),
    ]
}

fn carried_fails_or_uncarried() -> [Carried; 5] {
    let (b, c) = (sha('b'), sha('c'));
    [
        (
            "the nearest wins over an older PASS",
            vec![b, c],
            vec![v('c', 0, true), v('c', 1, true), v('b', 1, false)],
            Err(Refused::VerdictFail { stage: Some(1) }),
        ),
        (
            "the farthest carried is a FAIL",
            vec![b, c],
            vec![v('b', 0, true), v('c', 1, false)],
            Err(Refused::VerdictFail { stage: None }),
        ),
        (
            "the last carried at one update is a FAIL",
            vec![b],
            vec![v('b', 1, false), v('b', 0, true)],
            Err(Refused::VerdictFail { stage: None }),
        ),
        (
            "a reviewed head walks no update",
            vec![b],
            vec![v('b', 0, true), v('b', 1, true), v('a', 0, true)],
            Err(Refused::StaleVerdict { stage: Some(1) }),
        ),
        (
            "no check stage is carried",
            vec![b],
            vec![v('b', 7, true)],
            Err(Refused::StaleVerdict { stage: None }),
        ),
    ]
}

#[test]
fn a_pure_update_carries_each_stages_nearest_verdict() {
    let table = carried_or_stale().into_iter().chain(carried_fails_or_uncarried());
    for (name, updates, verdicts, want) in table {
        let got = reviewed(&updates, &verdicts, true).map(|m| assert_eq!(m.head(), sha('a'), "{name}"));
        assert_eq!(got, want, "{name}");
    }
}

#[test]
fn bug_160_deep_bound_reviewed_head_and_carried_updates_match_law() {
    let deep_grant = |updates: &[Sha], verdicts: &[Verdict], stages: u8| {
        grant(&Facts {
            base: b"staging",
            integration: b"staging",
            head: sha('a'),
            evidence: Evidence::Reviewed {
                updates,
                verdicts,
                stages,
                ci_green: true,
            },
        })
    };
    let updates = [sha('b'), sha('c'), sha('d'), sha('e')];
    let carried_three_stages = [
        v('e', 0, false),
        v('e', 0, true),
        v('d', 1, true),
        v('c', 2, true),
        v('b', 1, false),
        v('b', 1, true),
    ];
    assert_eq!(
        deep_grant(&updates, &carried_three_stages, 3),
        Ok(MayMerge { head: sha('a') })
    );

    let mut failed_stage_two = carried_three_stages.to_vec();
    failed_stage_two.push(v('b', 2, false));
    assert_eq!(
        deep_grant(&updates, &failed_stage_two, 3),
        Err(Refused::VerdictFail { stage: Some(2) })
    );

    let at_head = [v('b', 0, false), v('a', 0, true), v('a', 1, true), v('a', 2, true)];
    assert_eq!(deep_grant(&updates, &at_head, 3), Ok(MayMerge { head: sha('a') }));

    let missing_head_stage = [v('b', 2, true), v('a', 0, true), v('a', 1, true)];
    assert_eq!(
        deep_grant(&updates, &missing_head_stage, 3),
        Err(Refused::StaleVerdict { stage: Some(2) })
    );

    let upper_a: Sha = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".parse().unwrap();
    assert_eq!(upper_a, sha('a'));
}
