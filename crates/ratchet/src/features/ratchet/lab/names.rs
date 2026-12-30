use super::{drover_exe, parse_builtin_scanner, BuiltinScanner, GitLab};
use crate::model::notes::short_digest;
use crate::ratchet::bugs::{scan_bugs, BugHit};
use crate::ratchet::invariants::{law_list_digest, scan_invariants, InvariantHit, InvariantReport};
use crate::ratchet::lower_counts::Names;
use crate::ratchet::measure::command;
use crate::ratchet::recipe::Metric;
use anyhow::Result;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

struct Found {
    root: PathBuf,
    all: Vec<Counted>,
}

struct Counted {
    name: String,
    file: String,
}

impl GitLab {
    pub(super) fn names_between(&mut self, metric: &Metric) -> Result<Option<Names>> {
        let cmd = command(metric, &drover_exe());
        self.both_sides(|runner, base, head, _| {
            let at = |dir: &Path| {
                parse_builtin_scanner(dir, &cmd)
                    .map(|s| found(s, runner.fixed_bugs()))
                    .transpose()
            };
            let (Some(Some(base)), Some(Some(head))) = (at(base.dir)?, at(head.dir)?) else {
                return Ok(None);
            };
            let mut names = Names::between(&base.names(), &head.names());
            for gone in &mut names.gone {
                *gone = base.told_apart(gone, &head.root);
            }
            Ok(Some(names))
        })
    }
}

impl Found {
    fn names(&self) -> Vec<String> {
        self.all.iter().map(Counted::shown).collect()
    }

    fn told_apart(&self, gone: &str, head: &Path) -> String {
        let mut alike = self.all.iter().filter(|c| c.shown() == gone);
        match (alike.next(), alike.next()) {
            (Some(one), Some(_)) => {
                let left = std::fs::read_to_string(head.join(&one.file)).map_or_else(
                    |_| "file gone".to_string(),
                    |text| format!("file now {}", short_digest(&law_list_digest(&[text]))),
                );
                format!("{gone} ({left})")
            }
            _ => gone.to_string(),
        }
    }
}

impl Counted {
    fn new(name: String, file: &str) -> Self {
        let file = file.to_string();
        Self { name, file }
    }

    fn shown(&self) -> String {
        format!("{} in {}", self.name, self.file)
    }
}

fn found(scanner: BuiltinScanner, fixed_bugs: Option<&BTreeSet<u64>>) -> Result<Option<Found>> {
    Ok(match scanner {
        BuiltinScanner::Bugs { mutants: true, .. } => None,
        BuiltinScanner::Bugs { root, lang, .. } => {
            let tests = scan_bugs(&root, lang, fixed_bugs)?.hits;
            let test = |t: &BugHit| Counted::new(format!("{} (bug {})", t.name, t.bug), &t.file);
            let all = tests.iter().map(test).collect();
            Some(Found { root, all })
        }
        BuiltinScanner::Invariants { root, kind, lang } => {
            let all = invariants(&scan_invariants(&root, lang)?, &kind);
            Some(Found { root, all })
        }
    })
}

fn invariants(report: &InvariantReport, kind: &str) -> Vec<Counted> {
    let wants = |one: &str| kind == one || kind == "all";
    let mut names = Vec::new();
    if wants("laws") {
        names.extend(report.laws.iter().map(|l| {
            let name = if l.about.is_empty() { &l.name } else { &l.about };
            Counted::new(name.clone(), &l.path)
        }));
    }
    if wants("kani") {
        names.extend(report.kani_proofs.iter().map(counted));
    }
    if wants("proptest") {
        names.extend(report.property_tests.iter().map(counted));
    }
    names
}

fn counted(hit: &InvariantHit) -> Counted {
    let name = if hit.kind == "fast-check" { "one" } else { &hit.name };
    Counted::new(name.to_string(), &hit.file)
}
