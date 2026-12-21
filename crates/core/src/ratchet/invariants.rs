//! Formal invariants scanner and law-list digest approval card (`drover ratchet invariants`, ADR S8).
//!
//! Scans a checkout for:
//! - `[law]` gates declared in `.gatekeeper/gates/*.toml` (and their sorted-`about` sha256 digest),
//! - Kani formal proof harnesses (`#[kani::proof]` / `#[cfg_attr(kani, kani::proof)]`), and
//! - property-based tests (`proptest!` / `#[proptest]` / `#[quickcheck]` in Rust, `fc.assert(...)` in TS/JS).

use super::bugs::{
    extract_rust_fn_name, is_ts_ext, step_proptest_block, strip_js_comments, strip_rust_literals_and_comments,
    walk_files,
};
use super::recipe::Lang;
use super::store::{self, LawApproval};
use crate::db::{Store, StoreAccess};
use crate::model::AskRecord;
use crate::service::DroverService;
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

/// Ask kind opened when a PR adds or rewords any `[law]` gate's `about` line.
pub(crate) const LAW_ASK_KIND: &str = "law-list";
/// Owner ask option that approves the law-list digest.
pub(crate) const LAW_APPROVE_OPTION: &str = "approve";
/// Owner ask option that rejects the law-list digest.
pub(crate) const LAW_REJECT_OPTION: &str = "reject";
/// Default `--kind` for `drover ratchet invariants` (shared by CLI and in-process scanner).
pub const DEFAULT_KIND: &str = "laws";

/// Relative directory holding Gatekeeper local gate files.
pub(crate) fn gates_dir() -> &'static str {
    crate::needs::path(crate::needs::Need::GatekeeperGates)
}

/// One `[law]` gate declared in `.gatekeeper/gates/*.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LawGate {
    pub name: String,
    pub path: String,
    pub about: String,
    pub holds: Vec<String>,
}

/// One Kani proof harness or property-based test found in the checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InvariantHit {
    pub kind: String,
    pub file: String,
    pub name: String,
}

/// Output of `drover ratchet invariants --root <dir>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InvariantReport {
    pub root: String,
    pub laws_count: usize,
    pub law_digest: String,
    pub kani_count: usize,
    pub proptest_count: usize,
    pub total: usize,
    pub laws: Vec<LawGate>,
    pub kani_proofs: Vec<InvariantHit>,
    pub property_tests: Vec<InvariantHit>,
}

/// A PR's addition or rewording of `[law]` gate `about` lines, keyed on the sorted `about` digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LawListChange {
    pub(crate) base_digest: String,
    pub(crate) head_digest: String,
    pub(crate) added: Vec<String>,
    pub(crate) removed: Vec<String>,
    pub(crate) diff: String,
}

/// Short 12-char prefix of a sha256 hex digest for human messages.
pub(crate) fn short_digest(digest: &str) -> &str {
    digest.get(..12).unwrap_or(digest)
}

/// Parse one gate TOML file; returns `Some` iff it declares a `[law]` table.
pub(crate) fn parse_law_gate(name: &str, path: &str, text: &str) -> Option<LawGate> {
    let val: toml::Value = toml::from_str(text).ok()?;
    let law_tbl = val.get("law")?.as_table()?;
    let about = val
        .get("about")
        .and_then(toml::Value::as_str)
        .map_or_default(str::trim)
        .to_string();
    let holds = law_tbl
        .get("holds")
        .and_then(toml::Value::as_array)
        .map_or_default(|arr| arr.iter().filter_map(toml::Value::as_str).map(String::from).collect());
    Some(LawGate {
        name: name.to_string(),
        path: path.to_string(),
        about,
        holds,
    })
}

/// Scan `.gatekeeper/gates/**/*.toml` under `root` for `[law]` gates, in sorted path order.
pub(crate) fn scan_law_gates_dir(root: &Path) -> Result<Vec<LawGate>> {
    let gates = gates_dir();
    let dir = root.join(gates);
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    }
    let mut out = Vec::new();
    for (sub_rel, path) in walk_files(&dir)? {
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("toml"))
        {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let rel = format!("{gates}/{sub_rel}");
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Some(gate) = parse_law_gate(stem, &rel, &text) {
                out.push(gate);
            }
        }
    }
    Ok(out)
}

