use super::{build, bundled, merge, queued, state};
use crate::config::RepoConfig;
use crate::tests::demo_service;
use anyhow::Result;

#[test]
fn an_issue_named_after_the_closing_list_stays_open() -> Result<()> {
    for (text, open) in [
        ("Fixes #4, #1 and #2. #3 is not done here.", vec![3]),
        ("**Fixes #4, #1, and #2.** #3 is not done here.", vec![3]),
        ("Fixes: #4 (#1 comes later), closes #2 and #3", vec![1]),
        ("Fixes #4; #1, #2 and #3 stay open", vec![1, 2, 3]),
        ("Fixes #4, #1 and #2.\n#3's change is not done here.", vec![3]),
        ("Fixes #4, #1 and #2.\nRefs [#3](http://h/issues/3), not done.", vec![3]),
        (
            "Fixes #4, #1 and #2.\nRefs [the icons](http://h/issues/3), not done.",
            vec![3],
        ),
        ("Fixes #4, #1 and #2.\nLeft for later:#3", vec![3]),
        ("Fixes #4, #1 and #2.\nLeft for later: demo#3/#2.", vec![3]),
        ("Fixes #4;#1, #2 and #3 stay open", vec![1, 2, 3]),
        (
            "Fixes:#4, demo#1 and [#2](http://h/issues/2), [#3](http://h/issues/3)",
            vec![],
        ),
        ("Fixes #4. The colour is #3a3 and not &#3;", vec![]),
        ("Refs #4\nFixes #1 and #2", vec![3]),
        (
            "Refs #4\nFixes #1. This does not close #2. Fixes org/other#3",
            vec![2, 3],
        ),
    ] {
        let (svc, host, lanes) = demo_service(RepoConfig::default())?;
        let issues = queued(&svc, &host, &["One", "Two", "Three"])?;
        let bundle = bundled(&svc, &issues, true)?;
        assert_eq!(bundle, 4);
        build(&svc, &host, &lanes, bundle, text)?;
        merge(&svc, &lanes, bundle)?;
        for n in issues {
            let want = if open.contains(&n) { "open" } else { "closed" };
            assert_eq!(state(&host, n)?, want, "#{n} after `{text}`");
        }
        assert_eq!(state(&host, bundle)?, "closed", "the bundle after `{text}`");
    }
    Ok(())
}
