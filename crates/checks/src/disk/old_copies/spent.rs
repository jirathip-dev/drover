use super::contents::{holds_only, Names};
use super::locked::Locked;
use super::owners::{self, Origin};
use super::sources::{self, Built};
use crate::disk::merged::profiles;
use crate::disk::outputs::unit_hash;
use crate::disk::real_dir;
use crate::disk::targets::lookup;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

pub(super) struct Copy {
    pub(super) profile: PathBuf,
    pub(super) paths: Vec<PathBuf>,
    pub(super) result: u64,
    pub(super) deps: Vec<u64>,
    pub(super) gone: bool,
    pub(super) spent: bool,
    pub(super) origin: Origin,
}

#[derive(Deserialize)]
struct Fingerprint {
    deps: Vec<(u64, String, bool, u64)>,
    local: Vec<serde_json::Value>,
}

impl Fingerprint {
    fn compares_times(&self) -> bool {
        self.local
            .iter()
            .filter_map(|local| local.get("CheckDepInfo"))
            .any(|info| {
                info.get("checksum").is_some_and(|sum| sum == false)
                    || info.get("fingerprint").is_some_and(|kind| kind == "mtime")
            })
    }
}

pub(super) fn invalid<E>(_: E) -> io::Error {
    ErrorKind::InvalidData.into()
}

pub(super) fn read_bytes(path: &Path) -> io::Result<Vec<u8>> {
    if !path.symlink_metadata()?.is_file() {
        return Err(ErrorKind::InvalidData.into());
    }
    fs::read(path)
}

pub(super) fn read_file(path: &Path) -> io::Result<String> {
    String::from_utf8(read_bytes(path)?).map_err(invalid)
}

fn built(dep_info: &Path) -> io::Result<Option<Built>> {
    let Some(meta) = lookup(dep_info)?.filter(Metadata::is_file) else {
        return Ok(None);
    };
    let at = meta.modified()?;
    Ok(sources::tracked(&read_bytes(dep_info)?).map(|tracked| Built { at, tracked }))
}

fn first_sources(profile: &Path, infos: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    for info in infos {
        match read_file(info) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            text => {
                let own = info.strip_prefix(profile).map_err(invalid)?;
                return sources::parse(&text?, own).ok_or_else(|| ErrorKind::InvalidData.into());
            }
        }
    }
    Ok(Vec::new())
}

pub(super) fn list(dir: &Path) -> io::Result<Vec<PathBuf>> {
    match lookup(dir)? {
        None => Ok(Vec::new()),
        Some(meta) if meta.is_dir() => fs::read_dir(dir)?.map(|entry| Ok(entry?.path())).collect(),
        Some(_) => Err(ErrorKind::InvalidData.into()),
    }
}

pub(super) fn name_of(path: &Path) -> &str {
    path.file_name().and_then(|name| name.to_str()).unwrap_or_default()
}

fn split_hash(name: &str) -> Option<(&str, &str, &str)> {
    let (stem, rest) = name.split_at(name.find('.').unwrap_or(name.len()));
    let (package, hash) = stem.rsplit_once('-')?;
    unit_hash(hash).then_some((package, hash, rest))
}

struct Unit<'a> {
    profile: &'a Path,
    package: &'a str,
    hash: &'a str,
    home: &'a Path,
    fingerprint: PathBuf,
}

