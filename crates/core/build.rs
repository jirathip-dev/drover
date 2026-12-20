use serde::Deserialize;
use std::collections::BTreeSet;
use std::env;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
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

struct ParsedNeed {
    variant: String,
    id: String,
    feature: String,
    when_expr: String,
    kind_expr: String,
    target: String,
    fix: String,
    required: bool,
    check: bool,
}

fn main() -> Result<(), Box<dyn Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let needs_dir = manifest_dir.join("needs");
    let mut stdout = io::stdout();
    writeln!(stdout, "cargo:rerun-if-changed=needs")?;

    let files = collect_toml_files(&needs_dir)?;
    let mut parsed = Vec::new();
    let mut seen_ids = BTreeSet::new();

    for file_path in files {
        let rel = file_path.strip_prefix(&manifest_dir).unwrap_or(&file_path);
        writeln!(stdout, "cargo:rerun-if-changed={}", rel.display())?;
        parse_need_file(&file_path, &mut seen_ids, &mut parsed)?;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let generated = render_module(&parsed)?;
    fs::write(out_dir.join("needs_gen.rs"), generated)?;
    Ok(())
}

fn collect_toml_files(dir: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) == Some("toml") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn parse_need_file(
    path: &Path,
    seen_ids: &mut BTreeSet<String>,
    out: &mut Vec<ParsedNeed>,
) -> Result<(), Box<dyn Error>> {
    let raw = fs::read_to_string(path)?;
    let file: NeedFile = toml::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
    if file.feature.trim().is_empty() {
        return Err(format!("{}: `feature` must not be empty", path.display()).into());
    }
    let when_expr = render_when(&file.when, path)?;
    for entry in file.need {
        let item = validate_entry(entry, &file.feature, &when_expr, path, seen_ids)?;
        out.push(item);
    }
    Ok(())
}

fn render_when(when: &WhenSpec, path: &Path) -> Result<String, Box<dyn Error>> {
    let mut variants = Vec::new();
    if when.always {
        variants.push("When::Always".to_string());
    }
    if let Some(role) = &when.role {
        variants.push(format!("When::Role({role:?})"));
    }
    if let Some(job) = &when.job {
        variants.push(format!("When::Job({job:?})"));
    }
    if let Some(key) = &when.key {
        variants.push(format!("When::Key({key:?})"));
    }
    if variants.len() != 1 {
        return Err(format!("{}: `when` must set exactly one of always/role/job/key", path.display()).into());
    }
    variants
        .into_iter()
        .next()
        .ok_or_else(|| format!("{}: missing `when`", path.display()).into())
}

fn validate_entry(
    entry: NeedEntry,
    feature: &str,
    when_expr: &str,
    path: &Path,
    seen_ids: &mut BTreeSet<String>,
) -> Result<ParsedNeed, Box<dyn Error>> {
    let variant = id_to_pascal(&entry.id, path)?;
    if !seen_ids.insert(entry.id.clone()) {
        return Err(format!("{}: duplicate need id `{}`", path.display(), entry.id).into());
    }
    if entry.fix.trim().is_empty() {
        return Err(format!("{}: need `{}` has empty `fix`", path.display(), entry.id).into());
    }
    let (kind_expr, target) = resolve_kind(&entry, path)?;
    Ok(ParsedNeed {
        variant,
        id: entry.id,
        feature: feature.to_string(),
        when_expr: when_expr.to_string(),
        kind_expr,
        target,
        fix: entry.fix,
        required: entry.required,
        check: entry.check,
    })
}

fn resolve_kind(entry: &NeedEntry, path: &Path) -> Result<(String, String), Box<dyn Error>> {
    let (ctor, val) = match entry.kind.as_str() {
        "file" => ("Kind::File", entry.path.as_deref()),
        "key" => ("Kind::Key", entry.key.as_deref()),
        "secret" => ("Kind::Secret", entry.secret.as_deref()),
        "tool" => ("Kind::Tool", entry.tool.as_deref()),
        "recipe" => ("Kind::Recipe", entry.recipe.as_deref().or(entry.path.as_deref())),
        other => {
            return Err(format!("{}: need `{}` unknown kind `{other}`", path.display(), entry.id).into());
        }
    };
    let target = val.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
        format!(
            "{}: need `{}` missing target for kind `{}`",
            path.display(),
            entry.id,
            entry.kind
        )
    })?;
    Ok((format!("{ctor}({target:?})"), target.to_string()))
}

fn id_to_pascal(id: &str, path: &Path) -> Result<String, Box<dyn Error>> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(format!("{}: invalid need id `{id}` (expected [a-z0-9-]+)", path.display()).into());
    }
    let mut out = String::new();
    for part in id.split('-') {
        if part.is_empty() {
            return Err(format!("{}: invalid need id `{id}` (empty segment)", path.display()).into());
        }
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            out.push_str(chars.as_str());
        }
    }
    if out.chars().next().is_none_or(|c| !c.is_ascii_alphabetic()) {
        return Err(format!("{}: need id `{id}` must start with a letter", path.display()).into());
    }
    Ok(out)
}

fn render_module(needs: &[ParsedNeed]) -> Result<String, Box<dyn Error>> {
    let mut out = String::from("#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]\npub(crate) enum Need {\n");
    for item in needs {
        writeln!(out, "    {},", item.variant)?;
    }
    out.push_str("}\n\npub(crate) const ALL: &[NeedSpec] = &[\n");
    for item in needs {
        writeln!(
            out,
            "    NeedSpec {{ need: Need::{}, id: {:?}, feature: {:?}, when: {}, kind: {}, fix: {:?}, required: {}, check: {} }},",
            item.variant,
            item.id,
            item.feature,
            item.when_expr,
            item.kind_expr,
            item.fix,
            item.required,
            item.check,
        )?;
    }
    out.push_str("];\n\npub(crate) const fn path(n: Need) -> &'static str {\n    match n {\n");
    for item in needs {
        writeln!(out, "        Need::{} => {:?},", item.variant, item.target)?;
    }
    out.push_str("    }\n}\n");
    Ok(out)
}
