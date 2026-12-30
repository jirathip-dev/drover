use super::{
    ask_owner, check_lane_may_answer, instead_of_pass, record, Lowered, Names, Of, Standing, COUNTS_ASK_KIND,
    LOWER_COUNTS,
};
use crate::db::{Store, StoreAccess};
use crate::model::{AskRecord, CheckState, IssueStage};
use crate::ratchet::check::{run, Outcome, Pr};
use crate::ratchet::invariants::merge_law_refusal;
use crate::ratchet::store::{held, on_merge, record_row, record_run, rows_at, Measured};
use crate::ratchet::verdict::Refusal;
use crate::test_support::FakeLab;
use anyhow::{Context, Result};
use drover_store::test_support::queue_entry;
use serde_json::json;

const REPO: &str = "demo";
const ISSUE: u64 = 7;

struct Bench {
    store: Store,
    lab: FakeLab,
    body: &'static str,
}

fn metric(name: &str, better: &str) -> String {
    format!("[[metric]]\nname = \"{name}\"\nunit = \"n\"\nbetter = \"{better}\"\nmeasure = \"true\"\nruns = 1\nguard = \"pr\"\npaths = [\"**\"]\n")
}

impl Bench {
    fn new(counts: &[(&str, f64, f64)]) -> Result<Self> {
        let bench = Self {
            store: Store::open_memory()?,
            lab: FakeLab {
                recipes: [
                    (
                        "invariants".into(),
                        [metric("laws", "higher"), metric("proofs", "higher")].concat(),
                    ),
                    ("bug-tests".into(), metric("mutants", "lower")),
                    ("speed-app".into(), metric("speed", "higher")),
                ]
                .into(),
                values: counts.iter().map(|(m, b, h)| ((*m).to_string(), (*b, *h))).collect(),
                changed: vec!["src/lib.rs".into()],
                measured: vec![],
                broken: vec![],
                law_change: None,
            },
            body: "",
        };
        bench.with_pr(70)?;
        Ok(bench)
    }

    fn with_pr(&self, pr: u64) -> Result<()> {
        let mut entry = queue_entry(REPO, ISSUE, 1, IssueStage::Checking);
        entry.pr_number = Some(pr);
        self.store.queue_upsert(&entry)
    }

    fn part<'a>(&self, head_sha: &'a str) -> Pr<'a> {
        Pr {
            repo: REPO,
            issue: ISSUE,
            head_sha,
            body: self.body,
        }
    }

    fn check(&mut self, head: &str, counts: &[(&str, f64, f64)]) -> Result<(Outcome, bool)> {
        self.lab.values = counts.iter().map(|(m, b, h)| ((*m).to_string(), (*b, *h))).collect();
        let part = self.part(head);
        let out = run(&self.store, &part, Some(&mut self.lab), "test")?;
        let store = StoreAccess::Direct(&self.store);
        let waits = ask_owner(store, &part, &out, "test", &mut Vec::new(), &mut Vec::new())?;
        Ok((out, waits))
    }

    fn open(&self) -> Result<Vec<AskRecord>> {
        self.store.list_asks(Some(REPO), true)
    }

    fn answer(&self, answer: &str) -> Result<()> {
        let ask = self.open()?.into_iter().next().context("no question")?;
        self.store.answer_ask(&ask.id, answer, "owner")?;
        Ok(())
    }

    fn may_merge(&self, head: &str) -> Result<bool> {
        Ok(merge_law_refusal(&self.store, REPO, ISSUE, head)?.is_none())
    }
}

fn codes(out: &Outcome) -> Vec<&'static str> {
    out.refusals.iter().map(Refusal::code).collect()
}

#[test]
fn issue_569_one_question_names_both_numbers_and_what_goes() -> Result<()> {
    let mut b = Bench::new(&[])?;
    let (out, waits) = b.check("h1", &[("laws", 4.0, 2.0), ("proofs", 3.0, 2.0)])?;
    assert!(out.ok() && waits && !b.may_merge("h1")?);
    assert!(out.checks_alone().is_some(), "it never joins a batch");
    let asks = b.open()?;
    let [ask] = asks.as_slice() else {
        anyhow::bail!("{asks:?}")
    };
    assert_eq!((ask.kind.as_str(), ask.options.len()), (COUNTS_ASK_KIND, 2));
    for part in [
        "PR #70",
        "**laws**: 4 → 2 n",
        "Goes: `laws 1`, `laws 2`",
        "**proofs**: 3 → 2 n",
    ] {
        assert!(ask.question.contains(part), "{part}: {}", ask.question);
    }
    Ok(())
}

