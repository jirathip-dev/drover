use super::MovedRef;
use crate::config::RepoConfig;
use crate::git::git_with_auth;
use crate::model::HistoryBundle;
use anyhow::Result;
use drover_leakscan::{scan_commits, scan_identities, scan_labeled_texts, ScanReport};
use std::collections::BTreeSet;
use std::path::Path;

pub(super) fn history_bundle(bundle: &HistoryBundle, target: &RepoConfig, private_names: &[String]) -> ScanReport {
    let mut pairs: Vec<(String, &str)> = Vec::new();
    if target.has_public_tracker() {
        pairs.push(("source slug".into(), bundle.source_slug.as_str()));
    }
    for i in &bundle.issues {
        pairs.push((format!("issue#{}:title", i.number), i.title.as_str()));
        pairs.push((format!("issue#{}:body", i.number), i.body.as_str()));
        pairs.extend(
            i.labels
                .iter()
                .map(|l| (format!("issue#{}:label", i.number), l.as_str())),
        );
        for (idx, c) in i.comments.iter().enumerate() {
            pairs.push((format!("issue#{}:comment#{}", i.number, idx + 1), c.body.as_str()));
        }
    }
    for p in &bundle.prs {
        pairs.push((format!("pr#{}:title", p.number), p.title.as_str()));
        pairs.push((format!("pr#{}:body", p.number), p.body.as_str()));
        pairs.push((format!("pr#{}:branch", p.number), p.head_branch.as_str()));
        pairs.extend(p.labels.iter().map(|l| (format!("pr#{}:label", p.number), l.as_str())));
        for (idx, c) in p.comments.iter().enumerate() {
            pairs.push((format!("pr#{}:comment#{}", p.number, idx + 1), c.body.as_str()));
        }
    }
    let mut report = scan_labeled_texts(pairs.iter().map(|(loc, text)| (loc.as_str(), *text)), private_names);
    let of_issues = bundle.issues.iter().filter_map(|i| i.author.as_deref());
    let of_prs = bundle.prs.iter().filter_map(|p| p.author.as_deref());
    let comments = bundle.issues.iter().flat_map(|i| &i.comments);
    let of_comments = comments.chain(bundle.prs.iter().flat_map(|p| &p.comments));
    report.extend(scan_identities("issue-author", of_issues, private_names));
    report.extend(scan_identities("pr-author", of_prs, private_names));
    let of_comments = of_comments.map(|c| c.author.as_str());
    report.extend(scan_identities("comment-author", of_comments, private_names));
    report
}

pub(super) fn refs(bare: &Path, refs: &[MovedRef], private_names: &[String]) -> Result<ScanReport> {
    let tags = git_with_auth(
        &RepoConfig::default(),
        &["for-each-ref", "--format=%(contents)", "refs/tags"],
        Some(bare),
    )?;
    let taggers = git_with_auth(
        &RepoConfig::default(),
        &["for-each-ref", "--format=%(taggername) %(taggeremail)", "refs/tags"],
        Some(bare),
    )?;
    let names: Vec<&str> = refs.iter().map(|r| r.name.as_str()).collect();
    let texts = [("branch and tag names", names.join("\n")), ("tag-message", tags)];
    let mut report = scan_labeled_texts(texts.iter().map(|(at, text)| (*at, text.as_str())), private_names);
    report.extend(scan_identities("tag-author", taggers.lines(), private_names));
    let tips: BTreeSet<&str> = refs.iter().map(|r| r.sha.as_str()).collect();
    if !tips.is_empty() {
        let tips: Vec<&str> = tips.into_iter().collect();
        report.extend(scan_commits(bare, &tips, private_names)?);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderKind;

    #[test]
    fn bug_555_a_private_name_in_the_old_address_stops_a_move_to_a_public_tracker() {
        let bundle = HistoryBundle {
            source_provider: "anvil".into(),
            source_slug: "globex/app".into(),
            issues: Vec::new(),
            prs: Vec::new(),
        };
        for (provider, found) in [(ProviderKind::Github, true), (ProviderKind::Anvil, false)] {
            let target = RepoConfig {
                provider,
                ..RepoConfig::default()
            };
            let report = history_bundle(&bundle, &target, &["Globex".into()]);
            assert_eq!(report.summary().contains("private-name in source slug"), found);
        }
    }
}
