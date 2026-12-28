use super::sources::{downloaded, registry_folder, Built};
use super::spent::{invalid, read_file};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
struct Lockfile {
    package: Vec<Package>,
}

impl Lockfile {
    fn complete(&self) -> bool {
        let named = |p: &Package| [p.name.clone(), format!("{} {}", p.name, p.version)];
        let named: HashSet<String> = self.package.iter().flat_map(named).collect();
        let mut needed = self.package.iter().flat_map(|p| &p.dependencies);
        !named.is_empty() && needed.all(|dep| named.contains(dep.split_once(" (").map_or(dep.as_str(), |(dep, _)| dep)))
    }
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    #[serde(default)]
    dependencies: Vec<String>,
}

fn lockfiles(wt: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut left = vec![wt.to_path_buf()];
    while let Some(dir) = left.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                left.push(entry.path());
            } else if entry.file_name() == "Cargo.lock" {
                found.push(entry.path());
            }
        }
    }
    Ok(found)
}

pub(super) struct Locked {
    wt: PathBuf,
    roots: Vec<PathBuf>,
    names: HashSet<String>,
    versions: HashSet<String>,
}

impl Locked {
    pub(super) fn read(wt: &Path, target: &Path) -> io::Result<Self> {
        let mut locked = Self {
            wt: wt.to_path_buf(),
            roots: Vec::new(),
            names: HashSet::new(),
            versions: HashSet::new(),
        };
        for file in lockfiles(wt)? {
            let lock: Lockfile = toml::from_str(&read_file(&file)?).map_err(invalid)?;
            if !lock.complete() {
                return Err(ErrorKind::InvalidData.into());
            }
            for package in lock.package {
                locked.versions.insert(format!("{}-{}", package.name, package.version));
                locked.names.insert(package.name);
            }
            locked.roots.extend(file.parent().map(Path::to_path_buf));
        }
        if locked.roots.iter().all(|root| root.starts_with(target)) {
            return Err(ErrorKind::NotFound.into());
        }
        Ok(locked)
    }

    pub(super) fn roots_of(&self, package: &str) -> Vec<PathBuf> {
        let roots = self.roots.iter().filter(|_| self.names.contains(package));
        roots.filter_map(|root| root.canonicalize().ok()).collect()
    }

    pub(super) fn rules_out(&self, package: &str, sources: &[PathBuf], built: Option<&Built>) -> bool {
        let root = sources.first().filter(|root| !root.starts_with(&self.wt));
        let version = root.and_then(|root| registry_folder(root)).filter(|folder| {
            let version = folder.strip_prefix(package).and_then(|rest| rest.strip_prefix('-'));
            version.is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
        });
        match version {
            Some(version) => !self.versions.contains(version),
            None => built.is_some_and(|built| self.edited_since(sources, built)),
        }
    }

    fn edited_since(&self, sources: &[PathBuf], built: &Built) -> bool {
        let mut edited = false;
        for root in &self.roots {
            let tracked = sources.iter().filter(|source| !downloaded(source));
            let tracked = tracked
                .map(|source| root.join(source))
                .filter(|path| path.starts_with(&self.wt) && built.tracked.iter().any(|file| path.ends_with(file)));
            let last = tracked.filter_map(|path| path.metadata().ok()?.modified().ok()).max();
            if last.is_some_and(|last| last <= built.at) {
                return false;
            }
            edited |= last.is_some();
        }
        edited
    }
}