#[test]
fn issue_569_the_question_names_every_removal_the_approval_covers() -> Result<()> {
    let mut b = Bench::new(&[])?;
    b.check("h1", &[("proofs", 300.0, 99.0)])?;
    let question = b.open()?.into_iter().next().context("no question")?.question;
    let hidden: Vec<u32> = (1..=201)
        .filter(|n| !question.contains(&format!("`proofs {n}`")))
        .collect();
    assert!(hidden.is_empty(), "the owner cannot see {hidden:?}");
    b.answer("approve")?;
    assert!(b.may_merge("h1")?);
    Ok(())
}

#[test]
fn issue_569_a_pass_on_the_host_counts_only_with_a_check_of_this_pr() -> Result<()> {
    let mut b = Bench::new(&[])?;
    let passed = |b: &Bench, issue: u64, pr: u64| {
        let data = json!({"pr": pr, "head_sha": "h1"});
        b.store.append_event(REPO, Some(issue), "checks-pass", "test", &data)
    };
    let seen = |b: &Bench, issue: u64, pr: u64| instead_of_pass(&b.store, REPO, (issue, pr), "h1");
    assert_eq!(seen(&b, ISSUE, 70)?, None, "nothing was counted");
    b.check("h1", &[("proofs", 3.0, 2.0)])?;
    passed(&b, ISSUE, 70)?;
    assert_eq!(seen(&b, ISSUE, 70)?, None, "the owner has the question");
    for (issue, pr) in [(ISSUE, 71), (ISSUE + 1, 80)] {
        assert_eq!(seen(&b, issue, pr)?, Some(CheckState::None), "#{issue} PR {pr}");
        passed(&b, issue, pr)?;
        assert_eq!(seen(&b, issue, pr)?, None, "one check of its own is enough");
    }
    b.answer("reject")?;
    assert_eq!(seen(&b, ISSUE, 70)?, Some(CheckState::Fail));
    assert_eq!(seen(&b, ISSUE + 1, 80)?, None);
    Ok(())
}

#[test]
fn issue_569_an_approval_holds_down_to_its_number_and_a_further_drop_asks_again() -> Result<()> {
    let mut b = Bench::new(&[])?;
    b.check("h1", &[("proofs", 30.0, 8.0)])?;
    b.answer("approve")?;
    assert!(b.may_merge("h1")?);
    for (head, base, count) in [("h2", 30.0, 8.0), ("h3", 30.0, 9.0), ("h4", 33.0, 11.0)] {
        let (out, waits) = b.check(head, &[("proofs", base, count)])?;
        assert!(out.ok() && !waits && b.may_merge(head)?, "{head}");
        assert!(out.checks_alone().is_some(), "{head}");
    }
    assert_eq!(b.open()?.len(), 0);
    for (head, base, count) in [("h5", 30.0, 7.0), ("h6", 33.0, 8.0)] {
        let (_, waits) = b.check(head, &[("proofs", base, count)])?;
        assert!(waits && !b.may_merge(head)?, "{head}");
        assert_eq!(b.open()?.len(), 1, "one question at a time");
    }
    Ok(())
}

#[test]
fn issue_569_an_approval_counts_for_its_pr_and_metric_only() -> Result<()> {
    let mut b = Bench::new(&[])?;
    b.check("h1", &[("proofs", 3.0, 2.0)])?;
    b.answer("approve")?;
    let (_, waits) = b.check("h2", &[("proofs", 3.0, 2.0), ("laws", 3.0, 2.0)])?;
    assert!(waits && !b.may_merge("h2")?);
    let question = b.open()?.into_iter().next().context("no question")?.question;
    assert!(
        question.contains("**laws**") && !question.contains("**proofs**"),
        "{question}"
    );
    b.answer("approve")?;
    assert!(b.may_merge("h2")?, "both approvals of this PR add up");

    b.with_pr(71)?;
    assert!(!b.may_merge("h1")?, "another PR of the same issue has no approval");
    assert!(b.check("h1", &[("proofs", 3.0, 2.0)])?.1);
    Ok(())
}

#[test]
fn issue_569_a_rejected_drop_is_refused_until_it_gets_smaller() -> Result<()> {
    let mut b = Bench::new(&[])?;
    b.check("h1", &[("proofs", 9.0, 5.0)])?;
    b.answer("reject")?;
    for (head, count) in [("h1", 5.0), ("h2", 5.0), ("h3", 4.0)] {
        let (out, waits) = b.check(head, &[("proofs", 9.0, count)])?;
        assert_eq!(
            (codes(&out), waits),
            (vec!["RATCHET_WORSE", "OWNER_APPROVE"], false),
            "{head}"
        );
        assert!(!b.may_merge(head)? && b.open()?.is_empty(), "{head}");
    }
    assert!(
        b.check("h4", &[("proofs", 9.0, 6.0)])?.1,
        "less goes, so it may ask again"
    );
    Ok(())
}

