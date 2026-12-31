use crate::jobs::default_lane_name;
use anyhow::{ensure, Result};
use std::collections::HashMap;

/// Refuses two of the repo names in `names` if their lanes would have the same names.
pub fn validate<'a>(names: impl IntoIterator<Item = &'a String>) -> Result<()> {
    let mut seen = HashMap::new();
    for name in names {
        let other = seen.insert(default_lane_name(name, 1, "impl"), name);
        ensure!(
            other.is_none(),
            "repos `{}` and `{name}` would share their lane names, because a lane name has `-` for every character of the \
             repo name that is not a letter from a to z or a digit; give one of them another name in the config",
            other.map_or("", String::as_str)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
