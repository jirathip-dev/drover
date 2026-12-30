use super::Keep;
use crate::process::{Clock, Limit};
use anyhow::Result;

#[derive(Default)]
pub struct Bounds<'a> {
    pub limit: Option<Limit>,
    pub stop: Option<&'a dyn Fn() -> bool>,
    pub hold: Option<&'a std::fs::File>,
    pub keep: Option<&'a Keep<'a>>,
}

impl Bounds<'_> {
    pub fn within(limit: Option<impl Into<Limit>>) -> Self {
        Self {
            limit: limit.map(Into::into),
            ..Self::default()
        }
    }

    pub fn after(mut self, first: impl FnOnce(&Self) -> Result<()>) -> Result<Self> {
        let clock = self.limit.map(Clock::start);
        first(&self)?;
        self.limit = clock.as_ref().map(Clock::left).transpose()?;
        Ok(self)
    }
}
