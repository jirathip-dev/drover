use crate::config::RepoConfig;
use crate::db::{Store, StoreAccess};
use crate::host::RepoHost;
use crate::model::{AskRecord, HostPr};
use crate::ratchet::invariants::{
    diff_law_lists, law_ask_question, scan_law_gates_dir, short_digest, LAW_APPROVE_OPTION, LAW_ASK_KIND,
    LAW_REJECT_OPTION,
};
use crate::ratchet::store::{
    has_open_law_ask, latest_law_digest_at_head, law_approval, record_law_change, LawApproval,
};
use anyhow::{Context, Result};
use std::path::Path;
use std::process::Command;

pub(crate) const CI_EDIT_ASK_KIND: &str = "ci-edit";
pub(crate) const CI_EDIT_APPROVE_OPTION: &str = "Approve CI file edits";
pub(crate) const CI_EDIT_REJECT_OPTION: &str = "Reject CI file edits";

const DEFAULT_PROTECTED_PREFIXES: &[&str] = &[".github/workflows/", "azure-pipelines/", ".azure-pipelines/"];

fn is_azure_pipeline(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let yaml = [".yml", ".yaml"].iter().any(|end| name.ends_with(end));
    yaml && name.starts_with("azure-pipelines")
}

fn repo_policy_dir_prefix(need: crate::needs::Need) -> Option<&'static str> {
    let p = crate::needs::path(need);
    p.find('/').and_then(|idx| p.get(..=idx))
}

#[must_use]
pub(crate) fn touched_ci_paths(files: &[String], extra: &[String]) -> Vec<String> {
    let gatekeeper_dir = repo_policy_dir_prefix(crate::needs::Need::GatekeeperConfig);
    let drover_dir = repo_policy_dir_prefix(crate::needs::Need::PrBody);
    let mut out = Vec::new();
    for raw in files {
        let norm = raw.trim().trim_start_matches("./").trim_start_matches('/');
        if norm.is_empty() {
            continue;
        }
        let lower = norm.to_ascii_lowercase();
        let default_hit = is_azure_pipeline(&lower)
            || DEFAULT_PROTECTED_PREFIXES.iter().any(|p| lower.starts_with(p))
            || gatekeeper_dir.is_some_and(|p| lower.starts_with(p))
            || drover_dir.is_some_and(|p| lower.starts_with(p));
        let extra_hit = extra.iter().any(|pat| {
            let p = pat
                .trim()
                .trim_start_matches("./")
                .trim_start_matches('/')
                .to_ascii_lowercase();
            if p.is_empty() {
                return false;
            }
            if p.ends_with('/') {
                lower.starts_with(&p)
            } else {
                lower == p || lower.starts_with(&format!("{p}/"))
            }
        });
        if (default_hit || extra_hit) && !out.iter().any(|existing: &String| existing == norm) {
            out.push(norm.to_string());
        }
    }
    out.sort();
    out
}

fn pr_changed_files(cwd: Option<&Path>, host: &dyn RepoHost, integration: &str, pr: &HostPr) -> Result<Vec<String>> {
    if let Some(dir) = cwd.filter(|dir| dir.is_dir()) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["diff", "--name-only", "--no-renames", "-z"])
            .arg(format!("origin/{integration}...{}", pr.head_sha))
            .output()?;
        let files: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|name| !name.is_empty())
            .map(ToString::to_string)
            .collect();
        if out.status.success() && !files.is_empty() {
            return Ok(files);
        }
    }
    host.pr_changed_files(pr.number)
}

pub(crate) enum CiEdit {
    Clear,
    Rejected(String),
    Unapproved(String),
}

pub(crate) fn ci_edit(
    store: StoreAccess<'_>,
    cfg: &RepoConfig,
    cwd: Option<&Path>,
    host: &dyn RepoHost,
    repo: &str,
    issue: u64,
    pr: &HostPr,
) -> Result<CiEdit> {
    if !cfg.uses_host_ci() {
        return Ok(CiEdit::Clear);
    }
    let files = pr_changed_files(cwd, host, &cfg.integration, pr)
        .with_context(|| format!("cannot tell whether PR #{} edits CI/policy files", pr.number))?;
    let touched = touched_ci_paths(&files, &cfg.remote.protected_ci_paths).join(", ");
    if touched.is_empty() {
        return Ok(CiEdit::Clear);
    }
    Ok(match store.with(|s| s.ci_edit_approval(repo, issue, &pr.head_sha))? {
        Some(true) => CiEdit::Clear,
        Some(false) => CiEdit::Rejected(touched),
        None => CiEdit::Unapproved(touched),
    })
}

