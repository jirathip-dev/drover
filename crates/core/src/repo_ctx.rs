use std::path::Path;

/// Reads existing `.drover/` and `.gatekeeper/` conventions from a repo worktree
/// so all existing repositories work seamlessly with Drover.
#[derive(Debug, Clone, Default)]
pub struct RepoConventions {
    pub rules: Option<String>,
    pub docs: Option<String>,
    pub arch: Option<String>,
    pub verify: Option<String>,
    pub has_gatekeeper: bool,
}

impl RepoConventions {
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
            has_gatekeeper: worktree.join(".gatekeeper/config.toml").exists(),
        }
    }

    pub fn prompt_section(&self) -> String {
        let mut out = String::new();
        if let Some(rules) = &self.rules {
            out.push_str("\n## Repo `.drover/rules.md`\n");
            out.push_str(rules.trim());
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

    /// Resolve the check command for a worktree: explicit config wins, otherwise `.gatekeeper/run` or `gatekeeper`.
    pub fn resolve_check_cmd(&self, configured: Option<&str>, worktree: &Path) -> Option<String> {
        if let Some(c) = configured.filter(|s| !s.trim().is_empty()) {
            return Some(c.to_string());
        }
        if worktree.join(".gatekeeper/run").exists() {
            return Some("./.gatekeeper/run".into());
        }
        if self.has_gatekeeper {
            return Some("gatekeeper check".into());
        }
        None
    }
}