/// SHA-256 hex digest of the sorted `about` lines (independent of filenames, formatting, or head SHA).
pub(crate) fn law_list_digest(abouts: &[String]) -> String {
    let mut sorted = abouts.to_vec();
    sorted.sort();
    let joined = sorted.join("\n");
    Sha256::digest(joined.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn multiset_diff(base: &[String], head: &[String]) -> (Vec<String>, Vec<String>) {
    let mut counts: BTreeMap<&str, isize> = BTreeMap::new();
    for a in base {
        *counts.entry(a.as_str()).or_insert(0) -= 1;
    }
    for a in head {
        *counts.entry(a.as_str()).or_insert(0) += 1;
    }
    let mut added = Vec::new();
    let mut removed = Vec::new();
    for (line, delta) in counts {
        if delta > 0 {
            for _ in 0..delta {
                added.push(line.to_string());
            }
        } else if delta < 0 {
            for _ in 0..(-delta) {
                removed.push(line.to_string());
            }
        }
    }
    (added, removed)
}

/// Compare base and head `[law]` gates. Returns `Some` when any `[law]` gate's `about` was added or reworded.
pub(crate) fn diff_law_lists(base: &[LawGate], head: &[LawGate]) -> Option<LawListChange> {
    let base_abouts: Vec<String> = base.iter().map(|g| g.about.clone()).collect();
    let head_abouts: Vec<String> = head.iter().map(|g| g.about.clone()).collect();
    let base_digest = law_list_digest(&base_abouts);
    let head_digest = law_list_digest(&head_abouts);
    if base_digest == head_digest {
        return None;
    }
    let (added, removed) = multiset_diff(&base_abouts, &head_abouts);
    // Pure removals without any added/reworded `about` are already refused by `RATCHET_WORSE` on the `laws` metric.
    if added.is_empty() {
        return None;
    }
    let mut lines = Vec::new();
    for r in &removed {
        lines.push(format!("- {r}"));
    }
    for a in &added {
        lines.push(format!("+ {a}"));
    }
    Some(LawListChange {
        base_digest,
        head_digest,
        added,
        removed,
        diff: lines.join("\n"),
    })
}

/// Format the owner ask question for a `[law]` list change, embedding its digest marker.
pub(crate) fn law_ask_question(repo: &str, issue: u64, change: &LawListChange) -> String {
    format!(
        "{repo}#{issue} changes the `[law]` gate list (digest `{}`). Approve or reject these laws?\n\n```diff\n{}\n```\n\n<!-- law-digest: {} -->",
        short_digest(&change.head_digest),
        change.diff,
        change.head_digest
    )
}

/// Extract the law-list digest from an ask question stamped by [`law_ask_question`].
pub(crate) fn extract_ask_digest(question: &str) -> Option<String> {
    let start = question.find("<!-- law-digest:")?;
    let rest = question.get(start + "<!-- law-digest:".len()..)?;
    let end = rest.find("-->")?;
    let hex = rest.get(..end)?.trim();
    (!hex.is_empty()).then(|| hex.to_string())
}

fn is_kani_proof_attr(trimmed: &str) -> bool {
    trimmed.contains("#[kani::proof") || (trimmed.contains("cfg_attr") && trimmed.contains("kani::proof"))
}

fn scan_rust_invariants(rel: &str, src: &str, kani: &mut Vec<InvariantHit>, props: &mut Vec<InvariantHit>) {
    let cleaned = strip_rust_literals_and_comments(src);
    let mut proptest_depth = 0usize;
    let mut proptest_pending = false;
    let mut pending_kani = false;
    let mut pending_prop = false;
    for line in cleaned.lines() {
        let trimmed = line.trim();
        let in_proptest = proptest_depth > 0;
        if is_kani_proof_attr(trimmed) {
            pending_kani = true;
        }
        if trimmed.contains("#[proptest") || trimmed.contains("#[quickcheck") {
            pending_prop = true;
        }
        if let Some(fn_name) = extract_rust_fn_name(trimmed) {
            if pending_kani {
                kani.push(InvariantHit {
                    kind: "kani".into(),
                    file: rel.to_string(),
                    name: fn_name.to_string(),
                });
                pending_kani = false;
            }
            if pending_prop || in_proptest {
                props.push(InvariantHit {
                    kind: "proptest".into(),
                    file: rel.to_string(),
                    name: fn_name.to_string(),
                });
                pending_prop = false;
            }
        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
            pending_kani = false;
            pending_prop = false;
        }
        step_proptest_block(trimmed, &mut proptest_depth, &mut proptest_pending);
    }
}

fn scan_ts_invariants(rel: &str, src: &str, props: &mut Vec<InvariantHit>) {
    let cleaned = strip_js_comments(src, true);
    for (idx, line) in cleaned.lines().enumerate() {
        let mut rest = line;
        while let Some(pos) = rest.find("fc.assert(") {
            props.push(InvariantHit {
                kind: "fast-check".into(),
                file: rel.to_string(),
                name: format!("line:{}", idx + 1),
            });
            rest = rest.get(pos + "fc.assert(".len()..).unwrap_or_default();
        }
    }
}

/// Scan `root` for `[law]` gates, Kani proof harnesses, and property tests.
pub fn scan_invariants(root: &Path, lang: Option<Lang>) -> Result<InvariantReport> {
    let laws = scan_law_gates_dir(root)?;
    let law_abouts: Vec<String> = laws.iter().map(|g| g.about.clone()).collect();
    let law_digest = law_list_digest(&law_abouts);
    let want_rust = matches!(lang, None | Some(Lang::Rust | Lang::Any));
    let want_ts = matches!(lang, None | Some(Lang::Ts | Lang::Any));
    let mut kani_proofs = Vec::new();
    let mut property_tests = Vec::new();
    for (rel, path) in walk_files(root)? {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
        if want_rust && ext == "rs" {
            if let Ok(src) = std::fs::read_to_string(&path) {
                scan_rust_invariants(&rel, &src, &mut kani_proofs, &mut property_tests);
            }
        } else if want_ts && is_ts_ext(ext) {
            if let Ok(src) = std::fs::read_to_string(&path) {
                scan_ts_invariants(&rel, &src, &mut property_tests);
            }
        }
    }
    let laws_count = laws.len();
    let kani_count = kani_proofs.len();
    let proptest_count = property_tests.len();
    Ok(InvariantReport {
        root: root.display().to_string(),
        laws_count,
        law_digest,
        kani_count,
        proptest_count,
        total: laws_count + kani_count + proptest_count,
        laws,
        kani_proofs,
        property_tests,
    })
}

/// Record a PR's law-list change after checks run, opening one owner ask `[approve] [reject]` when needed.
/// Returns `true` when an owner ask for this law-list digest is open and waiting.
pub(crate) fn handle_check_law_change(
    store: StoreAccess<'_>,
    part: &crate::ratchet::check::Pr<'_>,
    outcome: &crate::ratchet::check::Outcome,
    actor: &str,
    opened_asks: &mut Vec<AskRecord>,
    actions: &mut Vec<String>,
) -> Result<bool> {
    let Some(change) = outcome.law_change.as_ref() else {
        return Ok(false);
    };
    let mut opened_id: Option<String> = None;
    if outcome.needs_law_ask && outcome.ok() {
        let question = law_ask_question(part.repo, part.issue, change);
        let options = vec![LAW_APPROVE_OPTION.to_string(), LAW_REJECT_OPTION.to_string()];
        let ask = store.with(|s| {
            if let Some(existing) = store::has_open_law_ask(s, part.repo, part.issue, &change.head_digest)? {
                return Ok((None, Some(existing)));
            }
            let created = s.create_ask(part.repo, Some(part.issue), LAW_ASK_KIND, &question, &options, actor)?;
            let id = created.id.clone();
            Ok((Some(created), Some(id)))
        })?;
        if let Some(created) = ask.0 {
            actions.push(format!(
                "{}#{}: opened law-list owner ask {} (digest {})",
                part.repo,
                part.issue,
                created.id,
                short_digest(&change.head_digest)
            ));
            opened_asks.push(created);
        }
        opened_id = ask.1;
    }
    store.with(|s| {
        store::record_law_change(
            s,
            part.repo,
            part.issue,
            part.head_sha,
            &change.head_digest,
            opened_id.as_deref(),
            actor,
        )
    })?;
    Ok(opened_id.is_some())
}

/// Return `Some(refusal)` when `issue` at `head_sha` carries an unapproved `[law]` gate list change (`OWNER_APPROVE`).
pub(crate) fn merge_law_refusal(store: &Store, repo: &str, issue: u64, head_sha: &str) -> Result<Option<String>> {
    let Some(digest) = store::latest_law_digest_at_head(store, repo, issue, head_sha)? else {
        return Ok(None);
    };
    match store::law_approval(store, repo, issue, &digest)? {
        LawApproval::Approved => Ok(None),
        LawApproval::Rejected(note) => Ok(Some(format!(
            "REFUSED OWNER_APPROVE: owner rejected the `[law]` gate list (digest {}): {note}",
            short_digest(&digest)
        ))),
        LawApproval::None => Ok(Some(format!(
            "REFUSED OWNER_APPROVE: `[law]` gate list change (digest {}) requires owner approval before merge",
            short_digest(&digest)
        ))),
    }
}

fn reopen_unrecognized_law_ask(svc: &DroverService, ask: &AskRecord, issue: u64, digest: &str, actor: &str) {
    let options = vec![LAW_APPROVE_OPTION.to_string(), LAW_REJECT_OPTION.to_string()];
    let reopened = svc.with_store(|s| {
        if store::law_approval(s, &ask.repo, issue, digest)? != LawApproval::None
            || store::has_open_law_ask(s, &ask.repo, issue, digest)?.is_some()
        {
            return Ok(None);
        }
        Ok(Some(s.create_ask(
            &ask.repo,
            Some(issue),
            LAW_ASK_KIND,
            &ask.question,
            &options,
            actor,
        )?))
    });
    match reopened {
        Ok(Some(created)) => svc.push_notify(&ask.repo, crate::push::PushMessage::for_ask(&created)),
        Ok(None) => {}
        Err(err) => {
            drop(svc.append_event(
                &ask.repo,
                Some(issue),
                "law-list-ask-failed",
                actor,
                &json!({ "ask": ask.id, "error": format!("{err:#}") }),
            ));
        }
    }
}

fn record_law_ask_decision(
    s: &Store,
    ask: &AskRecord,
    issue: u64,
    digest: &str,
    approved: bool,
    answer: &str,
    actor: &str,
) -> Result<Option<String>> {
    store::record_law_decision(s, &ask.repo, issue, digest, &ask.id, approved, answer, actor)?;
    if approved {
        return Ok(None);
    }
    let Some(mut entry) = s.queue_get(&ask.repo, issue)? else {
        return Ok(None);
    };
    let msg = format!(
        "REFUSED OWNER_APPROVE: owner rejected `[law]` gate list change (digest {}, ask {}): {answer}",
        short_digest(digest),
        ask.id
    );
    let head = entry.head_sha.clone();
    crate::drive::record_findings(&mut entry, head.as_deref(), &msg);
    entry.waiting = Some("law list rejected by owner".into());
    entry.updated_at = Store::now_ts();
    s.queue_save_drive(&entry)?;
    if let Some(ref head_sha) = head {
        s.append_event(
            &ask.repo,
            Some(issue),
            "checks-fail",
            actor,
            &json!({ "pr": entry.pr_number, "head_sha": head_sha, "tail": msg }),
        )?;
    }
    Ok(head)
}

/// Act on an answered `kind = "law-list"` owner ask: only explicit `approve` / `reject` answers record a decision
/// keyed by digest (with rejection failing the current head so the next drive tick spawns a fix round). Any other
/// free-text answer leaves the digest undecided and re-opens the owner ask so the PR stays cleanly waiting.
pub(crate) fn apply_law_ask_answer(svc: &DroverService, ask: &AskRecord, actor: &str) {
    let (Some(issue), Some(answer), Some(digest)) = (
        ask.issue,
        ask.answer.as_deref().map(str::trim),
        extract_ask_digest(&ask.question),
    ) else {
        return;
    };
    let approved = if answer.eq_ignore_ascii_case(LAW_APPROVE_OPTION) {
        true
    } else if answer.eq_ignore_ascii_case(LAW_REJECT_OPTION) {
        false
    } else {
        reopen_unrecognized_law_ask(svc, ask, issue, &digest, actor);
        return;
    };
    match svc.with_store(|s| record_law_ask_decision(s, ask, issue, &digest, approved, answer, actor)) {
        Ok(Some(head_sha)) => {
            if let Ok(host) = svc.host(&ask.repo) {
                drop(host.post_commit_status(&head_sha, "failure", "drover/checks", "law list rejected by owner"));
            }
        }
        Ok(None) => {}
        Err(err) => {
            drop(svc.append_event(
                &ask.repo,
                Some(issue),
                "law-list-ask-failed",
                actor,
                &json!({ "ask": ask.id, "error": format!("{err:#}") }),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("drv-ratchet-inv-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn scans_law_gates_kani_proofs_and_property_tests_without_false_positives() -> Result<()> {
        let dir = temp_dir("scan")?;
        std::fs::create_dir_all(dir.join(".gatekeeper/gates/nested"))?;
        std::fs::create_dir_all(dir.join("src"))?;
        std::fs::create_dir_all(dir.join("web"))?;
        std::fs::write(
            dir.join(".gatekeeper/gates/law-a.toml"),
            "about = \"L1: never drop events\"\n[law]\nholds = [\"src/lib.rs\"]\n",
        )?;
        std::fs::write(
            dir.join(".gatekeeper/gates/nested/law-sub.toml"),
            "about = \"L2: nested law gate\"\n[law]\nholds = [\"src/lib.rs\"]\n",
        )?;
        std::fs::write(
            dir.join(".gatekeeper/gates/nightly.toml"),
            "about = \"not a law gate\"\nwhen = \"nightly\"\n",
        )?;
        std::fs::write(
            dir.join("src/lib.rs"),
            r##"
// #[kani::proof]
// fn fake_in_comment() {}
const LITERAL: &str = "#[kani::proof]\nfn fake_in_string() {}\nproptest! { fn fake() {} }";

#[kani::proof]
fn proof_one() {}

#[cfg_attr(kani, kani::proof)]
fn proof_two() {}

#[proptest]
fn prop_attr(x: u8) {}

proptest! {
    #[test]
    fn prop_macro_a(x in 0..5u8) {}

    #[test]
    fn prop_macro_b(y in 0..5u8) {}
}
"##,
        )?;
        std::fs::write(
            dir.join("web/laws.test.ts"),
            r#"
// fc.assert(commented)
const s = "fc.assert(inString)";
fc.assert(fc.property(fc.integer(), (n) => n === n));
"#,
        )?;

        let rep = scan_invariants(&dir, None)?;
        assert_eq!(rep.laws_count, 2, "{rep:?}");
        assert_eq!(
            rep.laws.iter().map(|g| g.path.as_str()).collect::<Vec<_>>(),
            [".gatekeeper/gates/law-a.toml", ".gatekeeper/gates/nested/law-sub.toml"]
        );
        assert_eq!(rep.kani_count, 2, "{rep:?}");
        assert_eq!(rep.proptest_count, 4, "{rep:?}");
        assert_eq!(rep.total, 8);
        assert_eq!(
            rep.kani_proofs.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(),
            ["proof_one", "proof_two"]
        );
        drop(std::fs::remove_dir_all(&dir));

        // Scanning drover itself finds its real [law] gates and Kani proofs (and no self-matches).
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let own = scan_invariants(&repo_root, Some(Lang::Rust))?;
        assert_eq!(own.laws_count, 3, "{own:?}");
        assert_eq!(own.kani_count, 18, "{own:?}");
        Ok(())
    }

    #[test]
    fn law_list_digest_is_order_independent_and_diff_detects_adds_and_rewords() {
        let g = |name: &str, about: &str| LawGate {
            name: name.into(),
            path: format!(".gatekeeper/gates/{name}.toml"),
            about: about.into(),
            holds: vec![],
        };
        let base = vec![g("b", "L2: head"), g("a", "L1: target")];
        let same_reordered = vec![g("a", "L1: target"), g("b", "L2: head")];
        assert_eq!(diff_law_lists(&base, &same_reordered), None);

        // Adding a law produces a diff and new digest.
        let added = vec![g("a", "L1: target"), g("b", "L2: head"), g("c", "L3: stays")];
        let change = diff_law_lists(&base, &added);
        assert!(change.is_some());
        if let Some(ch) = change {
            assert_eq!(ch.added, ["L3: stays"]);
            assert_eq!(ch.removed, Vec::<String>::new());
            assert!(ch.diff.contains("+ L3: stays"));
            let q = law_ask_question("demo", 7, &ch);
            assert_eq!(extract_ask_digest(&q).as_deref(), Some(ch.head_digest.as_str()));
        }

        // Rewording an about line produces both - and + lines.
        let reworded = vec![g("a", "L1: target staging only"), g("b", "L2: head")];
        let change = diff_law_lists(&base, &reworded);
        assert!(change.is_some());
        if let Some(ch) = change {
            assert_eq!(ch.removed, ["L1: target"]);
            assert_eq!(ch.added, ["L1: target staging only"]);
        }

        // Pure removal is handled by RATCHET_WORSE on the `laws` metric, not an owner approval card.
        let removed_only = vec![g("a", "L1: target")];
        assert_eq!(diff_law_lists(&base, &removed_only), None);
    }
}
