#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "all registry schema variants are supported by needs/*.toml and setup_scan"
)]
pub enum When {
    Always,
    Role(&'static str),
    Job(&'static str),
    Key(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "all registry schema variants are supported by needs/*.toml and setup_scan"
)]
pub enum Kind {
    File(&'static str),
    Key(&'static str),
    Secret(&'static str),
    Tool(&'static str),
    Recipe(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeedSpec {
    #[allow(dead_code, reason = "links every declared Need variant into ALL")]
    pub need: Need,
    pub id: &'static str,
    pub feature: &'static str,
    pub when: When,
    pub kind: Kind,
    pub fix: &'static str,
    pub required: bool,
    pub check: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Need {
    RulesMd,
    DocsMd,
    ArchToml,
    LessonsDir,
    ToolsToml,
    PrBody,
    GatekeeperConfig,
    GatekeeperRun,
    GatekeeperBaseline,
    GatekeeperGates,
    GatekeeperTool,
    RatchetDir,
    ShedTool,
    VerifyRecipe,
}

pub(crate) const ALL: &[NeedSpec] = &[
    NeedSpec {
        need: Need::RulesMd,
        id: "rules-md",
        feature: "conventions",
        when: When::Always,
        kind: Kind::File(".drover/rules.md"),
        fix: "add .drover/rules.md listing repo invariants and the gates that enforce them",
        required: false,
        check: true,
    },
    NeedSpec {
        need: Need::DocsMd,
        id: "docs-md",
        feature: "conventions",
        when: When::Always,
        kind: Kind::File(".drover/docs.md"),
        fix: "add .drover/docs.md summarizing crate architecture for agent lanes",
        required: false,
        check: true,
    },
    NeedSpec {
        need: Need::ArchToml,
        id: "arch-toml",
        feature: "conventions",
        when: When::Always,
        kind: Kind::File(".drover/arch.toml"),
        fix: "add .drover/arch.toml declaring crate layers and allowed dependencies",
        required: false,
        check: true,
    },
    NeedSpec {
        need: Need::LessonsDir,
        id: "lessons-dir",
        feature: "conventions",
        when: When::Always,
        kind: Kind::File(".drover/lessons"),
        fix: "add .drover/lessons/<topic>.md when recurring review lessons need durable rules",
        required: false,
        check: true,
    },
    NeedSpec {
        need: Need::ToolsToml,
        id: "tools-toml",
        feature: "conventions",
        when: When::Always,
        kind: Kind::File(".agents/tools.toml"),
        fix: "add .agents/tools.toml if this repo declares extra tool CLIs for setup scanning",
        required: false,
        check: true,
    },
    NeedSpec {
        need: Need::PrBody,
        id: "pr-body",
        feature: "drive",
        when: When::Always,
        kind: Kind::File(".drover/pr-body.md"),
        fix: "lane-local PR body file; written by lanes and removed by drive",
        required: false,
        check: false,
    },
    NeedSpec {
        need: Need::GatekeeperConfig,
        id: "gatekeeper-config",
        feature: "gatekeeper",
        when: When::Always,
        kind: Kind::File(".gatekeeper/config.toml"),
        fix: "initialize .gatekeeper/config.toml (or set check_cmd in drover.toml)",
        required: false,
        check: true,
    },
    NeedSpec {
        need: Need::GatekeeperRun,
        id: "gatekeeper-run",
        feature: "gatekeeper",
        when: When::Always,
        kind: Kind::File(".gatekeeper/run"),
        fix: "commit the pinned .gatekeeper/run wrapper so checks run identically everywhere",
        required: false,
        check: true,
    },
    NeedSpec {
        need: Need::GatekeeperBaseline,
        id: "gatekeeper-baseline",
        feature: "gatekeeper",
        when: When::Always,
        kind: Kind::File(".gatekeeper/baseline"),
        fix: "commit gatekeeper baselines under .gatekeeper/baseline/",
        required: false,
        check: false,
    },
    NeedSpec {
        need: Need::GatekeeperGates,
        id: "gatekeeper-gates",
        feature: "gatekeeper",
        when: When::Always,
        kind: Kind::File(".gatekeeper/gates"),
        fix: "add local gate and [law] definitions under .gatekeeper/gates/",
        required: false,
        check: false,
    },
    NeedSpec {
        need: Need::GatekeeperTool,
        id: "gatekeeper-tool",
        feature: "gatekeeper",
        when: When::Always,
        kind: Kind::Tool("gatekeeper"),
        fix: "install gatekeeper or commit the pinned .gatekeeper/run wrapper",
        required: false,
        check: true,
    },
    NeedSpec {
        need: Need::RatchetDir,
        id: "ratchet-dir",
        feature: "ratchet",
        when: When::Always,
        kind: Kind::File(".drover/ratchet"),
        fix: "add .drover/ratchet/<job>.toml to customize ratchet metrics for this repo",
        required: false,
        check: true,
    },
    NeedSpec {
        need: Need::ShedTool,
        id: "shed-tool",
        feature: "shed",
        when: When::Always,
        kind: Kind::Tool("shed"),
        fix: "install shed so drover can run agent lanes",
        required: false,
        check: true,
    },
    NeedSpec {
        need: Need::VerifyRecipe,
        id: "verify-recipe",
        feature: "verify",
        when: When::Role("verify"),
        kind: Kind::File(".drover/verify.md"),
        fix: "write .drover/verify.md describing how to verify changes in this repo",
        required: true,
        check: true,
    },
];

pub const fn path(n: Need) -> &'static str {
    match n {
        Need::RulesMd => ".drover/rules.md",
        Need::DocsMd => ".drover/docs.md",
        Need::ArchToml => ".drover/arch.toml",
        Need::LessonsDir => ".drover/lessons",
        Need::ToolsToml => ".agents/tools.toml",
        Need::PrBody => ".drover/pr-body.md",
        Need::GatekeeperConfig => ".gatekeeper/config.toml",
        Need::GatekeeperRun => ".gatekeeper/run",
        Need::GatekeeperBaseline => ".gatekeeper/baseline",
        Need::GatekeeperGates => ".gatekeeper/gates",
        Need::GatekeeperTool => "gatekeeper",
        Need::RatchetDir => ".drover/ratchet",
        Need::ShedTool => "shed",
        Need::VerifyRecipe => ".drover/verify.md",
    }
}

pub fn all() -> &'static [NeedSpec] {
    ALL
}

pub fn gatekeeper_check_cmd() -> String {
    format!("./{} check", path(Need::GatekeeperRun))
}

pub fn gatekeeper_baseline_prefix() -> String {
    format!("{}/", path(Need::GatekeeperBaseline))
}

pub const LANE_BODY: &str = path(Need::PrBody);

pub const GATE_DIR: &str = "target/gatekeeper/";

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{ensure, Result};
    use serde::Deserialize;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct NeedFile {
        feature: String,
        when: WhenSpec,
        #[serde(default)]
        need: Vec<NeedEntry>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WhenSpec {
        #[serde(default)]
        always: bool,
        role: Option<String>,
        job: Option<String>,
        key: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct NeedEntry {
        id: String,
        kind: String,
        path: Option<String>,
        key: Option<String>,
        secret: Option<String>,
        tool: Option<String>,
        recipe: Option<String>,
        fix: String,
        #[serde(default)]
        required: bool,
        #[serde(default = "default_true")]
        check: bool,
    }

    fn default_true() -> bool {
        true
    }

    #[test]
    fn registry_contains_expected_paths() {
        assert_ne!(all().len(), 0);
        assert_eq!(path(Need::VerifyRecipe), ".drover/verify.md");
        assert_eq!(path(Need::ArchToml), ".drover/arch.toml");
        assert_eq!(path(Need::ToolsToml), ".agents/tools.toml");
        assert_eq!(path(Need::GatekeeperRun), ".gatekeeper/run");
        assert_eq!(gatekeeper_check_cmd(), "./.gatekeeper/run check");
    }

    type NeedRow = (
        String,
        String,
        (&'static str, String),
        String,
        String,
        String,
        bool,
        bool,
    );

    fn parse_need_when(file_path: &Path, when: WhenSpec) -> Result<(&'static str, String)> {
        let mut whens = Vec::new();
        if when.always {
            whens.push(("always", String::new()));
        }
        if let Some(r) = when.role {
            whens.push(("role", r));
        }
        if let Some(j) = when.job {
            whens.push(("job", j));
        }
        if let Some(k) = when.key {
            whens.push(("key", k));
        }
        ensure!(
            whens.len() == 1,
            "{}: when must set exactly one variant",
            file_path.display()
        );
        whens.into_iter().next().ok_or_else(|| anyhow::anyhow!("missing when"))
    }

    fn parse_need_file(file_path: &Path, seen_ids: &mut BTreeSet<String>) -> Result<Vec<NeedRow>> {
        let parsed: NeedFile = toml::from_str(&std::fs::read_to_string(file_path)?)?;
        ensure!(
            !parsed.feature.trim().is_empty(),
            "{}: empty feature",
            file_path.display()
        );
        let when = parse_need_when(file_path, parsed.when)?;
        let mut rows = Vec::new();
        for entry in parsed.need {
            let valid_id = !entry.id.is_empty()
                && entry
                    .id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                && entry.id.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && entry.id.split('-').all(|seg| !seg.is_empty());
            ensure!(valid_id, "{}: invalid need id `{}`", file_path.display(), entry.id);
            ensure!(seen_ids.insert(entry.id.clone()), "duplicate need id `{}`", entry.id);
            ensure!(!entry.fix.trim().is_empty(), "empty fix for `{}`", entry.id);
            let target = match entry.kind.as_str() {
                "file" => entry.path,
                "key" => entry.key,
                "secret" => entry.secret,
                "tool" => entry.tool,
                "recipe" => entry.recipe.or(entry.path),
                other => anyhow::bail!("unknown kind `{other}`"),
            }
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("missing target for `{}`", entry.id))?;
            rows.push((
                entry.id,
                parsed.feature.clone(),
                when.clone(),
                entry.kind,
                target,
                entry.fix,
                entry.required,
                entry.check,
            ));
        }
        Ok(rows)
    }

    fn spec_row(spec: &NeedSpec) -> NeedRow {
        let when = match spec.when {
            When::Always => ("always", String::new()),
            When::Role(s) => ("role", s.to_string()),
            When::Job(s) => ("job", s.to_string()),
            When::Key(s) => ("key", s.to_string()),
        };
        let (kind, target) = match spec.kind {
            Kind::File(s) => ("file".to_string(), s.to_string()),
            Kind::Key(s) => ("key".to_string(), s.to_string()),
            Kind::Secret(s) => ("secret".to_string(), s.to_string()),
            Kind::Tool(s) => ("tool".to_string(), s.to_string()),
            Kind::Recipe(s) => ("recipe".to_string(), s.to_string()),
        };
        assert_eq!(path(spec.need), target, "path() mismatch for {}", spec.id);
        (
            spec.id.to_string(),
            spec.feature.to_string(),
            when,
            kind,
            target,
            spec.fix.to_string(),
            spec.required,
            spec.check,
        )
    }

    #[test]
    fn needs_table_matches_toml_files() -> Result<()> {
        let needs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("needs");
        let mut files: Vec<_> = std::fs::read_dir(&needs_dir)?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("toml"))
            .collect();
        files.sort();
        let mut expected = Vec::new();
        let mut seen_ids = BTreeSet::new();
        for file_path in files {
            expected.extend(parse_need_file(&file_path, &mut seen_ids)?);
        }
        let actual: Vec<_> = all().iter().map(spec_row).collect();
        assert_eq!(
            actual, expected,
            "crates/base/src/needs.rs static table drifted from crates/base/needs/*.toml"
        );
        Ok(())
    }

    const NOT_FROM_CORE: [&str; 6] = ["laws", "leakscan", "har", "hosts", "server", "cli"];

    #[test]
    fn no_undeclared_repo_path_literals_in_core_and_the_crates_split_from_it() -> Result<()> {
        let crates_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut checked = BTreeSet::new();
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&crates_dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let src_dir = entry.path().join("src");
            if src_dir.is_dir() && !NOT_FROM_CORE.contains(&name.as_str()) {
                let mut found = Vec::new();
                collect_rs_files(&src_dir, &mut found);
                files.extend(found.into_iter().map(|file| (name.clone(), src_dir.clone(), file)));
                checked.insert(name);
            }
        }
        files.sort();
        assert!(
            ["base", "core"].iter().all(|name| checked.contains(*name)),
            "{checked:?}"
        );

        let forbidden = [".drover/", ".gatekeeper/", ".agents/", "secret:"];
        let mut violations = Vec::new();

        for (name, src_dir, file) in files {
            let rel = file.strip_prefix(&src_dir).unwrap_or(&file);
            if (name == "base" && rel == Path::new("needs.rs")) || rel.starts_with("tests") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let prod = strip_cfg_test(&text);
            for (line, lit) in extract_string_literals(&prod) {
                if let Some(bad) = forbidden.iter().find(|pat| lit.contains(*pat)) {
                    violations.push(format!(
                        "{name}/{}:{line}: literal contains `{bad}` -> {lit:?}",
                        rel.display()
                    ));
                }
            }
        }

        assert!(
            violations.is_empty(),
            "undeclared repo path literals found outside needs.rs (use needs::path instead):\n{}",
            violations.join("\n")
        );
        Ok(())
    }

    #[test]
    fn strip_cfg_test_keeps_production_code_after_test_items() {
        let sample = "\
const BEFORE: &str = \"ok\";
#[cfg(test)]
use crate::fake;
#[cfg(test)]
fn test_helper() {
    let _ = \".drover/ignored-in-fn\";
    let brace = '}';
}
const AFTER_FN: &str = \".drover/caught-after-fn\";
#[cfg(test)]
mod tests {
    const INSIDE: &str = \".gatekeeper/ignored-in-mod\";
}
const AFTER_MOD: &str = \".agents/caught-after-mod\";
";
        let prod = strip_cfg_test(sample);
        let lits: Vec<(usize, String)> = extract_string_literals(&prod);
        assert_eq!(
            lits,
            vec![
                (1, "ok".into()),
                (9, ".drover/caught-after-fn".into()),
                (14, ".agents/caught-after-mod".into()),
            ]
        );
    }

    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    fn strip_cfg_test(src: &str) -> String {
        let bytes = src.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0usize;

        while i < bytes.len() {
            if let Some(after_attr) = match_cfg_test_attr(src, i) {
                let end = skip_annotated_item(src, bytes, after_attr);
                for &b in bytes.get(i..end).unwrap_or(&[]) {
                    out.push(if b == b'\n' { b'\n' } else { b' ' });
                }
                i = end;
                continue;
            }
            if let Some(next_i) = skip_non_code_token(src, bytes, i) {
                out.extend_from_slice(bytes.get(i..next_i).unwrap_or(&[]));
                i = next_i;
                continue;
            }
            if let Some(&b) = bytes.get(i) {
                out.push(b);
            }
            i += 1;
        }
        String::from_utf8(out).unwrap_or_default()
    }

    fn match_cfg_test_attr(src: &str, start: usize) -> Option<usize> {
        let rest = src.get(start..)?;
        if rest.starts_with("#[cfg(test)]") {
            return Some(start + "#[cfg(test)]".len());
        }
        None
    }

    fn skip_annotated_item(src: &str, bytes: &[u8], mut i: usize) -> usize {
        let mut brace_depth = 0usize;
        let mut paren_depth = 0usize;
        let mut bracket_depth = 0usize;
        let mut saw_brace = false;

        while i < bytes.len() {
            if let Some(next_i) = skip_non_code_token(src, bytes, i) {
                i = next_i;
                continue;
            }
            let b = bytes.get(i).copied().unwrap_or(0);
            match b {
                b'(' => paren_depth += 1,
                b')' => paren_depth = paren_depth.saturating_sub(1),
                b'[' => bracket_depth += 1,
                b']' => bracket_depth = bracket_depth.saturating_sub(1),
                b'{' => {
                    brace_depth += 1;
                    saw_brace = true;
                }
                b'}' => {
                    brace_depth = brace_depth.saturating_sub(1);
                    if saw_brace && brace_depth == 0 {
                        return i + 1;
                    }
                }
                b';' if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 => {
                    return i + 1;
                }
                _ => {}
            }
            i += 1;
        }
        bytes.len()
    }

    fn skip_non_code_token(src: &str, bytes: &[u8], i: usize) -> Option<usize> {
        let b = bytes.get(i).copied()?;
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            let mut j = i + 2;
            while j < bytes.len() && bytes.get(j) != Some(&b'\n') {
                j += 1;
            }
            return Some(j);
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut dummy_line = 0usize;
            return Some(skip_block_comment(bytes, i + 2, &mut dummy_line));
        }
        if b == b'r' {
            let mut dummy_line = 0usize;
            if let Some((next_i, _)) = read_raw_string(src, bytes, i, &mut dummy_line) {
                return Some(next_i);
            }
        }
        if b == b'"' {
            let mut dummy_line = 0usize;
            let (next_i, _) = read_quoted_string(src, bytes, i + 1, &mut dummy_line);
            return Some(next_i);
        }
        if b == b'\'' {
            return skip_char_literal(bytes, i);
        }
        None
    }

    fn skip_char_literal(bytes: &[u8], i: usize) -> Option<usize> {
        let next = bytes.get(i + 1).copied()?;
        if next == b'\\' {
            let mut j = i + 2;
            while j < bytes.len() && bytes.get(j) != Some(&b'\n') {
                if bytes.get(j) == Some(&b'\'') {
                    return Some(j + 1);
                }
                j += 1;
            }
            return None;
        }
        if next != b'\'' && next != b'\n' && bytes.get(i + 2) == Some(&b'\'') {
            return Some(i + 3);
        }
        None
    }

    fn extract_string_literals(src: &str) -> Vec<(usize, String)> {
        let bytes = src.as_bytes();
        let mut out = Vec::new();
        let mut i = 0usize;
        let mut line = 1usize;

        while i < bytes.len() {
            let b = bytes.get(i).copied().unwrap_or(0);
            if b == b'\n' {
                line += 1;
                i += 1;
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                while i < bytes.len() && bytes.get(i) != Some(&b'\n') {
                    i += 1;
                }
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                i = skip_block_comment(bytes, i + 2, &mut line);
                continue;
            }
            if b == b'r' {
                if let Some((next_i, lit)) = read_raw_string(src, bytes, i, &mut line) {
                    out.push((line, lit));
                    i = next_i;
                    continue;
                }
            }
            if b == b'"' {
                let start_line = line;
                let (next_i, lit) = read_quoted_string(src, bytes, i + 1, &mut line);
                out.push((start_line, lit));
                i = next_i;
                continue;
            }
            if b == b'\'' {
                if let Some(next_i) = skip_char_literal(bytes, i) {
                    i = next_i;
                    continue;
                }
            }
            i += 1;
        }
        out
    }

    fn skip_block_comment(bytes: &[u8], mut i: usize, line: &mut usize) -> usize {
        let mut depth = 1usize;
        while i < bytes.len() && depth > 0 {
            match (bytes.get(i), bytes.get(i + 1)) {
                (Some(b'\n'), _) => {
                    *line += 1;
                    i += 1;
                }
                (Some(b'/'), Some(b'*')) => {
                    depth += 1;
                    i += 2;
                }
                (Some(b'*'), Some(b'/')) => {
                    depth -= 1;
                    i += 2;
                }
                _ => i += 1,
            }
        }
        i
    }

    fn read_quoted_string(src: &str, bytes: &[u8], mut i: usize, line: &mut usize) -> (usize, String) {
        let start = i;
        while i < bytes.len() {
            let b = bytes.get(i).copied().unwrap_or(0);
            if b == b'\n' {
                *line += 1;
                i += 1;
            } else if b == b'\\' {
                i = (i + 2).min(bytes.len());
            } else if b == b'"' {
                let lit = src.get(start..i).unwrap_or("").to_string();
                return (i + 1, lit);
            } else {
                i += 1;
            }
        }
        (bytes.len(), src.get(start..).unwrap_or("").to_string())
    }

    fn read_raw_string(src: &str, bytes: &[u8], start_r: usize, line: &mut usize) -> Option<(usize, String)> {
        if start_r > 0 {
            let prev = bytes.get(start_r - 1).copied().unwrap_or(0);
            if prev.is_ascii_alphanumeric() || prev == b'_' {
                return None;
            }
        }
        let mut i = start_r + 1;
        let mut hashes = 0usize;
        while bytes.get(i) == Some(&b'#') {
            hashes += 1;
            i += 1;
        }
        if bytes.get(i) != Some(&b'"') {
            return None;
        }
        i += 1;
        let content_start = i;
        while i < bytes.len() {
            if bytes.get(i) == Some(&b'\n') {
                *line += 1;
                i += 1;
                continue;
            }
            if bytes.get(i) == Some(&b'"') && has_hashes(bytes, i + 1, hashes) {
                let lit = src.get(content_start..i).unwrap_or("").to_string();
                return Some((i + 1 + hashes, lit));
            }
            i += 1;
        }
        Some((bytes.len(), src.get(content_start..).unwrap_or("").to_string()))
    }

    fn has_hashes(bytes: &[u8], start: usize, count: usize) -> bool {
        (0..count).all(|offset| bytes.get(start + offset) == Some(&b'#'))
    }
}