pub(crate) fn check_ci_file_edit_guard(
    store: StoreAccess<'_>,
    cfg: &RepoConfig,
    cwd: Option<&Path>,
    host: &dyn RepoHost,
    repo: &str,
    issue: u64,
    pr: &HostPr,
    actor: &str,
    opened_asks: &mut Vec<AskRecord>,
    actions: &mut Vec<String>,
) -> Result<Option<String>> {
    let head = short_digest(&pr.head_sha);
    let touched = match ci_edit(store, cfg, cwd, host, repo, issue, pr) {
        Ok(CiEdit::Clear) => return Ok(None),
        Ok(CiEdit::Rejected(touched)) => {
            return Ok(Some(format!(
                "REFUSED CI_EDIT: owner rejected CI/policy file edits at {head} ({touched})"
            )));
        }
        Ok(CiEdit::Unapproved(touched)) => touched,
        Err(err) => return Ok(Some(cfg.scrub(&format!("merge held: {err:#}")))),
    };
    let question = format!(
        "{repo}#{issue} (PR #{} at {head}) edits CI/policy files: {touched}. Approve before merging?",
        pr.number
    );
    let options = vec![CI_EDIT_APPROVE_OPTION.to_string(), CI_EDIT_REJECT_OPTION.to_string()];
    let created = store.with(|s| {
        if s.has_open_ci_edit_ask(repo, issue, &pr.head_sha)? {
            return Ok(None);
        }
        s.create_ask(repo, Some(issue), CI_EDIT_ASK_KIND, &question, &options, actor)
            .map(Some)
    })?;
    if let Some(ask) = created {
        actions.push(format!(
            "{repo}#{issue}: opened CI-file edit approval ask {} ({touched})",
            ask.id
        ));
        opened_asks.push(ask);
    }
    Ok(Some(format!(
        "waiting for owner approval of CI/policy edits ({touched})"
    )))
}

fn merge_base_sha(dir: &Path, integration: &str, head_sha: &str) -> Option<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["merge-base", &format!("origin/{integration}"), head_sha])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

fn ensure_law_ask(
    store: StoreAccess<'_>,
    repo: &str,
    issue: u64,
    change: &crate::ratchet::invariants::LawListChange,
    actor: &str,
    opened_asks: &mut Vec<AskRecord>,
    actions: &mut Vec<String>,
) -> Result<Option<String>> {
    if store.with(|s| law_approval(s, repo, issue, &change.head_digest))? != LawApproval::None {
        return Ok(None);
    }
    let question = law_ask_question(repo, issue, change);
    let options = vec![LAW_APPROVE_OPTION.to_string(), LAW_REJECT_OPTION.to_string()];
    let (created, existing_id) = store.with(|s| {
        if let Some(id) = has_open_law_ask(s, repo, issue, &change.head_digest)? {
            return Ok((None, Some(id)));
        }
        let ask = s.create_ask(repo, Some(issue), LAW_ASK_KIND, &question, &options, actor)?;
        let id = ask.id.clone();
        Ok((Some(ask), Some(id)))
    })?;
    if let Some(ask) = created {
        actions.push(format!(
            "{repo}#{issue}: opened law-list owner ask {} (digest {})",
            ask.id,
            short_digest(&change.head_digest)
        ));
        opened_asks.push(ask);
    }
    Ok(existing_id)
}

pub(crate) fn ensure_law_digest_before_merge(
    store: StoreAccess<'_>,
    cwd: Option<&Path>,
    repo: &str,
    issue: u64,
    head_sha: &str,
    integration: &str,
    actor: &str,
    opened_asks: &mut Vec<AskRecord>,
    actions: &mut Vec<String>,
) -> Result<Option<String>> {
    if let Some(reason) = store.with(|s| crate::ratchet::invariants::merge_law_refusal(s, repo, issue, head_sha))? {
        return Ok(Some(reason));
    }
    if store
        .with(|s| latest_law_digest_at_head(s, repo, issue, head_sha))?
        .is_some()
    {
        return Ok(None);
    }
    let Some(dir) = cwd else {
        return Ok(None);
    };
    let Some(base_sha) = merge_base_sha(dir, integration, head_sha) else {
        return Ok(None);
    };
    let base_laws = crate::ratchet::lab::base_law_gates(dir, &base_sha);
    let head_laws = scan_law_gates_dir(dir)?;
    let Some(change) = diff_law_lists(&base_laws, &head_laws) else {
        return Ok(None);
    };
    let opened_id = ensure_law_ask(store, repo, issue, &change, actor, opened_asks, actions)?;
    store.with(|s| {
        record_law_change(
            s,
            repo,
            issue,
            head_sha,
            &change.head_digest,
            opened_id.as_deref(),
            actor,
        )
    })?;
    store.with(|s| crate::ratchet::invariants::merge_law_refusal(s, repo, issue, head_sha))
}

