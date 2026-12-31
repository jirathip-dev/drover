use super::contents::Names;
use super::locked::Locked;
use super::sources::downloaded;
use super::spent::{list, name_of, read_bytes, Copy};
use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

pub(super) const STRING_END: u8 = 0xc1;

enum Kind {
    Downloaded,
    ScriptRun,
    Library(PathBuf),
    Program(PathBuf),
    Unknown,
}

pub(super) struct Origin {
    package: String,
    kind: Kind,
    infos: Vec<PathBuf>,
    ours: Option<bool>,
}

impl Origin {
    pub(super) fn new(package: &str, names: Option<&Names>, sources: &[PathBuf], infos: Vec<PathBuf>) -> Self {
        let relative = sources.iter().find(|source| source.is_relative()).cloned();
        let kind = match (names, relative) {
            (Some(names), _) if names.script_run() => Kind::ScriptRun,
            _ if sources.first().is_some_and(|root| downloaded(root)) => Kind::Downloaded,
            (Some(names), Some(source)) if names.library() => Kind::Library(source),
            (Some(_), Some(source)) => Kind::Program(source),
            _ => Kind::Unknown,
        };
        Self {
            package: package.to_owned(),
            kind,
            infos,
            ours: None,
        }
    }

    fn local(&self) -> bool {
        !matches!(self.kind, Kind::Downloaded | Kind::ScriptRun)
    }

    fn owned(&self) -> bool {
        self.ours == Some(true)
    }

    fn follows_library(&self) -> bool {
        self.ours.is_none() && matches!(self.kind, Kind::Program(_) | Kind::ScriptRun)
    }

    fn compiled_here(&self, locked: &Locked) -> io::Result<Option<bool>> {
        let roots = locked.roots_of(&self.package);
        for info in self.infos.iter().filter(|_| !roots.is_empty()) {
            let found = match &self.kind {
                Kind::Library(source) => library_from(info, source, &roots)?,
                Kind::Program(source) => program_from(info, source, &roots)?,
                _ => None,
            };
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }
}

fn library_from(info: &Path, source: &Path, roots: &[PathBuf]) -> io::Result<Option<bool>> {
    let paths = roots.iter().map(|root| root.join(source));
    let paths: Vec<Vec<u8>> = paths.filter_map(|path| recorded(path.to_str()?)).collect();
    let stem = info.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
    for end in ["rmeta", "rlib", "dylib", "so"] {
        match read_bytes(&info.with_file_name(format!("lib{stem}.{end}"))) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            bytes => {
                let bytes = bytes?;
                let mut strings = bytes.split(|byte| *byte == STRING_END);
                return Ok(Some(strings.any(|text| paths.iter().any(|path| text.ends_with(path)))));
            }
        }
    }
    Ok(None)
}

fn program_from(info: &Path, source: &Path, roots: &[PathBuf]) -> io::Result<Option<bool>> {
    let stem = info.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
    let (Some(folder), Some(source)) = (info.parent(), source.to_str()) else {
        return Ok(None);
    };
    let ours = |text: &[u8]| roots.iter().any(|root| root.as_os_str().as_encoded_bytes() == text);
    let own = |file: &Path| name_of(file).strip_prefix(stem).is_some_and(|end| end.starts_with('.'));
    let unit = format!("{source}/@/");
    for object in list(folder)?
        .iter()
        .filter(|file| own(file) && name_of(file).ends_with(".rcgu.o"))
    {
        let bytes = read_bytes(object)?;
        let strings = bytes.split(|byte| *byte == 0);
        let mut pairs = strings.clone().zip(strings.skip(1));
        if let Some((_, folder)) = pairs.find(|(name, _)| name.starts_with(unit.as_bytes())) {
            return Ok(Some(ours(folder)));
        }
    }
    match read_bytes(&folder.join(stem)) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        program => Ok(program?.split(|byte| *byte == 0).any(ours).then_some(true)),
    }
}

pub(super) fn recorded(path: &str) -> Option<Vec<u8>> {
    let mut left = path.len();
    let mut bytes = Vec::new();
    while left > 0x7f {
        bytes.push(u8::try_from(left & 0x7f).ok()? | 0x80);
        left >>= 7;
    }
    bytes.push(u8::try_from(left).ok()?);
    bytes.extend(path.as_bytes());
    Some(bytes)
}

fn spread(all: &mut [Copy]) {
    for copy in all.iter_mut() {
        copy.spent = copy.gone;
    }
    loop {
        let usable: HashSet<u64> = all.iter().filter(|copy| !copy.spent).map(|copy| copy.result).collect();
        let results = all.iter().map(|copy| copy.result);
        let spent: HashSet<u64> = results.filter(|result| !usable.contains(result)).collect();
        let mut more = false;
        for copy in all.iter_mut().filter(|copy| !copy.spent) {
            copy.spent = copy.deps.iter().any(|dep| spent.contains(dep));
            more |= copy.spent;
        }
        if !more {
            break;
        }
    }
}

fn built_with(all: &[Copy], start: impl Fn(&Copy) -> bool) -> HashSet<u64> {
    let mut deps: HashMap<u64, Vec<u64>> = HashMap::new();
    for copy in all {
        deps.entry(copy.result).or_default().extend(&copy.deps);
    }
    let mut left: Vec<u64> = all.iter().filter(|copy| start(copy)).map(|copy| copy.result).collect();
    let mut seen: HashSet<u64> = left.iter().copied().collect();
    while let Some(result) = left.pop() {
        left.extend(deps.get(&result).into_iter().flatten().filter(|dep| seen.insert(**dep)));
    }
    seen
}

fn find_owned(all: &mut [Copy], locked: &Locked) -> io::Result<()> {
    let spent = all.iter().filter(|copy| copy.spent && copy.origin.local());
    let packages: HashSet<String> = spent.map(|copy| copy.origin.package.clone()).collect();
    for copy in all.iter_mut().filter(|copy| packages.contains(&copy.origin.package)) {
        copy.origin.ours = copy.origin.compiled_here(locked)?;
    }
    loop {
        let mut results: HashSet<(String, u64)> = HashSet::new();
        let mut deps: HashSet<(String, u64)> = HashSet::new();
        for copy in all.iter().filter(|copy| copy.origin.owned()) {
            let named = |result: &u64| (copy.origin.package.clone(), *result);
            results.insert(named(&copy.result));
            deps.extend(copy.deps.iter().map(named));
        }
        let mut more = false;
        for copy in all.iter_mut().filter(|copy| copy.origin.follows_library()) {
            let named = |result: &u64| (copy.origin.package.clone(), *result);
            let owned =
                deps.contains(&named(&copy.result)) || copy.deps.iter().any(|dep| results.contains(&named(dep)));
            copy.origin.ours = owned.then_some(true);
            more |= owned;
        }
        if !more {
            return Ok(());
        }
    }
}

pub(super) fn judge(all: &mut [Copy], locked: &Locked) -> io::Result<()> {
    spread(all);
    find_owned(all, locked)?;
    let kept = built_with(all, |copy| copy.spent && copy.origin.local() && !copy.origin.owned());
    for copy in all.iter_mut() {
        copy.gone &= !kept.contains(&copy.result);
    }
    spread(all);
    Ok(())
}
