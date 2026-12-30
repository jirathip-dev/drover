use super::{Effect, ToolSpec, TOOL_SPECS};
use anyhow::Result;
use drover_core::DroverService;

const ANSWER: &str = "drover_ask_answer";

/// Who sent a request, and whether the key it came with can only read.
pub struct Caller {
    pub actor: String,
    pub read_only: bool,
    /// The ask kinds a read-only key may answer all the same.
    pub answers: Vec<String>,
    /// The process has its own copy of the config, so each call reads `paused` from the file first.
    pub follows_file: bool,
}

impl Caller {
    #[must_use]
    pub fn full(actor: &str) -> Self {
        Self {
            actor: actor.into(),
            read_only: false,
            answers: Vec::new(),
            follows_file: false,
        }
    }

    pub(super) fn catch_up(&self, svc: &DroverService, name: &str) -> Result<()> {
        if !self.follows_file {
            return Ok(());
        }
        match svc.follow_config_file() {
            Err(err) if TOOL_SPECS.iter().any(|t| t.0 == name && t.1 == Effect::Changes) => {
                anyhow::bail!("nothing was done, because the config file cannot be read: {err:#}")
            }
            _ => Ok(()),
        }
    }

    pub(super) fn can_use(&self, tool: &ToolSpec) -> bool {
        !self.read_only || tool.1 == Effect::Reads || (tool.0 == ANSWER && !self.answers.is_empty())
    }

    pub(super) fn check_answer(&self, svc: &DroverService, id: &str) -> Result<()> {
        if self.read_only {
            svc.check_ask_kind(id, &self.answers)?;
        }
        Ok(())
    }

    pub(super) fn check(&self, name: &str) -> Result<()> {
        if self.read_only && !TOOL_SPECS.iter().any(|t| t.0 == name && self.can_use(t)) {
            let also = if self.answers.is_empty() {
                ""
            } else {
                " and answer some asks"
            };
            anyhow::bail!("`{name}` is refused: this agent key can only read{also}");
        }
        Ok(())
    }
}
