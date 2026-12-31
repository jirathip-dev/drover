use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const RUNS: [&str; 3] = ["test-", "run-", "doc-"];
const KINDS: [&str; 6] = [
    "lib-",
    "bin-",
    "integration-test-",
    "example-",
    "bench-",
    "build-script-",
];
const PROGRAM: [&str; 5] = ["", ".exe", ".wasm", ".pdb", ".dwp"];
const LIBRARY: [&str; 4] = [".dll", ".dll.lib", ".wasm", ".pdb"];
const LIB_PREFIXED: [&str; 5] = [".rlib", ".rmeta", ".a", ".so", ".dylib"];
const SCRIPT_RUN: [&str; 5] = ["invoked.timestamp", "output", "stdout", "stderr", "root-output"];

pub(super) struct Names<'a> {
    package: &'a str,
    hash: &'a str,
    print: &'a str,
    run: &'a str,
    kind: &'a str,
    pub(super) krate: String,
}

fn in_bundle(made: &str, inner: &[&str], dir: bool) -> bool {
    match inner {
        ["Contents"]
        | ["Contents", "Resources"]
        | ["Contents", "Resources", "DWARF" | "Relocations"]
        | ["Contents", "Resources", "Relocations", _] => dir,
        ["Contents", "Info.plist"] => !dir,
        ["Contents", "Resources", "DWARF", file] => !dir && *file == made,
        ["Contents", "Resources", "Relocations", _, file] => !dir && file.strip_suffix(".yml") == Some(made),
        _ => false,
    }
}

fn base36(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
}

impl<'a> Names<'a> {
    pub(super) fn of(package: &'a str, hash: &'a str, print: &'a str) -> Option<Self> {
        let cut = |text: &'a str, starts: &[&'static str]| {
            let mut cuts = starts.iter().map(|start| (*start, text.strip_prefix(start)));
            cuts.find_map(|(start, rest)| Some((start, rest?)))
        };
        let (run, target) = cut(print, &RUNS).unwrap_or(("", print));
        let (kind, name) = cut(target, &KINDS)?;
        Some(Self {
            package,
            hash,
            print,
            run,
            kind,
            krate: name.replace('-', "_"),
        })
    }

    pub(super) fn script_run(&self) -> bool {
        self.run == "run-"
    }

    pub(super) fn library(&self) -> bool {
        self.run.is_empty() && matches!(self.kind, "lib-" | "example-")
    }

    fn program(&self) -> bool {
        self.run == "test-" || self.run.is_empty() && self.kind != "lib-"
    }

    pub(super) fn folder(&self) -> &'static str {
        match self.kind {
            "example-" => "examples",
            "build-script-" => "build",
            _ => "deps",
        }
    }

    fn print(&self, file: &str) -> bool {
        file == "invoked.timestamp"
            || file.strip_suffix(".json").unwrap_or(file) == self.print
            || file.strip_prefix("dep-").or_else(|| file.strip_prefix("output-")) == Some(self.print)
    }

    fn object(&self, end: &str) -> bool {
        let parts = end.strip_prefix('.').and_then(|end| end.strip_suffix(".rcgu.o"));
        let parts: Vec<&str> = parts.map_or_else(Vec::new, |parts| parts.split('.').collect());
        match parts.as_slice() {
            [unit, session] => base36(unit, 25) && base36(session, 7),
            [krate, unit, number] => {
                let hash = unit.strip_suffix("-cgu").unwrap_or_default();
                *krate == self.krate
                    && (1..=16).contains(&hash.len())
                    && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    && !number.is_empty()
                    && number.bytes().all(|b| b.is_ascii_digit())
            }
            _ => false,
        }
    }

    fn file(&self, name: &str) -> bool {
        let (stem, end) = name.split_at(name.find('.').unwrap_or(name.len()));
        let own = stem.strip_suffix(self.hash).and_then(|stem| stem.strip_suffix('-'));
        let own = own.unwrap_or(stem);
        let (library, program) = (self.library(), self.program());
        let plain = library && LIBRARY.contains(&end)
            || program && PROGRAM.contains(&end)
            || (library || program) && (end == ".d" || self.object(end));
        let prefixed = library && LIB_PREFIXED.contains(&end) || program && end == ".rmeta";
        own == self.krate && plain || own.strip_prefix("lib") == Some(&self.krate) && prefixed
    }

    fn output(&self, parts: &[&str], dir: bool) -> bool {
        let Some((name, inner)) = parts.split_first() else {
            return false;
        };
        let linked = |made: &&str| self.file(made) && (!made.strip_suffix(".dylib").unwrap_or(made).contains('.'));
        match name.strip_suffix(".dSYM").filter(linked) {
            Some(_) if inner.is_empty() => dir,
            Some(made) => in_bundle(made, inner, dir),
            None => inner.is_empty() && !dir && self.file(name),
        }
    }

    pub(super) fn flat(&self, parts: &[&str], dir: bool) -> bool {
        match parts {
            [".fingerprint", _] => dir,
            [".fingerprint", _, file] => !dir && self.print(file),
            [folder, ..] if *folder != self.folder() => false,
            ["build", unit] => dir && unit.strip_suffix(self.hash) == Some(&format!("{}-", self.package)),
            ["build", _, "out"] if self.script_run() => dir,
            ["build", _, file] if self.script_run() => !dir && SCRIPT_RUN.contains(file),
            ["build", _, file] if file.replace('-', "_") == self.krate => !dir && self.program(),
            ["build", _, inner @ ..] | ["deps" | "examples", inner @ ..] => self.output(inner, dir),
            _ => false,
        }
    }

    pub(super) fn nested(&self, parts: &[&str], dir: bool) -> bool {
        match parts {
            ["fingerprint" | "out"] => dir,
            ["fingerprint", file] => !dir && self.print(file),
            ["run"] => dir && self.script_run(),
            ["run", file] => !dir && self.script_run() && SCRIPT_RUN.contains(file),
            ["out", inner @ ..] => self.output(inner, dir),
            _ => false,
        }
    }
}

pub(super) fn holds_only(base: &Path, path: &Path, known: &dyn Fn(&[&str], bool) -> bool) -> io::Result<bool> {
    let mut left: Vec<PathBuf> = vec![path.to_path_buf()];
    while let Some(path) = left.pop() {
        let meta = path.symlink_metadata()?;
        let parts = path.strip_prefix(base).ok();
        let parts = parts.and_then(|inner| inner.iter().map(|part| part.to_str()).collect::<Option<Vec<_>>>());
        let fits = parts.is_some_and(|parts| parts.is_empty() || known(&parts, meta.is_dir()));
        if !fits || !meta.is_dir() && !meta.is_file() {
            return Ok(false);
        }
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                left.push(entry?.path());
            }
        }
    }
    Ok(true)
}
