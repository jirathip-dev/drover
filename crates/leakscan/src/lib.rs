mod git;
mod identity;
mod patterns;

use serde::{Deserialize, Serialize};

pub use git::{scan_bare_commits, scan_commits};
pub use identity::scan_identities;
use patterns::{scan_text, Names};

/// One detected secret or private-name hit; never contains the raw secret value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeakFinding {
    pub kind: String,
    pub location: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

/// Aggregated result of a leak scan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanReport {
    pub findings: Vec<LeakFinding>,
}

impl ScanReport {
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }

    pub fn extend(&mut self, other: Self) {
        self.findings.extend(other.findings);
    }

    #[must_use]
    pub fn summary(&self) -> String {
        if self.findings.is_empty() {
            return "clean".into();
        }
        let is_identity = |f: &&LeakFinding| f.kind == identity::PRIVATE_IDENTITY;
        let (identities, others): (Vec<_>, Vec<_>) = self.findings.iter().partition(is_identity);
        let shown: Vec<String> = identities
            .iter()
            .chain(&others)
            .take(8)
            .map(|f| match f.line {
                Some(line) => format!("{} in {}:{}", f.kind, f.location, line),
                None => format!("{} in {}", f.kind, f.location),
            })
            .collect();
        let extra = self.findings.len().saturating_sub(shown.len());
        let mut summary = shown.join("; ");
        if extra > 0 {
            summary.push_str(&format!(" (+{extra} more)"));
        }
        if !identities.is_empty() {
            summary.push_str(&format!(". {}", identity::ADVICE));
        }
        summary
    }
}

/// Scan a labeled collection of text items (such as issues, PRs, and comments).
#[must_use]
pub fn scan_labeled_texts<'a>(
    items: impl IntoIterator<Item = (&'a str, &'a str)>,
    private_names: &[String],
) -> ScanReport {
    let (mut report, names) = (ScanReport::default(), Names::new(private_names));
    for (location, text) in items {
        report.findings.extend(scan_text(location, text, &names));
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_text_and_scanner_fragments_pass() {
        let safe = "prefixes ghp_ and github_pat_ and AKIA1234 and -----BEGIN CERTIFICATE-----";
        let report = scan_labeled_texts([("doc.md", safe)], &["AcmeCorp".into()]);
        assert!(report.is_clean(), "unexpected hits: {:?}", report.findings);
    }

    #[test]
    fn a_private_name_is_found_anywhere_in_a_line() {
        let names = ["AcmeCorp", " Umbrella ", "\u{c9}toile", "ab", ""].map(String::from);
        for (text, hit) in [
            ("acmecorp", true),
            ("xACMECORPx", true),
            ("an aacmecorp", true),
            ("for umbrella", true),
            ("chez \u{c9}TOILE", true),
            ("acmecor", false),
            ("ab umbrell", false),
        ] {
            assert_eq!(!scan_labeled_texts([("doc", text)], &names).is_clean(), hit, "{text}");
        }
    }

    #[test]
    fn a_private_name_is_found_in_any_case_also_outside_ascii() {
        for (name, text, hit) in [
            ("Étoile", "chez étoile", true),
            ("étoile", "xÉTOILEx", true),
            ("Жук", "для ЖУКА", true),
            ("Σίσυφος", "ΣΊΣΥΦΟΣ", true),
            ("Straße", "STRASSE 5", true),
            ("STRASSE", "straße", false),
            ("Étoile", "etoile", false),
        ] {
            let found = !scan_labeled_texts([("doc", text)], &[name.into()]).is_clean();
            assert_eq!(found, hit, "{name} in {text}");
        }
    }

    #[test]
    fn real_length_tokens_private_keys_and_private_names_fail() {
        let gh = format!("{}{}", concat!("gh", "p_"), "A1b2C3d4E5f6G7h8I9j0K1l2");
        let pat = format!("{}{}", concat!("github_", "pat_"), "11ABCDEF_0123456789abcdef");
        let ant = format!("{}{}", concat!("sk-", "ant-"), "api03-abcdefghijklmnopqrstuvwx");
        let aws = format!("{}{}", concat!("AK", "IA"), "IOSFODNN7EXAMPLE");
        let pem = format!("-----BEGIN RSA {}", concat!("PRIV", "ATE KEY-----"));
        let report = scan_labeled_texts(
            [
                ("a.txt", gh.as_str()),
                ("b.txt", pat.as_str()),
                ("c.txt", ant.as_str()),
                ("d.txt", aws.as_str()),
                ("e.pem", pem.as_str()),
                ("f.md", "Deploying for acmecorp production"),
            ],
            &["AcmeCorp".into()],
        );
        let kinds: Vec<&str> = report.findings.iter().map(|f| f.kind.as_str()).collect();
        assert!(kinds.contains(&"github-classic-token"), "{kinds:?}");
        assert!(kinds.contains(&"github-pat"), "{kinds:?}");
        assert!(kinds.contains(&"anthropic-key"), "{kinds:?}");
        assert!(kinds.contains(&"aws-access-key"), "{kinds:?}");
        assert!(kinds.contains(&"private-key"), "{kinds:?}");
        assert!(kinds.contains(&"private-name"), "{kinds:?}");
        let summary = report.summary();
        assert!(!summary.contains(&gh));
        assert!(!summary.contains(&ant));
    }
}
