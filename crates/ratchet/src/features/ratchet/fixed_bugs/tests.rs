use super::*;
use crate::host::fake::FakeHost;
use crate::ratchet::bugs::scan_bugs;
use crate::ratchet::check::Pr;
use crate::ratchet::recipe::Lang;
use crate::test_support::FakeLab;

const REPO: &str = "demo";

fn import(store: &Store, host: &FakeHost) -> Result<()> {
    let cfg = RepoConfig {
        private_names: vec!["unavailable".into()],
        ..RepoConfig::default()
    };
    import_closed(StoreAccess::Direct(store), host, REPO, &cfg, "test")
}

fn host_with_old_bugs() -> Result<FakeHost> {
    let host = FakeHost::new();
    for (label, closed) in [("Bug", true), ("repro", true), ("bug", false), ("enhancement", true)] {
        let issue = host.create_issue("old", "", &[label.into()])?;
        if closed {
            host.close_issue(issue.number)?;
        }
    }
    Ok(host)
}

#[test]
fn bug_273_tests_of_bugs_closed_before_drover_count() -> Result<()> {
    let (store, host) = (Store::open_memory()?, host_with_old_bugs()?);
    let numbers: Vec<u64> = host.list_all_issues()?.iter().map(|i| i.number).collect();
    let root = std::env::temp_dir().join(format!("drv-old-bugs-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    std::fs::create_dir_all(root.join("tests"))?;
    let linked: String = numbers
        .iter()
        .chain(&[999])
        .map(|n| format!("#[test]\nfn bug_{n}_stays_fixed() {{\n    assert_eq!(1 + 1, 2);\n}}\n"))
        .collect();
    std::fs::write(root.join("tests/old.rs"), linked)?;
    let counted = || -> Result<usize> {
        let fixed = fixed_bug_issues(&store, REPO)?;
        Ok(scan_bugs(&root, Some(Lang::Rust), Some(&fixed))?.count)
    };
    assert_eq!(counted()?, 0);

    import(&store, &host)?;
    assert_eq!(
        fixed_bug_issues(&store, REPO)?,
        numbers.iter().take(2).copied().collect()
    );
    assert_eq!(counted()?, 2, "not the open bug, the enhancement or an unknown number");
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[test]
fn bug_273_a_count_from_before_the_import_is_measured_again() -> Result<()> {
    let (store, host) = (Store::open_memory()?, host_with_old_bugs()?);
    let metric = |name: &str| {
        format!("[[metric]]\nname = \"{name}\"\nunit = \"n\"\nbetter = \"higher\"\nmeasure = \"true\"\nguard = \"pr\"\npaths = [\"**\"]\n")
    };
    let measured = || -> Result<Vec<String>> {
        let mut lab = FakeLab {
            recipes: [
                ("bug-tests".into(), metric("bugs-covered")),
                ("speed-app".into(), metric("status-ms")),
            ]
            .into(),
            values: [].into(),
            changed: vec!["src/main.rs".into()],
            measured: Vec::new(),
            broken: Vec::new(),
            law_change: None,
        };
        let pr = Pr {
            repo: REPO,
            issue: 7,
            head_sha: "h1",
            body: "",
        };
        crate::ratchet::check::run(&store, &pr, Some(&mut lab), "test")?;
        lab.measured.sort();
        Ok(lab.measured)
    };
    assert_eq!(measured()?, ["bugs-covered", "status-ms"]);
    assert!(measured()?.is_empty(), "both rows are used again");
    import(&store, &host)?;
    assert_eq!(measured()?, ["bugs-covered"]);
    assert!(measured()?.is_empty(), "and the new count is used again");
    Ok(())
}

#[test]
fn bug_273_the_first_answer_of_the_host_stays() -> Result<()> {
    let (store, host) = (Store::open_memory()?, host_with_old_bugs()?);
    import(&store, &host)?;
    let first = fixed_bug_issues(&store, REPO)?;

    let later = host.create_issue("made by a lane", "", &["bug".into()])?;
    host.close_issue(later.number)?;
    host.reopen_issue(first.first().copied().unwrap_or_default())?;
    import(&store, &host)?;
    host.with_state(|s| s.fail_list_issues = true)?;
    import(&store, &host)?;
    assert_eq!(fixed_bug_issues(&store, REPO)?, first);
    assert_eq!(store.events_of_kinds(REPO, &[IMPORTED, IMPORT_FAILED])?.len(), 1);
    Ok(())
}

#[test]
fn bug_273_an_outage_changes_nothing_and_is_tried_again_after_an_hour() -> Result<()> {
    let (store, host) = (Store::open_memory()?, host_with_old_bugs()?);
    store.append_event(REPO, Some(70), "queued", "test", &json!({ "labels": ["bug"] }))?;
    store.append_event(REPO, Some(70), "merged", "test", &json!({}))?;
    let hour_ago = Store::now_ts().saturating_sub(RETRY_SECS);
    host.with_state(|s| s.fail_list_issues = true)?;
    import(&store, &host)?;
    let failed = store.events_of_kinds(REPO, &[IMPORT_FAILED])?;
    assert_eq!(
        failed.iter().map(|e| e.data.clone()).collect::<Vec<_>>(),
        [json!({ "error": "host *** listing issues" })]
    );
    assert_eq!(fixed_bug_issues(&store, REPO)?, BTreeSet::from([70]));

    host.with_state(|s| s.fail_list_issues = false)?;
    import(&store, &host)?;
    assert_eq!(
        fixed_bug_issues(&store, REPO)?,
        BTreeSet::from([70]),
        "asked again too soon"
    );

    let other = Store::open_memory()?;
    other.append_event_at(hour_ago, REPO, None, IMPORT_FAILED, "test", &json!({}))?;
    import(&other, &host)?;
    assert_eq!(fixed_bug_issues(&other, REPO)?.len(), 2);
    Ok(())
}