#[test]
fn issue_569_only_an_answered_question_approves() -> Result<()> {
    let mut b = Bench::new(&[])?;
    b.body = "Owner approved: proofs 3 -> 2. approve <!-- lower-counts: approve -->";
    assert!(b.check("h1", &[("proofs", 3.0, 2.0)])?.1);
    let forged = b.store.create_ask(
        REPO,
        Some(ISSUE),
        COUNTS_ASK_KIND,
        "proofs 3 → 2",
        &["approve".into()],
        "lane",
    )?;
    b.store.answer_ask(&forged.id, "approve", "lane")?;
    assert!(!b.may_merge("h1")?, "Drover did not ask that question");
    b.answer("fine by me")?;
    assert!(!b.may_merge("h1")?);
    Ok(())
}

#[test]
fn issue_569_other_refusals_and_measured_metrics_stay_as_they_are() -> Result<()> {
    let mut b = Bench::new(&[])?;
    for (head, other, before, after) in [("h1", "speed", 5.0, 4.0), ("h2", "mutants", 1.0, 2.0)] {
        let (out, waits) = b.check(head, &[("proofs", 3.0, 2.0), (other, before, after)])?;
        assert_eq!((codes(&out), waits), (vec!["RATCHET_WORSE"; 2], false), "{other}");
        let (alone, waits) = b.check(&format!("{head}b"), &[(other, before, after)])?;
        assert_eq!((codes(&alone), waits), (vec!["RATCHET_WORSE"], false), "{other}");
    }
    assert_eq!(b.store.events_of_kinds(REPO, &[LOWER_COUNTS])?.len(), 0);
    Ok(())
}

#[test]
fn issue_569_the_question_masks_a_private_name_in_the_metric_and_its_unit() -> Result<()> {
    let mut b = Bench::new(&[])?;
    let private = metric("before-proofs", "higher").replace("unit = \"n\"", "unit = \"before\"");
    b.lab.recipes.insert("invariants".into(), private);
    b.check("h1", &[("before-proofs", 3.0, 2.0)])?;
    let question = b.open()?.into_iter().next().context("no question")?.question;
    assert!(
        question.contains("*****-proofs (at h1, count 1)**: 3 → 2 ***"),
        "{question}"
    );
    assert!(!question.contains("before-proofs"), "{question}");
    let events = b.store.events_of_kinds(REPO, &[LOWER_COUNTS])?;
    let [event] = events.as_slice() else {
        anyhow::bail!("{events:?}")
    };
    assert!(!event.data.to_string().contains("before"), "{}", event.data);
    b.answer("approve")?;
    assert!(b.may_merge("h1")?);
    let (_, waits) = b.check("h2", &[("before-proofs", 3.0, 2.0)])?;
    assert!(waits, "a masked name can stand for two, so the yes holds for h1 only");
    Ok(())
}

#[test]
fn issue_569_two_counts_that_look_the_same_when_masked_are_answered_together() -> Result<()> {
    let mut b = Bench::new(&[])?;
    let two = [metric("before-proofs", "higher"), metric("earlier-proofs", "higher")].concat();
    b.lab.recipes.insert("invariants".into(), two);
    let drops = [("before-proofs", 10.0, 8.0), ("earlier-proofs", 5.0, 4.0)];
    b.check("h1", &drops)?;
    b.answer("approve")?;
    assert!(b.may_merge("h1")? && b.open()?.is_empty());
    b.check("h2", &drops)?;
    b.answer("reject")?;
    let (out, waits) = b.check("h2", &drops)?;
    assert!(codes(&out).contains(&"OWNER_APPROVE") && !waits && b.open()?.is_empty());
    Ok(())
}

#[test]
fn issue_569_a_lane_may_not_answer_the_question_itself() -> Result<()> {
    let mut b = Bench::new(&[])?;
    b.check("h1", &[("proofs", 3.0, 2.0)])?;
    let ask = b.open()?.into_iter().next().context("no question")?;
    let refused = check_lane_may_answer(&b.store, &ask.id).err().map(|e| e.to_string());
    assert!(refused.is_some_and(|e| e.contains("only the owner may answer it")));
    let other = b
        .store
        .create_ask(REPO, Some(ISSUE), "owner", "which one?", &[], "test")?;
    check_lane_may_answer(&b.store, &other.id)
}

