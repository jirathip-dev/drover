use super::*;
use crate::config::ProviderKind;
use crate::host::fake::FakeHost;
use anyhow::Context as _;

fn tracker(provider: ProviderKind) -> (FakeHost, Arc<dyn RepoHost>) {
    let host = FakeHost::new();
    let cfg = RepoConfig {
        provider,
        private_names: ["Globex", "ab"].map(String::from).to_vec(),
        ..RepoConfig::default()
    };
    let guarded = without_private_names(Arc::new(host.clone()), &cfg);
    (host, guarded)
}

#[test]
fn a_public_tracker_gets_no_text_with_a_private_name() -> Result<()> {
    let (host, guarded) = tracker(ProviderKind::Github);
    let issue = guarded.create_issue("For GLOBEX", "about globex.csv", &[])?.number;
    let there = host.get_issue(issue)?;
    assert_eq!(
        (there.title.as_str(), there.body.as_str()),
        ("For ***", "about ***.csv")
    );

    guarded.comment_issue(issue, "Globex says so")?;
    guarded.comment_issue_in_parts(issue, "all of Globex")?;
    let comments = host.with_state(|s| s.comments.clone())?;
    let texts: Vec<_> = comments.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(texts, ["*** says so", "all of ***"]);

    guarded.edit_issue_body(issue, "about Globex")?;
    assert_eq!(host.get_issue(issue)?.body, "about ***");

    let pr = guarded
        .create_pr("Globex", "by Globex", "drover/issue-1", "staging")?
        .number;
    let there = host.get_pr(pr)?;
    assert_eq!((there.title.as_str(), there.body.as_str()), ("***", "by ***"));
    guarded.edit_pr(pr, Some("Globex again"), Some("for Globex"))?;
    let there = host.get_pr(pr)?;
    assert_eq!((there.title.as_str(), there.body.as_str()), ("*** again", "for ***"));

    let label = ["globex".to_string()];
    for refused in [
        guarded.add_labels(issue, &label).err(),
        guarded.create_issue("Fine", "", &label).err(),
    ] {
        let why = refused.context("the label was sent")?.to_string();
        assert!(why.contains("a label holds a private name"), "{why}");
        assert!(!why.to_lowercase().contains("globex"), "{why}");
    }
    assert_eq!(host.list_issues(false)?.len(), 1);
    Ok(())
}

#[test]
fn a_private_tracker_gets_every_text_as_it_is() -> Result<()> {
    let (host, guarded) = tracker(ProviderKind::Anvil);
    let issue = guarded.create_issue("For Globex", "about Globex", &[])?.number;
    assert_eq!(host.get_issue(issue)?.title, "For Globex");
    Ok(())
}

#[test]
fn nothing_goes_to_a_public_tracker_while_the_names_are_unknown() -> Result<()> {
    let host = FakeHost::new();
    let cfg = RepoConfig {
        provider: ProviderKind::Github,
        private_names_files: vec!["/nonexistent/names.txt".into()],
        ..RepoConfig::default()
    };
    let guarded = without_private_names(Arc::new(host.clone()), &cfg);
    let refused = guarded.create_issue("Fine", "", &[]).err().context("it was sent")?;
    assert!(refused.to_string().contains("/nonexistent/names.txt"), "{refused}");
    assert!(cfg.refuse_typed_names([("title", "Fine")]).is_err());
    assert_eq!(host.list_issues(false)?.len(), 0);
    Ok(())
}

#[test]
fn every_call_of_a_host_is_passed_on() -> Result<()> {
    let calls = |text: &str| -> Vec<String> {
        let names = text.lines().filter_map(|l| l.trim().strip_prefix("fn "));
        names
            .filter_map(|l| l.split_once("(&self").map(|(name, _)| name.to_string()))
            .collect()
    };
    let source = include_str!("../../../../hosts/src/lib.rs");
    let (_, wanted) = source.split_once("pub trait RepoHost").context("no trait")?;
    let (wanted, _) = wanted.split_once("\n}\n").context("no end")?;
    let there = calls(include_str!("../public.rs"));
    let missing: Vec<_> = calls(wanted).into_iter().filter(|c| !there.contains(c)).collect();
    assert!(missing.is_empty(), "{missing:?}");
    Ok(())
}
