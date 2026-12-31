use anyhow::Result;
use drover_har::redact::{prose_secret_leak, redact_lines};
use std::path::Path;

#[test]
fn bug_162_source_tree_has_no_raw_secret_tokens_and_scrubs_all_synthetic_prefixes() -> Result<()> {
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let ghp_prefix = concat!("gh", "p_");
    let mut stack = vec![crates_dir];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                if path.file_name().and_then(|n| n.to_str()) != Some("target") {
                    stack.push(path);
                }
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let src = std::fs::read_to_string(&path)?;
                for after in src.split(ghp_prefix).skip(1) {
                    let alnum = after.bytes().take_while(u8::is_ascii_alphanumeric).count();
                    assert!(
                        alnum < 20,
                        "raw GitHub token literal in {} (construct synthetic tokens with concat!)",
                        path.display()
                    );
                }
            }
        }
    }

    for (prefix, rest) in [
        (concat!("gh", "p_"), "1234567890abcdef1234"),
        (concat!("gh", "o_"), "1234567890abcdef1234"),
        (concat!("gh", "s_"), "1234567890abcdef1234"),
        (concat!("github_", "pat_"), "1234567890abcdef1234"),
        (concat!("sk", "-"), "1234567890abcdef1234"),
        (concat!("AKI", "A"), "1234567890ABCDEF"),
        (concat!("xox", "b-"), "1234567890abcdef1234"),
    ] {
        let token = format!("{prefix}{rest}");
        let text = format!("X-Custom-Token: {token}\nGET https://app.example/v1/{token}/export?q={token}");
        let clean = redact_lines(&text);
        assert!(!clean.contains(&token), "synthetic token leaked after scrub: {clean}");
        assert_eq!(prose_secret_leak(&clean), None, "{clean}");
    }
    Ok(())
}
