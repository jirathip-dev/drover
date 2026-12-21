//! Compare checkout declarations with a single Gatekeeper check. This never grants a merge or moves a ratchet.

mod report;
#[cfg(test)]
mod tests;

use super::invariants::{scan_invariants, InvariantReport};
use super::recipe::Lang;
use anyhow::Result;
pub use report::{Observation, Status};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const DEFAULT_REPORT: &str = "target/gatekeeper/report.json";

#[derive(Debug, Serialize)]
pub struct Audit {
    pub status: &'static str,
    pub head: Option<String>,
    pub report_head: Option<String>,
    pub laws_observed: usize,
    pub kani_verified: usize,
    pub unobserved_laws: Vec<String>,
    pub unverified_harnesses: Vec<String>,
    pub ambiguous_names: BTreeSet<String>,
    pub gates: Vec<Observation>,
}

impl Audit {
    #[must_use]
    pub fn summary(&self) -> String {
        let laws = self.laws_observed + self.unobserved_laws.len();
        let kani = self.kani_verified + self.unverified_harnesses.len();
        format!(
            "Gatekeeper report {}. Observed {}/{laws} laws and verified {}/{kani} Kani harnesses. Ambiguous names {}.",
            self.status,
            self.laws_observed,
            self.kani_verified,
            self.ambiguous_names.len()
        )
    }
}

fn clean_head(root: &Path) -> Option<String> {
    if !super::lab::git(root, &["rev-parse", "--show-prefix"]).ok()?.is_empty() {
        return None;
    }
    let status = super::lab::git(
        root,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
    )
    .ok()?;
    if status.lines().any(|l| !l.starts_with("# ")) {
        return None;
    }
    status
        .lines()
        .find_map(|l| l.strip_prefix("# branch.oid "))
        .filter(|s| report::oid(s))
        .map(String::from)
}

/// Capture the inventory and its evidence with the same clean checkout on both sides of the read.
pub fn scan(root: &Path, lang: Option<Lang>, path: &Path) -> Result<(InvariantReport, Audit)> {
    let before = clean_head(root);
    let inventory = scan_invariants(root, lang)?;
    let result = report::load(&root.join(path));
    let head = before.filter(|sha| Some(sha) == clean_head(root).as_ref());
    let (status, report_head, gates) = match result {
        Err(status) => (status, None, Vec::new()),
        Ok(data) => {
            let status = match (&head, &data.head) {
                (_, None) => "unbound",
                (None, _) => "dirty",
                (Some(a), Some(b)) if a != b => "stale",
                _ if data.gates.is_empty() => "empty",
                _ => "current",
            };
            (status, data.head, data.gates)
        }
    };
    let audit = reconcile(&inventory, head, report_head, status, gates);
    Ok((inventory, audit))
}

pub(super) fn weekly(root: &Path, local_nightly: bool, measured: &str) -> String {
    let (label, source) = if local_nightly {
        let name = crate::worktree::job_worktree_dir(crate::ops::NIGHTLY_JOB_NAME);
        ("nightly", root.with_file_name(name))
    } else {
        ("invariants", root.to_path_buf())
    };
    let path = std::path::absolute(source.join(DEFAULT_REPORT));
    let audit = path.ok().and_then(|p| scan(root, None, &p).ok()).map(|(_, a)| a);
    let summary = match audit {
        Some(a) if a.head.as_deref().is_some_and(|s| s != measured) => {
            "Checkout moved after measurement. Refresh evidence.".into()
        }
        Some(a) => a.summary(),
        None => "Execution report unavailable.".into(),
    };
    format!(
        "\n## Execution evidence\n\nLatest {label} checkout report, compared with the measured commit. {summary}\n\n\
         Run `drover ratchet invariants --evidence` after each proof check to inspect gaps.\n"
    )
}

fn counts<'a>(names: impl Iterator<Item = &'a str>) -> BTreeMap<&'a str, usize> {
    let mut counts = BTreeMap::new();
    for name in names {
        *counts.entry(name).or_default() += 1;
    }
    counts
}

fn reconcile(
    inventory: &InvariantReport,
    head: Option<String>,
    report_head: Option<String>,
    status: &'static str,
    gates: Vec<Observation>,
) -> Audit {
    let current = gates
        .iter()
        .filter(|g| status == "current" && matches!(g.proof.status, Status::Passed | Status::Verified));
    let laws: BTreeSet<_> = current.clone().filter(|g| g.proof.law).map(|g| g.id.as_str()).collect();
    let mut names: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for name in current
        .filter(|g| g.proof.status == Status::Verified)
        .flat_map(|g| &g.proof.harnesses)
    {
        if let Some(leaf) = name.rsplit("::").next() {
            names.entry(leaf).or_default().insert(name);
        }
    }
    let mut ambiguous_names = BTreeSet::new();
    let declared = counts(inventory.laws.iter().map(|l| l.name.as_str()));
    let mut unobserved_laws = Vec::new();
    for law in &inventory.laws {
        let id = format!("local/{}", law.name);
        if declared.get(law.name.as_str()) != Some(&1) {
            ambiguous_names.insert(id);
        } else if laws.contains(id.as_str()) {
            continue;
        }
        unobserved_laws.push(law.path.clone());
    }
    let declared = counts(inventory.kani_proofs.iter().map(|h| h.name.as_str()));
    let mut unverified_harnesses = Vec::new();
    for proof in &inventory.kani_proofs {
        let hits = names.get(proof.name.as_str()).map_or(0, BTreeSet::len);
        if declared.get(proof.name.as_str()) != Some(&1) || hits > 1 {
            ambiguous_names.insert(proof.name.clone());
        } else if hits == 1 {
            continue;
        }
        unverified_harnesses.push(format!("{}:{}", proof.file, proof.name));
    }
    Audit {
        status,
        head,
        report_head,
        laws_observed: inventory.laws.len() - unobserved_laws.len(),
        kani_verified: inventory.kani_proofs.len() - unverified_harnesses.len(),
        unobserved_laws,
        unverified_harnesses,
        ambiguous_names,
        gates,
    }
}
