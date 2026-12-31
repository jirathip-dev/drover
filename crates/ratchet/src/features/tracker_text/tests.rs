use super::*;
use crate::config::ProviderKind;
use crate::db::Store;

const TOKEN: &str = concat!("ghp_", "1234567890abcdef1234");

fn repo(provider: ProviderKind) -> RepoConfig {
    RepoConfig {
        provider,
        private_names: vec!["SecretClient".into()],
        ..RepoConfig::default()
    }
}

#[test]
fn a_private_tracker_gets_the_rest_of_a_text_and_a_public_one_nothing_of_it() {
    let text = format!("The import for SecretClient fails.\nIt sent {TOKEN} to the host.");
    let shown = clean(&repo(ProviderKind::Anvil), &text);
    let text_left = "The import for *** fails.\nIt sent <redacted> to the host.";
    assert_eq!(
        shown,
        Ok(Cleaned {
            text: text_left.into(),
            redacted: true
        })
    );
    assert_eq!(clean(&repo(ProviderKind::Github), &text), Err(Held::Secret));
}

#[test]
fn a_secret_that_cannot_be_cut_out_holds_the_text_on_every_tracker() {
    let pem = format!("-----BEGIN RSA {}\nMIIEabc\n", concat!("PRIV", "ATE KEY-----"));
    for provider in [ProviderKind::Anvil, ProviderKind::Github] {
        assert_eq!(clean(&repo(provider), &pem), Err(Held::Secret));
    }
}

#[test]
fn a_text_is_held_when_the_names_file_is_missing() {
    let mut cfg = repo(ProviderKind::Github);
    cfg.private_names_files.push("/nowhere/names.txt".into());
    assert_eq!(clean(&cfg, "Hooli asks for it."), Err(Held::Names));
}

#[test]
fn a_finding_about_security_stays_off_a_public_tracker_only() {
    let (public, private) = (repo(ProviderKind::Github), repo(ProviderKind::Anvil));
    for text in [
        "[P1] [security] The admin page has no login check.",
        "1. An unauthenticated caller can delete every repo.",
        "See CVE-2026-1234 in the parser.",
        "The path allows directory traversal.",
        "SQL injection through the name field",
    ] {
        assert_eq!(clean_finding(&public, text), Err(Held::Security), "{text}");
        assert!(clean_finding(&private, text).is_ok_and(|c| !c.redacted && c.text == text));
        assert!(clean(&public, text).is_ok(), "only findings are held: {text}");
    }
}

#[test]
fn ordinary_review_text_goes_through_unchanged() {
    let public = repo(ProviderKind::Github);
    for text in [
        "1. [P1] `parse_row` drops the last column.\n2. No test covers an empty input.",
        "The lock in `crates/store/src/db.rs:120` is held across the call, so two drives wait for each other.",
        "- The basic case works. Session handling and token counts are wrong for an empty list.",
        "```rust\nlet key = map.get(&id).copied();\n```\nReturns `None` when `id` is 0.",
    ] {
        assert_eq!(
            clean_finding(&public, text),
            Ok(Cleaned {
                text: text.into(),
                redacted: false
            })
        );
    }
}

#[test]
fn a_held_text_is_kept_whole_and_the_owner_is_asked_once_without_the_secret() -> Result<()> {
    let store = Store::open_memory()?;
    let access = StoreAccess::Direct(&store);
    let origin = Origin {
        repo: "demo",
        issue: Some(4),
        what: "review findings",
        actor: "test",
    };
    let mut opened = Vec::new();
    for text in [format!("first {TOKEN}"), format!("second {TOKEN}")] {
        let posted = origin.post(access, &text, clean(&repo(ProviderKind::Github), &text))?;
        assert_eq!(posted.held, Some(Held::Secret));
        assert!(posted.text.contains("`drover held "), "{}", posted.text);
        assert!(!posted.text.contains(TOKEN), "{}", posted.text);
        assert!(origin.ask(access, &posted, &mut opened)?.is_some());
    }
    let kept: Vec<String> = store.held_texts()?.into_iter().map(|h| h.text).collect();
    assert_eq!(kept, [format!("second {TOKEN}"), format!("first {TOKEN}")]);
    let asked = opened.first().map_or_default(|a| a.question.clone());
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert!(
        asked.contains("review findings of `demo#4`") && asked.contains("`drover held 1`") && !asked.contains(TOKEN),
        "{asked}"
    );
    let events = store.recent_events(Some("demo"), 20)?;
    assert_eq!(events.iter().filter(|e| e.kind == EVENT_HELD).count(), 2);
    assert!(events.iter().all(|e| !e.data.to_string().contains(TOKEN)));
    Ok(())
}