impl Unit<'_> {
    fn copy(
        &self,
        locked: &Locked,
        infos: impl FnOnce(&Names) -> Vec<PathBuf>,
        paths: impl FnOnce(&Names) -> io::Result<Vec<PathBuf>>,
    ) -> io::Result<Option<Copy>> {
        let files = list(&self.fingerprint)?;
        if files.is_empty() && holds_only(self.home, self.home, &|_, is_dir| is_dir)? {
            return Ok(None);
        }
        let mut names = files.iter().filter_map(|file| name_of(file).strip_suffix(".json"));
        let (Some(name), None) = (names.next(), names.next()) else {
            return Err(ErrorKind::InvalidData.into());
        };
        let print: Fingerprint = serde_json::from_str(&read_file(&self.fingerprint.join(format!("{name}.json")))?)?;
        let result = read_file(&self.fingerprint.join(name))?;
        if !unit_hash(&result) {
            return Err(ErrorKind::InvalidData.into());
        }
        let built = if print.compares_times() {
            built(&self.fingerprint.join(format!("dep-{name}")))?
        } else {
            None
        };
        let names = Names::of(self.package, self.hash, name);
        let compiled = names.as_ref().filter(|names| !names.script_run());
        let infos = compiled.map_or_else(Vec::new, infos);
        let sources = first_sources(self.profile, &infos)?;
        Ok(Some(Copy {
            profile: self.profile.to_path_buf(),
            paths: names.as_ref().map_or_else(|| Ok(Vec::new()), paths)?,
            result: u64::from_str_radix(&result, 16).map_err(invalid)?.swap_bytes(),
            deps: print.deps.iter().map(|(_, _, _, result)| *result).collect(),
            gone: locked.rules_out(self.package, &sources, built.as_ref()),
            spent: false,
            origin: Origin::new(self.package, names.as_ref(), &sources, infos),
        }))
    }

    fn flat(&self, locked: &Locked, places: &HashMap<String, Vec<PathBuf>>) -> io::Result<Option<Copy>> {
        let infos = |names: &Names| {
            let script = format!("build/{}-{}", self.package, self.hash);
            let folder = Some(names.folder())
                .filter(|folder| *folder != "build")
                .unwrap_or(&script);
            let info = format!("{}-{}.d", names.krate, self.hash);
            vec![self.profile.join(folder).join(info)]
        };
        let paths = |names: &Names| {
            let known = |parts: &[&str], dir: bool| names.flat(parts, dir);
            let mut paths = Vec::new();
            for path in std::iter::once(&self.fingerprint).chain(places.get(self.hash).into_iter().flatten()) {
                if !holds_only(self.profile, path, &known)? {
                    return Ok(Vec::new());
                }
                paths.push(path.clone());
            }
            Ok(paths)
        };
        self.copy(locked, infos, paths)
    }

    fn nested(&self, locked: &Locked, dir: &Path) -> io::Result<Option<Copy>> {
        let infos = |names: &Names| {
            let files = [format!("{}-{}.d", names.krate, self.hash), format!("{}.d", names.krate)];
            files.map(|name| dir.join("out").join(name)).to_vec()
        };
        let paths = |names: &Names| {
            let tidy = holds_only(dir, dir, &|parts, is_dir| names.nested(parts, is_dir))?;
            Ok(tidy.then(|| dir.to_path_buf()).into_iter().collect())
        };
        self.copy(locked, infos, paths)
    }
}

fn read(profile: &Path, locked: &Locked, found: &mut Vec<Copy>) -> io::Result<()> {
    let mut places: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for dir in ["deps", "examples", "build"] {
        for path in list(&profile.join(dir))? {
            if let Some((_, hash, _)) = split_hash(name_of(&path)) {
                places.entry(hash.to_owned()).or_default().push(path);
            }
        }
    }
    for dir in list(&profile.join(".fingerprint"))?.iter().filter(|dir| real_dir(dir)) {
        if let Some((package, hash, "")) = split_hash(name_of(dir)) {
            let unit = Unit {
                profile,
                package,
                hash,
                home: dir,
                fingerprint: dir.clone(),
            };
            found.extend(unit.flat(locked, &places)?);
        }
    }
    for package in list(&profile.join("build"))?.iter().filter(|dir| real_dir(dir)) {
        for dir in list(package)?.iter().filter(|dir| unit_hash(name_of(dir))) {
            let unit = Unit {
                profile,
                package: name_of(package),
                hash: name_of(dir),
                home: dir,
                fingerprint: dir.join("fingerprint"),
            };
            found.extend(unit.nested(locked, dir)?);
        }
    }
    Ok(())
}

fn own_workspace(profile: &Path, target: &Path) -> io::Result<bool> {
    for dir in profile.ancestors().take_while(|dir| dir.starts_with(target)) {
        if lookup(&dir.join("Cargo.lock"))?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn copies(wt: &Path, target: &Path) -> io::Result<Vec<Copy>> {
    let locked = Locked::read(wt, target)?;
    let mut all = Vec::new();
    for profile in profiles(target)? {
        if !own_workspace(&profile, target)? {
            read(&profile, &locked, &mut all)?;
        }
    }
    owners::judge(&mut all, &locked)?;
    all.retain(|copy| copy.spent && !copy.paths.is_empty());
    Ok(all)
}
