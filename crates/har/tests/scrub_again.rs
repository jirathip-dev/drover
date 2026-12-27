use anyhow::Result;
use drover_har::analyze::{findings, AnalysisConfig, Unsafe};
use drover_har::scrub::scrub_json;
use serde_json::json;

const TOKEN: &str = "ghp_SYNTHETIC_ONLY";

#[test]
fn a_scrubbed_capture_gives_the_same_findings_when_it_is_scrubbed_again() -> Result<()> {
    let app = "https://app.example";
    for (url, params) in [
        (format!("{app}/open?next={TOKEN}"), vec!["next"]),
        (format!("{app}/open?token=abc"), vec!["token"]),
        (format!("{app}/open?{TOKEN}"), vec!["query"]),
        (format!("{app}/open?{TOKEN}=1"), vec!["query"]),
        (format!("{app}/open#{TOKEN}"), vec!["fragment"]),
        (format!("{app}/open#next={TOKEN}"), vec!["next"]),
        (format!("{app}/open#{TOKEN}=1"), vec!["fragment"]),
        (format!("{app}/open/{TOKEN}/rows"), vec!["path"]),
        (format!("{app}/open/rows;{TOKEN}"), vec!["path"]),
        (format!("{app}/open/id:{TOKEN}"), vec!["path"]),
        (format!("{app}/open/next={TOKEN}"), vec!["next"]),
        ("https://me:pass@app.example/open".to_string(), vec!["userinfo"]),
        (format!("{app}/open?page=2"), vec![]),
    ] {
        let raw = json!({"log": {"version": "1.2", "entries": [{
            "request": {"method": "GET", "url": url},
            "response": {
                "status": 200,
                "headers": [{"name": "Set-Cookie", "value": "sid=abc; Path=/"}],
                "content": {"size": 10}
            }
        }]}});
        let first = scrub_json("home", &raw.to_string())?;
        let json = first.to_json_pretty()?;
        assert!(!json.contains(TOKEN), "{url}: {json}");
        let again = scrub_json("home", &json)?;
        assert_eq!(again.to_json_pretty()?, json, "{url}");

        let cfg = AnalysisConfig::default();
        let found = findings(&[first], &cfg);
        assert_eq!(findings(&[again], &cfg), found, "{url}");
        let secret = found.iter().filter_map(|f| match &f.kind {
            Unsafe::SecretInUrl { param } => Some(param.as_str()),
            _ => None,
        });
        assert_eq!(secret.collect::<Vec<_>>(), params, "{url}");
    }
    Ok(())
}
