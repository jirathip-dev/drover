use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Forgejo,
    Github,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Forgejo => "forgejo",
            Self::Github => "github",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_state_db")]
    pub state_db: PathBuf,
    #[serde(default = "default_work_dir")]
    pub work_dir: PathBuf,
    #[serde(default = "default_shed_socket")]
    pub shed_socket: PathBuf,
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default)]
    pub repo: BTreeMap<String, RepoConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoConfig {
    pub provider: ProviderKind,
    /// `owner/repo` on GitHub or Forgejo.
    pub slug: String,
    /// Forgejo base URL, e.g. `http://127.0.0.1:3300` (for API calls).
    #[serde(default)]
    pub api_url: Option<String>,
    /// Public/tailnet web URL for links in the UI, e.g. `https://mini.ts.net:3443`.
    #[serde(default)]
    pub web_url: Option<String>,
    /// Path to a 0600 file containing the Forgejo/GitHub API token.
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    /// Git clone/push URL (defaults to Forgejo/GitHub HTTPS URL).
    #[serde(default)]
    pub clone_url: Option<String>,
    /// Target integration branch (default: `staging`).
    #[serde(default = "default_integration")]
    pub integration: String,
    /// Shell check command run inside the lane worktree (e.g. `./.gatekeeper/run`).
    #[serde(default)]
    pub check_cmd: Option<String>,
    /// Max concurrent in-flight issues (default: 4).
    #[serde(default = "default_cap")]
    pub max_in_flight: usize,
    /// Max fix rounds before escalating to an owner ask (default: 3).
    #[serde(default = "default_max_rounds")]
    pub max_rounds: u32,
    /// Opt-in repeated-failure recovery mode (#3392).
    #[serde(default = "default_true")]
    pub auto_recovery: bool,
    /// Pause scheduling new work for this repo.
    #[serde(default)]
    pub paused: bool,
    /// Default ACP agent for impl/fix lanes (e.g. `claude` or `codex`).
    #[serde(default = "default_agent")]
    pub agent: String,
    /// Optional model override for impl/fix lanes.
    #[serde(default)]
    pub model: Option<String>,
    /// Optional agent/model override for review lanes.
    #[serde(default)]
    pub review_agent: Option<String>,
    #[serde(default)]
    pub review_model: Option<String>,
}

impl RepoConfig {
    pub fn web_base(&self) -> String {
        if let Some(u) = &self.web_url {
            return format!("{}/{}", u.trim_end_matches('/'), self.slug);
        }
        match self.provider {
            ProviderKind::Github => format!("https://github.com/{}", self.slug),
            ProviderKind::Forgejo => {
                let base = self
                    .api_url
                    .as_deref()
                    .unwrap_or("http://127.0.0.1:3300")
                    .trim_end_matches('/');
                format!("{base}/{}", self.slug)
            }
        }
    }

    pub fn resolved_clone_url(&self) -> String {
        if let Some(u) = &self.clone_url {
            return u.clone();
        }
        match self.provider {
            ProviderKind::Github => format!("https://github.com/{}.git", self.slug),
            ProviderKind::Forgejo => {
                let base = self
                    .api_url
                    .as_deref()
                    .unwrap_or("http://127.0.0.1:3300")
                    .trim_end_matches('/');
                format!("{base}/{}.git", self.slug)
            }
        }
    }

    pub fn load_token(&self) -> Result<Option<String>> {
        let Some(p) = &self.token_file else {
            return Ok(None);
        };
        let path = expand_tilde(p);
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading token_file {}", path.display()))?;
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            return Err(anyhow!("token_file {} is empty", path.display()));
        }
        Ok(Some(trimmed))
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            state_db: default_state_db(),
            work_dir: default_work_dir(),
            shed_socket: default_shed_socket(),
            bind: default_bind(),
            repo: BTreeMap::new(),
        }
    }
}

impl Config {
    pub fn default_path() -> PathBuf {
        home_dir().join(".config/drover-v2/drover.toml")
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let mut cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("parsing config {}", path.display()))?;
        cfg.state_db = expand_tilde(&cfg.state_db);
        cfg.work_dir = expand_tilde(&cfg.work_dir);
        cfg.shed_socket = expand_tilde(&cfg.shed_socket);
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(self)?;
        std::fs::write(path, body)?;
        Ok(())
    }

    pub fn repo(&self, name: &str) -> Result<&RepoConfig> {
        self.repo
            .get(name)
            .ok_or_else(|| anyhow!("unknown repo `{name}`"))
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn expand_tilde(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/") {
        home_dir().join(rest)
    } else if s == "~" {
        home_dir()
    } else {
        p.to_path_buf()
    }
}

fn default_state_db() -> PathBuf {
    home_dir().join(".local/state/drover-v2/state.db")
}

fn default_work_dir() -> PathBuf {
    home_dir().join(".local/share/drover-v2/work")
}

fn default_shed_socket() -> PathBuf {
    if cfg!(target_os = "macos") {
        home_dir().join("Library/Caches/shed/shed.sock")
    } else {
        PathBuf::from(std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into()))
            .join("shed.sock")
    }
}

fn default_bind() -> String {
    "127.0.0.1:7780".into()
}

fn default_integration() -> String {
    "staging".into()
}

fn default_cap() -> usize {
    4
}

fn default_max_rounds() -> u32 {
    3
}

fn default_true() -> bool {
    true
}

fn default_agent() -> String {
    "claude".into()
}