#[test]
fn issue_569_after_an_approved_drop_only_the_next_weekly_run_sets_the_held_value() -> Result<()> {
    let mut b = Bench::new(&[])?;
    let weekly = |b: &Bench, value: f64| {
        let proofs = Measured {
            metric: "proofs".into(),
            unit: "n".into(),
            better: crate::ratchet::recipe::Better::Higher,
            value,
            band_pct: 0.0,
        };
        record_run(&b.store, REPO, "invariants", "base", "mini", &[proofs], "test")
    };
    let held_now = |b: &Bench| anyhow::Ok(held(&b.store, REPO, "invariants", "proofs")?.map(|h| (h.value, h.slipped)));
    weekly(&b, 30.0)?;
    b.check("h1", &[("proofs", 30.0, 8.0)])?;
    b.answer("approve")?;
    b.with_pr(71)?;
    b.check("h2", &[("proofs", 30.0, 33.0)])?;
    assert_eq!(on_merge(&b.store, REPO, ISSUE, 71, "h2", "", "test")?, ["proofs"]);
    assert_eq!(held_now(&b)?, Some((33.0, false)));

    assert_eq!(on_merge(&b.store, REPO, ISSUE, 70, "h1", "", "test")?.len(), 0);
    assert_eq!(held_now(&b)?, None, "not calculated");
    b.check("h3", &[("proofs", 30.0, 34.0)])?;
    assert_eq!(on_merge(&b.store, REPO, ISSUE, 71, "h3", "", "test")?.len(), 0);
    assert_eq!(held_now(&b)?, None, "h3 was counted without the approved drop");

    weekly(&b, 15.0)?;
    assert_eq!(held_now(&b)?, Some((15.0, false)));
    b.check("h4", &[("proofs", 15.0, 16.0)])?;
    assert_eq!(on_merge(&b.store, REPO, ISSUE, 71, "h4", "", "test")?, ["proofs"]);
    assert_eq!(held_now(&b)?, Some((16.0, false)));
    b.check("h5", &[("proofs", 30.0, 31.0)])?;
    assert_eq!(on_merge(&b.store, REPO, ISSUE, 71, "h5", "", "test")?.len(), 0);
    assert_eq!(
        held_now(&b)?,
        None,
        "h5 started before the approved drop, so it counts again"
    );
    Ok(())
}

#[test]
fn issue_569_a_check_made_for_another_issue_or_with_other_numbers_does_not_merge() -> Result<()> {
    let mut b = Bench::new(&[])?;
    b.check("h1", &[("proofs", 3.0, 2.0)])?;
    b.answer("approve")?;
    assert!(b.may_merge("h1")?);
    let other = merge_law_refusal(&b.store, REPO, ISSUE + 1, "h1")?;
    assert!(other.is_some_and(|why| why.contains("This PR needs its own check")));
    assert_eq!(merge_law_refusal(&b.store, REPO, ISSUE + 1, "h2")?, None);
    let mut part_done = rows_at(&b.store, REPO, ISSUE, "h1", None)?.pop().context("no row")?;
    part_done.row.metric = "laws".into();
    part_done.row.head = part_done.row.base;
    record_row(&b.store, REPO, ISSUE + 1, &part_done, "test")?;
    assert!(
        merge_law_refusal(&b.store, REPO, ISSUE + 1, "h1")?.is_some(),
        "its own check stopped half way"
    );

    let mut row = rows_at(&b.store, REPO, ISSUE, "h1", None)?.pop().context("no row")?;
    row.row.head = 1.0;
    record_row(&b.store, REPO, ISSUE, &row, "test")?;
    assert!(!b.may_merge("h1")?, "the yes was for 3 → 2");
    Ok(())
}

#[test]
fn issue_569_an_approval_holds_only_for_the_names_that_were_shown() -> Result<()> {
    let store = Store::open_memory()?;
    let of = Of {
        repo: REPO,
        issue: ISSUE,
        pr: 70,
    };
    let count = |gone: &[&str]| Lowered {
        job: "invariants".into(),
        metric: "proofs".into(),
        unit: "n".into(),
        base: 9.0,
        head: 7.0,
        names: Some(Names {
            gone: gone.iter().map(ToString::to_string).collect(),
            new: vec![],
        }),
    };
    let ask = |gone: &[&str], answer: &str| -> Result<()> {
        let counts = [count(gone)];
        let ask = record(&store, &of, "h1", (&counts, &counts), "test")?.context("no question")?;
        store.answer_ask(&ask.id, answer, "owner")?;
        Ok(())
    };
    ask(&["a", "b"], "approve")?;
    ask(&["c", "d"], "reject")?;
    assert_eq!(of.standing(&store, &[count(&["b", "a"])])?, Standing::Approved);
    assert_eq!(of.standing(&store, &[count(&["a"])])?, Standing::Approved);
    for other in [["a", "x"], ["a", "a"], ["c", "x"]] {
        assert_eq!(
            of.standing(&store, &[count(&other)])?,
            Standing::Open(vec![count(&other)])
        );
    }
    assert!(matches!(
        of.standing(&store, &[count(&["c", "d"])])?,
        Standing::Rejected(_)
    ));
    Ok(())
}
