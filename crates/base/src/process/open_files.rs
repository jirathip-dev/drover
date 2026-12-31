use anyhow::{Context, Result};
use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};

const WANTED: u64 = 10_240;

fn raised(now: &Rlimit) -> Option<u64> {
    let wanted = now.maximum.map_or(WANTED, |most| most.min(WANTED));
    now.current.is_some_and(|current| current < wanted).then_some(wanted)
}

/// Let this process and what it starts hold more files open than launchd's 256. Never lowers the limit. Gives the limit it set.
pub fn raise_open_files() -> Result<Option<u64>> {
    let now = getrlimit(Resource::Nofile);
    let Some(wanted) = raised(&now) else {
        return Ok(None);
    };
    let limit = Rlimit {
        current: Some(wanted),
        maximum: now.maximum,
    };
    setrlimit(Resource::Nofile, limit).with_context(|| format!("raising the open-file limit to {wanted}"))?;
    Ok(Some(wanted))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_288_the_open_file_limit_goes_up_to_what_the_host_allows_and_never_down() -> Result<()> {
        for (current, maximum, want) in [
            (Some(256), None, Some(WANTED)),
            (Some(256), Some(4096), Some(4096)),
            (Some(4096), Some(4096), None),
            (Some(1_048_576), None, None),
            (None, None, None),
        ] {
            assert_eq!(raised(&Rlimit { current, maximum }), want, "{current:?} {maximum:?}");
        }
        raise_open_files()?;
        assert_eq!(raised(&getrlimit(Resource::Nofile)), None);
        Ok(())
    }
}