pub(crate) fn apply_ci_edit_ask_answer(store: &Store, ask: &AskRecord, actor: &str) -> Result<()> {
    let (Some(issue), Some(answer)) = (ask.issue, ask.answer.as_deref().map(str::trim)) else {
        return Ok(());
    };
    let approved = if answer.eq_ignore_ascii_case(CI_EDIT_APPROVE_OPTION) {
        true
    } else if answer.eq_ignore_ascii_case(CI_EDIT_REJECT_OPTION) {
        false
    } else {
        return Ok(());
    };
    let head = store
        .queue_get(&ask.repo, issue)?
        .and_then(|e| e.head_sha)
        .unwrap_or_default();
    if !head.is_empty() && ask.question.contains(short_digest(&head)) {
        store.record_ci_edit_decision(&ask.repo, issue, &head, approved, actor)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_github_azure_gatekeeper_drover_and_extra_ci_paths() {
        let files = vec![
            "src/lib.rs".into(),
            ".github/workflows/ci.yml".into(),
            "azure-pipelines.yml".into(),
            "azure-pipelines-ci.yml".into(),
            "azure-pipelines.release.yml".into(),
            "Azure-Pipelines-nightly.YAML".into(),
            "build/azure-pipelines-pr.yaml".into(),
            ".gatekeeper/gates/law-merge.toml".into(),
            ".drover/arch.toml".into(),
            "scripts/ci/build.sh".into(),
        ];
        let hits = touched_ci_paths(&files, &["scripts/ci/".into()]);
        assert_eq!(
            hits,
            vec![
                ".drover/arch.toml",
                ".gatekeeper/gates/law-merge.toml",
                ".github/workflows/ci.yml",
                "Azure-Pipelines-nightly.YAML",
                "azure-pipelines-ci.yml",
                "azure-pipelines.release.yml",
                "azure-pipelines.yml",
                "build/azure-pipelines-pr.yaml",
                "scripts/ci/build.sh",
            ]
        );
        let plain = [
            "src/main.rs",
            "README.md",
            "docs/azure-pipelines.md",
            "src/azure-pipelines/run.rs",
        ];
        let clean = touched_ci_paths(&plain.map(String::from), &[]);
        assert_eq!(clean, Vec::<String>::new());
    }

    #[test]
    fn a_renamed_or_oddly_named_ci_file_still_needs_approval_and_an_unknown_list_holds_the_merge() -> Result<()> {
        use crate::host::fake::FakeHost;
        use crate::tests::test_git as git;
        let dir = crate::scratch::ScratchDir::new("ci-guard")?;
        std::fs::create_dir_all(dir.join(".github/workflows"))?;
        std::fs::create_dir_all(dir.join("docs"))?;
        std::fs::write(dir.join(".github/workflows/ci.yml"), "on: push\njobs: {}\n")?;
        git(&dir, &["init", "-q", "-b", "staging"])?;
        git(&dir, &["add", "-A"])?;
        git(&dir, &["commit", "-q", "-m", "base"])?;
        git(&dir, &["update-ref", "refs/remotes/origin/staging", "HEAD"])?;

        let host = FakeHost::new();
        let mut pr = host.create_pr("t", "", "drover/issue-1", "staging")?;
        let cfg = RepoConfig {
            provider: crate::config::ProviderKind::Github,
            ..RepoConfig::default()
        };
        let store = std::sync::Mutex::new(Store::open_memory()?);
        let guard = |cwd: Option<&Path>, pr: &HostPr| {
            let (mut asks, mut actions) = (Vec::new(), Vec::new());
            let store = StoreAccess::Locked(&store);
            let held = check_ci_file_edit_guard(store, &cfg, cwd, &host, "demo", 1, pr, "t", &mut asks, &mut actions);
            held.map(Option::unwrap_or_default)
        };
        let moves = [
            (".github/workflows/ci.yml", "docs/old.yml"),
            ("docs/old.yml", ".github/workflows/é.yml"),
        ];
        for (from, to) in moves {
            git(&dir, &["mv", from, to])?;
            git(&dir, &["commit", "-q", "-m", "move"])?;
            pr.head_sha = git(&dir, &["rev-parse", "HEAD"])?;
            let held = guard(Some(&*dir), &pr)?;
            assert!(
                held.starts_with("waiting for owner approval") && held.contains(".github/workflows/"),
                "{held}"
            );
            git(&dir, &["update-ref", "refs/remotes/origin/staging", "HEAD"])?;
        }
        host.with_state(|s| s.fail_changed_files = true)?;
        let held = guard(None, &pr)?;
        assert!(held.starts_with("merge held: cannot tell"), "{held}");
        Ok(())
    }
}
