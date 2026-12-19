use crate::config::{expand_tilde, home_dir, HostToolConfig};
use std::path::Path;

/// Reads existing `.drover/` and `.gatekeeper/` conventions from a repo worktree
/// so all existing repositories work seamlessly with Drover.
#[derive(Debug, Clone, Default)]
pub struct RepoConventions {
    pub rules: Option<String>,
    pub docs: Option<String>,
    pub arch: Option<String>,
    pub verify: Option<String>,
    /// `.drover/lessons/*.md`, by file stem.
    pub lessons: Vec<(String, String)>,
    pub has_gatekeeper: bool,
}

impl RepoConventions {
    #[must_use]
    pub fn load(worktree: &Path) -> Self {
        let read_opt = |rel: &str| -> Option<String> {
            let p = worktree.join(rel);
            std::fs::read_to_string(p).ok().filter(|s| !s.trim().is_empty())
        };
        Self {
            rules: read_opt(".drover/rules.md"),
            docs: read_opt(".drover/docs.md"),
            arch: read_opt(".drover/arch.toml"),
            verify: read_opt(".drover/verify.md"),
            lessons: crate::lessons::load(worktree),
            has_gatekeeper: worktree.join(".gatekeeper/config.toml").exists(),
        }
    }

    #[must_use]
    pub fn prompt_section(&self) -> String {
        let mut out = String::new();
        if let Some(rules) = &self.rules {
            out.push_str("\n## Repo `.drover/rules.md`\n");
            out.push_str(rules.trim());
            out.push('\n');
        }
        for (name, text) in &self.lessons {
            out.push_str(&format!("\n## Repo lesson `.drover/lessons/{name}.md`\n"));
            out.push_str(text.trim());
            out.push('\n');
        }
        if let Some(arch) = &self.arch {
            out.push_str("\n## Repo `.drover/arch.toml`\n```toml\n");
            out.push_str(arch.trim());
            out.push_str("\n```\n");
        }
        if let Some(verify) = &self.verify {
            out.push_str("\n## Repo `.drover/verify.md`\n");
            out.push_str(verify.trim());
            out.push('\n');
        }
        out
    }

    /// Resolve the check command for a worktree: explicit config wins, otherwise `./.gatekeeper/run check` or `gatekeeper check`.
    #[must_use]
    pub fn resolve_check_cmd(&self, configured: Option<&str>, worktree: &Path) -> Option<String> {
        if let Some(c) = configured.filter(|s| !s.trim().is_empty()) {
            return Some(c.to_string());
        }
        if worktree.join(".gatekeeper/run").exists() {
            return Some("./.gatekeeper/run check".into());
        }
        if self.has_gatekeeper && bin_on_path("gatekeeper") {
            return Some("gatekeeper check".into());
        }
        if worktree.join("Cargo.toml").exists() {
            return Some("cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace".into());
        }
        None
    }
}

fn bin_on_path(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return true;
        }
    }
    false
}

fn worktree_matches_detect(worktree: &Path, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let entries: Vec<String> = std::fs::read_dir(worktree).ok().map_or_default(|rd| {
        rd.filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .collect()
    });
    for pat in patterns {
        if let Some(suffix) = pat.strip_prefix('*') {
            if entries.iter().any(|name| name.ends_with(suffix)) {
                return true;
            }
        } else if worktree.join(pat).exists() {
            return true;
        }
    }
    false
}

/// Build the `## Available host tools` prompt section for a repo + role + worktree.
#[must_use]
pub fn host_tools_prompt_section(
    tools: &[HostToolConfig],
    repo_name: &str,
    role: &str,
    skip: &[String],
    worktree: &Path,
) -> String {
    let mut lines = Vec::new();
    for tool in tools {
        let label = tool.name.as_deref().unwrap_or(&tool.bin);
        if skip.iter().any(|s| s == &tool.bin || s == label) {
            continue;
        }
        if !tool.fleets.is_empty() && !tool.fleets.iter().any(|f| f == repo_name) {
            continue;
        }
        if !tool.roles.is_empty() && !tool.roles.iter().any(|r| r == role) {
            continue;
        }
        if !worktree_matches_detect(worktree, &tool.detect) {
            continue;
        }
        if !bin_on_path(&tool.bin) {
            continue;
        }
        lines.push(format!("- **{label}** (`{}`): {}", tool.bin, tool.hint.trim()));
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("\n## Available host tools\n{}\n", lines.join("\n"))
    }
}

/// Load optional fleet policy markdown (`policy_file` or `~/.config/drover/policy.md`).
#[must_use]
pub fn policy_prompt_section(policy_file: Option<&Path>) -> String {
    let path = match policy_file {
        Some(p) => expand_tilde(p),
        None => home_dir().join(".config/drover/policy.md"),
    };
    match std::fs::read_to_string(&path) {
        Ok(body) if !body.trim().is_empty() => format!("\n## Fleet policy\n{}\n", body.trim()),
        _ => String::new(),
    }
}
